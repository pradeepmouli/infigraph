//! Runs the Claude Code enforcement hook (`infigraph-enforce.sh`) the way
//! Claude Code does -- a tool call as JSON on stdin, a deny or a changed tool
//! input as JSON on stdout -- to hold what it does with a search (the Grep
//! tool is denied over indexed code; a `grep`/`rg` in Bash never is, and one
//! over the tree is rewritten into `infigraph grep`) and the two checks it
//! makes on a file path to what they say:
//!
//! * a Read of source code is denied, a Read of anything else is not;
//! * a Write/Edit of a *test* in the project is denied until
//!   `generate_test_context` has been called. A test is named by its path
//!   components, so a file that merely has "test" inside a longer word
//!   (`vitest_json_flag.md`, `contests/`) is not one, and neither is a file
//!   outside the project.

#![cfg(unix)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn hook() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("resources/integrations/claude-code/.claude/hooks/infigraph-enforce.sh")
}

fn have(tool: &str) -> bool {
    Command::new(tool).arg("--version").output().is_ok()
}

/// What the hook answered.
#[derive(Debug, PartialEq)]
enum Answer {
    /// Nothing: the call runs as written.
    AsWritten,
    Denied(String),
    /// A Bash call's command, changed.
    Rewritten(String),
}

/// A project (with `.infigraph/`), a `pgrep` that says an MCP server is
/// running (the hook allows everything when none is) and the `infigraph` this
/// crate builds on `PATH`.
struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    bin: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        let root = top.join("project");
        std::fs::create_dir_all(root.join(".infigraph")).unwrap();
        let bin = top.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let pgrep = bin.join("pgrep");
        std::fs::write(&pgrep, "#!/bin/sh\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&pgrep, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_infigraph"), bin.join("infigraph")).unwrap();
        Fixture {
            _dir: dir,
            root,
            bin,
        }
    }

    /// `PATH` with the fixture's `pgrep` and `infigraph` first.
    fn path(&self) -> String {
        format!(
            "{}:{}",
            self.bin.display(),
            std::env::var("PATH").unwrap_or_default()
        )
    }

    /// Whether the hook denies a tool call given as the JSON Claude Code
    /// sends it (`cwd` is added).
    fn denies_input(&self, input: serde_json::Value) -> bool {
        matches!(self.answer(input), Answer::Denied(_))
    }

    /// What the hook answers to a tool call given as the JSON Claude Code
    /// sends it (`cwd` is added).
    fn answer(&self, mut input: serde_json::Value) -> Answer {
        input["cwd"] = serde_json::json!(self.root);
        let path = self.path();
        let mut child = Command::new("bash")
            .arg(hook())
            .current_dir(&self.root)
            .env("PATH", path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let out = String::from_utf8_lossy(&out.stdout);
        if out.trim().is_empty() {
            return Answer::AsWritten;
        }
        let decision: serde_json::Value = serde_json::from_str(&out).expect("the hook prints JSON");
        let decision = &decision["hookSpecificOutput"];
        match decision["permissionDecision"].as_str() {
            Some("deny") => Answer::Denied(
                decision["permissionDecisionReason"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            ),
            // A rewrite carries no decision of its own: the changed command
            // goes through the session's permission rules like any other.
            None => {
                // `updatedInput` replaces the whole input: the rest is kept.
                assert_eq!(decision["updatedInput"]["description"], "kept", "{out}");
                Answer::Rewritten(
                    decision["updatedInput"]["command"]
                        .as_str()
                        .expect("a changed command")
                        .to_string(),
                )
            }
            other => panic!("unexpected permission decision {other:?}: {out}"),
        }
    }

    /// Whether the hook denies `tool` on `file`.
    fn denies(&self, tool: &str, file: &Path) -> bool {
        self.denies_input(serde_json::json!({
            "tool_name": tool,
            "tool_input": { "file_path": file },
        }))
    }

    /// What the hook answers to a Bash call of `command`.
    fn bash(&self, command: &str) -> Answer {
        self.answer(serde_json::json!({
            "tool_name": "Bash",
            "tool_input": { "command": command, "description": "kept" },
        }))
    }

    fn grep_tool_denied(&self, input: serde_json::Value) -> bool {
        self.denies_input(serde_json::json!({ "tool_name": "Grep", "tool_input": input }))
    }

    /// The files the search cases name.
    fn with_search_files(self) -> Self {
        for (rel, text) in [
            ("src/main.rs", "fn main() {}\n"),
            ("README.md", "# hi\n"),
            ("Cargo.toml", "[p]\n"),
            ("package.json", "{}\n"),
            ("docs/a.md", "x\n"),
            ("node_modules/x/index.js", "x\n"),
        ] {
            let path = self.root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        self
    }

    fn write_denied(&self, rel: &str) -> bool {
        self.denies("Write", &self.root.join(rel))
    }
}

#[test]
fn a_test_is_named_by_its_path_components_and_only_inside_the_project() {
    if !have("jq") {
        eprintln!("skipped: jq is not installed");
        return;
    }
    let f = Fixture::new();

    // Tests: held to generate_test_context.
    for rel in [
        "tests/helper.rs",
        "src/foo.test.ts",
        "src/foo_test.go",
        "src/test_utils.py",
        "src/foo_spec.rb",
        "src/foo.spec.js",
        "src/__tests__/foo.js",
        "features/login.feature",
    ] {
        assert!(f.write_denied(rel), "{rel} is a test and was not held");
    }

    // Not tests: a longer word that contains "test", a non-code file, a
    // directory that only ends in "tests".
    for rel in [
        "docs/feedback_vitest_json_flag_takes_next_arg.md",
        "src/contests/x.md",
        "src/contests/x.rs",
        "tests/README.md",
        "src/latest_results.rs",
        "src/main.rs",
    ] {
        assert!(!f.write_denied(rel), "{rel} is not a test and was held");
    }

    // A memory note outside any project, named like the one that was caught.
    let outside = f
        .root
        .parent()
        .unwrap()
        .join("memory/feedback_vitest_json_flag_takes_next_arg.md");
    assert!(
        !f.denies("Write", &outside),
        "a file outside the project is not held"
    );
}

#[test]
fn a_fresh_generate_test_context_sentinel_lets_a_test_through() {
    if !have("jq") {
        eprintln!("skipped: jq is not installed");
        return;
    }
    let f = Fixture::new();
    assert!(f.write_denied("tests/helper.rs"));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    std::fs::write(
        f.root.join(".infigraph/.test-context-called"),
        now.to_string(),
    )
    .unwrap();
    assert!(!f.write_denied("tests/helper.rs"));
}

#[test]
fn a_read_is_denied_for_source_code_and_allowed_for_everything_else() {
    if !have("jq") {
        eprintln!("skipped: jq is not installed");
        return;
    }
    let f = Fixture::new();
    for rel in ["src/main.rs", "Makefile", "tests/helper.rs"] {
        assert!(f.denies("Read", &f.root.join(rel)), "{rel} is code");
    }
    for rel in [
        "README.md",
        "Cargo.toml",
        "docs/notes.md",
        "tests/README.md",
    ] {
        assert!(!f.denies("Read", &f.root.join(rel)), "{rel} is not code");
    }
}

/// The checkout `git-ignores` `scratchpad/`, as sittir's does, and holds one
/// linked worktree with an index of its own (`scratchpad/wt-a`) and one
/// ignored directory with none (`scratchpad/notes`). The session's cwd is the
/// checkout, which is where Claude Code stays however a command changes
/// directory.
fn with_worktree(f: &Fixture) -> PathBuf {
    let git = |dir: &Path, args: &[&str]| {
        let ok = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?} in {}", dir.display());
    };
    git(&f.root, &["init", "-q"]);
    std::fs::write(f.root.join(".gitignore"), "scratchpad/\n").unwrap();
    let wt = f.root.join("scratchpad/wt-a");
    for rel in [
        "src/lib.rs",
        "tests/helper.rs",
        "README.md",
        "target/gen.rs",
    ] {
        let path = wt.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "fn f() {}\n").unwrap();
    }
    std::fs::create_dir_all(wt.join(".infigraph")).unwrap();
    git(&wt, &["init", "-q"]);
    std::fs::write(wt.join(".gitignore"), "target/\n").unwrap();
    let notes = f.root.join("scratchpad/notes/scratch.rs");
    std::fs::create_dir_all(notes.parent().unwrap()).unwrap();
    std::fs::write(notes, "fn g() {}\n").unwrap();
    wt
}

