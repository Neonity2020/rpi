//! Project convention discovery (`AGENTS.md`, `CLAUDE.md`, `.rpi/instructions.md`).
//!
//! Conventions are loaded deterministically from outermost to innermost scope
//! (global `~/.rpi/` -> repository root -> subdirectories down to `cwd`) so
//! project-specific rules override general ones while staying bounded in size.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::home_dir;
use crate::tools::looks_binary;

/// Maximum bytes kept from any single convention file.
pub const MAX_CONVENTION_FILE_BYTES: usize = 32 * 1024;
/// Maximum total bytes injected across all discovered convention files.
pub const MAX_CONVENTIONS_TOTAL_BYTES: usize = 64 * 1024;

const REPO_CANDIDATES: &[&str] = &[
    "AGENTS.md",
    ".rpi/rules.md",
    ".rpi/instructions.md",
    "CLAUDE.md",
];
const GLOBAL_CANDIDATES: &[&str] = &["AGENTS.md", "CLAUDE.md"];
const TRUNCATION_NOTE: &str = "\n… (truncated to fit convention budget)";

/// Metadata for one loaded convention file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConventionFile {
    pub path: PathBuf,
    pub label: String,
    pub bytes: usize,
    pub truncated: bool,
}

/// Discovered convention files plus the formatted prompt block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadedConventions {
    pub files: Vec<ConventionFile>,
    pub prompt_section: String,
}

/// Discover and load convention files for `cwd`, including `~/.rpi/`.
pub fn load(cwd: &Path) -> LoadedConventions {
    let global_dir = home_dir().map(|home| home.join(".rpi"));
    load_with_global_dir(cwd, global_dir.as_deref())
}

/// Discover convention files using an explicit global directory (testable without mutating `HOME`).
pub fn load_with_global_dir(cwd: &Path, global_dir: Option<&Path>) -> LoadedConventions {
    let abs_cwd = if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|dir| dir.join(cwd))
            .unwrap_or_else(|_| cwd.to_path_buf())
    };

    let mut candidates: Vec<(PathBuf, String)> = Vec::new();
    if let Some(dir) = global_dir {
        for name in GLOBAL_CANDIDATES {
            candidates.push((dir.join(name), format!("~/.rpi/{name}")));
        }
    }

    let (repo_root, dirs) = directory_chain(&abs_cwd);
    for dir in dirs {
        for rel in REPO_CANDIDATES {
            let path = dir.join(rel);
            let label = match &repo_root {
                Some(root) => path
                    .strip_prefix(root)
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| path.display().to_string()),
                None => (*rel).to_string(),
            };
            candidates.push((path, label));
        }
    }

    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut files: Vec<ConventionFile> = Vec::new();
    let mut sections: Vec<String> = Vec::new();
    let mut used_bytes = 0usize;

    for (path, label) in candidates {
        let remaining = MAX_CONVENTIONS_TOTAL_BYTES.saturating_sub(used_bytes);
        if remaining == 0 {
            break;
        }
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if !seen.insert(canonical) {
            continue;
        }
        let Ok(raw_bytes) = fs::read(&path) else {
            continue;
        };
        if looks_binary(&raw_bytes) {
            continue;
        }
        let lossy = String::from_utf8_lossy(&raw_bytes);
        let trimmed = lossy.trim();
        if trimmed.is_empty() {
            continue;
        }

        let file_limit = MAX_CONVENTION_FILE_BYTES.min(remaining);
        let (body, truncated) = truncate_with_note(trimmed, file_limit);
        let kept_bytes = body.len();
        used_bytes = used_bytes.saturating_add(kept_bytes);

        sections.push(format!("### {label}\n{body}"));
        files.push(ConventionFile {
            path,
            label,
            bytes: kept_bytes,
            truncated,
        });
    }

    let prompt_section = if sections.is_empty() {
        String::new()
    } else {
        format!(
            "Project conventions (loaded from outer to inner; closer files take precedence):\n\n{}",
            sections.join("\n\n")
        )
    };

    LoadedConventions {
        files,
        prompt_section,
    }
}

fn directory_chain(cwd: &Path) -> (Option<PathBuf>, Vec<PathBuf>) {
    let mut repo_root: Option<PathBuf> = None;
    let mut chain: Vec<PathBuf> = Vec::new();

    for ancestor in cwd.ancestors() {
        chain.push(ancestor.to_path_buf());
        if ancestor.join(".git").exists() {
            repo_root = Some(ancestor.to_path_buf());
            break;
        }
    }

    if repo_root.is_some() {
        chain.reverse();
        (repo_root, chain)
    } else {
        (None, vec![cwd.to_path_buf()])
    }
}

