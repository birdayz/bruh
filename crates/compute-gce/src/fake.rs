//! An in-memory GCE: resources, operations, requestId deduplication, label
//! fingerprints, and snapshots that become READY after a number of polls.
use crate::api::{Api, Method};
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Mutex,
};

#[derive(Clone, Debug)]
pub(crate) struct Call {
    pub(crate) method: Method,
    pub(crate) path: String,
    pub(crate) query: Vec<(String, String)>,
    pub(crate) body: Option<Value>,
}

#[derive(Default)]
pub(crate) struct State {
    /// Keyed by path, e.g. `projects/p/zones/z/instances/n`.
    pub(crate) resources: BTreeMap<String, Value>,
    pub(crate) operations: BTreeMap<String, Value>,
    /// Polls until an operation (and its resource) is done.
    pending: HashMap<String, (u32, Option<String>)>,
    request_ids: HashMap<String, String>,
    pub(crate) calls: Vec<Call>,
    next: u64,
    /// Polls before a standard snapshot from an instant one is READY.
    pub(crate) standard_delay: u32,
    /// Executes the matching call (`"POST <path suffix>"`) once, then loses its reply.
    pub(crate) lose_reply: Option<String>,
    pub(crate) host_keys: BTreeMap<String, Value>,
    /// Fails the next instance insert with this operation error, creating nothing.
    pub(crate) fail_insert: Option<String>,
    /// A concurrent creator inserts the next `networks`/`subnetworks`/`firewalls` resource first.
    pub(crate) race_insert: Option<&'static str>,
}

#[derive(Default)]
pub(crate) struct Fake {
    pub(crate) state: Mutex<State>,
}

type Reply = (u16, Value);

fn error(status: u16, reason: &str, message: &str) -> Reply {
    (
        status,
        json!({"error": {"code": status, "message": message, "errors": [{"reason": reason, "message": message}]}}),
    )
}

fn field<'a>(value: &'a Value, path: &str) -> &'a Value {
    match path.split_once('.') {
        Some(("labels", key)) => &value["labels"][key],
        _ => &value[path],
    }
}

fn matches(filter: &str, value: &Value) -> bool {
    filter
        .split(") (")
        .map(|term| term.trim_matches(|c| c == '(' || c == ')'))
        .filter(|term| !term.is_empty())
        .all(|term| {
            let (name, expected) = term.split_once(" = ").expect("fake filter: field = value");
            let expected = expected.trim_matches('"');
            match field(value, name) {
                Value::String(s) => s == expected,
                Value::Number(n) => n.to_string() == expected,
                _ => false,
            }
        })
}

impl State {
    fn id(&mut self) -> String {
        self.next += 1;
        (1_000_000 + self.next).to_string()
    }
    fn operation(
        &mut self,
        zone: Option<&str>,
        request_id: &str,
        kind: &str,
        target: &str,
        polls: u32,
    ) -> Value {
        let name = format!("operation-{}", self.id());
        let mut op = json!({
            "name": name,
            "status": if polls == 0 { "DONE" } else { "RUNNING" },
            "operationType": kind,
            "clientOperationId": request_id,
            "targetLink": format!("https://compute.googleapis.com/compute/v1/{target}"),
            "targetId": self.resources.get(target).map(|r| r["id"].clone()).unwrap_or(Value::Null),
            "progress": if polls == 0 { 100 } else { 0 },
        });
        if let Some(zone) = zone {
            op["zone"] =
                format!("https://compute.googleapis.com/compute/v1/projects/p/zones/{zone}").into();
        }
        if polls > 0 {
            self.pending
                .insert(name.clone(), (polls, Some(target.into())));
        }
        self.request_ids.insert(request_id.into(), name.clone());
        self.operations.insert(name, op.clone());
        op
    }
    fn failed(
        &mut self,
        zone: Option<&str>,
        request_id: &str,
        kind: &str,
        target: &str,
        message: &str,
    ) -> Value {
        let mut op = self.operation(zone, request_id, kind, target, 1);
        op["error"] =
            json!({"errors": [{"code": "RESOURCE_OPERATION_FAILED", "message": message}]});
        self.operations
            .insert(op["name"].as_str().unwrap().into(), op.clone());
        op
    }
    /// One poll of an operation or of the resource it targets.
    fn tick(&mut self, key: &str) {
        let name = if self.operations.contains_key(key) {
            Some(key.to_string())
        } else {
            self.pending
                .iter()
                .find(|(_, (_, target))| target.as_deref() == Some(key))
                .map(|(n, _)| n.clone())
        };
        let Some(name) = name else { return };
        let Some((polls, target)) = self.pending.get_mut(&name) else {
            return;
        };
        *polls -= 1;
        if *polls > 0 {
            return;
        }
        let target = target.clone();
        self.pending.remove(&name);
        let op = self.operations.get_mut(&name).unwrap();
        op["status"] = "DONE".into();
        op["progress"] = 100.into();
        if let Some(resource) = target.and_then(|t| self.resources.get_mut(&t)) {
            resource["status"] = "READY".into();
        }
    }
    pub(crate) fn finish_all(&mut self) {
        for name in self.pending.keys().cloned().collect::<Vec<_>>() {
            self.pending.get_mut(&name).unwrap().0 = 1;
            self.tick(&name);
        }
    }
    fn insert(&mut self, path: String, mut value: Value, zone: Option<&str>) -> Value {
        value["id"] = self.id().into();
        value["creationTimestamp"] =
            format!("2026-11-20T00:00:{:02}.000-00:00", self.next % 60).into();
        value["selfLink"] = format!("https://compute.googleapis.com/compute/v1/{path}").into();
        if let Some(zone) = zone {
            value["zone"] =
                format!("https://compute.googleapis.com/compute/v1/projects/p/zones/{zone}").into();
        }
        if value.get("labels").is_none() {
            value["labels"] = json!({});
        }
        value["labelFingerprint"] = format!("fp-{}", self.next).into();
        self.resources.insert(path, value.clone());
        value
    }

