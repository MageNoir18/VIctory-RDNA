//! A host list's D3D12 list, with barrier calls joined
//! (`VICTORY_JOIN_BARRIERS=1`; off by default; A/B-able with
//! `VICTORY_AB=<s>,VICTORY_JOIN_BARRIERS`).
//!
//! The state changes the host asks for (`crate::list::ensure_state`, the
//! aliasing before a texture's first upload) and the title's own barriers
//! wait here instead of going to the list at once; they go, in the order
//! they were asked for, in one call, at the next use of the list for
//! anything else. Every use goes through [`Rec`]'s `Deref`, so nothing is
//! recorded before a barrier asked for earlier. In a replay of capture
//! replay5 joining the calls that had no work between them saved 2.4 ms of
//! 79.5 (2,490 calls joined, 1,619 of them a texture's state change after
//! its upload followed by the next texture's aliasing).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use crate::list::enhanced;
use super::async_compute::ComputeList;

/// Whether barriers are held now (`VICTORY_JOIN_BARRIERS=1`, or its phase
/// of `VICTORY_AB`).
pub(crate) fn on() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_JOIN_BARRIERS") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_JOIN_BARRIERS").is_some_and(|v| v == "1"))
}

/// Barriers held. Their resources are borrowed: the list's states hold the
/// textures (`HostList::transition`), and the title's barriers name what
/// the title keeps alive until the list has run.
struct Held(Vec<D3D12_RESOURCE_BARRIER>);

// SAFETY: borrowed interface pointers of free-threaded objects.
unsafe impl Send for Held {}

/// Since the last frame-rate line: barrier calls asked for while held, and
/// calls made of them.
pub(crate) static STATS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

pub(crate) struct Rec {
    list: ID3D12GraphicsCommandList,
    enhanced: Option<enhanced::CommandList>,
    any: AtomicBool,
    held: Mutex<Held>,
    candidate: AtomicBool,
    compute: Mutex<ComputeRecording>,
    fallback: Mutex<Option<String>>,
}

#[derive(Default)]
struct ComputeRecording {
    host: Option<ComputeList>,
    dispatches: u64,
    closed: bool,
}

// Keep unwrapped D3D12 calls on DIRECT through Deref. These operations have
// identical arguments and semantics on both engines.
macro_rules! mirror {
    ($($name:ident($($arg:ident: $ty:ty),*);)*) => {$(
        #[allow(non_snake_case)]
        pub(crate) unsafe fn $name(&self, $($arg: $ty),*) {
            // SAFETY: the caller meets the D3D12 recording preconditions.
            unsafe { self.direct().$name($($arg),*) };
            self.record_compute(false, |list| unsafe { list.$name($($arg),*) });
        }
    )*};
}

