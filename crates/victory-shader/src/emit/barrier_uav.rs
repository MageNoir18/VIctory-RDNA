//! Per-barrier UAV memory-fence reachability analysis.
//!
//! On the console, `s_barrier` makes prior UAV writes visible to the thread
//! group, so DXIL lowering emits `dx.op.barrier` bit `2` (`UAVMemoryFence`,
//! device/L2 stall `MEMBAR.GL` on NVIDIA) whenever a UAV write could precede
//! the barrier. Checking that per-barrier on the IR CFG instead of per-shader
//! (`writes_uavs`) lets pure-LDS reduction barriers before a final UAV output
//! store emit `1 | 8` (`GroupSync | TGSMFence`) without a device memory stall.

use std::collections::HashSet;

use crate::gfx10::Fields;
use crate::ir::{Inst, Program};

/// Whether `inst` can write or atomically modify a UAV (buffer, image, or
/// global/flat memory).
fn is_uav_write(inst: &Inst) -> bool {
    match inst.fields {
        Fields::Image { .. } | Fields::Buffer { .. } | Fields::Smem { .. } => {
            inst.name().contains("store") || inst.name().contains("atomic")
        }
        Fields::Flat { .. } => {
            let n = inst.name();
            (n.starts_with("global_") && !n.starts_with("global_load_"))
                || (n.starts_with("flat_") && (n.contains("store") || n.contains("atomic")))
        }
        _ => false,
    }
}

fn is_emitted_barrier(inst: &Inst, b: usize, no_barrier: &HashSet<usize>) -> bool {
    matches!(inst.fields, Fields::Sopp { .. })
        && inst.name() == "s_barrier"
        && !no_barrier.contains(&b)
}

/// Returns the set of `(block, inst)` sites of emitted `s_barrier`
/// instructions that are reachable along at least one CFG path from a UAV
/// store/atomic without passing through an intervening emitted `s_barrier`.
pub(super) fn barrier_needs_uav_fence(
    p: &Program,
    no_barrier: &HashSet<usize>,
) -> HashSet<(usize, usize)> {
    let any_uav_write = p.blocks.iter().flat_map(|b| &b.insts).any(is_uav_write);
    if !any_uav_write {
        return HashSet::new();
    }

    let n = p.blocks.len();
    let mut dirty_in = vec![false; n];
    loop {
        let mut changed = false;
        for b in 0..n {
            let mut dirty = dirty_in[b];
            for inst in &p.blocks[b].insts {
                if is_uav_write(inst) {
                    dirty = true;
                } else if is_emitted_barrier(inst, b, no_barrier) {
                    dirty = false;
                }
            }
            if dirty {
                for succ in p.blocks[b].exit.successors() {
                    if succ < n && !dirty_in[succ] {
                        dirty_in[succ] = true;
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }

    let mut needed = HashSet::new();
    for b in 0..n {
        let mut dirty = dirty_in[b];
        for (i, inst) in p.blocks[b].insts.iter().enumerate() {
            if is_uav_write(inst) {
                dirty = true;
            } else if is_emitted_barrier(inst, b, no_barrier) {
                if dirty {
                    needed.insert((b, i));
                }
                dirty = false;
            }
        }
    }
    needed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir;

    const S_BARRIER: u32 = 0xBF8A_0000;
    const S_ENDPGM: u32 = 0xBF81_0000;
    // `buffer_store_dword v0, off, s[0:3], 0` (MUBUF op 0x1C)
    const BUFFER_STORE_DWORD: [u32; 2] = [0xE070_0000, 0x8000_0000];
    const fn s_cbranch_scc1(rel_dwords: i16) -> u32 {
        0xBF85_0000 | (rel_dwords as u16 as u32)
    }
    const fn s_branch(rel_dwords: i16) -> u32 {
        0xBF82_0000 | (rel_dwords as u16 as u32)
    }

    fn build(words: &[u32]) -> Program {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        ir::build(&bytes, false, 4).expect("ir::build")
    }

    #[test]
    fn elides_uav_fence_before_first_write_and_keeps_after_write() {
        let mut w = vec![S_BARRIER];
        w.extend(BUFFER_STORE_DWORD);
        w.push(S_BARRIER);
        w.push(S_BARRIER);
        w.push(S_ENDPGM);
        let p = build(&w);
        let needed = barrier_needs_uav_fence(&p, &HashSet::new());
        let barriers: Vec<(usize, usize)> = p
            .blocks
            .iter()
            .enumerate()
            .flat_map(|(b, blk)| {
                blk.insts
                    .iter()
                    .enumerate()
                    .filter(|(_, inst)| inst.name() == "s_barrier")
                    .map(move |(i, _)| (b, i))
            })
            .collect();
        assert_eq!(barriers.len(), 3);
        assert!(!needed.contains(&barriers[0]));
        assert!(needed.contains(&barriers[1]));
        assert!(!needed.contains(&barriers[2]));
    }

    #[test]
    fn loop_back_edge_propagates_uav_write_to_earlier_barrier() {
        let mut w = vec![0xBE80_0380, S_BARRIER];
        w.extend(BUFFER_STORE_DWORD);
        w.push(s_cbranch_scc1(-4));
        w.push(S_ENDPGM);
        let p = build(&w);
        let needed = barrier_needs_uav_fence(&p, &HashSet::new());
        let barrier = p
            .blocks
            .iter()
            .enumerate()
            .find_map(|(b, blk)| {
                blk.insts
                    .iter()
                    .position(|inst| inst.name() == "s_barrier")
                    .map(|i| (b, i))
            })
            .expect("s_barrier");
        assert!(needed.contains(&barrier), "loop back-edge must fence");
    }

    #[test]
    fn diamond_uav_write_on_one_arm_fences_join_barrier() {
        let mut w = vec![s_cbranch_scc1(2)];
        w.extend(BUFFER_STORE_DWORD);
        w.push(S_BARRIER);
        w.push(S_ENDPGM);
        let p = build(&w);
        let needed = barrier_needs_uav_fence(&p, &HashSet::new());
        assert_eq!(needed.len(), 1);
    }

    #[test]
    fn global_store_without_a_buffer_or_image_write_fences_the_next_barrier() {
        let words = [
            S_BARRIER,
            0xDC70_8000, // global_store_dword v[0:1], v2, off
            0x007D_0200,
            S_BARRIER,
            S_ENDPGM,
        ];
        let p = build(&words);
        assert_eq!(p.blocks[0].insts[1].name(), "global_store_dword");
        assert_eq!(
            barrier_needs_uav_fence(&p, &HashSet::new()),
            HashSet::from([(0, 2)])
        );
    }

    #[test]
    fn no_barrier_block_does_not_clear_dirty_uav_state() {
        let mut w = Vec::new();
        w.extend(BUFFER_STORE_DWORD);
        w.push(s_branch(0));
        w.push(S_BARRIER);
        w.push(s_branch(0));
        w.push(S_BARRIER);
        w.push(S_ENDPGM);
        let p = build(&w);
        let barriers: Vec<(usize, usize)> = p
            .blocks
            .iter()
            .enumerate()
            .flat_map(|(b, blk)| {
                blk.insts
                    .iter()
                    .enumerate()
                    .filter(|(_, inst)| inst.name() == "s_barrier")
                    .map(move |(i, _)| (b, i))
            })
            .collect();
        assert_eq!(barriers.len(), 2);
        let suppressed: HashSet<usize> = [barriers[0].0].into_iter().collect();
        let needed = barrier_needs_uav_fence(&p, &suppressed);
        assert!(!needed.contains(&barriers[0]));
        assert!(needed.contains(&barriers[1]));
    }
}
