//! Tool layer: the contract, the registry, and shared argument/format helpers.
//!
//! Tools are synchronous and side-effecting on purpose: the agent loop is the
//! only scheduler, so there is exactly one tool running at a time and no
//! locking is needed. A panic inside a tool is contained by the registry and
//! reported to the model as a failed tool result rather than killing the
//! session.

pub mod fs;
pub mod search;
pub mod shell;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde_json::{Value, json};

use crate::provider::ToolSpec;

/// Largest tool payload handed back to the model (bytes).
pub const MAX_TOOL_OUTPUT: usize = 32 * 1024;
/// Largest file the `read` tool will load (bytes).
pub const MAX_READ_BYTES: u64 = 4 * 1024 * 1024;
/// Default number of lines `read` returns.
pub const DEFAULT_READ_LINES: usize = 2000;

/// Directory names never traversed by `grep`/`find`.
pub(crate) const SKIP_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "target",
    "dist",
    "build",
    ".venv",
    "venv",
    "__pycache__",
    ".next",
    ".cache",
    ".idea",
    ".gradle",
    ".terraform",
];

/// Result of one tool invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutcome {
    pub content: String,
    pub is_error: bool,
    pub diff: Option<String>,
}

impl ToolOutcome {
    pub fn ok(content: impl Into<String>) -> Self {
        ToolOutcome {
            content: content.into(),
            is_error: false,
            diff: None,
        }
    }

    pub fn err(content: impl Into<String>) -> Self {
        ToolOutcome {
            content: content.into(),
            is_error: true,
            diff: None,
        }
    }

    pub fn with_diff(mut self, diff: Option<String>) -> Self {
        self.diff = diff;
        self
    }

    /// First line, clipped, for compact UI rendering.
    pub fn summary(&self, max_chars: usize) -> String {
        let first = self.content.lines().next().unwrap_or_default().trim();
        let mut summary: String = first.chars().take(max_chars).collect();
        let lines = self.content.lines().count();
        if lines > 1 {
            summary.push_str(&format!(" … (+{} lines)", lines - 1));
        }
        summary
    }
}

/// Everything a tool needs to know about its environment.
#[derive(Clone, Debug)]
pub struct ToolContext {
    pub cwd: PathBuf,
    pub allow_shell: bool,
    pub cancel: Arc<AtomicBool>,
}

impl ToolContext {
    pub fn new(cwd: impl Into<PathBuf>, allow_shell: bool) -> Self {
        ToolContext {
            cwd: cwd.into(),
            allow_shell,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = cancel;
        self
    }

    /// Resolve a user/model supplied path against the working directory.
    pub fn resolve(&self, path: &str) -> PathBuf {
        let path = Path::new(path);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.cwd.join(path)
        }
    }

    /// Render a path relative to the working directory when possible.
    pub fn display(&self, path: &Path) -> String {
        match path.strip_prefix(&self.cwd) {
            Ok(rel) if !rel.as_os_str().is_empty() => rel.display().to_string(),
            _ => path.display().to_string(),
        }
    }
}

/// A capability the model can invoke.
pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn schema(&self) -> Value;
    fn run(&self, args: &Value, ctx: &ToolContext) -> ToolOutcome;
}

/// The set of tools offered to the model for this process.
pub struct ToolRegistry {
    tools: Vec<Box<dyn Tool>>,
}

impl ToolRegistry {
    /// All built-in tools. `bash` is only registered when shell access is enabled.
    pub fn builtin(allow_shell: bool) -> Self {
        let mut tools: Vec<Box<dyn Tool>> = vec![
            Box::new(fs::ReadTool),
            Box::new(fs::WriteTool),
            Box::new(fs::EditTool),
            Box::new(fs::LsTool),
            Box::new(search::GrepTool),
            Box::new(search::FindTool),
        ];
        if allow_shell {
            tools.push(Box::new(shell::BashTool));
        }
        ToolRegistry { tools }
    }

    /// Register an extra tool (used by tests and future plugins).
    pub fn push(&mut self, tool: Box<dyn Tool>) {
        self.tools.push(tool);
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools
            .iter()
            .map(|tool| ToolSpec {
                name: tool.name().to_string(),
                description: tool.description().to_string(),
                schema: tool.schema(),
            })
            .collect()
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.tools.iter().map(|tool| tool.name()).collect()
    }

