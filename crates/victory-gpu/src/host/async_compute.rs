//! Host engines and pooled compute recordings for title compute queues.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{Interface, Result};

pub(crate) fn requested() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_ASYNC_COMPUTE"))
}

/// Whether every submission waits for all the other engine was given
/// (`VICTORY_ASYNC_COMPUTE_WAITS=all`, as before). Otherwise only what can
/// depend on the other engine waits for it ([`Kind`]): the title's own work
/// on its own fences and queues, and our work (uploads into host copies,
/// steps done on the card, compares, maintenance) both ways.
///
/// With every submission waiting for the other engine, the two never ran
/// side by side: run t32 had 28.5 such waits a frame, the card 32 % busy.
pub(crate) fn waits_all() -> bool {
    static ALL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ALL.get_or_init(|| std::env::var_os("VICTORY_ASYNC_COMPUTE_WAITS").is_some_and(|v| v == "all"))
}

/// What a run of lists sent to one engine is, for what it waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// The title's: ordered after its own queue's earlier work and after
    /// what its fences wait for, and after our work on the other engine
    /// that it may read (uploads into host copies).
    Title,
    /// Ours (uploads, steps on the card, compares, maintenance): after all
    /// the other engine was given, which may read or write what it writes.
    Ours,
    /// Timing and span markers: nothing more than their submission's order.
    Marker,
}

pub(super) struct ComputeList {
    pub(super) list: ID3D12GraphicsCommandList,
    allocator: ID3D12CommandAllocator,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Point {
    engine: Engine,
    value: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Engine {
    Direct,
    Compute,
}

#[derive(Default)]
struct Order {
    submitted: [u64; 2],
    waited: [u64; 2],
    /// The last of our own work ([`Kind::Ours`]) given to each engine.
    ours: [u64; 2],
    titles: HashMap<usize, Point>,
    waits: HashMap<usize, [u64; 2]>,
}

pub(super) struct Compute {
    queue: ID3D12CommandQueue,
    // The retirement fence advances in submission order even when the two
    // execution queues finish out of order. This queue only waits and signals.
    completion: ID3D12CommandQueue,
    fences: [ID3D12Fence; 2],
    order: Mutex<Order>,
    pool: Mutex<Vec<ComputeList>>,
}

impl Compute {
    pub(super) fn new(device: &ID3D12Device) -> Result<Self> {
        // SAFETY: ordinary queue and fence creation on the same device.
        unsafe {
            let queue = |kind| device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: kind,
                ..Default::default()
            });
            let fence = || device.CreateFence(0, D3D12_FENCE_FLAG_NONE);
            Ok(Self {
                queue: queue(D3D12_COMMAND_LIST_TYPE_COMPUTE)?,
                completion: queue(D3D12_COMMAND_LIST_TYPE_COPY)?,
                fences: [fence()?, fence()?],
                order: Mutex::default(),
                pool: Mutex::default(),
            })
        }
    }

    pub(super) fn acquire(&self, device: &ID3D12Device) -> Result<ComputeList> {
        let idle = self.pool.lock().unwrap_or_else(|e| e.into_inner()).pop();
        // SAFETY: an idle pair has closed and retired, or is newly created.
        unsafe {
            if let Some(idle) = idle {
                idle.allocator.Reset()?;
                idle.list.Reset(&idle.allocator, None)?;
                return Ok(idle);
            }
            let kind = D3D12_COMMAND_LIST_TYPE_COMPUTE;
            let allocator = device.CreateCommandAllocator(kind)?;
            let list = device.CreateCommandList(0, kind, &allocator, None)?;
            Ok(ComputeList { list, allocator })
        }
    }

    pub(super) fn recycle(&self, list: ComputeList) {
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if pool.len() < 128 {
            pool.push(list);
        }
    }

    pub(super) fn title_point(&self, title: usize) -> Option<Point> {
        self.order.lock().unwrap_or_else(|e| e.into_inner()).titles.get(&title).copied()
    }

    pub(super) fn title_wait(&self, title: usize, point: Point) {
        let mut order = self.order.lock().unwrap_or_else(|e| e.into_inner());
        let value = &mut order.waits.entry(title).or_default()[point.engine as usize];
        *value = (*value).max(point.value);
    }

    fn wait(
        &self,
        target: &ID3D12CommandQueue,
        engine: Engine,
        source: Point,
        order: &mut Order,
    ) -> Result<()> {
        let waited = &mut order.waited[engine as usize];
        if engine != source.engine && source.value > *waited {
            // SAFETY: the source signal was enqueued before the point was
            // published. In particular this cannot wait on a future signal
            // queued behind this wait on the same physical engine.
            unsafe { target.Wait(&self.fences[source.engine as usize], source.value)? };
            *waited = source.value;
            STATS[3].fetch_add(1, Relaxed);
        }
        Ok(())
    }

