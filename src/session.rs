//! Append-only JSONL session store.
//!
//! One file per session, grouped by working directory under
//! `~/.rpi/sessions/<slug>/<unix-millis>.jsonl`. Every line is independently
//! parseable, so a crashed or hand-edited transcript degrades to "that line is
//! skipped" instead of an unloadable session.
//!
//! Layout:
//! ```text
//! {"type":"header","version":1,"id":…,"cwd":…,"created":…,"model":…}
//! {"type":"message","ts":…,"message":{"role":"user","blocks":[…]}}
//! ```

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::home_dir;
use crate::error::{Error, Result};
use crate::model::Message;

/// Session file format version.
pub const SESSION_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
struct Header {
    #[serde(rename = "type")]
    kind: String,
    version: u32,
    id: String,
    cwd: String,
    created: u64,
    model: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct Record {
    #[serde(rename = "type")]
    kind: String,
    ts: u64,
    message: Message,
}

#[derive(Debug, Serialize)]
struct CompactionRecord<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    ts: u64,
    messages: &'a [Message],
}

/// Handle to one on-disk transcript.
#[derive(Debug, Clone)]
pub struct Session {
    /// File stem, also the session id.
    pub id: String,
    pub path: PathBuf,
    pub cwd: PathBuf,
}

impl Session {
    /// Create a new session file under the per-working-directory session root.
    pub fn create(cwd: &Path, model: &str) -> Result<Session> {
        let dir = sessions_dir(cwd)?;
        Session::create_in(&dir, cwd, model)
    }

    /// Create a new session file inside an explicit directory.
    ///
    /// Split out from [`Session::create`] so tests (and future `--session-dir`
    /// support) do not have to manipulate `HOME`.
    pub fn create_in(dir: &Path, cwd: &Path, model: &str) -> Result<Session> {
        let cwd = cwd.to_path_buf();
        fs::create_dir_all(dir)
            .map_err(|e| Error::Session(format!("cannot create {}: {e}", dir.display())))?;
        let now = now_millis();
        let mut id = now.to_string();
        let mut path = dir.join(format!("{id}.jsonl"));
        // Two sessions can start within the same millisecond.
        let mut suffix = 1;
        while path.exists() {
            id = format!("{now}-{suffix}");
            path = dir.join(format!("{id}.jsonl"));
            suffix += 1;
        }
        let header = Header {
            kind: "header".to_string(),
            version: SESSION_VERSION,
            id: id.clone(),
            cwd: cwd.display().to_string(),
            created: now,
            model: model.to_string(),
        };
        let line = serde_json::to_string(&header)?;
        fs::write(&path, format!("{line}\n"))
            .map_err(|e| Error::Session(format!("cannot write {}: {e}", path.display())))?;
        Ok(Session { id, path, cwd })
    }

    /// Append one message.
    pub fn append(&self, message: &Message) -> Result<()> {
        let record = Record {
            kind: "message".to_string(),
            ts: now_millis(),
            message: message.clone(),
        };
        let line = serde_json::to_string(&record)?;
        self.append_line(&line)
    }

    /// Append a compacted transcript snapshot; subsequent reloads start from this
    /// checkpoint while leaving earlier JSONL lines intact on disk.
    pub fn append_compaction(&self, messages: &[Message]) -> Result<()> {
        let record = CompactionRecord {
            kind: "compaction",
            ts: now_millis(),
            messages,
        };
        let line = serde_json::to_string(&record)?;
        self.append_line(&line)
    }

    fn append_line(&self, line: &str) -> Result<()> {
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&self.path)
            .map_err(|e| Error::Session(format!("cannot open {}: {e}", self.path.display())))?;
        file.write_all(format!("{line}\n").as_bytes())
            .map_err(|e| {
                Error::Session(format!("cannot append to {}: {e}", self.path.display()))
            })?;
        Ok(())
    }

    /// Append a batch of messages, stopping at the first failure.
    pub fn append_all(&self, messages: &[Message]) -> Result<()> {
        for message in messages {
            self.append(message)?;
        }
        Ok(())
    }

    /// Read every parseable message back.
    pub fn messages(&self) -> Result<Vec<Message>> {
        let text = fs::read_to_string(&self.path)
            .map_err(|e| Error::Session(format!("cannot read {}: {e}", self.path.display())))?;
        Ok(parse_messages(&text))
    }

    /// Load the most recent session for `cwd`, if one exists.
    pub fn load_latest(cwd: &Path) -> Result<Option<(Session, Vec<Message>)>> {
        let dir = sessions_dir(cwd)?;
        Session::load_latest_in(&dir, cwd)
    }

    /// Load the most recent session in an explicit directory.
    pub fn load_latest_in(dir: &Path, cwd: &Path) -> Result<Option<(Session, Vec<Message>)>> {
        let Ok(entries) = fs::read_dir(dir) else {
            return Ok(None);
        };
        let mut best: Option<((u128, u64), PathBuf)> = None;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            let key = parse_session_key(&stem);
            let better = match &best {
                Some((current, _)) => key > *current,
                None => true,
            };
            if better {
                best = Some((key, path));
            }
        }
        let Some((_, path)) = best else {
            return Ok(None);
        };
        let id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("session")
            .to_string();
        let session = Session {
            id,
            path,
            cwd: cwd.to_path_buf(),
        };
        let messages = session.messages()?;
        Ok(Some((session, messages)))
    }
}

