use std::path::PathBuf;

use crate::agent::Agent;
use crate::error::{Error, Result};
use crate::model::Message;
use crate::session::{Session, SessionPersistence, SessionSummary, sessions_dir};
use crate::ui::{Ui, format_duration};

/// Shared interactive transcript state. A draft conversation needs no file.
pub(super) struct Conversation {
    pub cwd: PathBuf,
    pub saved: Option<Session>,
    directory: Option<PathBuf>,
    pub persistence: SessionPersistence,
}

impl Conversation {
    pub fn new(cwd: PathBuf, saved: Option<Session>, persisted: usize) -> Result<Self> {
        sessions_dir(&cwd)?;
        Ok(Self {
            cwd,
            saved,
            directory: None,
            persistence: SessionPersistence::new(persisted),
        })
    }

    pub fn in_session_directory(session: &Session, persisted: usize) -> Self {
        let directory = if session.uses_workspace_storage() {
            None
        } else {
            session.path.parent().map(|path| path.to_path_buf())
        };
        Self {
            cwd: session.cwd.clone(),
            saved: Some(session.clone()),
            directory,
            persistence: SessionPersistence::new(persisted),
        }
    }

    pub fn clear(&mut self) {
        self.saved = None;
        self.persistence = SessionPersistence::new(0);
    }

    pub fn resume(&mut self, session: Session, count: usize) {
        self.saved = Some(session);
        self.persistence = SessionPersistence::new(count);
    }

    pub fn load(&self, id: &str) -> Result<Option<(Session, Vec<Message>)>> {
        match &self.directory {
            Some(directory) => Session::load_by_id_in(directory, &self.cwd, id),
            None => Session::load_by_id(&self.cwd, id),
        }
    }

    pub fn recent(&self, limit: usize) -> Result<Vec<SessionSummary>> {
        match &self.directory {
            Some(directory) => Session::list_recent_in(directory, Some(limit)),
            None => Session::list_recent(&self.cwd, limit),
        }
    }

    pub fn ensure_saved(&mut self, model: &str) -> Result<&Session> {
        if self.saved.is_none() {
            self.saved = Some(match &self.directory {
                Some(directory) => Session::create_in(directory, &self.cwd, model)?,
                None => Session::create(&self.cwd, model)?,
            });
        }
        Ok(self.saved.as_ref().expect("session initialized"))
    }

    pub fn persist(&mut self, agent: &Agent, compacted: bool) -> Result<()> {
        self.ensure_saved(agent.model())?;
        let session = self.saved.as_ref().expect("session initialized");
        self.persistence.save(session, agent.messages(), compacted)
    }
}

pub(super) fn run_prompt(
    text: &str,
    agent: &mut Agent,
    conversation: &mut Conversation,
    ui: &mut dyn Ui,
) {
    let result = agent.run_turn(text, ui);
    let recorded = agent.failed_turn_recorded();
    let checkpoint = result.as_ref().map_or(recorded, |report| report.compacted);
    if (result.is_ok() || recorded)
        && let Err(error) = conversation.persist(agent, checkpoint)
    {
        ui.on_notice(&format!("warning: session not saved: {error}"));
    }
    match result {
        Ok(report) => {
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
        Err(Error::Cancelled) if recorded => ui.on_notice("interrupted after running tools"),
        Err(Error::Cancelled) => ui.on_notice("interrupted; turn rolled back"),
        Err(error) => ui.on_notice(&format!("error: {error}")),
    }
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}