    pub(super) fn copy_readback(
        &self, direct: &ID3D12CommandQueue, copy: &ID3D12CommandQueue,
        lists: &[Option<ID3D12CommandList>], fence: &ID3D12Fence, value: u64,
    ) -> Result<()> {
        let order = self.order.lock().unwrap_or_else(|e| e.into_inner());
        // All producers have already queued their signals. Hold the submission
        // lock until both execution queues are behind the copy so that a later
        // GPU write cannot race the readback.
        unsafe {
            for (source, &point) in self.fences.iter().zip(&order.submitted) {
                if point != 0 {
                    copy.Wait(source, point)?;
                    STATS[3].fetch_add(1, Relaxed);
                }
            }
            copy.ExecuteCommandLists(lists);
            copy.Signal(fence, value)?;
            direct.Wait(fence, value)?;
            self.queue.Wait(fence, value)?;
        }
        Ok(())
    }

    pub(super) fn direct_operation(
        &self, direct: &ID3D12CommandQueue, operation: impl FnOnce(),
    ) -> Result<()> {
        let mut order = self.order.lock().unwrap_or_else(|e| e.into_inner());
        let compute = Point {
            engine: Engine::Compute, value: order.submitted[Engine::Compute as usize],
        };
        self.wait(direct, Engine::Direct, compute, &mut order)?;
        operation();
        let point = self.signal(direct, Engine::Direct, &mut order)?;
        order.ours[Engine::Direct as usize] = point.value;
        Ok(())
    }

    pub(super) fn send(
        &self,
        direct: &ID3D12CommandQueue,
        engine: Engine,
        title: usize,
        before: Option<Point>,
        kind: Kind,
        lists: &[Option<ID3D12CommandList>],
    ) -> Result<Point> {
        let mut order = self.order.lock().unwrap_or_else(|e| e.into_inner());
        let target = match engine {
            Engine::Direct => direct,
            Engine::Compute => &self.queue,
        };
        let source = match engine {
            Engine::Direct => Engine::Compute,
            Engine::Compute => Engine::Direct,
        };
        if waits_all() {
            if kind != Kind::Marker {
                // Dynamically indexed descriptors can name resources omitted by
                // the title's per-list tracking. Preserve their submission order
                // across engines, including translator-owned copies and barriers.
                let point = Point { engine: source, value: order.submitted[source as usize] };
                self.wait(target, engine, point, &mut order)?;
            }
        } else if kind == Kind::Ours {
            // Our uploads and copies write host copies the other engine may
            // still be reading or writing.
            let point = Point { engine: source, value: order.submitted[source as usize] };
            self.wait(target, engine, point, &mut order)?;
        } else if kind == Kind::Title && order.ours[source as usize] != 0 {
            // What our work on the other engine uploaded may be read here.
            let point = Point { engine: source, value: order.ours[source as usize] };
            self.wait(target, engine, point, &mut order)?;
        }
        if let Some(point) = before.or_else(|| order.titles.get(&title).copied()) {
            self.wait(target, engine, point, &mut order)?;
        }
        if let Some(waits) = order.waits.remove(&title) {
            self.wait(target, engine, Point { engine: source, value: waits[source as usize] }, &mut order)?;
        }
        // SAFETY: all lists are closed and have the target queue's type.
        unsafe { target.ExecuteCommandLists(lists) };
        let point = self.signal(target, engine, &mut order)?;
        if kind == Kind::Ours {
            order.ours[engine as usize] = point.value;
        }
        if title != 0 {
            order.titles.insert(title, point);
            if order.titles.len() > 256 {
                // SAFETY: plain queries on the two execution timelines.
                let done = self.fences.each_ref().map(|fence| unsafe { fence.GetCompletedValue() });
                order.titles.retain(|_, point| point.value > done[point.engine as usize]);
            }
        }
        Ok(point)
    }

    fn signal(&self, target: &ID3D12CommandQueue, engine: Engine, order: &mut Order) -> Result<Point> {
        let slot = engine as usize;
        let value = order.submitted[slot] + 1;
        // SAFETY: the fence is the producer's and the order lock pairs the
        // signal with the operations that precede it on that queue.
        unsafe { target.Signal(&self.fences[slot], value)? };
        order.submitted[slot] = value;
        Ok(Point { engine, value })
    }

    pub(super) fn retire(&self, point: Point, fence: &ID3D12Fence, value: u64) -> Result<()> {
        // SAFETY: this completion point was already submitted. Keeping
        // the wait off the execution queues allows unrelated work to overlap.
        unsafe {
            self.completion.Wait(&self.fences[point.engine as usize], point.value)?;
            self.completion.Signal(fence, value)
        }
    }

