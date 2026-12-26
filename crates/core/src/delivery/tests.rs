use super::*;
use crate::action::Action;
use crate::plugin::PluginInput;

#[test]
fn delivery_command_barriers_and_generation_dispositions_have_stable_identities() {
    let inbox = Inbox::new();
    inbox.push_user("before");
    let command = inbox.push_action(Action::Compact);
    inbox.push_user("after");
    let mut feedback = PluginInput::new("feedback", vec![]);
    feedback.origin = Some(MessageOrigin::Agent);
    inbox.push_plugin(feedback);
    let snapshot = inbox.delivery();
    assert_eq!(snapshot.inputs[0].blocked_by_action, None);
    assert_eq!(snapshot.inputs[1].blocked_by_action, Some(command));
    assert_eq!(snapshot.inputs[2].blocked_by_action, None);
    let mut drained = inbox.drain_tracked();
    assert_eq!(drained.by_ref().count(), 2);
    inbox.accepted_delivery(&[snapshot.inputs[0].id], 0);
    drop(drained);
    assert_eq!(inbox.delivery().inputs[2].state, State::Discarded);
    inbox.new_session();
    inbox.push_user("replacement");
    let new = inbox.delivery();
    assert_eq!(new.owner, snapshot.owner);
    assert!(new.generation > snapshot.generation);
    assert!(new.inputs.last().unwrap().id > snapshot.inputs.last().unwrap().id);
    assert_eq!(new.inputs[0].state, State::Discarded);
    assert_eq!(new.inputs[1].state, State::Discarded);
    assert_ne!(new.owner, Inbox::new().delivery().owner);
}

#[test]
fn a_partial_drain_restores_the_tail_around_barriers_and_new_arrivals() {
    let inbox = Inbox::new();
    inbox.push_user("attempted");
    inbox.push_action(Action::Compact);
    inbox.push_user("blocked");
    inbox.push_plugin(PluginInput::runtime("feedback", Vec::new()));
    let mut drained = inbox.drain_tracked();
    assert!(drained.next().is_some());
    inbox.push_user("arrived during acceptance");
    let revision = inbox.input_revision();
    drop(drained);
    assert_eq!(inbox.input_revision(), revision);
    assert_eq!(
        inbox.pending_users(),
        ["blocked", "feedback", "arrived during acceptance"]
    );
    assert_eq!(
        inbox
            .delivery()
            .inputs
            .iter()
            .map(|input| input.state)
            .collect::<Vec<_>>(),
        [
            State::Discarded,
            State::Queued,
            State::Queued,
            State::Queued
        ]
    );
}

#[tokio::test]
async fn delivery_guards_do_not_wake_scheduler_or_leave_ghost_blockers() {
    let inbox = Inbox::new();
    let mut changes = inbox.subscribe_changes();
    let wait = inbox.wait_delivery(Some("call-42"), "work");
    assert_eq!(inbox.delivery().waits[0].kind, WaitKind::Tool);
    wait.observe(71);
    let snapshot = inbox.delivery();
    assert_eq!(snapshot.waits[0].kind, WaitKind::Observer);
    assert_eq!(snapshot.waits[0].operation_id, Some(71));
    assert_eq!(snapshot.waits[0].call_id.as_deref(), Some("call-42"));
    wait.preparing();
    assert_eq!(inbox.delivery().waits[0].kind, WaitKind::Tool);
    drop(wait);
    assert!(inbox.delivery().waits.is_empty());
    assert!(!changes.has_changed().unwrap());
    inbox.push_user("real input");
    changes.changed().await.unwrap();
}

#[test]
fn delivery_keeps_all_unresolved_and_only_recent_terminal_history() {
    let inbox = Inbox::new();
    inbox.push_user("unresolved queued");
    inbox.push_user("unresolved accepted");
    inbox.accepted_delivery(&[2], 0);
    for id in 3..=300 {
        inbox.push_user("é".repeat(300));
        inbox.discard_unaccepted(&[id], "test disposition");
    }
    let snapshot = inbox.delivery();
    assert_eq!(snapshot.inputs.len(), RECENT + 2);
    assert_eq!(snapshot.inputs[0].id, 1);
    assert_eq!(snapshot.inputs[1].id, 2);
    assert_eq!(snapshot.inputs.last().unwrap().id, 300);
    assert_eq!(snapshot.inputs.last().unwrap().preview.chars().count(), 241);
}

#[tokio::test]
async fn delivery_reporter_replacement_does_not_retain_or_remove_another_turn() {
    let inbox = Inbox::new();
    let (tx1, mut rx1) = crate::event::channel();
    let first = inbox.report_delivery(tx1);
    let (tx2, mut rx2) = crate::event::channel();
    let second = inbox.report_delivery(tx2);
    drop(first);
    while rx1.recv().await.is_some() {}
    inbox.push_user("next turn");
    assert!(matches!(rx2.try_recv(), Ok(crate::Event::Delivery(_))));
    assert!(matches!(rx2.try_recv(), Ok(crate::Event::Delivery(s)) if s.inputs.len() == 1));
    drop(second);
    assert!(rx2.recv().await.is_none());
}
