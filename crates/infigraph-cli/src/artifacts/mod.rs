//! Data-driven integration artifacts: bundled config fragments, hook scripts,
//! and docs for every supported agent/editor, applied via one of five
//! strategies. See docs/superpowers/specs/2026-08-09-agent-target-templates-design.md.
//!
//! Built bottom-up (Tasks 1-12 of the implementation plan): most items here
//! are only exercised by this module's own unit tests until discovery
//! (Task 9) and dispatch (Task 11) wire them together, and until
//! `cmd_install`/`cmd_uninstall` (Tasks 18-19) call into the module from
//! `install.rs`. Suppressed here rather than per-item; remove once real
//! non-test callers make it unnecessary.
#![allow(dead_code, unused_imports)]

use anyhow::Context;

mod convention;
mod discovery;
pub(crate) mod json_edit;
mod manifest;
mod ownership;
mod resolver;
mod step;
mod strategy;
mod template;

pub(crate) use discovery::{discover_artifacts, ResolvedArtifact};
pub(crate) use step::InstallStep;
pub(crate) use strategy::{
    read_if_present, read_json_doc, settle, write_json_doc, ApplyOutcome, Mode, Plan, Strategy,
};

/// Outcome of removing one resolved artifact during uninstall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoveOutcome {
    /// The artifact was present and was removed.
    Removed,
    /// The artifact was never present (nothing to do).
    NotPresent,
    /// The artifact's `overwrite`-managed file was present but its content
    /// no longer matches what install wrote -- the user edited it, so it
    /// was left in place rather than silently deleted.
    PreservedModified,
}

include!(concat!(env!("OUT_DIR"), "/bundled_integrations.rs"));

pub(crate) fn apply_resolved_artifact(
    artifact: &ResolvedArtifact,
    home: &std::path::Path,
    mcp_path: &str,
    force: bool,
) -> anyhow::Result<ApplyOutcome> {
    settle_resolved_artifact(artifact, home, mcp_path, force, Mode::Apply).map(|s| s.outcome)
}

/// An artifact's outcome and the path it applies to.
pub(crate) struct Settled {
    /// `None` only when a resolver skipped before choosing a path.
    pub target: Option<std::path::PathBuf>,
    pub outcome: ApplyOutcome,
}

/// Plan one artifact against its target and, in `Mode::Apply`, write it.
/// `Mode::Preview` runs every step up to the write -- resolvers included,
/// which only compute a path -- so `install --dry-run` reports exactly what
/// install would do (#170).
pub(crate) fn settle_resolved_artifact(
    artifact: &ResolvedArtifact,
    home: &std::path::Path,
    mcp_path: &str,
    force: bool,
    mode: Mode,
) -> anyhow::Result<Settled> {
    let (target_path, resolved_content) = match &artifact.resolver {
        Some(spec) => {
            let output = resolver::run_resolver_from_script(
                &spec.script_bytes,
                &spec.script_filename,
                &spec.command_prefix,
                mcp_path,
                home,
            )
            .with_context(|| format!("running resolver {}", spec.script_relative_path))?;
            match output {
                resolver::ResolverOutput::Ok { data } => {
                    let content = match data.content {
                        Some(v) => Some(serde_json::to_vec(&v)?),
                        None => artifact.content.clone(),
                    };
                    (std::path::PathBuf::from(data.path), content)
                }
                resolver::ResolverOutput::Skip { message } => {
                    return Ok(Settled {
                        target: None,
                        outcome: ApplyOutcome::Skipped {
                            reason: format!("resolver reported skip: {message}"),
                            manual_snippet: String::new(),
                        },
                    });
                }
                resolver::ResolverOutput::Error { message } => {
                    anyhow::bail!("resolver {} failed: {message}", spec.script_relative_path);
                }
            }
        }
        None => {
            let relative = artifact.target_relative_path.as_ref().ok_or_else(|| {
                anyhow::anyhow!("artifact has neither a static path nor a resolver")
            })?;
            (home.join(relative), artifact.content.clone())
        }
    };
    let outcome = settle_strategy(artifact, home, &target_path, resolved_content, force, mode)?;
    Ok(Settled {
        target: Some(target_path),
        outcome,
    })
}

fn settle_strategy(
    artifact: &ResolvedArtifact,
    home: &std::path::Path,
    target_path: &std::path::Path,
    resolved_content: Option<Vec<u8>>,
    force: bool,
    mode: Mode,
) -> anyhow::Result<ApplyOutcome> {
    match artifact.strategy {
        Strategy::JsonDeepMerge => {
            let content = resolved_content
                .ok_or_else(|| anyhow::anyhow!("json_deep_merge artifact has no content"))?;
            let text = std::str::from_utf8(&content)?;
            let plan = strategy::plan_json_deep_merge(target_path, text)?;
            strategy::settle(target_path, plan, mode)
        }
        Strategy::Overwrite => {
            let content = resolved_content
                .ok_or_else(|| anyhow::anyhow!("overwrite artifact has no content"))?;
            // Substitute install-time tokens ONCE, here, so the bytes the
            // ownership manifest hashes are the bytes actually on disk --
            // recording the raw bundled content instead would make every
            // token-carrying artifact read as "hand-edited" at uninstall
            // and be preserved forever (caught by
            // cmd_uninstall_removes_everything_cmd_install_wrote).
            let content = strategy::substitute_install_tokens(&content).into_owned();

            // Pre-write hand-edit guard: apply_overwrite used to write
            // unconditionally regardless of what was already on disk, so any
            // local change made to a hook (or other overwrite-strategy
            // artifact) since the last install was silently destroyed by the
            // next `infigraph install` -- with no warning, no diff, nothing.
            // The ownership manifest already existed for exactly this
            // comparison (it's what protects hand-edits on uninstall) but was
            // never consulted here, on the write side. --force bypasses this.
            //
            // A file already identical to what this install writes is not an
            // edit to protect, whatever the manifest says: that is a local fix
            // the bundled artifact has caught up to (#169). Writing it re-records
            // the hash, so the file is tracked as installed again rather than
            // skipped -- along with every later change to it -- forever.
            let already_current =
                std::fs::read(target_path).is_ok_and(|on_disk| on_disk == content);
            if !force
                && !already_current
                && ownership::hand_edited_since_install(home, target_path)?
            {
                let on_disk = strategy::read_if_present(target_path)?.unwrap_or_default();
                return Ok(ApplyOutcome::Preserved {
                    reason: format!(
                        "{} was changed since infigraph last installed it -- not overwriting. Re-run with --force to overwrite anyway.",
                        target_path.display()
                    ),
                    diff: strategy::unified_diff(target_path, &on_disk, &content),
                });
            }

            let outcome =
                strategy::settle(target_path, strategy::Plan::Write(content.clone()), mode)?;
            if mode == Mode::Apply {
                // Recorded even when unchanged: that is how a hand edit the
                // bundled artifact caught up to is adopted (#169).
                ownership::record_written(home, target_path, &content)?;
                if target_path.components().any(|c| c.as_os_str() == "hooks") {
                    make_executable(target_path)?;
                }
            }
            Ok(outcome)
        }
        Strategy::MarkerDelimited => {
            let content = resolved_content
                .ok_or_else(|| anyhow::anyhow!("marker_delimited artifact has no content"))?;
            let text = std::str::from_utf8(&content)?;
            let start = artifact
                .start
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("marker_delimited artifact missing start marker"))?;
            let end = artifact
                .end
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("marker_delimited artifact missing end marker"))?;
            let plan = strategy::plan_marker_delimited(
                target_path,
                start,
                end,
                text,
                artifact.create_if_missing,
            )?;
            strategy::settle(target_path, plan, mode)
        }
        Strategy::TomlSection => {
            let content = resolved_content
                .ok_or_else(|| anyhow::anyhow!("toml_section artifact has no content"))?;
            let text = std::str::from_utf8(&content)?;
            let key_path = artifact
                .key_path
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("toml_section artifact missing key_path"))?;
            let plan = strategy::plan_toml_section(target_path, key_path, text)?;
            strategy::settle(target_path, plan, mode)
        }
        Strategy::JsonKeyPath => {
            let content = resolved_content
                .ok_or_else(|| anyhow::anyhow!("json_key_path artifact has no content"))?;
            let text = std::str::from_utf8(&content)?;
            let key_path = artifact
                .key_path
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("json_key_path artifact missing key_path"))?;
            let plan = strategy::plan_json_key_path(target_path, key_path, text)?;
            strategy::settle(target_path, plan, mode)
        }
    }
}

/// Hook scripts run via a shebang through the user's shell, which requires
/// the executable bit -- unlike every other overwrite-strategy artifact
/// (settings.json fragments, docs), a non-executable hook script silently
/// never fires. No-op on non-Unix; Windows hook scripts aren't shipped.
#[cfg(unix)]
fn make_executable(path: &std::path::Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("failed to make {} executable", path.display()))
}

#[cfg(not(unix))]
fn make_executable(_path: &std::path::Path) -> anyhow::Result<()> {
    Ok(())
}

pub(crate) fn remove_resolved_artifact(
    artifact: &ResolvedArtifact,
    home: &std::path::Path,
    mcp_path: &str,
) -> anyhow::Result<RemoveOutcome> {
    let target_path = match &artifact.resolver {
        Some(spec) => {
            let output = resolver::run_resolver_from_script(
                &spec.script_bytes,
                &spec.script_filename,
                &spec.command_prefix,
                mcp_path,
                home,
            )
            .with_context(|| format!("running resolver {}", spec.script_relative_path))?;
            match output {
                resolver::ResolverOutput::Ok { data } => std::path::PathBuf::from(data.path),
                resolver::ResolverOutput::Skip { .. } => return Ok(RemoveOutcome::NotPresent),
                resolver::ResolverOutput::Error { message } => {
                    anyhow::bail!("resolver {} failed: {message}", spec.script_relative_path);
                }
            }
        }
        None => {
            let relative = artifact.target_relative_path.as_ref().ok_or_else(|| {
                anyhow::anyhow!("artifact has neither a static path nor a resolver")
            })?;
            home.join(relative)
        }
    };

    let removed =
        match artifact.strategy {
            Strategy::JsonDeepMerge => {
                let content = artifact
                    .content
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("json_deep_merge artifact has no content"))?;
                let text = std::str::from_utf8(content)?;
                strategy::remove_json_deep_merge(&target_path, text)?
            }
            Strategy::Overwrite => {
                if !ownership::verify_unchanged_and_clear(home, &target_path)? {
                    return Ok(RemoveOutcome::PreservedModified);
                }
                strategy::remove_overwrite(&target_path, home)?
            }
            Strategy::MarkerDelimited => {
                let start = artifact.start.as_deref().ok_or_else(|| {
                    anyhow::anyhow!("marker_delimited artifact missing start marker")
                })?;
                let end = artifact.end.as_deref().ok_or_else(|| {
                    anyhow::anyhow!("marker_delimited artifact missing end marker")
                })?;
                strategy::remove_marker_delimited(&target_path, start, end)?
            }
            Strategy::TomlSection => {
                let key_path = artifact
                    .key_path
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("toml_section artifact missing key_path"))?;
                strategy::remove_toml_section(&target_path, key_path)?
            }
            Strategy::JsonKeyPath => {
                let key_path = artifact
                    .key_path
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("json_key_path artifact missing key_path"))?;
                strategy::remove_json_key_path(&target_path, key_path)?
            }
        };

    Ok(if removed {
        RemoveOutcome::Removed
    } else {
        RemoveOutcome::NotPresent
    })
}

