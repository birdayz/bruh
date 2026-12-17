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
            db.delete("/a", &once_id)?;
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
            let pause = db.update(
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
            let next = db.update(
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
            let created = job.change(ScheduleAction::Created, Vec::new(), &source);
            assert_eq!(created.target, ScheduleTarget::This);
            assert_eq!(created.next_at, Some(millis("2027-03-28T01:00:00Z")));
            assert_eq!(
                created.upcoming,
                ["02:00", "03:00", "04:00"].map(|t| millis(&format!("2027-03-28T{t}:00Z")))
            );
            let update = |db: &mut db::Db, patch| -> anyhow::Result<ScheduleChange> {
                let (before, after) = db.update_from("/a", &job.id, patch, now)?;
                Ok(after.updated_from(&before, &source))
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
                    .change(ScheduleAction::Created, Vec::new(), &source)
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
            let (before, after) = db.update_from(
                "/a",
                &one.id,
                Patch {
                    timing: Some(once("2027-03-29T01:00:00+02:00")),
                    ..Default::default()
                },
                millis("2027-03-28T02:00:00Z"),
            )?;
            let rearmed = after.updated_from(&before, &source);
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
