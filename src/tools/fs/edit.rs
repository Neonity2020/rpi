//! `edit` tool: exact-string replacement inside an existing file.

use std::fs as stdfs;

use serde_json::{Value, json};

use crate::tools::{
    MAX_READ_BYTES, Tool, ToolContext, ToolOutcome, object_schema, optional_bool, read_utf8_file,
    required_str,
};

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
