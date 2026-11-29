//! Renderer port #1: the title's 32-bit graphics heap as the card's own
//! memory (`VICTORY_PORT_CONSTANTS`, off by default).
//!
//! What the title does (game_scarlett_master.exe, the routine at image
//! +0x1e86440, reached at its start): one `XMemVirtualAlloc` of the five
//! sizes it is given together (kind 0x42000: a reservation of 64 KiB
//! pages, flags 7: graphics memory below 4 GiB, 185 MB at 0x34310000 in
//! every run so far), split into five placeholders (`VirtualFree` with
//! `MEM_PRESERVE_PLACEHOLDER`), each turned into graphics memory of its own
//! protection (`XMemVirtualAlloc`, kind 0x20406000, flags 0x27); then ONE
//! `XMemAllocatePhysicalPages` for all their pages and five
//! `XMemMapPhysicalPages`, in order, each from the next page of that one
//! array. `xmem` makes one section of all the pages, so the whole
//! reservation is one stretch of one section: views that follow one
//! another in memory and in the section alike. The title's 174 MB buffer at
//! 0x34e10000 (where its ring of constants lies, and what the skinning
//! passes write through one view of all of it) is in it; it is never
//! tile-mapped (`CopyPageMappings` maps the GPU heap's pages, not these).
//!
//! What the layer did with it: a host copy in the card's memory, the title's
//! writes found and sent up (17 MB a frame in ~600 pieces), what shaders
//! wrote fetched back and merged, and every constant buffer read out of it
//! (~6,000 fills a frame) either waited for flights or done on the card
//! from the copy.
//!
//! What is done here instead: the stretch is mapped once more, at an
//! address of ours (a view of the same section: the same physical pages),
//! and opened as a host heap there (`OpenExistingHeapFromAddress1`); title
//! buffers and windows of title memory in it are buffers placed in that
//! heap ([`crate::shadow::Shadow`]'s in-place form): the card reads and
//! writes the title's bytes where the title wrote them. Nothing is tracked,
//! sent up, fetched back or compared for it, and no compare or hash pass
//! of ours ever runs over it (they are for copies in the card's memory:
//! one such pass over memory shared with the PC removed the device on
//! another tree). No tile mapping is ever made into this heap (that removes
//! the device).
//!
//! Why our own view: a heap opened from an address holds the pages it was
//! opened on: the title could not unmap, decommit or protect them while it
//! stands. Opened on our view, the title's own views stay free to change.
//! When the title maps other pages at such an address, what is in place
//! there is let go (`crate::inplace::title_memory_freeing`) and the region
//! forgotten. High-buffer views are unmapped once the last shadow holding
//! the heap retires.
//!
//! What it assumes: the CPU steps of ours that read this memory at
//! submission (fills of constant buffers, the title's buffer copies done on
//! the CPU) read what the title's CPU wrote, not what a submission still in
//! the air writes there: in place nothing tells the flights' writes, so
//! nothing waits for them. The title's constants are its CPU's; how many
//! such steps there are is on the frame-rate line ([`log`]).

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface};
use windows_sys::Win32::System::Memory as mem;

use crate::inplace::{Cover, Placed, PlacedHeap, cover, stretch};

const K64: u64 = 64 << 10;

/// The ported memory lies below this: the title's graphics memory for
/// 32-bit addresses, which only that heap is.
const LOW: u64 = 1 << 32;

/// The most bytes of one region: its pages are locked into the PC's memory
/// while the heap stands.
pub(crate) const MOST: u64 = 512 << 20;

/// `VICTORY_PORT_CONSTANTS`: `1` turns renderer port #1 on (title buffers
/// and windows of title memory in the title's 32-bit graphics memory, view
/// memory that is one stretch of a section, used in place); unset or
/// anything else: off, everything as before.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // Read once, here: the switch of renderer port #1.
    *ON.get_or_init(|| std::env::var("VICTORY_PORT_CONSTANTS").is_ok_and(|v| v.trim() == "1"))
}

/// A stretch of title memory opened as a heap through a view of ours.
pub(crate) struct Region {
    start: u64,
    end: u64,
    heap: ID3D12Heap,
    // The heap must be released before its view is unmapped.
    high_view: Option<HighView>,
    // Opened on the title's own private pages ([`pin_private`]): its
    // bytes come off the budget when the heap is gone (after `heap`).
    pin: Option<PinBytes>,
}

/// The budget a heap on the title's own pages holds ([`pin_private`]).
struct PinBytes(u64);

impl Drop for PinBytes {
    fn drop(&mut self) {
        HIGH_BYTES.fetch_sub(self.0, Ordering::Relaxed);
    }
}

/// Heaps opened on the title's own private pages, live or not yet let go:
/// while one stands, the title cannot free, decommit or protect those pages
/// ([`release_pins`]).
static PINNED: Mutex<Vec<(u64, u64, Weak<Region>)>> = Mutex::new(Vec::new());

/// Whether buffers [`high_only`] lists go in place on the title's own
/// private pages, opened where the title has them, with the rest of their
/// arena left as private memory the write watch tells of
/// (`VICTORY_PORT_HIGH_ONLY` set, `VICTORY_PORT_HIGH_PRIVATE` not `1`).
///
/// With the arena backed by a section (`VICTORY_PORT_HIGH_PRIVATE=1`, run
/// t37) the 3,556 high buffers left as copies could no longer be watched:
/// guards stood in for the write watch, and the title's threads waited 35
/// ms a frame on their lock. The arena is committed once and freed whole,
/// so a heap over a listed buffer's own pages holds them safely; the title
/// freeing or protecting them first lets the heap go ([`release_pins`]).
fn pin_private() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| high_only().is_some() && std::env::var_os("VICTORY_PORT_HIGH_PRIVATE").is_none_or(|v| v != "1"))
}

