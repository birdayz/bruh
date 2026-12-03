// Copyright 2026 Google LLC
// Protobuf projections adapted under Apache-2.0; see ../fixtures/LICENSE-APACHE-2.0.
//! Explicit web egress: HTTP:80, TLS passthrough:443, no MITM or credentials.
//! Policies are actor children, not template state, and are not inherited by clones.
use super::{Substrate, resources::strip, rpc, wire::*};
use anyhow::{Context, Result, ensure};
use prost::Message;

#[derive(Clone, PartialEq, Message)]
pub(crate) struct Policy {
    #[prost(message, optional, tag = "1")]
    pub metadata: Option<Metadata>,
    // Opaque rules preserve effects and unknown rule types during comparison.
    #[prost(bytes = "vec", repeated, tag = "2")]
    pub rules: Vec<Vec<u8>>,
}
#[derive(Clone, PartialEq, Message)]
pub(crate) struct CreatePolicy {
    #[prost(message, optional, tag = "1")]
    pub actor: Option<ObjectRef>,
    #[prost(message, optional, tag = "2")]
    pub policy: Option<Policy>,
}
#[derive(Clone, PartialEq, Message)]
struct Rule {
    #[prost(message, optional, tag = "1")]
    http: Option<HostRule>,
    #[prost(message, optional, tag = "3")]
    tls: Option<HostRule>,
}
#[derive(Clone, PartialEq, Message)]
struct HostRule {
    #[prost(string, repeated, tag = "1")]
    hostnames: Vec<String>,
    #[prost(message, optional, tag = "2")]
    ports: Option<Ports>,
}
#[derive(Clone, PartialEq, Message)]
struct Ports {
    #[prost(int32, repeated, tag = "2")]
    numbers: Vec<i32>,
}
pub(crate) fn web_policy(atespace: &str) -> Policy {
    let host = |port| HostRule {
        hostnames: vec!["*".into()],
        ports: Some(Ports {
            numbers: vec![port],
        }),
    };
    Policy {
        metadata: Some(Metadata {
            atespace: atespace.into(),
            name: "default".into(),
            ..Default::default()
        }),
        rules: vec![
            Rule {
                http: Some(host(80)),
                tls: None,
            }
            .encode_to_vec(),
            Rule {
                http: None,
                tls: Some(host(443)),
            }
            .encode_to_vec(),
        ],
    }
}
impl Substrate {
    pub(crate) async fn ensure_web_egress(&self, actor: &str) -> Result<()> {
        if !self.config.web_egress {
            return Ok(());
        }
        let desired = web_policy(&self.config.atespace);
        let raw = match self
            .rpc
            .call("GetActorEgressPolicy", self.request(actor).encode_to_vec())
            .await
        {
            Ok(raw) => raw,
            Err(e) if rpc::is_code(&e, tonic::Code::NotFound) => {
                match self.rpc.call("CreateActorEgressPolicy", CreatePolicy { actor: Some(self.object(actor)), policy: Some(desired.clone()) }.encode_to_vec()).await {
                    Ok(raw) => raw,
                    Err(e) if rpc::is_code(&e, tonic::Code::AlreadyExists) => self.rpc.call("GetActorEgressPolicy", self.request(actor).encode_to_vec()).await?,
                    Err(e) => return Err(e.context("actor exists but web egress setup failed; retry create with the saved record")),
                }
            }
            Err(e) => return Err(e),
        };
        let actual = Policy::decode(raw.as_slice())?;
        let meta = actual.metadata.context("egress policy missing metadata")?;
        ensure!(
            meta.atespace == self.config.atespace
                && meta.name == "default"
                && !meta.uid.is_empty()
                && meta.version > 0,
            "egress policy identity mismatch"
        );
        ensure!(
            strip(&raw, &[1])? == strip(&desired.encode_to_vec(), &[1])?,
            "existing egress policy differs from requested web access; refusing to overwrite operator policy"
        );
        Ok(())
    }
}
