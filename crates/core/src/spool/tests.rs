use super::*;

#[test]
fn a_call_id_is_one_safe_directory_name() {
    assert_eq!(dir_name("toolu_01-AbC"), "toolu_01-AbC");
    assert_eq!(dir_name("../etc/passwd"), "%2e%2e%2fetc%2fpasswd");
    assert_eq!(dir_name(""), "_");
    assert_ne!(dir_name("a/b"), dir_name("a%2fb"));
    let long = "x".repeat(500);
    let other = format!("{}y", "x".repeat(499));
    assert!(dir_name(&long).len() < 130);
    assert_ne!(dir_name(&long), dir_name(&other));
    assert!(!dir_name("a\0b\n").contains(['/', '\0', '\n']));
}

#[test]
fn a_spool_with_no_session_is_temporary() {
    let spool = Spool::for_call(&Journal::default()).unwrap();
    assert!(!spool.durable());
    let dir = spool.dir().to_path_buf();
    spool.prepare().unwrap();
    assert!(dir.join("stdout").exists());
    drop(spool);
    assert!(!dir.exists());
    // A journal without a call is no better.
    let journal = Journal::new(Some(Path::new("/nonexistent/s.jsonl")));
    assert!(!Spool::for_call(&journal).unwrap().durable());
}

#[test]
fn what_an_earlier_run_left_is_read_from_its_spool() {
    let dir = tempfile::tempdir().unwrap();
    let spool = dir.path().join("call");
    assert_eq!(found(&spool), Found::Fresh);
    std::fs::create_dir(&spool).unwrap();
    assert_eq!(found(&spool), Found::CutOff, "created, never started");
    std::fs::write(spool.join("pid"), "999999\n").unwrap();
    assert_eq!(found(&spool), Found::CutOff, "started, gone");
    std::fs::write(spool.join("exit"), "7\n").unwrap();
    assert_eq!(found(&spool), Found::Exited(7));
}

#[test]
fn collecting_removes_the_spools_of_answered_calls_only() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("s.jsonl");
    let calls = calls_dir(&journal);
    for (id, exit) in [("done", true), ("cut", false), ("open", false)] {
        let spool = calls.join(dir_name(id));
        std::fs::create_dir_all(&spool).unwrap();
        if exit {
            std::fs::write(spool.join("exit"), "0\n").unwrap();
        }
    }
    let removed = collect(&journal, &["done".into(), "cut".into(), "never".into()]);
    assert_eq!(removed, 2);
    assert!(calls.join("open").exists());
    assert!(!calls.join("done").exists());
    remove_all(&journal);
    assert!(!calls.exists());
}
