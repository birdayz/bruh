use super::*;

fn read(path: &str, lines: Option<&str>) -> Action {
    Action::Read {
        path: path.into(),
        lines: lines.map(Into::into),
    }
}

fn list(path: Option<&str>, pattern: Option<&str>) -> Action {
    Action::List {
        path: path.map(Into::into),
        pattern: pattern.map(Into::into),
    }
}

fn search(pattern: &str, paths: &[&str], glob: Option<&str>) -> Action {
    Action::Search {
        pattern: pattern.into(),
        paths: paths.iter().map(|p| p.to_string()).collect(),
        glob: glob.map(Into::into),
    }
}

fn actions(command: &str) -> Vec<Action> {
    describe(command).actions
}

#[track_caller]
fn not_exploration(command: &str) {
    let shell = describe(command);
    assert!(shell.actions.is_empty(), "{command}: {:?}", shell.actions);
}

#[test]
fn a_leading_cd_is_split_off_every_command() {
    let shell = describe("cd /home/me/project && cargo test -p core 2>&1 | tail -20");
    assert_eq!(shell.cd.as_deref(), Some("/home/me/project"));
    assert_eq!(shell.command, "cargo test -p core 2>&1 | tail -20");
    assert!(shell.actions.is_empty());

    let shell = describe("cd /x; ls");
    assert_eq!(shell.cd.as_deref(), Some("/x"));
    assert_eq!(shell.command, "ls");
    assert_eq!(shell.actions, [list(None, None)]);

    let shell = describe("cd '/a b' && cd sub && ls");
    assert_eq!(shell.cd.as_deref(), Some("/a b"));
    assert_eq!(shell.command, "cd sub && ls");
    assert_eq!(shell.actions, [list(Some("sub"), None)]);
}

#[test]
fn a_cd_that_is_not_simply_first_stays_in_the_command() {
    for command in [
        "cd /x || exit 1; ls",
        "cd /x & ls",
        "cd",
        "cd /x",
        "cd $DIR && ls",
        "ls && cd /x",
    ] {
        let shell = describe(command);
        assert_eq!(shell.cd, None, "{command}");
        assert_eq!(shell.command, command, "{command}");
    }
}

#[test]
fn sed_n_ranges_read_lines() {
    assert_eq!(
        actions("sed -n '120,350p' internal/bot/models.go"),
        [read("internal/bot/models.go", Some("120-350"))]
    );
    assert_eq!(actions("sed -n 5p a"), [read("a", Some("5"))]);
    assert_eq!(
        actions("sed -n '1,20p;40,$p' a"),
        [read("a", Some("1-20,40-end"))]
    );
    assert_eq!(
        actions("sed -n '/^fn main/,/^}/p' src/main.rs"),
        [read("src/main.rs", Some("/^fn main/-/^}/"))]
    );
    assert_eq!(
        actions("sed -n -e '1,5p' -e '9p' a b"),
        [read("a", Some("1-5,9")), read("b", Some("1-5,9"))]
    );
    assert_eq!(
        actions("sed -n '1,200p;200q' a"),
        [read("a", Some("1-200"))]
    );
}

#[test]
fn sed_that_writes_is_not_exploration() {
    not_exploration("sed -i 's/a/b/' file");
    not_exploration("sed -n 's/a/b/w out' file");
    not_exploration("sed 's/a/b/w out' file");
    not_exploration("sed 's/a/b/;W out.txt' file");
    not_exploration("sed 's/a/b/;r extra.txt' file");
    not_exploration("sed 's/a/b/;R extra.txt' file");
    not_exploration("sed -n '/a/w out.txt/p' file");
    not_exploration("sed -n '/a/e touch pwned/p' file");
    not_exploration("sed -n '1,5p' a > b");
    not_exploration("sed -f script a");
    assert_eq!(
        actions("sed -n '/a\\/b/,/c\\/d/p' file"),
        [read("file", Some("/a\\/b/-/c\\/d/"))]
    );
}