/// Whether a heap opened on the title's own pages ([`pin_private`]) still
/// holds any of `[at, at + len)` (`len` 0: only `at`'s page).
pub(crate) fn pinned(at: u64, len: u64) -> bool {
    let end = at.saturating_add(len.max(1));
    let mut pins = PINNED.lock().unwrap_or_else(|e| e.into_inner());
    pins.retain(|(_, _, region)| region.strong_count() != 0);
    pins.iter().any(|&(start, stop, _)| start < end && at < stop)
}

/// The title is about to free, decommit or protect `[at, at + len)`: what is
/// in place on its own pages there is let go, and this waits (at most
/// `wait`) for the card and the lists that held it to be done with it, so
/// that the heap is gone and the title's call can go through. False if a
/// heap still stands there when the time is up (a host slot may still hold
/// its buffer: the call is then likely to fail, as it would have).
pub(crate) fn release_pins(at: u64, len: u64, wait: std::time::Duration) -> bool {
    if !pinned(at, len) {
        return true;
    }
    // Out of the regions and the tables; the shadows let go of them.
    crate::inplace::title_memory_freeing(at as usize, len.max(1) as usize);
    let began = std::time::Instant::now();
    let mut rounds = 0u32;
    loop {
        reap_high_views();
        if !pinned(at, len) {
            PIN_RELEASES[0].fetch_add(1, Ordering::Relaxed);
            tracing::info!(
                start = format_args!("{at:#x}"),
                len,
                waited_ms = began.elapsed().as_millis() as u64,
                rounds,
                "renderer port 1B: in-place pages let go before the title frees or protects them"
            );
            return true;
        }
        if began.elapsed() >= wait {
            PIN_RELEASES[1].fetch_add(1, Ordering::Relaxed);
            tracing::warn!(
                start = format_args!("{at:#x}"),
                len,
                waited_ms = began.elapsed().as_millis() as u64,
                "renderer port 1B: in-place pages still held when the title frees or protects them"
            );
            return false;
        }
        // What the title queued, then the flights: their lists let go of
        // the buffer when they land.
        crate::queue::before_sync();
        crate::host::settle_for_present();
        rounds += 1;
        if rounds > 1 {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
}

/// Pages let go before the title freed or protected them, and pages still
/// held when it did ([`release_pins`]), since the start.
static PIN_RELEASES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

// SAFETY: D3D12 heaps are free-threaded.
unsafe impl Send for Region {}
unsafe impl Sync for Region {}

static REGIONS: Mutex<Vec<Arc<Region>>> = Mutex::new(Vec::new());
// Placed resources can outlive the title objects and the region cache.
// Refuse a second overlapping placement until the old D3D12 resource dies.
static HIGH_SPANS: Mutex<Vec<(u64, u64, Weak<()>)>> = Mutex::new(Vec::new());
static RELEASED_REGIONS: Mutex<Vec<Arc<Region>>> = Mutex::new(Vec::new());
static PENDING_UNMAPS: Mutex<Vec<(usize, u64)>> = Mutex::new(Vec::new());

/// Descriptor slots can retain a resource after its shadow is retired.
/// Keep the section view alive through those references as well.
#[repr(C)]
struct ResourceRegion {
    methods: &'static IUnknown_Vtbl,
    references: AtomicU32,
    region: Arc<Region>,
    _placement: Arc<()>,
}

impl ResourceRegion {
    fn attach(resource: &ID3D12Resource, region: &Arc<Region>, placement: Arc<()>) -> windows::core::Result<()> {
        const KEY: GUID = GUID::from_u128(0x3d41c48c_e60b_4d06_860a_c612ed48fcd8);
        static METHODS: IUnknown_Vtbl = IUnknown_Vtbl {
            QueryInterface: ResourceRegion::query,
            AddRef: ResourceRegion::add_ref,
            Release: ResourceRegion::release,
        };
        let raw = Box::into_raw(Box::new(Self {
            methods: &METHODS,
            references: AtomicU32::new(1),
            region: region.clone(),
            _placement: placement,
        }));
        // SAFETY: a COM object with one reference. The resource takes its
        // own reference on successful attachment.
        unsafe { resource.SetPrivateDataInterface(&KEY, &IUnknown::from_raw(raw.cast())) }
    }

    unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
        // SAFETY: COM supplies valid pointers except for a null out pointer.
        unsafe {
            if out.is_null() {
                return HRESULT(0x8000_4003_u32 as i32);
            }
            if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
                Self::add_ref(this);
                *out = this;
                return HRESULT(0);
            }
            *out = std::ptr::null_mut();
        }
        HRESULT(0x8000_4002_u32 as i32)
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        // SAFETY: this object is alive through the caller's reference.
        unsafe { (*this.cast::<Self>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        // SAFETY: the caller owns a reference. The last one frees the box.
        unsafe {
            let left = (*this.cast::<Self>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
            if left == 0 {
                let gone = Box::from_raw(this.cast::<Self>());
                // The D3D12 resource may still be in its destructor.
                // Release the heap outside the COM callback.
                RELEASED_REGIONS.lock().unwrap_or_else(|e| e.into_inner()).push(gone.region);
            }
            left
        }
    }
}

struct HighView {
    address: usize,
    bytes: u64,
}

impl Drop for HighView {
    fn drop(&mut self) {
        if !try_unmap_high(self.address, self.bytes) {
            PENDING_UNMAPS.lock().unwrap_or_else(|e| e.into_inner()).push((self.address, self.bytes));
        }
    }
}

fn try_unmap_high(address: usize, bytes: u64) -> bool {
    // SAFETY: this is our view. The kernel can refuse while an exiting
    // resource or heap still pins its pages, in which case we retry later.
    if unsafe { mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS { Value: address as *mut _ }) } == 0 {
        return false;
    }
    HIGH_BYTES.fetch_sub(bytes, Ordering::Relaxed);
    true
}

fn reap_high_views() {
    let released = std::mem::take(&mut *RELEASED_REGIONS.lock().unwrap_or_else(|e| e.into_inner()));
    drop(released);
    PENDING_UNMAPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|&(address, bytes)| !try_unmap_high(address, bytes));
}

static HIGH_BYTES: AtomicU64 = AtomicU64::new(0);
// Successful buffer placements and new regions refused by the budget.
static HIGH_PLACED: AtomicU64 = AtomicU64::new(0);
static HIGH_REFUSED: AtomicU64 = AtomicU64::new(0);
static HIGH_OVERLAP: AtomicU64 = AtomicU64::new(0);
static HIGH_FAILED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
// Private, multiple sections, discontinuous section offsets, holes, unknown.
static SECTION_FAILED: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

fn refused_section(at: u64, cover: Cover) -> &'static str {
    let (index, reason) = match cover {
        Cover::MultipleSections => (1, "multiple sections"),
        Cover::Scattered => (2, "discontinuous section offsets"),
        Cover::Holes => (3, "holes between tracked views"),
        _ => {
            // SAFETY: VirtualQuery only examines the address and fills a
            // plain output structure, even if the address is unmapped.
            let mut info: mem::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            let found = unsafe { mem::VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
            if found != 0 && info.Type == mem::MEM_PRIVATE {
                (0, "private memory at aligned start")
            } else {
                (4, "no tracked section at aligned start")
            }
        }
    };
    SECTION_FAILED[index].fetch_add(1, Ordering::Relaxed);
    reason
}

pub(crate) fn high_limit() -> Option<u64> {
    static LIMIT: OnceLock<Option<u64>> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        (std::env::var("VICTORY_PORT_HIGH_BUFFERS").is_ok_and(|v| v.trim() == "1")).then(|| {
            std::env::var("VICTORY_PORT_HIGH_MB")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(512)
                .saturating_mul(1 << 20)
        })
    })
}

