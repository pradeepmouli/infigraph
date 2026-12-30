//! Answers a `grep` or `rg` command line with infigraph's text search.
//!
//! The Claude Code hook used to deny a `grep -rn foo src` on indexed code and
//! point the agent at the `search` tool. Agents answered the denial by writing
//! the search again in awk or Python, which no hook can see and no index
//! helps. The hook now rewrites the command into `infigraph grep --like grep
//! -- -rn foo src`, and this module is what that runs: the same walk as the
//! `search` tool's text matches (ignore rules included), the same lines a grep
//! prints, held to a size an agent's context takes in one result.
//!
//! Only a command line this module can answer exactly is rewritten: [`plan`]
//! refuses anything else (a flag that changes what is printed, a pattern in a
//! dialect it cannot translate), and the hook then leaves the command as the
//! agent wrote it. Nothing here opens the graph or starts a daemon: a search
//! of the files on disk must not depend on the index being there or fresh.

use regex::{Regex, RegexBuilder};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Characters the match lines of one answer may fill; the rest are counted
/// per file. About 3k tokens. `INFIGRAPH_GREP_ALL=1` lifts it.
pub const OUTPUT_CHAR_BUDGET: usize = 12_000;

/// Said where a reader would look for another way to ask: after a list that
/// was cut, or a search that found nothing. The reader is an agent that asked
/// for `grep` and may not know what answered.
const ELSEWHERE: &str = "mcp__infigraph__search names the function each match is in and also \
                         matches by meaning (infigraph-tool-routing skill).";

/// Longest match line printed; a longer one (minified or generated code) is
/// cut and marked.
pub const LINE_MAX_CHARS: usize = 240;

/// Files named in the note that counts what the budget left out.
const UNLISTED_FILES_NAMED: usize = 20;

/// What the command line asks to be printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// `path:line:text` for every matching line.
    Lines,
    /// `-l`: the path of every file with a match.
    Files,
    /// `-c`: `path:count` for every file with a match.
    Counts,
}

/// A command line this module answers.
#[derive(Debug)]
pub struct Plan {
    regex: Regex,
    /// Files and directories to search, as written (`.` when none is named).
    targets: Vec<String>,
    /// Only files matching one of these (when any) are searched in a walk.
    include: Vec<glob::Pattern>,
    /// Files matching one of these are skipped in a walk.
    exclude: Vec<glob::Pattern>,
    mode: Mode,
    /// Written for a tool that searches everything under a directory
    /// (`grep -r`), where this search skips hidden and ignored files: an
    /// answer then says so.
    searches_everything: bool,
}

/// Why a command line is left to the tool it was written for.
#[derive(Debug, PartialEq, Eq)]
pub struct Unsupported(pub String);

