use super::*;

fn run(request: Request, cwd: &Path, files: &Files) -> Result<Response, Error> {
    run_local(request, cwd, files)
}

#[test]
fn opening_for_reading_reads_and_anything_that_can_change_a_file_writes() {
    let open = |flags| Request::Open {
        path: "f".into(),
        flags,
        mode: 0o666,
    };
    let access = |request: &Request| request.admissions()[0].0;
    assert_eq!(access(&open(libc::O_RDONLY)), Access::Read);
    for flags in [
        libc::O_WRONLY,
        libc::O_RDWR,
        libc::O_RDONLY | libc::O_CREAT,
        libc::O_RDONLY | libc::O_TRUNC,
        libc::O_RDONLY | libc::O_APPEND,
    ] {
        assert_eq!(access(&open(flags)), Access::Write, "{flags:#o}");
    }
    let copy = Request::CopyFile {
        from: "a".into(),
        to: "b".into(),
        flags: 0,
    };
    assert_eq!(
        copy.admissions(),
        [
            (Access::Read, Path::new("a")),
            (Access::Write, Path::new("b"))
        ]
    );
    assert!(
        Request::Read {
            fd: 3,
            length: 1,
            position: None
        }
        .admissions()
        .is_empty()
    );
}

#[test]
fn handles_read_and_write_relative_to_the_working_directory_and_close() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::default();
    let Response::Fd(fd) = run(
        Request::Open {
            path: "a.txt".into(),
            flags: libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
            mode: 0o644,
        },
        dir.path(),
        &files,
    )
    .unwrap() else {
        panic!("open returns a handle");
    };
    assert_eq!(fd, 3);
    assert_eq!(
        run(
            Request::Write {
                fd,
                data: b"hello world".to_vec(),
                position: None
            },
            dir.path(),
            &files
        )
        .unwrap(),
        Response::Count(11)
    );
    run(
        Request::Write {
            fd,
            data: b"W".to_vec(),
            position: Some(6),
        },
        dir.path(),
        &files,
    )
    .unwrap();
    run(Request::Close { fd }, dir.path(), &files).unwrap();
    assert_eq!(
        std::fs::read(dir.path().join("a.txt")).unwrap(),
        b"hello World"
    );
    let closed = run(Request::Close { fd }, dir.path(), &files).unwrap_err();
    assert!(
        matches!(
            closed,
            Error::Os {
                errno: libc::EBADF,
                syscall: "close",
                ..
            }
        ),
        "{closed:?}"
    );

    let Response::Fd(fd) = run(
        Request::Open {
            path: "a.txt".into(),
            flags: libc::O_RDONLY,
            mode: 0,
        },
        dir.path(),
        &files,
    )
    .unwrap() else {
        panic!("open returns a handle");
    };
    assert_eq!(
        run(
            Request::Read {
                fd,
                length: 5,
                position: None
            },
            dir.path(),
            &files
        )
        .unwrap(),
        Response::Bytes(b"hello".to_vec())
    );
    assert_eq!(
        run(
            Request::Read {
                fd,
                length: 100,
                position: None
            },
            dir.path(),
            &files
        )
        .unwrap(),
        Response::Bytes(b" World".to_vec())
    );
    assert_eq!(
        run(
            Request::Read {
                fd,
                length: 3,
                position: Some(1)
            },
            dir.path(),
            &files
        )
        .unwrap(),
        Response::Bytes(b"ell".to_vec())
    );
    let Response::Stat(stat) = run(Request::Fstat { fd }, dir.path(), &files).unwrap() else {
        panic!("fstat returns a stat");
    };
    assert_eq!(stat.size, 11);
    assert_eq!(stat.mode & 0o777, 0o644);
}

#[test]
fn duplicated_handles_share_offsets_and_survive_close_and_path_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::default();
    let Response::Fd(fd) = run(
        Request::Open {
            path: "output".into(),
            flags: libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC,
            mode: 0o600,
        },
        dir.path(),
        &files,
    )
    .unwrap() else {
        panic!("open returns a handle")
    };
    let weak = Arc::downgrade(&files.get(fd).unwrap());
    assert!(Request::Dup { fd }.admissions().is_empty());
    assert!(Request::Dup { fd }.changes().is_empty());
    let Response::Fd(duplicate) = run(Request::Dup { fd }, dir.path(), &files).unwrap() else {
        panic!("dup returns a handle")
    };
    assert_ne!(fd, duplicate);
    run(
        Request::Write {
            fd,
            data: b"parent".to_vec(),
            position: None,
        },
        dir.path(),
        &files,
    )
    .unwrap();
    run(Request::Close { fd }, dir.path(), &files).unwrap();
    assert_eq!(
        run(Request::Dup { fd }, dir.path(), &files).unwrap_err(),
        Error::Os {
            errno: libc::EBADF,
            syscall: "dup",
            path: None,
            dest: None
        },
    );
    std::fs::rename(dir.path().join("output"), dir.path().join("original")).unwrap();
    std::fs::write(dir.path().join("output"), b"replacement").unwrap();
    run(
        Request::Write {
            fd: duplicate,
            data: b"child".to_vec(),
            position: None,
        },
        dir.path(),
        &files,
    )
    .unwrap();
    assert_eq!(
        std::fs::read(dir.path().join("original")).unwrap(),
        b"parentchild"
    );
    assert_eq!(
        std::fs::read(dir.path().join("output")).unwrap(),
        b"replacement"
    );
    assert!(weak.upgrade().is_some());
    run(Request::Close { fd: duplicate }, dir.path(), &files).unwrap();
    assert!(
        weak.upgrade().is_none(),
        "last handle must release the open file"
    );
}

