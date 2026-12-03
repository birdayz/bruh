use super::*;
use std::future::Future;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};

const CHILD_CONTROL: &str = "BRUH_SESSION_MESSAGING_ADMISSION_CHILD_CONTROL";
const DEADLINE: Duration = Duration::from_secs(30);
const REQUEST_ID: &str = "authorized-before-teardown";
const MESSAGE: &str = ":quit\ncross-process authorized question";
const FINAL: &str = "cross-process durable final";

#[derive(Debug, Serialize, Deserialize)]
struct Ready {
    pid: u32,
    grant: String,
    source: Source,
}

#[derive(Serialize, Deserialize)]
enum ControlCommand {
    Revoke,
    Switch,
    WaitDenied { request_id: String },
    Quit,
}

#[derive(Debug, Serialize, Deserialize)]
enum ControlReply {
    Ready(Ready),
    Revoked,
    Switched(Identity),
    WaitDenied,
    Quit,
}

struct Control {
    reader: tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    writer: tokio::net::unix::OwnedWriteHalf,
}

impl Control {
    fn new(stream: UnixStream) -> Self {
        let (reader, writer) = stream.into_split();
        Self {
            reader: BufReader::new(reader).lines(),
            writer,
        }
    }

    async fn send(&mut self, message: &impl Serialize) {
        let mut bytes = serde_json::to_vec(message).unwrap();
        bytes.push(b'\n');
        tokio::time::timeout(DEADLINE, self.writer.write_all(&bytes))
            .await
            .expect("timed out writing child control message")
            .unwrap();
    }

    async fn receive<T: serde::de::DeserializeOwned>(&mut self) -> Option<T> {
        tokio::time::timeout(DEADLINE, self.reader.next_line())
            .await
            .expect("timed out reading child control message")
            .unwrap()
            .map(|line| serde_json::from_str(&line).unwrap())
    }
}

async fn while_source_alive<T>(
    child: &mut Child,
    future: impl Future<Output = T>,
    stage: &str,
) -> T {
    tokio::select! {
        biased;
        status = child.wait() => panic!("source process exited before {stage}: {status:?}"),
        result = tokio::time::timeout(DEADLINE, future) => {
            result.unwrap_or_else(|_| panic!("timed out waiting for {stage}"))
        }
    }
}

struct SourceProcess {
    child: Child,
    control: Control,
    ready: Ready,
}