fn unsupported<T>(why: impl Into<String>) -> Result<T, Unsupported> {
    Err(Unsupported(why.into()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dialect {
    Basic,
    Extended,
    Fixed,
    Rust,
}

/// File globs for the ripgrep type names a search of code usually uses. A
/// type not listed here is not translated.
const RG_TYPES: &[(&str, &[&str])] = &[
    ("rust", &["*.rs"]),
    ("ts", &["*.ts", "*.tsx", "*.cts", "*.mts"]),
    ("typescript", &["*.ts", "*.tsx", "*.cts", "*.mts"]),
    ("js", &["*.js", "*.jsx", "*.mjs", "*.cjs"]),
    ("py", &["*.py", "*.pyi"]),
    ("python", &["*.py", "*.pyi"]),
    ("go", &["*.go"]),
    ("java", &["*.java"]),
    ("c", &["*.c", "*.h"]),
    (
        "cpp",
        &["*.cpp", "*.cc", "*.cxx", "*.hpp", "*.hh", "*.hxx", "*.h"],
    ),
    ("sh", &["*.sh", "*.bash", "*.zsh"]),
    ("md", &["*.md", "*.markdown", "*.mdx"]),
    ("markdown", &["*.md", "*.markdown", "*.mdx"]),
    ("json", &["*.json"]),
    ("toml", &["*.toml"]),
    ("yaml", &["*.yaml", "*.yml"]),
];

/// Reads the arguments of `tool` (`grep`, `egrep`, `fgrep` or `rg`), or says
/// why they are not answered here. Pure: it looks at no file, so the hook can
/// ask from any directory.
pub fn plan(tool: &str, args: &[String]) -> Result<Plan, Unsupported> {
    let rg = match tool {
        "grep" | "egrep" | "fgrep" => false,
        "rg" => true,
        other => return unsupported(format!("`{other}` is not translated")),
    };
    let mut dialect = match tool {
        "egrep" => Dialect::Extended,
        "fgrep" => Dialect::Fixed,
        "rg" => Dialect::Rust,
        _ => Dialect::Basic,
    };
    let (mut ignore_case, mut smart_case, mut word, mut recursive) = (false, false, false, rg);
    let mut mode = Mode::Lines;
    let mut patterns: Vec<String> = Vec::new();
    let mut globs: Vec<String> = Vec::new();
    let mut operands: Vec<String> = Vec::new();

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--" {
            operands.extend(it.by_ref().cloned());
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (long, None),
            };
            let value = |it: &mut std::slice::Iter<'_, String>| match inline.clone() {
                Some(v) => Ok(v),
                None => it
                    .next()
                    .cloned()
                    .ok_or_else(|| Unsupported(format!("--{name} has no value"))),
            };
            match (name, rg) {
                ("line-number" | "with-filename", _) => {}
                ("no-heading", true) => {}
                ("ignore-case", _) => ignore_case = true,
                ("case-sensitive", true) => (ignore_case, smart_case) = (false, false),
                ("smart-case", true) => smart_case = true,
                ("fixed-strings", _) => dialect = Dialect::Fixed,
                ("extended-regexp", false) => dialect = Dialect::Extended,
                ("basic-regexp", false) => dialect = Dialect::Basic,
                ("word-regexp", _) => word = true,
                ("recursive" | "dereference-recursive", false) => recursive = true,
                ("files-with-matches", _) => mode = set_mode(mode, Mode::Files)?,
                ("count", _) => mode = set_mode(mode, Mode::Counts)?,
                ("regexp", _) => patterns.push(value(&mut it)?),
                ("include", false) | ("glob", true) => globs.push(value(&mut it)?),
                ("type", true) => globs.extend(type_globs(&value(&mut it)?)?),
                ("color" | "colour", _) => {
                    // What an agent reads is never coloured; any value is fine.
                    if inline.is_none() && rg {
                        it.next();
                    }
                }
                _ => return unsupported(format!("--{name} is not translated")),
            }
            continue;
        }
        let Some(cluster) = arg.strip_prefix('-').filter(|c| !c.is_empty()) else {
            operands.push(arg.clone());
            continue;
        };
        // A flag that takes a value stands alone (`-e foo`, `-g '*.rs'`): a
        // joined `-tmd` or `-efoo` is rare enough to leave to the tool.
        let value = |it: &mut std::slice::Iter<'_, String>| {
            it.next()
                .cloned()
                .ok_or_else(|| Unsupported(format!("-{cluster} has no value")))
        };
        match (cluster, rg) {
            ("e", _) => {
                patterns.push(value(&mut it)?);
                continue;
            }
            ("g", true) => {
                globs.push(value(&mut it)?);
                continue;
            }
            ("t", true) => {
                globs.extend(type_globs(&value(&mut it)?)?);
                continue;
            }
            _ => {}
        }
        for flag in cluster.chars() {
            match (flag, rg) {
                ('n' | 'H', _) | ('I' | 's', false) | ('N', true) => {}
                ('i', _) => ignore_case = true,
                ('s', true) => (ignore_case, smart_case) = (false, false),
                ('S', true) => smart_case = true,
                ('F', _) => dialect = Dialect::Fixed,
                ('E', false) => dialect = Dialect::Extended,
                ('G', false) => dialect = Dialect::Basic,
                ('w', _) => word = true,
                ('r' | 'R', false) => recursive = true,
                ('l', _) => mode = set_mode(mode, Mode::Files)?,
                ('c', _) => mode = set_mode(mode, Mode::Counts)?,
                _ => return unsupported(format!("-{flag} is not translated")),
            }
        }
    }

    if patterns.is_empty() {
        if operands.is_empty() {
            return unsupported("no pattern");
        }
        patterns.push(operands.remove(0));
    }
    if operands.is_empty() {
        if !recursive {
            return unsupported("reads standard input");
        }
        operands.push(".".to_string());
    }
    if !recursive {
        // Without -r grep refuses a directory; which operand is one is not
        // known until the search runs, and a search of named files is not
        // what the hook rewrites.
        return unsupported("not a recursive search");
    }

    let mut alternatives = Vec::with_capacity(patterns.len());
    for pattern in &patterns {
        if pattern.contains('\n') {
            return unsupported("a pattern spans lines");
        }
        let translated = match dialect {
            Dialect::Fixed => regex::escape(pattern),
            Dialect::Rust => pattern.clone(),
            Dialect::Extended => posix_to_rust(pattern, false)?,
            Dialect::Basic => posix_to_rust(pattern, true)?,
        };
        alternatives.push(translated);
    }
    let mut source = if alternatives.len() == 1 {
        alternatives.remove(0)
    } else {
        alternatives
            .iter()
            .map(|a| format!("(?:{a})"))
            .collect::<Vec<_>>()
            .join("|")
    };
    if word {
        source = format!(r"\b(?:{source})\b");
    }
    if smart_case && !patterns.iter().any(|p| p.chars().any(char::is_uppercase)) {
        ignore_case = true;
    }
    let regex = RegexBuilder::new(&source)
        .case_insensitive(ignore_case)
        .build()
        .map_err(|e| Unsupported(format!("the pattern is not one this search reads: {e}")))?;

    let (mut include, mut exclude) = (Vec::new(), Vec::new());
    for glob in &globs {
        let (list, text) = match glob.strip_prefix('!') {
            Some(rest) => (&mut exclude, rest),
            None => (&mut include, glob.as_str()),
        };
        list.push(
            glob::Pattern::new(text)
                .map_err(|e| Unsupported(format!("glob `{glob}` is not read: {e}")))?,
        );
    }
    Ok(Plan {
        regex,
        targets: operands,
        include,
        exclude,
        mode,
        searches_everything: !rg,
    })
}