fn high_minimum() -> u64 {
    static MIN: OnceLock<u64> = OnceLock::new();
    *MIN.get_or_init(|| {
        std::env::var("VICTORY_PORT_HIGH_MIN_KB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(1024)
            .saturating_mul(1024)
    })
}

/// `VICTORY_PORT_HIGH_ONLY=<entry>,<entry>,...` (hex, `0x` optional): only
/// the title buffers an entry names go in place above 4 GiB; every other
/// high buffer keeps its copy in the card's memory. Unset: every eligible
/// buffer, as before. An entry is
/// - `0x<address>`: the buffer that begins there;
/// - `+0x<offset>`: the buffer that begins that far into its allocation (the
///   title's memory is not always at the same addresses: run t38 had every
///   pool elsewhere, and none of five listed addresses was there);
/// - `=0x<bytes>`: buffers of exactly that size.
///
/// In place, the card reads the title's pages in the PC's memory over the
/// bus. With the whole private arena in place (runs t19, t20:
/// `VICTORY_PORT_HIGH_PRIVATE=1`) the write-watch asking fell from 7.3 to
/// 1.4 ms a frame and the card waited 0.4-5.6 ms instead of 34 for the
/// title, but each draw took 7.4-9.6 us of the card instead of 5: buffers
/// the card reads over and over are better copied. A list keeps in place
/// only the buffers the CPU rewrites every frame (the frame line's "top
/// copied buffers").
fn high_only() -> Option<&'static [OnlyEntry]> {
    static ONLY: OnceLock<Option<Vec<OnlyEntry>>> = OnceLock::new();
    ONLY.get_or_init(|| {
        let list = std::env::var("VICTORY_PORT_HIGH_ONLY").ok()?;
        let parsed: Vec<OnlyEntry> = list.split([',', ';', ' ']).filter_map(OnlyEntry::parse).collect();
        tracing::info!(entries = ?parsed, "renderer port 1B: only these high buffers in place (VICTORY_PORT_HIGH_ONLY)");
        Some(parsed)
    })
    .as_deref()
}

/// One entry of [`high_only`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OnlyEntry {
    Address(u64),
    Offset(u64),
    Size(u64),
}

impl OnlyEntry {
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let hex = |v: &str| u64::from_str_radix(v.trim().trim_start_matches("0x").trim_start_matches("0X"), 16).ok();
        match text.chars().next()? {
            '+' => hex(&text[1..]).map(Self::Offset),
            '=' => hex(&text[1..]).map(Self::Size),
            _ => hex(text).map(Self::Address),
        }
    }

    /// Whether this entry names the buffer `[start, start + len)` whose
    /// allocation begins at `base` (`None`: not known).
    fn names(self, start: u64, len: u64, base: Option<u64>) -> bool {
        match self {
            Self::Address(at) => at == start,
            Self::Offset(offset) => base.is_some_and(|base| start.checked_sub(base) == Some(offset)),
            Self::Size(bytes) => bytes == len,
        }
    }
}