impl SourceProcess {
    async fn start(directory: &Path, test: &str) -> Self {
        let socket = directory.join("source-control.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let (_, module) = module_path!().split_once("::").unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(format!("{module}::{test}"))
            .arg("--nocapture")
            .arg("--test-threads=1")
            .env(CHILD_CONTROL, &socket)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (stream, _) = while_source_alive(&mut child, listener.accept(), "child connection")
            .await
            .unwrap();
        let mut control = Control::new(stream);
        let ready = while_source_alive(&mut child, control.receive(), "source grant readiness")
            .await
            .expect("source control closed before readiness");
        let ControlReply::Ready(ready) = ready else {
            panic!("unexpected source readiness reply: {ready:?}");
        };
        assert_eq!(child.id(), Some(ready.pid));
        assert_ne!(ready.pid, std::process::id());
        assert_eq!(ready.source.agent, "process-native-root");
        Self {
            child,
            control,
            ready,
        }
    }

    async fn command(&mut self, command: ControlCommand) -> ControlReply {
        while_source_alive(
            &mut self.child,
            self.control.send(&command),
            "source command write",
        )
        .await;
        while_source_alive(
            &mut self.child,
            self.control.receive(),
            "source command acknowledgement",
        )
        .await
        .expect("source control closed without acknowledging command")
    }

    async fn finish(mut self) {
        self.control.send(&ControlCommand::Quit).await;
        assert!(matches!(
            self.control.receive().await,
            Some(ControlReply::Quit)
        ));
        let status = tokio::time::timeout(DEADLINE, self.child.wait())
            .await
            .expect("source process did not exit after quit")
            .unwrap();
        assert!(status.success(), "source process failed: {status}");
    }
}

async fn source_child(socket: &Path) {
    let sessions = socket.parent().unwrap();
    let directory = Directory::new(sessions).unwrap();
    let mut source = agent(sessions, "source", vec![]);
    let registration = directory
        .register(source.inbox().recipient())
        .await
        .unwrap();
    let scope = directory.scope(source.inbox());
    let native = directory
        .grant_scoped(
            source.inbox().sender("process-native-root"),
            Some(Arc::downgrade(&scope.inner)),
        )
        .unwrap();
    let ready = Ready {
        pid: std::process::id(),
        grant: native.grant.as_ref().unwrap().id.clone(),
        source: native.grant.as_ref().unwrap().sender.source().unwrap(),
    };
    let stream = tokio::time::timeout(DEADLINE, UnixStream::connect(socket))
        .await
        .expect("timed out connecting child control socket")
        .unwrap();
    let mut control = Control::new(stream);
    control.send(&ControlReply::Ready(ready)).await;
    while let Some(command) = control.receive().await {
        let reply = match command {
            ControlCommand::Revoke => {
                scope.revoke();
                ControlReply::Revoked
            }
            ControlCommand::Switch => {
                let meta = Meta {
                    provider: source.provider_id(),
                    model: source.model().into(),
                    cwd: sessions.display().to_string(),
                };
                let replacement =
                    bruh_session_store::create_unlisted(&sessions.join("switched.jsonl"), &meta)
                        .unwrap();
                source.switch_session(vec![], replacement).unwrap();
                ControlReply::Switched(source.inbox().sender("root").source().unwrap().identity)
            }
            ControlCommand::WaitDenied { request_id } => {
                assert!(
                    tokio::time::timeout(DEADLINE, native.wait(&request_id))
                        .await
                        .expect("source-native wait did not reject revoked authority")
                        .is_err()
                );
                ControlReply::WaitDenied
            }
            ControlCommand::Quit => {
                drop(native);
                tokio::time::timeout(DEADLINE, registration.close())
                    .await
                    .expect("source registration did not close");
                control.send(&ControlReply::Quit).await;
                return;
            }
        };
        control.send(&reply).await;
    }
    drop(native);
    tokio::time::timeout(DEADLINE, registration.close())
        .await
        .expect("source registration did not close after control disconnect");
}

async fn raw_send(owner: &Owner, grant: &str, request_id: &str) -> Result<Receipt> {
    let response = crate::socket::Channel::unix(owner.socket.clone())
        .client()
        .send_session_message(pb::SendSessionMessageRequest {
            request_id: request_id.into(),
            target: owner.id.clone(),
            owner_token: owner.token.clone(),
            source_grant: Some(grant.into()),
            message: MESSAGE.into(),
            request: true,
            ..Default::default()
        })
        .await?
        .into_owned();
    rpc::receipt_from_proto(response.receipt.as_option().unwrap())
}

#[derive(Clone, Copy)]
enum Teardown {
    RevokeAuthorizedSource,
    SwitchAuthorizedSource,
    RevokeBeforeAuthorization,
}

async fn admission_case(test: &str, teardown: Teardown) {
    if let Some(socket) = std::env::var_os(CHILD_CONTROL) {
        source_child(Path::new(&socket)).await;
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut target = agent(temp.path(), "target", vec![vec![Item::assistant(FINAL)]]);
    let registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let owner = registration.endpoint.owner.clone();
    let mut source = SourceProcess::start(temp.path(), test).await;
    let source_path = source.ready.source.identity.session.as_ref().unwrap();
    assert_eq!(source_path, &temp.path().join("source.jsonl"));
    assert!(
        !endpoints().lock().unwrap().contains_key(source_path),
        "the source endpoint must exist only in the child process"
    );
    let gate = Arc::new(ReplyGate::default());
    *registration.endpoint.admission_gate.lock().unwrap() = Some(gate.clone());

    if matches!(teardown, Teardown::RevokeBeforeAuthorization) {
        *registration.endpoint.admission_gate.lock().unwrap() = None;
        assert!(matches!(
            source.command(ControlCommand::Revoke).await,
            ControlReply::Revoked
        ));
        let rejected = while_source_alive(
            &mut source.child,
            raw_send(&owner, &source.ready.grant, REQUEST_ID),
            "revoked source rejection",
        )
        .await;
        assert!(
            rejected.is_err(),
            "revoked source was admitted: {rejected:?}"
        );
        assert!(target.inbox().is_empty());
        assert!(target.inbox().delivery().inputs.is_empty());
        assert!(!directory.path("ledger", REQUEST_ID, "json").exists());
        assert!(!directory.path("external", REQUEST_ID, "json").exists());
        while_source_alive(&mut source.child, registration.close(), "target close").await;
        source.finish().await;
        return;
    }

    let sending_owner = owner.clone();
    let sending_grant = source.ready.grant.clone();
    let mut sending =
        tokio::spawn(async move { raw_send(&sending_owner, &sending_grant, REQUEST_ID).await });
    while_source_alive(
        &mut source.child,
        async {
            tokio::select! {
                biased;
                result = &mut sending => {
                    panic!("send completed before verified authorization gate: {result:?}");
                }
                _ = gate.entered.notified() => {}
            }
        },
        "verified source authorization before durable admission",
    )
    .await;
    assert!(target.inbox().is_empty());
    assert!(!directory.path("ledger", REQUEST_ID, "json").exists());
    let command = match teardown {
        Teardown::RevokeAuthorizedSource => ControlCommand::Revoke,
        Teardown::SwitchAuthorizedSource => ControlCommand::Switch,
        Teardown::RevokeBeforeAuthorization => unreachable!(),
    };
    let reply = tokio::select! {
        biased;
        result = &mut sending => panic!("send completed before source teardown acknowledgement: {result:?}"),
        reply = source.command(command) => reply,
    };
    match (teardown, reply) {
        (Teardown::RevokeAuthorizedSource, ControlReply::Revoked) => {}
        (Teardown::SwitchAuthorizedSource, ControlReply::Switched(identity)) => {
            assert_ne!(identity, source.ready.source.identity);
            assert!(identity.generation > source.ready.source.identity.generation);
            assert_eq!(identity.session, Some(temp.path().join("switched.jsonl")));
        }
        (_, reply) => panic!("unexpected source teardown acknowledgement: {reply:?}"),
    }
    assert!(target.inbox().is_empty());
    assert!(!directory.path("ledger", REQUEST_ID, "json").exists());
    *registration.endpoint.admission_gate.lock().unwrap() = None;
    gate.release.notify_one();
    let receipt = while_source_alive(&mut source.child, sending, "authorized admission")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receipt.request_id, REQUEST_ID);
    assert_eq!(receipt.recipient, owner.identity);
    assert_eq!(receipt.kind, Kind::Request);
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    let admitted = directory.entry(REQUEST_ID).unwrap();
    assert_eq!(admitted.receipt, receipt);
    assert_eq!(
        admitted.envelope,
        Envelope {
            request_id: REQUEST_ID.into(),
            source: source.ready.source.clone(),
            kind: Kind::Request,
            message: MESSAGE.into(),
        }
    );
    assert!(admitted.queued);
    assert!(admitted.acceptance.is_none());
    assert!(admitted.outcome.is_none());
    assert!(admitted.external_token.is_none());
    assert!(!directory.path("external", REQUEST_ID, "json").exists());
    assert!(
        directory
            .path("grants", &source.ready.grant, "json")
            .is_file()
    );
    assert!(directory.live_owner("source").unwrap().is_some());
    for request_id in [REQUEST_ID, "after-source-teardown"] {
        let rejected = while_source_alive(
            &mut source.child,
            raw_send(&owner, &source.ready.grant, request_id),
            "old grant rejection",
        )
        .await;
        assert!(
            rejected.is_err(),
            "old grant admitted another send: {rejected:?}"
        );
    }
    assert!(
        !directory
            .path("ledger", "after-source-teardown", "json")
            .exists()
    );
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    while_source_alive(&mut source.child, run(&mut target), "real target turn").await;
    assert_eq!(target.human_turns(), 0);
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    let durable = directory.entry(REQUEST_ID).unwrap();
    assert_eq!(durable.envelope, admitted.envelope);
    let acceptance = durable.acceptance.as_ref().unwrap();
    assert_eq!(acceptance.receipt, receipt);
    let outcome = durable.outcome.clone().unwrap();
    assert_eq!(outcome.receipt, receipt);
    assert_eq!(outcome.status, OutcomeStatus::Completed);
    assert_eq!(outcome.text, FINAL);
    let journal = bruh_session_store::load(&temp.path().join("target.jsonl")).unwrap();
    assert!(matches!(
        &journal.records[acceptance.record as usize],
        bruh_core::session::SessionRecord::Item(Item::Message {
            origin: Some(MessageOrigin::Agent), text, ..
        }) if text.contains(MESSAGE)
    ));
    assert_eq!(
        journal
            .records
            .iter()
            .filter(|record| matches!(
                record,
                bruh_core::session::SessionRecord::Item(Item::Message {
                    origin: Some(MessageOrigin::Agent), text, ..
                }) if text.contains(MESSAGE)
            ))
            .count(),
        1
    );
    assert!(journal.records.iter().any(|record| matches!(
        record,
        bruh_core::session::SessionRecord::Item(item) if item == &Item::assistant(FINAL)
    )));
    let wait = crate::socket::Channel::unix(owner.socket.clone()).client();
    assert!(
        while_source_alive(
            &mut source.child,
            wait.wait_session_message(pb::WaitSessionMessageRequest {
                request_id: REQUEST_ID.into(),
                owner_token: owner.token,
                source_grant: Some(source.ready.grant.clone()),
                ..Default::default()
            }),
            "revoked raw wait rejection",
        )
        .await
        .is_err()
    );
    while_source_alive(&mut source.child, registration.close(), "target close").await;
    assert_eq!(
        Directory::new(temp.path())
            .unwrap()
            .entry(REQUEST_ID)
            .unwrap()
            .outcome,
        Some(outcome.clone())
    );
    assert!(matches!(
        source
            .command(ControlCommand::WaitDenied {
                request_id: REQUEST_ID.into()
            })
            .await,
        ControlReply::WaitDenied
    ));
    assert!(
        while_source_alive(
            &mut source.child,
            directory.external().wait(REQUEST_ID),
            "external native-receipt rejection",
        )
        .await
        .is_err()
    );
    assert_eq!(directory.entry(REQUEST_ID).unwrap().outcome, Some(outcome));
    source.finish().await;
}

#[tokio::test]
async fn cross_process_revocation_after_authorization_admits_exact_message_once() {
    admission_case(
        "cross_process_revocation_after_authorization_admits_exact_message_once",
        Teardown::RevokeAuthorizedSource,
    )
    .await;
}

#[tokio::test]
async fn cross_process_generation_switch_after_authorization_admits_exact_message_once() {
    admission_case(
        "cross_process_generation_switch_after_authorization_admits_exact_message_once",
        Teardown::SwitchAuthorizedSource,
    )
    .await;
}

#[tokio::test]
async fn cross_process_revocation_before_authorization_rejects_admission() {
    admission_case(
        "cross_process_revocation_before_authorization_rejects_admission",
        Teardown::RevokeBeforeAuthorization,
    )
    .await;
}
