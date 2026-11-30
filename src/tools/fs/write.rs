//! `write` tool: create or overwrite a file.

use std::fs as stdfs;

use serde_json::{Value, json};

use crate::tools::{Tool, ToolContext, ToolOutcome, object_schema, read_utf8_file, required_str};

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
