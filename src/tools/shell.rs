//! Shell execution tool.
//!
//! Output is drained on dedicated threads so a chatty child cannot deadlock on
//! a full pipe, and the wait loop enforces a wall-clock deadline and `Ctrl+C`
//! cancellation. On Unix, commands run in their own `process_group(0)` so
//! timeout or cancellation kills the entire process tree (`SIGKILL` on `-pid`).

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{
    MAX_TOOL_OUTPUT, Tool, ToolContext, ToolOutcome, clip_output, object_schema, optional_str,
    optional_u64, required_str,
};

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const PER_STREAM_CAP: usize = 1024 * 1024;

/// Run a shell command in the working directory.
pub struct BashTool;

impl Tool for BashTool {
    fn name(&self) -> &'static str {
        "bash"
    }

    fn description(&self) -> &'static str {
        "Run a shell command (sh -c) in the working directory and return combined stdout/stderr \
         plus the exit code. Use it for builds, tests, git, and other tooling, not for reading \
         or editing files."
    }

    fn schema(&self) -> Value {
        object_schema(
            json!({
                "command": {"type": "string", "description": "Shell command to run"},
                "timeout_ms": {"type": "integer", "description": "Wall-clock timeout in milliseconds (default 120000, max 600000)"},
                "cwd": {"type": "string", "description": "Directory to run in (default: working directory)"},
            }),
            &["command"],
        )
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> ToolOutcome {
        if !ctx.allow_shell {
            return ToolOutcome::err("shell access is disabled in this session");
        }
        if ctx.cancel.load(Ordering::SeqCst) {
            return ToolOutcome::err("command interrupted by user (Ctrl+C)");
        }
        let command = match required_str(args, "command") {
            Ok(command) => command,
            Err(outcome) => return outcome,
        };
        if command.trim().is_empty() {
            return ToolOutcome::err("command must not be empty");
        }
        let timeout_ms = optional_u64(args, "timeout_ms")
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(1_000, MAX_TIMEOUT_MS);
        let cwd = optional_str(args, "cwd")
            .map(|raw| ctx.resolve(&raw))
            .unwrap_or_else(|| ctx.cwd.clone());
        if !cwd.is_dir() {
            return ToolOutcome::err(format!("{} is not a directory", cwd.display()));
        }

        let mut process = shell_command(&command);
        process
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match process.spawn() {
            Ok(child) => child,
            Err(e) => return ToolOutcome::err(format!("cannot start command: {e}")),
        };

        let (sender, receiver) = mpsc::channel::<(&'static str, String, bool)>();
        if let Some(stdout) = child.stdout.take() {
            let sender = sender.clone();
            std::thread::spawn(move || {
                let (text, truncated) = read_capped(stdout);
                let _ = sender.send(("stdout", text, truncated));
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let sender = sender.clone();
            std::thread::spawn(move || {
                let (text, truncated) = read_capped(stderr);
                let _ = sender.send(("stderr", text, truncated));
            });
        }
        drop(sender);

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut timed_out = false;
        let mut cancelled = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {}
                Err(e) => return ToolOutcome::err(format!("cannot wait for command: {e}")),
            }
            if ctx.cancel.load(Ordering::SeqCst) {
                cancelled = true;
                kill_process_tree(&mut child);
                break None;
            }
            if Instant::now() >= deadline {
                timed_out = true;
                kill_process_tree(&mut child);
                break None;
            }
            std::thread::sleep(Duration::from_millis(15));
        };

        let drain_wait = if cancelled || timed_out {
            Duration::from_millis(300)
        } else {
            Duration::from_secs(5)
        };
        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut truncated_streams = Vec::new();
        for _ in 0..2 {
            match receiver.recv_timeout(drain_wait) {
                Ok((name, text, truncated)) => {
                    if truncated {
                        truncated_streams.push(name);
                    }
                    if name == "stdout" {
                        stdout = text;
                    } else {
                        stderr = text;
                    }
                }
                Err(_) => break,
            }
        }

        if cancelled {
            return ToolOutcome::err("command interrupted by user (Ctrl+C)");
        }

        let mut body = String::new();
        if !stdout.trim().is_empty() {
            body.push_str(stdout.trim_end());
            body.push('\n');
        }
        if !stderr.trim().is_empty() {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str("[stderr]\n");
            body.push_str(stderr.trim_end());
            body.push('\n');
        }
        if body.trim().is_empty() {
            body.push_str("(no output)\n");
        }
        if !truncated_streams.is_empty() {
            body.push_str(&format!(
                "\n[output truncated from: {}]\n",
                truncated_streams.join(", ")
            ));
        }
        body.push_str(&format!(
            "\n[exit {}]",
            match status {
                Some(status) => status
                    .code()
                    .map_or_else(|| "signal".to_string(), |code| code.to_string()),
                None => format!("timeout after {timeout_ms}ms"),
            }
        ));
        if timed_out {
            body.push_str("\n[command was killed after exceeding the timeout]");
        }

        let clipped = clip_output(&body, MAX_TOOL_OUTPUT);
        let failed = timed_out || status.and_then(|s| s.code()).unwrap_or(1) != 0;
        ToolOutcome {
            content: clipped,
            is_error: failed,
            diff: None,
        }
    }
}

#[cfg(unix)]
fn kill_process_tree(child: &mut Child) {
    if let Ok(pid) = i32::try_from(child.id())
        && pid > 0
    {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // Negative PID targets the entire process group created by `process_group(0)`.
        unsafe {
            kill(-pid, 9);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(not(unix))]
fn kill_process_tree(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(windows)]
fn shell_command(command: &str) -> Command {
    let mut process = Command::new("cmd");
    process.arg("/C").arg(command);
    process
}

#[cfg(unix)]
fn shell_command(command: &str) -> Command {
    use std::os::unix::process::CommandExt;

    let mut process = Command::new("sh");
    process.arg("-c").arg(command);
    process.process_group(0);
    process
}

#[cfg(not(any(unix, windows)))]
fn shell_command(command: &str) -> Command {
    let mut process = Command::new("sh");
    process.arg("-c").arg(command);
    process
}

/// Drain a pipe, keeping at most `PER_STREAM_CAP` bytes but letting the child
/// finish writing (so it never blocks on a full pipe).
fn read_capped(mut handle: impl Read) -> (String, bool) {
    let mut kept: Vec<u8> = Vec::new();
    let mut truncated = false;
    let mut buffer = [0u8; 16 * 1024];
    loop {
        match handle.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if kept.len() < PER_STREAM_CAP {
                    let room = PER_STREAM_CAP - kept.len();
                    kept.extend_from_slice(&buffer[..read.min(room)]);
                    if read > room {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    (String::from_utf8_lossy(&kept).into_owned(), truncated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_support::temp_workspace;

    #[test]
    fn captures_stdout_and_zero_exit() {
        let ws = temp_workspace("sh-out");
        let ctx = ToolContext::new(ws.path(), true);
        let outcome = BashTool.run(&json!({"command": "echo hello"}), &ctx);
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(outcome.content.contains("hello"));
        assert!(outcome.content.contains("[exit 0]"));
    }

    #[test]
    fn non_zero_exit_is_reported_as_tool_error() {
        let ws = temp_workspace("sh-fail");
        let ctx = ToolContext::new(ws.path(), true);
        let outcome = BashTool.run(&json!({"command": "exit 3"}), &ctx);
        assert!(outcome.is_error);
        assert!(outcome.content.contains("[exit 3]"));
    }

    #[test]
    fn stderr_is_labelled() {
        let ws = temp_workspace("sh-err");
        let ctx = ToolContext::new(ws.path(), true);
        let outcome = BashTool.run(&json!({"command": "echo oops 1>&2"}), &ctx);
        assert!(outcome.content.contains("[stderr]"));
        assert!(outcome.content.contains("oops"));
    }

    #[test]
    fn runs_inside_the_working_directory() {
        let ws = temp_workspace("sh-cwd");
        std::fs::write(ws.path().join("marker.txt"), "x").unwrap();
        let ctx = ToolContext::new(ws.path(), true);
        let outcome = BashTool.run(&json!({"command": "ls"}), &ctx);
        assert!(
            outcome.content.contains("marker.txt"),
            "{}",
            outcome.content
        );
    }

    #[test]
    fn timeout_kills_the_command() {
        let ws = temp_workspace("sh-timeout");
        let ctx = ToolContext::new(ws.path(), true);
        let outcome = BashTool.run(&json!({"command": "sleep 5", "timeout_ms": 1000}), &ctx);
        assert!(outcome.is_error);
        assert!(outcome.content.contains("timeout"), "{}", outcome.content);
    }

    #[test]
    fn shell_can_be_disabled() {
        let ws = temp_workspace("sh-disabled");
        let ctx = ToolContext::new(ws.path(), false);
        let outcome = BashTool.run(&json!({"command": "echo hi"}), &ctx);
        assert!(outcome.is_error);
        assert!(outcome.content.contains("disabled"));
    }

    #[test]
    fn cancel_flag_kills_running_command_quickly() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let ws = temp_workspace("sh-cancel");
        let cancel = Arc::new(AtomicBool::new(false));
        let ctx = ToolContext::new(ws.path(), true).with_cancel(Arc::clone(&cancel));
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            cancel.store(true, Ordering::SeqCst);
        });

        let started = Instant::now();
        let outcome = BashTool.run(&json!({"command": "sleep 30", "timeout_ms": 20000}), &ctx);
        trigger.join().unwrap();

        assert!(outcome.is_error);
        assert!(
            outcome.content.contains("interrupted"),
            "{}",
            outcome.content
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