#[test]
fn duplicated_handles_keep_append_mode_and_cannot_cross_execution_tables() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::default();
    std::fs::write(dir.path().join("output"), b"prefix").unwrap();
    let Response::Fd(fd) = run(
        Request::Open {
            path: "output".into(),
            flags: libc::O_WRONLY | libc::O_APPEND,
            mode: 0,
        },
        dir.path(),
        &files,
    )
    .unwrap() else {
        panic!("open returns a handle")
    };
    let Response::Fd(duplicate) = run(Request::Dup { fd }, dir.path(), &files).unwrap() else {
        panic!("dup returns a handle")
    };
    let other = Files::default();
    assert!(matches!(
        run(Request::Dup { fd }, dir.path(), &other),
        Err(Error::Os {
            errno: libc::EBADF,
            ..
        })
    ));
    run(Request::Close { fd }, dir.path(), &files).unwrap();
    run(
        Request::Write {
            fd: duplicate,
            data: b"suffix".to_vec(),
            position: None,
        },
        dir.path(),
        &files,
    )
    .unwrap();
    assert_eq!(
        std::fs::read(dir.path().join("output")).unwrap(),
        b"prefixsuffix"
    );
    run(Request::Close { fd: duplicate }, dir.path(), &files).unwrap();
}

#[test]
fn errors_carry_errno_syscall_and_paths() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::default();
    let missing = run(
        Request::Stat {
            path: "nope".into(),
        },
        dir.path(),
        &files,
    )
    .unwrap_err();
    assert_eq!(
        missing,
        Error::Os {
            errno: libc::ENOENT,
            syscall: "stat",
            path: Some(b"nope".to_vec()),
            dest: None
        }
    );
    std::fs::write(dir.path().join("a"), "x").unwrap();
    let exists = run(
        Request::CopyFile {
            from: "a".into(),
            to: "a".into(),
            flags: 1,
        },
        dir.path(),
        &files,
    )
    .unwrap_err();
    assert_eq!(
        exists,
        Error::Os {
            errno: libc::EEXIST,
            syscall: "copyfile",
            path: Some(b"a".to_vec()),
            dest: Some(b"a".to_vec())
        }
    );
}

#[test]
fn directories_links_and_removal() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::default();
    let made = run(
        Request::Mkdir {
            path: "x/y/z".into(),
            mode: 0o755,
            recursive: true,
        },
        dir.path(),
        &files,
    )
    .unwrap();
    // As Node reports it: a prefix of the path as given, relative here.
    assert_eq!(made, Response::Path(b"x".to_vec()));
    assert_eq!(
        run(
            Request::Mkdir {
                path: "x/y".into(),
                mode: 0o755,
                recursive: true
            },
            dir.path(),
            &files
        )
        .unwrap(),
        Response::Nothing
    );
    run(
        Request::WriteFile {
            path: "x/f".into(),
            data: b"1".to_vec(),
            flags: libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
            mode: 0o644,
        },
        dir.path(),
        &files,
    )
    .unwrap();
    run(
        Request::Symlink {
            target: "f".into(),
            path: "x/l".into(),
        },
        dir.path(),
        &files,
    )
    .unwrap();
    assert_eq!(
        run(Request::ReadLink { path: "x/l".into() }, dir.path(), &files).unwrap(),
        Response::Path(b"f".to_vec())
    );
    let Response::Entries(mut entries) =
        run(Request::ReadDir { path: "x".into() }, dir.path(), &files).unwrap()
    else {
        panic!("readdir returns entries");
    };
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(
        entries,
        [
            Entry {
                name: b"f".to_vec(),
                kind: 1
            },
            Entry {
                name: b"l".to_vec(),
                kind: 3
            },
            Entry {
                name: b"y".to_vec(),
                kind: 2
            },
        ]
    );
    let Response::Path(temp) = run(
        Request::Mkdtemp {
            prefix: "x/tmp-".into(),
        },
        dir.path(),
        &files,
    )
    .unwrap() else {
        panic!("mkdtemp returns its path");
    };
    assert!(Path::new(std::str::from_utf8(&temp).unwrap()).is_dir());
    let refused = run(
        Request::Rm {
            path: "x".into(),
            recursive: false,
            force: false,
        },
        dir.path(),
        &files,
    )
    .unwrap_err();
    assert!(
        matches!(
            refused,
            Error::Os {
                errno: libc::EISDIR,
                ..
            }
        ),
        "{refused:?}"
    );
    run(
        Request::Rm {
            path: "x".into(),
            recursive: true,
            force: false,
        },
        dir.path(),
        &files,
    )
    .unwrap();
    assert!(!dir.path().join("x").exists());
    run(
        Request::Rm {
            path: "x".into(),
            recursive: true,
            force: true,
        },
        dir.path(),
        &files,
    )
    .unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_watch_reports_libuv_events_until_dropped() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("w")).unwrap();
    assert_eq!(
        Request::Watch { path: "w".into() }.admissions()[0].0,
        Access::Read
    );
    let missing = watch_local(Path::new("nope"), dir.path()).err().unwrap();
    assert_eq!(
        missing,
        Error::Os {
            errno: libc::ENOENT,
            syscall: "watch",
            path: Some(b"nope".to_vec()),
            dest: None
        }
    );
    let mut watch = watch_local(Path::new("w"), dir.path()).unwrap();
    std::fs::write(dir.path().join("w/f"), "x").unwrap();
    let first = tokio::time::timeout(std::time::Duration::from_secs(5), watch.events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        first,
        WatchEvent {
            rename: true,
            change: false,
            filename: Some(b"f".to_vec())
        }
    );
    let second = tokio::time::timeout(std::time::Duration::from_secs(5), watch.events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        second,
        WatchEvent {
            rename: false,
            change: true,
            filename: Some(b"f".to_vec())
        }
    );
    drop(watch);
}
