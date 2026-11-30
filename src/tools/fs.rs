//! File tools: `read`, `write`, `edit`, `ls`.

use std::fs as stdfs;

use serde_json::{Value, json};

use super::{
    DEFAULT_READ_LINES, MAX_READ_BYTES, MAX_TOOL_OUTPUT, Tool, ToolContext, ToolOutcome,
    clip_output, object_schema, optional_bool, optional_str, optional_u64, read_text_file,
    read_utf8_file, required_str,
};

/// Read a text file with line numbers.
pub struct ReadTool;

impl Tool for ReadTool {
    fn name(&self) -> &'static str {
        "read"
    }

    fn description(&self) -> &'static str {
        "Read a text file and return its contents with line numbers. \
         Use offset/limit for large files and read before editing."
    }

    fn schema(&self) -> Value {
        object_schema(
            json!({
                "path": {"type": "string", "description": "File path, absolute or relative to the working directory"},
                "offset": {"type": "integer", "description": "1-based line to start at (default 1)"},
                "limit": {"type": "integer", "description": "Maximum number of lines to return (default 2000)"},
            }),
            &["path"],
        )
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> ToolOutcome {
        let raw_path = match required_str(args, "path") {
            Ok(path) => path,
            Err(outcome) => return outcome,
        };
        let path = ctx.resolve(&raw_path);
        let offset = optional_u64(args, "offset").unwrap_or(1).max(1) as usize;
        let limit = optional_u64(args, "limit")
            .unwrap_or(DEFAULT_READ_LINES as u64)
            .clamp(1, 20_000) as usize;

        let text = match read_text_file(&path, MAX_READ_BYTES) {
            Ok(text) => text,
            Err(outcome) => return outcome,
        };
        if text.is_empty() {
            return ToolOutcome::ok(format!("{} is empty", ctx.display(&path)));
        }

        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        if offset > total {
            return ToolOutcome::err(format!(
                "offset {offset} is past the end of {} ({total} lines)",
                ctx.display(&path)
            ));
        }
        let end = offset.saturating_add(limit).min(total + 1);
        let mut out = String::new();
        for (index, line) in lines[offset - 1..end - 1].iter().enumerate() {
            let number = offset + index;
            let display: String = line.chars().take(2000).collect();
            if display.len() < line.len() {
                out.push_str(&format!("{number:>6}\t{display}… (line truncated)\n"));
            } else {
                out.push_str(&format!("{number:>6}\t{line}\n"));
            }
        }
        if end - 1 < total {
            out.push_str(&format!(
                "\n[showing lines {offset}-{} of {total}]",
                end - 1
            ));
        }
        ToolOutcome::ok(clip_output(&out, MAX_TOOL_OUTPUT))
    }
}

/// Create or overwrite a file.
pub struct WriteTool;

impl Tool for WriteTool {
    fn name(&self) -> &'static str {
        "write"
    }

    fn description(&self) -> &'static str {
        "Write a file, creating parent directories as needed. Overwrites existing content; \
         use the edit tool for targeted changes to existing files."
    }

    fn schema(&self) -> Value {
        object_schema(
            json!({
                "path": {"type": "string", "description": "File path"},
                "content": {"type": "string", "description": "Full file contents"},
            }),
            &["path", "content"],
        )
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> ToolOutcome {
        let raw_path = match required_str(args, "path") {
            Ok(path) => path,
            Err(outcome) => return outcome,
        };
        let content = match required_str(args, "content") {
            Ok(content) => content,
            Err(outcome) => return outcome,
        };
        let path = ctx.resolve(&raw_path);
        if path.is_dir() {
            return ToolOutcome::err(format!("{} is a directory", ctx.display(&path)));
        }
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                if let Err(e) = stdfs::create_dir_all(parent) {
                    return ToolOutcome::err(format!(
                        "cannot create parent directory {}: {e}",
                        parent.display()
                    ));
                }
            }
        }
        let before = if !path.exists() {
            Some(String::new())
        } else {
            read_utf8_file(&path, 1024 * 1024).ok()
        };
        if let Err(e) = stdfs::write(&path, content.as_bytes()) {
            return ToolOutcome::err(format!("cannot write {}: {e}", path.display()));
        }
        let label = ctx.display(&path);
        let diff = before.and_then(|old| crate::diff::unified_diff(&label, &old, &content, 2, 40));
        let lines = content.lines().count();
        ToolOutcome::ok(format!(
            "wrote {} bytes ({lines} lines) to {label}",
            content.len(),
        ))
        .with_diff(diff)
    }
}

/// Exact-string replacement inside an existing file.
pub struct EditTool;