    /// Execute a tool by name. Unknown names are reported as tool errors so the
    /// model can self-correct instead of the turn aborting.
    pub fn run(&self, name: &str, args: &Value, ctx: &ToolContext) -> ToolOutcome {
        let Some(tool) = self.tools.iter().find(|tool| tool.name() == name) else {
            let available = self.names().join(", ");
            return ToolOutcome::err(format!(
                "unknown tool '{name}'; available tools: {available}"
            ));
        };
        let mut outcome = match catch_unwind(AssertUnwindSafe(|| tool.run(args, ctx))) {
            Ok(outcome) => outcome,
            Err(_) => ToolOutcome::err(format!("tool '{name}' panicked and was stopped")),
        };
        outcome.content = clip_output(&outcome.content, MAX_TOOL_OUTPUT);
        outcome
    }
}

/// Fetch a required string argument.
pub fn required_str(args: &Value, key: &str) -> std::result::Result<String, ToolOutcome> {
    match args.get(key) {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(other) if !other.is_null() => Ok(other.to_string()),
        _ => Err(ToolOutcome::err(format!(
            "missing required string argument '{key}'"
        ))),
    }
}

/// Fetch an optional string argument.
pub fn optional_str(args: &Value, key: &str) -> Option<String> {
    match args.get(key) {
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        _ => None,
    }
}

/// Fetch an optional integer argument (accepts JSON numbers or numeric strings).
pub fn optional_u64(args: &Value, key: &str) -> Option<u64> {
    match args.get(key) {
        Some(Value::Number(number)) => number.as_u64(),
        Some(Value::String(text)) => text.trim().parse().ok(),
        _ => None,
    }
}

