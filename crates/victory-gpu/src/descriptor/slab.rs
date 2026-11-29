//! Reads of the views table ([`super::Views`]) that take no lock.
//!
//! Every slot a draw reads through a table, and every record the heaps'
//! records are made from, is looked up in the views table; on 14 recording
//! threads, the records' threads and the title's own at once, all of them
//! took the table's one lock to read it, and a view made or released meanwhile
//! held all of them up. The table is changed under that lock alone (one
//! writer at a time), which also writes here what it changes; readers come
//! here first and to the lock only for what is not here yet.
//!
//! Entries are copied as words behind a sequence number (a seqlock): a
//! reader that finds it changed while it read goes to the lock. Shapes of
//! placed views are only ever added, so they are set once.
//! `VICTORY_VIEWS_LOCK_FREE=0`: every read takes the lock, as before.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering, fence};

use super::{Shape, View};

/// Entries (and shapes) a chunk; chunks are made when first written.
const CHUNK: usize = 1024;
/// Chunks at most: 4 Mi entries, 4 Mi shapes (all [`super::SHAPES`]).
const CHUNKS: usize = 4096;
/// The words of a view (the longest: a placed one, 1 + 1 + 14 + 16).
const WORDS: usize = 32;

/// Whether reads come here first (`VICTORY_VIEWS_LOCK_FREE`, on).
pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_VIEWS_LOCK_FREE").is_none_or(|v| v != "0"))
}

struct Entry {
    /// Odd while the entry is being written.
    seq: AtomicU32,
    /// 0: never written here (the reader asks the lock).
    generation: AtomicU32,
    words: [AtomicU32; WORDS],
}

impl Entry {
    fn new() -> Self {
        Self { seq: AtomicU32::new(0), generation: AtomicU32::new(0), words: std::array::from_fn(|_| AtomicU32::new(0)) }
    }
}

/// A table of chunks made when first written and never freed.
struct Chunks<T> {
    chunks: [AtomicPtr<[T; CHUNK]>; CHUNKS],
}

impl<T> Chunks<T> {
    const fn new() -> Self {
        Self { chunks: [const { AtomicPtr::new(std::ptr::null_mut()) }; CHUNKS] }
    }

    fn get(&self, i: usize) -> Option<&T> {
        let chunk = self.chunks.get(i / CHUNK)?.load(Ordering::Acquire);
        // SAFETY: a published chunk lives for the rest of the run.
        (!chunk.is_null()).then(|| unsafe { &(*chunk)[i % CHUNK] })
    }

    fn get_or_make(&self, i: usize, make: impl Fn() -> T) -> Option<&T> {
        let at = self.chunks.get(i / CHUNK)?;
        let mut chunk = at.load(Ordering::Acquire);
        if chunk.is_null() {
            let made: Box<[T]> = (0..CHUNK).map(|_| make()).collect();
            let made: Box<[T; CHUNK]> = made.try_into().ok()?;
            let made = Box::into_raw(made);
            match at.compare_exchange(std::ptr::null_mut(), made, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => chunk = made,
                Err(other) => {
                    // SAFETY: ours, never published.
                    drop(unsafe { Box::from_raw(made) });
                    chunk = other;
                }
            }
        }
        // SAFETY: as in `get`.
        Some(unsafe { &(*chunk)[i % CHUNK] })
    }
}

static ENTRIES: Chunks<Entry> = Chunks::new();
static SHAPES: Chunks<OnceLock<Shape>> = Chunks::new();

/// Entry `i` now holds `view` at `generation` (under the table's lock).
pub(super) fn set(i: u32, view: &View, generation: u32) {
    let Some(entry) = ENTRIES.get_or_make(i as usize, Entry::new) else {
        return;
    };
    let words = encode(view);
    let seq = entry.seq.load(Ordering::Relaxed);
    entry.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
    fence(Ordering::Release);
    for (to, word) in entry.words.iter().zip(words) {
        to.store(word, Ordering::Relaxed);
    }
    entry.generation.store(generation, Ordering::Relaxed);
    entry.seq.store(seq.wrapping_add(2), Ordering::Release);
}

/// Entry `i`'s generation is now `generation` (under the table's lock).
pub(super) fn set_generation(i: u32, generation: u32) {
    let Some(entry) = ENTRIES.get(i as usize) else {
        return;
    };
    let seq = entry.seq.load(Ordering::Relaxed);
    entry.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
    fence(Ordering::Release);
    entry.generation.store(generation, Ordering::Relaxed);
    entry.seq.store(seq.wrapping_add(2), Ordering::Release);
}

/// The view of entry `i` if its generation is `generation`: `Some(None)` if
/// it is another, `None` if this cannot tell (ask the lock).
pub(super) fn get(i: u32, generation: u32) -> Option<Option<View>> {
    let entry = ENTRIES.get(i as usize)?;
    let seq = entry.seq.load(Ordering::Acquire);
    if seq & 1 != 0 {
        return None;
    }
    let current = entry.generation.load(Ordering::Relaxed);
    let words: [u32; WORDS] = std::array::from_fn(|k| entry.words[k].load(Ordering::Relaxed));
    fence(Ordering::Acquire);
    if current == 0 || entry.seq.load(Ordering::Relaxed) != seq {
        return None;
    }
    if current != generation {
        return Some(None);
    }
    Some(decode(&words))
}