/// A worktree the main checkout git-ignores is a project of its own: what the
/// hook holds in the checkout it holds there too, judged by the worktree's
/// own ignore rules, while an ignored directory with no index stays exempt.
#[test]
fn a_linked_worktree_with_its_own_index_is_held_like_the_project() {
    if !have("jq") || !have("git") {
        eprintln!("skipped: jq or git is not installed");
        return;
    }
    let f = Fixture::new();
    let wt = with_worktree(&f);

    // Source in the worktree: a Read is denied, a test is held.
    assert!(f.denies("Read", &wt.join("src/lib.rs")), "worktree code");
    assert!(
        f.denies("Write", &wt.join("tests/helper.rs")),
        "worktree test"
    );
    // Not code, or ignored by the worktree's own rules.
    assert!(!f.denies("Read", &wt.join("README.md")));
    assert!(
        !f.denies("Read", &wt.join("target/gen.rs")),
        "ignored in wt"
    );
    assert!(!f.denies("Read", &wt.join(".infigraph/x.rs")));
    // An ignored directory with no index of its own stays exempt.
    assert!(!f.denies("Read", &f.root.join("scratchpad/notes/scratch.rs")));
}

/// A search in the worktree, named by an absolute path or reached with a
/// leading `cd`, is answered like one in the project.
#[test]
fn a_search_in_a_linked_worktree_is_rewritten_like_one_in_the_project() {
    if !have("jq") || !have("git") {
        eprintln!("skipped: jq or git is not installed");
        return;
    }
    let f = Fixture::new();
    let wt = with_worktree(&f);
    let wt = wt.display();

    for cmd in [
        format!("grep -rn foo {wt}/src"),
        format!("cd {wt} && grep -rn foo ."),
        format!("cd '{wt}'; rg foo"),
        format!("cd {wt} && grep -rn foo src"),
    ] {
        match f.bash(&cmd) {
            Answer::Rewritten(new) => {
                assert!(new.contains("infigraph grep"), "{cmd} -> {new}");
                assert!(!new.contains("&& grep") && !new.contains("; rg"), "{new}");
            }
            other => panic!("{cmd} should be rewritten, got {other:?}"),
        }
    }
    // Where the ignored directory has no index, and in a directory the
    // worktree itself ignores, a search runs as written.
    for cmd in [
        "grep -rn foo scratchpad/notes".to_string(),
        format!("cd {wt} && grep -rn foo target"),
        "cd $SOMEWHERE && grep -rn foo scratchpad/notes".to_string(),
    ] {
        assert_eq!(f.bash(&cmd), Answer::AsWritten, "{cmd}");
    }
    // `find -name` over the worktree is denied like one over the project.
    assert!(matches!(
        f.bash(&format!("find {wt}/src -name '*.rs'")),
        Answer::Denied(_)
    ));
}

