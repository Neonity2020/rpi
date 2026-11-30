//! `read` tool: read a text file with line numbers.

use serde_json::{Value, json};

use crate::tools::{
    DEFAULT_READ_LINES, MAX_READ_BYTES, MAX_TOOL_OUTPUT, Tool, ToolContext, ToolOutcome,
    clip_output, object_schema, optional_u64, read_text_file, required_str,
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
