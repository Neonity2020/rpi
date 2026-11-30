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

/// Lightweight metadata for listing sessions without replaying full transcripts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub path: PathBuf,
    pub created: u64,
    pub model: String,
    pub message_count: usize,
    pub preview: String,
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

    /// List sessions for `cwd`, newest first.
    pub fn list(cwd: &Path) -> Result<Vec<SessionSummary>> {
        let dir = sessions_dir(cwd)?;
        Session::list_in(&dir)
    }

    /// List up to `limit` newest sessions for `cwd`.
    pub fn list_recent(cwd: &Path, limit: usize) -> Result<Vec<SessionSummary>> {
        let dir = sessions_dir(cwd)?;
        Session::list_recent_in(&dir, Some(limit))
    }

    /// List sessions inside an explicit directory, newest first.
    pub fn list_in(dir: &Path) -> Result<Vec<SessionSummary>> {
        Session::list_recent_in(dir, None)
    }

    /// List up to `limit` newest sessions inside an explicit directory without parsing older files.
    pub fn list_recent_in(dir: &Path, limit: Option<usize>) -> Result<Vec<SessionSummary>> {
        if limit == Some(0) {
            return Ok(Vec::new());
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return Ok(Vec::new());
        };
        let mut candidates: Vec<((u128, u64), String, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let id = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("session")
                .to_string();
            let key = parse_session_key(&id);
            candidates.push((key, id, path));
        }
        candidates.sort_by_key(|a| std::cmp::Reverse(a.0));

        let mut items = Vec::new();
        for (key, id, path) in candidates {
            if let Some(max) = limit
                && items.len() >= max
            {
                break;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let (created, model) = parse_header_meta(&text, key.0 as u64);
            let messages = parse_messages(&text);
            let preview = first_prompt_preview(&messages);
            items.push(SessionSummary {
                id,
                path,
                created,
                model,
                message_count: messages.len(),
                preview,
            });
        }
        Ok(items)
    }

    /// Load a session for `cwd` by exact id or unique prefix.
    pub fn load_by_id(cwd: &Path, id: &str) -> Result<Option<(Session, Vec<Message>)>> {
        let dir = sessions_dir(cwd)?;
        Session::load_by_id_in(&dir, cwd, id)
    }

    /// Load a session from an explicit directory by exact id or unique prefix.
    pub fn load_by_id_in(
        dir: &Path,
        cwd: &Path,
        id: &str,
    ) -> Result<Option<(Session, Vec<Message>)>> {
        let query = id.trim();
        if query.is_empty() {
            return Err(Error::Session("session id must not be empty".to_string()));
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return Ok(None);
        };
        let mut prefix_matches: Vec<(String, PathBuf)> = Vec::new();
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
            if stem == query {
                let session = Session {
                    id: stem,
                    path,
                    cwd: cwd.to_path_buf(),
                };
                let messages = session.messages()?;
                return Ok(Some((session, messages)));
            }
            if stem.starts_with(query) {
                prefix_matches.push((stem, path));
            }
        }
        match prefix_matches.len() {
            0 => Ok(None),
            1 => {
                let (stem, path) = prefix_matches.remove(0);
                let session = Session {
                    id: stem,
                    path,
                    cwd: cwd.to_path_buf(),
                };
                let messages = session.messages()?;
                Ok(Some((session, messages)))
            }
            _ => {
                prefix_matches.sort_by(|a, b| a.0.cmp(&b.0));
                let names: Vec<&str> = prefix_matches.iter().map(|(s, _)| s.as_str()).collect();
                Err(Error::Session(format!(
                    "ambiguous session id '{query}'; matches: {}",
                    names.join(", ")
                )))
            }
        }
    }
}

fn parse_header_meta(text: &str, fallback_created: u64) -> (u64, String) {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(header) = serde_json::from_str::<Header>(trimmed)
            && header.kind == "header"
        {
            return (header.created, header.model);
        }
    }
    (fallback_created, String::new())
}

fn first_prompt_preview(messages: &[Message]) -> String {
    for message in messages {
        if crate::context::is_plain_user_message(message) {
            let text = message.text();
            let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if !line.is_empty() {
                if line.len() <= 60 {
                    return line;
                }
                let mut end = 60;
                while end > 0 && !line.is_char_boundary(end) {
                    end -= 1;
                }
                return format!("{}…", line[..end].trim_end());
            }
        }
    }
    "(empty)".to_string()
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

    #[test]
    fn list_and_load_by_id_support_prefix_and_sort_newest_first() {
        let dir = std::env::temp_dir().join(format!("rpi-session-list-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        for (name, prompt) in [
            ("1000.jsonl", "first task"),
            ("2000.jsonl", "second task"),
            ("2000-1.jsonl", "third task"),
        ] {
            let body = format!(
                "{{\"type\":\"header\",\"version\":1,\"id\":\"{}\",\"cwd\":\".\",\"created\":1,\"model\":\"m\"}}\n\
                 {{\"type\":\"message\",\"ts\":1,\"message\":{{\"role\":\"user\",\"blocks\":[{{\"type\":\"text\",\"text\":\"{prompt}\"}}]}}}}\n",
                name.trim_end_matches(".jsonl")
            );
            fs::write(dir.join(name), body).unwrap();
        }

        let listed = Session::list_in(&dir).unwrap();
        let ids: Vec<&str> = listed.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["2000-1", "2000", "1000"]);
        assert_eq!(listed[0].preview, "third task");

        let top_two = Session::list_recent_in(&dir, Some(2)).unwrap();
        let top_ids: Vec<&str> = top_two.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(top_ids, vec!["2000-1", "2000"]);

        let (loaded, msgs) = Session::load_by_id_in(&dir, &dir, "100")
            .unwrap()
            .expect("prefix match");
        assert_eq!(loaded.id, "1000");
        assert_eq!(msgs[0].text(), "first task");

        let err = Session::load_by_id_in(&dir, &dir, "2000")
            .unwrap()
            .expect("exact match beats prefix");
        assert_eq!(err.0.id, "2000");

        let amb = Session::load_by_id_in(&dir, &dir, "200")
            .unwrap_err()
            .to_string();
        assert!(amb.contains("ambiguous"), "{amb}");

        fs::remove_dir_all(&dir).ok();
    }
}
