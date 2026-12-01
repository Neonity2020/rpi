//! Search tools: `grep` (regex over file contents) and `find` (glob over names).

use std::fs as stdfs;
use std::path::Path;

use regex::RegexBuilder;
use serde_json::{Value, json};

use super::{
    MAX_TOOL_OUTPUT, SKIP_DIRS, Tool, ToolContext, ToolOutcome, clip_output, looks_binary,
    object_schema, optional_bool, optional_str, optional_u64, required_str,
};

const MAX_SEARCH_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SCAN_DEPTH: usize = 24;

/// Search file contents with a regular expression.
pub struct GrepTool;

impl Tool for GrepTool {
    fn name(&self) -> &'static str {
        "grep"
    }

    fn description(&self) -> &'static str {
        "Search file contents with a regular expression. Returns path:line:text matches. \
         Skips binaries, .git, node_modules, target and similar build directories."
    }

    fn schema(&self) -> Value {
        object_schema(
            json!({
                "pattern": {"type": "string", "description": "Rust/regex pattern"},
                "path": {"type": "string", "description": "File or directory to search (default '.')"},
                "glob": {"type": "string", "description": "Only search files whose name matches this glob, e.g. '*.rs'"},
                "ignore_case": {"type": "boolean", "description": "Case-insensitive match (default false)"},
                "max_results": {"type": "integer", "description": "Maximum matches to return (default 200)"},
            }),
            &["pattern"],
        )
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> ToolOutcome {
        let pattern = match required_str(args, "pattern") {
            Ok(pattern) => pattern,
            Err(outcome) => return outcome,
        };
        let matcher = match RegexBuilder::new(&pattern)
            .case_insensitive(optional_bool(args, "ignore_case").unwrap_or(false))
            .build()
        {
            Ok(matcher) => matcher,
            Err(e) => return ToolOutcome::err(format!("invalid regex: {e}")),
        };
        let root = ctx.resolve(&optional_str(args, "path").unwrap_or_else(|| ".".into()));
        let glob = optional_str(args, "glob");
        let max_results = optional_u64(args, "max_results")
            .unwrap_or(200)
            .clamp(1, 5000) as usize;

        let mut matches: Vec<String> = Vec::new();
        let mut hit_limit = false;

        if root.is_file() {
            collect_matches(
                &root,
                ctx,
                &matcher,
                &mut matches,
                max_results,
                &mut hit_limit,
            );
        } else if root.is_dir() {
            walk_files(&root, |file| {
                if let Some(glob) = &glob {
                    let name = file.file_name().unwrap_or_default().to_string_lossy();
                    if !wildcard_match(glob, &name) {
                        return true;
                    }
                }
                collect_matches(
                    file,
                    ctx,
                    &matcher,
                    &mut matches,
                    max_results,
                    &mut hit_limit,
                );
                !hit_limit
            });
        } else {
            return ToolOutcome::err(format!("{} does not exist", ctx.display(&root)));
        }

        if matches.is_empty() {
            return ToolOutcome::ok(format!("no matches for /{pattern}/"));
        }
        let mut out = matches.join("\n");
        if hit_limit {
            out.push_str(&format!("\n[match limit of {max_results} reached]"));
        }
        ToolOutcome::ok(clip_output(&out, MAX_TOOL_OUTPUT))
    }
}

fn collect_matches(
    file: &Path,
    ctx: &ToolContext,
    matcher: &regex::Regex,
    matches: &mut Vec<String>,
    max_results: usize,
    hit_limit: &mut bool,
) {
    if matches.len() >= max_results {
        *hit_limit = true;
        return;
    }
    let Ok(text) = read_text_file_for_search(file) else {
        return;
    };
    let display = ctx.display(file);
    for (index, line) in text.lines().enumerate() {
        if matcher.is_match(line) {
            let trimmed: String = line.trim_end().chars().take(300).collect();
            matches.push(format!("{display}:{}:{trimmed}", index + 1));
            if matches.len() >= max_results {
                *hit_limit = true;
                return;
            }
        }
    }
}