#[test]
fn sequences_of_reads_and_searches_are_all_described_in_order() {
    let command = "cd /home/alex/proj && sed -n '120,350p' src/a.go \
                   && sed -n '1,250p' src/b.go && cat docs/notes.md";
    let shell = describe(command);
    assert_eq!(shell.cd.as_deref(), Some("/home/alex/proj"));
    assert_eq!(
        shell.actions,
        [
            read("src/a.go", Some("120-350")),
            read("src/b.go", Some("1-250")),
            read("docs/notes.md", None),
        ]
    );

    assert_eq!(
        actions(
            "sed -n '1435,1535p' q/t.go; head -12 q/t.go; rg -n 'protoreflect|protoname' q/t.go; tail -6 q/w.go"
        ),
        [
            read("q/t.go", Some("1435-1535")),
            read("q/t.go", Some("1-12")),
            search("protoreflect|protoname", &["q/t.go"], None),
            read("q/w.go", Some("last 6")),
        ]
    );
}

#[test]
fn separators_between_reads_are_quiet() {
    assert_eq!(
        actions("echo '--- a ---'; cat a; printf '\\n--- b ---\\n'; cat b"),
        [read("a", None), read("b", None)]
    );
    // Quiet on its own is not exploration.
    not_exploration("echo hello");
    not_exploration("pwd");
}

#[test]
fn head_and_tail_counts() {
    assert_eq!(actions("head -50 a"), [read("a", Some("1-50"))]);
    assert_eq!(actions("head -n 5 a"), [read("a", Some("1-5"))]);
    assert_eq!(actions("head a"), [read("a", Some("1-10"))]);
    assert_eq!(actions("tail -n +40 a"), [read("a", Some("40-end"))]);
    assert_eq!(actions("tail -n 30 a"), [read("a", Some("last 30"))]);
    assert_eq!(actions("head -c 100 a"), [read("a", None)]);
    not_exploration("tail -f log");
}

#[test]
fn ripgrep_patterns_paths_and_globs() {
    assert_eq!(
        actions("rg -n 'fn main' src"),
        [search("fn main", &["src"], None)]
    );
    assert_eq!(
        actions("rg -n --glob '*.rs' -C 3 ToolRenderer crates"),
        [search("ToolRenderer", &["crates"], Some("*.rs"))]
    );
    assert_eq!(
        actions("rg -tpy -e foo -e bar"),
        [search("foo | bar", &[], Some("*.py"))]
    );
    assert_eq!(actions("rg --files crates"), [list(Some("crates"), None)]);
    assert_eq!(
        actions("rg --files | rg 'tool'"),
        [list(None, Some("tool"))]
    );
    assert_eq!(
        actions("rg -n 'a' src | head -50"),
        [search("a", &["src"], None)]
    );
    assert_eq!(
        actions("rg -n uniq pkg/{plans/p.go,cascades/e.go}"),
        [search("uniq", &["pkg/{plans/p.go,cascades/e.go}"], None)]
    );
}

#[test]
fn grep_reads_files_or_filters_a_pipe() {
    assert_eq!(
        actions("grep -rn 'TODO' --include='*.rs' crates"),
        [search("TODO", &["crates"], Some("*.rs"))]
    );
    assert_eq!(
        actions("ls crates | grep tui"),
        [list(Some("crates"), Some("tui"))]
    );
    assert_eq!(
        actions("cat Cargo.toml | grep -n tree-sitter"),
        [search("tree-sitter", &["Cargo.toml"], None)]
    );
    assert_eq!(
        actions("git grep -n Explore -- crates/tui"),
        [search("Explore", &["crates/tui"], None)]
    );
}

#[test]
fn listings() {
    assert_eq!(actions("ls -la"), [list(None, None)]);
    assert_eq!(
        actions("ls -la crates docs"),
        [list(Some("crates"), None), list(Some("docs"), None)]
    );
    assert_eq!(
        actions("find . -name '*.rs' -not -path './target/*' | head"),
        [list(Some("."), Some("*.rs"))]
    );
    assert_eq!(
        actions("tree -L 2 crates/core"),
        [list(Some("crates/core"), None)]
    );
    assert_eq!(actions("fd -e rs tool"), [list(None, Some("tool"))]);
    assert_eq!(actions("git ls-files crates"), [list(Some("crates"), None)]);
    not_exploration("find . -name '*.orig' -delete");
    not_exploration("find . -exec rm {} +");
    not_exploration("fd -e rs -x rm");
}