/// Fetch an optional boolean argument.
pub fn optional_bool(args: &Value, key: &str) -> Option<bool> {
    match args.get(key) {
        Some(Value::Bool(value)) => Some(*value),
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// Keep the head and tail of oversized output, which is almost always more
/// useful than a plain prefix (errors and summaries live at both ends).
pub fn clip_output(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    // Reserve space for the omission marker when the budget allows so the
    // returned string stays within `max_bytes` and `clip_output` is idempotent.
    let budget = if max_bytes > 64 {
        max_bytes - 48
    } else {
        max_bytes
    };
    let head = budget * 6 / 10;
    let tail = budget - head;
    let mut head_end = head;
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len() - tail;
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    format!(
        "{}\n\n… [{} bytes omitted] …\n\n{}",
        &text[..head_end],
        text.len() - head_end - (text.len() - tail_start),
        &text[tail_start..]
    )
}

/// Standard schema envelope.
pub(crate) fn object_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn read_file_bytes(path: &Path, max_bytes: u64) -> std::result::Result<Vec<u8>, ToolOutcome> {
    let metadata = std::fs::metadata(path)
        .map_err(|e| ToolOutcome::err(format!("cannot stat {}: {e}", path.display())))?;
    if metadata.is_dir() {
        return Err(ToolOutcome::err(format!(
            "{} is a directory; use the ls tool",
            path.display()
        )));
    }
    if metadata.len() > max_bytes {
        return Err(ToolOutcome::err(format!(
            "{} is {} bytes, larger than the {max_bytes} byte limit",
            path.display(),
            metadata.len()
        )));
    }
    let bytes = std::fs::read(path)
        .map_err(|e| ToolOutcome::err(format!("cannot read {}: {e}", path.display())))?;
    if looks_binary(&bytes) {
        return Err(ToolOutcome::err(format!(
            "{} looks like a binary file",
            path.display()
        )));
    }
    Ok(bytes)
}

/// Read a file as text, rejecting binary payloads and oversized files.
pub(crate) fn read_text_file(
    path: &Path,
    max_bytes: u64,
) -> std::result::Result<String, ToolOutcome> {
    let bytes = read_file_bytes(path, max_bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Read a file requiring strict UTF-8 so edits never corrupt non-UTF-8 text.
pub(crate) fn read_utf8_file(
    path: &Path,
    max_bytes: u64,
) -> std::result::Result<String, ToolOutcome> {
    let bytes = read_file_bytes(path, max_bytes)?;
    String::from_utf8(bytes).map_err(|_| {
        ToolOutcome::err(format!(
            "{} is not valid UTF-8; refusing to edit lossily",
            path.display()
        ))
    })
}

/// Heuristic: a NUL byte in the first 8 KiB means "not text".
pub(crate) fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|byte| *byte == 0)
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Throwaway working directories for tool tests.

    use std::path::{Path, PathBuf};

    /// A unique temp directory that deletes itself on drop.
    pub struct TempWorkspace {
        root: PathBuf,
    }

    impl TempWorkspace {
        pub fn path(&self) -> &Path {
            &self.root
        }
    }

    impl Drop for TempWorkspace {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    pub fn temp_workspace(tag: &str) -> TempWorkspace {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root =
            std::env::temp_dir().join(format!("rpi-test-{tag}-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create temp workspace");
        TempWorkspace { root }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_output_keeps_both_ends() {
        let text = format!("{}{}", "a".repeat(1000), "b".repeat(1000));
        let clipped = clip_output(&text, 200);
        assert!(clipped.starts_with("aaa"));
        assert!(clipped.ends_with("bbb"));
        assert!(clipped.contains("bytes omitted"));
        assert!(clipped.len() < 400);
    }

    #[test]
    fn clip_output_is_a_noop_under_the_limit() {
        assert_eq!(clip_output("short", 100), "short");
    }

    #[test]
    fn optional_numbers_accept_strings() {
        let args = json!({"a": 5, "b": "7", "c": "nope"});
        assert_eq!(optional_u64(&args, "a"), Some(5));
        assert_eq!(optional_u64(&args, "b"), Some(7));
        assert_eq!(optional_u64(&args, "c"), None);
    }

    #[test]
    fn required_str_reports_missing_arguments() {
        let outcome = required_str(&json!({}), "path").unwrap_err();
        assert!(outcome.is_error);
        assert!(outcome.content.contains("'path'"));
    }

    #[test]
    fn unknown_tool_is_a_tool_error_not_a_panic() {
        let registry = ToolRegistry::builtin(false);
        let outcome = registry.run("nope", &json!({}), &ToolContext::new("/tmp", false));
        assert!(outcome.is_error);
        assert!(outcome.content.contains("available tools"));
        assert!(!registry.names().contains(&"bash"));
    }

    #[test]
    fn tool_panics_are_contained() {
        struct Boom;
        impl Tool for Boom {
            fn name(&self) -> &'static str {
                "boom"
            }
            fn description(&self) -> &'static str {
                "explodes"
            }
            fn schema(&self) -> Value {
                object_schema(json!({}), &[])
            }
            fn run(&self, _args: &Value, _ctx: &ToolContext) -> ToolOutcome {
                panic!("intentional test panic");
            }
        }
        let mut registry = ToolRegistry::builtin(false);
        registry.push(Box::new(Boom));
        let outcome = registry.run("boom", &json!({}), &ToolContext::new("/tmp", false));
        assert!(outcome.is_error);
        assert!(outcome.content.contains("panicked"));
    }

    #[test]
    fn clip_output_is_idempotent_and_within_limit() {
        let text = "x".repeat(500);
        let once = clip_output(&text, 200);
        assert!(once.len() <= 200, "len={}", once.len());
        assert_eq!(clip_output(&once, 200), once);
    }

    #[test]
    fn registry_clips_oversized_tool_output() {
        struct Huge;
        impl Tool for Huge {
            fn name(&self) -> &'static str {
                "huge"
            }
            fn description(&self) -> &'static str {
                "emits lots of text"
            }
            fn schema(&self) -> Value {
                object_schema(json!({}), &[])
            }
            fn run(&self, _args: &Value, _ctx: &ToolContext) -> ToolOutcome {
                ToolOutcome::ok("z".repeat(MAX_TOOL_OUTPUT * 3))
            }
        }
        let mut registry = ToolRegistry::builtin(false);
        registry.push(Box::new(Huge));
        let outcome = registry.run("huge", &json!({}), &ToolContext::new("/tmp", false));
        assert!(!outcome.is_error);
        assert!(outcome.content.len() <= MAX_TOOL_OUTPUT);
        assert!(outcome.content.contains("bytes omitted"));
    }
}