/// A grep, rg or Grep-tool call is denied only where it can reach source code
/// infigraph indexes: a source file or a directory inside the project, the
/// project tree by default, or a target the hook cannot determine. Docs,
/// configs, files outside the project, ignored directories and stdin are not
/// denied.
/// `infigraph grep --like <tool> --` in place of the command word.
fn via(tool: &str) -> String {
    format!("infigraph grep --like {tool} --")
}

/// A `grep`/`rg` in Bash is never denied. One over the tree of indexed code,
/// whose answer the agent reads and `infigraph grep` gives exactly, is
/// rewritten; every other runs as written.
#[test]
fn a_bash_search_is_never_denied_and_a_tree_search_of_code_is_rewritten() {
    if !have("jq") {
        eprintln!("skipped: jq is not installed");
        return;
    }
    let f = Fixture::new().with_search_files();
    let (grep, rg) = (via("grep"), via("rg"));

    // Rewritten: (the command, the same with its searches answered here).
    let rewritten: &[(&str, String)] = &[
        // A directory, the project tree.
        ("grep -r foo .", format!("{grep} -r foo .")),
        ("grep -rn foo docs", format!("{grep} -rn foo docs")),
        (
            "grep -rn foo not_there",
            format!("{grep} -rn foo not_there"),
        ),
        ("rg foo", format!("{rg} foo")),
        ("rg foo README.md src/", format!("{rg} foo README.md src/")),
        ("rg -g \"*\" foo", format!("{rg} -g \"*\" foo")),
        ("rg -t rust foo", format!("{rg} -t rust foo")),
        // Quoting is left exactly as written: only the command word changes.
        (
            "grep -rn \"foo bar\" src --include='*.rs'",
            format!("{grep} -rn \"foo bar\" src --include='*.rs'"),
        ),
        (
            "rg -n 'it'\"'\"'s' src",
            format!("{rg} -n 'it'\"'\"'s' src"),
        ),
        (
            "rg -n \"é×\" src; rg ü src",
            format!("{rg} -n \"é×\" src; {rg} ü src"),
        ),
        // Output the agent reads: straight, or through head, tail and cut.
        (
            "rg -n foo src | head -20",
            format!("{rg} -n foo src | head -20"),
        ),
        (
            "rg -n foo src 2>/dev/null | cut -c1-200 | tail -5",
            format!("{rg} -n foo src 2>/dev/null | cut -c1-200 | tail -5"),
        ),
        ("rg -n foo src 2>&1", format!("{rg} -n foo src 2>&1")),
        (
            "rg -n foo src |\n  head -3",
            format!("{rg} -n foo src |\n  head -3"),
        ),
        ("rg -n foo \\\n  src", format!("{rg} -n foo \\\n  src")),
        // Each search of a longer command by itself; the rest untouched.
        (
            "cd sub && rg -n foo src; echo \"rg foo\"; grep -rn bar . || true",
            format!("cd sub && {rg} -n foo src; echo \"rg foo\"; {grep} -rn bar . || true"),
        ),
        (
            "grep foo README.md; rg foo; grep foo src/main.rs",
            format!("grep foo README.md; {rg} foo; grep foo src/main.rs"),
        ),
        (
            "cat <<EOF\nrg foo src\nEOF\nrg -n foo src",
            format!("cat <<EOF\nrg foo src\nEOF\n{rg} -n foo src"),
        ),
        (
            "INFIGRAPH_GREP_ALL=1 rg -n foo src",
            format!("INFIGRAPH_GREP_ALL=1 {rg} -n foo src"),
        ),
        ("time rg foo src", format!("time {rg} foo src")),
    ];
    for (command, expected) in rewritten {
        assert_eq!(
            f.bash(command),
            Answer::Rewritten(expected.clone()),
            "`{command}`"
        );
    }

    let as_written: &[&str] = &[
        // Non-code targets, outside the project, ignored, stdin.
        "grep -n foo README.md",
        "grep foo Cargo.toml",
        "rg foo package.json",
        "grep -rn foo docs/a.md",
        "grep foo /etc/hosts",
        "grep foo ~/.zshrc",
        "grep -r foo node_modules",
        "cat README.md | grep foo",
        "git log --oneline | rg fix",
        "grep foo < README.md",
        "grep foo <<EOF\nline\nEOF",
        "grep -e foo -e bar README.md",
        "grep -A 3 foo README.md",
        "grep foo README.md > /tmp/out",
        "grep foo README.md 2>&1",
        // A glob, include or type that holds it to non-code.
        "grep -r --include=*.md foo docs",
        "grep -r --include=*.md foo not_there",
        "rg -g \"*.md\" foo",
        "rg -t md foo",
        "git grep foo -- '*.md'",
        // A command word that is not a search.
        "echo grep is great",
        "gh issue create --title \"grep is blocked\"",
        "cargo build --release",
        "",
        // Named files: their lines are a read, not a search of the tree.
        "grep foo src/main.rs",
        "grep \"foo bar\" src/main.rs",
        "grep foo README.md src/main.rs",
        "rg -n foo src/main.rs",
        "grep foo < src/main.rs",
        // Output another command parses, a file, a substitution, a subshell.
        "rg -n foo src | wc -l",
        "rg -l foo src | xargs sed -i s/a/b/",
        "rg -n foo src | head -5 | sort",
        "rg -n foo src \\\n  | wc -l",
        "rg -n foo src > /tmp/out",
        "rg -n foo src &> /tmp/out",
        "for f in $(rg -l foo src); do echo \"$f\"; done",
        "(rg -n foo src)",
        // Arguments `infigraph grep` does not answer exactly.
        "grep -rn -A 3 foo src",
        "grep -rvn foo src",
        "rg -U foo src",
        "rg -tmd foo",
        "grep -rn '\\(a\\)\\1' src",
        "grep -rn \"multi\nline\" src",
        // Not a plain grep or rg: a path, another tool, a wrapper.
        "/usr/bin/grep -rn foo src",
        "git grep foo",
        "git grep foo -- src/",
        "ls | xargs grep foo",
        // Targets the hook cannot determine.
        "grep foo \"$FILE\"",
        "grep -rn foo \"$DIR\"",
        "grep foo {README.md,src/main.rs}",
        "grep foo src/{a,b}.rs",
        "grep foo < {README.md,src/main.rs}",
        "grep foo $(ls)",
        "grep foo \"src/main.rs",
        "for f in a b; do grep -n foo \"$f\"; done",
        // The pattern is not a target, quoted or not.
        "grep 'a{2}' README.md",
        "grep a{2} README.md",
        // A process substitution is another command's output, like a pipe.
        "grep foo <(cat src/main.rs)",
    ];
    for command in as_written {
        assert_eq!(f.bash(command), Answer::AsWritten, "`{command}`");
    }
}