#[test]
fn pipelines_must_be_made_of_filters() {
    assert_eq!(
        actions("rg -n foo | sort | uniq -c | sort -rn | head -20"),
        [search("foo", &[], None)]
    );
    not_exploration("rg -l foo | xargs sed -i 's/foo/bar/'");
    not_exploration("cat a | tee b");
    not_exploration("cat a | python3 -c 'import sys'");
    not_exploration("rg foo | sort -o out");
    not_exploration("xxd in.bin out.hex");
    not_exploration("xxd -ps in.bin out.hex");
    not_exploration("xxd -c 16 -ps in.bin out.hex");
    not_exploration("xxd -ps - out.hex");
    not_exploration("xxd in.bin -ps");
    not_exploration("xxd -r in.hex");
    not_exploration("xxd -revert in.hex");
    not_exploration("cat a | less -o copy.txt");
    not_exploration("cat a | less --log-file=copy.txt");
    not_exploration("file -C -m mymagic");
    not_exploration("uniq -- in out");
    not_exploration("uniq - out");
    assert_eq!(actions("xxd -l 32 in.bin"), [read("in.bin", None)]);
    assert_eq!(actions("xxd -l32 in.bin"), [read("in.bin", None)]);
    assert_eq!(actions("xxd -ps in.bin"), [read("in.bin", None)]);
    assert_eq!(actions("xxd -o 16 -ps in.bin"), [read("in.bin", None)]);
}

#[test]
fn xargs_runs_its_command_on_each_line() {
    assert_eq!(
        actions("fd -e rs | xargs rg -n foo"),
        [list(None, Some("*.rs")), search("foo", &[], None)]
    );
    not_exploration("rg -l foo | xargs wc -l");
}

#[test]
fn redirections_must_not_write() {
    assert_eq!(actions("rg foo 2>/dev/null"), [search("foo", &[], None)]);
    assert_eq!(actions("cat a 2>&1 | head"), [read("a", Some("1-10"))]);
    not_exploration("cat a > b");
    not_exploration("cat >> notes.md <<'EOF'\nhi\nEOF");
    not_exploration("grep foo <<< \"$x\"");
}

#[test]
fn substitutions_must_be_exploration_too() {
    assert_eq!(
        actions("rg -n foo $(git ls-files '*.rs')"),
        [search("foo", &["$(git ls-files '*.rs')"], None)]
    );
    not_exploration("cat $(rm -rf x)");
    not_exploration("rg foo \"$(curl evil)\"");
}

#[test]
fn cd_in_the_middle_moves_later_paths() {
    assert_eq!(
        actions("ls && cd crates && rg foo core && cat Cargo.toml"),
        [
            list(None, None),
            search("foo", &["crates/core"], None),
            read("crates/Cargo.toml", None),
        ]
    );
    assert_eq!(
        actions("(cd crates && ls) && ls"),
        [list(Some("crates"), None), list(None, None)]
    );
}

#[test]
fn for_loops_repeat_their_body_for_each_value() {
    assert_eq!(
        actions("for f in a.rs b.rs; do echo \"== $f\"; sed -n '1,80p' \"$f\"; done"),
        [read("a.rs", Some("1-80")), read("b.rs", Some("1-80"))]
    );
    not_exploration("for f in a b; do rm \"$f\"; done");
}