/// Where the allocation holding `at` begins (`VirtualQuery`'s allocation base).
fn allocation_base(at: u64) -> Option<u64> {
    // SAFETY: plain data filled in by the query.
    let mut info: mem::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size; any address may be asked.
    let found = unsafe { mem::VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
    (found != 0 && !info.AllocationBase.is_null()).then_some(info.AllocationBase as u64)
}

/// Whether a high buffer `[start, start + len)` is one [`high_only`] lets in
/// place (`base`: where its allocation begins, asked only for an offset).
fn high_listed(start: u64, len: u64, only: Option<&[OnlyEntry]>, base: impl Fn() -> Option<u64>) -> bool {
    let Some(only) = only else {
        return true;
    };
    let mut known = None;
    only.iter().any(|entry| {
        let base = if matches!(entry, OnlyEntry::Offset(_)) { *known.get_or_insert_with(&base) } else { None };
        entry.names(start, len, base)
    })
}

/// High buffers left as copies because [`high_only`] does not list them.
static HIGH_UNLISTED: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BufferUse {
    General,
    Writable,
    Indirect,
    TilePool,
}

static HIGH_FILTERED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn excluded(len: u64, usage: BufferUse, min: u64) -> Option<usize> {
    match usage {
        BufferUse::Indirect => Some(2),
        BufferUse::TilePool => Some(3),
        BufferUse::General | BufferUse::Writable if len < min => Some(0),
        BufferUse::General | BufferUse::Writable => None,
    }
}

/// The lowest start and highest end of every region (both 0: none), for a
/// quick look on the paths that run thousands of times a frame.
static BOUNDS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Since the start: regions opened, their bytes; title buffers and windows
/// placed; refused because the memory is not one stretch of a section,
/// not committed, refused by the host; regions forgotten because the title
/// mapped other pages there. Then, since the last line: fills read out of
/// ported memory on the CPU, their bytes, buffer copies on the CPU that
/// touch it, their bytes.
static STATS: [AtomicU64; 13] = [const { AtomicU64::new(0) }; 13];

/// `VICTORY_PORT_BUFFERS=1`: also place contiguous-section title buffers above
/// 4 GiB in place (zero watch, zero protect, zero refresh, zero copy-back).
pub(crate) fn buffers_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_PORT_BUFFERS").is_ok_and(|v| v.trim() == "1"))
}

/// Whether `[at, at + len)` may be ported: below 4 GiB with `VICTORY_PORT_CONSTANTS=1`,
/// or contiguous-section title buffers above 4 GiB. The separate high-buffer
/// switch allows buffers that the existing port would leave in VRAM.
fn wanted(at: u64, len: u64, window: bool, card: bool) -> bool {
    let Some(end) = at.checked_add(len) else {
        return false;
    };
    if len == 0 {
        return false;
    }
    if end <= LOW {
        on()
    } else {
        at >= LOW && !window && high_limit().map_or_else(|| !card && buffers_on(), |limit| limit != 0)
    }
}

