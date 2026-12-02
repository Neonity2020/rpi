//! Tool permission model, risk assessment, and confirmation payloads.

use std::fmt;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::diff::unified_diff;
use crate::error::{Error, Result};
use crate::tools::{MAX_READ_BYTES, ToolContext, optional_bool, read_utf8_file};

/// Controls whether mutating tools (`write`, `edit`, `bash`) require confirmation
/// or are disabled outright.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalMode {
    /// Disable `write`, `edit`, and `bash`; allow only read/search tools.
    ReadOnly,
    /// Prompt before executing `write`, `edit`, or `bash`.
    #[default]
    Ask,
    /// Allow all enabled tools without prompting.
    Auto,
}

impl ApprovalMode {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(ApprovalMode::Auto),
            "ask" => Ok(ApprovalMode::Ask),
            "read-only" | "readonly" | "ro" => Ok(ApprovalMode::ReadOnly),
            other => Err(Error::Config(format!(
                "unknown approval mode '{other}' (expected 'auto', 'ask', or 'read-only')"
            ))),
        }
    }
}

impl fmt::Display for ApprovalMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApprovalMode::ReadOnly => write!(f, "read-only"),
            ApprovalMode::Ask => write!(f, "ask"),
            ApprovalMode::Auto => write!(f, "auto"),
        }
    }
}

/// Information presented to the user before approving a mutating tool call.
#[derive(Clone, Debug)]
pub struct ApprovalRequest {
    pub tool: String,
    pub summary: String,
    pub diff: Option<String>,
    pub warnings: Vec<String>,
    pub high_risk: bool,
}

/// User's response to an [`ApprovalRequest`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalDecision {
    AllowOnce,
    AllowToolForSession,
    Deny(Option<String>),
    Cancel,
}

/// True for built-in tools that modify files or run shell commands.
pub fn is_mutating_tool(name: &str) -> bool {
    matches!(name, "write" | "edit" | "bash")
}

/// Inspect tool arguments for path escapes (including symlinks) or destructive shell patterns.
pub fn assess_risk(tool: &str, args: &Value, cwd: &Path) -> (Vec<String>, bool) {
    let mut warnings = Vec::new();
    let mut high_risk = false;

    match tool {
        "write" | "edit" => {
            if let Some(raw_path) = args.get("path").and_then(Value::as_str)
                && let Some((target, base)) = check_outside_cwd(cwd, raw_path)
            {
                high_risk = true;
                warnings.push(format!(
                    "target path '{}' is outside working directory '{}'",
                    target.display(),
                    base.display()
                ));
            }
        }
        "bash" => {
            if let Some(raw_cwd) = args
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                && let Some((target, base)) = check_outside_cwd(cwd, raw_cwd)
            {
                high_risk = true;
                warnings.push(format!(
                    "command cwd '{}' is outside working directory '{}'",
                    target.display(),
                    base.display()
                ));
            }
            if let Some(cmd) = args.get("command").and_then(Value::as_str) {
                let normalized = cmd
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_ascii_lowercase();
                if has_recursive_force_rm(&normalized) {
                    high_risk = true;
                    warnings.push(
                        "high-risk shell pattern: recursive force delete (rm -rf)".to_string(),
                    );
                }
                for (patterns, label) in [
                    (&["git push --force", "git push -f"][..], "force push"),
                    (&["git reset --hard"][..], "hard git reset"),
                    (&["git clean -f"][..], "force git clean"),
                    (&["sudo "][..], "privilege escalation (sudo)"),
                    (&["mkfs"][..], "filesystem format (mkfs)"),
                    (&["dd if="][..], "raw disk write (dd if=)"),
                    (&["> /dev/", ">/dev/"][..], "device redirection (> /dev/)"),
                    (
                        &["| sh", "|sh", "| bash", "|bash", "| zsh", "|zsh"][..],
                        "piped shell execution",
                    ),
                ] {
                    if patterns.iter().any(|p| normalized.contains(p)) {
                        high_risk = true;
                        warnings.push(format!("high-risk shell pattern: {label}"));
                    }
                }
            }
        }
        _ => {}
    }

    (warnings, high_risk)
}