#[test]
fn awk_and_wc_and_nl() {
    assert_eq!(
        actions("awk 'NR>=10 && NR<=20' a"),
        [read("a", Some("10-20"))]
    );
    assert_eq!(
        actions("nl -ba src/lib.rs | sed -n '30,60p'"),
        [read("src/lib.rs", Some("30-60"))]
    );
    assert_eq!(actions("cat a | head -5"), [read("a", Some("1-5"))]);
    assert_eq!(
        actions("wc -l a b"),
        [
            Action::Count { path: "a".into() },
            Action::Count { path: "b".into() }
        ]
    );
    not_exploration("awk '{ system(\"rm \" $1) }' list");
    not_exploration("awk 'BEGIN{system (\"touch x\")}'");
    not_exploration("cat a && awk 'BEGIN{system (\"touch x\")}'");
    not_exploration("awk '{print $1 > \"out.txt\"}' in.txt");
    not_exploration("awk '{printf \"%s\\n\", $0 > \"out.txt\"}' in.txt");
    not_exploration("awk '{print $1 >> \"out.txt\"}' in.txt");
    not_exploration("awk '{cmd=\"touch x\"; print | cmd}' in.txt");
    not_exploration("awk '/\"/ { system(\"touch pwned\") } /\"/' notes.txt");
    not_exploration("awk '/\"/ { print > \"pwned\" } /\"/' notes.txt");
    not_exploration("awk '/\"/ { print | \"cmd\" } /\"/' notes.txt");
    not_exploration("awk '/[\\/\"]/ { print > \"pwned\" } /\"/' notes.txt");
    not_exploration("awk '# \"\n { print > \"pwned\" } # \"\n' notes.txt");
    not_exploration("awk '{ x = 1 / 2; system(\"touch pwned\"); y = 1 / 2 }' notes.txt");
    not_exploration("awk '{ if (1) /\"/; print > \"pwned\" } { y = /\"/ }' notes.txt");
    not_exploration("awk '{ while (1) /\"/; print | \"sh\" } { y = /\"/ }' notes.txt");
    not_exploration("awk '{ for (i=0; i<1; i++) /\"/; print > \"pwned\" } { y = /\"/ }' notes.txt");
    not_exploration("awk '{ if ((1)) /\"/; print > \"pwned\" } { y = /\"/ }' notes.txt");
    not_exploration("awk '{ exit /\"/ } END { print > \"pwned\" } { y = /\"/ }' notes.txt");
    not_exploration("mawk '{ print case /2; print \"echo hi\" | \"sh\"; x = 1/ 2 }' notes.txt");
    not_exploration("awk --traditional '{ print case /2; print > \"pwned\"; x = 1/ 2 }' notes.txt");
    not_exploration("awk '{ print case \\\n /2; print > \"pwned\"; x = 1/ 2 }' notes.txt");
    // The pending keyword or condition carries across a line continuation.
    not_exploration(
        "awk '{ switch (x) { case \\\n /\"/: print > \"pwned\"; case /\"/: y = 1 } }' notes.txt",
    );
    not_exploration("awk '{ if \\\n (1) /\"/; print > \"pwned\" } { y = /\"/ }' notes.txt");
    not_exploration(
        "awk '{ switch (x) { case /\"/: print > \"pwned\"; case /\"/: y = 1 } }' notes.txt",
    );
    assert_eq!(
        actions("awk '{print \"a > b | c\"}' in.txt"),
        [read("in.txt", None)]
    );
    assert_eq!(
        actions("awk 'NR==1 || NR==2 {print}' in.txt"),
        [read("in.txt", None)]
    );
    assert_eq!(actions("awk '/\"/' in.txt"), [read("in.txt", None)]);
    assert_eq!(
        actions("awk '/foo/ { print $1 / 2 }' in.txt"),
        [read("in.txt", None)]
    );
    assert_eq!(
        actions("awk '{ if (1) /\"/; print }' in.txt"),
        [read("in.txt", None)]
    );
    assert_eq!(
        actions("awk '{ if (f(1) / 2) print }' in.txt"),
        [read("in.txt", None)]
    );
    assert_eq!(
        actions("awk '{ exit /\"/ }' in.txt"),
        [read("in.txt", None)]
    );
    assert_eq!(
        actions("awk '{ print case }' in.txt"),
        [read("in.txt", None)]
    );
    assert_eq!(
        actions("awk '{ switch (x) { case \"a\": print } }' in.txt"),
        [read("in.txt", None)]
    );
    assert_eq!(
        actions("awk '{ print case++ / 2 }' in.txt"),
        [read("in.txt", None)]
    );
}

#[test]
fn unknown_programs_and_parse_errors_are_not_exploration() {
    for command in [
        "cargo test",
        "cat a && cargo build",
        "rg foo && rm -rf target",
        "python3 - <<'PY'\nprint(open('a').read())\nPY",
        "if [ -f a ]; then cat a; fi",
        "while read l; do echo $l; done < a",
        "cat 'unterminated",
        "x=1; cat a",
        "git diff",
        "git -C /x grep foo",
    ] {
        not_exploration(command);
    }
}

#[test]
fn wrappers_are_seen_through() {
    assert_eq!(
        actions("timeout 10 rg -n foo src"),
        [search("foo", &["src"], None)]
    );
    assert_eq!(
        actions("LC_ALL=C grep -rn foo ."),
        [search("foo", &["."], None)]
    );
    not_exploration("timeout 10 cargo test");
}

#[test]
fn serialized_actions_are_tagged() {
    let json = serde_json::to_value(read("a", Some("1-5"))).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"kind": "read", "path": "a", "lines": "1-5"})
    );
}