fn set_mode(current: Mode, wanted: Mode) -> Result<Mode, Unsupported> {
    if current != Mode::Lines && current != wanted {
        return unsupported("-l and -c together");
    }
    Ok(wanted)
}

fn type_globs(name: &str) -> Result<Vec<String>, Unsupported> {
    RG_TYPES
        .iter()
        .find(|(ty, _)| *ty == name)
        .map(|(_, globs)| globs.iter().map(|g| g.to_string()).collect())
        .ok_or_else(|| Unsupported(format!("file type `{name}` is not translated")))
}

/// A POSIX basic (`basic`) or extended regular expression as the `regex`
/// crate writes it, or why not. Narrow on purpose: anything whose meaning
/// here is in doubt (a back-reference, a bracket expression that uses POSIX
/// rules the crate reads differently) is refused, and the real grep runs.
fn posix_to_rust(pattern: &str, basic: bool) -> Result<String, Unsupported> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut i = 0;
    // Whether the next character starts an expression: where a basic `*` or
    // `^` is literal or an anchor.
    let mut at_start = true;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' => {
                let Some(&next) = chars.get(i + 1) else {
                    return unsupported("the pattern ends in a backslash");
                };
                i += 1;
                match next {
                    '(' | ')' | '{' | '}' | '|' | '+' | '?' if basic => {
                        out.push(next);
                        at_start = matches!(next, '(' | '|');
                        i += 1;
                        continue;
                    }
                    '<' | '>' => out.push_str(r"\b"),
                    'w' | 'W' | 's' | 'S' | 'b' | 'B' => {
                        out.push('\\');
                        out.push(next);
                    }
                    '1'..='9' => return unsupported("the pattern has a back-reference"),
                    c if c.is_ascii_punctuation() => out.push_str(&regex::escape(&c.to_string())),
                    other => {
                        return unsupported(format!("`\\{other}` differs between grep and here"))
                    }
                }
            }
            '[' => {
                let end = bracket_end(&chars, i)?;
                out.extend(&chars[i..=end]);
                i = end;
            }
            '(' | ')' | '{' | '}' | '|' | '+' | '?' if basic => {
                out.push('\\');
                out.push(c);
            }
            '*' if basic && at_start => out.push_str(r"\*"),
            '^' if basic && !at_start => out.push_str(r"\^"),
            '$' if basic
                && i + 1 < chars.len()
                && !(chars[i + 1] == '\\' && matches!(chars.get(i + 2), Some(')' | '|'))) =>
            {
                out.push_str(r"\$")
            }
            _ => out.push(c),
        }
        at_start = false;
        i += 1;
    }
    Ok(out)
}

