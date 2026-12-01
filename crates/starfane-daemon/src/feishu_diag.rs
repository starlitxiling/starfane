//! Feishu consumer health and outbound/inbound delivery diagnostics.

use serde::{Deserialize, Serialize};
use starfane_proto::id;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, MutexGuard};

/// Maximum number of recent delivery/operation samples retained per snapshot.
pub const MAX_RECENT_EVENTS: usize = 24;

pub const CONSUMER_STATUS_STARTING: &str = "starting";
pub const CONSUMER_STATUS_CONNECTED: &str = "connected";
pub const CONSUMER_STATUS_RECONNECTING: &str = "reconnecting";
pub const CONSUMER_STATUS_STOPPED: &str = "stopped";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct FeishuConsumerHealth {
    pub key: String,
    pub status: String,
    pub pid: Option<u32>,
    pub started_ms: Option<u64>,
    pub ready_ms: Option<u64>,
    pub last_event_ms: Option<u64>,
    pub last_heartbeat_ms: Option<u64>,
    pub event_count: u64,
    pub restart_count: u64,
    pub last_error: Option<String>,
}

impl FeishuConsumerHealth {
    fn new(key: &str, status: &str) -> Self {
        Self {
            key: key.to_string(),
            status: status.to_string(),
            pid: None,
            started_ms: None,
            ready_ms: None,
            last_event_ms: None,
            last_heartbeat_ms: None,
            event_count: 0,
            restart_count: 0,
            last_error: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct FeishuDeliverySample {
    pub ts_ms: u64,
    pub kind: String,
    pub ok: bool,
    pub latency_ms: u64,
    pub detail: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct FeishuDiagnosticsSnapshot {
    pub enabled: bool,
    pub updated_ms: u64,
    pub consumers: Vec<FeishuConsumerHealth>,
    pub recent_events: Vec<FeishuDeliverySample>,
    pub total_sent: u64,
    pub total_errors: u64,
    pub avg_latency_ms: Option<u64>,
}

#[derive(Debug, Default)]
struct TrackerState {
    enabled: bool,
    updated_ms: u64,
    consumers: BTreeMap<String, FeishuConsumerHealth>,
    recent_events: VecDeque<FeishuDeliverySample>,
    total_sent: u64,
    total_errors: u64,
}

/// Thread-safe in-memory tracker for Feishu event consumers and API delivery samples.
#[derive(Debug)]
pub struct FeishuDiagnosticsTracker {
    inner: Mutex<TrackerState>,
}

impl Default for FeishuDiagnosticsTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl FeishuDiagnosticsTracker {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(TrackerState {
                updated_ms: id::now_ms(),
                ..TrackerState::default()
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, TrackerState> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Record whether the Feishu adapter is enabled in daemon configuration.
    pub fn set_enabled(&self, enabled: bool) {
        let mut st = self.lock();
        st.enabled = enabled;
        st.updated_ms = id::now_ms();
    }

    /// Mark consumer `key` as starting (incrementing `restart_count` after the initial start).
    pub fn consumer_starting(&self, key: &str, pid: Option<u32>) {
        let now = id::now_ms();
        let mut st = self.lock();
        st.updated_ms = now;
        if let Some(entry) = st.consumers.get_mut(key) {
            entry.status = CONSUMER_STATUS_STARTING.to_string();
            entry.pid = pid;
            entry.started_ms = Some(now);
            entry.ready_ms = None;
            entry.restart_count = entry.restart_count.saturating_add(1);
        } else {
            let mut entry = FeishuConsumerHealth::new(key, CONSUMER_STATUS_STARTING);
            entry.pid = pid;
            entry.started_ms = Some(now);
            st.consumers.insert(key.to_string(), entry);
        }
    }

    /// Mark consumer `key` as connected/ready and clear any prior error.
    pub fn consumer_ready(&self, key: &str, pid: Option<u32>) {
        let now = id::now_ms();
        let mut st = self.lock();
        st.updated_ms = now;
        let entry = st
            .consumers
            .entry(key.to_string())
            .or_insert_with(|| FeishuConsumerHealth::new(key, CONSUMER_STATUS_CONNECTED));
        entry.status = CONSUMER_STATUS_CONNECTED.to_string();
        if pid.is_some() {
            entry.pid = pid;
        }
        if entry.started_ms.is_none() {
            entry.started_ms = Some(now);
        }
        entry.ready_ms = Some(now);
        entry.last_error = None;
    }

    /// Record a consumer heartbeat timestamp.
    pub fn consumer_heartbeat(&self, key: &str) {
        let now = id::now_ms();
        let mut st = self.lock();
        st.updated_ms = now;
        let entry = st.consumers.entry(key.to_string()).or_insert_with(|| {
            let mut created = FeishuConsumerHealth::new(key, CONSUMER_STATUS_CONNECTED);
            created.started_ms = Some(now);
            created.ready_ms = Some(now);
            created
        });
        entry.last_heartbeat_ms = Some(now);
    }

    /// Record an inbound event processed by consumer `key`.
    pub fn consumer_event(&self, key: &str) {
        let now = id::now_ms();
        let mut st = self.lock();
        st.updated_ms = now;
        let entry = st.consumers.entry(key.to_string()).or_insert_with(|| {
            let mut created = FeishuConsumerHealth::new(key, CONSUMER_STATUS_CONNECTED);
            created.started_ms = Some(now);
            created.ready_ms = Some(now);
            created
        });
        entry.last_event_ms = Some(now);
        entry.event_count = entry.event_count.saturating_add(1);
    }

    /// Mark consumer `key` as reconnecting after an error.
    pub fn consumer_error(&self, key: &str, err: String) {
        let now = id::now_ms();
        let mut st = self.lock();
        st.updated_ms = now;
        let entry = st
            .consumers
            .entry(key.to_string())
            .or_insert_with(|| FeishuConsumerHealth::new(key, CONSUMER_STATUS_RECONNECTING));
        entry.status = CONSUMER_STATUS_RECONNECTING.to_string();
        entry.last_error = Some(err);
    }

    /// Mark consumer `key` as stopped and clear its PID.
    pub fn consumer_stopped(&self, key: &str) {
        let now = id::now_ms();
        let mut st = self.lock();
        st.updated_ms = now;
        let entry = st
            .consumers
            .entry(key.to_string())
            .or_insert_with(|| FeishuConsumerHealth::new(key, CONSUMER_STATUS_STOPPED));
        entry.status = CONSUMER_STATUS_STOPPED.to_string();
        entry.pid = None;
    }

    /// Append a delivery/operation sample (retaining only the newest 24 samples).
    pub fn record_delivery(
        &self,
        kind: &str,
        ok: bool,
        latency_ms: u64,
        detail: Option<String>,
        error: Option<String>,
    ) {
        let now = id::now_ms();
        let mut st = self.lock();
        st.updated_ms = now;
        if ok {
            st.total_sent = st.total_sent.saturating_add(1);
        } else {
            st.total_errors = st.total_errors.saturating_add(1);
        }
        st.recent_events.push_back(FeishuDeliverySample {
            ts_ms: now,
            kind: kind.to_string(),
            ok,
            latency_ms,
            detail,
            error,
        });
        while st.recent_events.len() > MAX_RECENT_EVENTS {
            st.recent_events.pop_front();
        }
    }

    /// Produce a deterministic, JSON-serializable diagnostics snapshot.
    pub fn snapshot(&self) -> FeishuDiagnosticsSnapshot {
        let st = self.lock();
        let consumers: Vec<FeishuConsumerHealth> = st.consumers.values().cloned().collect();
        let recent_events: Vec<FeishuDeliverySample> = st.recent_events.iter().cloned().collect();
        let avg_latency_ms = if recent_events.is_empty() {
            None
        } else {
            let sum: u128 = recent_events.iter().map(|s| u128::from(s.latency_ms)).sum();
            Some((sum / recent_events.len() as u128) as u64)
        };
        FeishuDiagnosticsSnapshot {
            enabled: st.enabled,
            updated_ms: st.updated_ms,
            consumers,
            recent_events,
            total_sent: st.total_sent,
            total_errors: st.total_errors,
            avg_latency_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consumer_lifecycle_transitions_and_sorted_keys() {
        let tracker = FeishuDiagnosticsTracker::new();
        tracker.set_enabled(true);

        // Register in reverse key order to verify deterministic key sorting.
        tracker.consumer_starting("im.message.receive_v1", Some(101));
        tracker.consumer_starting("card.action.trigger", Some(202));

        let s1 = tracker.snapshot();
        assert!(s1.enabled);
        assert_eq!(s1.consumers.len(), 2);
        assert_eq!(s1.consumers[0].key, "card.action.trigger");
        assert_eq!(s1.consumers[1].key, "im.message.receive_v1");
        assert_eq!(s1.consumers[1].status, "starting");
        assert_eq!(s1.consumers[1].pid, Some(101));
        assert!(s1.consumers[1].started_ms.is_some());
        assert_eq!(s1.consumers[1].ready_ms, None);
        assert_eq!(s1.consumers[1].restart_count, 0);

        // starting -> ready -> heartbeat -> event -> error -> starting (restarts+=1)
        tracker.consumer_ready("im.message.receive_v1", Some(101));
        let s2 = tracker.snapshot();
        let msg = &s2.consumers[1];
        assert_eq!(msg.status, "connected");
        assert_eq!(msg.pid, Some(101));
        assert!(msg.ready_ms.is_some());
        assert_eq!(msg.last_heartbeat_ms, None);
        assert_eq!(msg.last_error, None);

        tracker.consumer_heartbeat("im.message.receive_v1");
        tracker.consumer_event("im.message.receive_v1");
        tracker.consumer_event("im.message.receive_v1");
        let s3 = tracker.snapshot();
        let msg = &s3.consumers[1];
        assert!(msg.last_heartbeat_ms.is_some());
        assert!(msg.last_event_ms.is_some());
        assert_eq!(msg.event_count, 2);

        tracker.consumer_error("im.message.receive_v1", "eof on pipe".into());
        let s4 = tracker.snapshot();
        let msg = &s4.consumers[1];
        assert_eq!(msg.status, "reconnecting");
        assert_eq!(msg.last_error.as_deref(), Some("eof on pipe"));

        tracker.consumer_starting("im.message.receive_v1", Some(303));
        let s5 = tracker.snapshot();
        let msg = &s5.consumers[1];
        assert_eq!(msg.status, "starting");
        assert_eq!(msg.pid, Some(303));
        assert_eq!(msg.ready_ms, None);
        assert_eq!(msg.restart_count, 1);
        assert_eq!(msg.event_count, 2);

        // Subsequent ready clears last_error; stopped clears pid.
        tracker.consumer_ready("im.message.receive_v1", None);
        let s6 = tracker.snapshot();
        assert_eq!(s6.consumers[1].status, "connected");
        assert_eq!(s6.consumers[1].pid, Some(303));
        assert_eq!(s6.consumers[1].last_error, None);

        tracker.consumer_stopped("im.message.receive_v1");
        let s7 = tracker.snapshot();
        assert_eq!(s7.consumers[1].status, "stopped");
        assert_eq!(s7.consumers[1].pid, None);
    }

    #[test]
    fn recent_events_ring_buffer_caps_at_24_and_computes_avg_latency() {
        let tracker = FeishuDiagnosticsTracker::new();
        assert_eq!(tracker.snapshot().avg_latency_ms, None);
        assert_eq!(tracker.snapshot().total_sent, 0);
        assert_eq!(tracker.snapshot().total_errors, 0);

        // Record 3 samples first to verify exact avg_latency_ms and ok/error counts.
        tracker.record_delivery("send_card", true, 10, Some("c1".into()), None);
        tracker.record_delivery("reply_card", true, 20, Some("c2".into()), None);
        tracker.record_delivery("patch_card", false, 30, None, Some("timeout".into()));

        let snap = tracker.snapshot();
        assert_eq!(snap.total_sent, 2);
        assert_eq!(snap.total_errors, 1);
        assert_eq!(snap.recent_events.len(), 3);
        assert_eq!(snap.avg_latency_ms, Some(20));

        // Push 27 more samples (total 30) so ring buffer drops the oldest 6.
        for i in 4..=30u64 {
            tracker.record_delivery(
                "callback",
                i % 5 != 0,
                i * 10,
                Some(format!("ev-{i}")),
                (i % 5 == 0).then(|| format!("err-{i}")),
            );
        }

        let capped = tracker.snapshot();
        assert_eq!(capped.recent_events.len(), MAX_RECENT_EVENTS);
        // Oldest retained sample should be #7 (ev-7, latency 70); newest is #30 (ev-30, latency 300).
        assert_eq!(capped.recent_events[0].detail.as_deref(), Some("ev-7"));
        assert_eq!(capped.recent_events[0].latency_ms, 70);
        assert_eq!(
            capped.recent_events[MAX_RECENT_EVENTS - 1]
                .detail
                .as_deref(),
            Some("ev-30")
        );
        assert_eq!(capped.recent_events[MAX_RECENT_EVENTS - 1].latency_ms, 300);

        // Average of 70, 80, ..., 300 = (70 + 300) / 2 = 185.
        assert_eq!(capped.avg_latency_ms, Some(185));
        // Total sent/errors track cumulative counts across all 30 events:
        // first 3: 2 ok, 1 err; remaining 27 (4..=30): multiples of 5 are 5,10,15,20,25,30 (6 errs, 21 ok).
        assert_eq!(capped.total_sent, 23);
        assert_eq!(capped.total_errors, 7);

        // Ensure JSON roundtrip works cleanly via serde_json.
        let json = serde_json::to_value(&capped).unwrap();
        let roundtrip: FeishuDiagnosticsSnapshot = serde_json::from_value(json).unwrap();
        assert_eq!(roundtrip, capped);
    }
}
