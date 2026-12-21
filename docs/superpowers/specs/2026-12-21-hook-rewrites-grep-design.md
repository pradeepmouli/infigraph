# The enforcement hook rewrites a Bash grep instead of denying it

## Problem

`infigraph-enforce.sh` denies a `grep`/`rg` in Bash that can reach indexed
code and names `mcp__infigraph__search` instead. A sample of Claude Code
sessions on indexed projects (9,084 tool calls, 2026-11-15 to 2026-12-21)
shows what the denial buys:

- The hook denied 82 calls, 72 of them Bash greps. Of the 82, 18 were
  followed by an infigraph call and 49 by the same lookup written in Python,
  awk or sed.
- Across the sample, 548 searches of source were written in awk, Python or
  node. A session learns the denial once and stops using grep.
- About a quarter of the 72 (an estimate) were not searches of code at all:
  a log or a note named through a variable (`grep -c FAIL $S/run.log`), which
  the hook cannot place and so denies.

A search written in awk is worse than the grep it replaces on every count the
hook cares about: no ignore rules, no size limit, nothing the index can add,
and no hook can see it. The hook's own rule (#76) is that it nudges and fails
open; a denial that reliably produces a workaround is not a nudge.

## Decisions

User, 2026-12-21:

1. Take the rtk approach: route the grep through infigraph instead of denying
   it or passing it with a reminder.
2. A grep of named files goes through untouched.

Mine, for review (each is one line to reverse in the hook):

3. A Bash grep is **never denied**. A search the rewrite cannot express runs
   as written. Keeping a denial for those keeps the workaround for those.
4. The rewrite is by command word only: `rg -n foo src` becomes
   `infigraph grep --like rg -- -n foo src`. Quoting, the rest of a compound
   command, redirects and pipes are left byte for byte.
5. The hook returns `updatedInput` with **no permission decision**. The
   rewritten command goes through the session's own permission rules. A hook
   that answered `allow` would approve whatever else the command does.
6. `infigraph grep` reads files on disk and nothing else: no graph, no
   daemon, no settings check, no update check. A search of the working tree
   must not depend on the index being present or fresh, and must not start a
   daemon in whatever worktree the command `cd`s into.
7. The Grep tool keeps its denial over a tree (a hook cannot turn one tool
   into another) and is allowed on named files, as Bash now is.

## What is rewritten

A segment of the command is rewritten when all of these hold. Otherwise it
runs as written.

| Condition | Why |
|---|---|
| The command word is a bare `grep`, `egrep`, `fgrep` or `rg` | `/usr/bin/grep`, `git grep`, `ag`, `xargs grep` are someone asking for that exact tool, or have semantics (a revision, tracked files) this search does not |
| Every argument is literal: no variable, substitution, brace expansion or quote that runs past the line | the hook asks `infigraph grep --plan` with the arguments, so it has to know them |
| Nothing is piped or redirected in | that is a filter, not a search of files |
| It searches a directory or the tree, and that can reach indexed code | named files are a read; docs and files outside the project were never the hook's business |
| Its output goes to the agent: not to a file, not inside `( )` or `$( )`, and through no command but `head`, `tail` or `cut` | `| wc -l`, `| xargs`, `| sort` parse what grep prints; a size limit or a note in that stream would be a silent wrong answer |
| `infigraph grep --plan --like <tool> -- <args>` exits 0 | see below |

`infigraph grep --plan` accepts only a command line it answers exactly:

- flags: `-r -R -n -H -i -w -F -E -G -I -s -l -c -e`, `--include` for grep;
  `-n -N -H -i -s -S -w -F -l -c -e -g -t`, `--no-heading` for ripgrep;
  `--color`. Any other flag (`-A`, `-v`, `-o`, `-q`, `-m`, `-U`, `--hidden`,
  `--json`, ...) is refused.
- patterns: ripgrep's are the `regex` crate's own. POSIX basic and extended
  patterns are translated (`\(a\|b\)` to `(a|b)`, a bare `(` to `\(`, `\<` to
  `\b`). A back-reference, a bracket expression that uses POSIX rules the
  crate reads differently, and `\d` are refused.
- `grep` without `-r` is refused: it is a search of named files or of stdin.

The check costs one process start (7 ms in a debug build) per candidate
segment, and nothing for a command with no grep in it.

## What the rewritten command prints

`path:line:text` for each matching line, in path order; paths with `-l`;
`path:count` with `-c`. Exit status 0, 1 or 2 as grep's.

- Match lines stop at 12,000 characters (the first always prints) and a line
  is cut at 240. What was left out is counted per file on the last line of
  standard output. `INFIGRAPH_GREP_ALL=1` before the command lifts the limit.
- The walk is the `search` tool's: `.gitignore`, `.infigraphignore`, the
  `[ignore]` patterns and the safety list are honoured, hidden files are
  skipped, binary files are skipped.

## Differences from the real tools

- `grep -r` searches hidden and ignored files; this does not. The answer says
  so on standard error, once. A directory the rules skip whole is searched
  when it is named.
- ripgrep searches a committed `vendor/`, `build/` or `dist/`; the safety
  list skips them. With no match at all, standard error says what is skipped.
- The other way round, a path the project's `[index] include` re-admits (in
  this repository, the hook scripts under a `.claude/` directory) is searched
  though ripgrep would skip it as hidden.
- Line numbers are always printed. ripgrep's heading format is never used.
- A line is cut at 240 characters even with `INFIGRAPH_GREP_ALL=1`; the line
  number is there for a ranged read.
- `grep -c` prints files with zero matches; this prints only files with one.
- macOS `grep` is BSD grep. The translation follows GNU where they differ
  (`\<`, `\|` in a basic pattern).

## Known limits

- The hook judges paths against the session's working directory. A command
  that starts with `cd elsewhere &&` is judged as if it had not moved. The
  rewritten command still runs in the right directory, so the answer is
  right; the hook may rewrite a search of a scratch directory it would have
  left alone had it known. This limit predates the change.
- In the sample, 10 of the 72 denied greps would be rewritten and 62 would
  run as written (named files, variables, `git grep` at a revision, output
  piped onward). Most of the effect is from no longer denying.
- In the default permission mode the rewritten command is a new command to
  approve. `Bash(infigraph grep:*)` in `permissions.allow` stops the prompt.
  `infigraph install` does not add it: it would allow reading any path the
  user can read, which is wider than the MCP tools it allowlists today.

## Not in this change

- Symbol attribution (which function a match is in). It needs the graph;
  decision 6 keeps the graph out. It can be added for a root whose daemon is
  already serving, without starting one.
- `git grep`. Its pathspecs and revisions need their own translation.
- A shared size budget with the `search` tool. The constants here mirror the
  ones proposed for `search`; they should become one once both are in.

## Tests

- `infigraph-core` `search::grep_line`: translation per dialect, refusals,
  case rules, globs and types, output order, budget, cut lines, exit status.
- `infigraph-cli` `tests/hook_enforce.rs`: a table of rewritten commands
  (exact text), a table of commands that run as written, the rewritten
  command run end to end against the built binary, the hook with no
  `infigraph` on `PATH`, the Grep tool's cases.