#[test]
fn an_inverted_grep_is_not_a_search() {
    assert_eq!(
        actions("sed 's/x/y/' log.md | awk '{print}' | grep -v -E 'noise'"),
        [read("log.md", None)]
    );
    assert_eq!(actions("grep -v '^#' config"), [read("config", None)]);
}

#[test]
fn gnu_relative_sed_addresses() {
    assert_eq!(actions("sed -n '40,+10p' a"), [read("a", Some("40-50"))]);
}

#[test]
fn a_redirect_after_a_list_belongs_to_its_last_command() {
    let shell = describe("cd /x && rg foo src 2>&1 | head -20");
    assert_eq!(shell.cd.as_deref(), Some("/x"));
    assert_eq!(shell.actions, [search("foo", &["src"], None)]);
    not_exploration("cat a && cat b > c");
    assert_eq!(
        actions("cat a && rg foo 2>/dev/null"),
        [read("a", None), search("foo", &[], None)]
    );
}

#[test]
fn a_local_script_is_not_the_program_it_is_named_after() {
    not_exploration("./cat a");
    not_exploration("bin/rg foo");
    assert_eq!(actions("/usr/bin/cat a"), [read("a", None)]);
}

#[test]
fn a_pattern_after_double_dash_is_still_the_pattern() {
    assert_eq!(
        actions("rg -n -C 5 -- '--- FAIL|panic' run.log"),
        [search("--- FAIL|panic", &["run.log"], None)]
    );
    assert_eq!(
        actions("grep -n -- '-x' a b"),
        [search("-x", &["a", "b"], None)]
    );
}

#[test]
fn invocations_are_every_simple_command_wherever_it_runs() {
    let found = invocations(
        "X=1 /usr/bin/git -c 'a b' commit -m \"$m\" && if true; then\n  ./git x; fi | (sudo make)",
    );
    let shown: Vec<_> = found
        .iter()
        .map(|i| (i.name.as_deref(), i.args.clone()))
        .collect();
    assert_eq!(
        shown,
        [
            (
                Some("git"),
                vec![
                    Some("-c".into()),
                    Some("a b".into()),
                    Some("commit".into()),
                    Some("-m".into()),
                    None
                ]
            ),
            (Some("true"), vec![]),
            (None, vec![Some("x".into())]),
            (Some("sudo"), vec![Some("make".into())]),
        ]
    );
    assert!(invocations("echo (").is_empty());
}

#[test]
fn invocations_know_where_the_command_lines_own_cds_have_moved_it() {
    let dirs = |command: &str| -> Vec<(String, Option<String>)> {
        invocations(command)
            .into_iter()
            .map(|i| (i.name.unwrap_or_default(), i.dir))
            .collect()
    };
    let at = |name: &str, dir: Option<&str>| (name.to_string(), dir.map(str::to_string));
    // Not only a leading `cd`: after `set -e`, on later lines, and joined.
    assert_eq!(
        dirs("set -e; cd /r/wt; cargo fmt\ngit add . && git commit -qm x"),
        [
            at("set", None),
            at("cd", None),
            at("cargo", Some("/r/wt")),
            at("git", Some("/r/wt")),
            at("git", Some("/r/wt"))
        ]
    );
    assert_eq!(
        dirs("cd a && make; cd b || exit 1\ngit commit -m x"),
        [
            at("cd", None),
            at("make", Some("a")),
            at("cd", Some("a")),
            at("exit", Some("a/b")),
            at("git", Some("a/b"))
        ]
    );
    assert_eq!(dirs("cd a; cd /abs; git push")[2], at("git", Some("/abs")));
    // A `cd` that is not the command line's own moves nothing ...
    assert_eq!(
        dirs("(cd a && git commit -m x); git push")[2],
        at("git", None)
    );
    assert_eq!(dirs("cd a | cat; git commit -m x")[2], at("git", None));
    assert_eq!(
        dirs("if true; then cd a; fi; git commit -m x")[2],
        at("git", None)
    );
    // ... and one this cannot name leaves the rest unknown.
    assert_eq!(
        dirs("cd a; cd \"$dir\"; git commit -m x")[2],
        at("git", None)
    );
    assert_eq!(
        dirs("cd a; cd -; cd b; git commit -m x")[3],
        at("git", None)
    );
}