/// Title memory `[start, start + len)` in place, if [`wanted`] and the
/// memory is one stretch of a section: a buffer placed in the region's
/// heap. `None` leaves the caller to do what it did before.
pub(crate) fn place_for(start: u64, len: u64, window: bool, card: bool, usage: BufferUse) -> Option<Placed> {
    if !wanted(start, len, window, card) {
        return None;
    }
    let limit = if start >= LOW { high_limit() } else { None };
    if limit.is_some() && !high_listed(start, len, high_only(), || allocation_base(start)) {
        HIGH_UNLISTED.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    if limit.is_some() {
        let reason = excluded(len, usage, high_minimum())
            .or_else(|| {
                let at = start & !(K64 - 1);
                let end = (start + len).checked_next_multiple_of(K64)?;
                crate::resource::overlaps_page_pool(at, end - at).then_some(3)
            });
        if let Some(reason) = reason {
            HIGH_FILTERED[reason].fetch_add(1, Ordering::Relaxed);
            return None;
        }
    }
    let host = crate::host::host()?;
    match place_in(&host.device, start, len, limit) {
        Ok(placed) => {
            crate::inplace::counted(window, len);
            if limit.is_some() {
                HIGH_PLACED.fetch_add(1, Ordering::Relaxed);
            }
            let n = STATS[2].fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 32 || n.is_power_of_two() {
                tracing::info!(
                    start = format_args!("{start:#x}"),
                    len,
                    window,
                    "renderer port 1: title memory in place, read and written by the card where the title has it"
                );
            }
            Some(placed)
        }
        Err((at, why)) => {
            let n = if at == 8 {
                HIGH_REFUSED.fetch_add(1, Ordering::Relaxed) + 1
            } else if at == 13 {
                HIGH_OVERLAP.fetch_add(1, Ordering::Relaxed) + 1
            } else {
                let total = STATS[at].fetch_add(1, Ordering::Relaxed) + 1;
                if limit.is_some() {
                    HIGH_FAILED[at - 3].fetch_add(1, Ordering::Relaxed) + 1
                } else {
                    total
                }
            };
            if n <= 8 || n.is_power_of_two() || limit.is_some() && len >= 8 << 20 {
                tracing::warn!(
                    start = format_args!("{start:#x}"),
                    len,
                    window,
                    why,
                    "renderer port 1: title memory not in place, a copy as before"
                );
            }
            None
        }
    }
}

/// [`place_for`]'s work: the region holding the pages of `[start, start +
/// len)`, opened if none does, and a buffer placed in it. `Err` with the
/// statistic to count and why.
fn place_in(device: &ID3D12Device, start: u64, len: u64, limit: Option<u64>) -> Result<Placed, (usize, String)> {
    if limit.is_some() {
        reap_high_views();
    }
    let at = start & !(K64 - 1);
    let end = start
        .checked_add(len.max(1))
        .and_then(|end| end.checked_next_multiple_of(K64))
        .ok_or_else(|| (3, "range overflows during alignment".to_owned()))?;
    let mut regions = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
    let mut spans = limit.map(|_| HIGH_SPANS.lock().unwrap_or_else(|e| e.into_inner()));
    if let Some(spans) = &mut spans {
        spans.retain(|(_, _, lease)| lease.strong_count() != 0);
        if spans.iter().any(|&(start, stop, _)| start < end && at < stop) {
            return Err((13, "overlapping high placement is still retained by the host".to_owned()));
        }
    }
    let (region, new) = match regions.iter().find(|r| r.start <= at && end <= r.end) {
        Some(region) => (region.clone(), false),
        None => {
            let bytes = end - at;
            if let Some(limit) = limit
                && bytes > limit.saturating_sub(HIGH_BYTES.load(Ordering::Relaxed))
            {
                return Err((8, format!("{bytes:#x} bytes exceed remaining space under VICTORY_PORT_HIGH_MB")));
            }
            (Arc::new(open_region(device, at, end, limit.is_some())?), true)
        }
    };
    let buffer = crate::inplace::place(device, &region.heap, at - region.start, end - at).map_err(|e| (6, format!("no buffer placed in the region: {e}")))?;
    if let Some(spans) = &mut spans {
        let lease = Arc::new(());
        let weak = Arc::downgrade(&lease);
        ResourceRegion::attach(&buffer, &region, lease).map_err(|e| (6, format!("could not retain the region on its buffer: {e}")))?;
        spans.push((at, end, weak));
    }
    if new && region.pin.is_some() {
        PINNED.lock().unwrap_or_else(|e| e.into_inner()).push((region.start, region.end, Arc::downgrade(&region)));
    }
    if new {
        STATS[0].fetch_add(1, Ordering::Relaxed);
        STATS[1].fetch_add(region.end - region.start, Ordering::Relaxed);
        regions.push(region.clone());
        bounds(&regions);
    }
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() } + (start - at);
    Ok(Placed {
        buffer,
        heap: PlacedHeap::Port { _region: region },
        gpu,
        bias: start - at,
    })
}

/// Opens the stretch around `[at, end)` (64 KiB aligned) as a heap through
/// a view of ours of the same pages.
fn open_region(device: &ID3D12Device, at: u64, end: u64, budgeted: bool) -> Result<Region, (usize, String)> {
    let len = (end - at) as usize;
    let (first, bytes, section, offset) = if at >= LOW {
        match cover(at as usize, len) {
            Cover::Run(section, offset) => (at as usize, len, section, offset),
            Cover::None if budgeted && pin_private() && private_committed(at as usize, len) => {
                return open_pinned(device, at, end);
            }
            other if budgeted => return Err((3, refused_section(at, other).to_owned())),
            other => return Err((3, format!("not one stretch of a section: {other:?}"))),
        }
    } else {
        stretch(at as usize, len).ok_or_else(|| (3, format!("not one stretch of a section: {:?}", cover(at as usize, len))))?
    };
    // The whole stretch below 4 GiB (kept to what may be ported: the next buffer
    // in it finds the region made). Above 4 GiB, open only the requested buffer's
    // 64 KiB-aligned range so unused pages of a multi-GB section are not locked.
    let (mut first, mut bytes, mut offset) = (first as u64, bytes as u64, offset);
    if at < LOW {
        if first < LOW && first + bytes > LOW {
            bytes = LOW.saturating_sub(first);
        }
        if bytes > MOST {
            // Only what was asked for.
            offset += at - first;
            (first, bytes) = (at, end - at);
        }
    }
    if bytes > MOST {
        return Err((3, format!("{bytes:#x} bytes, over the most of a region")));
    }
    if first > at || first + bytes < end || offset % K64 != 0 {
        return Err((3, format!("the stretch {first:#x}+{bytes:#x} does not hold it")));
    }
    // SAFETY: the section of a view the title has; the runtime keeps its
    // handle open while a view of it is there, and the range is inside it.
    let view = unsafe { mem::MapViewOfFile(section as _, mem::FILE_MAP_WRITE, (offset >> 32) as u32, offset as u32, bytes as usize) }.Value as usize;
    if view == 0 {
        return Err((5, format!("no view of the stretch: {}", std::io::Error::last_os_error())));
    }
    let unmap = || {
        // SAFETY: our own view, nothing opened on it.
        unsafe { mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS { Value: view as *mut _ }) };
    };
    if !committed(view, bytes as usize) {
        unmap();
        return Err((4, "pages of the stretch are not committed".to_owned()));
    }
    match crate::inplace::open(device, crate::inplace::From::Part(view, bytes as usize)) {
        Ok(heap) => {
            tracing::info!(
                start = format_args!("{first:#x}"),
                bytes,
                section = format_args!("{section:#x}"),
                offset = format_args!("{offset:#x}"),
                view = format_args!("{view:#x}"),
                "renderer port 1: a stretch of the title's graphics memory opened as a host heap through a view of ours"
            );
            let view = budgeted.then(|| {
                HIGH_BYTES.fetch_add(bytes, Ordering::Relaxed);
                HighView { address: view, bytes }
            });
            Ok(Region {
                start: first,
                end: first + bytes,
                heap,
                high_view: view,
                pin: None,
            })
        }
        Err(e) => {
            unmap();
            Err((5, format!("refused by the host: {e}")))
        }
    }
}