fn read_text_file_for_search(path: &Path) -> std::result::Result<String, ()> {
    let metadata = stdfs::metadata(path).map_err(|_| ())?;
    if !metadata.is_file() || metadata.len() > MAX_SEARCH_FILE_BYTES {
        return Err(());
    }
    let bytes = stdfs::read(path).map_err(|_| ())?;
    if looks_binary(&bytes) {
        return Err(());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Find paths whose file name matches a glob.
pub struct FindTool;

impl Tool for FindTool {
    fn name(&self) -> &'static str {
        "find"
    }

    fn description(&self) -> &'static str {
        "Find files by glob on the file name ('*.rs', 'test_*', '*config*'). \
         Returns matching paths relative to the working directory."
    }

    fn schema(&self) -> Value {
        object_schema(
            json!({
                "pattern": {"type": "string", "description": "Glob matched against the file name"},
                "path": {"type": "string", "description": "Directory to search (default '.')"},
                "limit": {"type": "integer", "description": "Maximum results (default 300)"},
            }),
            &["pattern"],
        )
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> ToolOutcome {
        let pattern = match required_str(args, "pattern") {
            Ok(pattern) => pattern,
            Err(outcome) => return outcome,
        };
        if pattern.is_empty() {
            return ToolOutcome::err("pattern must not be empty");
        }
        let root = ctx.resolve(&optional_str(args, "path").unwrap_or_else(|| ".".into()));
        let limit = optional_u64(args, "limit").unwrap_or(300).clamp(1, 5000) as usize;
        if !root.is_dir() {
            return ToolOutcome::err(format!("{} is not a directory", ctx.display(&root)));
        }

        let mut found: Vec<String> = Vec::new();
        walk_files(&root, |file| {
            let name = file.file_name().unwrap_or_default().to_string_lossy();
            if wildcard_match(&pattern, &name) {
                found.push(ctx.display(file));
            }
            found.len() < limit
        });

        if found.is_empty() {
            return ToolOutcome::ok(format!("no files matching '{pattern}'"));
        }
        found.sort();
        found.dedup();
        let mut out = found.join("\n");
        if found.len() >= limit {
            out.push_str(&format!("\n[result limit of {limit} reached]"));
        }
        ToolOutcome::ok(clip_output(&out, MAX_TOOL_OUTPUT))
    }
}

/// Lightweight `.gitignore` rule set loaded from `.gitignore` files encountered during traversal.
#[derive(Clone, Default)]
struct IgnoreRule {
    pattern: String,
    dir_only: bool,
    anchored: bool,
    negated: bool,
    base: std::path::PathBuf,
}

impl IgnoreRule {
    fn parse(line: &str, base: &Path) -> Option<Self> {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            return None;
        }
        let (negated, rest) = match trimmed.strip_prefix('!') {
            Some(r) => (true, r),
            None => (false, trimmed),
        };
        let (dir_only, rest) = match rest.strip_suffix('/') {
            Some(r) => (true, r),
            None => (false, rest),
        };
        let (anchored, rest) = match rest.strip_prefix('/') {
            Some(r) => (true, r),
            None => (rest.contains('/'), rest),
        };
        if rest.is_empty() {
            return None;
        }
        Some(Self {
            pattern: rest.to_string(),
            dir_only,
            anchored,
            negated,
            base: base.to_path_buf(),
        })
    }

    fn matches(&self, path: &Path, is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        let Ok(rel) = path.strip_prefix(&self.base) else {
            return false;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if self.anchored {
            wildcard_match(&self.pattern, &rel_str)
        } else {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default();
            wildcard_match(&self.pattern, &name) || wildcard_match(&self.pattern, &rel_str)
        }
    }
}

fn load_gitignore(dir: &Path, rules: &mut Vec<IgnoreRule>) {
    let ignore_file = dir.join(".gitignore");
    let Ok(content) = stdfs::read_to_string(&ignore_file) else {
        return;
    };
    for line in content.lines() {
        if let Some(rule) = IgnoreRule::parse(line, dir) {
            rules.push(rule);
        }
    }
}

fn is_ignored(rules: &[IgnoreRule], path: &Path, is_dir: bool) -> bool {
    let mut ignored = false;
    for rule in rules {
        if rule.matches(path, is_dir) {
            ignored = !rule.negated;
        }
    }
    ignored
}

/// Depth-first traversal over files, skipping build/VCS directories, `.gitignore`
/// entries, and symlinked directories (which could form cycles).
fn walk_files(root: &Path, mut visit: impl FnMut(&Path) -> bool) {
    let mut initial_rules = Vec::new();
    load_gitignore(root, &mut initial_rules);
    let mut stack = vec![(root.to_path_buf(), 0usize, initial_rules)];
    while let Some((dir, depth, rules)) = stack.pop() {
        if depth > MAX_SCAN_DEPTH {
            continue;
        }
        let Ok(entries) = stdfs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let is_dir = file_type.is_dir();
            if is_dir {
                let name = entry.file_name().to_string_lossy().into_owned();
                if SKIP_DIRS.contains(&name.as_str()) {
                    continue;
                }
            }
            if is_ignored(&rules, &path, is_dir) {
                continue;
            }
            if is_dir {
                let mut child_rules = rules.clone();
                load_gitignore(&path, &mut child_rules);
                stack.push((path, depth + 1, child_rules));
            } else if file_type.is_file() && !visit(&path) {
                return;
            }
        }
    }
}

