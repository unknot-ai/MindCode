//! Session-owned scheduling. A reservation survives the run that created it.
use async_trait::async_trait;
use mindcode_acp::ext::{HeartbeatRecord, HeartbeatStatus};
use mindcode_core::{ActionContext, ExecOutcome, PreparedAction, Risk, ToolSpec};
use mindcode_tools::{failure, Plan, Tool};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs,
    io::{self, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) const INTERVAL: u64 = 15 * 60;
const HISTORY: usize = 20;

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) struct Heartbeat {
    path: PathBuf,
    state: Mutex<HeartbeatStatus>,
    stopped: AtomicBool,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleArgs {
    enabled: Option<bool>,
    delay_minutes: Option<u64>,
    reason: Option<String>,
}

impl ScheduleArgs {
    fn parse(value: &Value) -> Result<Self, String> {
        let args: Self = serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
        args.validate()?;
        Ok(args)
    }

    fn validate(&self) -> Result<(), String> {
        if self.enabled == Some(false) && (self.delay_minutes.is_some() || self.reason.is_some()) {
            return Err("enabled=false cannot be combined with delay_minutes or reason".into());
        }
        match (self.delay_minutes, self.reason.as_deref()) {
            (None, None) if self.enabled.is_some() => Ok(()),
            (Some(minutes), Some(reason))
                if (1..=10080).contains(&minutes)
                    && !reason.trim().is_empty()
                    && reason.chars().count() <= 500 =>
            {
                Ok(())
            }
            (None, None) => Err("provide enabled or both delay_minutes and reason".into()),
            _ => Err(
                "delay_minutes and reason must be provided together: 1..10080 minutes and 1..500 non-blank characters"
                    .into(),
            ),
        }
    }
}

impl Heartbeat {
    pub fn load(path: PathBuf) -> Result<Self, String> {
        let mut state: HeartbeatStatus = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| format!("invalid heartbeat state: {e}"))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => HeartbeatStatus::default(),
            Err(e) => return Err(format!("cannot read heartbeat state: {e}")),
        };
        if state.running {
            state.running = false;
            if let Some(record) = state.recent.last_mut() {
                record.outcome = "interrupted".into();
                record.finished_at = Some(now());
            }
        }
        if state.enabled && state.next_wake_at.is_none() {
            state.next_wake_at = Some(now() + INTERVAL);
        }
        if !state.enabled {
            state.next_wake_at = None;
        }
        let heartbeat = Self {
            path,
            state: Mutex::new(state),
            stopped: AtomicBool::new(false),
        };
        if heartbeat.path.exists() {
            heartbeat.change(|_| Ok(()))?;
        }
        Ok(heartbeat)
    }

    pub fn status(&self) -> HeartbeatStatus {
        self.state.lock().unwrap().clone()
    }

    fn change<T>(
        &self,
        change: impl FnOnce(&mut HeartbeatStatus) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut state = self.state.lock().unwrap();
        let mut next = state.clone();
        let result = change(&mut next)?;
        let parent = self.path.parent().ok_or("heartbeat path has no parent")?;
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let temp = self.path.with_extension("tmp");
        let bytes = serde_json::to_vec(&next).map_err(|e| e.to_string())?;
        let save = || -> io::Result<()> {
            let mut file = fs::File::create(&temp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&temp, &self.path)
        };
        save().map_err(|e| format!("cannot save heartbeat: {e}"))?;
        *state = next;
        Ok(result)
    }

    pub fn enable(&self, enabled: bool, at: u64) -> Result<(), String> {
        self.schedule(
            ScheduleArgs {
                enabled: Some(enabled),
                ..Default::default()
            },
            at,
        )
    }

    /// Persists the off switch and prevents an in-flight tool from enabling it again.
    pub fn stop(&self) -> Result<(), String> {
        self.change(|s| {
            self.stopped.store(true, Ordering::Release);
            s.enabled = false;
            s.next_wake_at = None;
            s.reason.clear();
            s.failures = 0;
            Ok(())
        })
    }

    fn schedule(&self, args: ScheduleArgs, at: u64) -> Result<(), String> {
        args.validate()?;
        self.change(|s| {
            if self.stopped.load(Ordering::Acquire) {
                return Err("the session is stopping".into());
            }
            if let Some(enabled) = args.enabled {
                if s.enabled != enabled {
                    s.enabled = enabled;
                    s.reason.clear();
                    s.failures = 0;
                    s.next_wake_at = enabled.then_some(at + INTERVAL);
                }
            }
            if let (Some(minutes), Some(reason)) = (args.delay_minutes, args.reason) {
                if !s.enabled {
                    return Err("Heartbeat is disabled. With the user's authorization, pass enabled=true to enable and reserve a wakeup, or use /heartbeat. Do not promise a wakeup before the tool succeeds.".into());
                }
                s.next_wake_at = Some(at + minutes * 60);
                s.reason = reason;
            }
            Ok(())
        })
    }

    pub fn begin(&self, at: u64) -> Result<Option<String>, String> {
        // Avoid writing on every timer tick.
        let s = self.status();
        if !s.enabled || s.running || !s.next_wake_at.is_some_and(|next| next <= at) {
            return Ok(None);
        }
        self.change(|s| {
            if !s.enabled || s.running || !s.next_wake_at.is_some_and(|next| next <= at) {
                return Ok(None);
            }
            let reason = std::mem::take(&mut s.reason);
            s.next_wake_at = None;
            s.running = true;
            s.recent.push(HeartbeatRecord {
                started_at: at,
                finished_at: None,
                outcome: "running".into(),
                reason: reason.clone(),
            });
            if s.recent.len() > HISTORY {
                s.recent.remove(0);
            }
            Ok(Some(reason))
        })
    }

    pub fn finish(&self, outcome: &str, at: u64) -> Result<(), String> {
        self.change(|s| {
            if !s.running {
                return Ok(());
            }
            s.running = false;
            if let Some(record) = s.recent.last_mut() {
                record.finished_at = Some(at);
                record.outcome = outcome.into();
            }
            s.failures = if outcome == "completed" {
                0
            } else {
                s.failures.saturating_add(1)
            };
            if s.enabled && s.next_wake_at.is_none() {
                let delay = INTERVAL * (1u64 << s.failures.saturating_sub(1).min(3));
                s.next_wake_at = Some(at + delay);
            }
            Ok(())
        })
    }
}

