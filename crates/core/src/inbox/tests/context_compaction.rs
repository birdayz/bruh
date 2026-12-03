use super::*;

#[test]
fn context_compaction_promotes_an_idle_action_without_reordering_other_intents() {
    let inbox = configured();
    let generation = inbox.snapshot().generation;
    inbox.push_user("before settings");
    let setting = inbox.push_action(Action::Effort(Some("high".into())));
    let compact = inbox.push_action(Action::Compact);
    inbox.push_user("after settings");
    assert!(inbox.start_context_compaction().is_none());

    let before = inbox.input_revision();
    assert_eq!(inbox.request_compaction_for(generation), Some(compact));
    assert_ne!(inbox.input_revision(), before);
    let promoted = inbox.input_revision();
    assert_eq!(inbox.request_compaction_for(generation), Some(compact));
    assert_eq!(inbox.push_action(Action::Compact), compact);
    assert_eq!(inbox.input_revision(), promoted);
    assert_eq!(inbox.snapshot().actions.len(), 2);
    assert!(!inbox.is_empty());
    assert!(inbox.quiet_revision().is_none());

    let action = inbox.start_context_compaction().unwrap();
    assert_eq!(action.id, compact);
    assert!(action.running);
    assert_eq!(action.action, Action::Compact);
    assert!(inbox.start_context_compaction().is_none());
    assert_eq!(inbox.request_compaction_for(generation), Some(compact));
    inbox.finish_action(compact);
    assert!(inbox.start_context_compaction().is_none());

    assert_eq!(inbox.drain(), [Entry::User("before settings".into())]);
    assert_eq!(inbox.start_action().unwrap().id, setting);
    inbox.finish_action(setting);
    assert_eq!(inbox.drain(), [Entry::User("after settings".into())]);
    assert!(inbox.is_empty());
    assert!(inbox.quiet_revision().is_some());
}

#[test]
fn ordinary_compaction_is_idle_only_and_a_running_one_satisfies_context_requests() {
    let inbox = Inbox::new();
    let generation = inbox.snapshot().generation;
    let compact = inbox.push_action(Action::Compact);
    assert!(inbox.start_context_compaction().is_none());
    assert_eq!(inbox.start_action().unwrap().id, compact);
    assert_eq!(inbox.request_compaction_for(generation), Some(compact));
    inbox.finish_action(compact);
    assert!(inbox.start_context_compaction().is_none());
    assert!(inbox.is_empty());
}

#[test]
fn a_normal_idle_claim_also_clears_context_compaction_eligibility() {
    let inbox = Inbox::new();
    let generation = inbox.snapshot().generation;
    let compact = inbox.request_compaction_for(generation).unwrap();
    assert_eq!(inbox.start_action().unwrap().id, compact);
    assert!(
        inbox
            .inner
            .queue
            .lock()
            .unwrap()
            .boundary_compaction
            .is_none()
    );
    assert_eq!(inbox.request_compaction_for(generation), Some(compact));
    inbox.finish_action(compact);
    assert!(inbox.start_context_compaction().is_none());
    assert!(inbox.is_empty());
}

#[test]
fn context_compaction_waits_for_an_already_running_action() {
    let inbox = Inbox::new();
    let other = inbox.push_action(Action::Effort(None));
    assert_eq!(inbox.start_action().unwrap().id, other);
    let compact = inbox
        .request_compaction_for(inbox.snapshot().generation)
        .unwrap();
    assert!(inbox.start_context_compaction().is_none());
    inbox.finish_action(other);
    assert_eq!(inbox.start_context_compaction().unwrap().id, compact);
    inbox.finish_action(compact);
    assert!(inbox.is_empty());
}

#[test]
fn context_compaction_is_generation_scoped_and_session_replacement_clears_it() {
    let inbox = Inbox::new();
    let generation = inbox.snapshot().generation;
    let compact = inbox.request_compaction_for(generation).unwrap();
    inbox.new_session();
    assert!(
        inbox
            .inner
            .queue
            .lock()
            .unwrap()
            .boundary_compaction
            .is_none()
    );
    assert!(inbox.start_context_compaction().is_none());
    assert!(inbox.is_empty());
    let revision = inbox.input_revision();
    assert_eq!(inbox.request_compaction_for(generation), None);
    assert_eq!(inbox.input_revision(), revision);

    let next = inbox
        .request_compaction_for(inbox.snapshot().generation)
        .unwrap();
    assert!(next > compact);
    assert_eq!(inbox.start_context_compaction().unwrap().id, next);
    inbox.finish_action(next);
}

#[test]
fn clearing_pending_input_clears_the_context_compaction_marker() {
    let inbox = Inbox::new();
    let generation = inbox.snapshot().generation;
    let compact = inbox.request_compaction_for(generation).unwrap();
    inbox.clear_users();
    assert!(
        inbox
            .inner
            .queue
            .lock()
            .unwrap()
            .boundary_compaction
            .is_none()
    );
    assert!(inbox.start_context_compaction().is_none());
    assert!(inbox.is_empty());
    let ordinary = inbox.push_action(Action::Compact);
    assert!(ordinary > compact);
    assert!(inbox.start_context_compaction().is_none());
}
