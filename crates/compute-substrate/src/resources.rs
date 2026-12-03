// Copyright 2026 Google LLC
// Protobuf projections adapted under Apache-2.0; see ../fixtures/LICENSE-APACHE-2.0.
//! Resource limits belong to immutable templates at the pinned API version.
//! Derive a content-addressed template, preserving all untouched protobuf fields.
//! These reusable templates (and their golden snapshots) are operator-retired,
//! never removed as a side effect of deleting an actor.
use super::{Substrate, config, rpc, wire::*};
use anyhow::{Context, Result, ensure};
use prost::{
    Message,
    encoding::{self, DecodeContext, WireType},
};
use sha2::{Digest, Sha256};

#[cfg(test)]
#[path = "resource_tests.rs"]
mod tests;

#[derive(Clone, PartialEq, Message)]
pub(crate) struct Limits {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub quantity: String,
}
#[derive(Clone, PartialEq, Message)]
pub(crate) struct Resources {
    #[prost(message, repeated, tag = "1")]
    pub limits: Vec<Limits>,
}
#[derive(Clone, PartialEq, Message)]
struct Shape {
    #[prost(message, optional, tag = "1")]
    metadata: Option<Metadata>,
    #[prost(bytes = "vec", optional, tag = "6")]
    sandbox: Option<Vec<u8>>,
    #[prost(message, optional, tag = "7")]
    resources: Option<Resources>,
}
#[derive(Clone, PartialEq, Message)]
struct Sandbox {
    #[prost(int32, tag = "1")]
    class: i32,
}
#[derive(Clone, PartialEq, Message)]
pub(crate) struct RawEnvelope {
    #[prost(bytes = "vec", tag = "1")]
    pub body: Vec<u8>,
}

/// Only remove designated fields; retain even unknown fields byte-for-byte.
/// Canonicalize top-level field order for comparison with server encoders.
pub(crate) fn strip(bytes: &[u8], remove: &[u32]) -> Result<Vec<u8>> {
    let mut rest = bytes;
    let mut fields = Vec::new();
    while !rest.is_empty() {
        let start = rest;
        let (tag, kind) = encoding::decode_key(&mut rest)?;
        encoding::skip_field(kind, tag, &mut rest, DecodeContext::default())?;
        if !remove.contains(&tag) {
            fields.push((tag, &start[..start.len() - rest.len()]));
        }
    }
    fields.sort_by_key(|(tag, _)| *tag);
    Ok(fields
        .into_iter()
        .flat_map(|(_, field)| field.iter().copied())
        .collect())
}
fn append_message(bytes: &mut Vec<u8>, tag: u32, message: impl Message) {
    encoding::encode_key(tag, WireType::LengthDelimited, bytes);
    encoding::encode_varint(message.encoded_len() as u64, bytes);
    message.encode(bytes).expect("Vec has capacity");
}
impl Substrate {
    /// Resolve create-time overrides before saving the actor creation record.
    /// Does not change an existing template, actor or snapshot's machine size.
    pub async fn with_resources(mut self, cpu: Option<u32>, memory: Option<u64>) -> Result<Self> {
        config::validate_resources(cpu, memory)?;
        if cpu.is_none() && memory.is_none() {
            return Ok(self);
        }
        if let Some(size) = &self.config.sizing
            && cpu.is_none_or(|v| Some(v) == size.cpu_millis)
            && memory.is_none_or(|v| Some(v) == size.memory_bytes)
        {
            return Ok(self);
        }
        let base = self
            .config
            .sizing
            .as_ref()
            .map(|s| s.base_template.clone())
            .unwrap_or_else(|| self.config.template.clone());
        let raw = self
            .rpc
            .call("GetActorTemplate", self.request(&base).encode_to_vec())
            .await?;
        let shape = Shape::decode(raw.as_slice())?;
        let meta = shape.metadata.context("template missing metadata")?;
        ensure!(
            meta.name == base && meta.atespace == self.config.atespace && !meta.uid.is_empty(),
            "base template identity mismatch"
        );
        if let Some(sandbox) = shape.sandbox
            && Sandbox::decode(sandbox.as_slice())?.class == 2
        {
            ensure!(
                cpu.is_none_or(|n| n % 1000 == 0),
                "microVM cpu_millis must be whole vCPUs (multiples of 1000)"
            );
            ensure!(
                memory.is_none_or(|n| n >= 128 * 1024 * 1024 && n % (1024 * 1024) == 0),
                "microVM memory_bytes must be whole MiB, at least 128 MiB"
            );
        }
        let mut resources = shape.resources.unwrap_or_default();
        for (name, quantity) in [
            ("cpu", cpu.map(|n| format!("{n}m"))),
            ("memory", memory.map(|n| n.to_string())),
        ] {
            if let Some(quantity) = quantity {
                resources.limits.retain(|l| l.name != name);
                resources.limits.push(Limits {
                    name: name.into(),
                    quantity,
                });
            }
        }
        resources.limits.sort_by(|a, b| a.name.cmp(&b.name));
        let mut body = strip(&raw, &[1, 7, 8])?;
        append_message(&mut body, 7, resources);
        let body = strip(&body, &[])?;
        let mut hash = Sha256::new();
        hash.update(meta.uid.as_bytes());
        hash.update(&body);
        let name = format!(
            "{}size-{}",
            self.prefix,
            &format!("{:x}", hash.finalize())[..24]
        );
        let mut desired = body.clone();
        append_message(
            &mut desired,
            1,
            Metadata {
                atespace: self.config.atespace.clone(),
                name: name.clone(),
                ..Default::default()
            },
        );
        let current = match self
            .rpc
            .call("GetActorTemplate", self.request(&name).encode_to_vec())
            .await
        {
            Ok(raw) => raw,
            Err(e) if rpc::is_code(&e, tonic::Code::NotFound) => {
                ensure!(
                    self.config.snapshot.is_none(),
                    "snapshot clones must use their existing captured template and size; cannot resize a memory snapshot"
                );
                match self
                    .rpc
                    .call(
                        "CreateActorTemplate",
                        RawEnvelope { body: desired }.encode_to_vec(),
                    )
                    .await
                {
                    Ok(raw) => raw,
                    Err(e) if rpc::is_code(&e, tonic::Code::AlreadyExists) => {
                        self.rpc
                            .call("GetActorTemplate", self.request(&name).encode_to_vec())
                            .await?
                    }
                    Err(e) => return Err(e.context(
                        "sized template creation may be pending; retry the same resource selection",
                    )),
                }
            }
            Err(e) => return Err(e),
        };
        let selected = Shape::decode(current.as_slice())?
            .metadata
            .context("sized template missing metadata")?;
        ensure!(
            selected.name == name
                && selected.atespace == self.config.atespace
                && !selected.uid.is_empty(),
            "sized template identity mismatch"
        );
        ensure!(
            strip(&current, &[1, 8])? == body,
            "existing sized template differs; refusing to adopt or overwrite it"
        );
        if let Some(id) = &self.config.snapshot {
            ensure!(
                self.checked_tag(id).await?.status.unwrap().template_uid == selected.uid,
                "snapshot size/template mismatch; memory snapshots cannot be resized"
            );
        }
        self.config.template = name;
        self.config.sizing = Some(config::Sizing {
            base_template: base,
            cpu_millis: cpu,
            memory_bytes: memory,
        });
        Ok(self)
    }
}
