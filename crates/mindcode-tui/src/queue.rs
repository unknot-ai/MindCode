use crate::{
    input::Action,
    state::{App, Phase},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    Queued,
    Sending,
    Accepted,
    Unknown,
    Failed,
}

pub(crate) struct PendingMessage {
    pub id: String,
    pub text: String,
    pub delivery: Delivery,
}

impl App {
    pub fn enqueue(&mut self, text: String) -> Action {
        if self.queued.len() >= 16 {
            self.hint = "At most 16 messages can be queued; input kept".into();
            return Action::None;
        }
        self.next_input = self.next_input.wrapping_add(1);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let id = format!("{}-{stamp}-{}", std::process::id(), self.next_input);
        self.queued.push_back(PendingMessage {
            id: id.clone(),
            text: text.clone(),
            delivery: Delivery::Queued,
        });
        self.clear_editor();
        self.promote = Some(id.clone());
        self.follow = true;
        self.hint = "Queued · Enter again to send now".into();
        self.changed_from(self.entries.len());
        Action::Enqueue { id, text }
    }

    pub fn send_now(&mut self) -> Action {
        let Some(id) = self.promote.clone() else {
            return Action::None;
        };
        if !self.can_steer() || self.pending_steer.is_some() {
            self.hint = "Cannot send now; the message stays queued".into();
            return Action::None;
        }
        let Some(message) = self.queued.iter_mut().find(|message| message.id == id) else {
            self.promote = None;
            return Action::None;
        };
        if message.delivery != Delivery::Queued {
            return Action::None;
        }
        message.delivery = Delivery::Sending;
        self.pending_steer = Some(id.clone());
        self.promote = None;
        self.hint = "Sending…".into();
        self.changed_from(self.entries.len());
        Action::SendNow(id)
    }

    pub fn steered(&mut self, id: String, result: Result<(), String>) {
        if self.pending_steer.as_ref() != Some(&id) {
            return;
        }
        self.pending_steer = None;
        if let Some(message) = self.queued.iter_mut().find(|message| message.id == id) {
            match result {
                Ok(()) => {
                    message.delivery = Delivery::Accepted;
                    self.hint = "Accepted · delivered after this step".into();
                }
                Err(error) => {
                    message.delivery = Delivery::Queued;
                    // Over an approval the next Enter answers the approval.
                    if self.permissions.is_empty() {
                        self.promote = Some(id);
                    }
                    self.hint = format!(
                        "Could not send now; the message stays queued: {}",
                        crate::state::clean(&error)
                    );
                }
            }
            self.changed_from(self.entries.len());
        }
    }

    /// The agent has put a message it accepted into the conversation.
    pub fn delivered(&mut self, id: &str) {
        self.remove_queued(id);
        // The acknowledgement may still be on its way; it has nothing left to report.
        if self.pending_steer.as_deref() == Some(id) {
            self.pending_steer = None;
        }
        if self.phase == Phase::Running {
            self.hint = "Working…".into();
        }
    }

    pub fn remove_queued(&mut self, id: &str) {
        self.queued.retain(|message| message.id != id);
        if self.promote.as_deref() == Some(id) {
            self.promote = None;
        }
        self.changed_from(self.entries.len());
    }

    pub fn queued_started(&mut self, id: &str, text: String) {
        self.remove_queued(id);
        self.queue_paused = false;
        self.begin(text);
    }

    pub fn queue_error(&mut self, id: &str, error: String) {
        if let Some(message) = self.queued.iter_mut().find(|message| message.id == id) {
            message.delivery = Delivery::Failed;
            self.queue_paused = true;
            self.hint = format!("Message not sent: {}", crate::state::clean(&error));
            self.changed_from(self.entries.len());
        }
    }

    pub fn has_pending_inputs(&self) -> bool {
        !self.queued.is_empty() || self.pending_steer.is_some()
    }

    pub fn resume_queue(&mut self) -> Action {
        if self.compacting() || self.phase != Phase::Ready || self.queued.is_empty() {
            return Action::None;
        }
        self.queue_paused = false;
        self.promote = None;
        self.hint = "Resuming the queued messages…".into();
        Action::ResumeQueue
    }
}
