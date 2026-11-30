//! `ls` tool: list directory entries.

use std::fs as stdfs;

use serde_json::{Value, json};

use crate::tools::{
    MAX_TOOL_OUTPUT, Tool, ToolContext, ToolOutcome, clip_output, object_schema, optional_str,
    optional_u64,
};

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
