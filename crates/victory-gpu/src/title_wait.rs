//! Opt-in profiling of time spent blocking title threads inside `victory-gpu`
//! (`VICTORY_TITLE_WAIT_PROFILE=1`; off by default, zero overhead when off).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Bucket {
    PresentWait = 0,
    SubmitRoomWait,
    SubmitDrainWait,
    ExecuteLists,
    ListClose,
    ListReset,
    ThinExternalWait,
    FenceSettleWait,
    FenceEventLatency,
    FencePoll,
    ResourceCreate,
    DescriptorSync,
    PipelineCreate,
}

const COUNT: usize = 13;

const NAMES: [&str; COUNT] = [
    "present_wait",
    "submit_room_wait",
    "submit_drain_wait",
    "execute_lists",
    "list_close",
    "list_reset",
    "thin_external_wait",
    "fence_settle_wait",
    "fence_event_latency",
    "fence_poll",
    "resource_create",
    "descriptor_sync",
    "pipeline_create",
];

#[repr(align(64))]
struct Counters {
    ns: [AtomicU64; COUNT],
    calls: [AtomicU64; COUNT],
}

static COUNTERS: [Counters; 64] = [const {
    Counters {
        ns: [const { AtomicU64::new(0) }; COUNT],
        calls: [const { AtomicU64::new(0) }; COUNT],
    }
}; 64];
static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    static SHARD: usize = NEXT_SHARD.fetch_add(1, Relaxed) % COUNTERS.len();
}

#[inline]
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TITLE_WAIT_PROFILE").is_some_and(|v| v == "1"))
}

pub(crate) struct Scope {
    bucket: Bucket,
    start: Option<Instant>,
}

impl Scope {
    #[inline]
    pub(crate) fn start(bucket: Bucket) -> Self {
        let start = on().then(Instant::now);
        Self { bucket, start }
    }
}

impl Drop for Scope {
    #[inline]
    fn drop(&mut self) {
        if let Some(start) = self.start {
            record(self.bucket, start.elapsed().as_nanos() as u64);
        }
    }
}

#[inline]
pub(crate) fn scope(bucket: Bucket) -> Scope {
    Scope::start(bucket)
}

#[inline]
pub(crate) fn record(bucket: Bucket, ns: u64) {
    let idx = bucket as usize;
    SHARD.with(|&shard| {
        COUNTERS[shard].ns[idx].fetch_add(ns, Relaxed);
        COUNTERS[shard].calls[idx].fetch_add(1, Relaxed);
    });
}

#[inline]
pub(crate) fn count(bucket: Bucket) {
    if on() {
        SHARD.with(|&shard| COUNTERS[shard].calls[bucket as usize].fetch_add(1, Relaxed));
    }
}

#[inline]
pub(crate) fn now() -> Option<Instant> {
    on().then(Instant::now)
}

/// Logs the per-frame title wait breakdown, sorted by ms/frame descending.
#[cfg(windows)]
pub(crate) fn line(frames: f64) {
    if !on() || frames <= 0.0 {
        return;
    }
    let mut rows: Vec<(&'static str, f64, f64, f64)> = Vec::with_capacity(COUNT);
    let mut total_ms = 0.0;
    for i in 0..COUNT {
        let (mut ns, mut calls) = (0, 0);
        for shard in &COUNTERS {
            if shard.ns[i].load(Relaxed) != 0 {
                ns += shard.ns[i].swap(0, Relaxed);
            }
            if shard.calls[i].load(Relaxed) != 0 {
                calls += shard.calls[i].swap(0, Relaxed);
            }
        }
        if ns == 0 && calls == 0 {
            continue;
        }
        let ms_per_frame = ns as f64 / 1e6 / frames;
        let calls_per_frame = calls as f64 / frames;
        let us_per_call = if calls > 0 { ns as f64 / 1e3 / calls as f64 } else { 0.0 };
        total_ms += ms_per_frame;
        rows.push((NAMES[i], ms_per_frame, calls_per_frame, us_per_call));
    }
    if rows.is_empty() {
        return;
    }
    rows.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut parts = Vec::with_capacity(rows.len());
    for (name, ms, calls, us) in rows {
        if ms >= 0.01 {
            parts.push(format!("{name}={ms:.2}ms ({calls:.0}x, {us:.1}us)"));
        } else {
            parts.push(format!("{name}({calls:.0}x)"));
        }
    }
    tracing::info!(
        "title wait profile per frame (VICTORY_TITLE_WAIT_PROFILE=1, sum={total_ms:.2}ms): {}",
        parts.join(", ")
    );
}
