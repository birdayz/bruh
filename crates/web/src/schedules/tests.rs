use super::db::Patch;
use super::*;

fn millis(when: &str) -> i64 {
    DateTime::parse_from_rfc3339(when)
        .unwrap()
        .timestamp_millis()
}

fn cron(expression: &str, timezone: &str) -> Timing {
    Timing::Cron {
        cron: expression.into(),
        timezone: timezone.into(),
    }
}

fn once(at: &str) -> Timing {
    Timing::Once { at: at.into() }
}

fn definition(name: &str, timing: Timing) -> Definition {
    Definition {
        name: name.into(),
        timing,
        message: "Check the build".into(),
        journal: None,
    }
}

#[test]
fn timing_uses_offset_and_cron_wall_clock() {
    let t = millis("2027-03-28T00:00:00Z");
    assert_eq!(
        once("2027-03-28T02:30:00+01:00").next(t).unwrap(),
        millis("2027-03-28T01:30:00Z")
    );
    assert!(once("2027-03-28T02:30:00").next(t).is_err());
    assert!(once("2027-03-28T00:00:00Z").next(t).is_err());
    assert!(cron("0 0 * * * *", "UTC").next(t).is_err());
    assert!(cron("0 0 * * *", "CET-ish").next(t).is_err());
    assert!(
        serde_json::from_value::<Timing>(
            json!({"at":"2027-03-28T00:00:00Z","cron":"* * * * *","timezone":"UTC"})
        )
        .is_err()
    );
    assert_eq!(
        cron("30 2 * * *", "Europe/Berlin").next(t).unwrap(),
        millis("2027-03-28T01:00:00Z")
    );
    assert_eq!(
        cron("0 9 * * *", "Europe/Berlin").next(t).unwrap(),
        millis("2027-03-28T07:00:00Z")
    );
}

#[tokio::test]
async fn jobs_are_project_scoped_and_claims_survive_worker_replacement() {
    let tmp = tempfile::tempdir().unwrap();
    let database = Database::new(tmp.path());
    let before = millis("2027-03-28T00:00:00Z");
    let late = millis("2027-03-28T05:10:00Z");
    let (once_id, cron_id) = database
        .access(move |db| {
            let once = db.create(
                "/a".into(),
                definition("One-off", once("2027-03-28T01:00:00Z")),
                before,
            )?;
            let cron = db.create(
                "/a".into(),
                definition("Hourly", cron("0 * * * *", "UTC")),
                before,
            )?;
            assert!(db.get("/b", &cron.id).is_err());
            assert!(db.delete("/b", &once.id).is_err());
            assert!(
                db.update(
                    "/b",
                    &cron.id,
                    Patch {
                        enabled: Some(false),
                        ..Default::default()
                    },
                    before
                )
                .is_err()
            );
            assert!(db.claim(before, 20)?.is_empty());
            let claims = db.claim(late, 20)?;
            assert_eq!(claims.len(), 2);
            assert!(
                db.claim(late + 3_600_000, 20)?.is_empty(),
                "no overlapping cron runs"
            );
            assert_eq!(db.get("/a", &once.id)?.state, "finished");
            assert_eq!(
                db.get("/a", &cron.id)?.next_at,
                Some(millis("2027-03-28T06:00:00Z"))
            );
            Ok((once.id, cron.id))
        })
        .await
        .unwrap();
    drop(database);
    Database::new(tmp.path())
        .access(move |db| {
            db.interrupt(late)?;
            assert!(db.claim(late, 20)?.is_empty(), "do not replay claimed work");
            // A deleted one-off reports the state it had, finished, and no runs.
            let deleted = db.delete("/a", &once_id)?;
            assert!(db.get("/a", &once_id).is_err());
            let change = deleted.change(ScheduleAction::Deleted, Vec::new(), Path::new("/c.jsonl"), late);
            let wire = crate::effects::schedule_to_proto(&change);
            use crate::proto::bruh::web::v1::schedule::{Action, State};
            assert_eq!(
                (wire.action.as_known(), wire.state.as_known()),
                (Some(Action::Deleted), Some(State::Finished))
            );
            assert!(wire.next_at.as_option().is_none() && wire.upcoming.is_empty());
            let errors = db.history(
                Some("/a"),
                None,
                true,
                Page {
                    offset: 0,
                    limit: 1,
                },
            )?;
            assert_eq!(errors["nextOffset"], 1);
            assert_eq!(errors["runs"][0]["status"], "interrupted");
            assert_eq!(
                db.history(Some("/b"), Some(&once_id), false, Page::default())?["runs"],
                json!([])
            );
            assert_eq!(
                db.history(Some("/a"), Some(&once_id), true, Page::default())?["runs"][0]["scheduleId"],
                once_id
            );
            let (_, pause) = db.update(
                "/a",
                &cron_id,
                Patch {
                    enabled: Some(false),
                    ..Default::default()
                },
                late,
            )?;
            assert_eq!(pause.state, "paused");
            assert!(db.claim(late + 2 * 3_600_000, 20)?.is_empty());
            let (_, next) = db.update(
                "/a",
                &cron_id,
                Patch {
                    enabled: Some(true),
                    ..Default::default()
                },
                late + 2 * 3_600_000,
            )?;
            assert_eq!(next.next_at, Some(millis("2027-03-28T08:00:00Z")));
            Ok(())
        })
        .await
        .unwrap();
}

