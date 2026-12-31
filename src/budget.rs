//! One reservation ledger per admitted input. A Tokio task spawned for a
//! child explicitly inherits the same ledger. Never hold a lock across await.
use crate::*;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub model_rounds: u64,
    pub attempts: u64,
    pub tool_calls: u64,
    pub reported_tokens: u64,
    pub active_ms: u64,
    pub repeats: u64,
    pub children: u64,
}
impl Limits {
    pub fn enabled(&self) -> bool {
        self != &Self::default()
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Stop {
    ModelRounds,
    Attempts,
    ToolCalls,
    ReportedTokens,
    ActiveMs,
    Repeats,
    Children,
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Snapshot {
    pub limits: Limits,
    pub stopped_by: Option<Stop>,
    model_rounds: u64,
    attempts: u64,
    // Older ledgers do not distinguish settled calls from in-flight ones.
    settled_attempts: Option<u64>,
    retries: u64,
    child_attempts: u64,
    compact_attempts: u64,
    tool_calls: u64,
    repeated_results: u64,
    children: u64,
    reported_tokens: u64,
    reported_input: u64,
    reported_output: u64,
    cached_input: u64,
    missing_usage: u64,
    missing_cache: u64,
    active_ms: u64,
    user_wait_ms: u64,
    // Absent on M2 logs. Do not infer historical activity from request totals.
    activity: Option<Activity>,
    // Sum over concurrent requests. This can exceed active_ms.
    request_ms: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum TokenLevel {
    Normal,
    Incomplete,
    NearLimit,
    AtLimit,
    OverLimit,
}

#[derive(Debug, Serialize)]
pub(crate) struct TokenStatus {
    level: TokenLevel,
    warning_at: u64,
    remaining_tokens: Option<u64>,
    over_by: u64,
    pending_attempts: Option<u64>,
    usage_complete: bool,
}

impl Snapshot {
    // Provider reports are retrospective. The running total can increase
    // while an earlier parent/child request is still outstanding.
    pub(crate) fn token_status(&self) -> Option<TokenStatus> {
        let cap = self.limits.reported_tokens;
        if cap == 0 {
            return None;
        }
        let used = self.reported_tokens;
        let warning_at = cap - cap / 5; // ceil(80% of cap) without multiplying u64
        let pending_attempts = self
            .settled_attempts
            .map(|n| self.attempts.saturating_sub(n));
        let usage_complete = pending_attempts == Some(0) && self.missing_usage == 0;
        let level = if used > cap {
            TokenLevel::OverLimit
        } else if used == cap {
            TokenLevel::AtLimit
        } else if used >= warning_at {
            TokenLevel::NearLimit
        } else if self.missing_usage > 0 {
            TokenLevel::Incomplete
        } else {
            TokenLevel::Normal
        };
        Some(TokenStatus {
            level,
            warning_at,
            usage_complete,
            pending_attempts,
            remaining_tokens: (usage_complete || used >= cap).then(|| cap.saturating_sub(used)),
            over_by: used.saturating_sub(cap),
        })
    }
}
#[derive(Default, Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Activity {
    elapsed_ms: u64,
    paused_ms: u64,
    overlap_ms: u64,
    child_active_ms: u64,
    running_children: usize,
    peak_children: usize,
    parent_waiting: bool,
}

// Integrate wall time between transitions. The union of concurrent children is
// charged once. Only the portion of a prompt with no live child is free.
struct Clock {
    last: Instant,
    waiting: bool,
    running: usize,
    peak: usize,
    active: Duration,
    paused: Duration,
    overlap: Duration,
    child: Duration,
    frozen: bool,
}
impl Clock {
    fn new(now: Instant) -> Self {
        Self {
            last: now,
            waiting: false,
            running: 0,
            peak: 0,
            active: Duration::ZERO,
            paused: Duration::ZERO,
            overlap: Duration::ZERO,
            child: Duration::ZERO,
            frozen: false,
        }
    }
    fn paused(&self) -> bool {
        self.waiting && self.running == 0
    }
    fn tick(&mut self, now: Instant) {
        if self.frozen {
            return;
        }
        let dt = now.saturating_duration_since(self.last);
        self.last = now;
        if self.paused() {
            self.paused += dt;
        } else {
            self.active += dt;
        }
        if self.running != 0 {
            self.child += dt;
            if self.waiting {
                self.overlap += dt;
            }
        }
    }
    fn transition(&mut self, now: Instant, waiting: bool, running: usize) {
        self.tick(now);
        self.waiting = waiting;
        self.running = running;
        self.peak = self.peak.max(running);
    }
    fn export(&self, stats: &mut Snapshot) {
        stats.active_ms = self.active.as_millis() as u64;
        stats.user_wait_ms = (self.paused + self.overlap).as_millis() as u64;
        stats.activity = Some(Activity {
            elapsed_ms: (self.active + self.paused).as_millis() as u64,
            paused_ms: self.paused.as_millis() as u64,
            overlap_ms: self.overlap.as_millis() as u64,
            child_active_ms: self.child.as_millis() as u64,
            running_children: self.running,
            peak_children: self.peak,
            parent_waiting: self.waiting,
        });
    }
}
struct State {
    clock: Clock,
    warned: Option<TokenLevel>,
    repeated: Option<(String, String, u64)>,
    stats: Snapshot,
}
#[derive(Clone)]
pub(crate) struct Budget {
    state: Arc<Mutex<State>>,
    cancel: CancellationToken,
    changed: Arc<Notify>,
}
tokio::task_local! {static CURRENT: Budget;}

fn reached(n: u64, limit: u64) -> bool {
    limit > 0 && n >= limit
}
impl Budget {
    pub fn new(limits: Limits, cancel: CancellationToken) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                clock: Clock::new(Instant::now()),
                warned: None,
                repeated: None,
                stats: Snapshot {
                    limits,
                    settled_attempts: Some(0),
                    ..Default::default()
                },
            })),
            cancel,
            changed: Arc::new(Notify::new()),
        }
    }
    pub async fn scope<T>(&self, future: impl Future<Output = T>) -> T {
        CURRENT.scope(self.clone(), future).await
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn activity(&self, waiting: bool, running: usize) {
        let mut s = self.lock();
        let paused = s.clock.paused();
        s.clock.transition(Instant::now(), waiting, running);
        if paused != s.clock.paused() {
            self.changed.notify_one();
        }
    }
    pub fn finish(&self) {
        let mut s = self.lock();
        s.clock.tick(Instant::now());
        s.clock.frozen = true;
    }
    pub fn snapshot(&self) -> Snapshot {
        let mut s = self.lock();
        s.clock.tick(Instant::now());
        let mut stats = s.stats.clone();
        s.clock.export(&mut stats);
        stats
    }
    // Only the parent writes notices, at a response boundary. Never insert a
    // child notice between an approval node and its adjacent answer.
    pub fn token_notice(&self) -> Option<String> {
        let mut s = self.lock();
        let v = &s.stats;
        let status = v.token_status()?;
        if s.warned == Some(status.level) {
            return None;
        }
        let label = match status.level {
            TokenLevel::Normal => return None,
            TokenLevel::Incomplete => "Token usage incomplete",
            TokenLevel::NearLimit => "Token budget warning",
            TokenLevel::AtLimit => "Token budget reached",
            TokenLevel::OverLimit => "Token budget exceeded",
        };
        let mut text = format!(
            "{label} · {}/{}",
            v.reported_tokens, v.limits.reported_tokens
        );
        match status.remaining_tokens {
            Some(n) => text.push_str(&format!(" · Remaining tokens {n}")),
            None => text.push_str(" · Token balance unknown"),
        }
        if status.over_by > 0 {
            text.push_str(&format!(" · Tokens over limit {}", status.over_by));
        }
        if !status.usage_complete {
            text.push_str(" · Only reported usage included");
        }
        s.warned = Some(status.level);
        Some(text)
    }
    fn reserve(&self, f: impl FnOnce(&mut State) -> Option<Stop>) -> Result<()> {
        let mut s = self.lock();
        s.clock.tick(Instant::now());
        ensure!(
            s.stats.stopped_by.is_none() && !self.cancel.is_cancelled(),
            "cancelled"
        );
        let reason = if reached(s.clock.active.as_millis() as u64, s.stats.limits.active_ms) {
            Some(Stop::ActiveMs)
        } else {
            f(&mut s)
        };
        if let Some(reason) = reason {
            s.stats.stopped_by = Some(reason);
            drop(s);
            self.cancel.cancel();
            anyhow::bail!("Run budget exhausted: {reason:?}")
        }
        Ok(())
    }
    pub async fn deadline(&self) {
        let limit = self.lock().stats.limits.active_ms;
        if limit == 0 {
            return std::future::pending().await;
        }
        loop {
            let (paused, remaining) = {
                let mut s = self.lock();
                s.clock.tick(Instant::now());
                (
                    s.clock.paused(),
                    Duration::from_millis(limit).saturating_sub(s.clock.active),
                )
            };
            if remaining.is_zero() {
                if self.reserve(|_| None).is_err() {
                    return;
                }
                continue;
            }
            // One sleeper per turn. notify_one retains a permit if the last
            // child exits between reading the clock and polling the future.
            if paused {
                self.changed.notified().await;
            } else {
                tokio::select! {
                    _ = self.changed.notified() => {},
                    _ = tokio::time::sleep(remaining) => {},
                }
            }
        }
    }
    pub fn child(&self) -> Result<()> {
        self.reserve(|s| {
            if reached(s.stats.children, s.stats.limits.children) {
                return Some(Stop::Children);
            }
            s.stats.children += 1;
            None
        })
    }
}

