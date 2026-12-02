//! Cancel-aware provider worker execution and transient error retry backoff.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::model::Message;
use crate::provider::{ChatRequest, StreamEvent, StreamOutcome, ToolSpec};
use crate::ui::{Ui, format_duration};

use super::Agent;

/// A provider request owned end-to-end, so it can move to a worker thread.
pub(super) struct OwnedRequest {
    pub model: String,
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: u32,
    pub temperature: f64,
}

enum WorkerMessage {
    Event(StreamEvent),
    Finished(Result<StreamOutcome>),
}

// A cancelled caller can return while the blocking HTTP request drains.
// Keep the slot until the worker actually finishes, including on panic.
struct ProviderFlight(Arc<AtomicBool>);

impl Drop for ProviderFlight {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Agent {
    /// Run one provider call on a worker thread so Ctrl+C can interrupt it,
    /// retrying transient HTTP/transport failures before any output is emitted.
    pub(super) fn call_provider(
        &self,
        request: OwnedRequest,
        ui: &mut dyn Ui,
        transcript: &mut String,
    ) -> Result<StreamOutcome> {
        let mut attempt = 0usize;
        loop {
            let mut emitted_any = false;
            match self.call_provider_once(&request, ui, transcript, &mut emitted_any) {
                Ok(outcome) => return Ok(outcome),
                Err(Error::TransientHttp {
                    message,
                    retry_after,
                }) if !emitted_any && attempt < self.settings.max_retries => {
                    attempt += 1;
                    let delay = retry_after
                        .unwrap_or_else(|| Duration::from_millis(500 * (1u64 << (attempt - 1))))
                        .min(Duration::from_secs(30));
                    ui.on_notice(&format!(
                        "provider error ({message}); retrying ({attempt}/{}) in {}…",
                        self.settings.max_retries,
                        format_duration(delay)
                    ));
                    self.sleep_cancelable(delay)?;
                }
                Err(Error::TransientHttp { message, .. }) => return Err(Error::Http(message)),
                Err(other) => return Err(other),
            }
        }
    }

    fn call_provider_once(
        &self,
        request: &OwnedRequest,
        ui: &mut dyn Ui,
        transcript: &mut String,
        emitted_any: &mut bool,
    ) -> Result<StreamOutcome> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(Error::Cancelled);
        }
        while self
            .provider_busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            self.sleep_cancelable(Duration::from_millis(25))?;
        }
        let flight = ProviderFlight(Arc::clone(&self.provider_busy));
        let provider = Arc::clone(&self.provider);
        let cancelled = Arc::clone(&self.cancel);
        let (sender, receiver) = mpsc::sync_channel::<WorkerMessage>(128);
        let owned = OwnedRequest {
            model: request.model.clone(),
            system: request.system.clone(),
            messages: request.messages.clone(),
            tools: request.tools.clone(),
            max_tokens: request.max_tokens,
            temperature: request.temperature,
        };

        std::thread::Builder::new()
            .name("rpi-provider".to_string())
            .spawn(move || {
                let chat = ChatRequest {
                    model: &owned.model,
                    system: &owned.system,
                    messages: &owned.messages,
                    tools: &owned.tools,
                    max_tokens: owned.max_tokens,
                    temperature: owned.temperature,
                };
                let mut sink = |event: StreamEvent| {
                    if cancelled.load(Ordering::SeqCst) {
                        return false;
                    }
                    sender.send(WorkerMessage::Event(event)).is_ok()
                };
                let outcome = provider.stream(&chat, &mut sink);
                drop(flight);
                let _ = sender.send(WorkerMessage::Finished(outcome));
            })
            .map_err(|e| Error::Provider(format!("cannot start provider worker: {e}")))?;

        loop {
            if self.cancel.load(Ordering::SeqCst) {
                return Err(Error::Cancelled);
            }
            match receiver.recv_timeout(Duration::from_millis(25)) {
                Ok(WorkerMessage::Event(event)) => {
                    if matches!(event, StreamEvent::Text(_) | StreamEvent::Thinking(_)) {
                        *emitted_any = true;
                    }
                    dispatch_event(ui, transcript, event);
                }
                Ok(WorkerMessage::Finished(outcome)) => return outcome,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Error::Provider(
                        "provider worker exited without returning a result".to_string(),
                    ));
                }
            }
        }
    }

    fn sleep_cancelable(&self, duration: Duration) -> Result<()> {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            if self.cancel.load(Ordering::SeqCst) {
                return Err(Error::Cancelled);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(remaining.min(Duration::from_millis(25)));
        }
        if self.cancel.load(Ordering::SeqCst) {
            return Err(Error::Cancelled);
        }
        Ok(())
    }
}

fn dispatch_event(ui: &mut dyn Ui, transcript: &mut String, event: StreamEvent) {
    match event {
        StreamEvent::Text(text) => {
            ui.on_text(&text);
            transcript.push_str(&text);
        }
        StreamEvent::Thinking(text) => ui.on_thinking(&text),
        StreamEvent::ToolUseStart { .. } | StreamEvent::ToolUseArgs { .. } => {}
    }
}