/// Shell-style glob match supporting `*` and `?`.
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut resume = 0usize;

    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            p += 1;
            resume = t;
        } else if let Some(star_index) = star {
            p = star_index + 1;
            resume += 1;
            t = resume;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::fs::WriteTool;
    use crate::tools::test_support::temp_workspace;

    #[test]
    fn wildcard_matching_covers_common_shapes() {
        assert!(wildcard_match("*.rs", "main.rs"));
        assert!(wildcard_match("*", "anything"));
        assert!(wildcard_match("test_?", "test_a"));
        assert!(wildcard_match("*config*", "my_config_file.toml"));
        assert!(!wildcard_match("*.rs", "main.py"));
        assert!(!wildcard_match("test_?", "test_ab"));
        assert!(wildcard_match("a*b*c", "axxbyyc"));
    }

    #[test]
    fn grep_finds_matches_with_line_numbers() {
        let ws = temp_workspace("grep");
        let ctx = ToolContext::new(ws.path(), false);
        WriteTool.run(
            &json!({"path": "src/a.rs", "content": "fn main() {}\nlet x = 1;\n"}),
            &ctx,
        );
        WriteTool.run(
            &json!({"path": "src/b.py", "content": "print('hi')\n"}),
            &ctx,
        );

        let outcome = GrepTool.run(&json!({"pattern": "main"}), &ctx);
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(
            outcome.content.contains("src/a.rs:1:fn main() {}"),
            "{}",
            outcome.content
        );

        let filtered = GrepTool.run(&json!({"pattern": "print", "glob": "*.rs"}), &ctx);
        assert!(
            filtered.content.contains("no matches"),
            "{}",
            filtered.content
        );
    }

    #[test]
    fn grep_reports_invalid_regex() {
        let ws = temp_workspace("grep-bad");
        let ctx = ToolContext::new(ws.path(), false);
        let outcome = GrepTool.run(&json!({"pattern": "["}), &ctx);
        assert!(outcome.is_error);
        assert!(outcome.content.contains("invalid regex"));
    }

    #[test]
    fn grep_honours_match_limit() {
        let ws = temp_workspace("grep-limit");
        let ctx = ToolContext::new(ws.path(), false);
        WriteTool.run(
            &json!({"path": "many.txt", "content": (0..50).map(|_| "hit\n").collect::<String>()}),
            &ctx,
        );
        let outcome = GrepTool.run(&json!({"pattern": "hit", "max_results": 5}), &ctx);
        assert!(
            outcome.content.contains("match limit of 5"),
            "{}",
            outcome.content
        );
        assert_eq!(outcome.content.lines().count(), 6); // 5 matches + footer
    }

    #[test]
    fn find_matches_names_and_skips_build_dirs() {
        let ws = temp_workspace("find");
        let ctx = ToolContext::new(ws.path(), false);
        WriteTool.run(&json!({"path": "src/lib.rs", "content": ""}), &ctx);
        WriteTool.run(
            &json!({"path": "target/debug/junk.rs", "content": ""}),
            &ctx,
        );
        std::fs::create_dir_all(ws.path().join("node_modules")).unwrap();
        std::fs::write(ws.path().join("node_modules/x.js"), "1").unwrap();

        let outcome = FindTool.run(&json!({"pattern": "*.rs"}), &ctx);
        assert!(!outcome.is_error, "{}", outcome.content);
        assert_eq!(outcome.content, "src/lib.rs");
    }

    #[test]
    fn grep_skips_binary_files() {
        let ws = temp_workspace("grep-bin");
        let ctx = ToolContext::new(ws.path(), false);
        std::fs::write(ws.path().join("blob.bin"), [0u8, 1, 2, 3, b'h', b'i']).unwrap();
        let outcome = GrepTool.run(&json!({"pattern": "hi"}), &ctx);
        assert!(
            outcome.content.contains("no matches"),
            "{}",
            outcome.content
        );
    }

    #[test]
    fn search_respects_gitignore_rules_and_negations() {
        let ws = temp_workspace("gitignore");
        let ctx = ToolContext::new(ws.path(), false);
        WriteTool.run(
            &json!({"path": ".gitignore", "content": "*.log\n!keep.log\ngenerated/\n"}),
            &ctx,
        );
        WriteTool.run(&json!({"path": "debug.log", "content": "needle"}), &ctx);
        WriteTool.run(&json!({"path": "keep.log", "content": "needle"}), &ctx);
        WriteTool.run(
            &json!({"path": "generated/out.txt", "content": "needle"}),
            &ctx,
        );
        WriteTool.run(&json!({"path": "src/main.rs", "content": "needle"}), &ctx);

        let outcome = GrepTool.run(&json!({"pattern": "needle"}), &ctx);
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(
            outcome.content.contains("src/main.rs"),
            "{}",
            outcome.content
        );
        assert!(outcome.content.contains("keep.log"), "{}", outcome.content);
        assert!(
            !outcome.content.contains("debug.log"),
            "{}",
            outcome.content
        );
        assert!(
            !outcome.content.contains("generated/out.txt"),
            "{}",
            outcome.content
        );
    }
}