/// The index of the `]` closing the bracket expression that opens at `open`.
/// Refuses the forms the `regex` crate reads differently from POSIX: a
/// backslash (literal in POSIX, an escape here), a leading `]`, and a `[`
/// that does not start a `[:class:]`.
fn bracket_end(chars: &[char], open: usize) -> Result<usize, Unsupported> {
    let mut i = open + 1;
    if chars.get(i) == Some(&'^') {
        i += 1;
    }
    if chars.get(i) == Some(&']') {
        return unsupported("a bracket expression starts with `]`");
    }
    while let Some(&c) = chars.get(i) {
        match c {
            ']' => return Ok(i),
            '\\' => return unsupported("a bracket expression has a backslash"),
            '[' => {
                if chars.get(i + 1) != Some(&':') {
                    return unsupported("a bracket expression has a `[`");
                }
                let close = (i + 2..chars.len().saturating_sub(1))
                    .find(|&j| chars[j] == ':' && chars[j + 1] == ']')
                    .ok_or_else(|| Unsupported("a character class is not closed".into()))?;
                i = close + 1;
            }
            _ => {}
        }
        i += 1;
    }
    unsupported("a bracket expression is not closed")
}

/// What a search found, for the exit status a grep gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Matched,
    NoMatch,
    /// A named file or directory could not be read (said on `err`).
    Error,
}

impl Outcome {
    /// grep's own exit status for this outcome.
    pub fn exit_code(self) -> i32 {
        match self {
            Outcome::Matched => 0,
            Outcome::NoMatch => 1,
            Outcome::Error => 2,
        }
    }
}

