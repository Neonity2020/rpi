use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

use serde_json::Value;

use crate::agent::Agent;
use crate::approval::{ApprovalDecision, ApprovalMode, ApprovalRequest};
use crate::cli::conversation::{Conversation, run_prompt};
use crate::cli::repl::commands::{ReplConfig, command};
use crate::config::Config;
use crate::model::Message;
use crate::tools::ToolOutcome;
use crate::ui::{Ui, preview_args};

pub(super) struct Job {
    pub text: String,
    pub is_command: bool,
}

pub(super) enum Event {
    Text(String),
    Thinking(String),
    AssistantEnd,
    ToolStart {
        name: String,
        arguments: String,
    },
    ToolResult {
        outcome: ToolOutcome,
        elapsed: Duration,
    },
    Notice(String),
    ModelPicker {
        models: Vec<String>,
        reply: Sender<String>,
    },
    Approval {
        request: ApprovalRequest,
        arguments: String,
        reply: Sender<ApprovalDecision>,
    },
    Transcript(Vec<Message>),
    Finished {
        model: String,
        approval: ApprovalMode,
        total_tokens: u64,
        context_pct: f64,
    },
    Exit,
}

#[derive(Clone)]
pub(super) struct Cancellation {
    requested: Arc<AtomicBool>,
    agent: Arc<AtomicBool>,
}

impl Cancellation {
    pub fn new(agent: &Agent) -> Self {
        Self {
            requested: Arc::new(AtomicBool::new(false)),
            agent: agent.cancel_handle(),
        }
    }

    pub fn reset(&self) {
        self.requested.store(false, Ordering::SeqCst);
        self.agent.store(false, Ordering::SeqCst);
    }

    pub fn cancel(&self) {
        self.requested.store(true, Ordering::SeqCst);
        self.agent.store(true, Ordering::SeqCst);
    }
}

pub(super) fn run(
    mut agent: Agent,
    mut conversation: Conversation,
    config: Config,
    jobs: Receiver<Job>,
    events: Sender<Event>,
    cancel: Cancellation,
) {
    let mut config = ReplConfig::new(&config);
    let mut ui = EventUi {
        events,
        cancel,
        arguments: Value::Null,
    };
    for job in jobs {
        if job.is_command {
            let previous = conversation
                .saved
                .as_ref()
                .map(|session| session.id.clone());
            match command(
                &job.text,
                &mut agent,
                &mut conversation,
                &mut ui,
                &mut config,
            ) {
                Ok(false) => {
                    ui.send(Event::Exit);
                    break;
                }
                Ok(true) => {
                    let current = conversation.saved.as_ref().map(|session| &session.id);
                    if previous.as_ref() != current
                        || job.text.split_whitespace().next() == Some("/clear")
                    {
                        ui.send(Event::Transcript(agent.messages().to_vec()));
                    }
                }
                Err(error) => ui.on_notice(&format!("error: {error}")),
            }
        } else {
            run_prompt(&job.text, &mut agent, &mut conversation, &mut ui);
        }
        let stats = agent.context_stats();
        ui.send(Event::Finished {
            model: agent.model().to_owned(),
            approval: agent.approval_mode(),
            total_tokens: agent.usage().total(),
            context_pct: stats.utilization_pct(),
        });
    }
}

struct EventUi {
    events: Sender<Event>,
    cancel: Cancellation,
    arguments: Value,
}

impl EventUi {
    fn send(&self, event: Event) {
        if self.events.send(event).is_err() {
            self.cancel.cancel();
        }
    }

    fn wait_for_reply<T>(&self, receiver: Receiver<T>) -> Option<T> {
        while !self.cancel.agent.load(Ordering::SeqCst) {
            match receiver.recv_timeout(Duration::from_millis(25)) {
                Ok(response) => return Some(response),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        None
    }
}

impl Ui for EventUi {
    fn on_turn_start(&mut self) {
        if self.cancel.requested.load(Ordering::SeqCst) {
            self.cancel.cancel();
        }
    }

    fn on_text(&mut self, chunk: &str) {
        self.send(Event::Text(chunk.to_owned()));
    }

    fn on_thinking(&mut self, chunk: &str) {
        self.send(Event::Thinking(chunk.to_owned()));
    }

    fn on_assistant_end(&mut self) {
        self.send(Event::AssistantEnd);
    }

    fn on_tool_start(&mut self, name: &str, input: &Value) {
        self.arguments = input.clone();
        self.send(Event::ToolStart {
            name: name.to_owned(),
            arguments: preview_args(input),
        });
    }

    fn on_tool_result(&mut self, _: &str, outcome: &ToolOutcome, elapsed: Duration) {
        self.send(Event::ToolResult {
            outcome: outcome.clone(),
            elapsed,
        });
    }

    fn on_notice(&mut self, message: &str) {
        self.send(Event::Notice(message.to_owned()));
    }

    fn pick_model(&mut self, models: &[String]) -> Option<String> {
        let (reply, selection) = channel();
        self.send(Event::ModelPicker {
            models: models.to_vec(),
            reply,
        });
        self.wait_for_reply(selection)
    }

    fn confirm_tool(&mut self, request: &ApprovalRequest) -> ApprovalDecision {
        let (reply, decision) = channel();
        let arguments = serde_json::to_string_pretty(&self.arguments)
            .unwrap_or_else(|_| request.summary.clone());
        self.send(Event::Approval {
            request: request.clone(),
            arguments,
            reply,
        });
        self.wait_for_reply(decision)
            .unwrap_or(ApprovalDecision::Cancel)
    }
}
