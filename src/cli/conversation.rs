use std::path::PathBuf;

use crate::agent::Agent;
use crate::error::{Error, Result};
use crate::model::Message;
use crate::session::{Session, SessionSummary, sessions_dir};
use crate::ui::{Ui, format_duration};

/// Shared interactive transcript state. A draft conversation needs no file.
pub(super) struct Conversation {
    pub cwd: PathBuf,
    pub saved: Option<Session>,
    directory: PathBuf,
    pub persisted: usize,
    checkpoint: bool,
}

impl Conversation {
    pub fn new(cwd: PathBuf, saved: Option<Session>, persisted: usize) -> Result<Self> {
        let directory = match saved.as_ref().and_then(|session| session.path.parent()) {
            Some(path) => path.to_path_buf(),
            None => sessions_dir(&cwd)?,
        };
        Ok(Self {
            cwd,
            saved,
            directory,
            persisted,
            checkpoint: false,
        })
    }

    pub fn clear(&mut self) {
        self.saved = None;
        self.persisted = 0;
        self.checkpoint = false;
    }

    pub fn resume(&mut self, session: Session, count: usize) {
        self.saved = Some(session);
        self.persisted = count;
        self.checkpoint = false;
    }

    pub fn load(&self, id: &str) -> Result<Option<(Session, Vec<Message>)>> {
        Session::load_by_id_in(&self.directory, &self.cwd, id)
    }

    pub fn recent(&self, limit: usize) -> Result<Vec<SessionSummary>> {
        Session::list_recent_in(&self.directory, Some(limit))
    }

    pub fn ensure_saved(&mut self, model: &str) -> Result<&Session> {
        if self.saved.is_none() {
            self.saved = Some(Session::create_in(&self.directory, &self.cwd, model)?);
        }
        Ok(self.saved.as_ref().expect("session initialized"))
    }

    pub fn persist(&mut self, agent: &Agent, compacted: bool) -> Result<()> {
        self.checkpoint |= compacted;
        self.ensure_saved(agent.model())?;
        let session = self.saved.as_ref().expect("session initialized");
        let messages = agent.messages();
        if self.checkpoint {
            session.append_compaction(messages)?;
            self.persisted = messages.len();
            self.checkpoint = false;
        } else {
            for message in &messages[self.persisted..] {
                session.append(message)?;
                self.persisted += 1;
            }
        }
        Ok(())
    }
}

pub(super) fn run_prompt(
    text: &str,
    agent: &mut Agent,
    conversation: &mut Conversation,
    ui: &mut dyn Ui,
) {
    match agent.run_turn(text, ui) {
        Ok(report) => {
            if let Err(error) = conversation.persist(agent, report.compacted) {
                ui.on_notice(&format!("warning: session not saved: {error}"));
            }
            ui.on_notice(&format!(
                "· {} step{}, {} tool call{}, {} tokens, {}",
                report.steps,
                plural(report.steps),
                report.tool_calls,
                plural(report.tool_calls),
                report.usage.total(),
                format_duration(report.elapsed)
            ));
        }
        Err(Error::Cancelled) => ui.on_notice("interrupted; turn rolled back"),
        Err(error) => ui.on_notice(&format!("error: {error}")),
    }
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}