    pub(super) fn retire_empty(&self, fence: &ID3D12Fence, value: u64) -> Result<()> {
        // SAFETY: retirement values are issued in submission order.
        unsafe { self.completion.Signal(fence, value) }
    }
}

impl ComputeList {
    pub(super) fn command_list(&self) -> Option<ID3D12CommandList> {
        self.list.cast().ok()
    }
}

static STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static FALLBACKS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

pub(super) fn fallback(reason: String) {
    let mut counts = FALLBACKS.lock().unwrap_or_else(|e| e.into_inner());
    *counts.get_or_insert_with(HashMap::new).entry(reason).or_default() += 1;
}

pub(super) fn count(lists: u64, dispatches: u64, fallbacks: u64) {
    for (counter, value) in STATS.iter().zip([lists, dispatches, fallbacks]) {
        counter.fetch_add(value, Relaxed);
    }
}

pub(super) fn line(frames: f64) {
    let [compute_queue_lists, compute_queue_dispatches, direct_fallback_lists, cross_queue_waits] =
        STATS.each_ref().map(|counter| counter.swap(0, Relaxed) as f64 / frames);
    tracing::info!(
        compute_queue_lists, compute_queue_dispatches, direct_fallback_lists, cross_queue_waits,
        "title async compute per frame"
    );
    let counts = FALLBACKS.lock().unwrap_or_else(|e| e.into_inner()).take();
    let mut counts: Vec<_> = counts.into_iter().flatten().collect();
    counts.sort_unstable();
    for (reason, lists) in counts {
        tracing::info!(%reason, lists_per_frame = lists as f64 / frames, "title compute list used DIRECT");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32_UINT, DXGI_SAMPLE_DESC};
    use windows::core::s;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    #[test]
    fn hardware_async_compute_validation() {
        const CHILD: &str = "VICTORY_ASYNC_VALIDATION_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "host::async_compute::tests::hardware_async_compute_validation", "--nocapture"])
                .env(CHILD, "1")
                .env("VICTORY_ASYNC_COMPUTE", "1")
                .env("VICTORY_D3D12_DEBUG", "1")
                .env("VICTORY_D3D12_GBV", "1")
                .env("VICTORY_ENHANCED_BARRIERS", "1")
                .output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}\n{stderr}");
            eprint!("{stderr}");
            return;
        }
        let Some(host) = super::super::host().filter(|host| host.messages.is_some()) else {
            eprintln!("Skipping native async validation: D3D12 debug layer or device unavailable");
            return;
        };
        let compute = host.compute.as_ref().expect("host compute queue");
        let (upload, mapped) = host.upload_buffer(256).unwrap();
        let data = host.uav_buffer(256).unwrap();
        let readback = host.read_back_buffer(4).unwrap();
        let source = r#"
            RWByteAddressBuffer value : register(u0);
            [RootSignature("UAV(u0)")]
            [numthreads(1, 1, 1)]
            void main() { uint old; value.InterlockedAdd(0, 1, old); }
        "#;
        let shader = super::super::compile(source, s!("main"), s!("cs_5_1")).unwrap();
        // SAFETY: the test owns all lists and resources until their fence
        // completes. The upload and indirect arguments fit their buffers.
        unsafe {
            mapped.cast::<[u32; 4]>().write([41, 1, 1, 1]);
            let mut texture: Option<ID3D12Resource> = None;
            host.device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: 1,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_R32_UINT,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_RENDER_TARGET, None, &mut texture,
            ).unwrap();
            let texture = texture.unwrap();
            let texel = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&texture),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let linear = |resource: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(resource),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT_R32_UINT, Width: 1, Height: 1, Depth: 1, RowPitch: 256,
                        },
                    },
                },
            };
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &shader).unwrap();
            let pipeline: ID3D12PipelineState = host.device.CreateComputePipelineState(
                &D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: shader.as_ptr().cast(),
                        BytecodeLength: shader.len(),
                    },
                    ..Default::default()
                }
            ).unwrap();
            let arg = D3D12_INDIRECT_ARGUMENT_DESC {
                Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, ..Default::default()
            };
            let desc = D3D12_COMMAND_SIGNATURE_DESC {
                ByteStride: 12, NumArgumentDescs: 1, pArgumentDescs: &arg, NodeMask: 0,
            };
            let mut signature: Option<ID3D12CommandSignature> = None;
            host.device.CreateCommandSignature(&desc, None::<&ID3D12RootSignature>, &mut signature).unwrap();
            let signature = signature.unwrap();

            let producer = host.new_list().unwrap();
            let transition = super::super::transition;
            let (src, dst) = (D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST);
            producer.list.ResourceBarrier(&[transition(&texture, D3D12_RESOURCE_STATE_RENDER_TARGET, dst)]);
            producer.list.CopyTextureRegion(&texel, 0, 0, 0, &linear(&upload), None);
            producer.list.ResourceBarrier(&[transition(&texture, dst, src)]);
            producer.close();
            let producer_lists = [producer.list.direct().cast().ok()];
            compute.send(&host.queue, Engine::Direct, 0, None, Kind::Ours, &producer_lists).unwrap();

            let work = host.new_list().unwrap();
            work.list.set_title_kind(2);
            work.budget().expect("the indirect budget stays COMPUTE-eligible");
            let common = D3D12_RESOURCE_STATE_COMMON;
            let uav = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
            work.list.ResourceBarrier(&[transition(&data, common, dst)]);
            work.list.CopyTextureRegion(&linear(&data), 0, 0, 0, &texel, None);
            work.list.ResourceBarrier(&[transition(&texture, src, common), transition(&data, dst, uav)]);
            work.list.SetComputeRootSignature(&root);
            work.list.set_compute_pipeline(&pipeline);
            work.list.SetComputeRootUnorderedAccessView(0, data.GetGPUVirtualAddress());
            work.list.Dispatch(1, 1, 1);
            if !work.list.record_enhanced(|emit| {
                emit(crate::list::enhanced::Descriptor::compute_uav_test_barrier());
            }) {
                work.list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                    ..Default::default()
                }]);
            }
            work.list.execute_compute_indirect(&signature, 1, &upload, 4, None, 0);
            work.list.ResourceBarrier(&[transition(&data, uav, common)]);
            work.close();
            let (native, dispatches) = work.list.compute_list().expect("compute recording");
            assert_eq!(native.GetType(), D3D12_COMMAND_LIST_TYPE_COMPUTE);
            assert_eq!(dispatches, 2);
            compute.send(&host.queue, Engine::Compute, 3, None, Kind::Title, &[Some(native)]).unwrap();

            let fallback = host.new_list().unwrap();
            fallback.list.set_title_kind(2);
            fallback.list.RSSetViewports(&[]);
            fallback.list.CopyBufferRegion(&readback, 0, &data, 0, 4);
            fallback.close();
            assert!(fallback.list.compute_list().unwrap_err().contains("async_compute.rs"));
            let list: ID3D12CommandList = fallback.list.direct().cast().unwrap();
            assert_eq!(list.GetType(), D3D12_COMMAND_LIST_TYPE_DIRECT);
            let point = compute.send(&host.queue, Engine::Direct, 2, None, Kind::Ours, &[Some(list)]).unwrap();
            compute.retire(point, &host.fence, 1).unwrap();
            host.fence.SetEventOnCompletion(1, host.event).unwrap();
            assert_eq!(WaitForSingleObject(host.event.0, 10_000), WAIT_OBJECT_0);
            let mut result = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut result)).unwrap();
            assert_eq!(result.cast::<u32>().read(), 43);
            readback.Unmap(0, None);
            host.device.GetDeviceRemovedReason().unwrap();
            assert_eq!(host.log_messages(), None);
            assert_eq!(STATS[3].load(Relaxed), 2);

            work.reset();
            work.list.set_title_kind(2);
            work.list.CopyBufferRegion(&data, 0, &upload, 0, 4);
            work.close();
            let (native, _) = work.list.compute_list().expect("the compute pair can be reused");
            let gate: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            compute.queue.Wait(&gate, 1).unwrap();
            let pending = compute.send(&host.queue, Engine::Compute, 3, None, Kind::Title, &[Some(native)]).unwrap();
            let empty = host.new_list().unwrap();
            empty.close();
            let independently = compute.send(
                &host.queue, Engine::Direct, 4, None, Kind::Title, &[empty.list.direct().cast().ok()],
            ).unwrap();
            let direct_fence = &compute.fences[Engine::Direct as usize];
            direct_fence.SetEventOnCompletion(independently.value, host.event).unwrap();
            let direct_result = WaitForSingleObject(host.event.0, 10_000);
            let compute_done = compute.fences[Engine::Compute as usize].GetCompletedValue();
            gate.Signal(1).unwrap();
            compute.retire(pending, &host.fence, 2).unwrap();
            host.fence.SetEventOnCompletion(2, host.event).unwrap();
            assert_eq!(WaitForSingleObject(host.event.0, 10_000), WAIT_OBJECT_0);
            assert_eq!(direct_result, WAIT_OBJECT_0, "independent Direct work must pass blocked Compute work");
            assert!(compute_done < pending.value);
            assert_eq!(host.log_messages(), None);
        }
        let adapter = host.adapter.as_ref().and_then(|adapter| unsafe { adapter.GetDesc() }.ok())
            .map(|desc| String::from_utf16_lossy(&desc.Description).trim_end_matches('\0').to_owned())
            .unwrap_or_else(|| "the host adapter".into());
        eprintln!("Async compute execution, fences, fallback and readback passed on {adapter} with the D3D12 debug layer");
    }
}