/// Whether entry `i` is still at `generation`; `None` if this cannot tell.
pub(super) fn alive(i: u32, generation: u32) -> Option<bool> {
    let current = ENTRIES.get(i as usize)?.generation.load(Ordering::Acquire);
    (current != 0).then_some(current == generation)
}

/// Shape `at` was added (under the table's lock).
pub(super) fn set_shape(at: u32, shape: Shape) {
    if let Some(slot) = SHAPES.get_or_make(at as usize, OnceLock::new) {
        let _ = slot.set(shape);
    }
}

/// Shape `at`, if it was added here.
pub(super) fn shape(at: u32) -> Option<&'static Shape> {
    SHAPES.get(at as usize)?.get()
}

fn split(x: u64) -> [u32; 2] {
    [x as u32, (x >> 32) as u32]
}

fn join(lo: u32, hi: u32) -> u64 {
    u64::from(lo) | u64::from(hi) << 32
}

fn encode(view: &View) -> [u32; WORDS] {
    let mut w = [0u32; WORDS];
    match view {
        View::Constant(address, size) => {
            w[0] = 0;
            w[1..3].copy_from_slice(&split(*address));
            w[3] = *size;
        }
        View::Shader(resource, desc) => {
            w[0] = 1;
            w[1..3].copy_from_slice(&split(*resource as u64));
            if let Some(desc) = desc {
                w[3] = 1;
                w[4..14].copy_from_slice(desc);
            }
        }
        View::Unordered(resource, counter, desc) => {
            w[0] = 2;
            w[1..3].copy_from_slice(&split(*resource as u64));
            w[3..5].copy_from_slice(&split(*counter as u64));
            if let Some(desc) = desc {
                w[5] = 1;
                w[6..16].copy_from_slice(desc);
            }
        }
        View::Sampler(desc) => {
            w[0] = 3;
            w[1..14].copy_from_slice(desc);
        }
        View::ConsoleSampler(desc) => {
            w[0] = 4;
            w[1..28].copy_from_slice(desc);
        }
        View::Placed(unordered, resource, desc) => {
            w[0] = 5 | u32::from(*unordered) << 8;
            w[1..15].copy_from_slice(resource);
            w[15..31].copy_from_slice(desc);
        }
    }
    w
}

fn decode(w: &[u32; WORDS]) -> Option<View> {
    let array = |from: usize| -> [u32; 10] { std::array::from_fn(|k| w[from + k]) };
    Some(match w[0] & 0xff {
        0 => View::Constant(join(w[1], w[2]), w[3]),
        1 => View::Shader(join(w[1], w[2]) as usize, (w[3] != 0).then(|| array(4))),
        2 => View::Unordered(join(w[1], w[2]) as usize, join(w[3], w[4]) as usize, (w[5] != 0).then(|| array(6))),
        3 => View::Sampler(std::array::from_fn(|k| w[1 + k])),
        4 => View::ConsoleSampler(std::array::from_fn(|k| w[1 + k])),
        5 => View::Placed(w[0] >> 8 != 0, std::array::from_fn(|k| w[1 + k]), std::array::from_fn(|k| w[15 + k])),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views_come_back_as_they_were_put() {
        let views = [
            View::Constant(0x7_ffff_1234_5600, 0x4000),
            View::Shader(0x7ff8_1234_5678, None),
            View::Shader(0x7ff8_1234_5678, Some([1, 2, 3, 4, 5, 6, 7, 8, 9, 10])),
            View::Unordered(0x1000, 0x2000, Some([10; 10])),
            View::Unordered(0x1000, 0, None),
            View::Sampler(std::array::from_fn(|k| k as u32 * 3)),
            View::ConsoleSampler(std::array::from_fn(|k| k as u32 + 100)),
            View::Placed(true, std::array::from_fn(|k| k as u32), std::array::from_fn(|k| 0xffff_0000 | k as u32)),
            View::Placed(false, [7; 14], [9; 16]),
        ];
        for view in views {
            assert_eq!(decode(&encode(&view)), Some(view));
        }
    }

    #[test]
    fn entries_tell_their_generation_or_send_to_the_lock() {
        // (High entries, apart from any the views table itself writes.)
        let i = (CHUNKS - 1) * CHUNK + 5;
        let i = i as u32;
        assert_eq!(get(i, 1), None);
        assert_eq!(alive(i, 1), None);
        let view = View::Shader(0x1234, None);
        set(i, &view, 3);
        assert_eq!(get(i, 3), Some(Some(view.clone())));
        assert_eq!(get(i, 2), Some(None));
        assert_eq!(alive(i, 3), Some(true));
        set_generation(i, 4);
        assert_eq!(get(i, 3), Some(None));
        assert_eq!(alive(i, 3), Some(false));
        // Past the last chunk: the lock.
        assert_eq!(get(u32::MAX, 1), None);
    }

    #[test]
    fn shapes_are_set_once() {
        let at = ((CHUNKS - 1) * CHUNK + 7) as u32;
        assert!(shape(at).is_none());
        let first: Shape = (true, [1; 14], [2; 14]);
        set_shape(at, first);
        set_shape(at, (false, [3; 14], [4; 14]));
        assert_eq!(shape(at), Some(&first));
    }
}