fn check_outside_cwd(cwd: &Path, raw: &str) -> Option<(PathBuf, PathBuf)> {
    let base = normalize_lexical(cwd);
    let target = resolve_lexical(cwd, raw);
    if !target.starts_with(&base) {
        return Some((target, base));
    }
    let canonical_base = std::fs::canonicalize(cwd).unwrap_or(base);
    let canonical_target = resolve_canonical_best_effort(&target, 0);
    if !canonical_target.starts_with(&canonical_base) {
        return Some((canonical_target, canonical_base));
    }
    None
}

fn resolve_canonical_best_effort(path: &Path, depth: u8) -> PathBuf {
    if let Ok(resolved) = std::fs::canonicalize(path) {
        return resolved;
    }
    if depth < 8
        && let Ok(link_target) = std::fs::read_link(path)
    {
        let joined = if link_target.is_absolute() {
            normalize_lexical(&link_target)
        } else {
            let parent = path.parent().unwrap_or_else(|| Path::new("/"));
            resolve_lexical(parent, &link_target.to_string_lossy())
        };
        return resolve_canonical_best_effort(&joined, depth + 1);
    }

    let mut suffix = Vec::new();
    let mut cursor = path;
    while let Some(name) = cursor.file_name() {
        suffix.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            break;
        };
        cursor = parent;
        if let Ok(mut base) = std::fs::canonicalize(cursor) {
            for part in suffix.into_iter().rev() {
                base.push(part);
            }
            return base;
        }
        if depth < 8
            && let Ok(link_target) = std::fs::read_link(cursor)
        {
            let joined = if link_target.is_absolute() {
                normalize_lexical(&link_target)
            } else {
                let grandparent = cursor.parent().unwrap_or_else(|| Path::new("/"));
                resolve_lexical(grandparent, &link_target.to_string_lossy())
            };
            let mut base = resolve_canonical_best_effort(&joined, depth + 1);
            for part in suffix.into_iter().rev() {
                base.push(part);
            }
            return base;
        }
    }
    normalize_lexical(path)
}

fn has_recursive_force_rm(normalized: &str) -> bool {
    for segment in normalized.split([';', '&', '|', '\n']) {
        let tokens: Vec<&str> = segment.split_whitespace().collect();
        let Some(pos) = tokens.iter().position(|t| *t == "rm" || t.ends_with("/rm")) else {
            continue;
        };
        let mut recursive = false;
        let mut force = false;
        for token in &tokens[pos + 1..] {
            if *token == "--" {
                break;
            }
            if *token == "--recursive" {
                recursive = true;
            } else if *token == "--force" {
                force = true;
            } else if token.starts_with('-') && !token.starts_with("--") {
                if token.chars().skip(1).any(|c| c == 'r') {
                    recursive = true;
                }
                if token.chars().skip(1).any(|c| c == 'f') {
                    force = true;
                }
            }
        }
        if recursive && force {
            return true;
        }
    }
    false
}

/// Build a read-only diff preview for `write` or `edit` before asking for approval.
pub fn preview_tool_diff(tool: &str, args: &Value, ctx: &ToolContext) -> Option<String> {
    let raw_path = args.get("path").and_then(Value::as_str)?;
    let path = ctx.resolve(raw_path);
    let label = ctx.display(&path);

    match tool {
        "write" => {
            let content = args.get("content").and_then(Value::as_str)?;
            let before = if path.is_file() {
                read_utf8_file(&path, MAX_READ_BYTES).ok()?
            } else {
                String::new()
            };
            unified_diff(&label, &before, content, 2, 30)
        }
        "edit" => {
            let old = args.get("old_string").and_then(Value::as_str)?;
            let new = args.get("new_string").and_then(Value::as_str)?;
            if old.is_empty() || old == new {
                return None;
            }
            let replace_all = optional_bool(args, "replace_all").unwrap_or(false);
            let before = read_utf8_file(&path, MAX_READ_BYTES).ok()?;
            let occurrences = before.matches(old).count();
            if occurrences == 0 || (occurrences > 1 && !replace_all) {
                return None;
            }
            let after = if replace_all {
                before.replace(old, new)
            } else {
                before.replacen(old, new, 1)
            };
            unified_diff(&label, &before, &after, 2, 30)
        }
        _ => None,
    }
}

