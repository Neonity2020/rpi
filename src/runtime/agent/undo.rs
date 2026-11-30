//! Session-scoped file edit undo stack with FNV-1a conflict detection.

use std::path::PathBuf;

use serde_json::Value;

use crate::diff::fnv1a_64;
use crate::error::{Error, Result};

use super::Agent;

const MAX_UNDO_ENTRIES: usize = 50;
const MAX_UNDO_BYTES: usize = 4 * 1024 * 1024;

pub(super) struct FileUndoEntry {
    path: PathBuf,
    display: String,
    before: Option<Vec<u8>>,
    after_hash: u64,
    after_len: u64,
}

impl Agent {
    pub fn undo_count(&self) -> usize {
        self.undo_stack.len()
    }

    pub fn clear_undo(&mut self) {
        self.undo_stack.clear();
    }

    /// Revert the most recent `write` or `edit` made during this session,
    /// refusing to overwrite files modified externally since the tool ran.
    pub fn undo_last_edit(&mut self) -> Result<String> {
        self.undo_last_edit_with(false)
    }

    /// Revert the most recent `write` or `edit`, optionally bypassing external-edit checks.
    pub fn undo_last_edit_with(&mut self, force: bool) -> Result<String> {
        let Some(entry) = self.undo_stack.pop() else {
            return Err(Error::Tool("nothing to undo in this session".to_string()));
        };
        if !force {
            let matches_expected = crate::diff::hash_file(&entry.path).ok()
                == Some((entry.after_hash, entry.after_len));
            if !matches_expected {
                let display = entry.display.clone();
                self.undo_stack.push(entry);
                return Err(Error::Tool(format!(
                    "cannot undo {display}: file was modified externally (use `/undo --force` to overwrite or `/undo drop` to skip)"
                )));
            }
        }
        match &entry.before {
            Some(previous) => {
                if let Err(e) = std::fs::write(&entry.path, previous) {
                    self.undo_stack.push(entry);
                    return Err(e.into());
                }
                Ok(format!(
                    "reverted {} ({} bytes restored)",
                    entry.display,
                    previous.len()
                ))
            }
            None => match std::fs::remove_file(&entry.path) {
                Ok(()) => Ok(format!("removed newly created {}", entry.display)),
                Err(e) if force && e.kind() == std::io::ErrorKind::NotFound => Ok(format!(
                    "already absent; cleared undo entry for {}",
                    entry.display
                )),
                Err(e) => {
                    self.undo_stack.push(entry);
                    Err(e.into())
                }
            },
        }
    }

    /// Discard the top entry from the `/undo` stack without touching disk.
    pub fn drop_last_undo(&mut self) -> Result<String> {
        let Some(entry) = self.undo_stack.pop() else {
            return Err(Error::Tool("nothing to undo in this session".to_string()));
        };
        Ok(format!("dropped undo entry for {}", entry.display))
    }

    pub(super) fn prepare_undo(&self, input: &Value) -> Option<(PathBuf, String, Option<Vec<u8>>)> {
        let raw_path = input.get("path").and_then(Value::as_str)?;
        let path = self.ctx.resolve(raw_path);
        let display = self.ctx.display(&path);
        if !path.exists() {
            return Some((path, display, None));
        }
        let metadata = std::fs::metadata(&path).ok()?;
        if !metadata.is_file() || metadata.len() as usize > MAX_UNDO_BYTES {
            return None;
        }
        let before = std::fs::read(&path).ok()?;
        Some((path, display, Some(before)))
    }

    pub(super) fn push_undo(&mut self, path: PathBuf, display: String, before: Option<Vec<u8>>) {
        let Ok((after_hash, after_len)) = crate::diff::hash_file(&path) else {
            return;
        };
        if let Some(prev) = before.as_deref()
            && prev.len() as u64 == after_len
            && fnv1a_64(prev) == after_hash
        {
            return;
        }
        if self.undo_stack.len() >= MAX_UNDO_ENTRIES {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(FileUndoEntry {
            path,
            display,
            before,
            after_hash,
            after_len,
        });
    }
}