/// What a call did to a schedule, as the card shows it: the action names the
/// state change, `changed` the fields, and a recurring one lists what follows.
#[tokio::test]
async fn a_change_says_what_holds_after_it() {
    let tmp = tempfile::tempdir().unwrap();
    let database = Database::new(tmp.path());
    let now = millis("2027-03-28T00:00:00Z");
    let source = tmp.path().join("conversation.jsonl");
    let tmp_dir = tmp.path().to_owned();
    database
        .access(move |db| {
            let mut hourly = definition("Hourly", cron("0 * * * *", "UTC"));
            hourly.journal = Some("conversation".into());
            let job = db.create("/a".into(), hourly, now)?;
            let created = job.change(ScheduleAction::Created, Vec::new(), &source, now);
            assert_eq!(created.target, ScheduleTarget::This);
            assert_eq!(created.next_at, Some(millis("2027-03-28T01:00:00Z")));
            assert_eq!(
                created.upcoming,
                ["02:00", "03:00", "04:00"].map(|t| millis(&format!("2027-03-28T{t}:00Z")))
            );
            let update = |db: &mut db::Db, patch| -> anyhow::Result<ScheduleChange> {
                let (before, after) = db.update("/a", &job.id, patch, now)?;
                Ok(after.updated_from(&before, &source, now))
            };
            let paused = update(
                db,
                Patch {
                    enabled: Some(false),
                    message: Some("Check the deploy".into()),
                    ..Default::default()
                },
            )?;
            assert_eq!(paused.action, ScheduleAction::Paused);
            assert_eq!(paused.changed, [ScheduleField::Message]);
            assert_eq!(
                (paused.state, paused.next_at),
                (ScheduleState::Paused, None)
            );
            assert!(paused.upcoming.is_empty());
            let resumed = update(
                db,
                Patch {
                    enabled: Some(true),
                    ..Default::default()
                },
            )?;
            assert_eq!(resumed.action, ScheduleAction::Resumed);
            assert!(resumed.changed.is_empty());
            let renamed = update(
                db,
                Patch {
                    name: Some("Every hour".into()),
                    journal: Some(None),
                    ..Default::default()
                },
            )?;
            assert_eq!(renamed.action, ScheduleAction::Updated);
            assert_eq!(
                renamed.changed,
                [ScheduleField::Name, ScheduleField::Target]
            );
            assert_eq!(renamed.target, ScheduleTarget::New);
            let was = renamed.previous.expect("what it was");
            assert_eq!(
                (was.name.as_str(), was.target),
                ("Hourly", ScheduleTarget::This)
            );
            assert!(resumed.previous.is_none());
            // Another saved conversation is named by its sessions handle.
            let mut other = definition("Elsewhere", cron("0 9 * * *", "UTC"));
            other.journal = Some("other".into());
            let other = db.create("/a".into(), other, now)?;
            assert_eq!(
                other
                    .change(ScheduleAction::Created, Vec::new(), &source, now)
                    .target,
                ScheduleTarget::Session(session_handle(&tmp_dir.join("other.jsonl")))
            );
            // A one-off that ran, given a new time, is resumed: from → to.
            let one = db.create(
                "/a".into(),
                definition("Once", once("2027-03-28T01:00:00Z")),
                now,
            )?;
            db.claim(millis("2027-03-28T01:00:00Z"), 20)?;
            assert_eq!(db.get("/a", &one.id)?.state, "finished");
            let (before, after) = db.update(
                "/a",
                &one.id,
                Patch {
                    timing: Some(once("2027-03-29T01:00:00+02:00")),
                    ..Default::default()
                },
                millis("2027-03-28T02:00:00Z"),
            )?;
            let rearmed = after.updated_from(&before, &source, millis("2027-03-28T02:00:00Z"));
            assert_eq!(rearmed.action, ScheduleAction::Resumed);
            assert_eq!(rearmed.changed, [ScheduleField::Timing]);
            assert_eq!(
                rearmed.previous.unwrap().timing,
                ScheduleCalendar::At("2027-03-28T01:00:00Z".into())
            );
            assert_eq!(
                rearmed.timing,
                ScheduleCalendar::At("2027-03-29T01:00:00+02:00".into())
            );
            assert_eq!(rearmed.next_at, Some(millis("2027-03-28T23:00:00Z")));
            Ok(())
        })
        .await
        .unwrap();
}

