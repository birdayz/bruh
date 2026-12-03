use super::*;

#[test]
fn dropped_setup_cancels_an_unpublished_filesystem_job() {
    let publication = PublicationGate::default();
    let gate = publication.0.clone();
    drop(publication);
    assert_eq!(gate.load(Ordering::SeqCst), CANCELLED);
    assert!(begin_publication(&gate).is_err());
}

#[test]
fn dropped_waiter_does_not_retract_an_admitted_publication() {
    let publication = PublicationGate::default();
    let gate = publication.0.clone();
    begin_publication(&gate).unwrap();
    drop(publication);
    assert_eq!(gate.load(Ordering::SeqCst), PUBLISHING);
    assert!(begin_publication(&gate).is_err(), "admit exactly once");
}