/// Opens `[at, end)` (64 KiB aligned) of the title's own private memory as a
/// heap where the title has it ([`pin_private`]).
fn open_pinned(device: &ID3D12Device, at: u64, end: u64) -> Result<Region, (usize, String)> {
    let bytes = end - at;
    match crate::inplace::open(device, crate::inplace::From::Part(at as usize, bytes as usize)) {
        Ok(heap) => {
            HIGH_BYTES.fetch_add(bytes, Ordering::Relaxed);
            tracing::info!(
                start = format_args!("{at:#x}"),
                bytes,
                "renderer port 1B: a listed buffer's own private pages opened as a host heap (the rest of the arena stays watched)"
            );
            Ok(Region { start: at, end, heap, high_view: None, pin: Some(PinBytes(bytes)) })
        }
        Err(e) => Err((5, format!("refused by the host: {e}"))),
    }
}

/// Whether `[at, at + len)` is private memory, committed throughout, in one
/// allocation (what a heap on the title's own pages may be opened on).
fn private_committed(at: usize, len: usize) -> bool {
    let mut here = at;
    let mut base = None;
    while here < at + len {
        // SAFETY: plain data filled in by the query.
        let mut info: mem::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { mem::VirtualQuery(here as *const _, &mut info, size_of_val(&info)) } == 0
            || info.State != mem::MEM_COMMIT
            || info.Type != mem::MEM_PRIVATE
            || *base.get_or_insert(info.AllocationBase as usize) != info.AllocationBase as usize
        {
            return false;
        }
        here = (info.BaseAddress as usize).saturating_add(info.RegionSize);
    }
    true
}

/// Whether every page of `[at, at + len)` is committed.
fn committed(at: usize, len: usize) -> bool {
    let mut here = at;
    while here < at + len {
        // SAFETY: plain data filled in by the query.
        let mut info: mem::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { mem::VirtualQuery(here as *const _, &mut info, size_of_val(&info)) } == 0 || info.State != mem::MEM_COMMIT {
            return false;
        }
        here = (info.BaseAddress as usize).saturating_add(info.RegionSize);
    }
    true
}

fn bounds(regions: &[Arc<Region>]) {
    let lo = regions.iter().map(|r| r.start).min().unwrap_or(0);
    let hi = regions.iter().map(|r| r.end).max().unwrap_or(0);
    BOUNDS[0].store(lo, Ordering::Relaxed);
    BOUNDS[1].store(hi, Ordering::Relaxed);
}

/// The title maps other pages at `[at, at + len)`: the regions over it are
/// forgotten (what is placed in them is let go by the caller). Reports
/// whether a budgeted high region was invalidated.
pub(crate) fn forget(at: usize, len: usize) -> bool {
    let (at, end) = (at as u64, (at as u64).saturating_add(len as u64));
    // Serialize a high remap with a first open that may not have published
    // the new region's bounds yet.
    if !(at >= LOW && high_limit().is_some_and(|limit| limit != 0)) && (BOUNDS[1].load(Ordering::Relaxed) <= at || BOUNDS[0].load(Ordering::Relaxed) >= end) {
        return false;
    }
    let mut regions = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
    let before = regions.len();
    let mut high = false;
    regions.retain(|r| {
        let keep = r.end <= at || r.start >= end;
        high |= !keep && r.high_view.is_some();
        keep
    });
    STATS[7].fetch_add((before - regions.len()) as u64, Ordering::Relaxed);
    bounds(&regions);
    high
}

/// Whether `[at, at + len)` touches ported memory (a quick look).
fn touches(at: usize, len: usize) -> bool {
    let hi = BOUNDS[1].load(Ordering::Relaxed);
    hi != 0 && (at as u64) < hi && (at as u64).saturating_add(len as u64) > BOUNDS[0].load(Ordering::Relaxed)
}

/// A fill of upload memory read `len` bytes at `src` on the CPU.
pub(crate) fn filled(src: usize, len: usize) {
    if touches(src, len) {
        STATS[9].fetch_add(1, Ordering::Relaxed);
        STATS[10].fetch_add(len as u64, Ordering::Relaxed);
    }
}

/// A title buffer copy was done on the CPU.
pub(crate) fn copied(dst: usize, src: usize, len: usize) {
    if touches(dst, len) || touches(src, len) {
        STATS[11].fetch_add(1, Ordering::Relaxed);
        STATS[12].fetch_add(len as u64, Ordering::Relaxed);
    }
}