/// Runs `plan` from `cwd`, printing matches to `out` and anything else to
/// `err`. `budget` is the size the match lines may fill (`None`: no limit).
pub fn run(
    plan: &Plan,
    cwd: &Path,
    budget: Option<usize>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> std::io::Result<Outcome> {
    let mut failed = false;
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for target in &plan.targets {
        let path = cwd.join(target);
        if path.is_file() {
            files.push((display_path(target, None), path));
        } else if path.is_dir() {
            let walk = crate::ignore_rules::walk_builder(&path, crate::ignore_rules::Domain::Code);
            let mut walked: Vec<PathBuf> = walk
                .build()
                .flatten()
                .filter(|entry| entry.file_type().is_some_and(|ft| ft.is_file()))
                .map(|entry| entry.into_path())
                .collect();
            if walked.is_empty() {
                // A directory the rules skip whole (`vendor`, one under an
                // ignored parent) was named: naming it is how to search it.
                walked = ignore::WalkBuilder::new(&path)
                    .standard_filters(false)
                    .build()
                    .flatten()
                    .filter(|entry| entry.file_type().is_some_and(|ft| ft.is_file()))
                    .map(|entry| entry.into_path())
                    .collect();
            }
            for file in walked {
                let below = file.strip_prefix(&path).unwrap_or(&file);
                if plan.admits(below) {
                    files.push((display_path(target, Some(below)), file.clone()));
                }
            }
        } else {
            writeln!(err, "infigraph grep: {target}: No such file or directory")?;
            failed = true;
        }
    }
    files.sort();
    files.dedup();

    // (path, matching lines) for every file with a match, in path order.
    let mut hits: Vec<(String, Vec<(usize, String)>)> = Vec::new();
    for (shown, path) in files {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        // A NUL in the first block is how grep itself tells a binary file.
        if bytes.iter().take(8192).any(|b| *b == 0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<(usize, String)> = text
            .lines()
            .enumerate()
            .filter(|(_, line)| plan.regex.is_match(line))
            .map(|(idx, line)| (idx + 1, line.to_string()))
            .collect();
        if !lines.is_empty() {
            hits.push((shown, lines));
        }
    }

    if hits.is_empty() {
        if !failed {
            writeln!(
                err,
                "[infigraph] no match in the files infigraph reads under {} \
                 (hidden and ignored files are skipped; name one to search it). {ELSEWHERE}",
                plan.targets.join(" ")
            )?;
        }
        return Ok(if failed {
            Outcome::Error
        } else {
            Outcome::NoMatch
        });
    }

    let mut used = 0;
    // (path, lines not printed) once the budget is spent.
    let mut unlisted: Vec<(&str, usize)> = Vec::new();
    for (path, lines) in &hits {
        let rows: Vec<String> = match plan.mode {
            Mode::Files => vec![path.clone()],
            Mode::Counts => vec![format!("{path}:{}", lines.len())],
            Mode::Lines => lines
                .iter()
                .map(|(number, text)| format!("{path}:{number}:{}", clip(text)))
                .collect(),
        };
        let mut printed = 0;
        for row in &rows {
            if budget.is_some_and(|b| used > 0 && used + row.len() > b) {
                break;
            }
            writeln!(out, "{row}")?;
            used += row.len();
            printed += 1;
        }
        if printed < rows.len() {
            unlisted.push((path, rows.len() - printed));
        }
    }
    if !unlisted.is_empty() {
        let what = match plan.mode {
            Mode::Lines => "matching lines",
            Mode::Files | Mode::Counts => "files with matches",
        };
        let total: usize = unlisted.iter().map(|(_, n)| n).sum();
        let mut note = format!("[infigraph] {total} more {what} not listed (size limit)");
        if plan.mode == Mode::Lines {
            note.push_str(", by file:");
            for (path, n) in unlisted.iter().take(UNLISTED_FILES_NAMED) {
                note.push_str(&format!(" {path} ({n})"));
            }
            if unlisted.len() > UNLISTED_FILES_NAMED {
                note.push_str(&format!(
                    " and {} more files",
                    unlisted.len() - UNLISTED_FILES_NAMED
                ));
            }
        }
        note.push_str(
            ". Narrow the path or the pattern, or put INFIGRAPH_GREP_ALL=1 before the command to list them all. ",
        );
        note.push_str(ELSEWHERE);
        writeln!(out, "{note}")?;
    }
    if plan.searches_everything {
        writeln!(
            err,
            "[infigraph] hidden and ignored files were not searched (name one to search it)"
        )?;
    }
    Ok(if failed {
        Outcome::Error
    } else {
        Outcome::Matched
    })
}

impl Plan {
    /// Whether a walked file, by its path below the directory searched, is
    /// one the globs select.
    fn admits(&self, below: &Path) -> bool {
        let matches = |pattern: &glob::Pattern| {
            // As in grep's --include and a ripgrep glob without a slash: the
            // file's name; with a slash, its path.
            if pattern.as_str().contains('/') {
                pattern.matches_path(below)
            } else {
                below
                    .file_name()
                    .is_some_and(|name| pattern.matches(&name.to_string_lossy()))
            }
        };
        (self.include.is_empty() || self.include.iter().any(matches))
            && !self.exclude.iter().any(matches)
    }
}

/// The path a match is printed under: the target as written, joined with the
/// file's path below it, without a leading `./`.
fn display_path(target: &str, below: Option<&Path>) -> String {
    let base = target.trim_end_matches('/');
    let joined = match below {
        None => base.to_string(),
        Some(below) => {
            let below = below.to_string_lossy().replace('\\', "/");
            if base == "." || base.is_empty() {
                below
            } else {
                format!("{base}/{below}")
            }
        }
    };
    joined.strip_prefix("./").unwrap_or(&joined).to_string()
}

fn clip(text: &str) -> std::borrow::Cow<'_, str> {
    match text.char_indices().nth(LINE_MAX_CHARS) {
        Some((cut, _)) => format!("{} [line cut]", &text[..cut]).into(),
        None => text.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(String::from).collect()
    }

    fn source(tool: &str, line: &str) -> String {
        plan(tool, &args(line)).unwrap().regex.as_str().to_string()
    }

    fn refused(tool: &str, line: &str) -> String {
        plan(tool, &args(line)).unwrap_err().0
    }

    #[test]
    fn a_plain_recursive_search_is_answered_in_each_tools_own_dialect() {
        // ripgrep's dialect is the crate's own.
        assert_eq!(source("rg", r"-n fn\s+main src"), r"fn\s+main");
        // Extended: as written.
        assert_eq!(source("grep", r"-rnE a|b(c)+ src"), "a|b(c)+");
        assert_eq!(source("egrep", r"-rn a|b src"), "a|b");
        // Basic: the escaped forms are the operators, the bare ones literal.
        assert_eq!(source("grep", r"-rn a\|b\(c\)\+ src"), "a|b(c)+");
        assert_eq!(source("grep", r"-rn foo(bar) src"), r"foo\(bar\)");
        assert_eq!(source("grep", r"-rn a{2}|b+ src"), r"a\{2\}\|b\+");
        // Fixed: every character literal.
        assert_eq!(source("grep", r"-rnF a.b( src"), r"a\.b\(");
        assert_eq!(source("fgrep", r"-rn a.b src"), r"a\.b");
        // GNU word edges; several -e; -w.
        assert_eq!(source("grep", r"-rn \<foo\> src"), r"\bfoo\b");
        assert_eq!(source("rg", "-e foo -e bar src"), "(?:foo)|(?:bar)");
        assert_eq!(source("rg", "-w foo src"), r"\b(?:foo)\b");
    }

    #[test]
    fn a_command_line_this_search_cannot_answer_exactly_is_refused() {
        for (tool, line) in [
            // Flags that change what is printed or which lines count.
            ("grep", "-rn -A 3 foo src"),
            ("grep", "-rvn foo src"),
            ("grep", "-rno foo src"),
            ("grep", "-rq foo src"),
            ("rg", "-U foo src"),
            ("rg", "--hidden foo src"),
            ("rg", "-m 1 foo src"),
            ("rg", "--json foo src"),
            // ripgrep's -r is --replace.
            ("rg", "-r bar foo src"),
            // A joined value, an unknown type.
            ("rg", "-tmd foo"),
            ("rg", "-t zig foo"),
            // Not a tree search: named files, or standard input.
            ("grep", "-n foo src/main.rs"),
            ("grep", "foo"),
            // Patterns whose meaning here is in doubt.
            ("grep", r"-rn \(a\)\1 src"),
            ("grep", r"-rn [\]] src"),
            ("grep", r"-rnE \d+ src"),
            ("rg", "(?<=a)b src"),
            // Other tools.
            ("ag", "foo"),
        ] {
            assert!(
                plan(tool, &args(line)).is_err(),
                "`{tool} {line}` should be left to {tool}"
            );
        }
        assert_eq!(refused("grep", "-rn -A 3 foo src"), "-A is not translated");
    }

    #[test]
    fn case_follows_the_flags_and_ripgreps_smart_case() {
        let matches = |tool: &str, line: &str, text: &str| {
            plan(tool, &args(line)).unwrap().regex.is_match(text)
        };
        assert!(!matches("grep", "-rn foo .", "FOO"));
        assert!(matches("grep", "-rni foo .", "FOO"));
        assert!(matches("rg", "-S foo", "FOO"));
        assert!(!matches("rg", "-S Foo", "FOO"));
        assert!(!matches("rg", "-i -s foo", "FOO"));
    }

    #[test]
    fn with_no_path_a_recursive_search_is_of_the_current_directory() {
        assert_eq!(plan("rg", &args("foo")).unwrap().targets, ["."]);
        assert_eq!(plan("grep", &args("-r foo")).unwrap().targets, ["."]);
        assert_eq!(
            plan("grep", &args("-rn foo a b")).unwrap().targets,
            ["a", "b"]
        );
        // After `--` everything is an operand, the pattern first.
        assert_eq!(
            plan("rg", &args("-n -- -foo src")).unwrap().targets,
            ["src"]
        );
    }

    fn tree(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (rel, text) in files {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        dir
    }

    fn answer(
        dir: &Path,
        tool: &str,
        line: &str,
        budget: Option<usize>,
    ) -> (Outcome, String, String) {
        let plan = plan(tool, &args(line)).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let outcome = run(&plan, dir, budget, &mut out, &mut err).unwrap();
        (
            outcome,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn matches_are_printed_as_grep_prints_them_in_path_order() {
        let dir = tree(&[
            ("src/b.rs", "fn two() {}\nlet x = 1;\n"),
            ("src/a.rs", "fn one() {}\n"),
            ("docs/a.md", "fn in a doc\n"),
            ("node_modules/x/i.js", "fn skipped\n"),
            (".hidden/h.rs", "fn hidden\n"),
        ]);
        let (outcome, out, err) = answer(dir.path(), "grep", "-rn fn .", None);
        assert_eq!(outcome, Outcome::Matched);
        assert_eq!(
            out,
            "docs/a.md:1:fn in a doc\nsrc/a.rs:1:fn one() {}\nsrc/b.rs:1:fn two() {}\n"
        );
        // `grep -r` would have searched the two this skips: the answer says so.
        assert!(
            err.contains("hidden and ignored files were not searched"),
            "{err}"
        );

        // ripgrep skips them itself: nothing to say.
        let (_, out, err) = answer(dir.path(), "rg", "-n fn src", None);
        assert_eq!(out, "src/a.rs:1:fn one() {}\nsrc/b.rs:1:fn two() {}\n");
        assert_eq!(err, "");
        let (_, out, _) = answer(dir.path(), "rg", "-l fn", None);
        assert_eq!(out, "docs/a.md\nsrc/a.rs\nsrc/b.rs\n");
        let (_, out, _) = answer(dir.path(), "rg", "-c fn src docs", None);
        assert_eq!(out, "docs/a.md:1\nsrc/a.rs:1\nsrc/b.rs:1\n");
        // A directory the walk skips is searched when it is named.
        let (_, out, _) = answer(dir.path(), "grep", "-rn fn .hidden", None);
        assert_eq!(out, ".hidden/h.rs:1:fn hidden\n");
        let (_, out, _) = answer(dir.path(), "rg", "-n fn node_modules", None);
        assert_eq!(out, "node_modules/x/i.js:1:fn skipped\n");
    }

    #[test]
    fn globs_and_types_select_the_files_of_a_walk() {
        let dir = tree(&[
            ("src/a.rs", "needle\n"),
            ("src/a.test.ts", "needle\n"),
            ("src/deep/b.ts", "needle\n"),
            ("README.md", "needle\n"),
        ]);
        let found = |tool: &str, line: &str| answer(dir.path(), tool, line, None).1;
        assert_eq!(
            found("grep", "-rl --include=*.ts needle ."),
            "src/a.test.ts\nsrc/deep/b.ts\n"
        );
        assert_eq!(
            found("rg", "-l -g *.ts -g !*.test.ts needle"),
            "src/deep/b.ts\n"
        );
        assert_eq!(found("rg", "-l -t rust needle"), "src/a.rs\n");
        assert_eq!(found("rg", "-l -g deep/*.ts needle src"), "src/deep/b.ts\n");
    }

    #[test]
    fn no_match_exits_as_grep_does_and_says_what_was_not_searched() {
        let dir = tree(&[("src/a.rs", "x\n")]);
        let (outcome, out, err) = answer(dir.path(), "rg", "-n absent src", None);
        assert_eq!((outcome.exit_code(), out.as_str()), (1, ""));
        assert!(
            err.contains("hidden and ignored files are skipped"),
            "{err}"
        );

        let (outcome, _, err) = answer(dir.path(), "rg", "-n x src gone", None);
        assert_eq!(outcome.exit_code(), 2);
        assert!(err.contains("gone: No such file or directory"), "{err}");
    }

    #[test]
    fn past_the_budget_the_rest_are_counted_per_file() {
        let many: String = (0..50).map(|i| format!("needle {i}\n")).collect();
        let dir = tree(&[("a.rs", &many), ("b.rs", &many), ("c.rs", "needle\n")]);
        let (outcome, out, _) = answer(dir.path(), "rg", "-n needle", Some(600));
        assert_eq!(outcome, Outcome::Matched);
        let listed = out
            .lines()
            .filter(|l| !l.starts_with("[infigraph]"))
            .count();
        let note = out.lines().last().unwrap();
        assert!(listed < 50, "{out}");
        assert!(
            note.starts_with(&format!(
                "[infigraph] {} more matching lines not listed (size limit), by file: a.rs ({})",
                101 - listed,
                50 - listed
            )),
            "{note}"
        );
        assert!(note.contains("b.rs (50) c.rs (1)"), "{note}");
        assert!(note.contains("INFIGRAPH_GREP_ALL=1"), "{note}");

        // No budget: every line, no note.
        let (_, out, _) = answer(dir.path(), "rg", "-n needle", None);
        assert_eq!(out.lines().count(), 101);
    }

    /// A list that was cut, or a search that found nothing, is when an agent
    /// looks for another way to ask; without one named it dodges the rewrite.
    #[test]
    fn a_cut_or_empty_answer_says_where_to_go_next() {
        let many: String = (0..50).map(|i| format!("needle {i}\n")).collect();
        let dir = tree(&[("a.rs", &many)]);
        let (_, out, _) = answer(dir.path(), "rg", "-n needle", Some(100));
        let cut = out.lines().last().unwrap();
        let (_, _, empty) = answer(dir.path(), "rg", "-n absent", None);
        for note in [cut, &empty] {
            assert!(note.contains("mcp__infigraph__search"), "{note}");
            assert!(note.contains("infigraph-tool-routing"), "{note}");
        }
        // A whole answer needs no directions.
        let (_, out, err) = answer(dir.path(), "rg", "-n needle", None);
        assert!(!format!("{out}{err}").contains("infigraph-tool-routing"));
    }

    #[test]
    fn an_overlong_line_is_cut_and_a_binary_file_is_skipped() {
        let long = format!("needle {}\n", "x".repeat(600));
        let dir = tree(&[("a.rs", &long), ("b.bin", "needle\0\n")]);
        let (_, out, _) = answer(dir.path(), "rg", "-n needle", None);
        assert_eq!(out.lines().count(), 1);
        assert!(out.trim_end().ends_with(" [line cut]"), "{out}");
        assert!(out.len() < 300);
    }
}