/// The rewritten command, run by the shell where the agent's would have run,
/// prints what the grep would have: the same lines, the same exit status.
#[test]
fn a_rewritten_search_prints_what_the_grep_would_have() {
    if !have("jq") {
        return;
    }
    let f = Fixture::new().with_search_files();
    std::fs::write(f.root.join("src/lib.rs"), "fn one() {}\nfn two() {}\n").unwrap();
    let run = |command: &str| {
        let Answer::Rewritten(rewritten) = f.bash(command) else {
            panic!("`{command}` was not rewritten");
        };
        let out = Command::new("bash")
            .arg("-c")
            .arg(&rewritten)
            .current_dir(&f.root)
            .env("PATH", f.path())
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    };

    let (status, out, err) = run("rg -n 'fn (one|main)' src");
    assert_eq!(
        (status, out.as_str(), err.as_str()),
        (
            Some(0),
            "src/lib.rs:1:fn one() {}\nsrc/main.rs:1:fn main() {}\n",
            ""
        )
    );
    // A basic pattern, in grep's own dialect; what `grep -r` would also have
    // searched and this does not is said once.
    let (status, out, err) = run("grep -rn 'fn \\(one\\|two\\)' . | head -1");
    assert_eq!(
        (status, out.as_str()),
        (Some(0), "src/lib.rs:1:fn one() {}\n")
    );
    assert!(
        err.contains("hidden and ignored files were not searched"),
        "{err}"
    );
    let (status, out, _) = run("rg -l fn");
    assert_eq!(
        (status, out.as_str()),
        (Some(0), "src/lib.rs\nsrc/main.rs\n")
    );
    // No match: grep's exit status, so `|| echo none` still works.
    let (status, out, _) = run("rg -n absent src || echo none");
    assert_eq!((status, out.as_str()), (Some(0), "none\n"));
}

