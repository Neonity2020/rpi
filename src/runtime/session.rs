//! Append-only JSONL session store.
//!
//! One file per session, grouped by working directory under
//! `~/.rpi/sessions/<slug>_<path-hash>/<unix-millis>.jsonl`. Every line is independently
//! parseable, so a crashed or hand-edited transcript degrades to "that line is
//! skipped" instead of an unloadable session.
//!
//! Layout:
//! ```text
//! {"type":"header","version":1,"id":…,"cwd":…,"created":…,"model":…}
//! {"type":"message","ts":…,"message":{"role":"user","blocks":[…]}}
//! ```

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::home_dir;
use crate::diff::fnv1a_64;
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd_bytes: Option<Vec<u8>>,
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

/// Progress of an in-memory transcript relative to its on-disk copy.
pub(crate) struct SessionPersistence {
    pub(crate) persisted: usize,
    checkpoint: bool,
}

impl SessionPersistence {
    pub(crate) fn new(persisted: usize) -> Self {
        Self {
            persisted,
            checkpoint: false,
        }
    }

    pub(crate) fn save(
        &mut self,
        session: &Session,
        messages: &[Message],
        compacted: bool,
    ) -> Result<()> {
        self.checkpoint |= compacted;
        if self.checkpoint {
            session.append_compaction(messages)?;
            self.persisted = messages.len();
            self.checkpoint = false;
        } else {
            for message in &messages[self.persisted..] {
                if let Err(error) = session.append(message) {
                    // A failed append can leave a partial record. A new snapshot
                    // supersedes it and any messages written before the failure.
                    self.checkpoint = true;
                    return Err(error);
                }
                self.persisted += 1;
            }
        }
        Ok(())
    }
}

