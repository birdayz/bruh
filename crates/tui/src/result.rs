//! A tool result as the protocol carries it (`pb::ToolResult`, RFC 0037),
//! read the way the terminal renders it.
//!
//! Its presentation and metadata travel as JSON whose schema is core's
//! [`ToolPresentation`] and [`ResultMetadata`]: those are read back with
//! serde, once. The presentation's effects (commits, pushes, tests,
//! schedules, skills, messages, what a script's calls amounted to) are not in
//! that JSON but beside it, typed messages packed in `Any`s: the renderers
//! read them as they come ([`Effects`]).

use std::time::Duration;

use bruh_core::tool::{ResultMetadata, ToolPresentation};
use bruh_proto::pb;
use buffa::{Message, MessageName};

/// The result's presentation, when it has one this side can read.
pub fn presentation(result: &pb::ToolResult) -> Option<ToolPresentation> {
    serde_json::from_str(result.presentation_json.as_deref()?).ok()
}

/// The result's metadata; empty when it has none this side can read.
pub fn metadata(result: &pb::ToolResult) -> ResultMetadata {
    result
        .metadata_json
        .as_deref()
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default()
}

/// How long the call took, when it was measured.
pub fn elapsed(result: &pb::ToolResult) -> Option<Duration> {
    result.elapsed_ms.map(Duration::from_millis)
}

/// Whether the output is plain text a person reads, not JSON or raw text
/// a tool returned as is. A kind this side does not know reads as text.
pub fn is_text(result: &pb::ToolResult) -> bool {
    !matches!(
        result.output_kind.as_known(),
        Some(pb::OutputKind::OUTPUT_KIND_JSON | pb::OutputKind::OUTPUT_KIND_RAW_TEXT)
    )
}

/// A result's effects, unpacked. A kind this side does not know is skipped,
/// and so is an effect it could not name: a test report from an unknown
/// runner, a schedule change without a known action or a timing, a message
/// without a receiver or a known kind.
#[derive(Debug, Default, Clone)]
pub struct Effects {
    pub commits: Vec<pb::Commit>,
    pub pushes: Vec<pb::Push>,
    pub tests: Vec<pb::TestReport>,
    pub schedules: Vec<pb::Schedule>,
    pub skills: Vec<pb::SkillLoad>,
    pub messages: Vec<pb::MessageSent>,
    /// A script's activity: the last one sent.
    pub activity: Option<pb::ScriptActivity>,
}

/// The message, when `any` holds one of that type and it decodes.
fn unpack<M: Message + MessageName>(any: &buffa_types::google::protobuf::Any) -> Option<M> {
    any.unpack_if::<M>(M::TYPE_URL).ok().flatten()
}

pub fn effects(result: &pb::ToolResult) -> Effects {
    let mut effects = Effects::default();
    for any in &result.effects {
        if let Some(commit) = unpack::<pb::Commit>(any) {
            effects.commits.push(commit);
        } else if let Some(push) = unpack::<pb::Push>(any) {
            effects.pushes.push(push);
        } else if let Some(report) = unpack::<pb::TestReport>(any) {
            let known = report
                .runner
                .as_known()
                .is_some_and(|runner| runner != pb::test_report::Runner::RUNNER_UNSPECIFIED);
            if known {
                effects.tests.push(report);
            }
        } else if let Some(schedule) = unpack::<pb::Schedule>(any) {
            let known = schedule
                .action
                .as_known()
                .is_some_and(|action| action != pb::schedule::Action::ACTION_UNSPECIFIED);
            if known && schedule.timing.is_some() {
                effects.schedules.push(schedule);
            }
        } else if let Some(skill) = unpack::<pb::SkillLoad>(any) {
            effects.skills.push(skill);
        } else if let Some(message) = unpack::<pb::MessageSent>(any) {
            let known = message
                .kind
                .as_known()
                .is_some_and(|kind| kind != pb::message_sent::Kind::KIND_UNSPECIFIED);
            if known && message.to.is_some() {
                effects.messages.push(message);
            }
        } else if let Some(activity) = unpack::<pb::ScriptActivity>(any) {
            effects.activity = Some(activity);
        }
    }
    effects
}

/// A result the terminal still holds as core's item, as the host sends it.
///
/// stage-3 bridge: removed when the transcript carries `pb::Entry`. It is the
/// host's own conversion, so what the terminal renders from it is what it
/// renders from the wire.
pub(crate) fn bridge(item: &bruh_core::Item) -> pb::ToolResult {
    // stage-3 bridge
    match bruh_web::proto_conv::item_to_entry(item).kind {
        Some(pb::__buffa::oneof::entry::Kind::ToolResult(result)) => *result,
        _ => pb::ToolResult::default(),
    }
}