#[cfg(test)]
mod integration_tests {
    use super::*;

    #[test]
    fn full_discover_apply_verify_uninstall_verify_removed_cycle() {
        let bundled: &[(&str, &[u8])] = &[
            (
                "claude-code/.claude.json",
                br#"{"mcpServers":{"infigraph":{"command":"{{mcp_path}}","args":["--mcp"]}}}"#,
            ),
            (
                "claude-code/.claude/hooks/infigraph-enforce.sh",
                b"#!/usr/bin/env bash\necho enforce\n",
            ),
            (
                "claude-code/config.toml",
                br#"label = "Claude Code"

[[artifact]]
path = ".claude/CLAUDE.md"
strategy = "marker_delimited"
start = "<!-- infigraph-primary-search -->"
end = "<!-- /infigraph-primary-search -->"
content_file = "../shared/agents.md"
"#,
            ),
            (
                "shared/agents.md",
                b"## Infigraph instructions\nUse infigraph tools first.",
            ),
            (
                "codex/config.toml",
                br#"label = "Codex"

[[artifact]]
path = ".codex/config.toml"
strategy = "toml_section"
key_path = ["mcp_servers", "infigraph"]
content_file = "mcp-section.toml"
"#,
            ),
            (
                "codex/mcp-section.toml",
                b"command = \"{{mcp_path}}\"\nargs = [\"--mcp\"]",
            ),
        ];

        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let home = home_dir.path();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts = discover_artifacts(bundled, user_dir.path(), mcp_path).unwrap();
        assert_eq!(artifacts.len(), 4);

        for artifact in &artifacts {
            let outcome = apply_resolved_artifact(artifact, home, mcp_path, false).unwrap();
            assert!(
                outcome.configured(),
                "{:?} failed to apply",
                artifact.target_relative_path
            );
        }

        // Verify each landed at the expected real path with expected content --
        // .claude.json at $HOME directly (no .claude/ nesting, matching the
        // CLAUDE_CODE_SPECIAL destination it replaces), hooks nested under
        // .claude/hooks/ (stripped from the bundled claude-code/.claude/hooks/ tree).
        let claude_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap())
                .unwrap();
        assert_eq!(claude_json["mcpServers"]["infigraph"]["command"], mcp_path);

        let hook =
            std::fs::read_to_string(home.join(".claude/hooks/infigraph-enforce.sh")).unwrap();
        assert!(hook.contains("echo enforce"));

        let claude_md = std::fs::read_to_string(home.join(".claude/CLAUDE.md")).unwrap();
        assert!(claude_md.contains("Use infigraph tools first."));

        let codex_toml = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(codex_toml.contains(mcp_path));
        assert!(codex_toml.contains("[mcp_servers.infigraph]"));