impl Session {
    pub(crate) fn uses_workspace_storage(&self) -> bool {
        self.path
            .parent()
            .and_then(Path::parent)
            .zip(sessions_root().ok())
            .is_some_and(|(parent, root)| parent == root)
    }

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
        let mut suffix = 0u64;
        loop {
            let id = if suffix == 0 {
                now.to_string()
            } else {
                format!("{now}-{suffix}")
            };
            let path = dir.join(format!("{id}.jsonl"));
            let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    suffix += 1;
                    continue;
                }
                Err(error) => {
                    return Err(Error::Session(format!(
                        "cannot create {}: {error}",
                        path.display()
                    )));
                }
            };
            let canonical = canonical_cwd(&cwd);
            let display_cwd = canonical.to_string_lossy();
            let header = Header {
                kind: "header".into(),
                version: SESSION_VERSION,
                id: id.clone(),
                cwd_bytes: display_cwd
                    .contains('\u{fffd}')
                    .then(|| canonical.as_os_str().as_encoded_bytes().to_vec()),
                cwd: display_cwd.into_owned(),
                created: now,
                model: model.to_string(),
            };
            let line = serde_json::to_string(&header)?;
            writeln!(file, "{line}").map_err(|error| {
                Error::Session(format!("cannot write {}: {error}", path.display()))
            })?;
            return Ok(Session { id, path, cwd });
        }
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
        // Keep checkpoints parseable even after a torn write at the end of the file.
        self.append_line(&format!("\n{line}"))
    }

    fn append_line(&self, line: &str) -> Result<()> {
        let mut file = OpenOptions::new()
            .append(true)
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
        let text = read_transcript(&self.path)?;
        Ok(parse_messages(&text))
    }

    /// Load the most recent non-empty session for `cwd`, if one exists.
    pub fn load_latest(cwd: &Path) -> Result<Option<(Session, Vec<Message>)>> {
        Self::load_latest_from(workspace_candidates(&sessions_root()?, cwd), cwd)
    }

    /// Load the most recent non-empty session in an explicit directory.
    pub fn load_latest_in(dir: &Path, cwd: &Path) -> Result<Option<(Session, Vec<Message>)>> {
        Self::load_latest_from(session_candidates(dir), cwd)
    }

    fn load_latest_from(
        candidates: Vec<SessionCandidate>,
        cwd: &Path,
    ) -> Result<Option<(Session, Vec<Message>)>> {
        for (_, id, path) in candidates {
            let session = Session {
                id,
                path,
                cwd: cwd.to_path_buf(),
            };
            let messages = session.messages()?;
            if !messages.is_empty() {
                return Ok(Some((session, messages)));
            }
        }
        Ok(None)
    }

    /// List sessions for `cwd`, newest first.
    pub fn list(cwd: &Path) -> Result<Vec<SessionSummary>> {
        Ok(Self::list_from(
            workspace_candidates(&sessions_root()?, cwd),
            None,
        ))
    }

    /// List up to `limit` newest sessions for `cwd`.
    pub fn list_recent(cwd: &Path, limit: usize) -> Result<Vec<SessionSummary>> {
        Ok(Self::list_from(
            workspace_candidates(&sessions_root()?, cwd),
            Some(limit),
        ))
    }

    /// List sessions inside an explicit directory, newest first.
    pub fn list_in(dir: &Path) -> Result<Vec<SessionSummary>> {
        Session::list_recent_in(dir, None)
    }

    /// List up to `limit` newest sessions inside an explicit directory without parsing older files.
    pub fn list_recent_in(dir: &Path, limit: Option<usize>) -> Result<Vec<SessionSummary>> {
        Ok(Self::list_from(session_candidates(dir), limit))
    }

    fn list_from(candidates: Vec<SessionCandidate>, limit: Option<usize>) -> Vec<SessionSummary> {
        let mut items = Vec::new();
        for (key, id, path) in candidates {
            if let Some(max) = limit
                && items.len() >= max
            {
                break;
            }
            let Ok(text) = read_transcript(&path) else {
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
        items
    }

    /// Load a session for `cwd` by exact id or unique prefix.
    pub fn load_by_id(cwd: &Path, id: &str) -> Result<Option<(Session, Vec<Message>)>> {
        Self::load_by_id_from(workspace_candidates(&sessions_root()?, cwd), cwd, id)
    }

    /// Load a session from an explicit directory by exact id or unique prefix.
    pub fn load_by_id_in(
        dir: &Path,
        cwd: &Path,
        id: &str,
    ) -> Result<Option<(Session, Vec<Message>)>> {
        Self::load_by_id_from(session_candidates(dir), cwd, id)
    }

    fn load_by_id_from(
        candidates: Vec<SessionCandidate>,
        cwd: &Path,
        id: &str,
    ) -> Result<Option<(Session, Vec<Message>)>> {
        let query = id.trim();
        if query.is_empty() {
            return Err(Error::Session("session id must not be empty".to_string()));
        }
        let mut prefix_matches: Vec<(String, PathBuf)> = Vec::new();
        for (_, stem, path) in candidates {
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

fn read_transcript(path: &Path) -> Result<String> {
    let bytes = fs::read(path)
        .map_err(|e| Error::Session(format!("cannot read {}: {e}", path.display())))?;
    Ok(String::from_utf8(bytes).unwrap_or_else(|error| {
        let mut text = String::new();
        for line in error.as_bytes().split(|byte| *byte == b'\n') {
            if let Ok(line) = std::str::from_utf8(line) {
                text.push_str(line);
                text.push('\n');
            }
        }
        text
    }))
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
    Ok(sessions_root()?.join(workspace_directory(&canonical_cwd(cwd))))
}

fn sessions_root() -> Result<PathBuf> {
    let home = home_dir().ok_or_else(|| {
        Error::Session("cannot locate home directory (set HOME or USERPROFILE)".to_string())
    })?;
    Ok(home.join(".rpi").join("sessions"))
}

fn canonical_cwd(cwd: &Path) -> PathBuf {
    fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
}

fn workspace_directory(cwd: &Path) -> String {
    let hash = fnv1a_64(cwd.as_os_str().as_encoded_bytes());
    format!("{}_{hash:016x}", slug(cwd))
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

type SessionCandidate = ((u128, u64), String, PathBuf);

fn workspace_candidates(root: &Path, cwd: &Path) -> Vec<SessionCandidate> {
    let canonical = canonical_cwd(cwd);
    let mut candidates = session_candidates(&root.join(workspace_directory(&canonical)));
    // Older releases used a lossy slug. Verify ownership before accepting any
    // record, including candidates from the new directory if a hash collides.
    let legacy = slug(cwd);
    let canonical_legacy = slug(&canonical);
    candidates.extend(session_candidates(&root.join(&legacy)));
    if legacy != canonical_legacy {
        candidates.extend(session_candidates(&root.join(canonical_legacy)));
    }
    candidates.retain(|(_, _, path)| belongs_to_workspace(path, &canonical));
    candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
    candidates
}

fn belongs_to_workspace(path: &Path, canonical: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mut line = String::new();
    if BufReader::new(file).read_line(&mut line).is_err() {
        return false;
    }
    let Ok(header) = serde_json::from_str::<Header>(&line) else {
        return false;
    };
    header.kind == "header"
        && match header.cwd_bytes {
            Some(bytes) => bytes == canonical.as_os_str().as_encoded_bytes(),
            None => !header.cwd.contains('\u{fffd}') && Path::new(&header.cwd) == canonical,
        }
}

fn session_candidates(dir: &Path) -> Vec<SessionCandidate> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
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

    candidates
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
    fn workspace_lookup_keeps_matching_legacy_history_and_ignores_other_projects() {
        let root =
            std::env::temp_dir().join(format!("rpi-session-ownership-{}", std::process::id()));
        let cwd = root.join("工作区");
        let other = root.join("项目");
        let storage = root.join("sessions");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&other).unwrap();
        let cwd = canonical_cwd(&cwd);
        let other = canonical_cwd(&other);
        assert_eq!(slug(&cwd), slug(&other));
        let workspace = workspace_directory(&cwd);
        assert_ne!(workspace, workspace_directory(&other));

        let legacy_dir = storage.join(slug(&cwd));
        let legacy = Session::create_in(&legacy_dir, &cwd, "old-model").unwrap();
        legacy
            .append(&Message::user("previous conversation"))
            .unwrap();
        let other = Session::create_in(&legacy_dir, &other, "other-model").unwrap();
        other.append(&Message::user("other conversation")).unwrap();
        let current_dir = storage.join(workspace);
        let current = Session::create_in(&current_dir, &cwd, "new-model").unwrap();
        let current_path = current_dir.join("1.jsonl");
        fs::rename(current.path, &current_path).unwrap();

        let candidates = || workspace_candidates(&storage, &cwd);
        let listed = Session::list_from(candidates(), None);
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().any(|entry| entry.path == current_path));
        let (latest, _) = Session::load_latest_from(candidates(), &cwd)
            .unwrap()
            .unwrap();
        assert_eq!(latest.path, legacy.path);
        let (loaded, _) = Session::load_by_id_from(candidates(), &cwd, &legacy.id)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.path, legacy.path);
        assert!(
            Session::load_by_id_from(candidates(), &cwd, &other.id)
                .unwrap()
                .is_none()
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_checkpoint_is_retried_after_a_torn_record() {
        let dir = std::env::temp_dir().join(format!("rpi-session-retry-{}", std::process::id()));
        let session = Session::create_in(&dir, &dir, "model").unwrap();
        session.append(&Message::user("before compaction")).unwrap();
        let backup = session.path.with_extension("backup");
        fs::rename(&session.path, &backup).unwrap();
        let mut persistence = SessionPersistence::new(1);
        let mut messages = vec![Message::user("summary")];
        assert!(persistence.save(&session, &messages, true).is_err());

        fs::rename(backup, &session.path).unwrap();
        OpenOptions::new()
            .append(true)
            .open(&session.path)
            .unwrap()
            .write_all(b"{\"incomplete\":\"\xe4")
            .unwrap();
        messages.push(Message::user("next prompt"));
        persistence.save(&session, &messages, false).unwrap();
        let loaded = session.messages().unwrap();
        assert_eq!(
            loaded.iter().map(Message::text).collect::<Vec<_>>(),
            ["summary", "next prompt"]
        );

        fs::remove_dir_all(dir).unwrap();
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