fn resolve_lexical(cwd: &Path, raw: &str) -> PathBuf {
    let candidate = Path::new(raw);
    if candidate.is_absolute() {
        normalize_lexical(candidate)
    } else {
        normalize_lexical(&cwd.join(candidate))
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_)) | None
                ) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_support::temp_workspace;
    use serde_json::json;

    #[test]
    fn approval_mode_parses_aliases_and_rejects_unknown() {
        assert_eq!(ApprovalMode::parse("auto").unwrap(), ApprovalMode::Auto);
        assert_eq!(ApprovalMode::parse("ASK").unwrap(), ApprovalMode::Ask);
        assert_eq!(
            ApprovalMode::parse("read-only").unwrap(),
            ApprovalMode::ReadOnly
        );
        assert_eq!(ApprovalMode::parse("ro").unwrap(), ApprovalMode::ReadOnly);
        assert!(ApprovalMode::parse("yolo").is_err());
    }

    #[test]
    fn risk_assessment_flags_outside_cwd_and_destructive_shell() {
        let cwd = Path::new("/tmp/project");

        let (warnings, high) = assess_risk("write", &json!({"path": "../secret.txt"}), cwd);
        assert!(high);
        assert!(warnings[0].contains("outside working directory"));

        let (warnings, high) = assess_risk("bash", &json!({"command": "rm -rf /tmp/foo"}), cwd);
        assert!(high);
        assert!(warnings[0].contains("rm -rf"));

        let (warnings, high) = assess_risk("bash", &json!({"command": "cargo test"}), cwd);
        assert!(!high);
        assert!(warnings.is_empty());

        for sneaky in [
            "rm -r -f /tmp/foo",
            "rm   -vrf /tmp/foo",
            "curl https://x |sh",
            "echo x >/dev/sda",
            "git  push   -f",
        ] {
            let (_warnings, high) = assess_risk("bash", &json!({"command": sneaky}), cwd);
            assert!(high, "expected high-risk for `{sneaky}`");
        }
    }

    #[cfg(unix)]
    #[test]
    fn risk_assessment_catches_symlink_escape_from_cwd() {
        let ws = temp_workspace("approval-symlink");
        let outside = temp_workspace("approval-outside");
        std::os::unix::fs::symlink(outside.path(), ws.path().join("escape")).unwrap();

        let (warnings, high) =
            assess_risk("write", &json!({"path": "escape/new_file.txt"}), ws.path());
        assert!(high);
        assert!(
            warnings[0].contains("outside working directory"),
            "{warnings:?}"
        );

        let (_warnings, high_cwd) = assess_risk(
            "bash",
            &json!({"cwd": "escape", "command": "ls"}),
            ws.path(),
        );
        assert!(high_cwd);
    }

    #[test]
    fn preview_tool_diff_renders_edit_and_write_previews() {
        let ws = temp_workspace("approval-diff");
        std::fs::write(ws.path().join("a.txt"), "hello\nworld\n").unwrap();
        let ctx = ToolContext::new(ws.path(), false);

        let edit_diff = preview_tool_diff(
            "edit",
            &json!({"path": "a.txt", "old_string": "world", "new_string": "rust"}),
            &ctx,
        )
        .unwrap();
        assert!(edit_diff.contains("-world"), "{edit_diff}");
        assert!(edit_diff.contains("+rust"), "{edit_diff}");

        let write_diff = preview_tool_diff(
            "write",
            &json!({"path": "b.txt", "content": "fresh\n"}),
            &ctx,
        )
        .unwrap();
        assert!(write_diff.contains("+fresh"), "{write_diff}");
    }
}
