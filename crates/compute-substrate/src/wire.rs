// Copyright 2026 Google LLC
// Adapted under Apache-2.0; see ../fixtures/LICENSE-APACHE-2.0.
//! Read/create/delete-only projection of ateapi.proto at
//! f69f41d36fccd9ac5535b320696381ac83b9089e (Apache-2.0, Google LLC).
//! Field numbers are upstream's. Unknown fields are deliberately ignored: never
//! use these projections for UpdateActor/UpdateTag (replacement would lose data).
use prost::Message;

#[derive(Clone, PartialEq, Message)]
pub struct ObjectRef {
    #[prost(string, tag = "1")]
    pub atespace: String,
    #[prost(string, tag = "2")]
    pub name: String,
}
#[derive(Clone, PartialEq, Message)]
pub struct Metadata {
    #[prost(string, tag = "1")]
    pub atespace: String,
    #[prost(string, tag = "2")]
    pub name: String,
    #[prost(string, tag = "3")]
    pub uid: String,
    #[prost(int64, tag = "4")]
    pub version: i64,
    #[prost(message, optional, tag = "5")]
    pub create_time: Option<prost_types::Timestamp>,
}
#[derive(Clone, PartialEq, Message)]
pub struct ExternalSnapshot {
    #[prost(string, tag = "1")]
    pub uri: String,
    #[prost(int32, tag = "2")]
    pub scope: i32,
    #[prost(string, tag = "3")]
    pub template_uid: String,
}
#[derive(Clone, PartialEq, Message)]
pub struct Actor {
    #[prost(message, optional, tag = "1")]
    pub metadata: Option<Metadata>,
    #[prost(message, optional, tag = "4")]
    pub actor_template: Option<ObjectRef>,
    #[prost(message, optional, tag = "6")]
    pub source_tag: Option<ObjectRef>,
    #[prost(message, optional, tag = "7")]
    pub status: Option<ActorStatus>,
}
#[derive(Clone, PartialEq, Message)]
pub struct ActorStatus {
    #[prost(int32, tag = "1")]
    pub state: i32,
    #[prost(message, optional, tag = "4")]
    pub snapshot: Option<ExternalSnapshot>,
}
pub const RUNNING: i32 = 2;
pub const SUSPENDED: i32 = 4;
pub const PAUSED: i32 = 6;
#[derive(Clone, PartialEq, Message)]
pub struct Tag {
    #[prost(message, optional, tag = "1")]
    pub metadata: Option<Metadata>,
    #[prost(message, optional, tag = "2")]
    pub status: Option<TagStatus>,
    #[prost(int32, tag = "3")]
    pub scope: i32,
    #[prost(message, optional, tag = "4")]
    pub source_actor: Option<ObjectRef>,
}
#[derive(Clone, PartialEq, Message)]
pub struct TagStatus {
    #[prost(message, optional, tag = "1")]
    pub snapshot: Option<ExternalSnapshot>,
    #[prost(string, tag = "2")]
    pub template_uid: String,
}
#[derive(Clone, PartialEq, Message)]
pub struct Template {
    #[prost(message, optional, tag = "1")]
    pub metadata: Option<Metadata>,
    // Only presence matters: external volumes are excluded from checkpoints.
    #[prost(message, repeated, tag = "4")]
    pub volumes: Vec<Volume>,
    #[prost(message, optional, tag = "5")]
    pub snapshot_config: Option<SnapshotConfig>,
}
#[derive(Clone, PartialEq, Message)]
pub struct Volume {
    #[prost(message, optional, tag = "3")]
    pub external: Option<Empty>,
}
#[derive(Clone, PartialEq, Message)]
pub struct Empty {}
#[derive(Clone, PartialEq, Message)]
pub struct SnapshotConfig {
    #[prost(int32, tag = "2")]
    pub on_commit: i32,
}
// GetActor, GetActorTemplate, GetTag, ResumeActor, SuspendActor use field 1.
#[derive(Clone, PartialEq, Message)]
pub struct RefRequest {
    #[prost(message, optional, tag = "1")]
    pub object: Option<ObjectRef>,
}
// CreateActor and the suspend/resume responses use field 1.
#[derive(Clone, PartialEq, Message)]
pub struct ActorEnvelope {
    #[prost(message, optional, tag = "1")]
    pub actor: Option<Actor>,
}
#[derive(Clone, PartialEq, Message)]
pub struct TagEnvelope {
    #[prost(message, optional, tag = "1")]
    pub tag: Option<Tag>,
}
#[derive(Clone, PartialEq, Message)]
pub struct ListRequest {
    #[prost(string, tag = "1")]
    pub atespace: String,
    #[prost(int32, tag = "2")]
    pub page_size: i32,
    #[prost(string, tag = "3")]
    pub page_token: String,
}
#[derive(Clone, PartialEq, Message)]
pub struct Actors {
    #[prost(message, repeated, tag = "1")]
    pub actors: Vec<Actor>,
    #[prost(string, tag = "2")]
    pub next: String,
}
#[derive(Clone, PartialEq, Message)]
pub struct Tags {
    #[prost(message, repeated, tag = "1")]
    pub tags: Vec<Tag>,
    #[prost(string, tag = "2")]
    pub next: String,
}
#[derive(Clone, PartialEq, Message)]
pub struct DeleteOptions {
    #[prost(int64, tag = "1")]
    pub version: i64,
    #[prost(string, tag = "2")]
    pub uid: String,
}
#[derive(Clone, PartialEq, Message)]
pub struct DeleteActor {
    #[prost(message, optional, tag = "1")]
    pub actor: Option<ObjectRef>,
    #[prost(bool, tag = "2")]
    pub any_state: bool,
    #[prost(message, optional, tag = "3")]
    pub options: Option<DeleteOptions>,
}
#[derive(Clone, PartialEq, Message)]
pub struct DeleteTag {
    #[prost(message, optional, tag = "1")]
    pub tag: Option<ObjectRef>,
    #[prost(message, optional, tag = "2")]
    pub options: Option<DeleteOptions>,
}
