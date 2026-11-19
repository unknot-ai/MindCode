//! Context size accounting and the shape of a compacted context.

use mindcode_core::{ControlKind, Message, Summarizer};
use std::sync::Arc;

pub(crate) const SUMMARY_PREFIX: &str = "[conversation summary]\n";

/// Limits of the model's context window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextPolicy {
    pub max_tokens: u64,
    pub trigger_percent: u8,
    pub summary_max_tokens: u64,
    pub auto_compact: bool,
}

impl ContextPolicy {
    /// Local estimates only decide when to request automatic compaction.
    pub fn threshold(&self) -> u64 {
        (u128::from(self.max_tokens) * u128::from(self.trigger_percent) / 100) as u64
    }

    pub fn summary_budget(&self) -> u64 {
        self.summary_max_tokens.min(self.max_tokens / 8)
    }
}

impl Default for ContextPolicy {
    fn default() -> Self {
        Self {
            max_tokens: 262_144,
            trigger_percent: 80,
            summary_max_tokens: 4_096,
            auto_compact: true,
        }
    }
}

/// When and how a session shrinks its context.
#[derive(Clone)]
pub struct Compaction {
    pub policy: ContextPolicy,
    pub summarizer: Arc<dyn Summarizer>,
}

/// Tracks context size, correcting the estimate with what the model reports.
#[derive(Debug)]
pub(crate) struct Meter {
    /// Reported tokens per estimated token.
    scale: f64,
    /// Estimate of the context most recently sized.
    pending: u64,
    /// Estimate and reported size of the last context the model measured.
    known: Option<(u64, u64)>,
    /// Reported size of the first context sent after a compaction.
    floor: Option<u64>,
    compacted: bool,
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            scale: 1.0,
            pending: 0,
            known: None,
            floor: None,
            compacted: false,
        }
    }
}

impl Meter {
    /// Size of a context that is about to be sent.
    pub fn tokens(&mut self, estimate: u64) -> u64 {
        self.pending = estimate;
        self.count(self.pending)
    }

    /// Current size without changing the context awaiting a provider's report.
    pub fn current(&self, estimate: u64) -> u64 {
        self.count(estimate)
    }

    pub fn projected(&self, estimate: u64) -> u64 {
        (estimate as f64 * self.scale).ceil() as u64
    }

    fn count(&self, estimate: u64) -> u64 {
        let scaled = |tokens: u64| (tokens as f64 * self.scale).ceil() as u64;
        match self.known {
            Some((base, reported)) => reported + scaled(estimate.saturating_sub(base)),
            None => scaled(estimate),
        }
    }

    /// Records the input size the model reported for the last sized context.
    pub fn reported(&mut self, input_tokens: u64) {
        if input_tokens == 0 || self.pending == 0 {
            return;
        }
        self.scale = (input_tokens as f64 / self.pending as f64).clamp(0.5, 4.0);
        self.known = Some((self.pending, input_tokens));
        if std::mem::take(&mut self.compacted) {
            self.floor = Some(input_tokens);
        }
    }

    pub fn compacted(&mut self) {
        self.known = None;
        self.floor = None;
        self.compacted = true;
    }

    /// What the context measured right after the last compaction, once known.
    pub fn floor(&self) -> Option<u64> {
        self.floor
    }
}

/// Only the compacted context replaces the covered history.
pub(crate) fn rebuild(summary: &str) -> Vec<Message> {
    vec![Message::control(
        ControlKind::Summary,
        format!("{SUMMARY_PREFIX}{summary}"),
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use mindcode_core::estimate_message_tokens;

    #[test]
    fn threshold_uses_the_configured_fraction_of_the_window() {
        let roomy = ContextPolicy {
            max_tokens: 100_000,
            ..ContextPolicy::default()
        };
        assert_eq!(roomy.threshold(), 80_000);
        let tight = ContextPolicy {
            max_tokens: 10_000,
            ..ContextPolicy::default()
        };
        assert_eq!(tight.threshold(), 8_000);
    }

    #[test]
    fn meter_follows_reported_sizes() {
        let mut meter = Meter::default();
        let mut messages = vec![Message::user("x".repeat(400))];
        let estimate = estimate_message_tokens(&messages);
        assert!((100..130).contains(&estimate));
        assert_eq!(meter.tokens(estimate_message_tokens(&messages)), estimate);
        assert!(
            meter.current(estimate_message_tokens(&[Message::user(
                "larger".repeat(400)
            )])) > estimate
        );

        // The model counts twice as much, e.g. because of tool schemas.
        meter.reported(estimate * 2);
        assert_eq!(
            meter.tokens(estimate_message_tokens(&messages)),
            estimate * 2
        );
        messages.push(Message::user("y".repeat(400)));
        let grown = estimate_message_tokens(&messages) - estimate;
        assert_eq!(
            meter.tokens(estimate_message_tokens(&messages)),
            estimate * 2 + grown * 2
        );

        // A provider that reports nothing leaves the estimate alone.
        meter.reported(0);
        assert_eq!(
            meter.tokens(estimate_message_tokens(&messages)),
            estimate * 2 + grown * 2
        );
        assert_eq!(meter.floor(), None);

        meter.compacted();
        let small = [Message::user("z")];
        assert_eq!(
            meter.tokens(estimate_message_tokens(&small)),
            estimate_message_tokens(&small) * 2
        );
        meter.reported(50);
        assert_eq!(meter.floor(), Some(50));
        meter.tokens(estimate_message_tokens(&messages));
        meter.reported(90);
        assert_eq!(meter.floor(), Some(50));
    }

    #[test]
    fn rebuild_contains_only_the_compacted_context() {
        assert_eq!(
            rebuild("new"),
            [Message::control(
                ControlKind::Summary,
                "[conversation summary]\nnew"
            )]
        );
    }
}