    fn handle(
        &mut self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> Reply {
        let segments: Vec<&str> = path.split('/').collect();
        let ["projects", project, rest @ ..] = segments.as_slice() else {
            return error(400, "invalid", "bad path");
        };
        let request_id = query
            .iter()
            .find(|(k, _)| *k == "requestId")
            .map(|(_, v)| v.clone());
        if let Some(name) = request_id.as_ref().and_then(|id| self.request_ids.get(id)) {
            return (200, self.operations[name].clone());
        }
        let request_id = request_id.unwrap_or_default();
        let filter = query
            .iter()
            .find(|(k, _)| *k == "filter")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        let body = body.unwrap_or(Value::Null);
        let list = |state: &State, prefix: &str| {
            let items: Vec<Value> = state
                .resources
                .iter()
                .filter(|(k, v)| {
                    k.strip_prefix(prefix).is_some_and(|n| !n.contains('/')) && matches(filter, v)
                })
                .map(|(_, v)| v.clone())
                .collect();
            (200, json!({"items": items}))
        };
        match (method, rest) {
            (Method::Get, ["zones", zone]) => (
                200,
                json!({"name": zone, "status": "UP", "region": format!("https://compute.googleapis.com/compute/v1/projects/{project}/regions/{}", zone.rsplit_once('-').unwrap().0)}),
            ),
            (Method::Get, ["zones", _, "machineTypes", name]) => (200, json!({"name": name})),
            (Method::Get, ["global", "images", ..]) => (
                200,
                json!({"selfLink": format!("https://compute.googleapis.com/compute/v1/{path}")}),
            ),
            (Method::Get, ["zones", _, "operations"]) => {
                let items: Vec<Value> = self
                    .operations
                    .values()
                    .filter(|op| matches(filter, op))
                    .cloned()
                    .collect();
                (200, json!({"items": items}))
            }
            (Method::Post, ["zones", _, "operations", name, "wait"])
            | (Method::Post, ["regions", _, "operations", name, "wait"])
            | (Method::Post, ["global", "operations", name, "wait"]) => {
                self.tick(name);
                match self.operations.get(*name) {
                    Some(op) => (200, op.clone()),
                    None => error(404, "notFound", "no such operation"),
                }
            }
            (Method::Get, ["zones", _, _] | ["global", "snapshots"]) => {
                list(self, &format!("{path}/"))
            }
            (Method::Get, ["zones", _, "instances", _, "getGuestAttributes"]) => {
                let name = rest[3];
                match self.host_keys.get(name) {
                    Some(items) => (
                        200,
                        json!({"queryPath": "hostkeys/", "queryValue": {"items": items}}),
                    ),
                    None => error(404, "notFound", "guest attributes not found"),
                }
            }
            (Method::Get, _) => {
                self.tick(path);
                match self.resources.get(path) {
                    Some(value) => (200, value.clone()),
                    None => error(
                        404,
                        "notFound",
                        &format!("The resource '{path}' was not found"),
                    ),
                }
            }
            (Method::Post, ["zones", zone, "instances"]) => {
                let name = body["name"].as_str().unwrap().to_string();
                let target = format!("{path}/{name}");
                if self.resources.contains_key(&target) {
                    return error(409, "alreadyExists", "instance exists");
                }
                if let Some(message) = self.fail_insert.take() {
                    return (
                        200,
                        self.failed(Some(zone), &request_id, "insert", &target, &message),
                    );
                }
                let interface = &body["networkInterfaces"][0];
                let network = interface["network"].as_str().unwrap_or_default();
                if !self.resources.contains_key(network) {
                    return error(
                        400,
                        "invalid",
                        &format!("The resource '{network}' was not found"),
                    );
                }
                let subnetwork = format!(
                    "projects/{project}/{}",
                    interface["subnetwork"].as_str().unwrap_or_default()
                );
                if self
                    .resources
                    .get(&subnetwork)
                    .is_none_or(|s| s["network"].as_str() != Some(network))
                {
                    return error(
                        400,
                        "invalid",
                        &format!("Subnetwork '{subnetwork}' is not in network '{network}'"),
                    );
                }
                let mut instance = body.clone();
                let boot = &mut instance["disks"][0];
                let disk = if let Some(source) = boot["source"].as_str() {
                    if self
                        .resources
                        .get(source)
                        .is_none_or(|d| d["status"] != "READY")
                    {
                        return error(400, "invalid", "boot disk is not READY");
                    }
                    source.to_string()
                } else {
                    let params = boot["initializeParams"].clone();
                    let disk_path = format!(
                        "projects/{project}/zones/{zone}/disks/{}",
                        params["diskName"].as_str().unwrap()
                    );
                    let size = params["diskSizeGb"].as_str().unwrap_or("10").to_string();
                    let disk_type = format!(
                        "https://compute.googleapis.com/compute/v1/projects/{project}/{}",
                        params["diskType"].as_str().unwrap()
                    );
                    self.insert(disk_path.clone(), json!({"name": params["diskName"], "status": "READY", "sizeGb": size, "type": disk_type, "labels": params["labels"], "sourceImage": params["sourceImage"]}), Some(zone));
                    disk_path
                };
                boot["source"] = disk.into();
                instance["status"] = "RUNNING".into();
                if let Some(access) =
                    instance["networkInterfaces"][0]["accessConfigs"].as_array_mut()
                {
                    access[0]["natIP"] = "203.0.113.7".into();
                }
                instance["networkInterfaces"][0]["networkIP"] = "10.128.0.7".into();
                self.insert(target.clone(), instance, Some(zone));
                (
                    200,
                    self.operation(Some(zone), &request_id, "insert", &target, 0),
                )
            }
            (Method::Post, ["global", kind @ ("networks" | "firewalls")])
            | (Method::Post, ["regions", _, kind @ "subnetworks"]) => {
                let name = body["name"].as_str().unwrap();
                let target = format!("{path}/{name}");
                if self.race_insert == Some(*kind) {
                    self.race_insert = None;
                    self.insert(target.clone(), body.clone(), None);
                }
                if self.resources.contains_key(&target) {
                    return error(
                        409,
                        "alreadyExists",
                        &format!("The resource '{target}' already exists"),
                    );
                }
                if *kind != "networks"
                    && !body["network"]
                        .as_str()
                        .is_some_and(|n| self.resources.contains_key(n))
                {
                    return error(400, "invalid", "network not found");
                }
                let region = match rest {
                    ["regions", region, _] => Some(format!(
                        "https://compute.googleapis.com/compute/v1/projects/{project}/regions/{region}"
                    )),
                    _ => None,
                };
                let mut resource = body.clone();
                if let Some(region) = &region {
                    resource["region"] = region.clone().into();
                }
                self.insert(target.clone(), resource, None);
                let polls = u32::from(region.is_some());
                let mut op = self.operation(None, &request_id, "insert", &target, polls);
                if let Some(region) = region {
                    op["region"] = region.into();
                    self.operations
                        .insert(op["name"].as_str().unwrap().into(), op.clone());
                }
                (200, op)
            }
            (Method::Post, ["zones", zone, "disks"]) => {
                let name = body["name"].as_str().unwrap();
                let target = format!("{path}/{name}");
                if self.resources.contains_key(&target) {
                    return error(409, "alreadyExists", "disk exists");
                }
                let (source, size) = match (
                    body["sourceInstantSnapshot"].as_str(),
                    body["sourceSnapshot"].as_str(),
                ) {
                    (Some(s), None) | (None, Some(s)) => match self.resources.get(s) {
                        Some(snap) if snap["status"] == "READY" => (
                            s.to_string(),
                            snap["diskSizeGb"].as_str().unwrap().parse::<u64>().unwrap(),
                        ),
                        _ => return error(400, "invalid", "source snapshot is not READY"),
                    },
                    _ => return error(400, "invalid", "one snapshot source expected"),
                };
                if body["sizeGb"].as_str().unwrap().parse::<u64>().unwrap() < size {
                    return error(400, "invalid", "disk smaller than snapshot");
                }
                let requested = body["type"]
                    .as_str()
                    .unwrap()
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .to_string();
                if body["sourceInstantSnapshot"].is_string() {
                    let source_disk = self.resources[&source]["sourceDisk"]
                        .as_str()
                        .unwrap()
                        .to_string();
                    let source_type = self.resources.get(&source_disk).map(|d| {
                        d["type"]
                            .as_str()
                            .unwrap()
                            .rsplit('/')
                            .next()
                            .unwrap()
                            .to_string()
                    });
                    if source_type.as_deref() != Some(requested.as_str()) {
                        return error(
                            400,
                            "invalid",
                            "disk type must match the instant snapshot's source disk",
                        );
                    }
                }
                let mut disk = body.clone();
                disk["type"] = format!("https://compute.googleapis.com/compute/v1/projects/{project}/zones/{zone}/diskTypes/{requested}").into();
                disk["status"] = "READY".into();
                self.insert(target.clone(), disk, Some(zone));
                (
                    200,
                    self.operation(Some(zone), &request_id, "insert", &target, 0),
                )
            }
            (Method::Post, ["zones", zone, "instantSnapshots"]) => {
                let name = body["name"].as_str().unwrap();
                let target = format!("{path}/{name}");
                if self.resources.contains_key(&target) {
                    return error(409, "alreadyExists", "instant snapshot exists");
                }
                let source = body["sourceDisk"].as_str().unwrap();
                let Some(disk) = self.resources.get(source) else {
                    return error(400, "invalid", "no source disk");
                };
                let mut snap = body.clone();
                snap["diskSizeGb"] = disk["sizeGb"].clone();
                snap["sourceDiskId"] = disk["id"].clone();
                snap["status"] = "READY".into();
                self.insert(target.clone(), snap, Some(zone));
                (
                    200,
                    self.operation(Some(zone), &request_id, "createInstantSnapshot", &target, 0),
                )
            }
            (Method::Post, ["global", "snapshots"]) => {
                let name = body["name"].as_str().unwrap();
                let target = format!("{path}/{name}");
                if self.resources.contains_key(&target) {
                    return error(409, "alreadyExists", "snapshot exists");
                }
                let source = body["sourceInstantSnapshot"].as_str().unwrap();
                let Some(instant) = self
                    .resources
                    .get(source)
                    .filter(|i| i["status"] == "READY")
                    .cloned()
                else {
                    return error(400, "invalid", "no READY source instant snapshot");
                };
                let mut snap = body.clone();
                snap["diskSizeGb"] = instant["diskSizeGb"].clone();
                snap["sourceInstantSnapshotId"] = instant["id"].clone();
                let delay = self.standard_delay;
                snap["status"] = if delay == 0 { "READY" } else { "CREATING" }.into();
                self.insert(target.clone(), snap, None);
                (
                    200,
                    self.operation(None, &request_id, "insert", &target, delay),
                )
            }
            (Method::Delete, ["zones", zone, kind, name]) => {
                let Some(resource) = self.resources.get(path).cloned() else {
                    return error(404, "notFound", "not found");
                };
                if *kind == "instantSnapshots"
                    && self.resources.values().any(|r| {
                        r["sourceInstantSnapshot"].as_str() == Some(path)
                            && r["status"] == "CREATING"
                    })
                {
                    return error(400, "resourceInUse", "instant snapshot is being copied");
                }
                if *kind == "disks"
                    && self
                        .resources
                        .values()
                        .any(|r| r["disks"][0]["source"].as_str() == Some(path))
                {
                    return error(400, "resourceInUseByAnotherResource", "disk is attached");
                }
                self.resources.remove(path);
                if *kind == "instances" && resource["disks"][0]["autoDelete"] == true {
                    let disk = resource["disks"][0]["source"].as_str().unwrap().to_string();
                    self.resources.remove(&disk);
                    let instants: Vec<String> = self
                        .resources
                        .iter()
                        .filter(|(_, r)| r["sourceDisk"].as_str() == Some(&disk))
                        .map(|(k, _)| k.clone())
                        .collect();
                    for instant in instants {
                        self.resources.remove(&instant);
                    }
                }
                let _ = name;
                (
                    200,
                    self.operation(Some(zone), &request_id, "delete", path, 0),
                )
            }
            (Method::Delete, ["global", "snapshots", _]) => {
                if self.resources.remove(path).is_none() {
                    return error(404, "notFound", "not found");
                }
                (200, self.operation(None, &request_id, "delete", path, 0))
            }
            (Method::Post, ["zones", zone, "instances", _, verb]) => {
                let target = segments[..segments.len() - 1].join("/");
                let Some(instance) = self.resources.get_mut(&target) else {
                    return error(404, "notFound", "not found");
                };
                let status = instance["status"].as_str().unwrap().to_string();
                let next = match *verb {
                    "setLabels" => {
                        if body["labelFingerprint"] != instance["labelFingerprint"] {
                            return error(
                                412,
                                "conditionNotMet",
                                "Labels fingerprint either invalid or resource labels have changed",
                            );
                        }
                        instance["labels"] = body["labels"].clone();
                        self.next += 1;
                        let fingerprint = format!("fp-{}", self.next);
                        self.resources.get_mut(&target).unwrap()["labelFingerprint"] =
                            fingerprint.into();
                        return (
                            200,
                            self.operation(Some(zone), &request_id, "setLabels", &target, 0),
                        );
                    }
                    "suspend" if status == "RUNNING" => "SUSPENDED",
                    "resume" if status == "SUSPENDED" => "RUNNING",
                    "start" if status != "SUSPENDED" => "RUNNING",
                    "stop" if status != "SUSPENDED" => "TERMINATED",
                    _ => {
                        let message = format!("cannot {verb} an instance that is {status}");
                        return (
                            200,
                            self.failed(Some(zone), &request_id, verb, &target, &message),
                        );
                    }
                };
                instance["status"] = next.into();
                (
                    200,
                    self.operation(Some(zone), &request_id, verb, &target, 0),
                )
            }
            _ => error(
                400,
                "invalid",
                &format!("fake GCE: unsupported {method:?} {path}"),
            ),
        }
    }
}

impl Fake {
    pub(crate) fn calls(&self) -> Vec<Call> {
        self.state.lock().unwrap().calls.clone()
    }
    /// `"POST instances"`-style summaries of the mutating calls.
    pub(crate) fn mutations(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|c| c.method != Method::Get && !c.path.ends_with("/wait"))
            .map(|c| {
                let tail: Vec<&str> = c
                    .path
                    .split('/')
                    .skip(3)
                    .skip_while(|s| s.contains('-'))
                    .map(|s| if s.starts_with("bruh-") { "*" } else { s })
                    .collect();
                format!(
                    "{} {}",
                    format!("{:?}", c.method).to_uppercase(),
                    tail.join("/")
                )
            })
            .collect()
    }
}

#[async_trait::async_trait]
impl Api for Fake {
    async fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> Result<(u16, Value)> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(Call {
            method,
            path: path.into(),
            query: query
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
            body: body.clone(),
        });
        let reply = state.handle(method, path, query, body);
        let summary = format!("{method:?} {path}").to_uppercase();
        if state
            .lose_reply
            .as_ref()
            .is_some_and(|m| summary.ends_with(&m.to_uppercase()))
        {
            state.lose_reply = None;
            anyhow::bail!("connection reset by peer");
        }
        Ok(reply)
    }
    async fn token(&self) -> Result<String> {
        Ok("fake-token".into())
    }
}