        // Reapply is idempotent (no duplication) -- exercises the whole
        // pipeline's self-healing property, not just one strategy in isolation.
        for artifact in &artifacts {
            apply_resolved_artifact(artifact, home, mcp_path, false).unwrap();
        }
        let claude_json_again: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap())
                .unwrap();
        assert_eq!(
            claude_json_again["mcpServers"]["infigraph"]["args"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // Uninstall every artifact, verify each is actually gone.
        for artifact in &artifacts {
            let removed = remove_resolved_artifact(artifact, home, mcp_path).unwrap();
            assert!(
                matches!(removed, RemoveOutcome::Removed),
                "{:?} was not removed",
                artifact.target_relative_path
            );
        }

        let claude_json_after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap())
                .unwrap();
        assert!(claude_json_after["mcpServers"]["infigraph"].is_null());
        assert!(!home.join(".claude/hooks/infigraph-enforce.sh").exists());
        assert!(!std::fs::read_to_string(home.join(".claude/CLAUDE.md"))
            .unwrap()
            .contains("Use infigraph tools first."));
        assert!(!std::fs::read_to_string(home.join(".codex/config.toml"))
            .unwrap()
            .contains("[mcp_servers.infigraph]"));
    }

    #[test]
    fn user_override_end_to_end_replaces_bundled_content() {
        let bundled: &[(&str, &[u8])] = &[(
            "claude-code/.claude/hooks/infigraph-enforce.sh",
            b"#!/usr/bin/env bash\necho bundled\n",
        )];
        let user_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(user_dir.path().join("claude-code/.claude/hooks")).unwrap();
        std::fs::write(
            user_dir
                .path()
                .join("claude-code/.claude/hooks/infigraph-enforce.sh"),
            "#!/usr/bin/env bash\necho overridden\n",
        )
        .unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/bin/infigraph-mcp";

        let artifacts = discover_artifacts(bundled, user_dir.path(), mcp_path).unwrap();
        for artifact in &artifacts {
            apply_resolved_artifact(artifact, home_dir.path(), mcp_path, false).unwrap();
        }

        let content =
            std::fs::read_to_string(home_dir.path().join(".claude/hooks/infigraph-enforce.sh"))
                .unwrap();
        assert!(content.contains("echo overridden"));
    }

    #[test]
    fn resolver_driven_artifact_applies_to_resolver_computed_path() {
        let bundled: &[(&str, &[u8])] = &[
            (
                "zed/config.toml",
                br#"label = "Zed"

[[artifact]]
strategy = "json_key_path"
key_path = ["context_servers", "infigraph"]
resolver = ["./resolve-zed-path.sh"]
"#,
            ),
            (
                "zed/resolve-zed-path.sh",
                // Real resolvers (VS Code, Zed) compute a fully absolute
                // destination path themselves -- apply_resolved_artifact uses
                // `data.path` directly with no `home`-joining of its own.
                // This fixture mirrors that by reading "home" out of the
                // ResolverInput JSON on stdin and building an absolute path,
                // instead of returning a bare relative filename.
                b"#!/usr/bin/env bash\npython3 -c \"\nimport json, sys\nd = json.load(sys.stdin)\nout = {'status': 'ok', 'data': {'path': d['home'] + '/zed-settings.json', 'content': {'command': d['mcp_path'], 'args': ['--mcp'], 'env': {}}}}\nprint(json.dumps(out))\n\"\n",
            ),
        ];
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts = discover_artifacts(bundled, user_dir.path(), mcp_path).unwrap();
        assert_eq!(artifacts.len(), 1);

        let outcome =
            apply_resolved_artifact(&artifacts[0], home_dir.path(), mcp_path, false).unwrap();
        assert!(matches!(outcome, ApplyOutcome::Created));

        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home_dir.path().join("zed-settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(written["context_servers"]["infigraph"]["command"], mcp_path);

        let removed = remove_resolved_artifact(&artifacts[0], home_dir.path(), mcp_path).unwrap();
        assert!(matches!(removed, RemoveOutcome::Removed));
        let after: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home_dir.path().join("zed-settings.json")).unwrap(),
        )
        .unwrap();
        assert!(after["context_servers"]["infigraph"].is_null());
    }

    #[test]
    fn uninstall_preserves_a_hand_edited_overwrite_artifact_but_removes_an_unmodified_one() {
        let bundled: &[(&str, &[u8])] = &[
            (
                "claude-code/.claude/hooks/infigraph-enforce.sh",
                b"#!/usr/bin/env bash\necho enforce\n",
            ),
            (
                "cursor/.cursor/rules/infigraph.mdc",
                b"# Infigraph rules\nUse infigraph tools first.\n",
            ),
        ];
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let home = home_dir.path();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts = discover_artifacts(bundled, user_dir.path(), mcp_path).unwrap();
        assert_eq!(artifacts.len(), 2);

        for artifact in &artifacts {
            let outcome = apply_resolved_artifact(artifact, home, mcp_path, false).unwrap();
            assert!(outcome.configured());
        }

        let hook_path = home.join(".claude/hooks/infigraph-enforce.sh");
        let rules_path = home.join(".cursor/rules/infigraph.mdc");

        // Simulate the user hand-editing the rules file after install, but
        // leaving the hook script untouched.
        std::fs::write(&rules_path, "# Infigraph rules\nI added my own note.\n").unwrap();

        for artifact in &artifacts {
            let outcome = remove_resolved_artifact(artifact, home, mcp_path).unwrap();
            let target = artifact.target_relative_path.as_deref().unwrap();
            if target.ends_with(".mdc") {
                assert_eq!(
                    outcome,
                    RemoveOutcome::PreservedModified,
                    "hand-edited rules file should have been preserved"
                );
            } else {
                assert_eq!(
                    outcome,
                    RemoveOutcome::Removed,
                    "unmodified hook script should have been removed"
                );
            }
        }

        assert!(!hook_path.exists(), "unmodified hook script should be gone");
        assert!(rules_path.exists(), "hand-edited rules file should remain");
        assert_eq!(
            std::fs::read_to_string(&rules_path).unwrap(),
            "# Infigraph rules\nI added my own note.\n"
        );
    }

    #[test]
    fn reinstall_skips_a_hand_edited_overwrite_artifact_but_force_overwrites_it() {
        // Regression test for the Aug-9 clobber incident: apply_overwrite used
        // to write unconditionally, silently destroying a hand-edited hook (or
        // any other overwrite-strategy artifact) on the next install. This
        // proves the pre-write guard actually protects the on-disk edit, and
        // that --force still allows an explicit overwrite.
        let bundled: &[(&str, &[u8])] = &[(
            "claude-code/.claude/hooks/infigraph-enforce.sh",
            b"#!/usr/bin/env bash\necho original\n",
        )];
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let home = home_dir.path();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts = discover_artifacts(bundled, user_dir.path(), mcp_path).unwrap();
        assert_eq!(artifacts.len(), 1);
        let artifact = &artifacts[0];

        let outcome = apply_resolved_artifact(artifact, home, mcp_path, false).unwrap();
        assert!(matches!(outcome, ApplyOutcome::Created));

        let hook_path = home.join(".claude/hooks/infigraph-enforce.sh");
        std::fs::write(
            &hook_path,
            "#!/usr/bin/env bash\necho my hand-tuned version\n",
        )
        .unwrap();

        // A plain reinstall must not clobber it.
        let outcome = apply_resolved_artifact(artifact, home, mcp_path, false).unwrap();
        assert!(
            matches!(outcome, ApplyOutcome::Preserved { .. }),
            "hand-edited hook should have been preserved, not overwritten: {outcome:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&hook_path).unwrap(),
            "#!/usr/bin/env bash\necho my hand-tuned version\n",
            "hand-edited content must survive a non-forced reinstall"
        );

        // --force overrides the guard.
        let outcome = apply_resolved_artifact(artifact, home, mcp_path, true).unwrap();
        assert!(matches!(outcome, ApplyOutcome::Updated { .. }));
        assert_eq!(
            std::fs::read_to_string(&hook_path).unwrap(),
            "#!/usr/bin/env bash\necho original\n",
            "force=true should overwrite back to the bundled content"
        );
    }

    /// #169: a local edit that the bundled artifact later catches up to is no
    /// longer an edit worth preserving. Without this, a fix made by hand and
    /// then upstreamed stays "hand-edited" forever -- the manifest still holds
    /// the pre-fix hash -- and every later install silently skips the file and
    /// every future change to it.
    #[test]
    fn a_hand_edit_the_bundled_artifact_catches_up_to_is_adopted_not_preserved() {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let home = home_dir.path();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";
        let hook_path = home.join(".claude/hooks/infigraph-enforce.sh");
        let apply = |content: &'static [u8]| {
            let bundled: &[(&str, &[u8])] =
                &[("claude-code/.claude/hooks/infigraph-enforce.sh", content)];
            let artifacts = discover_artifacts(bundled, user_dir.path(), mcp_path).unwrap();
            apply_resolved_artifact(&artifacts[0], home, mcp_path, false).unwrap()
        };

        assert!(matches!(apply(b"echo v1\n"), ApplyOutcome::Created));
        std::fs::write(&hook_path, "echo v2\n").unwrap();

        // The new release ships exactly the hand-edited content.
        let outcome = apply(b"echo v2\n");
        assert!(
            matches!(outcome, ApplyOutcome::Unchanged),
            "an on-disk file identical to what install writes has nothing to preserve: {outcome:?}"
        );

        // And it is tracked as installed again: a genuine edit from here on is
        // still protected, which only holds if the manifest now has v2's hash.
        std::fs::write(&hook_path, "echo v3 local\n").unwrap();
        assert!(matches!(
            apply(b"echo v2\n"),
            ApplyOutcome::Preserved { .. }
        ));
        assert_eq!(
            std::fs::read_to_string(&hook_path).unwrap(),
            "echo v3 local\n"
        );
    }

    /// #168: tool-routing guidance has one source, `shared/tool-routing.md`,
    /// composed into every place an agent reads it: a skill where skills are
    /// supported, the always-loaded rules file where they are not. Before, the
    /// same guidance was hand-copied into three places and all three drifted.
    #[test]
    fn tool_routing_guidance_is_composed_from_one_source_into_every_agent() {
        let user_dir = tempfile::tempdir().unwrap();
        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), "/bin/infigraph-mcp")
                .unwrap();
        let content_of = |path: &str| {
            let artifact = artifacts
                .iter()
                .find(|a| a.target_relative_path.as_deref() == Some(path))
                .unwrap_or_else(|| panic!("no bundled artifact for {path}"));
            String::from_utf8(artifact.content.clone().unwrap()).unwrap()
        };
        let routing_heading = "## Infigraph — which tool answers which question";

        for skill in [
            ".claude/skills/infigraph-tool-routing/SKILL.md",
            ".codex/skills/infigraph-tool-routing/SKILL.md",
        ] {
            let body = content_of(skill);
            assert!(
                body.starts_with("---\nname: infigraph-tool-routing\n"),
                "{skill} must open with the skill's own frontmatter:\n{body}"
            );
            assert!(
                body.contains(routing_heading),
                "{skill} lacks the routing body"
            );
        }
        for rules in [
            ".cursor/rules/infigraph.mdc",
            ".windsurf/rules/infigraph.md",
        ] {
            let body = content_of(rules);
            assert!(
                body.contains("Primary Code Intelligence"),
                "{rules} lacks the instructions"
            );
            assert!(
                body.contains(routing_heading),
                "{rules} lacks the inlined routing body"
            );
        }
        // `infigraph init`'s project-level targets draw on the same files.
        assert!(crate::agent::infigraph_instructions().contains(routing_heading));

        let sources: Vec<&str> = BUNDLED_INTEGRATIONS
            .iter()
            .filter(|(_, bytes)| {
                std::str::from_utf8(bytes).is_ok_and(|text| text.contains(routing_heading))
            })
            .map(|(path, _)| *path)
            .collect();
        assert_eq!(
            sources,
            ["shared/tool-routing.md"],
            "the routing body must have one source"
        );
    }

    #[test]
    fn bundled_gemini_cli_mcp_fragment_applies_correctly() {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();
        let gemini = artifacts
            .iter()
            .find(|a| a.target_relative_path.as_deref() == Some(".gemini/settings.json"))
            .expect("gemini-cli fragment should be discovered from the bundled registry");
        assert_eq!(gemini.strategy, Strategy::JsonDeepMerge);

        apply_resolved_artifact(gemini, home_dir.path(), mcp_path, false).unwrap();
        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home_dir.path().join(".gemini/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(written["mcpServers"]["infigraph"]["command"], mcp_path);
        assert_eq!(written["mcpServers"]["infigraph"]["args"][0], "--mcp");
    }

    #[test]
    fn bundled_opencode_mcp_fragment_applies_correctly() {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();
        let opencode = artifacts
            .iter()
            .find(|a| a.target_relative_path.as_deref() == Some(".config/opencode/opencode.json"))
            .expect("opencode fragment should be discovered from the bundled registry");
        assert_eq!(opencode.strategy, Strategy::JsonDeepMerge);

        apply_resolved_artifact(opencode, home_dir.path(), mcp_path, false).unwrap();
        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home_dir.path().join(".config/opencode/opencode.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(written["mcp"]["infigraph"]["type"], "local");
        assert_eq!(written["mcp"]["infigraph"]["command"][0], mcp_path);
        assert_eq!(written["mcp"]["infigraph"]["command"][1], "--mcp");
    }

    #[test]
    fn bundled_aider_mcp_fragment_applies_correctly() {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();
        let aider = artifacts
            .iter()
            .find(|a| a.target_relative_path.as_deref() == Some(".aider/mcp.json"))
            .expect("aider fragment should be discovered from the bundled registry");
        assert_eq!(aider.strategy, Strategy::JsonDeepMerge);

        apply_resolved_artifact(aider, home_dir.path(), mcp_path, false).unwrap();
        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home_dir.path().join(".aider/mcp.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(written["mcpServers"]["infigraph"]["command"], mcp_path);
        assert_eq!(written["mcpServers"]["infigraph"]["args"][0], "--mcp");
    }

    #[test]
    fn bundled_kiro_mcp_fragment_applies_correctly() {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();
        let kiro = artifacts
            .iter()
            .find(|a| a.target_relative_path.as_deref() == Some(".kiro/settings/mcp.json"))
            .expect("kiro fragment should be discovered from the bundled registry");
        assert_eq!(kiro.strategy, Strategy::JsonDeepMerge);

        apply_resolved_artifact(kiro, home_dir.path(), mcp_path, false).unwrap();
        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home_dir.path().join(".kiro/settings/mcp.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(written["mcpServers"]["infigraph"]["command"], mcp_path);
        assert_eq!(written["mcpServers"]["infigraph"]["args"][0], "--mcp");
    }

    #[test]
    fn bundled_github_copilot_cli_mcp_fragment_applies_correctly() {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();
        let copilot = artifacts
            .iter()
            .find(|a| a.target_relative_path.as_deref() == Some(".copilot/mcp-config.json"))
            .expect("github-copilot-cli fragment should be discovered from the bundled registry");
        assert_eq!(copilot.strategy, Strategy::JsonDeepMerge);

        apply_resolved_artifact(copilot, home_dir.path(), mcp_path, false).unwrap();
        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home_dir.path().join(".copilot/mcp-config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(written["mcpServers"]["infigraph"]["command"], mcp_path);
        assert_eq!(written["mcpServers"]["infigraph"]["args"][0], "--mcp");
        // Confirmed necessary via manual testing against real Copilot CLI in
        // upstream PR #56 (intuit/infigraph): without "type": "local",
        // Copilot CLI doesn't recognize this as a local MCP server; without
        // "tools": ["*"], it isn't granted tool access.
        assert_eq!(written["mcpServers"]["infigraph"]["type"], "local");
        assert_eq!(written["mcpServers"]["infigraph"]["tools"][0], "*");
    }

    #[test]
    fn bundled_claude_json_applies_correctly() {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();
        let claude_json = artifacts
            .iter()
            .find(|a| a.target_relative_path.as_deref() == Some(".claude.json"))
            .expect("claude-code's .claude.json fragment should be discovered");
        assert_eq!(claude_json.strategy, Strategy::JsonDeepMerge);

        apply_resolved_artifact(claude_json, home_dir.path(), mcp_path, false).unwrap();
        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home_dir.path().join(".claude.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(written["mcpServers"]["infigraph"]["command"], mcp_path);
    }

    #[test]
    fn bundled_claude_md_and_reindex_skill_apply_via_manifest() {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();

        let claude_md = artifacts
            .iter()
            .find(|a| a.target_relative_path.as_deref() == Some(".claude/CLAUDE.md"))
            .expect(
                "CLAUDE.md marker_delimited artifact should be discovered from claude-code/config.toml",
            );
        assert_eq!(claude_md.strategy, Strategy::MarkerDelimited);
        // A CLAUDE.md is the user's own file: with none there, install leaves
        // it (and `.claude/`) absent; with one, it updates the block in it.
        let target = home_dir.path().join(".claude/CLAUDE.md");
        apply_resolved_artifact(claude_md, home_dir.path(), mcp_path, false).unwrap();
        assert!(!target.exists(), "install created {}", target.display());
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, "# Mine\n").unwrap();
        apply_resolved_artifact(claude_md, home_dir.path(), mcp_path, false).unwrap();
        let claude_md_content = std::fs::read_to_string(&target).unwrap();
        assert!(claude_md_content.starts_with("# Mine\n"));
        assert!(claude_md_content.contains("## Infigraph — Primary Code Intelligence"));
        assert!(claude_md_content.contains("<!-- infigraph-primary-search -->"));

        let skill = artifacts
            .iter()
            .find(|a| {
                a.target_relative_path.as_deref()
                    == Some(".claude/skills/infigraph-reindex/SKILL.md")
            })
            .expect("reindex skill artifact should be discovered from claude-code/config.toml");
        assert_eq!(skill.strategy, Strategy::Overwrite);
        apply_resolved_artifact(skill, home_dir.path(), mcp_path, false).unwrap();
        let skill_content = std::fs::read_to_string(
            home_dir
                .path()
                .join(".claude/skills/infigraph-reindex/SKILL.md"),
        )
        .unwrap();
        assert!(skill_content.starts_with("---\nname: infigraph-reindex"));
        assert!(skill_content.contains("mcp__infigraph__index_project"));
    }

    #[test]
    fn bundled_settings_json_multi_event_test() {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();
        let settings = artifacts
            .iter()
            .find(|a| a.target_relative_path.as_deref() == Some(".claude/settings.json"))
            .expect("settings.json fragment should be discovered");
        assert_eq!(settings.strategy, Strategy::JsonDeepMerge);

        apply_resolved_artifact(settings, home_dir.path(), mcp_path, false).unwrap();
        apply_resolved_artifact(settings, home_dir.path(), mcp_path, false).unwrap(); // reapply: must not duplicate

        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home_dir.path().join(".claude/settings.json")).unwrap(),
        )
        .unwrap();

        for (event, expected_count) in [
            ("PreToolUse", 3),
            ("PostToolUse", 5),
            ("UserPromptSubmit", 3),
            ("SessionStart", 1),
            ("SessionEnd", 1),
            ("PreCompact", 2),
        ] {
            let arr = written["hooks"][event]
                .as_array()
                .unwrap_or_else(|| panic!("{event} should be an array"));
            assert_eq!(
                arr.len(),
                expected_count,
                "{event} should have exactly {expected_count} entries after reapply, got {arr:?}"
            );
        }

        let enforce_command = written["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert!(enforce_command.contains("infigraph-enforce.sh"));
    }

    #[test]
    fn the_doc_guard_hook_installs_beside_the_enforcement_hook_and_uninstalls_with_it() {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let home = home_dir.path();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";
        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();
        let find = |relative: &str| {
            artifacts
                .iter()
                .find(|a| a.target_relative_path.as_deref() == Some(relative))
                .unwrap_or_else(|| panic!("{relative} should be discovered"))
        };
        let (settings, script) = (
            find(".claude/settings.json"),
            find(".claude/hooks/infigraph-doc-guard.sh"),
        );

        apply_resolved_artifact(settings, home, mcp_path, false).unwrap();
        apply_resolved_artifact(script, home, mcp_path, false).unwrap();

        let installed: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        let guard = installed["hooks"]["PreToolUse"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| {
                e["hooks"][0]["command"]
                    .as_str()
                    .unwrap()
                    .contains("doc-guard")
            })
            .expect("the doc guard is a PreToolUse entry");
        assert_eq!(guard["matcher"], "Write|Edit|MultiEdit");
        let enforce = installed["hooks"]["PreToolUse"][0]["matcher"]
            .as_str()
            .unwrap();
        assert!(
            !enforce.contains("MultiEdit"),
            "the guard is its own entry, not a widening of the enforcement hook's matcher"
        );
        assert!(home.join(".claude/hooks/infigraph-doc-guard.sh").is_file());

        remove_resolved_artifact(settings, home, mcp_path).unwrap();
        remove_resolved_artifact(script, home, mcp_path).unwrap();

        let left = std::fs::read_to_string(home.join(".claude/settings.json")).unwrap_or_default();
        assert!(!left.contains("doc-guard"), "{left}");
        assert!(!home.join(".claude/hooks/infigraph-doc-guard.sh").exists());
    }

    #[cfg(unix)]
    #[test]
    fn installed_hook_scripts_are_executable() {
        // Hook scripts run via a shebang through the user's shell -- unlike
        // every other overwrite-strategy artifact (settings.json fragments,
        // docs), a non-executable hook script silently never fires.
        use std::os::unix::fs::PermissionsExt;

        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();
        let enforce = artifacts
            .iter()
            .find(|a| {
                a.target_relative_path.as_deref() == Some(".claude/hooks/infigraph-enforce.sh")
            })
            .unwrap();
        apply_resolved_artifact(enforce, home_dir.path(), mcp_path, false).unwrap();

        let installed = home_dir.path().join(".claude/hooks/infigraph-enforce.sh");
        let mode = std::fs::metadata(&installed).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o111,
            0o111,
            "installed hook script must be executable (mode {mode:o})"
        );
    }

    #[test]
    fn bundled_enforce_hook_allows_piped_grep_but_still_blocks_bare_grep() {
        // Regression test for the grep-piping detection bug caught live this
        // session: a real Bash command filtering another command's output
        // (`cmd 2>&1 | grep -iE "error"`, explicitly allowed by this repo's
        // own CLAUDE.md guidance) must NOT be blocked, while a bare/leading
        // grep call (a real code search) must still be blocked. This checks
        // the bundled content carries the fix's `cmd_without_piped_grep`
        // logic rather than the old blanket substring check.
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();
        let enforce = artifacts
            .iter()
            .find(|a| {
                a.target_relative_path.as_deref() == Some(".claude/hooks/infigraph-enforce.sh")
            })
            .unwrap();
        apply_resolved_artifact(enforce, home_dir.path(), mcp_path, false).unwrap();
        let content =
            std::fs::read_to_string(home_dir.path().join(".claude/hooks/infigraph-enforce.sh"))
                .unwrap();
        assert!(
            content.contains("cmd_without_piped_grep"),
            "enforce.sh must carry the piped-grep exemption, not the old blanket check"
        );
        // Check the actual sed command line, not the whole file -- the fix's
        // own explanatory comment legitimately mentions "\b" as prose (why it
        // was avoided), so a whole-file substring check would false-positive
        // on that comment instead of testing the real regex.
        let sed_line = content
            .lines()
            .find(|line| line.contains("sed -E"))
            .expect("enforce.sh should contain the piped-grep sed substitution");
        assert!(
            !sed_line.contains("\\b"),
            "the sed substitution must not use \\b -- unsupported by macOS's BSD sed, \
             verified live during this fix (silently no-ops instead of erroring)"
        );
    }

    #[test]
    fn bundled_hook_scripts_have_expected_content() {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();
        for (relative, expected_substring) in [
            (".claude/hooks/infigraph-enforce.sh", "deny-by-default"),
            (
                ".claude/hooks/infigraph-edit-tracker.sh",
                "recent_edits.log",
            ),
            (".claude/hooks/infigraph-session-save.sh", "save_session"),
            (".claude/hooks/infigraph-session-reset.sh", "save_session"),
            (
                ".claude/hooks/infigraph-session-start.sh",
                "inject_session_summary",
            ),
            (
                ".claude/hooks/infigraph-session-end-save.sh",
                "unsaved-transcript",
            ),
            (
                ".claude/hooks/infigraph-clear-suggest.sh",
                "save session and type",
            ),
            (
                ".claude/hooks/infigraph-clear-guard.sh",
                "Session not saved",
            ),
            (
                ".claude/hooks/infigraph-test-context-sentinel.sh",
                "generate_test_context",
            ),
            (
                ".claude/hooks/infigraph-search-fallback-sentinel.sh",
                "search-fallback-allowed",
            ),
            (
                ".claude/hooks/infigraph-doc-guard.sh",
                "infigraph doc-guard",
            ),
        ] {
            let artifact = artifacts
                .iter()
                .find(|a| a.target_relative_path.as_deref() == Some(relative))
                .unwrap_or_else(|| panic!("{relative} should be discovered"));
            assert_eq!(artifact.strategy, Strategy::Overwrite);
            apply_resolved_artifact(artifact, home_dir.path(), mcp_path, false).unwrap();
            let content = std::fs::read_to_string(home_dir.path().join(relative)).unwrap();
            assert!(
                content.contains(expected_substring),
                "{relative} should contain {expected_substring:?}"
            );
        }
    }

    /// Session-saving guidance is compact (no per-save full narratives) and
    /// each piece of it has one source: the shared `agents.md` policy for every
    /// agent, and `save_fallback_recipe` in the session lib for every hook.
    #[test]
    fn session_continuity_guidance_is_compact_and_has_one_source() {
        let user_dir = tempfile::tempdir().unwrap();
        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), "/bin/infigraph-mcp")
                .unwrap();
        let claude_md = artifacts
            .iter()
            .find(|a| a.target_relative_path.as_deref() == Some(".claude/CLAUDE.md"))
            .and_then(|a| a.content.clone())
            .map(|bytes| String::from_utf8(bytes).unwrap())
            .expect("the bundled CLAUDE.md block");
        assert!(claude_md.contains("### Session Continuity\n"));
        for retired in ["MANDATORY", "Narrative dumps", "full session story"] {
            assert!(
                !claude_md.contains(retired),
                "the session policy must not ask for {retired:?} again:\n{claude_md}"
            );
        }

        let defining = |needle: &str| -> Vec<&str> {
            BUNDLED_INTEGRATIONS
                .iter()
                .filter(|(_, bytes)| {
                    std::str::from_utf8(bytes).is_ok_and(|text| text.contains(needle))
                })
                .map(|(path, _)| *path)
                .collect()
        };
        let lib = ["claude-code/.claude/hooks/infigraph-session-lib.sh"];
        assert_eq!(defining("save_fallback_recipe() {"), lib);
        assert_eq!(
            defining("do not probe with an empty save"),
            lib,
            "the save recipe's wording must live only in the session lib"
        );
    }

    /// Caller and impact questions are routed to the tools that answer them:
    /// the routing table once sent them all to `find_all_references`, and
    /// `trace_callers` and `transitive_impact` went unused.
    #[test]
    fn routing_sends_caller_and_impact_questions_to_the_call_graph_tools() {
        let user_dir = tempfile::tempdir().unwrap();
        let skill = discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), "/bin/infigraph-mcp")
            .unwrap()
            .into_iter()
            .find(|a| {
                a.target_relative_path.as_deref()
                    == Some(".claude/skills/infigraph-tool-routing/SKILL.md")
            })
            .and_then(|a| a.content)
            .map(|bytes| String::from_utf8(bytes).unwrap())
            .expect("the bundled routing skill");

        for row in [
            "| Who calls a function (direct callers) | `trace_callers`",
            "| What a function calls | `trace_callees`",
            "| Everything a change could affect, through indirect callers | `transitive_impact`",
        ] {
            assert!(skill.contains(row), "missing routing row {row:?}:\n{skill}");
        }
        assert!(
            !skill.contains("symbol_context"),
            "symbol_context duplicates get_doc_context and must not be routed to:\n{skill}"
        );
    }

    /// The periodic reminder hook sources the session lib, so it must work from
    /// an installed copy of both, say the compact policy, and stay silent on
    /// the nine exchanges between reminders.
    #[cfg(unix)]
    #[test]
    fn session_save_hook_reminds_every_tenth_exchange_with_the_compact_policy() {
        if tools_missing(&["jq", "python3"]) {
            return;
        }
        let (_home, hooks) = install_bundled_claude_hooks(&[
            "infigraph-session-save.sh",
            "infigraph-session-lib.sh",
        ]);
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir(project.path().join(".infigraph")).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let input = serde_json::json!({
            "session_id": "compact-policy",
            "cwd": project.path(),
            "prompt": "next",
        })
        .to_string();

        for exchange in 1..=9 {
            let out = run_hook(&hooks[0], tmp.path(), &input);
            assert!(out.status.success(), "exchange {exchange}: {out:?}");
            assert!(
                out.stdout.is_empty(),
                "exchange {exchange} must not remind: {out:?}"
            );
        }
        let out = run_hook(&hooks[0], tmp.path(), &input);
        assert!(out.status.success(), "{out:?}");
        let context = hook_additional_context(&out);
        assert!(
            context.contains("save_session once if available"),
            "{context}"
        );
        assert!(context.contains("100 words"), "{context}");
        // Routine saves ran to twice the policy while the reminder named no size.
        assert!(context.contains("under 1,000 characters"), "{context}");
        for retired in ["MANDATORY", "availability check", "pgrep", "infigraph-mcp"] {
            assert!(
                !context.contains(retired),
                "{retired:?} is back:\n{context}"
            );
        }
    }

    /// Compaction recovery and the startup restore go through the same lib:
    /// the prior session is read from disk, and the one save recipe is what the
    /// model is told to follow.
    #[cfg(unix)]
    #[test]
    fn session_start_hook_restores_through_the_shared_lib() {
        if tools_missing(&["jq", "python3"]) {
            return;
        }
        let (_home, hooks) = install_bundled_claude_hooks(&[
            "infigraph-session-start.sh",
            "infigraph-session-lib.sh",
        ]);
        let project = tempfile::tempdir().unwrap();
        let sessions = project.path().join(".infigraph/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("session_2026-10-15.json"),
            r#"{"summary":"hooks trimmed","pending_tasks":"walk the backlog"}"#,
        )
        .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let run = |source: &str| {
            let input = serde_json::json!({
                "session_id": "restore",
                "cwd": project.path(),
                "source": source,
            })
            .to_string();
            run_hook(&hooks[0], tmp.path(), &input)
        };

        let startup = hook_additional_context(&run("startup"));
        assert!(
            startup.contains("PRIOR SESSION (session_2026-10-15): Summary: hooks trimmed."),
            "{startup}"
        );
        assert!(startup.contains("Pending: walk the backlog."), "{startup}");

        // This session's key is "restore": a compaction reads only its own backup.
        let backup = sessions.join("unsaved-transcript-clear-restore.md");
        std::fs::write(&backup, "# Unsaved session context\n").unwrap();
        for source in ["clear", "compact"] {
            let context = hook_additional_context(&run(source));
            assert!(
                context.contains(backup.to_str().unwrap()),
                "{source}: {context}"
            );
            assert!(
                context.contains("do not probe with an empty save"),
                "{source}: {context}"
            );
            assert!(
                !context.contains("availability check"),
                "{source}: {context}"
            );
        }
    }

    /// Two sessions in one project keep their records and backups apart: a
    /// session restores its own record first and is told when it is shown
    /// another's, the save recipe carries its key, an ending session names its
    /// backup by it, and `/clear` takes only a backup written just now.
    #[cfg(unix)]
    #[test]
    fn session_hooks_keep_two_sessions_apart() {
        if tools_missing(&["jq", "python3"]) {
            return;
        }
        let (_home, hooks) = install_bundled_claude_hooks(&[
            "infigraph-session-start.sh",
            "infigraph-session-end-save.sh",
            "infigraph-session-lib.sh",
        ]);
        let project = tempfile::tempdir().unwrap();
        let sessions = project.path().join(".infigraph/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("session_2026-11-14_aaaa1111.json"),
            r#"{"summary":"work of A"}"#,
        )
        .unwrap();
        std::fs::write(
            sessions.join("session_2026-11-14_bbbb2222.json"),
            r#"{"summary":"work of B"}"#,
        )
        .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let start = |session: &str, source: &str| {
            let input = serde_json::json!({
                "session_id": session,
                "cwd": project.path(),
                "source": source,
            })
            .to_string();
            hook_additional_context(&run_hook(&hooks[0], tmp.path(), &input))
        };

        let a = start("AAAA1111-0000-4000-8000-000000000000", "startup");
        assert!(a.contains("Summary: work of A."), "{a}");
        assert!(!a.contains("NOT this session's"), "{a}");

        let c = start("cccc3333-0000", "startup");
        assert!(c.contains("NOT this session's record"), "{c}");

        let recipe = start("AAAA1111-0000-4000-8000-000000000000", "compact");
        assert!(
            recipe.contains("session_<UTC YYYY-MM-DD>_aaaa1111.json"),
            "{recipe}"
        );
        assert!(
            recipe.contains("Pass session=AAAA1111-0000-4000-8000-000000000000 to save_session"),
            "{recipe}"
        );

        // An ending session names its backup by its key; another session's
        // compaction does not see it, and /clear sees only a recent one.
        let transcript = project.path().join("t.jsonl");
        std::fs::write(
            &transcript,
            r#"{"type":"user","message":{"content":"hello"}}"#,
        )
        .unwrap();
        let end = serde_json::json!({
            "session_id": "AAAA1111-0000-4000-8000-000000000000",
            "cwd": project.path(),
            "transcript_path": transcript,
            "reason": "clear",
        })
        .to_string();
        let out = run_hook(&hooks[1], tmp.path(), &end);
        assert!(out.status.success(), "{out:?}");
        let backup = sessions.join("unsaved-transcript-clear-aaaa1111.md");
        assert!(
            backup.exists(),
            "{:?}",
            std::fs::read_dir(&sessions).unwrap().collect::<Vec<_>>()
        );

        assert!(start("AAAA1111-0000-4000-8000-000000000000", "compact")
            .contains(backup.to_str().unwrap()));
        assert!(
            !start("bbbb2222-0000", "compact").contains("unsaved-transcript"),
            "another session's compaction must not take this backup"
        );
        assert!(start("dddd4444-0000", "clear").contains(backup.to_str().unwrap()));

        // Aged past the window, it is nobody's to recover on /clear.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&backup)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(!start("dddd4444-0000", "clear").contains("unsaved-transcript"));
    }

    /// An install made before the cleanup holds the old "MANDATORY" block
    /// between the markers; re-installing must replace it, and only it.
    #[test]
    fn reinstall_replaces_a_retired_session_policy_block_and_keeps_the_rest() {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";
        let claude_md = home_dir.path().join(".claude/CLAUDE.md");
        std::fs::create_dir_all(claude_md.parent().unwrap()).unwrap();
        std::fs::write(
            &claude_md,
            "# My notes\n\n<!-- infigraph-primary-search -->\n\
             ### Session Continuity — MANDATORY\n\
             - **Narrative dumps:** include `narrative` with the full session story.\n\
             <!-- /infigraph-primary-search -->\n\nTail kept\n",
        )
        .unwrap();

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();
        let artifact = artifacts
            .iter()
            .find(|a| a.target_relative_path.as_deref() == Some(".claude/CLAUDE.md"))
            .unwrap();
        apply_resolved_artifact(artifact, home_dir.path(), mcp_path, false).unwrap();

        let after = std::fs::read_to_string(&claude_md).unwrap();
        assert!(after.starts_with("# My notes\n"), "{after}");
        assert!(after.trim_end().ends_with("Tail kept"), "{after}");
        assert!(after.contains("### Session Continuity\n"), "{after}");
        assert!(!after.contains("MANDATORY"), "{after}");
        assert!(!after.contains("Narrative dumps"), "{after}");
        assert_eq!(
            after.matches("<!-- infigraph-primary-search -->").count(),
            1
        );
    }

    #[test]
    fn bundled_cursor_rules_and_mcp_apply_correctly() {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();

        let rules = artifacts
            .iter()
            .find(|a| a.target_relative_path.as_deref() == Some(".cursor/rules/infigraph.mdc"))
            .expect("cursor rules artifact should be discovered from cursor/config.toml");
        assert_eq!(rules.strategy, Strategy::Overwrite);
        apply_resolved_artifact(rules, home_dir.path(), mcp_path, false).unwrap();
        let rules_content =
            std::fs::read_to_string(home_dir.path().join(".cursor/rules/infigraph.mdc")).unwrap();
        assert!(rules_content.contains("## Infigraph — Primary Code Intelligence"));

        let mcp = artifacts
            .iter()
            .find(|a| a.target_relative_path.as_deref() == Some(".cursor/mcp.json"))
            .expect("cursor mcp.json fragment should be discovered");
        assert_eq!(mcp.strategy, Strategy::JsonDeepMerge);
        apply_resolved_artifact(mcp, home_dir.path(), mcp_path, false).unwrap();
        let mcp_written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home_dir.path().join(".cursor/mcp.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(mcp_written["mcpServers"]["infigraph"]["command"], mcp_path);
    }

    #[test]
    fn bundled_windsurf_rules_and_mcp_apply_correctly() {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();

        let rules = artifacts
            .iter()
            .find(|a| a.target_relative_path.as_deref() == Some(".windsurf/rules/infigraph.md"))
            .expect("windsurf rules artifact should be discovered from windsurf/config.toml");
        assert_eq!(rules.strategy, Strategy::Overwrite);
        apply_resolved_artifact(rules, home_dir.path(), mcp_path, false).unwrap();
        let rules_content =
            std::fs::read_to_string(home_dir.path().join(".windsurf/rules/infigraph.md")).unwrap();
        assert!(rules_content.contains("## Infigraph — Primary Code Intelligence"));

        let mcp = artifacts
            .iter()
            .find(|a| {
                a.target_relative_path.as_deref() == Some(".codeium/windsurf/mcp_config.json")
            })
            .expect("windsurf mcp_config.json fragment should be discovered");
        assert_eq!(mcp.strategy, Strategy::JsonDeepMerge);
        apply_resolved_artifact(mcp, home_dir.path(), mcp_path, false).unwrap();
        let mcp_written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home_dir.path().join(".codeium/windsurf/mcp_config.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(mcp_written["mcpServers"]["infigraph"]["command"], mcp_path);
    }

    #[test]
    fn shared_agents_md_override_changes_both_cursor_and_windsurf_output() {
        let user_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(user_dir.path().join("shared")).unwrap();
        std::fs::write(
            user_dir.path().join("shared/agents.md"),
            "## Overridden instructions",
        )
        .unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();
        // The rules compose agents.md with the bundled routing body.
        const OVERRIDE_THEN_ROUTING: &str =
            "## Overridden instructions\n\n## Infigraph — which tool answers which question";

        let cursor_rules = artifacts
            .iter()
            .find(|a| a.target_relative_path.as_deref() == Some(".cursor/rules/infigraph.mdc"))
            .unwrap();
        assert!(
            String::from_utf8(cursor_rules.content.clone().unwrap())
                .unwrap()
                .starts_with(OVERRIDE_THEN_ROUTING),
            "the override must lead the composed rules, followed by the routing body"
        );

        let windsurf_rules = artifacts
            .iter()
            .find(|a| a.target_relative_path.as_deref() == Some(".windsurf/rules/infigraph.md"))
            .unwrap();
        assert!(
            String::from_utf8(windsurf_rules.content.clone().unwrap())
                .unwrap()
                .starts_with(OVERRIDE_THEN_ROUTING),
            "the override must lead the composed rules, followed by the routing body"
        );
    }

    #[test]
    fn bundled_codex_mcp_and_skill_apply_correctly() {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();

        let mcp = artifacts
            .iter()
            .find(|a| a.target_relative_path.as_deref() == Some(".codex/config.toml"))
            .expect("codex toml_section MCP artifact should be discovered");
        assert_eq!(mcp.strategy, Strategy::TomlSection);
        assert_eq!(
            mcp.key_path,
            Some(vec!["mcp_servers".to_string(), "infigraph".to_string()])
        );
        apply_resolved_artifact(mcp, home_dir.path(), mcp_path, false).unwrap();
        let toml_content =
            std::fs::read_to_string(home_dir.path().join(".codex/config.toml")).unwrap();
        assert!(toml_content.contains("[mcp_servers.infigraph]"));
        assert!(toml_content.contains(mcp_path));

        let skill = artifacts
            .iter()
            .find(|a| {
                a.target_relative_path.as_deref()
                    == Some(".codex/skills/infigraph-reindex/SKILL.md")
            })
            .expect("codex reindex skill artifact should be discovered");
        assert_eq!(skill.strategy, Strategy::Overwrite);
        apply_resolved_artifact(skill, home_dir.path(), mcp_path, false).unwrap();
        let skill_content = std::fs::read_to_string(
            home_dir
                .path()
                .join(".codex/skills/infigraph-reindex/SKILL.md"),
        )
        .unwrap();
        assert!(skill_content.starts_with("---\nname: infigraph-reindex"));
    }

    #[test]
    fn bundled_codex_toml_reapply_does_not_duplicate_section() {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();
        let mcp = artifacts
            .iter()
            .find(|a| a.target_relative_path.as_deref() == Some(".codex/config.toml"))
            .unwrap();

        apply_resolved_artifact(mcp, home_dir.path(), mcp_path, false).unwrap();
        apply_resolved_artifact(mcp, home_dir.path(), mcp_path, false).unwrap();

        let toml_content =
            std::fs::read_to_string(home_dir.path().join(".codex/config.toml")).unwrap();
        assert_eq!(toml_content.matches("[mcp_servers.infigraph]").count(), 1);
    }

    #[test]
    fn bundled_vscode_resolver_resolves_path_and_uses_local_content() {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();
        let vscode = artifacts
            .iter()
            .find(|a| a.integration_label == "VS Code")
            .expect("VS Code resolver artifact should be discovered");
        assert_eq!(vscode.strategy, Strategy::JsonDeepMerge);
        assert!(vscode.target_relative_path.is_none());
        assert!(vscode.resolver.is_some());

        let outcome = apply_resolved_artifact(vscode, home_dir.path(), mcp_path, false).unwrap();
        assert!(matches!(outcome, ApplyOutcome::Created));

        // The resolver branches on OS -- assert against whichever path it
        // actually resolved to for the OS running this test.
        let expected_suffix = match std::env::consts::OS {
            "macos" => "Library/Application Support/Code/User/mcp.json",
            "linux" => ".config/Code/User/mcp.json",
            "windows" => "AppData/Roaming/Code/User/mcp.json",
            other => panic!("unhandled test OS {other}"),
        };
        let path = home_dir.path().join(expected_suffix);
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written["servers"]["infigraph"]["command"], mcp_path);
    }

    #[test]
    fn bundled_zed_resolver_resolves_path_and_content() {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";

        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();
        let zed = artifacts
            .iter()
            .find(|a| a.integration_label == "Zed")
            .expect("Zed resolver artifact should be discovered");
        assert_eq!(zed.strategy, Strategy::JsonKeyPath);
        assert_eq!(
            zed.key_path,
            Some(vec!["context_servers".to_string(), "infigraph".to_string()])
        );
        assert!(zed.target_relative_path.is_none());

        let outcome = apply_resolved_artifact(zed, home_dir.path(), mcp_path, false).unwrap();
        assert!(matches!(outcome, ApplyOutcome::Created));

        let expected_suffix = match std::env::consts::OS {
            "macos" => "Library/Application Support/Zed/settings.json",
            "linux" => ".config/zed/settings.json",
            "windows" => "AppData/Roaming/Zed/settings.json",
            other => panic!("unhandled test OS {other}"),
        };
        let path = home_dir.path().join(expected_suffix);
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written["context_servers"]["infigraph"]["command"], mcp_path);
        assert_eq!(written["context_servers"]["infigraph"]["args"][0], "--mcp");
    }

    /// #169: the bundled SessionEnd cleanup hook used to `kill -9` every
    /// infigraph-mcp that appeared after SessionStart -- including one a
    /// *different* session had just started, which killed that session's live
    /// MCP server mid-conversation. It must kill only processes owned by this
    /// session's own `claude` process (its child, or the worker one hop below)
    /// and leave an unrelated server alone.
    ///
    /// This test process stands in for `claude`: its pid is the recorded
    /// marker. Every kill the hook can make is confined to processes this test
    /// parented, so it is safe on a machine running real infigraph servers.
    #[cfg(unix)]
    #[test]
    fn bundled_session_cleanup_kills_only_this_sessions_mcp_processes() {
        if hook_tools_missing() {
            return;
        }
        let (_home, hook) = install_bundled_claude_hook("infigraph-process-cleanup.sh");

        // Its `ps` line matches the hook's pattern (`/infigraph-mcp --mcp`).
        let scratch = tempfile::tempdir().unwrap();
        let fake = fake_mcp_server(scratch.path());

        // This session's own server: a direct child of the stand-in `claude`.
        let mut ours = std::process::Command::new(&fake)
            .arg("--mcp")
            .spawn()
            .unwrap();
        // Another session's server: started from a shell that exits at once,
        // so it is reparented away from this process entirely.
        let unrelated_pid_file = scratch.path().join("unrelated.pid");
        std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(
                "'{}' --mcp >/dev/null 2>&1 & echo $! > '{}'",
                fake.display(),
                unrelated_pid_file.display()
            ))
            .status()
            .unwrap();
        let unrelated: i32 = std::fs::read_to_string(&unrelated_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let alive = |pid: i32| unsafe { libc::kill(pid, 0) } == 0;

        let tmp = tempfile::tempdir().unwrap();
        let track_dir = tmp.path().join("infigraph-proc-track");
        std::fs::create_dir_all(&track_dir).unwrap();
        std::fs::write(
            track_dir.join("t169.claude_pid"),
            std::process::id().to_string(),
        )
        .unwrap();

        let hook_status = run_hook(&hook, tmp.path(), r#"{"session_id":"t169"}"#).status;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let ours_gone = loop {
            if ours.try_wait().unwrap().is_some() {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        let unrelated_survived = alive(unrelated);

        // Clean up before asserting, so a failure cannot leak either process.
        let _ = ours.kill();
        let _ = ours.wait();
        unsafe { libc::kill(unrelated, libc::SIGKILL) };

        assert!(hook_status.success(), "the hook must exit 0");
        assert!(
            ours_gone,
            "this session's own MCP server (a child of the recorded claude pid) must be killed"
        );
        assert!(
            unrelated_survived,
            "a server this session does not own must never be killed"
        );
    }

    /// The sentinel lets raw tools through for five minutes, so it is written
    /// only on a tool's own "found nothing" line -- never on a count that ends
    /// in 0 or on source text quoting such a line.
    #[cfg(unix)]
    #[test]
    fn bundled_search_sentinel_opens_only_when_a_search_finds_nothing() {
        if hook_tools_missing() {
            return;
        }
        let (_home, hook) = install_bundled_claude_hook("infigraph-search-fallback-sentinel.sh");
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join(".infigraph")).unwrap();
        let sentinel = project.path().join(".infigraph/.search-fallback-allowed");
        let opened = |response: serde_json::Value| -> bool {
            let _ = std::fs::remove_file(&sentinel);
            let input = serde_json::json!({
                "tool_name": "mcp__infigraph__search",
                "cwd": project.path(),
                "tool_response": response,
            });
            let out = run_hook(&hook, project.path(), &input.to_string());
            assert!(out.status.success(), "the hook must exit 0: {out:?}");
            sentinel.exists()
        };
        // An MCP result reaches the hook as content blocks.
        let blocks = |text: &str| serde_json::json!([{"type": "text", "text": text}]);

        for nothing in [
            "Search: 'x' (0 symbol results, 0 text matches)\n\n\nNo results for 'x'",
            "[stale] 1 file changed\nSearch: 'x' (0 symbol results, 0 text matches)\n",
            "No matches for 'x'",
            "No files match '**/*.zig'.",
            "No files indexed. Run index_project first.",
        ] {
            assert!(opened(blocks(nothing)), "{nothing}");
            assert!(opened(serde_json::json!(nothing)), "as a string: {nothing}");
        }
        for something in [
            "Search: 'x' (10 symbol results, 0 text matches)\n",
            "Search: 'x' (1 symbol results, 0 text matches)\n",
            "Search: 'x' (0 symbol results, 20 text matches)\n",
            "src/a.py\nsrc/b.py",
            "Search: 'x' (1 symbol results, 1 text matches)\n\
             src/a.rs:3: return \"No matches for 'x', 0 results\"",
        ] {
            assert!(!opened(blocks(something)), "{something}");
        }
    }

    /// #168: the enforcement hook's denials name the tool that answers the
    /// question and never offer the agent a bypass it can write for itself --
    /// agents took that bypass as a routine workaround. And a command word
    /// the shell never runs, inside quotes or a heredoc body, must not block
    /// a command: that is how `gh issue create --title "..grep.."` and commit
    /// messages mentioning rg were refused. A `grep`/`rg` in Bash is never
    /// denied (what it is rewritten into: `tests/hook_enforce.rs`).
    #[cfg(unix)]
    #[test]
    fn bundled_enforce_hook_routes_searches_and_ignores_unexecuted_text() {
        if hook_tools_missing() {
            return;
        }
        let (_home, hook) = install_bundled_claude_hook("infigraph-enforce.sh");
        // The hook allows everything while no infigraph-mcp process exists.
        let scratch = tempfile::tempdir().unwrap();
        let mut server = std::process::Command::new(fake_mcp_server(scratch.path()))
            .spawn()
            .unwrap();
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join(".infigraph")).unwrap();
        // A git repo whose `target/` is ignored: a `find` there searches no
        // indexed code (#76).
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(project.path())
            .status()
            .unwrap()
            .success());
        std::fs::write(project.path().join(".gitignore"), "target/\n").unwrap();
        std::fs::create_dir_all(project.path().join("target/debug")).unwrap();
        // Skipped by infigraph whether or not git ignores it.
        std::fs::create_dir_all(project.path().join("packages/a/node_modules")).unwrap();
        let cwd = project.path().to_str().unwrap();
        let outside = scratch.path().to_str().unwrap();

        // The denial reason, or None when the call is allowed.
        let decide = |tool: &str, tool_input: serde_json::Value| -> Option<String> {
            let input =
                serde_json::json!({"tool_name": tool, "cwd": cwd, "tool_input": tool_input});
            let out = run_hook(&hook, scratch.path(), &input.to_string());
            assert!(out.status.success(), "the hook must exit 0: {out:?}");
            let stdout = String::from_utf8(out.stdout).unwrap();
            if stdout.trim().is_empty() {
                return None;
            }
            let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
            // A rewritten command (where an `infigraph` is on PATH) carries
            // no decision: it is not a denial.
            v["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .map(String::from)
        };
        let bash = |cmd: &str| decide("Bash", serde_json::json!({ "command": cmd }));
        let source = format!("{cwd}/src/lib.rs");
        let read = |rel: &str| {
            decide(
                "Read",
                serde_json::json!({ "file_path": format!("{cwd}/{rel}") }),
            )
        };

        // (case, decision, what a denial must name -- None means allowed)
        let decisions = [
            (
                "Grep",
                decide("Grep", serde_json::json!({"pattern": "foo"})),
                Some("regex=true"),
            ),
            ("bare grep", bash("grep -rn foo src"), None),
            ("rg after &&", bash("cd src && rg foo"), None),
            (
                "grep after a heredoc ends",
                bash("cat <<EOF > notes.txt\nrg is text here\nEOF\ngrep -rn foo src"),
                None,
            ),
            (
                "find -name",
                bash("find . -name '*.rs'"),
                Some("list_files"),
            ),
            (
                "Glob",
                decide("Glob", serde_json::json!({"pattern": "**/*.rs"})),
                Some("list_files"),
            ),
            (
                "Read without offset",
                decide("Read", serde_json::json!({ "file_path": source })),
                Some("get_symbols_in_file"),
            ),
            ("piped filter", bash("cargo test 2>&1 | grep FAILED"), None),
            ("piped rg", bash("git diff | rg foo"), None),
            ("|& piped grep", bash("cargo build |& grep error"), None),
            ("|& piped rg", bash("cargo build |&rg warning"), None),
            (
                "grep reading a file, then piped",
                bash("grep -n foo src/lib.rs | head"),
                None,
            ),
            (
                "word in a quoted title",
                bash(r#"gh issue create --title "grep and rg are blocked" --body-file b.md"#),
                None,
            ),
            (
                "word in a heredoc body",
                bash("git commit -F - <<'EOF'\nfix: rg false positive\ngrep in the body\nEOF"),
                None,
            ),
            (
                "heredoc with quotes inside a quoted substitution",
                bash("git commit -m \"$(cat <<'EOF'\nsearch: \"grep\" quoted\nEOF\n)\""),
                None,
            ),
            (
                "word in a multi-line quoted message",
                bash("git commit -m \"subject\n\ngrep in the body\""),
                None,
            ),
            ("quoted find", bash("echo 'find . -name x'"), None),
            (
                "Read with offset",
                decide(
                    "Read",
                    serde_json::json!({ "file_path": source, "offset": 10 }),
                ),
                None,
            ),
            // #76: the hook fails open for anything it cannot positively call
            // indexed code. Docs, configs and markup are read directly.
            ("Read markdown", read("README.md"), None),
            ("Read toml", read("Cargo.toml"), None),
            ("Read yaml", read(".github/workflows/ci.yml"), None),
            ("Read json", read("package.json"), None),
            ("Read xml", read("pom.xml"), None),
            ("Read ini", read("setup.cfg"), None),
            ("Read html", read("docs/index.html"), None),
            (
                "Read python",
                read("app/main.py"),
                Some("get_symbols_in_file"),
            ),
            (
                "find in an ignored dir",
                bash("find target -name '*.o' -delete"),
                None,
            ),
            (
                "find outside the project",
                bash("find /tmp -name '*.log'"),
                None,
            ),
            (
                "find over the project and an ignored dir",
                bash("find target src -name '*.rs'"),
                Some("list_files"),
            ),
            (
                "find after a cd with a redirect",
                bash(&format!("cd {outside} 2>/dev/null && find . -name '*.rs'")),
                None,
            ),
            (
                "find after a cd on its own line",
                bash(&format!("cd {outside}\nfind . -name '*.rs'")),
                None,
            ),
            (
                "find after a cd to a variable",
                bash("cd \"$DIR\" && find . -name '*.rs'"),
                None,
            ),
            (
                "find after a cd to a command's output",
                bash("cd $(mktemp -d) && find . -name '*.rs'"),
                None,
            ),
            (
                "find after a cd to the previous directory",
                bash("cd - && find src -name '*.rs'"),
                None,
            ),
            (
                "find by absolute path after an unreadable cd",
                bash(&format!("cd \"$DIR\" && find {cwd}/src -name '*.rs'")),
                Some("list_files"),
            ),
            (
                "find in the home directory",
                bash("find ~/no-such-directory -name '*.rs'"),
                None,
            ),
            (
                "find under a quoted variable",
                bash("find \"$SRC\" -name '*.rs'"),
                None,
            ),
            (
                "find under a command substitution",
                bash("find $(git rev-parse --show-toplevel) -name '*.rs'"),
                None,
            ),
            (
                "find for files that are not code",
                bash("find . -name '*.node' -o -name '*.json'"),
                None,
            ),
            (
                "find for files that are not code, pruned by path",
                bash("find packages -name '*.node' -not -path '*/node_modules/*'"),
                None,
            ),
            (
                "find with a negated group of names",
                bash("find . -not \\( -name '*.md' -o -name '*.txt' \\)"),
                Some("list_files"),
            ),
            (
                "find in node_modules itself",
                bash("find packages/a/node_modules -name '*.ts'"),
                None,
            ),
            (
                "a multi-line message that mentions find",
                bash("git commit -m \"subject\n\nfind . -name x.rs\""),
                None,
            ),
            (
                "find over a quoted project dir",
                bash("find \"src\" -name \"*.rs\""),
                Some("list_files"),
            ),
            (
                "find for everything but non-code files",
                bash("find . -not -name '*.md'"),
                Some("list_files"),
            ),
            (
                "find with an escaped negation",
                bash("find . \\! -name '*.md'"),
                Some("list_files"),
            ),
            (
                "find for a name with no extension",
                bash("find . -name 'parser*'"),
                Some("list_files"),
            ),
            (
                "a second find, over code",
                bash("find . -name '*.md'; find . -name '*.rs'"),
                Some("list_files"),
            ),
        ];

        // Stop the stand-in before asserting, so a failure cannot leak it.
        let _ = server.kill();
        let _ = server.wait();

        for (case, decision, names) in decisions {
            match (decision, names) {
                (None, None) => {}
                (Some(reason), Some(names)) => {
                    assert!(
                        reason.contains(names),
                        "{case}: denial must name {names}: {reason}"
                    );
                    assert!(
                        reason.contains("infigraph-tool-routing")
                            && reason.contains("tell the user"),
                        "{case}: denial must point at the skill and the user: {reason}"
                    );
                    assert!(
                        !reason.contains(".search-fallback-allowed"),
                        "{case}: denial must not offer a self-written bypass: {reason}"
                    );
                }
                (decision, names) => {
                    panic!("{case}: expected denial naming {names:?}, got {decision:?}")
                }
            }
        }
    }

    /// The worktree hook's fixture: a git repo with one commit, a fake
    /// `infigraph` first on PATH that appends its argv to a log, and a way to
    /// run one `git worktree` command between the hook's Pre and Post runs.
    #[cfg(unix)]
    struct WorktreeHookFixture {
        _home: tempfile::TempDir,
        hook: std::path::PathBuf,
        tmp: tempfile::TempDir,
        main: std::path::PathBuf,
        calls: std::path::PathBuf,
        path_env: std::ffi::OsString,
    }

    #[cfg(unix)]
    impl WorktreeHookFixture {
        fn new(infigraph_project: bool) -> Self {
            let (home, hook) = install_bundled_claude_hook("infigraph-worktree.sh");
            let tmp = tempfile::tempdir().unwrap();
            let main = tmp.path().join("main");
            std::fs::create_dir_all(&main).unwrap();
            let main = main.canonicalize().unwrap();
            for args in [
                &["init", "-q"][..],
                &[
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "user.name=t",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "i",
                ],
            ] {
                assert!(std::process::Command::new("git")
                    .args(args)
                    .current_dir(&main)
                    .status()
                    .unwrap()
                    .success());
            }
            if infigraph_project {
                std::fs::create_dir_all(main.join(".infigraph")).unwrap();
            }
            let bin = tmp.path().join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let calls = tmp.path().join("calls.log");
            let fake = bin.join("infigraph");
            std::fs::write(
                &fake,
                // `daemon-stop` acts on the directory it runs in, so log that.
                format!(
                    "#!/bin/sh\ncase \"$1\" in daemon-stop) echo \"$* @$(pwd -P)\" ;; *) echo \"$*\" ;; esac >> '{}'\n",
                    calls.display()
                ),
            )
            .unwrap();
            make_executable(&fake).unwrap();
            let mut path_env = bin.into_os_string();
            path_env.push(":");
            path_env.push(std::env::var_os("PATH").unwrap_or_default());
            Self {
                _home: home,
                hook,
                tmp,
                main,
                calls,
                path_env,
            }
        }

        fn snapshot(&self, id: &str) -> std::path::PathBuf {
            self.tmp
                .path()
                .join("infigraph-worktree-hook")
                .join(format!("{id}.list"))
        }

        /// Pre hook, then `git worktree <args>`, then Post hook, all as one
        /// Bash tool call with id `id`. Returns once the fake `infigraph` has
        /// logged `worktree reconcile`, the last step of the hook's chain.
        fn run(&self, id: &str, args: &[&str]) -> Vec<String> {
            self.run_as(id, args, false)
        }

        /// As [`Self::run`]; with `dash_c`, the call is spelled
        /// `git -C <main> worktree ...` from an unrelated working directory.
        fn run_as(&self, id: &str, args: &[&str], dash_c: bool) -> Vec<String> {
            let command = if dash_c {
                format!("git -C {} worktree {}", self.main.display(), args.join(" "))
            } else {
                format!("git worktree {}", args.join(" "))
            };
            let cwd = if dash_c {
                self.tmp.path().to_path_buf()
            } else {
                self.main.clone()
            };
            let input = |event: &str| {
                serde_json::json!({
                    "hook_event_name": event,
                    "tool_name": "Bash",
                    "tool_input": { "command": command },
                    "tool_use_id": id,
                    "tool_response": {},
                    "cwd": cwd,
                })
                .to_string()
            };
            let env = [("PATH", self.path_env.as_os_str())];
            let pre = run_hook_with_env(&self.hook, self.tmp.path(), &input("PreToolUse"), &env);
            assert!(pre.status.success(), "pre hook must exit 0: {pre:?}");
            assert!(
                self.snapshot(id).is_file(),
                "pre hook must snapshot the list"
            );
            assert!(std::process::Command::new("git")
                .arg("worktree")
                .args(args)
                .current_dir(&self.main)
                .status()
                .unwrap()
                .success());
            let post = run_hook_with_env(&self.hook, self.tmp.path(), &input("PostToolUse"), &env);
            assert!(post.status.success(), "post hook must exit 0: {post:?}");
            assert!(
                !self.snapshot(id).exists(),
                "post hook must consume the snapshot"
            );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let calls: Vec<String> = std::fs::read_to_string(&self.calls)
                    .unwrap_or_default()
                    .lines()
                    .map(str::to_string)
                    .collect();
                if calls.iter().any(|c| c == "worktree reconcile") {
                    let _ = std::fs::remove_file(&self.calls);
                    return calls;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the hook never ran `infigraph worktree reconcile`; calls so far: {calls:?}"
                );
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn worktree_hook_inits_an_added_worktree_and_tears_down_a_removed_one() {
        if hook_tools_missing() {
            return;
        }
        let fx = WorktreeHookFixture::new(true);
        let wt = fx.main.parent().unwrap().join("wt1");

        let calls = fx.run("toolu_add", &["add", "-q", wt.to_str().unwrap()]);
        assert_eq!(
            calls,
            vec![
                format!("worktree init {}", wt.display()),
                "worktree reconcile".to_string()
            ],
            "only the new worktree is initialised, before reconcile"
        );

        let wt_real = wt.canonicalize().unwrap();
        // What a real `worktree init` leaves behind, and what marks a
        // worktree whose daemon the hook must stop. Untracked in this repo,
        // hence `--force` (which also checks the hook skips options).
        std::fs::create_dir_all(wt.join(".infigraph")).unwrap();
        let calls = fx.run("toolu_remove", &["remove", "--force", wt.to_str().unwrap()]);
        assert_eq!(
            calls,
            vec![
                // Before git deletes it: a live daemon writing into
                // .infigraph/ makes `git worktree remove` fail half-done.
                format!("daemon-stop --wait @{}", wt_real.display()),
                format!("worktree teardown {}", wt.display()),
                "worktree reconcile".to_string()
            ],
            "only the removed worktree is torn down"
        );
        assert!(
            fx.main.join(".infigraph/worktree-hook.log").is_file(),
            "the chain's output goes to the main worktree's hook log"
        );
    }

    #[cfg(unix)]
    #[test]
    fn worktree_hook_follows_git_dash_c_to_the_repo_it_names() {
        if hook_tools_missing() {
            return;
        }
        let fx = WorktreeHookFixture::new(true);
        let wt = fx.main.parent().unwrap().join("wt1");
        let calls = fx.run_as("toolu_add_c", &["add", "-q", wt.to_str().unwrap()], true);
        assert_eq!(
            calls,
            vec![
                format!("worktree init {}", wt.display()),
                "worktree reconcile".to_string()
            ],
            "`git -C <repo>` diffs <repo>'s worktrees, not the session's cwd"
        );
    }

    #[cfg(unix)]
    #[test]
    fn worktree_hook_never_inits_a_worktree_of_a_repo_infigraph_does_not_index() {
        if hook_tools_missing() {
            return;
        }
        let fx = WorktreeHookFixture::new(false);
        let wt = fx.main.parent().unwrap().join("wt1");
        let calls = fx.run("toolu_add", &["add", "-q", wt.to_str().unwrap()]);
        assert_eq!(calls, vec!["worktree reconcile".to_string()]);
    }

    /// Hook behaviour tests need the tools the bundled hooks call.
    #[cfg(unix)]
    fn hook_tools_missing() -> bool {
        tools_missing(&["jq", "pgrep"])
    }

    /// Whether any of `tools` is not installed (logging the first), for the
    /// hooks that need a different set from [`hook_tools_missing`].
    #[cfg(unix)]
    fn tools_missing(tools: &[&str]) -> bool {
        let missing = tools.iter().find(|tool| {
            std::process::Command::new(tool)
                .arg("--version")
                .output()
                .is_err()
        });
        if let Some(tool) = missing {
            eprintln!("skipping: the hook needs {tool}, which is not installed");
        }
        missing.is_some()
    }

    /// Install one bundled Claude Code hook into a fresh home directory. The
    /// returned directory must outlive the script path.
    #[cfg(unix)]
    fn install_bundled_claude_hook(name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let (home, mut paths) = install_bundled_claude_hooks(&[name]);
        (home, paths.remove(0))
    }

    /// Install several bundled hooks into one fresh home directory, as the
    /// installer lays them down: a hook that sources a sibling script needs
    /// that sibling beside it. Paths come back in `names` order.
    #[cfg(unix)]
    fn install_bundled_claude_hooks(
        names: &[&str],
    ) -> (tempfile::TempDir, Vec<std::path::PathBuf>) {
        let user_dir = tempfile::tempdir().unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let mcp_path = "/opt/infigraph/bin/infigraph-mcp";
        let artifacts =
            discover_artifacts(BUNDLED_INTEGRATIONS, user_dir.path(), mcp_path).unwrap();
        let paths = names
            .iter()
            .map(|name| {
                let rel = format!(".claude/hooks/{name}");
                let artifact = artifacts
                    .iter()
                    .find(|a| a.target_relative_path.as_deref() == Some(rel.as_str()))
                    .unwrap_or_else(|| panic!("{rel} is not a bundled artifact"));
                apply_resolved_artifact(artifact, home_dir.path(), mcp_path, false).unwrap();
                home_dir.path().join(rel)
            })
            .collect();
        (home_dir, paths)
    }

    /// The `additionalContext` a hook printed, parsed from its stdout JSON.
    #[cfg(unix)]
    fn hook_additional_context(output: &std::process::Output) -> String {
        let reply: serde_json::Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|e| panic!("hook stdout is not JSON ({e}): {output:?}"));
        reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_else(|| panic!("no additionalContext in {reply}"))
            .to_string()
    }

    /// A stand-in MCP server: a script named `infigraph-mcp`, which is what
    /// the hooks' process checks look for. Short sleeps, so the child a
    /// SIGKILLed script leaves behind is gone within a second.
    #[cfg(unix)]
    fn fake_mcp_server(dir: &std::path::Path) -> std::path::PathBuf {
        let fake = dir.join("infigraph-mcp");
        std::fs::write(&fake, "#!/bin/sh\nwhile :; do sleep 1; done\n").unwrap();
        make_executable(&fake).unwrap();
        fake
    }

    /// Run a hook on `stdin` (its JSON input) with `TMPDIR` pointed at `tmp`.
    #[cfg(unix)]
    fn run_hook(
        hook: &std::path::Path,
        tmp: &std::path::Path,
        stdin: &str,
    ) -> std::process::Output {
        run_hook_with_env(hook, tmp, stdin, &[])
    }

    /// [`run_hook`] with extra environment variables.
    #[cfg(unix)]
    fn run_hook_with_env(
        hook: &std::path::Path,
        tmp: &std::path::Path,
        stdin: &str,
        env: &[(&str, &std::ffi::OsStr)],
    ) -> std::process::Output {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = std::process::Command::new(hook)
            .env("TMPDIR", tmp)
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }
}