impl Tool for EditTool {
    fn name(&self) -> &'static str {
        "edit"
    }

    fn description(&self) -> &'static str {
        "Replace an exact string in a file. old_string must match the file byte-for-byte, \
         including indentation. If it appears more than once, add surrounding context or \
         set replace_all to true."
    }

    fn schema(&self) -> Value {
        object_schema(
            json!({
                "path": {"type": "string", "description": "File path"},
                "old_string": {"type": "string", "description": "Exact text to replace"},
                "new_string": {"type": "string", "description": "Replacement text"},
                "replace_all": {"type": "boolean", "description": "Replace every occurrence (default false)"},
            }),
            &["path", "old_string", "new_string"],
        )
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> ToolOutcome {
        let raw_path = match required_str(args, "path") {
            Ok(path) => path,
            Err(outcome) => return outcome,
        };
        let old = match required_str(args, "old_string") {
            Ok(text) => text,
            Err(outcome) => return outcome,
        };
        let new = match required_str(args, "new_string") {
            Ok(text) => text,
            Err(outcome) => return outcome,
        };
        if old.is_empty() {
            return ToolOutcome::err("old_string must not be empty");
        }
        if old == new {
            return ToolOutcome::err("old_string and new_string are identical; nothing to do");
        }
        let replace_all = optional_bool(args, "replace_all").unwrap_or(false);

        let path = ctx.resolve(&raw_path);
        let text = match read_utf8_file(&path, MAX_READ_BYTES) {
            Ok(text) => text,
            Err(outcome) => return outcome,
        };
        let occurrences = text.matches(&old).count();
        if occurrences == 0 {
            return ToolOutcome::err(format!(
                "old_string not found in {}; read the file again and copy the exact text",
                ctx.display(&path)
            ));
        }
        if occurrences > 1 && !replace_all {
            return ToolOutcome::err(format!(
                "old_string appears {occurrences} times in {}; add surrounding context or set replace_all",
                ctx.display(&path)
            ));
        }
        let replaced = if replace_all {
            text.replace(&old, &new)
        } else {
            text.replacen(&old, &new, 1)
        };
        if let Err(e) = stdfs::write(&path, replaced.as_bytes()) {
            return ToolOutcome::err(format!("cannot write {}: {e}", path.display()));
        }
        let label = ctx.display(&path);
        let diff = crate::diff::unified_diff(&label, &text, &replaced, 2, 40);
        let count = if replace_all { occurrences } else { 1 };
        ToolOutcome::ok(format!(
            "replaced {count} occurrence{} in {label} ({} lines)",
            if count == 1 { "" } else { "s" },
            replaced.lines().count()
        ))
        .with_diff(diff)
    }
}

/// List a directory.
pub struct LsTool;

