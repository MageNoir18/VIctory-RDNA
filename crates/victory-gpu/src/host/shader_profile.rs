//! Bottom-of-pipe GPU timestamps around consecutive work of the same kind
//! and pipeline. Adjacent intervals share a timestamp. Each list resolves
//! once, and its existing submission fence protects the readback and reuse.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::{Host, HostList};
use crate::pipeline::host::HostPipeline;

const QUERIES: u32 = 16_384;
const OVERFLOW: &str = "query overflow";

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SHADER_GPU_PROFILE").is_some_and(|v| v == "1"))
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) struct Targets {
    pub(crate) extent: [u32; 2],
    pub(crate) colors: usize,
    pub(crate) depth: bool,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Shader {
    stage: &'static str,
    hash: String,
}

#[derive(Debug, Eq, Hash, PartialEq)]
struct Pipeline {
    name: String,
    shaders: Vec<Shader>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Pass {
    kind: &'static str,
    pipeline: Option<Arc<Pipeline>>,
    targets: Targets,
}

struct Interval {
    pass: Pass,
    calls: u64,
}

struct Queries {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
}

#[derive(Default)]
pub(crate) struct Recording {
    queries: Option<Queries>,
    pipelines: HashMap<usize, Arc<Pipeline>>,
    intervals: Vec<Interval>,
    current_pso: usize,
    resolved: bool,
    last_submission: Option<u64>,
}

impl HostList {
    #[inline]
    pub(crate) fn profile_command(&self, kind: &'static str) {
        self.profile_work(kind, None, Targets::default());
    }

    #[inline]
    pub(crate) fn profile_work(
        &self,
        kind: &'static str,
        pso: Option<&HostPipeline>,
        targets: Targets,
    ) {
        if let Some(recording) = &self.shader_profile {
            let mut recording = recording.lock().unwrap_or_else(|e| e.into_inner());
            recording.mark(&self.list, kind, pso, targets);
        }
    }
}

impl Queries {
    fn new() -> Option<Self> {
        let host = super::host()?;
        let mut heap = None;
        // SAFETY: the description requests a timestamp heap on the drawing device.
        unsafe {
            host.device
                .CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC {
                        Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                        Count: QUERIES,
                        NodeMask: 0,
                    },
                    &mut heap,
                )
                .ok()?;
        }
        Some(Self {
            heap: heap?,
            back: host.read_back_buffer(u64::from(QUERIES) * 8)?,
        })
    }
}

impl Recording {
    fn mark(
        &mut self,
        list: &super::rec::Rec,
        kind: &'static str,
        pso: Option<&HostPipeline>,
        targets: Targets,
    ) {
        let key = pso.map_or(0, |p| p.pso.as_raw() as usize);
        if let Some(last) = self.intervals.last_mut()
            && (last.pass.kind == OVERFLOW
                || (self.current_pso == key
                    && last.pass.kind == kind
                    && last.pass.targets == targets))
        {
            last.calls += 1;
            return;
        }
        static FAILED: OnceLock<()> = OnceLock::new();
        if self.queries.is_none() {
            if FAILED.get().is_some() {
                return;
            }
            self.queries = Queries::new();
        }
        let Some(queries) = &self.queries else {
            FAILED.get_or_init(|| {
                tracing::warn!("shader GPU profile could not allocate timestamp queries")
            });
            return;
        };
        let at = self.intervals.len() as u32;
        // Always leave space for the overflow interval and the final stamp.
        let pass = if at == QUERIES - 2 {
            Pass {
                kind: OVERFLOW,
                pipeline: None,
                targets: Targets::default(),
            }
        } else {
            let pipeline = pso.map(|p| {
                Arc::clone(self.pipelines.entry(key).or_insert_with(|| {
                    Arc::new(Pipeline {
                        name: p.name.clone(),
                        shaders: p
                            .stages
                            .iter()
                            .map(|s| Shader {
                                stage: s.shader.stage,
                                hash: s.shader.hash.clone(),
                            })
                            .collect(),
                    })
                }))
            });
            Pass {
                kind,
                pipeline,
                targets,
            }
        };
        // SAFETY: an open list and an in-range query owned by this recording.
        unsafe { list.EndQuery(&queries.heap, D3D12_QUERY_TYPE_TIMESTAMP, at) };
        self.intervals.push(Interval { pass, calls: 1 });
        self.current_pso = key;
    }

    pub(super) fn tail(&mut self, list: &super::rec::Rec) {
        if !self.intervals.is_empty() {
            self.mark(list, "list epilogue", None, Targets::default());
        }
    }

    pub(super) fn resolve(&mut self, list: &super::rec::Rec) {
        let Some(queries) = &self.queries else { return };
        let end = self.intervals.len() as u32;
        if end == 0 {
            return;
        }
        // SAFETY: all queries in this range have a stamp in this list. The
        // dedicated readback is in COPY_DEST and stays alive with the list.
        unsafe {
            list.EndQuery(&queries.heap, D3D12_QUERY_TYPE_TIMESTAMP, end);
            list.ResolveQueryData(
                &queries.heap,
                D3D12_QUERY_TYPE_TIMESTAMP,
                0,
                end + 1,
                &queries.back,
                0,
            );
        }
        self.resolved = true;
    }

    pub(super) fn reset(&mut self) {
        self.pipelines.clear();
        self.intervals.clear();
        self.current_pso = 0;
        self.resolved = false;
        self.last_submission = None;
    }
}

#[derive(Default)]
struct Time {
    ticks: u64,
    calls: u64,
}

#[derive(Default)]
struct Totals {
    passes: HashMap<Pass, Time>,
    lists: u64,
    ticks: u64,
    longest: u64,
    read_errors: u64,
    repeated_lists: u64,
}

static TOTALS: Mutex<Option<Totals>> = Mutex::new(None);
static FREQUENCY: OnceLock<u64> = OnceLock::new();

impl Host {
    /// Called on the submission or landing thread, before the lists reset.
    pub(super) fn collect_shader_profile<'a>(
        &self,
        fence: u64,
        submission: u64,
        lists: impl IntoIterator<Item = &'a HostList>,
    ) {
        if !enabled() {
            return;
        }
        // SAFETY: a plain query on the existing submission fence and queue.
        let completed = unsafe { self.fence.GetCompletedValue() };
        if completed < fence || completed == u64::MAX {
            return;
        }
        let frequency =
            *FREQUENCY.get_or_init(|| unsafe { self.queue.GetTimestampFrequency() }.unwrap_or(0));
        if frequency == 0 {
            return;
        }
        let mut sums = TOTALS.lock().unwrap_or_else(|e| e.into_inner());
        let sums = sums.get_or_insert_with(Totals::default);
        for list in lists {
            let Some(recording) = &list.shader_profile else {
                continue;
            };
            let mut recording = recording.lock().unwrap_or_else(|e| e.into_inner());
            if !recording.resolved {
                continue;
            }
            if recording.last_submission.replace(submission) == Some(submission) {
                // One readback per list. A duplicate in the same submission
                // leaves the final execution's stamps in it.
                sums.repeated_lists += 1;
                continue;
            }
            let queries = recording.queries.as_ref().expect("resolved timestamp heap");
            let count = recording.intervals.len() + 1;
            let range = D3D12_RANGE {
                Begin: 0,
                End: count * 8,
            };
            let mut data = std::ptr::null_mut();
            // SAFETY: the GPU finished all writes, and the list cannot be
            // resubmitted or reset while landing or under the submission lock.
            unsafe {
                if queries.back.Map(0, Some(&range), Some(&mut data)).is_err() {
                    sums.read_errors += 1;
                    continue;
                }
                let stamps = std::slice::from_raw_parts(data.cast::<u64>(), count);
                let ticks = stamps[count - 1].saturating_sub(stamps[0]);
                sums.lists += 1;
                sums.ticks += ticks;
                sums.longest = sums.longest.max(ticks);
                for (interval, pair) in recording.intervals.iter().zip(stamps.windows(2)) {
                    let time = sums.passes.entry(interval.pass.clone()).or_default();
                    time.ticks += pair[1].saturating_sub(pair[0]);
                    time.calls += interval.calls;
                }
                queries
                    .back
                    .Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
            }
        }
    }
}