/// For the frame-rate line: what is in place, and what of ours read or
/// wrote it on the CPU per frame.
pub(crate) fn log(frames: f64) {
    if let Some(limit) = high_limit() {
        reap_high_views();
        tracing::info!(
            live_mib = HIGH_BYTES.load(Ordering::Relaxed) as f64 / (1 << 20) as f64,
            budget_mib = limit >> 20,
            min_kib = high_minimum() >> 10,
            below_min = HIGH_FILTERED[0].load(Ordering::Relaxed),
            gpu_writable = HIGH_FILTERED[1].load(Ordering::Relaxed),
            indirect = HIGH_FILTERED[2].load(Ordering::Relaxed),
            tile_pool = HIGH_FILTERED[3].load(Ordering::Relaxed),
            placed = HIGH_PLACED.load(Ordering::Relaxed),
            over_budget = HIGH_REFUSED.load(Ordering::Relaxed),
            live_overlap = HIGH_OVERLAP.load(Ordering::Relaxed),
            section_refused = HIGH_FAILED[0].load(Ordering::Relaxed),
            section_private = SECTION_FAILED[0].load(Ordering::Relaxed),
            section_multiple = SECTION_FAILED[1].load(Ordering::Relaxed),
            section_discontinuous = SECTION_FAILED[2].load(Ordering::Relaxed),
            section_holes = SECTION_FAILED[3].load(Ordering::Relaxed),
            section_unknown = SECTION_FAILED[4].load(Ordering::Relaxed),
            uncommitted = HIGH_FAILED[1].load(Ordering::Relaxed),
            heap_refused = HIGH_FAILED[2].load(Ordering::Relaxed),
            placement_refused = HIGH_FAILED[3].load(Ordering::Relaxed),
            unlisted = HIGH_UNLISTED.load(Ordering::Relaxed),
            pinned_private = pin_private(),
            pins_let_go = PIN_RELEASES[0].load(Ordering::Relaxed),
            pins_still_held = PIN_RELEASES[1].load(Ordering::Relaxed),
            "renderer port 1B: high buffers in place"
        );
    }
    if !on() && !buffers_on() && high_limit().is_none() {
        return;
    }
    let s: Vec<u64> = STATS.iter().map(|s| s.load(Ordering::Relaxed)).collect();
    let per: Vec<f64> = STATS[9..].iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "renderer port 1: {} regions of the title's graphics memory opened ({} MB), {} title buffers and windows placed in them \
         (no host copy, nothing sent up or fetched back for them); per frame on the CPU: {:.0} fills read out of them ({:.1} KB), {:.1} buffer copies \
         touching them ({:.1} KB); since the start refused: {} not one stretch of a section, {} not committed, {} by the host, {} no buffer; {} regions \
         forgotten (other pages mapped there)",
        s[0],
        s[1] >> 20,
        s[2],
        per[0],
        per[1] / 1024.0,
        per[2],
        per[3] / 1024.0,
        s[3],
        s[4],
        s[5],
        s[6],
        s[7],
    );
}

#[cfg(test)]
mod only_tests {
    #[test]
    fn only_listed_high_buffers_go_in_place() {
        use super::{OnlyEntry, high_listed};
        let none = || None;
        assert!(high_listed(0xd669b0000, 0x5a0_0000, None, none));
        let only = [OnlyEntry::Address(0xd669b0000), OnlyEntry::Address(0xdae15a480)];
        assert!(high_listed(0xd669b0000, 1, Some(&only), none));
        assert!(!high_listed(0xd655df000, 1, Some(&only), none));
        assert!(!high_listed(0, 1, Some(&[]), none));
    }

    #[test]
    fn entries_name_buffers_by_offset_or_size_wherever_the_pool_lies() {
        use super::{OnlyEntry, high_listed};
        assert_eq!(OnlyEntry::parse(" +0x1d5b0000"), Some(OnlyEntry::Offset(0x1d5b0000)));
        assert_eq!(OnlyEntry::parse("=3200000"), Some(OnlyEntry::Size(0x3200000)));
        assert_eq!(OnlyEntry::parse("0xd669b0000"), Some(OnlyEntry::Address(0xd669b0000)));
        assert_eq!(OnlyEntry::parse("+zz"), None);
        let only = [OnlyEntry::Offset(0x1d5b0000), OnlyEntry::Size(0x3200000)];
        // The 90 MB buffer in runs max/t37 and t38: two pools, one offset.
        assert!(high_listed(0xd669b0000, 0x5a0_0000, Some(&only), || Some(0xd49400000)));
        assert!(high_listed(0x166bb0000, 0x5a0_0000, Some(&only), || Some(0x149600000)));
        assert!(!high_listed(0x166bc0000, 0x5a0_0000, Some(&only), || Some(0x149600000)));
        // The 50 MB one by its size, wherever it is.
        assert!(high_listed(0x227e50000, 0x3200000, Some(&only), || None));
    }