/// Without `infigraph` on `PATH` (or with one too old to have `grep`) there
/// is nothing to rewrite into: the search runs as written, not denied.
#[test]
fn without_infigraph_on_path_a_search_runs_as_written() {
    if !have("jq") {
        return;
    }
    let f = Fixture::new().with_search_files();
    std::fs::remove_file(f.bin.join("infigraph")).unwrap();
    if have("infigraph") {
        eprintln!("skipped: an infigraph is installed on this machine");
        return;
    }
    assert_eq!(f.bash("rg foo"), Answer::AsWritten);
    std::fs::write(f.bin.join("infigraph"), "#!/bin/sh\nexit 2\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        f.bin.join("infigraph"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    assert_eq!(f.bash("rg foo"), Answer::AsWritten);
}

/// The Grep tool cannot be rewritten into another tool: over indexed code it
/// is denied, unless it names files only.
#[test]
fn the_grep_tool_is_denied_only_over_a_tree_that_can_hold_source_code() {
    if !have("jq") {
        return;
    }
    let f = Fixture::new().with_search_files();
    let grep_tool_cases: &[(bool, serde_json::Value)] = &[
        (
            false,
            serde_json::json!({"pattern": "foo", "path": "README.md"}),
        ),
        (false, serde_json::json!({"pattern": "foo", "glob": "*.md"})),
        (false, serde_json::json!({"pattern": "foo", "type": "md"})),
        (false, serde_json::json!({"pattern": "foo", "path": "/etc"})),
        // A named source file: its lines are a read.
        (
            false,
            serde_json::json!({"pattern": "foo", "path": "src/main.rs"}),
        ),
        (true, serde_json::json!({"pattern": "foo"})),
        (true, serde_json::json!({"pattern": "foo", "path": "src"})),
        (true, serde_json::json!({"pattern": "foo", "type": "rust"})),
        (true, serde_json::json!({"pattern": "foo", "glob": "**/*"})),
    ];
    for (denied, input) in grep_tool_cases {
        assert_eq!(
            f.grep_tool_denied(input.clone()),
            *denied,
            "Grep {input} should be {}",
            if *denied { "denied" } else { "allowed" }
        );
    }
}

/// The denial still names the tool to use, and says what gets through.
#[test]
fn a_denied_search_names_the_tool_and_the_way_through() {
    if !have("jq") {
        return;
    }
    let f = Fixture::new().with_search_files();
    let Answer::Denied(reason) = f.answer(serde_json::json!({
        "tool_name": "Grep",
        "tool_input": { "pattern": "foo", "path": "src" },
    })) else {
        panic!("a Grep of a source directory is denied");
    };
    assert!(reason.contains("mcp__infigraph__search"), "{reason}");
    assert!(reason.contains("a search of named files"), "{reason}");
    assert!(reason.contains("do not work around this hook"), "{reason}");
}

/// The hook failing is not a denial: input it cannot read allows.
#[test]
fn input_the_hook_cannot_read_is_allowed() {
    if !have("jq") {
        return;
    }
    let f = Fixture::new();
    let mut child = Command::new("bash")
        .arg(hook())
        .env(
            "PATH",
            format!(
                "{}:{}",
                f.bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"not json at all")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(!String::from_utf8_lossy(&out.stdout).contains("deny"));
}

/// The ripgrep type names the hook treats as non-code are names, not
/// extensions, so they are listed once and held to the one list of what is
/// source: each, read as an extension, is not source by `is_source_code`.
#[test]
fn every_non_code_rg_type_is_not_source_by_is_source_code() {
    let text = std::fs::read_to_string(hook()).unwrap();
    let types = text
        .lines()
        .find_map(|l| l.strip_prefix("NON_CODE_RG_TYPES=\""))
        .and_then(|l| l.strip_suffix('"'))
        .expect("NON_CODE_RG_TYPES in the hook");
    assert!(!types.is_empty());
    let start = text.find("is_source_code() {").expect("is_source_code");
    let end = start + text[start..].find("\n}\n").unwrap() + 3;
    let function = &text[start..end];
    let script = format!(
        "{function}\nfor t in {types}; do is_source_code \"x.$t\" && echo \"$t\"; done; true"
    );
    let out = Command::new("bash").arg("-c").arg(script).output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "",
        "these ripgrep types name source code, so they cannot be non-code"
    );
}