impl Tool for LsTool {
    fn name(&self) -> &'static str {
        "ls"
    }

    fn description(&self) -> &'static str {
        "List directory entries. Directories end with '/'."
    }

    fn schema(&self) -> Value {
        object_schema(
            json!({
                "path": {"type": "string", "description": "Directory path (default '.')"},
                "limit": {"type": "integer", "description": "Maximum entries to return (default 500)"},
            }),
            &[],
        )
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> ToolOutcome {
        let raw = optional_str(args, "path").unwrap_or_else(|| ".".to_string());
        let limit = optional_u64(args, "limit").unwrap_or(500).clamp(1, 5000) as usize;
        let dir = ctx.resolve(&raw);
        let metadata = match stdfs::metadata(&dir) {
            Ok(metadata) => metadata,
            Err(e) => {
                return ToolOutcome::err(format!("cannot stat {}: {e}", ctx.display(&dir)));
            }
        };
        if !metadata.is_dir() {
            return ToolOutcome::err(format!(
                "{} is not a directory; use the read tool",
                ctx.display(&dir)
            ));
        }
        let entries = match stdfs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => return ToolOutcome::err(format!("cannot list {}: {e}", dir.display())),
        };

        let mut rows: Vec<(String, bool, u64)> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            rows.push((name, is_dir, size));
        }
        if rows.is_empty() {
            return ToolOutcome::ok(format!("{} is empty", ctx.display(&dir)));
        }
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let total = rows.len();
        let mut out = String::new();
        for (name, is_dir, size) in rows.into_iter().take(limit) {
            if is_dir {
                out.push_str(&format!("{name}/\n"));
            } else {
                out.push_str(&format!("{name}\t{}\n", human_size(size)));
            }
        }
        if total > limit {
            out.push_str(&format!("\n[showing {limit} of {total} entries]"));
        }
        ToolOutcome::ok(clip_output(out.trim_end(), MAX_TOOL_OUTPUT))
    }
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes}B")
    } else {
        format!("{value:.1}{}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_support::temp_workspace;

    #[test]
    fn write_then_read_roundtrip_with_line_numbers() {
        let ws = temp_workspace("fs-read");
        let ctx = ToolContext::new(ws.path(), false);
        let args = json!({"path": "notes/a.txt", "content": "one\ntwo\nthree\n"});
        let wrote = WriteTool.run(&args, &ctx);
        assert!(!wrote.is_error, "{}", wrote.content);

        let read = ReadTool.run(&json!({"path": "notes/a.txt"}), &ctx);
        assert!(!read.is_error, "{}", read.content);
        assert!(read.content.contains("     1\tone"));
        assert!(read.content.contains("     3\tthree"));

        let tail = ReadTool.run(
            &json!({"path": "notes/a.txt", "offset": 2, "limit": 5}),
            &ctx,
        );
        assert!(tail.content.contains("     2\ttwo"));
        assert!(!tail.content.contains("one"));
    }

    #[test]
    fn read_reports_missing_files_and_directories() {
        let ws = temp_workspace("fs-read-missing");
        let ctx = ToolContext::new(ws.path(), false);
        let missing = ReadTool.run(&json!({"path": "nope.txt"}), &ctx);
        assert!(missing.is_error);
        let dir = ReadTool.run(&json!({"path": "."}), &ctx);
        assert!(dir.is_error);
        assert!(dir.content.contains("ls tool"));
    }

    #[test]
    fn edit_requires_unique_match_unless_replace_all() {
        let ws = temp_workspace("fs-edit");
        let ctx = ToolContext::new(ws.path(), false);
        WriteTool.run(&json!({"path": "a.txt", "content": "x\nx\ny\n"}), &ctx);

        let ambiguous = EditTool.run(
            &json!({"path": "a.txt", "old_string": "x", "new_string": "z"}),
            &ctx,
        );
        assert!(ambiguous.is_error);
        assert!(ambiguous.content.contains("appears 2 times"));

        let all = EditTool.run(
            &json!({"path": "a.txt", "old_string": "x", "new_string": "z", "replace_all": true}),
            &ctx,
        );
        assert!(!all.is_error, "{}", all.content);
        let read = ReadTool.run(&json!({"path": "a.txt"}), &ctx);
        assert_eq!(read.content.matches("z").count(), 2);
    }

    #[test]
    fn edit_reports_missing_old_string() {
        let ws = temp_workspace("fs-edit-missing");
        let ctx = ToolContext::new(ws.path(), false);
        WriteTool.run(&json!({"path": "a.txt", "content": "hello"}), &ctx);
        let outcome = EditTool.run(
            &json!({"path": "a.txt", "old_string": "absent", "new_string": "x"}),
            &ctx,
        );
        assert!(outcome.is_error);
        assert!(outcome.content.contains("not found"));
    }

    #[test]
    fn ls_marks_directories_and_sorts_them_first() {
        let ws = temp_workspace("fs-ls");
        let ctx = ToolContext::new(ws.path(), false);
        stdfs::create_dir_all(ws.path().join("src")).unwrap();
        WriteTool.run(&json!({"path": "z.txt", "content": "hi"}), &ctx);
        let outcome = LsTool.run(&json!({}), &ctx);
        assert!(!outcome.is_error, "{}", outcome.content);
        let lines: Vec<&str> = outcome.content.lines().collect();
        assert_eq!(lines[0], "src/");
        assert!(lines[1].starts_with("z.txt\t"));
    }

    #[test]
    fn writes_create_parent_directories() {
        let ws = temp_workspace("fs-mkdir");
        let ctx = ToolContext::new(ws.path(), false);
        let outcome = WriteTool.run(
            &json!({"path": "deep/nested/file.rs", "content": "fn main() {}\n"}),
            &ctx,
        );
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(ws.path().join("deep/nested/file.rs").exists());
    }

    #[test]
    fn read_clips_output_to_max_tool_output() {
        let ws = temp_workspace("fs-read-clip");
        let ctx = ToolContext::new(ws.path(), false);
        let big = (0..1200)
            .map(|i| format!("line {i:04}: {}\n", "a".repeat(60)))
            .collect::<String>();
        stdfs::write(ws.path().join("big.txt"), big).unwrap();

        let outcome = ReadTool.run(&json!({"path": "big.txt"}), &ctx);
        assert!(!outcome.is_error);
        assert!(
            outcome.content.len() <= MAX_TOOL_OUTPUT,
            "len={}",
            outcome.content.len()
        );
        assert!(outcome.content.contains("bytes omitted"));
    }

    #[test]
    fn edit_rejects_non_utf8_files_without_corrupting_them() {
        let ws = temp_workspace("fs-edit-nonutf8");
        let ctx = ToolContext::new(ws.path(), false);
        let original = vec![b'h', b'e', b'l', b'l', b'o', 0xff, 0xfe, b'\n'];
        let path = ws.path().join("latin.txt");
        stdfs::write(&path, &original).unwrap();

        let outcome = EditTool.run(
            &json!({"path": "latin.txt", "old_string": "hello", "new_string": "world"}),
            &ctx,
        );
        assert!(outcome.is_error);
        assert!(
            outcome.content.contains("not valid UTF-8"),
            "{}",
            outcome.content
        );
        assert_eq!(stdfs::read(&path).unwrap(), original);
    }
}