impl Rec {
    pub(crate) fn new(list: ID3D12GraphicsCommandList, enhanced: bool) -> Self {
        let enhanced = if enhanced {
            let interface = enhanced::CommandList::new(&list);
            if interface.is_none() {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| tracing::warn!("host list has no ID3D12GraphicsCommandList7"));
            }
            interface
        } else {
            None
        };
        Self {
            list, enhanced, any: AtomicBool::new(false), held: Mutex::new(Held(Vec::new())),
            candidate: AtomicBool::new(false), compute: Mutex::default(), fallback: Mutex::default(),
        }
    }

    pub(crate) fn set_title_kind(&self, kind: u32) {
        self.candidate.store(
            kind == D3D12_COMMAND_LIST_TYPE_COMPUTE.0 as u32
                && super::made_host().is_some_and(|host| host.compute.is_some()),
            Relaxed,
        );
    }

    pub(crate) fn compute_candidate(&self) -> bool {
        self.candidate.load(Relaxed)
    }

    pub(crate) fn direct_only(&self, reason: impl FnOnce() -> String) {
        if self.candidate.load(Relaxed) && self.candidate.swap(false, Relaxed) {
            *self.fallback.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason());
        }
    }

    pub(crate) fn direct(&self) -> &ID3D12GraphicsCommandList {
        if self.any.load(Relaxed) {
            self.flush();
        }
        &self.list
    }

    fn record_compute(&self, dispatch: bool, record: impl FnOnce(&ID3D12GraphicsCommandList)) {
        if !self.candidate.load(Relaxed) {
            return;
        }
        let mut recording = self.compute.lock().unwrap_or_else(|e| e.into_inner());
        if recording.host.is_none() {
            let Some(host) = super::made_host() else { return };
            let Some(compute) = &host.compute else { return };
            match compute.acquire(&host.device) {
                Ok(list) => recording.host = Some(list),
                Err(error) => {
                    self.direct_only(|| format!("compute allocator or list acquisition: {error}"));
                    tracing::warn!(%error, "could not acquire a host compute list");
                    return;
                }
            }
        }
        if let Some(list) = &recording.host {
            record(&list.list);
            recording.dispatches += u64::from(dispatch);
        }
    }

    /// Records a copy sequence whose barriers use only copy states and COMMON.
    pub(super) fn record_copy(&self, record: &dyn Fn(&ID3D12GraphicsCommandList)) {
        record(self.direct());
        self.record_compute(false, record);
    }

    pub(super) fn compute_list(&self) -> Result<(ID3D12CommandList, u64), String> {
        if !self.candidate.load(Relaxed) {
            return Err(self.fallback.lock().unwrap_or_else(|e| e.into_inner()).clone()
                .unwrap_or_else(|| "recording did not request a COMPUTE list".into()));
        }
        let recording = self.compute.lock().unwrap_or_else(|e| e.into_inner());
        if recording.host.is_none() {
            return Err("empty COMPUTE recording".into());
        }
        if !recording.closed {
            return Err("COMPUTE recording is still open".into());
        }
        let list = recording.host.as_ref().and_then(ComputeList::command_list)
            .ok_or_else(|| "COMPUTE command-list interface unavailable".to_owned())?;
        Ok((list, recording.dispatches))
    }

    pub(super) unsafe fn close(&self) -> windows::core::Result<()> {
        // SAFETY: the owning list is open, and the recording holds its allocator.
        unsafe { self.direct().Close()? };
        let mut recording = self.compute.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(list) = &recording.host {
            match unsafe { list.list.Close() } {
                Ok(()) => recording.closed = true,
                Err(error) => {
                    self.direct_only(|| format!("COMPUTE Close: {error}"));
                    tracing::warn!(%error, "host compute list did not close. Using the direct recording");
                    recording.host = None;
                }
            }
        }
        Ok(())
    }

    pub(super) fn reset_compute(&self) {
        self.candidate.store(false, Relaxed);
        *self.fallback.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let recording = std::mem::take(&mut *self.compute.lock().unwrap_or_else(|e| e.into_inner()));
        if recording.closed
            && let Some(list) = recording.host
            && let Some(compute) = super::made_host().and_then(|host| host.compute.as_ref())
        {
            compute.recycle(list);
        }
    }

    mirror! {
        CopyBufferRegion(dst: &ID3D12Resource, dst_offset: u64, src: &ID3D12Resource, src_offset: u64, bytes: u64);
        CopyResource(dst: &ID3D12Resource, src: &ID3D12Resource);
        SetDescriptorHeaps(heaps: &[Option<ID3D12DescriptorHeap>]);
        SetComputeRootSignature(root: &ID3D12RootSignature);
        SetComputeRootDescriptorTable(param: u32, handle: D3D12_GPU_DESCRIPTOR_HANDLE);
        SetComputeRoot32BitConstant(param: u32, value: u32, offset: u32);
        SetComputeRoot32BitConstants(param: u32, count: u32, values: *const std::ffi::c_void, offset: u32);
        SetComputeRootConstantBufferView(param: u32, address: u64);
        SetComputeRootShaderResourceView(param: u32, address: u64);
        SetComputeRootUnorderedAccessView(param: u32, address: u64);
        SetMarker(metadata: u32, data: Option<*const std::ffi::c_void>, bytes: u32);
    }

    #[allow(non_snake_case)]
    pub(crate) unsafe fn CopyTextureRegion(
        &self, dst: *const D3D12_TEXTURE_COPY_LOCATION, x: u32, y: u32, z: u32,
        src: *const D3D12_TEXTURE_COPY_LOCATION, region: Option<*const D3D12_BOX>,
    ) {
        // Texture copies use the same locations and copy states on both engines.
        unsafe { self.direct().CopyTextureRegion(dst, x, y, z, src, region) };
        self.record_compute(false, |list| unsafe { list.CopyTextureRegion(dst, x, y, z, src, region) });
    }

    pub(crate) unsafe fn set_compute_pipeline(&self, pipeline: &ID3D12PipelineState) {
        // SAFETY: an open recording, and a known compute PSO.
        unsafe { self.direct().SetPipelineState(pipeline) };
        self.record_compute(false, |list| unsafe { list.SetPipelineState(pipeline) });
    }

    #[allow(non_snake_case)]
    pub(crate) unsafe fn Dispatch(&self, x: u32, y: u32, z: u32) {
        // SAFETY: the caller has bound the compute PSO and its inputs.
        unsafe { self.direct().Dispatch(x, y, z) };
        self.record_compute(true, |list| unsafe { list.Dispatch(x, y, z) });
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) unsafe fn execute_compute_indirect(
        &self, signature: &ID3D12CommandSignature, max: u32, args: &ID3D12Resource,
        offset: u64, count: Option<&ID3D12Resource>, count_offset: u64,
    ) {
        // SAFETY: the caller has validated the compute-only signature and buffers.
        unsafe { self.direct().ExecuteIndirect(signature, max, args, offset, count, count_offset) };
        self.record_compute(true, |list| unsafe {
            list.ExecuteIndirect(signature, max, args, offset, count, count_offset);
        });
    }

    pub(crate) fn record_enhanced(
        &self,
        entries: impl FnOnce(&mut dyn FnMut(enhanced::Descriptor)),
    ) -> bool {
        let Some(enhanced) = self.enhanced() else { return false };
        if !self.candidate.load(Relaxed) {
            enhanced.record(entries);
            return true;
        }
        let mut entries = Some(entries);
        self.record_compute(false, |list| {
            if let Ok(mirror) = list.cast() {
                if let Err(reason) = enhanced.record_with_compute(entries.take().unwrap(), Some(&mirror)) {
                    self.direct_only(|| reason);
                }
            } else {
                self.direct_only(|| "COMPUTE list has no enhanced barrier interface".into());
            }
        });
        if let Some(entries) = entries {
            enhanced.record(entries);
        }
        true
    }

    pub(crate) fn enhanced(&self) -> Option<&enhanced::CommandList> {
        let enhanced = self.enhanced.as_ref()?;
        // The native call must follow any queued legacy transitions.
        if self.any.load(Relaxed) {
            self.flush();
        }
        Some(enhanced)
    }

    pub(super) fn reset_enhanced(&self) {
        if let Some(enhanced) = &self.enhanced {
            enhanced.reset();
        }
    }

    pub(super) fn recorded_enhanced(&self) -> bool {
        self.enhanced.as_ref().is_some_and(enhanced::CommandList::emitted)
    }

    /// Records `barriers` now, or holds them for the next use of the list.
    ///
    /// # Safety
    /// As `ResourceBarrier`'s: an open list, live resources.
    pub(crate) unsafe fn barriers(&self, barriers: &[D3D12_RESOURCE_BARRIER]) {
        if barriers.is_empty() {
            return;
        }
        if !on() {
            // (What was held while it was on goes first.)
            if self.any.load(Relaxed) {
                self.flush();
            }
            // SAFETY: the caller's.
            unsafe { self.ResourceBarrier(barriers) };
            return;
        }
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        // A resource whose state changes again: what is held goes first, so
        // that no call holds two changes of one resource.
        if barriers.iter().filter_map(named).any(|r| held.0.iter().filter_map(named).any(|h| h == r)) {
            // SAFETY: as in `flush`.
            unsafe { self.emit_legacy(&held.0) };
            held.0.clear();
            STATS[1].fetch_add(1, Relaxed);
        }
        // SAFETY: a plain copy of the descriptions; nothing is released
        // through them (their pointers are borrowed, `ManuallyDrop`).
        held.0.extend(barriers.iter().map(|b| unsafe { std::ptr::read(b) }));
        STATS[0].fetch_add(1, Relaxed);
        self.any.store(true, Relaxed);
    }

    /// What is held goes to the list, in one call.
    fn flush(&self) {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        self.any.store(false, Relaxed);
        if held.0.is_empty() {
            return;
        }
        // SAFETY: the barriers were asked for on this open list, in order;
        // their resources are alive (`Held`).
        unsafe { self.emit_legacy(&held.0) };
        held.0.clear();
        STATS[1].fetch_add(1, Relaxed);
    }

    #[allow(non_snake_case)]
    pub(crate) unsafe fn ResourceBarrier(&self, barriers: &[D3D12_RESOURCE_BARRIER]) {
        self.direct();
        // SAFETY: the caller supplies valid descriptions and live resources.
        unsafe { self.emit_legacy(barriers) };
    }

    unsafe fn emit_legacy(&self, barriers: &[D3D12_RESOURCE_BARRIER]) {
        // SAFETY: an open list and valid legacy barriers.
        unsafe { self.list.ResourceBarrier(barriers) };
        if !self.candidate.load(Relaxed) {
            return;
        }
        for barrier in barriers {
            if barrier.Flags != D3D12_RESOURCE_BARRIER_FLAG_NONE {
                self.direct_only(|| format!("split legacy barrier flags {:#x}", barrier.Flags.0));
                return;
            }
            match barrier.Type {
                D3D12_RESOURCE_BARRIER_TYPE_UAV | D3D12_RESOURCE_BARRIER_TYPE_ALIASING => {}
                D3D12_RESOURCE_BARRIER_TYPE_TRANSITION => {
                    // SAFETY: Type selects the active member.
                    let t = unsafe { &barrier.Anonymous.Transition };
                    if !compute_states(t.StateBefore | t.StateAfter) {
                        self.direct_only(|| format!("legacy transition {:#x} -> {:#x}", t.StateBefore.0, t.StateAfter.0));
                        return;
                    }
                }
                _ => {
                    self.direct_only(|| format!("legacy barrier type {}", barrier.Type.0));
                    return;
                }
            }
        }
        self.record_compute(false, |list| unsafe { list.ResourceBarrier(barriers) });
    }
}