    #[test]
    fn nothing_pinned_lets_the_title_go_on_at_once() {
        // No heap stands on these pages: no wait, no settle.
        let began = std::time::Instant::now();
        assert!(!super::pinned(0x7_1234_0000, 0x1_0000));
        assert!(super::release_pins(0x7_1234_0000, 0x1_0000, std::time::Duration::from_secs(5)));
        assert!(began.elapsed() < std::time::Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_port_filters_even_large_writable_and_indirect_buffers() {
        let min = 8 << 20;
        assert_eq!(excluded(min, BufferUse::General, min), None);
        assert_eq!(excluded(min - 1, BufferUse::General, min), Some(0));
        assert_eq!(excluded(min - 1, BufferUse::Writable, min), Some(0));
        assert_eq!(excluded(min * 10, BufferUse::Writable, min), None);
        assert_eq!(excluded(min * 10, BufferUse::Indirect, min), Some(2));
        assert_eq!(excluded(min * 10, BufferUse::TilePool, min), Some(3));
    }

    /// Address classification does not admit windows or spans crossing 4 GiB.
    #[test]
    fn port_eligibility_respects_address_boundary() {
        assert_eq!(wanted(LOW - K64, K64, false, true), on());
        assert!(!wanted(LOW - K64, K64 + 1, false, false));
        assert!(!wanted(LOW, K64, true, false));
        assert!(!wanted(LOW, 0, false, false));
        assert!(!wanted(u64::MAX, 2, false, false));
        assert_eq!(wanted(LOW, K64, false, true), high_limit().is_some_and(|limit| limit != 0));
    }

    /// A stretch of a reserved section, mapped as `xmem` maps physical
    /// pages (views of consecutive pages in turn, committed), is opened
    /// through a view of ours: the card reads the bytes the title's views
    /// show, at the buffer's offset, and its writes show in them; a second
    /// overlapping placement is refused while the first resource is live.
    /// The budget stays charged across unmapping until the last placement dies.
    #[test]
    fn warp_high_section_placement_aliases_title_pages_and_tracks_the_live_budget() {
        let _turn = crate::indirect::tests::warp_turn();
        let Some(device) = crate::inplace::tests::warp() else {
            return;
        };
        if windows::core::Interface::cast::<ID3D12Device13>(&device).is_err() {
            return;
        }
        const K: usize = 64 << 10;
        // SAFETY (the whole test): the section, placeholder and views made
        // here.
        unsafe {
            let process = windows_sys::Win32::System::Threading::GetCurrentProcess();
            let section = mem::CreateFileMappingW(
                windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
                std::ptr::null(),
                mem::PAGE_READWRITE | mem::SEC_RESERVE,
                0,
                8 * K as u32,
                std::ptr::null(),
            );
            assert!(!section.is_null());
            let hole = mem::VirtualAlloc2(
                process,
                std::ptr::null(),
                8 * K,
                mem::MEM_RESERVE | mem::MEM_RESERVE_PLACEHOLDER,
                mem::PAGE_NOACCESS,
                std::ptr::null_mut(),
                0,
            )
            .cast::<u8>();
            assert!(!hole.is_null());
            // Two views, pages 0..3 and 3..8 of the section, in turn.
            mem::VirtualFree(hole.cast(), 3 * K, mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER);
            let mut views = Vec::new();
            for (page, n) in [(0usize, 3usize), (3, 5)] {
                let view = mem::MapViewOfFile3(
                    section,
                    process,
                    hole.add(page * K).cast(),
                    (page * K) as u64,
                    n * K,
                    mem::MEM_REPLACE_PLACEHOLDER,
                    mem::PAGE_READWRITE,
                    std::ptr::null_mut(),
                    0,
                );
                assert!(!view.Value.is_null(), "{}", std::io::Error::last_os_error());
                assert!(!mem::VirtualAlloc(view.Value, n * K, mem::MEM_COMMIT, mem::PAGE_READWRITE).is_null());
                crate::inplace::title_memory_view(view.Value as usize, n * K, section as usize, (page * K) as u64);
                views.push(view);
            }
            let base = hole as u64;
            let (start, len) = (base + K as u64 + 0x40, 5 * K as u64);
            assert!(base >= LOW, "expected a high title address");
            let limit = Some(HIGH_BYTES.load(Ordering::Relaxed) + 6 * K64);
            let placed = place_in(&device, start, len, limit).unwrap_or_else(|e| panic!("not placed: {e:?}"));
            assert_eq!(placed.bias, 0x40);
            let mut rig = crate::inplace::Rig::new(&device).unwrap();
            for (i, b) in std::slice::from_raw_parts_mut(start as *mut u8, len as usize).iter_mut().enumerate() {
                *b = (i * 7 + 3) as u8;
            }
            let got = rig.fetch(&placed.buffer, placed.bias, len as usize).unwrap();
            assert!(
                got == std::slice::from_raw_parts(start as *const u8, len as usize),
                "the card reads the title's bytes, across both views"
            );
            rig.store(&placed.buffer, placed.bias + 3 * K as u64, &[0x5a; 256]).unwrap();
            assert!(
                std::slice::from_raw_parts((start + 3 * K as u64) as *const u8, 256).iter().all(|&b| b == 0x5a),
                "the card's write shows in the title's view"
            );
            assert!(matches!(place_in(&device, base + 6 * K64, 100, limit), Err((13, _))));
            assert!(matches!(place_in(&device, base, 100, limit), Err((8, _))));
            // The title's views may change under the heap.
            forget(base as usize, 8 * K);
            assert_eq!(Some(HIGH_BYTES.load(Ordering::Relaxed)), limit, "live shadows keep the region charged");
            for view in views {
                assert!(
                    mem::UnmapViewOfFile2(process, view, mem::MEM_PRESERVE_PLACEHOLDER) != 0,
                    "the title's own view can be unmapped"
                );
            }
            assert_eq!(rig.fetch(&placed.buffer, placed.bias + 3 * K64, 256).unwrap(), vec![0x5a; 256]);
            let resource = placed.buffer.clone();
            drop(placed);
            assert!(matches!(place_in(&device, start, len, limit), Err((13, _))));
            assert_eq!(Some(HIGH_BYTES.load(Ordering::Relaxed)), limit, "a descriptor's resource keeps the mapping alive");
            drop(resource);
            reap_high_views();
            assert_eq!(HIGH_BYTES.load(Ordering::Relaxed), limit.unwrap() - 6 * K64);
            crate::inplace::views_gone(base as usize, 8 * K);
            mem::VirtualFree(hole.cast(), 0, mem::MEM_RELEASE);
            mem::VirtualFree(hole.add(3 * K).cast(), 0, mem::MEM_RELEASE);
            windows_sys::Win32::Foundation::CloseHandle(section);
        }
    }
}