#[test]
fn a_time_no_timestamp_holds_is_refused() {
    assert!(once("9999-12-31T23:59:59-01:00").next(0).is_err());
    assert!(once("9999-12-31T22:59:59-01:00").next(0).is_ok());
}

/// The same timing again owes the run it owed: an overdue cron keeps its due
/// run, and the card's following runs count from now, not from that run.
#[tokio::test]
async fn resubmitting_the_same_timing_keeps_an_overdue_run() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("conversation.jsonl");
    let start = millis("2027-03-28T12:00:00Z");
    Database::new(tmp.path())
        .access(move |db| {
            let job = db.create(
                "/a".into(),
                definition("Minutely", cron("* * * * *", "UTC")),
                start,
            )?;
            assert_eq!(job.next_at, Some(start + 60_000));
            let late = start + 5 * 60_000 + 30_000;
            let (before, after) = db.update(
                "/a",
                &job.id,
                Patch {
                    timing: Some(cron("* * * * *", "UTC")),
                    ..Default::default()
                },
                late,
            )?;
            assert_eq!(after.next_at, Some(start + 60_000), "the owed run stays");
            let change = after.updated_from(&before, &source, late);
            assert_eq!(change.action, ScheduleAction::Updated);
            assert!(change.changed.is_empty());
            assert_eq!(change.next_at, Some(start + 60_000));
            // The ones after it count from now: 12:01 is owed, 12:02 to 12:05 are not.
            assert_eq!(change.upcoming, [6, 7, 8].map(|m| start + m * 60_000));
            Ok(())
        })
        .await
        .unwrap();
}

/// Holds an uncommitted rename to "Second" on another connection, runs
/// `work` on the scheduler's connection, commits only once `work` waits on
/// that lock, and returns what `work` returned.
async fn against_a_held_rename<T: Send + 'static>(
    tmp: &tempfile::TempDir,
    database: &Database,
    id: &str,
    work: impl FnOnce(&mut db::Db) -> anyhow::Result<T> + Send + 'static,
) -> T {
    use std::sync::atomic::Ordering;
    let other = rusqlite::Connection::open(tmp.path().join(".schedules/jobs.sqlite3")).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let renamed = serde_json::to_string(&definition("Second", cron("0 * * * *", "UTC"))).unwrap();
    other
        .execute(
            "UPDATE jobs SET definition=? WHERE id=?",
            rusqlite::params![renamed, id],
        )
        .unwrap();
    db::tests_busy::CONTENDED.store(false, Ordering::SeqCst);
    let running = tokio::spawn({
        let database = database.clone();
        async move {
            database
                .access(move |db| {
                    db.signal_contention();
                    work(db)
                })
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !db::tests_busy::CONTENDED.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the work reaches the held lock");
    assert!(
        !running.is_finished(),
        "the work waits for the other writer"
    );
    other.execute_batch("COMMIT").unwrap();
    running.await.unwrap().unwrap()
}

/// Another writer's change lands before or after an update or a deletion,
/// never between its before and after: each reports what it replaced.
#[tokio::test]
async fn changes_report_what_they_replaced_even_with_another_writer() {
    let tmp = tempfile::tempdir().unwrap();
    let database = Database::new(tmp.path());
    let now = millis("2027-03-28T00:00:00Z");
    let create = |name: &'static str| {
        let database = database.clone();
        async move {
            database
                .access(move |db| {
                    Ok(db
                        .create("/a".into(), definition(name, cron("0 * * * *", "UTC")), now)?
                        .id)
                })
                .await
                .unwrap()
        }
    };
    let updated = create("First").await;
    let (before, after) = against_a_held_rename(&tmp, &database, &updated, {
        let id = updated.clone();
        move |db| {
            db.update(
                "/a",
                &id,
                Patch {
                    name: Some("Third".into()),
                    ..Default::default()
                },
                now,
            )
        }
    })
    .await;
    assert_eq!(
        (
            before.definition.name.as_str(),
            after.definition.name.as_str()
        ),
        ("Second", "Third")
    );
    let deleted = create("First").await;
    let gone = against_a_held_rename(&tmp, &database, &deleted, {
        let id = deleted.clone();
        move |db| db.delete("/a", &id)
    })
    .await;
    assert_eq!(gone.definition.name, "Second");
    let id = deleted.clone();
    assert!(database.access(move |db| db.get("/a", &id)).await.is_err());
}