pub(super) fn line(frames: f64) {
    if !enabled() || frames <= 0.0 {
        return;
    }
    let Some(&frequency) = FREQUENCY.get().filter(|&&n| n != 0) else {
        return;
    };
    let Some(sums) = TOTALS.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    if sums.lists == 0 && sums.read_errors == 0 {
        return;
    }
    let ms = |ticks: u64| ticks as f64 * 1_000.0 / frequency as f64 / frames;
    tracing::info!(
        frames,
        lists = sums.lists,
        ms_per_frame = ms(sums.ticks),
        peak_list_ms = ms(sums.longest) * frames,
        read_errors = sums.read_errors,
        repeated_lists = sums.repeated_lists,
        "shader GPU profile timed work"
    );
    let mut passes: Vec<_> = sums.passes.into_iter().collect();
    passes.sort_unstable_by_key(|(_, t)| std::cmp::Reverse(t.ticks));
    let mut shaders: HashMap<&Shader, Time> = HashMap::new();
    let mut kinds: HashMap<&str, Time> = HashMap::new();
    for (pass, time) in &passes {
        let kind = kinds.entry(pass.kind).or_default();
        kind.ticks += time.ticks;
        kind.calls += time.calls;
        if let Some(p) = &pass.pipeline {
            for shader in p
                .shaders
                .iter()
                .filter(|s| matches!(s.stage, "mesh" | "pixel" | "compute"))
            {
                let total = shaders.entry(shader).or_default();
                total.ticks += time.ticks;
                total.calls += time.calls;
            }
        }
    }
    let mut kinds: Vec<_> = kinds.into_iter().collect();
    kinds.sort_unstable_by_key(|(_, t)| std::cmp::Reverse(t.ticks));
    for (kind, time) in kinds {
        tracing::info!(
            kind,
            ms_per_frame = ms(time.ticks),
            calls_per_frame = time.calls as f64 / frames,
            "shader GPU profile work by kind"
        );
    }
    for (i, (pass, time)) in passes.iter().take(15).enumerate() {
        let pipeline = pass.pipeline.as_ref().map_or("", |p| p.name.as_str());
        let hashes = pass.pipeline.as_ref().map(|p| {
            p.shaders
                .iter()
                .map(|s| format!("{} {}", s.stage, s.hash))
                .collect::<Vec<_>>()
                .join(", ")
        });
        tracing::info!(rank = i + 1, kind = pass.kind, pipeline, shaders = hashes.as_deref().unwrap_or(""),
            viewport = ?pass.targets.extent, color_targets = pass.targets.colors, depth = pass.targets.depth,
            ms_per_frame = ms(time.ticks), calls_per_frame = time.calls as f64 / frames, "shader GPU profile pass");
    }
    let mut shaders: Vec<_> = shaders.into_iter().collect();
    shaders.sort_unstable_by_key(|(_, t)| std::cmp::Reverse(t.ticks));
    for (i, (shader, time)) in shaders.into_iter().take(15).enumerate() {
        tracing::info!(
            rank = i + 1,
            stage = shader.stage,
            hash = shader.hash,
            pass_ms_per_frame = ms(time.ticks),
            calls_per_frame = time.calls as f64 / frames,
            "shader GPU profile hash (inclusive pass time)"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shader_profile_reads_completed_lists_and_resets_their_intervals() {
        let Some(host) = super::super::host() else {
            eprintln!("no host D3D12 device; timestamp test skipped");
            return;
        };
        let list = host.new_list().unwrap();
        if !enabled() {
            assert!(list.shader_profile.is_none());
            return;
        }

        const COPY: &str = "shader profile test copy";
        let (source, _) = host.upload_buffer(4096).unwrap();
        let dest = host.read_back_buffer(8192).unwrap();
        for at in [0, 4096] {
            list.profile_command(COPY);
            // SAFETY: an open list and live buffers in the appropriate states.
            unsafe { list.list.CopyBufferRegion(&dest, at, &source, 0, 4096) };
        }
        list.close();
        host.execute(&[&list]);
        host.execute(&[&list]);
        list.reset();
        list.close();
        host.execute(&[&list]);

        let totals = TOTALS.lock().unwrap_or_else(|e| e.into_inner());
        let time = &totals.as_ref().unwrap().passes[&Pass {
            kind: COPY,
            pipeline: None,
            targets: Targets::default(),
        }];
        assert_eq!(time.calls, 4);
        assert!(time.ticks > 0);
    }
}
