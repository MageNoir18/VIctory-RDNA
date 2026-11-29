//! Xbox Barrier groups on host direct command lists.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::{BarrierGroup, BufferBarrier, GlobalBarrier, TextureBarrier};
use crate::shadow::{BarrierTarget, Shadow};

pub(crate) fn requested() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_ENHANCED_BARRIERS").is_some_and(|v| v == "1"))
}

pub(crate) fn supported(device: &ID3D12Device) -> bool {
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
    // SAFETY: the feature structure matches the supplied size.
    unsafe {
        device
            .CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS12,
                (&raw mut options).cast(),
                size_of_val(&options) as u32,
            )
            .is_ok()
            && options.EnhancedBarriersSupported.as_bool()
    }
}

pub(crate) fn available(device: &ID3D12Device) -> bool {
    // Verify the interface as well so the startup log reports the active path.
    supported(device)
        && (|| {
            // SAFETY: create and close an empty direct list with its allocator alive.
            unsafe {
                let allocator: ID3D12CommandAllocator =
                    device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                let list: ID3D12GraphicsCommandList = device.CreateCommandList(
                    0,
                    D3D12_COMMAND_LIST_TYPE_DIRECT,
                    &allocator,
                    None,
                )?;
                list.Close()?;
                list.cast::<ID3D12GraphicsCommandList7>()
            }
        })()
        .is_ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Kind {
    Global,
    Texture,
    Buffer,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Descriptor {
    pub(super) kind: Kind,
    pub(super) masks: GlobalBarrier,
    /// Guest byte range, resolved from the guest object while it is live.
    pub(super) address: u64,
    pub(super) len: u64,
}

impl Descriptor {
    const UNKNOWN: Self = Self::global(Kind::Unknown, GlobalBarrier::ALL_MEMORY);

    const fn global(kind: Kind, masks: GlobalBarrier) -> Self {
        Self {
            kind,
            masks,
            address: 0,
            len: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn compute_uav_test_barrier() -> Self {
        Self::global(Kind::Global, GlobalBarrier {
            sync_before: PIXEL | COMPUTE,
            sync_after: COMPUTE,
            access_before: UAV,
            access_after: UAV,
        })
    }

    pub(super) fn words(self) -> [u64; 5] {
        let pack = |lo, hi| u64::from(lo) | (u64::from(hi) << 32);
        [
            self.kind as u64,
            pack(self.masks.sync_before, self.masks.sync_after),
            pack(self.masks.access_before, self.masks.access_after),
            self.address,
            self.len,
        ]
    }

    pub(super) fn from_words(words: &[u64; 5]) -> Self {
        let &[kind, sync, access, address, len] = words;
        let kind = match kind {
            0 => Kind::Global,
            1 => Kind::Texture,
            2 => Kind::Buffer,
            _ => return Self::UNKNOWN,
        };
        Self {
            kind,
            masks: GlobalBarrier {
                sync_before: sync as u32,
                sync_after: (sync >> 32) as u32,
                access_before: access as u32,
                access_after: (access >> 32) as u32,
            },
            address,
            len,
        }
    }
}

impl BufferBarrier {
    fn guest_range(&self) -> Option<(u64, u64)> {
        if !crate::resource::is_resource(self.resource) {
            return None;
        }
        let (base, width) = crate::resource::buffer_bytes(self.resource)?;
        let address = (base as u64).checked_add(self.offset)?;
        let remaining = width.checked_sub(self.offset)?;
        let len = if self.size == u64::MAX {
            remaining
        } else {
            self.size
        };
        (len != 0 && len <= remaining).then_some((address, len))
    }
}

fn union_access(a: u32, b: u32) -> u32 {
    match (a, b) {
        // COMMON covers all accesses compatible with the resulting scope.
        (0, _) | (_, 0) => 0,
        (NO_ACCESS, _) => b,
        (_, NO_ACCESS) => a,
        _ => a | b,
    }
}

fn union(a: GlobalBarrier, b: GlobalBarrier) -> GlobalBarrier {
    GlobalBarrier {
        sync_before: a.sync_before | b.sync_before,
        sync_after: a.sync_after | b.sync_after,
        access_before: union_access(a.access_before, b.access_before),
        access_after: union_access(a.access_after, b.access_after),
    }
}

/// Visits the guest entries in order, widening each texture group to one
/// memory barrier. Host texture layout changes continue through legacy tracking.
///
/// # Safety
/// Non-null arrays contain the stated number of entries of the indicated type.
pub(super) unsafe fn visit(count: u32, groups: *const u8, mut emit: impl FnMut(Descriptor)) {
    if count == 0 {
        return;
    }
    if groups.is_null() {
        emit(Descriptor::UNKNOWN);
        return;
    }
    // SAFETY: the caller supplies the group array and its entries.
    let groups =
        unsafe { std::slice::from_raw_parts(groups.cast::<BarrierGroup>(), count as usize) };
    for group in groups {
        if group.count == 0 {
            continue;
        }
        if group.barriers.is_null() {
            emit(Descriptor::UNKNOWN);
            continue;
        }
        let len = group.count as usize;
        match group.kind {
            0 => {
                // SAFETY: kind identifies the entry layout.
                let entries = unsafe {
                    std::slice::from_raw_parts(group.barriers.cast::<GlobalBarrier>(), len)
                };
                for &masks in entries {
                    emit(Descriptor::global(Kind::Global, masks));
                }
            }
            1 => {
                // SAFETY: kind identifies the entry layout.
                let entries = unsafe {
                    std::slice::from_raw_parts(group.barriers.cast::<TextureBarrier>(), len)
                };
                let masks = entries
                    .iter()
                    .map(|entry| GlobalBarrier {
                        sync_before: entry.sync_before,
                        sync_after: entry.sync_after,
                        access_before: entry.access_before,
                        access_after: entry.access_after,
                    })
                    .reduce(union)
                    .expect("nonempty texture group");
                emit(Descriptor::global(Kind::Texture, masks));
            }
            2 => {
                // SAFETY: kind identifies the entry layout.
                let entries = unsafe {
                    std::slice::from_raw_parts(group.barriers.cast::<BufferBarrier>(), len)
                };
                for entry in entries {
                    let (address, len) = entry.guest_range().unwrap_or_default();
                    emit(Descriptor {
                        kind: Kind::Buffer,
                        masks: GlobalBarrier {
                            sync_before: entry.sync_before,
                            sync_after: entry.sync_after,
                            access_before: entry.access_before,
                            access_after: entry.access_after,
                        },
                        address,
                        len,
                    });
                }
            }
            _ => emit(Descriptor::UNKNOWN),
        }
    }
}

const ALL: u32 = D3D12_BARRIER_SYNC_ALL.0 as u32;
const NO_ACCESS: u32 = D3D12_BARRIER_ACCESS_NO_ACCESS.0 as u32;
// Host title lists are DIRECT. Split barriers are completed immediately since
// guest split pairs need not resolve to the same host resource.
const DIRECT_SYNC: u32 = 0xffff | BUILD | COPY_AS;
const DIRECT_ACCESS: u32 = 0x1ffff | NO_ACCESS;
const DRAW: u32 = D3D12_BARRIER_SYNC_DRAW.0 as u32;
const VERTEX: u32 = D3D12_BARRIER_SYNC_VERTEX_SHADING.0 as u32;
const PIXEL: u32 = D3D12_BARRIER_SYNC_PIXEL_SHADING.0 as u32;
const COMPUTE: u32 = D3D12_BARRIER_SYNC_COMPUTE_SHADING.0 as u32;
const RAYTRACING: u32 = D3D12_BARRIER_SYNC_RAYTRACING.0 as u32;
const SHADING: u32 = D3D12_BARRIER_SYNC_ALL_SHADING.0 as u32;
const NON_PIXEL: u32 = D3D12_BARRIER_SYNC_NON_PIXEL_SHADING.0 as u32;
const BUILD: u32 = D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE.0 as u32;
const COPY_AS: u32 = D3D12_BARRIER_SYNC_COPY_RAYTRACING_ACCELERATION_STRUCTURE.0 as u32;
const POSTBUILD: u32 =
    D3D12_BARRIER_SYNC_EMIT_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO.0 as u32;
const CLEAR_UAV: u32 = D3D12_BARRIER_SYNC_CLEAR_UNORDERED_ACCESS_VIEW.0 as u32;
const DEPTH: u32 = D3D12_BARRIER_SYNC_DEPTH_STENCIL.0 as u32;
const COPY: u32 = D3D12_BARRIER_SYNC_COPY.0 as u32;
const RESOLVE: u32 = D3D12_BARRIER_SYNC_RESOLVE.0 as u32;
const UAV: u32 = D3D12_BARRIER_ACCESS_UNORDERED_ACCESS.0 as u32;
const SRV: u32 = D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0 as u32;
const AS_READ: u32 = D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ.0 as u32;
const AS_WRITE: u32 = D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE.0 as u32;
const COPY_DEST: u32 = D3D12_BARRIER_ACCESS_COPY_DEST.0 as u32;

// Direct queue access/sync compatibility, checked against the D3D12 debug
// layer. Indexed by the bit position of each DIRECT access flag.
const ACCESS_SYNC: [u32; 17] = [
    VERTEX | DRAW | SHADING | NON_PIXEL, // vertex buffer
    VERTEX | PIXEL | COMPUTE | DRAW | SHADING | NON_PIXEL | RAYTRACING, // constant buffer
    D3D12_BARRIER_SYNC_INDEX_INPUT.0 as u32 | DRAW,
    D3D12_BARRIER_SYNC_RENDER_TARGET.0 as u32 | DRAW,
    VERTEX
        | PIXEL
        | COMPUTE
        | DRAW
        | SHADING
        | NON_PIXEL
        | RAYTRACING
        | POSTBUILD
        | BUILD
        | COPY_AS
        | CLEAR_UAV,
    DRAW | DEPTH, // depth write
    DRAW | DEPTH, // depth read
    VERTEX | PIXEL | COMPUTE | DRAW | SHADING | NON_PIXEL | RAYTRACING | BUILD, // shader resource
    VERTEX | DRAW | SHADING | NON_PIXEL, // stream output
    D3D12_BARRIER_SYNC_EXECUTE_INDIRECT.0 as u32 | DRAW,
    COPY,                                                                     // copy dest
    COPY,                                                                     // copy source
    RESOLVE,                                                                  // resolve dest
    RESOLVE,                                                                  // resolve source
    COMPUTE | RAYTRACING | SHADING | NON_PIXEL | BUILD | COPY_AS | POSTBUILD, // AS read
    BUILD | COPY_AS,                                                          // AS write
    PIXEL | SHADING | DRAW,                                                   // shading-rate source
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Fallback {
    UnknownGroup,
    UnsupportedSync,
    UnsupportedAccess,
    IncompatibleScope,
    GlobalDepthWrite,
    GlobalCommonBefore,
    ConsecutiveBuffer,
}

fn compatible_access(sync: u32, allowed: u32) -> u32 {
    ACCESS_SYNC
        .iter()
        .enumerate()
        .filter(|&(_, stages)| sync & stages != 0)
        .fold(0, |access, (bit, _)| access | (1 << bit))
        & allowed
}

fn sanitize(sync: u32, access: u32, allowed: u32) -> ((u32, u32), Option<Fallback>) {
    let mut known_access = access & DIRECT_ACCESS;
    let unknown_access = access != known_access;
    if known_access & !NO_ACCESS != 0 {
        known_access &= !NO_ACCESS;
    } else if unknown_access {
        known_access = 0; // COMMON covers access with no PC equivalent.
    }
    if sync & ALL != 0 {
        return ((ALL, known_access), None);
    }
    if unknown_access {
        return ((ALL, known_access), Some(Fallback::UnsupportedAccess));
    }
    if sync & !DIRECT_SYNC != 0 {
        return ((ALL, known_access), Some(Fallback::UnsupportedSync));
    }
    if known_access == 0 {
        known_access = compatible_access(sync, allowed);
        if known_access == 0 {
            return ((ALL, 0), Some(Fallback::IncompatibleScope));
        }
    }
    if known_access == NO_ACCESS {
        // Retain pure execution waits, including ALL, but CLEAR_UAV requires
        // a matching UAV access in the debug layer.
        return if sync & CLEAR_UAV == 0 {
            ((sync, known_access), None)
        } else {
            ((ALL, known_access), Some(Fallback::IncompatibleScope))
        };
    }
    let mut remaining = known_access;
    let mut compatible_sync = 0;
    while remaining != 0 {
        let bit = remaining.trailing_zeros() as usize;
        if sync & ACCESS_SYNC[bit] == 0 {
            return ((ALL, known_access), Some(Fallback::IncompatibleScope));
        }
        compatible_sync |= ACCESS_SYNC[bit];
        remaining &= remaining - 1;
    }
    // D3D12 validates both directions. A known stage can still be unrelated
    // to all accesses on this side of the barrier.
    if sync & !compatible_sync == 0 {
        ((sync, known_access), None)
    } else {
        ((ALL, known_access), Some(Fallback::IncompatibleScope))
    }
}

#[cfg(test)]
fn sanitize_side(sync: u32, access: u32) -> (u32, u32) {
    sanitize(sync, access, DIRECT_ACCESS).0
}

impl GlobalBarrier {
    const ALL_MEMORY: Self = Self {
        sync_before: ALL,
        sync_after: ALL,
        access_before: 0,
        access_after: 0,
    };

    #[cfg(test)]
    pub(super) fn sanitized(self) -> Self {
        self.sanitize(DIRECT_ACCESS).0
    }

    fn sanitize(self, allowed: u32) -> (Self, [Option<Fallback>; 2]) {
        let ((sync_before, access_before), before) = sanitize(self.sync_before, self.access_before, allowed);
        let ((sync_after, access_after), after) = sanitize(self.sync_after, self.access_after, allowed);
        (Self {
            sync_before,
            sync_after,
            access_before,
            access_after,
        }, [before, after])
    }

    fn native(self) -> D3D12_GLOBAL_BARRIER {
        D3D12_GLOBAL_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC(self.sync_before as i32),
            SyncAfter: D3D12_BARRIER_SYNC(self.sync_after as i32),
            AccessBefore: D3D12_BARRIER_ACCESS(self.access_before as i32),
            AccessAfter: D3D12_BARRIER_ACCESS(self.access_after as i32),
        }
    }

    /// Global barriers cannot express a depth-write layout transition, and
    /// the runtime requires COMMON -> COMMON when AccessBefore is COMMON.
    /// The legacy state tracker performs the texture layout transition.
    fn for_global(self) -> Self {
        self.global_fallback().map_or(self, |_| Self::ALL_MEMORY)
    }

    fn global_fallback(self) -> Option<Fallback> {
        const DEPTH_WRITE: u32 = D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE.0 as u32;
        const DEPTH_ACCESS: u32 = DEPTH_WRITE | D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ.0 as u32;
        if self.access_before == 0 && self.access_after != 0 {
            Some(Fallback::GlobalCommonBefore)
        } else if self.access_before & DEPTH_WRITE != 0
            && (self.access_after == 0 || self.access_after & !DEPTH_ACCESS != 0)
        {
            Some(Fallback::GlobalDepthWrite)
        } else {
            None
        }
    }
}

fn buffer_target(entry: Descriptor) -> Option<Arc<Shadow>> {
    if entry.len == 0 {
        return None;
    }
    match crate::shadow::barrier_target(entry.address, entry.len) {
        BarrierTarget::One(shadow) => Some(shadow),
        BarrierTarget::Unresolved | BarrierTarget::Multiple => None,
    }
}

fn buffer_access(resource: &ID3D12Resource) -> u32 {
    // These accesses require a texture, or a boundary that cannot be inferred
    // for a full shadow from a guest byte range. Preserve them globally.
    const TEXTURE_ONLY: u32 = (D3D12_BARRIER_ACCESS_RENDER_TARGET.0
        | D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ.0
        | D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE.0
        | D3D12_BARRIER_ACCESS_RESOLVE_DEST.0
        | D3D12_BARRIER_ACCESS_RESOLVE_SOURCE.0
        | D3D12_BARRIER_ACCESS_SHADING_RATE_SOURCE.0) as u32;
    const UPLOAD_ACCESS: u32 = (D3D12_BARRIER_ACCESS_VERTEX_BUFFER.0
        | D3D12_BARRIER_ACCESS_CONSTANT_BUFFER.0
        | D3D12_BARRIER_ACCESS_INDEX_BUFFER.0
        | D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0
        | D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT.0
        | D3D12_BARRIER_ACCESS_COPY_SOURCE.0) as u32;
    // SAFETY: the shadow owns a live buffer.
    let desc = unsafe { resource.GetDesc() };
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER {
        return 0;
    }
    let mut allowed = DIRECT_ACCESS & !(TEXTURE_ONLY | NO_ACCESS);
    if !desc.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS) {
        allowed &= !UAV;
    }
    if desc.Flags.contains(D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE) {
        allowed &= !SRV;
    }
    // Ordinary Victory shadows start in COMMON, not the legacy AS state.
    if !desc.Flags.contains(D3D12_RESOURCE_FLAG_RAYTRACING_ACCELERATION_STRUCTURE) {
        allowed &= !(AS_READ | AS_WRITE);
    }
    let mut heap = D3D12_HEAP_PROPERTIES::default();
    // SAFETY: the live resource writes its heap properties into `heap`.
    if unsafe { resource.GetHeapProperties(Some(&mut heap), None) }.is_err() {
        return 0;
    }
    match heap.Type {
        D3D12_HEAP_TYPE_DEFAULT | D3D12_HEAP_TYPE_CUSTOM => allowed,
        D3D12_HEAP_TYPE_UPLOAD | D3D12_HEAP_TYPE_GPU_UPLOAD => allowed & UPLOAD_ACCESS,
        D3D12_HEAP_TYPE_READBACK => allowed & COPY_DEST,
        _ => 0,
    }
}

struct BoundBuffer {
    // Keep the resource and its backing alive through submission and reset.
    shadow: Arc<Shadow>,
    sync_after: u32,
}

#[derive(Default)]
struct Recording {
    buffers: HashMap<usize, BoundBuffer>,
    emitted: bool,
}

pub(crate) struct CommandList {
    list: ID3D12GraphicsCommandList7,
    recording: Mutex<Recording>,
}

impl CommandList {
    pub(crate) fn new(list: &ID3D12GraphicsCommandList) -> Option<Self> {
        let list = list.cast().ok()?;
        Some(Self {
            list,
            recording: Mutex::default(),
        })
    }

    pub(crate) fn reset(&self) {
        *self.recording.lock().unwrap_or_else(|e| e.into_inner()) = Recording::default();
    }

    pub(crate) fn emitted(&self) -> bool {
        self.recording
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .emitted
    }

    pub(crate) fn record(&self, entries: impl FnOnce(&mut dyn FnMut(Descriptor))) {
        let _ = self.record_with_compute(entries, None);
    }

    pub(crate) fn record_with_compute(
        &self,
        entries: impl FnOnce(&mut dyn FnMut(Descriptor)),
        compute: Option<&ID3D12GraphicsCommandList7>,
    ) -> Result<(), String> {
        let mut recording = self.recording.lock().unwrap_or_else(|e| e.into_inner());
        let mut batch = Batch::default();
        entries(&mut |entry| {
            if entry.kind == Kind::Buffer {
                if let Some(shadow) = buffer_target(entry) {
                    let allowed = buffer_access(&shadow.buffer);
                    let (mut masks, mut reasons) = entry.masks.sanitize(allowed);
                    let unsupported_common = (masks.access_before == 0 && reasons[0].is_some())
                        || (masks.access_after == 0 && reasons[1].is_some());
                    if allowed != 0
                        && (entry.masks.access_before | entry.masks.access_after) & !allowed == 0
                        && !unsupported_common
                    {
                        let key = shadow.buffer.as_raw() as usize;
                        let bound = recording.buffers.entry(key).or_insert_with(|| BoundBuffer {
                            shadow,
                            sync_after: 0,
                        });
                        // Guest subranges can resolve to the same whole PC buffer.
                        let ((before, access), reason) =
                            sanitize(masks.sync_before | bound.sync_after, masks.access_before, allowed);
                        if before == ALL && masks.sync_before != ALL {
                            reasons[0] = reason.or(Some(Fallback::ConsecutiveBuffer));
                        }
                        masks.sync_before = before;
                        masks.access_before = access;
                        bound.sync_after = masks.sync_after;
                        batch.buffer(masks, &bound.shadow.buffer);
                        batch.stats.buffer += 1;
                        batch.fallback(entry, masks, reasons, None);
                        return;
                    }
                }
            }
            let (masks, reasons) = entry.masks.sanitize(DIRECT_ACCESS);
            if masks.sync_before == 0 && masks.sync_after == 0 {
                return; // Both sides are NONE/NO_ACCESS and there is no layout to change.
            }
            let global = masks.for_global();
            batch.global(global);
            if entry.kind == Kind::Texture {
                batch.stats.texture += 1;
            } else {
                batch.stats.global += 1;
            }
            batch.fallback(entry, global, reasons, masks.global_fallback());
        });
        let mut result = Ok(());
        if !batch.groups.is_empty() {
            // SAFETY: an open direct list, with every named shadow held above.
            unsafe { batch.emit(&self.list) };
            if let Some(compute) = compute {
                result = batch.prepare_compute();
                if result.is_ok() {
                    // SAFETY: the same buffers are held and all scopes are legal.
                    unsafe { compute.Barrier(&batch.groups) };
                }
            }
            recording.emitted = true;
            if !batch.fallbacks.is_empty() {
                let mut totals = FALLBACKS.lock().unwrap_or_else(|e| e.into_inner());
                let totals = totals.get_or_insert_with(HashMap::new);
                for key in batch.fallbacks {
                    *totals.entry(key).or_default() += 1;
                }
            }
            batch.stats.add();
        }
        result
    }

    #[cfg(test)]
    pub(super) fn bound_buffers(&self) -> usize {
        self.recording.lock().unwrap().buffers.len()
    }
}

#[derive(Default)]
struct Batch {
    globals: Vec<D3D12_GLOBAL_BARRIER>,
    buffers: Vec<D3D12_BUFFER_BARRIER>,
    groups: Vec<D3D12_BARRIER_GROUP>,
    stats: Counts,
    fallbacks: Vec<FallbackKey>,
}

impl Batch {
    fn prepare_compute(&mut self) -> Result<(), String> {
        const SYNC: u32 = ALL | COMPUTE | RAYTRACING | COPY | SHADING | NON_PIXEL
            | BUILD | COPY_AS | POSTBUILD | CLEAR_UAV | D3D12_BARRIER_SYNC_EXECUTE_INDIRECT.0 as u32;
        const ACCESS: u32 = UAV | SRV | NO_ACCESS | AS_READ | AS_WRITE | COPY_DEST
            | D3D12_BARRIER_ACCESS_CONSTANT_BUFFER.0 as u32
            | D3D12_BARRIER_ACCESS_COPY_SOURCE.0 as u32
            | D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT.0 as u32;
        let adapt = |before: &mut D3D12_BARRIER_SYNC, after: &mut D3D12_BARRIER_SYNC,
                     read: D3D12_BARRIER_ACCESS, write: D3D12_BARRIER_ACCESS| {
            if (read.0 | write.0) as u32 & !ACCESS != 0 {
                return Err(format!("enhanced barrier sync {:#x} -> {:#x}, access {:#x} -> {:#x}",
                    before.0, after.0, read.0, write.0));
            }
            for sync in [before, after] {
                if sync.0 as u32 & !SYNC != 0 {
                    // Keep the access and widen execution on this engine. The
                    // submission fence supplies the external graphics scope.
                    *sync = D3D12_BARRIER_SYNC_ALL;
                }
            }
            Ok(())
        };
        for b in &mut self.globals {
            adapt(&mut b.SyncBefore, &mut b.SyncAfter, b.AccessBefore, b.AccessAfter)?;
        }
        for b in &mut self.buffers {
            adapt(&mut b.SyncBefore, &mut b.SyncAfter, b.AccessBefore, b.AccessAfter)?;
        }
        Ok(())
    }

    fn fallback(
        &mut self,
        entry: Descriptor,
        output: GlobalBarrier,
        reasons: [Option<Fallback>; 2],
        global: Option<Fallback>,
    ) {
        let widened = |input, output| input & ALL == 0 && output == ALL;
        let unknown = entry.kind == Kind::Unknown;
        if unknown || widened(entry.masks.sync_before, output.sync_before)
            || widened(entry.masks.sync_after, output.sync_after)
        {
            self.stats.fallback += 1;
            self.fallbacks.push(FallbackKey {
                kind: entry.kind,
                masks: [
                    entry.masks.sync_before, entry.masks.sync_after,
                    entry.masks.access_before, entry.masks.access_after,
                ],
                reasons,
                global: if unknown { Some(Fallback::UnknownGroup) } else { global },
            });
        }
    }

    fn group(&mut self, kind: D3D12_BARRIER_TYPE) {
        if let Some(group) = self.groups.last_mut()
            && group.Type == kind
            && group.NumBarriers < u32::MAX
        {
            group.NumBarriers += 1;
        } else {
            self.groups.push(D3D12_BARRIER_GROUP {
                Type: kind,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pGlobalBarriers: std::ptr::null(),
                },
            });
        }
    }

    fn global(&mut self, masks: GlobalBarrier) {
        self.globals.push(masks.native());
        self.group(D3D12_BARRIER_TYPE_GLOBAL);
    }

    fn buffer(&mut self, masks: GlobalBarrier, resource: &ID3D12Resource) {
        let native = masks.native();
        self.buffers.push(D3D12_BUFFER_BARRIER {
            SyncBefore: native.SyncBefore,
            SyncAfter: native.SyncAfter,
            AccessBefore: native.AccessBefore,
            AccessAfter: native.AccessAfter,
            // SAFETY: borrow the COM pointer. The recording holds the owning
            // shadow, and ManuallyDrop never releases the borrowed pointer.
            pResource: unsafe { std::mem::transmute_copy(resource) },
            Offset: 0,
            Size: u64::MAX,
        });
        self.group(D3D12_BARRIER_TYPE_BUFFER);
    }

    /// # Safety
    /// An open list and live buffers for all recorded entries.
    unsafe fn emit(&mut self, list: &ID3D12GraphicsCommandList7) {
        let (mut global, mut buffer) = (0, 0);
        for group in &mut self.groups {
            let len = group.NumBarriers as usize;
            if group.Type == D3D12_BARRIER_TYPE_GLOBAL {
                group.Anonymous.pGlobalBarriers = self.globals[global..global + len].as_ptr();
                global += len;
            } else {
                group.Anonymous.pBufferBarriers = self.buffers[buffer..buffer + len].as_ptr();
                buffer += len;
            }
        }
        // SAFETY: the backing arrays and resource references outlive the call.
        unsafe { list.Barrier(&self.groups) };
    }
}

#[derive(Default)]
struct Counts {
    global: u64,
    buffer: u64,
    texture: u64,
    fallback: u64,
}

static STATS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct FallbackKey {
    kind: Kind,
    masks: [u32; 4],
    reasons: [Option<Fallback>; 2],
    global: Option<Fallback>,
}

static FALLBACKS: Mutex<Option<HashMap<FallbackKey, u64>>> = Mutex::new(None);

impl Counts {
    fn add(&self) {
        for (counter, value) in
            STATS
                .iter()
                .zip([self.global, self.buffer, self.texture, self.fallback])
        {
            if value != 0 {
                counter.fetch_add(value, Relaxed);
            }
        }
    }
}

pub(super) fn legacy_fallback() {
    STATS[4].fetch_add(1, Relaxed);
}

pub(crate) fn line(frames: f64) {
    let [global, buffer, texture, fallback, legacy] = STATS.each_ref().map(|n| n.swap(0, Relaxed));
    if global | buffer | texture | fallback | legacy != 0 {
        let rate = |n| n as f64 / frames;
        tracing::info!(
            global = rate(global),
            buffer = rate(buffer),
            texture_as_global = rate(texture),
            enhanced_fallback = rate(fallback),
            legacy_fallback = rate(legacy),
            "title enhanced barriers per frame"
        );
    }
    if fallback != 0 {
        let mut ranked = {
            let totals = FALLBACKS.lock().unwrap_or_else(|e| e.into_inner());
            totals.iter().flat_map(|map| map.iter()).map(|(&key, &count)| (key, count)).collect::<Vec<_>>()
        };
        ranked.sort_unstable_by_key(|&(key, count)| (std::cmp::Reverse(count), key));
        for (rank, (key, count)) in ranked.into_iter().take(5).enumerate() {
            let [sync_before, sync_after, access_before, access_after] = key.masks;
            let [before_reason, after_reason] = key.reasons;
            tracing::info!(
                rank = rank + 1,
                run_count = count,
                kind = ?key.kind,
                sync_before = format_args!("{sync_before:#x}"),
                sync_after = format_args!("{sync_after:#x}"),
                access_before = format_args!("{access_before:#x}"),
                access_after = format_args!("{access_after:#x}"),
                ?before_reason, ?after_reason, global_reason = ?key.global,
                "title enhanced barrier fallback"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1, IDXGIFactory4,
    };

    struct DebugDevice {
        device: ID3D12Device,
        messages: ID3D12InfoQueue,
    }

    impl DebugDevice {
        fn new() -> Option<Self> {
            // SAFETY: this runs in a subprocess before creating any device.
            unsafe {
                let mut debug: Option<ID3D12Debug> = None;
                D3D12GetDebugInterface(&mut debug).ok()?;
                debug?.EnableDebugLayer();
                let mut device: Option<ID3D12Device> = None;
                D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device).ok()?;
                let device = device.filter(supported)?;
                let messages = device.cast().ok()?;
                Some(Self { device, messages })
            }
        }

        fn check(&self, record: impl FnOnce(&ID3D12GraphicsCommandList)) -> Result<(), String> {
            // SAFETY: the allocator remains alive while we record and close.
            unsafe {
                self.messages.ClearStoredMessages();
                let allocator: ID3D12CommandAllocator = self
                    .device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .unwrap();
                let list = self
                    .device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                    .unwrap();
                record(&list);
                let close = list.Close();
                for index in 0..self.messages.GetNumStoredMessages() {
                    let mut size = 0;
                    self.messages.GetMessage(index, None, &mut size).unwrap();
                    let mut storage = vec![0u64; size.div_ceil(8)];
                    let message = storage.as_mut_ptr().cast::<D3D12_MESSAGE>();
                    self.messages
                        .GetMessage(index, Some(message), &mut size)
                        .unwrap();
                    let message = &*message;
                    if message.Severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0 {
                        let text = std::slice::from_raw_parts(
                            message.pDescription,
                            message.DescriptionByteLength,
                        );
                        return Err(String::from_utf8_lossy(text)
                            .trim_end_matches('\0')
                            .to_owned());
                    }
                }
                close.map_err(|e| e.to_string())
            }
        }

        fn buffer(
            &self,
            kind: D3D12_HEAP_TYPE,
            flags: D3D12_RESOURCE_FLAGS,
            state: D3D12_RESOURCE_STATES,
        ) -> ID3D12Resource {
            let mut heap = D3D12_HEAP_PROPERTIES {
                Type: kind,
                ..Default::default()
            };
            if kind == D3D12_HEAP_TYPE_CUSTOM {
                heap.CPUPageProperty = D3D12_CPU_PAGE_PROPERTY_WRITE_BACK;
                heap.MemoryPoolPreference = D3D12_MEMORY_POOL_L0;
            }
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 256,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: flags,
                ..Default::default()
            };
            let mut buffer = None;
            // SAFETY: the resource and heap descriptions are valid fixtures.
            unsafe {
                self.device
                    .CreateCommittedResource(
                        &heap,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        state,
                        None,
                        &mut buffer,
                    )
                    .unwrap();
            }
            buffer.unwrap()
        }

        fn global(&self, input: GlobalBarrier) {
            let masks = input.sanitized().for_global();
            let result = self.check(|list| {
                let mut batch = Batch::default();
                batch.global(masks);
                // SAFETY: the list is open.
                unsafe { batch.emit(&list.cast().unwrap()) };
            });
            assert!(result.is_ok(), "{input:x?} -> {masks:x?}: {result:?}");
        }

        fn translated(&self, entries: &[Descriptor], buffers: usize, emitted: bool) {
            let result = self.check(|list| {
                let native = CommandList::new(list).unwrap();
                native.record(|emit| entries.iter().copied().for_each(emit));
                assert_eq!(native.bound_buffers(), buffers, "{entries:x?}");
                assert_eq!(native.emitted(), emitted, "{entries:x?}");
            });
            assert!(result.is_ok(), "{entries:x?}: {result:?}");
        }

        fn adapter_name(&self) -> String {
            // SAFETY: query the DXGI adapter for this live device.
            unsafe {
                CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
                    .and_then(|factory| {
                        factory.EnumAdapterByLuid::<IDXGIAdapter1>(self.device.GetAdapterLuid())
                    })
                    .and_then(|adapter| adapter.GetDesc1())
                    .map(|desc| {
                        String::from_utf16_lossy(&desc.Description)
                            .trim_end_matches('\0')
                            .to_owned()
                    })
                    .unwrap_or_else(|e| e.to_string())
            }
        }
    }

    fn masks(before: (u32, u32), after: (u32, u32)) -> GlobalBarrier {
        GlobalBarrier {
            sync_before: before.0,
            sync_after: after.0,
            access_before: before.1,
            access_after: after.1,
        }
    }

    #[test]
    fn hardware_barrier_validation() {
        const CHILD: &str = "VICTORY_ENHANCED_VALIDATION_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    concat!(module_path!(), "::hardware_barrier_validation")
                        .strip_prefix("victory_gpu::")
                        .unwrap(),
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{stderr}"
            );
            eprint!("{stderr}");
            return;
        }
        let Some(rig) = DebugDevice::new() else {
            eprintln!(
                "Skipping native validation: D3D12 debug layer or enhanced barriers unavailable"
            );
            return;
        };
        let baseline = (COMPUTE, UAV);
        let accesses = || (0..17).map(|i| 1u32 << i).chain([0, NO_ACCESS]);
        let mut compatible = Vec::new();
        for sync in (0..32)
            .map(|i| 1u32 << i)
            .filter(|s| s & DIRECT_SYNC != 0)
            .chain([0])
        {
            for access in accesses() {
                let side = sanitize_side(sync, access);
                rig.global(masks((sync, access), baseline));
                rig.global(masks(baseline, (sync, access)));
                if side == (sync, access) && sync != ALL && access != NO_ACCESS {
                    compatible.push(side);
                }
            }
        }
        for before in accesses() {
            for after in accesses() {
                rig.global(masks((ALL, before), (ALL, after)));
            }
        }
        // The union of two valid texture scopes must also close, including
        // combinations of graphics, copy, clear, and raytracing stages.
        for (i, &a) in compatible.iter().enumerate() {
            for &b in &compatible[i..] {
                let combined = union(masks(a, a), masks(b, b));
                rig.global(combined);
                rig.global(union(masks(a, b), masks(b, baseline)));
            }
        }

        let global = |before, after| Descriptor::global(Kind::Global, masks(before, after));
        rig.translated(&[global((0, NO_ACCESS), (0, NO_ACCESS))], 0, false);
        rig.translated(
            &[
                global((COMPUTE, 0), (PIXEL, 0)),
                global((COMPUTE, 0), (PIXEL, SRV)),
                global((COMPUTE, UAV), (PIXEL, SRV)),
                global(
                    (DEPTH, D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE.0 as u32),
                    (COMPUTE, UAV),
                ),
                global((ALL, NO_ACCESS), (COMPUTE, NO_ACCESS)),
            ],
            0,
            true,
        );

        let defaults = (
            D3D12_HEAP_TYPE_DEFAULT,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COMMON,
        );
        let fixtures = [
            defaults,
            (
                D3D12_HEAP_TYPE_DEFAULT,
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COMMON,
            ),
            (
                D3D12_HEAP_TYPE_CUSTOM,
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COMMON,
            ),
            (
                D3D12_HEAP_TYPE_UPLOAD,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            ),
            (
                D3D12_HEAP_TYPE_READBACK,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            ),
        ];
        let case = |address, before, after| Descriptor {
            kind: Kind::Buffer,
            masks: masks(before, after),
            address,
            len: 256,
        };
        let cbv = D3D12_BARRIER_ACCESS_CONSTANT_BUFFER.0 as u32;
        let indirect = D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT.0 as u32;
        let execute_indirect = D3D12_BARRIER_SYNC_EXECUTE_INDIRECT.0 as u32;
        let copy_src = D3D12_BARRIER_ACCESS_COPY_SOURCE.0 as u32;
        for (index, (heap, flags, state)) in fixtures.into_iter().enumerate() {
            let address = 0x1_0000 + (index as u64) * 0x1000;
            let buffer = rig.buffer(heap, flags, state);
            let key = Shadow::register_test_barrier_shadow(buffer, address, 256);
            let writable = flags.contains(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
            let upload = heap == D3D12_HEAP_TYPE_UPLOAD;
            let readback = heap == D3D12_HEAP_TYPE_READBACK;
            for (before, after, scoped) in [
                ((COMPUTE, UAV), (PIXEL, SRV), writable),
                ((COMPUTE, SRV), (COMPUTE, cbv), !readback),
                ((COMPUTE, cbv), (execute_indirect, indirect), !readback),
                ((COPY, copy_src), (COMPUTE, SRV), !readback),
                ((COPY, COPY_DEST), (COPY, copy_src), !upload && !readback),
                ((COPY, COPY_DEST), (COPY, COPY_DEST), !upload),
                ((COMPUTE, 0), (PIXEL, 0), !readback),
                ((COMPUTE, 0), (PIXEL, SRV), !readback),
                ((COMPUTE, UAV), (PIXEL, 0), writable),
                ((BUILD, AS_WRITE), (RAYTRACING, AS_READ), false),
                ((ALL, AS_READ), (COMPUTE, UAV), false),
                ((0, NO_ACCESS), (COMPUTE, SRV), false),
            ] {
                rig.translated(&[case(address, before, after)], usize::from(scoped), true);
            }
            for access in [
                0x8, 0x20, 0x40, 0x1000, 0x2000, 0x10000, 0x20000, 0x40000, 0x80000, 0x100000,
                0x200000, 0x400000,
            ] {
                rig.translated(&[case(address, (ALL, access), (COMPUTE, SRV))], 0, true);
            }
            if writable {
                rig.translated(
                    &[
                        case(address, (COMPUTE, UAV), (PIXEL, SRV)),
                        case(address, (COPY, COPY_DEST), (execute_indirect, indirect)),
                    ],
                    1,
                    true,
                );
            }
            crate::shadow::unregister(key, address);
        }
        eprintln!(
            "Enhanced barrier validation passed on {} with the D3D12 debug layer",
            rig.adapter_name()
        );
    }
}