pub(crate) struct Schedule(pub std::sync::Arc<Heartbeat>);
#[async_trait]
impl Tool for Schedule {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "schedule_wakeup".into(),
            description: "Set this session's heartbeat switch or reserve its next wakeup, following the user's instructions. Heartbeat is disabled by default. enabled=false alone disables future timer wakeups and clears the reservation without cancelling the current task. enabled=true alone enables it with the default 15-minute interval when previously off; combine it with delay_minutes and reason to enable and reserve atomically. Omit enabled to keep the switch unchanged; reservation then requires heartbeat already on. delay_minutes and reason must be provided together; do not combine them with enabled=false. Delay is measured from now and execution waits until the current task ends. Last reservation wins. While enabled, completing a round without a new reservation still schedules another wakeup after 15 minutes; to stop timer wakeups, use enabled=false. The reason is context, not new authorization. Confirm a switch change or promise timed execution only after this tool succeeds.".into(),
            parameters: json!({"type":"object","properties":{"enabled":{"type":"boolean","description":"Optional heartbeat switch. False must be used alone and clears the reservation; omission preserves the switch."},"delay_minutes":{"type":"integer","minimum":1,"maximum":10080,"description":"Delay from now; requires reason. Omit both to change only the switch."},"reason":{"type":"string","minLength":1,"maxLength":500,"description":"Wakeup context; requires delay_minutes."}},"additionalProperties":false}),
        }
    }
    fn plan(&self, _: &ActionContext, args: &Value) -> Result<Plan, String> {
        ScheduleArgs::parse(args)?;
        Ok(Plan::new(Risk::ReadOnly))
    }
    async fn call(&self, _: &ActionContext, prepared: &PreparedAction) -> ExecOutcome {
        let result = ScheduleArgs::parse(&prepared.action.arguments)
            .and_then(|args| self.0.schedule(args, now()));
        match result {
            Ok(()) => ExecOutcome::ok(json!(self.0.status())),
            Err(e) => failure("HEARTBEAT_SCHEDULE", e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Heartbeat {
        let path = std::env::temp_dir()
            .join(format!(
                "mindcode-heartbeat-{}",
                mindcode_acp::new_session_id()
            ))
            .join("s.json");
        Heartbeat::load(path).unwrap()
    }

    fn schedule(h: &Heartbeat, args: Value, at: u64) -> Result<(), String> {
        h.schedule(ScheduleArgs::parse(&args)?, at)
    }

    #[test]
    fn disabled_by_default_and_reservation_alone_cannot_enable() {
        let h = fixture();
        assert!(!h.status().enabled);
        assert!(schedule(&h, json!({"delay_minutes":1,"reason":"check"}), 0).is_err());
        assert!(h.begin(10000).unwrap().is_none());
        assert!(!h.path.exists());
    }

    #[test]
    fn stopping_refuses_a_late_tool_reservation_until_the_owner_is_restarted() {
        let h = fixture();
        h.enable(true, 0).unwrap();
        h.stop().unwrap();
        assert!(schedule(
            &h,
            json!({"enabled":true,"delay_minutes":1,"reason":"late tool"}),
            1
        )
        .is_err());
        assert!(!h.status().enabled);
        let resumed = Heartbeat::load(h.path.clone()).unwrap();
        assert!(!resumed.status().enabled);
        resumed.enable(true, 2).unwrap();
        assert!(resumed.status().enabled);
        fs::remove_dir_all(h.path.parent().unwrap()).unwrap();
    }
    #[test]
    fn reservations_coalesce_and_run_never_overlaps() {
        let h = fixture();
        h.enable(true, 0).unwrap();
        schedule(&h, json!({"delay_minutes":1,"reason":"first"}), 0).unwrap();
        schedule(&h, json!({"delay_minutes":2,"reason":"last"}), 0).unwrap();
        assert!(h.begin(60).unwrap().is_none());
        assert_eq!(h.begin(120).unwrap().as_deref(), Some("last"));
        schedule(&h, json!({"delay_minutes":1,"reason":"next"}), 120).unwrap();
        assert!(h.begin(200).unwrap().is_none());
        h.finish("failed", 220).unwrap();
        assert_eq!(h.status().next_wake_at, Some(180));
        assert_eq!(h.begin(220).unwrap().as_deref(), Some("next"));
        h.enable(false, 220).unwrap();
        h.finish("completed", 230).unwrap();
        assert_eq!(h.status().next_wake_at, None);
        fs::remove_dir_all(h.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn switch_and_reservation_are_saved_together_and_disable_survives_finish() {
        let h = fixture();
        schedule(
            &h,
            json!({"enabled":true,"delay_minutes":1,"reason":"last check"}),
            100,
        )
        .unwrap();
        let saved = Heartbeat::load(h.path.clone()).unwrap().status();
        assert!(saved.enabled);
        assert_eq!(saved.next_wake_at, Some(160));
        assert_eq!(saved.reason, "last check");
        schedule(&h, json!({"enabled":true}), 120).unwrap();
        assert_eq!(
            h.status(),
            saved,
            "enabling again preserves the reservation"
        );
        assert_eq!(h.begin(160).unwrap().as_deref(), Some("last check"));
        schedule(&h, json!({"enabled":false}), 161).unwrap();
        assert!(
            h.status().running,
            "disabling does not cancel the current round"
        );
        assert!(!h.status().enabled);
        assert_eq!(h.status().next_wake_at, None);
        assert!(h.status().reason.is_empty());
        h.finish("completed", 170).unwrap();
        let saved = Heartbeat::load(h.path.clone()).unwrap().status();
        assert!(!saved.enabled && !saved.running);
        assert_eq!(
            saved.next_wake_at, None,
            "finishing must not re-enable timers"
        );
        assert_eq!(saved.recent[0].outcome, "completed");
        assert!(h.begin(10000).unwrap().is_none());
        fs::remove_dir_all(h.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn enable_only_uses_default_interval_and_disable_clears_pending_reservation() {
        let h = fixture();
        schedule(&h, json!({"enabled":true}), 100).unwrap();
        assert_eq!(h.status().next_wake_at, Some(100 + INTERVAL));
        schedule(&h, json!({"delay_minutes":2,"reason":"check"}), 110).unwrap();
        assert_eq!(h.status().next_wake_at, Some(230));
        schedule(
            &h,
            json!({"enabled":true,"delay_minutes":null,"reason":null}),
            115,
        )
        .unwrap();
        assert_eq!(h.status().next_wake_at, Some(230));
        schedule(
            &h,
            json!({"enabled":false,"delay_minutes":null,"reason":null}),
            120,
        )
        .unwrap();
        let saved = Heartbeat::load(h.path.clone()).unwrap().status();
        assert!(!saved.enabled);
        assert_eq!(saved.next_wake_at, None);
        assert!(saved.reason.is_empty());
        schedule(&h, json!({"enabled":false}), 130).unwrap();
        assert_eq!(h.status(), saved, "disabling again is harmless");
        fs::remove_dir_all(h.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn invalid_updates_do_not_change_memory_or_disk() {
        for enabled in [false, true] {
            let h = std::sync::Arc::new(fixture());
            h.enable(enabled, 100).unwrap();
            let before = h.status();
            let disk = fs::read(&h.path).unwrap();
            let tool = Schedule(h.clone());
            for args in [
                json!({}),
                json!({"enabled":null}),
                json!({"enabled":"false"}),
                json!({"enabled":true,"extra":1}),
                json!({"enabled":false,"delay_minutes":1,"reason":"check"}),
                json!({"enabled":false,"reason":"stop"}),
                json!({"enabled":true,"delay_minutes":1}),
                json!({"enabled":true,"reason":"check"}),
                json!({"enabled":true,"delay_minutes":null,"reason":"check"}),
                json!({"enabled":true,"delay_minutes":0,"reason":"check"}),
                json!({"enabled":true,"delay_minutes":10081,"reason":"check"}),
                json!({"enabled":true,"delay_minutes":-1,"reason":"check"}),
                json!({"enabled":true,"delay_minutes":1,"reason":"  "}),
                json!({"enabled":true,"delay_minutes":1,"reason":"中".repeat(501)}),
            ] {
                assert!(
                    tool.plan(&ActionContext::default(), &args).is_err(),
                    "{args}"
                );
                assert!(schedule(&h, args, 200).is_err());
                assert_eq!(h.status(), before);
                assert_eq!(fs::read(&h.path).unwrap(), disk);
            }
            fs::remove_dir_all(h.path.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn failed_save_does_not_partially_enable_or_reserve() {
        let h = fixture();
        h.enable(false, 100).unwrap();
        let before = h.status();
        let disk = fs::read(&h.path).unwrap();
        fs::create_dir(h.path.with_extension("tmp")).unwrap();
        let error = schedule(
            &h,
            json!({"enabled":true,"delay_minutes":1,"reason":"check"}),
            200,
        )
        .unwrap_err();
        assert!(error.contains("cannot save heartbeat"), "{error}");
        assert_eq!(h.status(), before);
        assert_eq!(fs::read(&h.path).unwrap(), disk);
        fs::remove_dir_all(h.path.parent().unwrap()).unwrap();
    }
    #[test]
    fn recovery_records_interruption_and_backoff_is_bounded() {
        let h = fixture();
        h.enable(true, 0).unwrap();
        h.begin(INTERVAL).unwrap();
        let restored = Heartbeat::load(h.path.clone()).unwrap();
        assert_eq!(restored.status().recent[0].outcome, "interrupted");
        for _ in 0..8 {
            let at = restored.status().next_wake_at.unwrap();
            restored.begin(at).unwrap();
            restored.finish("failed", at + 1).unwrap();
            assert!(restored.status().next_wake_at.unwrap() <= at + 1 + INTERVAL * 8);
        }
        fs::remove_dir_all(h.path.parent().unwrap()).unwrap();
    }
    #[test]
    fn corrupt_state_is_not_silently_reset() {
        let h = fixture();
        h.enable(true, 0).unwrap();
        fs::write(&h.path, "invalid").unwrap();
        assert!(Heartbeat::load(h.path.clone()).is_err());
        fs::remove_dir_all(h.path.parent().unwrap()).unwrap();
    }
}