fn truncate_with_note(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    let slice_budget = if max_bytes > TRUNCATION_NOTE.len() + 16 {
        max_bytes - TRUNCATION_NOTE.len()
    } else {
        max_bytes
    };
    let mut end = slice_budget.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = text[..end].trim_end();
    if max_bytes > TRUNCATION_NOTE.len() {
        (format!("{prefix}{TRUNCATION_NOTE}"), true)
    } else {
        (prefix.to_string(), true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_support::temp_workspace;

    #[test]
    fn loads_global_then_repo_root_then_subdir_in_order() {
        let ws = temp_workspace("conv-order");
        let global = ws.path().join("global");
        let repo = ws.path().join("repo");
        let sub = repo.join("crates").join("api");
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(repo.join(".rpi")).unwrap();
        fs::create_dir_all(&sub).unwrap();

        fs::write(global.join("AGENTS.md"), "global rules").unwrap();
        fs::write(repo.join("AGENTS.md"), "root agents").unwrap();
        fs::write(repo.join(".rpi/rules.md"), "repo rules").unwrap();
        fs::write(repo.join(".rpi/instructions.md"), "repo rpi rules").unwrap();
        fs::write(sub.join("CLAUDE.md"), "sub claude rules").unwrap();

        let loaded = load_with_global_dir(&sub, Some(&global));
        let labels: Vec<&str> = loaded.files.iter().map(|f| f.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "~/.rpi/AGENTS.md",
                "AGENTS.md",
                ".rpi/rules.md",
                ".rpi/instructions.md",
                "crates/api/CLAUDE.md",
            ]
        );
        let global_pos = loaded.prompt_section.find("global rules").unwrap();
        let root_pos = loaded.prompt_section.find("root agents").unwrap();
        let rules_pos = loaded.prompt_section.find("repo rules").unwrap();
        let rpi_pos = loaded.prompt_section.find("repo rpi rules").unwrap();
        let sub_pos = loaded.prompt_section.find("sub claude rules").unwrap();
        assert!(
            global_pos < root_pos
                && root_pos < rules_pos
                && rules_pos < rpi_pos
                && rpi_pos < sub_pos
        );
    }

    #[test]
    fn does_not_escape_non_git_directory() {
        let ws = temp_workspace("conv-nogit");
        let parent = ws.path().join("parent");
        let child = parent.join("child");
        fs::create_dir_all(&child).unwrap();
        fs::write(parent.join("AGENTS.md"), "parent secret rule").unwrap();
        fs::write(child.join("AGENTS.md"), "child rule").unwrap();

        let loaded = load_with_global_dir(&child, None);
        assert_eq!(loaded.files.len(), 1);
        assert_eq!(loaded.files[0].label, "AGENTS.md");
        assert!(!loaded.prompt_section.contains("parent secret rule"));
        assert!(loaded.prompt_section.contains("child rule"));
    }

    #[test]
    fn deduplicates_canonical_paths_and_skips_empty_or_binary_files() {
        let ws = temp_workspace("conv-dedup");
        let repo = ws.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join("AGENTS.md"), "   \n\t\n").unwrap();
        fs::write(repo.join("CLAUDE.md"), [0u8, 1, 2, b'a']).unwrap();
        fs::create_dir_all(repo.join(".rpi")).unwrap();
        fs::write(repo.join(".rpi/instructions.md"), "valid rules").unwrap();

        // Point global_dir to the same repo dir to verify canonical deduplication.
        let loaded = load_with_global_dir(&repo, Some(&repo));
        assert_eq!(loaded.files.len(), 1);
        assert_eq!(loaded.files[0].label, ".rpi/instructions.md");
    }

    #[test]
    fn truncates_oversized_files_on_utf8_boundaries_and_caps_total_budget() {
        let ws = temp_workspace("conv-budget");
        let repo = ws.path().join("repo");
        let sub1 = repo.join("a");
        let sub2 = sub1.join("b");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&sub2).unwrap();

        // Multi-byte UTF-8 characters so char boundary handling is exercised.
        let chunk = "规则测试".repeat(4_000); // 48 KB > MAX_CONVENTION_FILE_BYTES
        fs::write(repo.join("AGENTS.md"), &chunk).unwrap();
        fs::write(sub1.join("AGENTS.md"), &chunk).unwrap();
        fs::write(sub2.join("AGENTS.md"), &chunk).unwrap();

        let loaded = load_with_global_dir(&sub2, None);
        assert!(loaded.files.len() >= 2);
        assert!(loaded.files[0].truncated);
        assert!(loaded.files[0].bytes <= MAX_CONVENTION_FILE_BYTES);
        let total_kept: usize = loaded.files.iter().map(|f| f.bytes).sum();
        assert!(total_kept <= MAX_CONVENTIONS_TOTAL_BYTES);
    }
}