/// `done` as the host sends it, for tests that hold a core result.
#[cfg(test)]
pub(crate) fn sent(done: &bruh_core::tool::Done) -> pb::ToolResult {
    let item = bruh_core::Item::ToolResult {
        id: "call".into(),
        output: done.text.clone(),
        is_error: done.is_error,
        presentation: done.presentation.clone(),
        output_kind: done.output_kind,
        metadata: done.metadata.clone(),
        synthetic: done.synthetic,
        elapsed: done.elapsed,
        images: done.images.clone(),
    };
    match bruh_web::proto_conv::item_to_entry(&item).kind {
        Some(pb::__buffa::oneof::entry::Kind::ToolResult(result)) => *result,
        _ => unreachable!("a tool result is sent as one"),
    }
}

/// A script's report as the host sends it, for tests that build one.
#[cfg(test)]
pub(crate) fn sent_script(report: bruh_core::tool::CodeExecution) -> pb::ToolResult {
    let mut done = bruh_core::tool::Done::ok("{}");
    done.presentation = Some(ToolPresentation::CodeExecution(Box::new(report)));
    sent(&done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_core::tool::{
        ActivityGroup, ActivityKind, CodeExecution, Commit, Done, Push, ScriptActivity,
    };

    /// The JSON is read once into core's types, the effects beside it as
    /// the protocol's messages; what this side cannot read is left out.
    #[test]
    fn a_result_reads_its_json_and_unpacks_its_effects() {
        let mut report = CodeExecution {
            language: "typescript".into(),
            source: "x".into(),
            value: None,
            logs: Vec::new(),
            error: None,
            calls: Vec::new(),
            omitted: Default::default(),
            files: Vec::new(),
            commits: Vec::new(),
            pushes: Vec::new(),
            tests: Vec::new(),
            schedules: Vec::new(),
            schedules_omitted: 0,
            skills: Vec::new(),
            skills_omitted: 0,
            messages: Vec::new(),
            messages_omitted: 0,
            activity: None,
        };
        report.commits = vec![Commit {
            hash: "abc".into(),
            branch: Some("main".into()),
            subject: "s".into(),
            body: String::new(),
            author: "a".into(),
            email: String::new(),
            date: String::new(),
            files: Vec::new(),
            files_omitted: 0,
            added: 0,
            removed: 0,
        }];
        report.pushes = vec![Push {
            remote: "origin".into(),
            branch: "main".into(),
            from: None,
            to: "abc".into(),
            commits: vec!["abc".into()],
            commits_omitted: 0,
        }];
        report.activity = Some(ScriptActivity {
            groups: vec![ActivityGroup::new(ActivityKind::Commit)],
        });
        let mut done = Done::ok("{}");
        done.presentation = Some(ToolPresentation::CodeExecution(Box::new(report)));
        done.elapsed = Some(Duration::from_millis(1500));
        done.metadata.computer = Some("devbox".into());
        let result = sent(&done);
        let Some(ToolPresentation::CodeExecution(read)) = presentation(&result) else {
            panic!("a script's presentation");
        };
        assert!(read.commits.is_empty() && read.activity.is_none());
        let effects = effects(&result);
        assert_eq!(effects.commits[0].hash, "abc");
        assert_eq!(effects.commits[0].branch.as_deref(), Some("main"));
        assert_eq!(effects.pushes[0].remote, "origin");
        assert_eq!(effects.activity.unwrap().groups.len(), 1);
        assert_eq!(elapsed(&result), Some(Duration::from_millis(1500)));
        assert_eq!(metadata(&result).computer.as_deref(), Some("devbox"));
        assert!(is_text(&result));

        let mut bare = pb::ToolResult {
            presentation_json: Some("not json".into()),
            metadata_json: Some("{".into()),
            output_kind: pb::OutputKind::OUTPUT_KIND_JSON.into(),
            ..Default::default()
        };
        bare.effects.push(buffa_types::google::protobuf::Any {
            type_url: "type.googleapis.com/bruh.web.v1.Unknown".into(),
            value: vec![1, 2, 3].into(),
            ..Default::default()
        });
        bare.effects.push(buffa_types::google::protobuf::Any::pack(
            &pb::TestReport::default(),
            pb::TestReport::TYPE_URL,
        ));
        assert!(presentation(&bare).is_none());
        assert!(metadata(&bare).is_empty());
        assert!(!is_text(&bare));
        let effects = super::effects(&bare);
        assert!(effects.tests.is_empty() && effects.activity.is_none());
    }
}