pub(super) fn compute_states(states: D3D12_RESOURCE_STATES) -> bool {
    (D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER
        | D3D12_RESOURCE_STATE_UNORDERED_ACCESS
        | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
        | D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
        | D3D12_RESOURCE_STATE_COPY_DEST
        | D3D12_RESOURCE_STATE_COPY_SOURCE
        | D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE
        | D3D12_RESOURCE_STATE_PREDICATION).contains(states)
}

/// The resource a state change or aliasing names (its interface pointer).
fn named(b: &D3D12_RESOURCE_BARRIER) -> Option<usize> {
    // SAFETY: the union's member is the one `Type` says; a pointer read.
    unsafe {
        let p: Option<&ID3D12Resource> = match b.Type {
            D3D12_RESOURCE_BARRIER_TYPE_TRANSITION => b.Anonymous.Transition.pResource.as_ref(),
            D3D12_RESOURCE_BARRIER_TYPE_ALIASING => b.Anonymous.Aliasing.pResourceAfter.as_ref(),
            _ => None,
        };
        p.map(|r| windows::core::Interface::as_raw(r) as usize)
    }
}

impl std::ops::Deref for Rec {
    type Target = ID3D12GraphicsCommandList;

    /// The list, with what is held recorded first.
    #[track_caller]
    fn deref(&self) -> &ID3D12GraphicsCommandList {
        let caller = std::panic::Location::caller();
        self.direct_only(|| format!("native DIRECT command at {caller}"));
        self.direct()
    }
}

/// For the frame-rate line.
pub(crate) fn line(frames: f64) {
    let [asked, made] = [0, 1].map(|i| STATS[i].swap(0, Relaxed) as f64 / frames);
    if asked > 0.0 {
        tracing::info!(
            "barrier calls per frame (VICTORY_JOIN_BARRIERS): {asked:.0} asked for, {made:.0} made of them"
        );
    }
}