/// Parse a session file body, skipping malformed or unknown lines.
pub fn parse_messages(text: &str) -> Vec<Message> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match value.get("type").and_then(Value::as_str) {
            Some("message") => {
                if let Some(message) = value.get("message")
                    && let Ok(message) = serde_json::from_value::<Message>(message.clone())
                {
                    out.push(message);
                }
            }
            Some("compaction") => {
                if let Some(snapshot) = value.get("messages")
                    && let Ok(messages) = serde_json::from_value::<Vec<Message>>(snapshot.clone())
                {
                    out = messages;
                }
            }
            _ => {}
        }
    }
    out
}

/// Directory holding sessions for one working directory.
pub fn sessions_dir(cwd: &Path) -> Result<PathBuf> {
    let home = home_dir().ok_or_else(|| {
        Error::Session("cannot locate home directory (set HOME or USERPROFILE)".to_string())
    })?;
    Ok(home.join(".rpi").join("sessions").join(slug(cwd)))
}

/// Stable, filesystem-safe directory name for a working directory.
pub fn slug(cwd: &Path) -> String {
    let text = cwd.display().to_string();
    let mut out = String::new();
    let mut last_dash = false;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    let slug = if trimmed.is_empty() { "root" } else { trimmed };
    // Keep the tail: the final path components identify a project best.
    let length = slug.chars().count();
    if length > 80 {
        slug.chars().skip(length - 80).collect()
    } else {
        slug.to_string()
    }
}

fn parse_session_key(stem: &str) -> (u128, u64) {
    let mut parts = stem.splitn(2, '-');
    let stamp = parts
        .next()
        .and_then(|s| s.parse::<u128>().ok())
        .unwrap_or(0);
    let suffix = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    (stamp, suffix)
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ContentBlock;

    #[test]
    fn slugs_are_filesystem_safe_and_stable() {
        let first = slug(Path::new("/Users/me/My Projects/rpi"));
        assert!(first.contains("rpi"), "{first}");
        assert!(!first.contains('/'), "{first}");
        assert!(!first.contains(' '), "{first}");
        assert_eq!(first, slug(Path::new("/Users/me/My Projects/rpi")));
    }

    #[test]
    fn malformed_lines_are_skipped_not_fatal() {
        let text = concat!(
            "{\"type\":\"header\",\"version\":1}\n",
            "not json\n",
            "{\"type\":\"message\",\"ts\":1,\"message\":{\"role\":\"user\",\"blocks\":[{\"type\":\"text\",\"text\":\"hi\"}]}}\n",
            "{\"type\":\"unknown\"}\n",
        );
        let messages = parse_messages(text);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text(), "hi");
    }

    #[test]
    fn roundtrip_preserves_tool_use_and_results() {
        let dir = std::env::temp_dir().join(format!("rpi-session-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let session = Session::create_in(&dir, &dir, "test-model").unwrap();
        let messages = vec![
            Message::user("hello"),
            Message::assistant(vec![
                ContentBlock::text("checking"),
                ContentBlock::ToolUse {
                    id: "c1".into(),
                    name: "ls".into(),
                    input: serde_json::json!({"path": "."}),
                },
            ]),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: "c1".into(),
                content: "a.txt\n".into(),
                is_error: false,
            }]),
        ];
        session.append_all(&messages).unwrap();

        let loaded = session.messages().unwrap();
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[1].tool_uses().len(), 1);

        let latest = Session::load_latest_in(&dir, &dir)
            .unwrap()
            .expect("latest");
        assert_eq!(latest.1.len(), 3);

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn same_millisecond_sessions_prefer_highest_suffix() {
        let dir = std::env::temp_dir().join(format!("rpi-session-ms-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        for (name, text) in [
            ("1000.jsonl", "first"),
            ("1000-1.jsonl", "second"),
            ("1000-2.jsonl", "third"),
        ] {
            let line = format!(
                "{{\"type\":\"message\",\"ts\":1000,\"message\":{{\"role\":\"user\",\"blocks\":[{{\"type\":\"text\",\"text\":\"{text}\"}}]}}}}\n"
            );
            fs::write(dir.join(name), line).unwrap();
        }

        let (latest, messages) = Session::load_latest_in(&dir, &dir)
            .unwrap()
            .expect("latest");
        assert_eq!(latest.id, "1000-2");
        assert_eq!(messages[0].text(), "third");

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn compaction_checkpoint_replaces_prior_messages_on_reload() {
        let dir = std::env::temp_dir().join(format!("rpi-session-cmp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let session = Session::create_in(&dir, &dir, "test-model").unwrap();
        session.append(&Message::user("old 1")).unwrap();
        session
            .append(&Message::assistant(vec![ContentBlock::text("old reply")]))
            .unwrap();
        session
            .append_compaction(&[
                Message::user("summary"),
                Message::assistant(vec![ContentBlock::text("acknowledged")]),
            ])
            .unwrap();
        session.append(&Message::user("new turn")).unwrap();

        let loaded = session.messages().unwrap();
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[0].text(), "summary");
        assert_eq!(loaded[1].text(), "acknowledged");
        assert_eq!(loaded[2].text(), "new turn");

        fs::remove_dir_all(&dir).ok();
    }
}
