//! How many threads a SCIP indexer may start.
//!
//! An indexer is a program of its own that sizes itself to the machine, so the
//! budget in `infigraph_core::pools` does not reach it unless it is told. Each
//! one is told in its own way:
//!
//! | indexer | how | what it bounds |
//! |---|---|---|
//! | rust-analyzer | `CARGO_BUILD_JOBS`, `--num-threads` | the `cargo check` it runs; priming its caches |
//! | scip-tsrs | `RAYON_NUM_THREADS` | loading and binding the program |
//! | scip-go | `GOMAXPROCS` | itself and the `go list` it runs |
//! | scip-java | `-XX:ActiveProcessorCount` | every JVM it starts, the build tool's included |
//! | scip-dotnet | `DOTNET_PROCESSOR_COUNT` | itself and `dotnet restore` |
//! | scip-clang | `--jobs` | its worker processes |
//! | scip-ruby | `--max-threads` | its worker pool |
//!
//! The others (scip-python, scip-dart, scip-php) have no such switch that we
//! know of.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use infigraph_core::child::GroupChild;

/// How long rust-analyzer may take to print its help.
const HELP_TIMEOUT: Duration = Duration::from_secs(10);

/// Tells `command`, a run of the indexer `cmd` (a name on PATH or a path to the
/// binary), to use at most `threads` threads. `0` is no limit, as
/// `infigraph_core::pools::max_threads` has it.
pub(crate) fn limit(command: &mut Command, cmd: &str, threads: usize) {
    limit_with(command, cmd, threads, |name| std::env::var(name).ok());
}

fn limit_with(
    command: &mut Command,
    cmd: &str,
    threads: usize,
    inherited: impl Fn(&str) -> Option<String>,
) {
    if threads == 0 {
        return;
    }
    let n = threads.to_string();
    // A lower limit already in the environment stands.
    let mut cap = |name: &str| {
        let lower = inherited(name)
            .and_then(|v| v.trim().parse::<usize>().ok())
            .is_some_and(|v| (1..=threads).contains(&v));
        if !lower {
            command.env(name, &n);
        }
    };
    match Path::new(cmd).file_stem().and_then(|name| name.to_str()) {
        Some("rust-analyzer") => {
            cap("CARGO_BUILD_JOBS");
            let dir = command.get_current_dir().map(Path::to_path_buf);
            if scip_takes_num_threads(cmd, dir.as_deref(), HELP_TIMEOUT) {
                command.args(["--num-threads", &n]);
            }
        }
        Some("scip-tsrs") => cap("RAYON_NUM_THREADS"),
        Some("scip-go") => cap("GOMAXPROCS"),
        Some("scip-dotnet") => cap("DOTNET_PROCESSOR_COUNT"),
        Some("scip-java") => {
            let option = format!("-XX:ActiveProcessorCount={n}");
            let options = match inherited("JAVA_TOOL_OPTIONS") {
                Some(theirs) if !theirs.trim().is_empty() => format!("{theirs} {option}"),
                _ => option,
            };
            command.env("JAVA_TOOL_OPTIONS", options);
        }
        Some("scip-clang") => {
            command.args(["--jobs", &n]);
        }
        Some("scip-ruby") => {
            command.args(["--max-threads", &n]);
        }
        _ => {}
    }
}

/// Whether this rust-analyzer's `scip` command has `--num-threads`, which came
/// in March 2026. One without it stops at the flag, and needs none: it primes
/// its caches on one thread.
///
/// It is asked in `dir`, the folder it will run in, because rustup picks the
/// toolchain by folder. Its help is one text for all of its commands, and
/// others have the flag too.
fn scip_takes_num_threads(cmd: &str, dir: Option<&Path>, at_most: Duration) -> bool {
    help(cmd, dir, at_most).is_some_and(|help| {
        help.lines()
            .skip_while(|line| line.trim_end() != "rust-analyzer scip")
            .skip(1)
            .take_while(|line| !line.starts_with("rust-analyzer "))
            .any(|line| line.trim_start().starts_with("--num-threads"))
    })
}