fn reserve(f: impl FnOnce(&mut State) -> Option<Stop>) -> Result<()> {
    CURRENT.try_with(|b| b.reserve(f)).unwrap_or(Ok(()))
}
pub(crate) fn round() -> Result<()> {
    reserve(|s| {
        let v = &mut s.stats;
        if reached(v.reported_tokens, v.limits.reported_tokens) {
            return Some(Stop::ReportedTokens);
        }
        if reached(v.model_rounds, v.limits.model_rounds) {
            return Some(Stop::ModelRounds);
        }
        v.model_rounds += 1;
        None
    })
}
pub(crate) fn attempt(kind: &str, retry: bool) -> Result<()> {
    reserve(|s| {
        let v = &mut s.stats;
        if reached(v.reported_tokens, v.limits.reported_tokens) {
            return Some(Stop::ReportedTokens);
        }
        if reached(v.attempts, v.limits.attempts) {
            return Some(Stop::Attempts);
        }
        v.attempts += 1;
        v.retries += u64::from(retry);
        v.child_attempts += u64::from(kind == "subagent");
        v.compact_attempts += u64::from(kind == "compact");
        None
    })
}
pub(crate) fn report(
    total: Option<u64>,
    input: Option<u64>,
    output: Option<u64>,
    cached: Option<u64>,
    elapsed: Duration,
) {
    let _ = CURRENT.try_with(|b| {
        let mut s = b.lock();
        let v = &mut s.stats;
        v.request_ms = v.request_ms.saturating_add(elapsed.as_millis() as u64);
        if let Some(n) = &mut v.settled_attempts {
            *n = n.saturating_add(1);
        }
        v.reported_tokens = v.reported_tokens.saturating_add(total.unwrap_or_default());
        v.reported_input = v.reported_input.saturating_add(input.unwrap_or_default());
        v.reported_output = v.reported_output.saturating_add(output.unwrap_or_default());
        v.cached_input = v.cached_input.saturating_add(cached.unwrap_or_default());
        v.missing_usage += u64::from(total.is_none());
        v.missing_cache += u64::from(cached.is_none());
    });
}
fn key(name: &str, args: &str) -> String {
    context::fingerprint(&format!("{name}\n{args}"))
}
pub(crate) fn tool(name: &str, args: &str) -> Result<()> {
    reserve(|s| {
        let v = &mut s.stats;
        if reached(v.tool_calls, v.limits.tool_calls) {
            return Some(Stop::ToolCalls);
        }
        if let Some((k, _, n)) = &s.repeated
            && reached(*n, v.limits.repeats)
            && *k == key(name, args)
        {
            return Some(Stop::Repeats);
        }
        v.tool_calls += 1;
        None
    })
}
// A repeat is evidence, never a cached result or permission to replay a write.
pub(crate) fn outcome(call: &model::Call, text: &str) -> bool {
    CURRENT
        .try_with(|b| {
            let k = key(&call.name, &call.arguments);
            let result = context::fingerprint(text);
            let mut s = b.lock();
            let mut count = 1;
            if let Some((a, r, n)) = &s.repeated
                && *a == k
                && *r == result
            {
                count = n + 1;
                s.stats.repeated_results += 1;
            }
            s.repeated = Some((k, result, count));
            reached(count, s.stats.limits.repeats)
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wall_clock_charges_overlapping_children_once_and_freezes() {
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        let mut c = Clock::new(t);
        c.transition(at(10), false, 1);
        c.transition(at(20), true, 1);
        c.transition(at(30), true, 2);
        c.transition(at(70), true, 1);
        c.transition(at(80), true, 0);
        c.transition(at(100), false, 0);
        c.transition(at(110), true, 0);
        c.transition(at(170), false, 0);
        c.tick(at(200));
        c.frozen = true;
        c.tick(at(900));
        let mut stats = Snapshot::default();
        c.export(&mut stats);
        let a = stats.activity.unwrap();
        assert_eq!((stats.active_ms, stats.user_wait_ms), (120, 140));
        assert_eq!((a.elapsed_ms, a.paused_ms, a.overlap_ms), (200, 80, 60));
        assert_eq!((a.peak_children, a.child_active_ms), (2, 70));
    }
    #[test]
    fn historical_and_unsettled_usage_never_invent_a_balance() {
        let old: Snapshot = serde_json::from_str(
            r#"{"limits":{"reported_tokens":11},"attempts":1,"reported_tokens":4}"#,
        )
        .unwrap();
        assert!(old.activity.is_none());
        let old_status = old.token_status().unwrap();
        assert_eq!(old_status.warning_at, 9);
        assert!(old_status.remaining_tokens.is_none());
        let mut s = Snapshot {
            settled_attempts: Some(0),
            ..old
        };
        assert_eq!(s.token_status().unwrap().pending_attempts, Some(1));
        assert!(s.token_status().unwrap().remaining_tokens.is_none());
        s.settled_attempts = Some(1);
        assert_eq!(s.token_status().unwrap().remaining_tokens, Some(7));
        s.missing_usage = 1;
        let status = s.token_status().unwrap();
        assert_eq!(status.level, TokenLevel::Incomplete);
        assert!(status.remaining_tokens.is_none());
        s.limits.reported_tokens = u64::MAX;
        assert!(s.token_status().unwrap().warning_at > u64::MAX / 2);
        s.limits.reported_tokens = 0;
        assert!(s.token_status().is_none());
    }
    #[tokio::test]
    async fn resumed_deadline_reuses_remaining_time_and_quiet_wait_does_not_expire() {
        let b = Budget::new(
            Limits {
                active_ms: 500,
                ..Default::default()
            },
            CancellationToken::new(),
        );
        b.activity(true, 1);
        let clock = b.clone();
        let task = tokio::spawn(async move { clock.deadline().await });
        tokio::time::sleep(Duration::from_millis(170)).await;
        b.activity(true, 0);
        let previous = b.snapshot().active_ms;
        tokio::time::sleep(Duration::from_millis(550)).await;
        assert_eq!(b.snapshot().active_ms, previous);
        assert!(!task.is_finished());
        b.activity(false, 0);
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(b.snapshot().stopped_by, Some(Stop::ActiveMs)));
        assert!(b.snapshot().active_ms >= 500);
    }
    #[tokio::test]
    async fn simultaneous_parent_and_child_share_the_last_permit() {
        let b = Budget::new(
            Limits {
                attempts: 1,
                ..Default::default()
            },
            CancellationToken::new(),
        );
        let children: Vec<_> = (0..16)
            .map(|i| {
                let shared = b.clone();
                tokio::spawn(async move {
                    shared
                        .scope(async { attempt(if i == 0 { "coding" } else { "subagent" }, false) })
                        .await
                })
            })
            .collect();
        let mut ok = 0;
        for c in children {
            ok += usize::from(c.await.unwrap().is_ok());
        }
        assert_eq!(ok, 1);
        assert_eq!(b.snapshot().attempts, 1);
        assert!(matches!(b.snapshot().stopped_by, Some(Stop::Attempts)));
    }
    #[tokio::test]
    async fn waiting_does_not_spend_active_time() {
        let b = Budget::new(
            Limits {
                active_ms: 100,
                ..Default::default()
            },
            CancellationToken::new(),
        );
        b.activity(true, 0);
        tokio::time::sleep(Duration::from_millis(120)).await;
        b.activity(false, 0);
        assert!(b.snapshot().user_wait_ms >= 100);
        b.scope(async { round().unwrap() }).await;
        tokio::time::timeout(Duration::from_secs(2), b.deadline())
            .await
            .unwrap();
        assert!(matches!(b.snapshot().stopped_by, Some(Stop::ActiveMs)));
    }
}