/// What `cmd scip --help` prints in `dir`, unless it takes longer than
/// `at_most`.
fn help(cmd: &str, dir: Option<&Path>, at_most: Duration) -> Option<String> {
    let mut command = Command::new(cmd);
    command
        .args(["scip", "--help"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    // Dropping it kills whatever of it is still running, which also ends the
    // reader below.
    let mut child = GroupChild::spawn(command).ok()?;
    let mut stdout = child.child_mut().stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stdout.read_to_end(&mut text);
        let _ = tx.send(text);
    });
    let text = rx.recv_timeout(at_most).ok()?;
    Some(String::from_utf8_lossy(&text).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limited(indexer: &str, threads: usize) -> Command {
        let mut command = Command::new(indexer);
        for name in ENV_NAMES {
            command.env_remove(name);
        }
        limit_with(&mut command, indexer, threads, |_| None);
        command
    }

    const ENV_NAMES: [&str; 5] = [
        "CARGO_BUILD_JOBS",
        "RAYON_NUM_THREADS",
        "GOMAXPROCS",
        "JAVA_TOOL_OPTIONS",
        "DOTNET_PROCESSOR_COUNT",
    ];

    fn args(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn env(command: &Command, name: &str) -> Option<String> {
        command
            .get_envs()
            .find(|(key, _)| *key == name)
            .and_then(|(_, value)| value.map(|v| v.to_string_lossy().into_owned()))
    }

    #[test]
    fn each_indexer_gets_the_switch_it_understands() {
        for (indexer, name) in [
            ("rust-analyzer", "CARGO_BUILD_JOBS"),
            ("scip-tsrs", "RAYON_NUM_THREADS"),
            ("scip-go", "GOMAXPROCS"),
            ("scip-dotnet", "DOTNET_PROCESSOR_COUNT"),
        ] {
            assert_eq!(
                env(&limited(indexer, 3), name).as_deref(),
                Some("3"),
                "{indexer}"
            );
        }
        assert_eq!(
            env(&limited("scip-java", 3), "JAVA_TOOL_OPTIONS").as_deref(),
            Some("-XX:ActiveProcessorCount=3")
        );
        assert_eq!(args(&limited("scip-clang", 3)), ["--jobs", "3"]);
        assert_eq!(args(&limited("scip-ruby", 3)), ["--max-threads", "3"]);
    }

    /// A path to the binary names the indexer as well as its bare name does.
    #[test]
    fn a_path_names_the_indexer_too() {
        let command = limited("/opt/homebrew/bin/scip-tsrs", 3);
        assert_eq!(env(&command, "RAYON_NUM_THREADS").as_deref(), Some("3"));
    }

    /// `0` is what a command a person waits on gets from `pools::max_threads`.
    #[test]
    fn no_budget_changes_nothing() {
        for indexer in [
            "rust-analyzer",
            "scip-tsrs",
            "scip-java",
            "scip-clang",
            "scip-ruby",
        ] {
            let command = limited(indexer, 0);
            assert!(args(&command).is_empty(), "{indexer}");
            assert!(
                ENV_NAMES.iter().all(|n| env(&command, n).is_none()),
                "{indexer}"
            );
        }
    }

    /// Someone who already allows fewer threads keeps that.
    #[test]
    fn a_lower_limit_from_the_environment_stands() {
        let set = |inherited: &'static str| {
            let mut command = Command::new("scip-go");
            limit_with(&mut command, "scip-go", 3, |_| Some(inherited.to_string()));
            env(&command, "GOMAXPROCS")
        };
        assert_eq!(set("2"), None, "left as inherited");
        assert_eq!(set("12").as_deref(), Some("3"));
        assert_eq!(set("0").as_deref(), Some("3"), "0 is no limit");
        assert_eq!(set("default").as_deref(), Some("3"));
    }

    #[test]
    fn java_options_from_the_environment_are_kept() {
        let mut command = Command::new("scip-java");
        limit_with(&mut command, "scip-java", 3, |_| Some("-Xmx2g".to_string()));
        assert_eq!(
            env(&command, "JAVA_TOOL_OPTIONS").as_deref(),
            Some("-Xmx2g -XX:ActiveProcessorCount=3")
        );
    }

    /// The shape of `rust-analyzer --help`: one text for all of its commands.
    #[cfg(unix)]
    const HELP_WITH: &str = "rust-analyzer\n\nSUBCOMMANDS:\n\n\
        rust-analyzer prime-caches\n\n  OPTIONS:\n    --num-threads <num_threads>\n\n\n\
        rust-analyzer scip\n\n  OPTIONS:\n    --output <path>\n\n    --num-threads <num_threads>\n";
    #[cfg(unix)]
    const HELP_WITHOUT: &str = "rust-analyzer\n\nSUBCOMMANDS:\n\n\
        rust-analyzer prime-caches\n\n  OPTIONS:\n    --num-threads <num_threads>\n\n\n\
        rust-analyzer scip\n\n  OPTIONS:\n    --output <path>\n\n\n\
        rust-analyzer later\n\n  OPTIONS:\n    --num-threads <num_threads>\n";

    /// A `rust-analyzer` in `dir` that runs `script`.
    #[cfg(unix)]
    fn fake_rust_analyzer(dir: &Path, script: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("rust-analyzer");
        std::fs::write(&bin, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin.to_string_lossy().into_owned()
    }

    /// An older rust-analyzer stops at a flag it does not know, so it gets
    /// `--num-threads` only when the `scip` part of its help lists it. Another
    /// command's flag of that name says nothing.
    #[cfg(unix)]
    #[test]
    fn rust_analyzer_gets_num_threads_only_when_it_has_it() {
        for (help, want) in [
            (HELP_WITH, &["--num-threads", "3"][..]),
            (HELP_WITHOUT, &[][..]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let bin = fake_rust_analyzer(dir.path(), &format!("printf '%s' '{help}'"));
            assert_eq!(args(&limited(&bin, 3)), want);
        }
    }

    /// rustup picks the toolchain, and so the rust-analyzer, by folder: the
    /// one asked has to be the one that will run.
    #[cfg(unix)]
    #[test]
    fn rust_analyzer_is_asked_in_the_folder_it_will_run_in() {
        let dir = tempfile::tempdir().unwrap();
        let script =
            format!("if [ -e pinned-old ]; then printf '%s' '{HELP_WITHOUT}'; else printf '%s' '{HELP_WITH}'; fi");
        let bin = fake_rust_analyzer(dir.path(), &script);
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("pinned-old"), "").unwrap();
        let mut command = Command::new(&bin);
        command.current_dir(project.path());
        limit_with(&mut command, &bin, 3, |_| None);
        assert!(args(&command).is_empty(), "{:?}", args(&command));
    }

    /// The question comes before the indexer's own time limit starts, so it
    /// has one of its own. No answer means no flag.
    #[cfg(unix)]
    #[test]
    fn a_rust_analyzer_that_never_answers_is_not_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_rust_analyzer(dir.path(), &format!("printf '%s' '{HELP_WITH}'; sleep 8"));
        let started = std::time::Instant::now();
        assert!(!scip_takes_num_threads(
            &bin,
            None,
            Duration::from_millis(300)
        ));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn an_unknown_indexer_is_left_alone() {
        let command = limited("scip-python", 3);
        assert!(args(&command).is_empty());
        assert!(ENV_NAMES.iter().all(|n| env(&command, n).is_none()));
    }
}
