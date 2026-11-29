use super::{Bin, Const, Effect, Module, Op, V, map_operands};
use super::uniformity::{Control, uniform};
use std::collections::{HashMap, VecDeque};

/// A descriptor index made of group-uniform values. Keep the leaves as SSA
/// values, so different reads or different dynamic definitions never match.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Index {
    Value(V),
    Binary(Bin, Box<[Index; 2]>),
    Minimum(u32, V, Box<[Index; 2]>),
}

impl Index {
    fn parse(m: &Module, v: V, depth: u32) -> Self {
        if depth != 0
            && let V::Inst(i) = v
        {
            match &m.insts[i as usize].op {
                Op::Bin(op @ (Bin::Add | Bin::And | Bin::Or | Bin::Shl | Bin::LShr), a, b)
                    if m.int_bits(m.type_of(v)) == Some(32) =>
                {
                    return Self::Binary(
                        *op,
                        Box::new([*a, *b].map(|v| Self::parse(m, v, depth - 1))),
                    );
                }
                Op::Call(f, args) if m.funcs[*f as usize].name == "dx.op.binary.i32" => {
                    if let [code, a, b] = args[..]
                        && m.int_k(code) == Some((32, 40))
                    {
                        return Self::Minimum(
                            *f,
                            code,
                            Box::new([a, b].map(|v| Self::parse(m, v, depth - 1))),
                        );
                    }
                }
                _ => {}
            }
        }
        Self::Value(v)
    }

    fn available(&self, dominates: &impl Fn(V) -> bool) -> bool {
        match self {
            Self::Value(v) => dominates(*v),
            Self::Binary(_, args) | Self::Minimum(_, _, args) => {
                args.iter().all(|arg| arg.available(dominates))
            }
        }
    }

    fn emit(&self, m: &mut Module, b: usize) -> V {
        match self {
            Self::Value(v) => *v,
            Self::Binary(op, args) => {
                let [a, c] = args.each_ref().map(|arg| arg.emit(m, b));
                m.bin(b, *op, a, c)
            }
            Self::Minimum(f, code, args) => {
                let [a, c] = args.each_ref().map(|arg| arg.emit(m, b));
                m.call(b, V::Func(*f), vec![*code, a, c])
            }
        }
    }
}

fn substitute(m: &mut Module, replacements: &HashMap<V, V>) {
    for blk in &mut m.blocks {
        if let Some(super::Term::CondBr(c, t, f)) = blk.term
            && let Some(&v) = replacements.get(&c)
        {
            blk.term = Some(super::Term::CondBr(v, t, f));
        }
        for &i in blk.body.iter().chain(&blk.phis) {
            map_operands(&mut m.insts[i as usize].op, |v| {
                replacements.get(&v).copied().unwrap_or(v)
            });
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
struct Descriptor {
    annotate: u32,
    create: u32,
    code: V,
    annotation_code: V,
    sampler: V,
    nonuniform: V,
    properties: V,
    index: Index,
}

/// Reuse structurally identical handle pairs on disjoint paths. At the new
/// point every path must encounter the same pair, so an untaken path never
/// starts accessing a descriptor it did not name. The index must also be
/// uniform before the split and all its leaves available there.
pub(super) fn descriptors(m: &mut Module) -> bool {
    if m.blocks.is_empty() {
        return false;
    }
    let control = Control::new(m);
    let tree = &control.tree;
    let mut groups = HashMap::<Descriptor, Vec<(usize, u32)>>::new();
    let mut invariant = control.uniform_phis(m);
    let mut blocked = vec![false; m.blocks.len()];
    for &b in &tree.order {
        for &i in &m.blocks[b].body {
            // Stores don't change bound descriptors. A discard can
            // change whether the indexing instruction ever executes.
            blocked[b] |= matches!(&m.insts[i as usize].op,
                Op::Call(f, _) if m.funcs[*f as usize].name == "dx.op.discard");
            if blocked[b] {
                continue;
            }
            let Op::Call(annotate, args) = &m.insts[i as usize].op else {
                continue;
            };
            if m.funcs[*annotate as usize].name != "dx.op.annotateHandle" {
                continue;
            }
            let [annotation_code, V::Inst(h), properties] = args[..] else {
                continue;
            };
            if control.owner[h as usize] != b {
                continue;
            }
            let Op::Call(create, args) = &m.insts[h as usize].op else {
                continue;
            };
            let [code, index, sampler, nonuniform] = args[..] else {
                continue;
            };
            if m.funcs[*create as usize].name != "dx.op.createHandleFromHeap"
                || m.int_k(nonuniform) != Some((1, 0))
                || !uniform(m, index, &mut invariant, 48)
            {
                continue;
            }
            let key = Descriptor {
                annotate: *annotate,
                create: *create,
                code,
                annotation_code,
                sampler,
                nonuniform,
                properties,
                index: Index::parse(m, index, 8),
            };
            groups.entry(key).or_default().push((b, i));
        }
    }

    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by_key(|(_, occurrences)| occurrences[0].1);
    if groups.is_empty() {
        return false;
    }
    let dominates = |a, b| control.dominates(a, b);
    let mut replacements = HashMap::new();
    let mut shared_index = false;
    let mut preheaders = vec![Vec::new(); m.blocks.len()];
    for lp in &control.loops {
        if !matches!(m.blocks[lp.entry].term, Some(super::Term::Br(b)) if b == lp.header) {
            continue;
        }
        let mut b = lp.header;
        while lp.body.contains(&b) {
            preheaders[b].push(lp.entry);
            if blocked[b] {
                break;
            }
            // A conditional body may run zero times. Stay in the prefix
            // every iteration enters before any branch or side effect.
            let Some(super::Term::Br(next)) = m.blocks[b].term else { break };
            if next == b || next == lp.header || !control.dominates(b, next) {
                break;
            }
            b = next;
        }
    }
    for (key, group) in groups {
        let available = |b| key.index.available(&|v| control.available(v, b))
            && [key.code, key.annotation_code, key.sampler, key.nonuniform, key.properties]
                .into_iter().all(|v| control.available(v, b));
        let emit_pair = |m: &mut Module, b| {
            let index = key.index.emit(m, b);
            let handle = m.call(b, V::Func(key.create), vec![key.code, index, key.sampler, key.nonuniform]);
            m.call(b, V::Func(key.annotate), vec![key.annotation_code, handle, key.properties])
        };
        let mut hoisted = HashMap::new();
        for &(block, instruction) in &group {
            if let Some(preheader) = preheaders[block].iter().copied().find(|&b| available(b)) {
                let value = *hoisted.entry(preheader).or_insert_with(|| emit_pair(m, preheader));
                replacements.insert(V::Inst(instruction), value);
            }
        }
        if group.len() < 2 {
            continue;
        }
        let mut anticipated = vec![false; m.blocks.len()];
        let mut queue = VecDeque::new();
        let mut in_group = vec![false; m.blocks.len()];
        for &(b, _) in &group {
            anticipated[b] = true;
            in_group[b] = true;
            queue.push_back(b);
        }
        // Least fixed point. A loop with an exit or cycle avoiding the
        // descriptor does not become anticipated from that cycle alone.
        while let Some(b) = queue.pop_front() {
            for &p in &tree.preds[b] {
                if !anticipated[p]
                    && !blocked[p]
                    && super::successors(m.blocks[p].term)
                        .iter()
                        .all(|&s| anticipated[s])
                {
                    anticipated[p] = true;
                    queue.push_back(p);
                }
            }
        }
        for &b in &tree.order {
            if !anticipated[b] || in_group[b] || !available(b) {
                continue;
            }
            let covered: Vec<_> = group
                .iter()
                .filter(|&&(s, i)| dominates(b, s) && !replacements.contains_key(&V::Inst(i)))
                .collect();
            if covered.len() < 2 {
                continue;
            }
            let annotated = emit_pair(m, b);
            for &&(_, i) in &covered {
                replacements.insert(V::Inst(i), annotated);
            }
        }
        // These paths may skip the descriptor itself. Share only the
        // bounded index math of frequently repeated pairs. The actual
        // heap access stays in its original block.
        if matches!(key.index, Index::Value(_)) {
            continue;
        }
        let remaining: Vec<_> = group
            .iter()
            .copied()
            .filter(|&(_, i)| !replacements.contains_key(&V::Inst(i)))
            .collect();
        if remaining.len() < 3 {
            continue;
        }
        let Some(&common) = tree.order.iter().rev().find(|&&b| {
            !in_group[b] && available(b) && remaining.iter().all(|&(s, _)| dominates(b, s))
        }) else {
            continue;
        };
        let index = key.index.emit(m, common);
        for (_, i) in remaining {
            let Op::Call(_, args) = &m.insts[i as usize].op else {
                unreachable!()
            };
            let V::Inst(h) = args[1] else { unreachable!() };
            let Op::Call(_, args) = &mut m.insts[h as usize].op else {
                unreachable!()
            };
            args[1] = index;
        }
        shared_index = true;
    }
    substitute(m, &replacements);
    shared_index || !replacements.is_empty()
}

/// Join adjacent constant-offset raw SRV reads of the same view within one
/// block and between writes. A raw view bounds each dword individually.
/// Residency/status and structured reads have different rules.
pub(super) fn raw_loads(m: &mut Module) {
    let effects = m.effects();
    let mut components = vec![Some(0u32); m.insts.len()];
    for block in &m.blocks {
        for &i in block.phis.iter().chain(&block.body) {
            match &m.insts[i as usize].op {
                Op::Extract(V::Inst(load), component) if *component < 4 => {
                    if let Some(mask) = &mut components[*load as usize] {
                        *mask |= 1 << component;
                    }
                }
                op => super::for_each_operand(op, |v| {
                    if let V::Inst(i) = v {
                        components[i as usize] = None;
                    }
                }),
            }
        }
    }
    let mut moved = HashMap::new();
    for b in 0..m.blocks.len() {
        let mut reads = HashMap::<(u32, V), (u32, u64, u64)>::new();
        let body = std::mem::take(&mut m.blocks[b].body);
        for &i in &body {
            if m.class(&effects, i) == Effect::Writes {
                reads.clear();
                continue;
            }
            let Op::Call(f, args) = &m.insts[i as usize].op else {
                continue;
            };
            if m.funcs[*f as usize].name != "dx.op.rawBufferLoad.f32" {
                continue;
            }
            let [_, handle, offset, V::Const(element), mask, alignment] = args[..] else {
                continue;
            };
            let (Some((32, offset)), Some((8, mask)), Some((32, 4))) =
                (m.int_k(offset), m.int_k(mask), m.int_k(alignment))
            else {
                continue;
            };
            if !is_srv(m, handle)
                || !matches!(m.consts[element as usize].1, Const::Undef)
                || !offset.is_multiple_of(4)
                || !matches!(mask, 1 | 3 | 7 | 15)
                || !components[i as usize]
                    .is_some_and(|used| used != 0 && u64::from(used) & !mask == 0)
            {
                continue;
            }
            let key = (*f, handle);
            let end = offset + mask.count_ones() as u64 * 4;
            if let Some((first, base, previous)) = reads.get_mut(&key)
                && *previous == offset
                && end - *base <= 16
                && end <= 1u64 << 32
            {
                let width = (end - *base) / 4;
                let mask = m.i8((1 << width) - 1);
                let Op::Call(_, first_args) = &mut m.insts[*first as usize].op else {
                    unreachable!()
                };
                first_args[4] = mask;
                moved.insert(i, (*first, ((offset - *base) / 4) as u32));
                *previous = end;
            } else {
                reads.insert(key, (i, offset, end));
            }
        }
        m.blocks[b].body = body;
    }
    for blk in &m.blocks {
        for &i in &blk.body {
            if let Op::Extract(V::Inst(load), component) = &mut m.insts[i as usize].op
                && let Some(&(base, shift)) = moved.get(load)
            {
                *load = base;
                *component += shift;
            }
        }
    }
}

/// Delete a broadcast when every active lane already has the same value.
/// A prior broadcast proves this within the same active-lane scope.
/// A read of the same SRV dwords in those lanes also gives the same value.
/// Constants and group-uniform values derived from CBVs can cross blocks.
pub(super) fn first_lanes(m: &mut Module) -> bool {
    if m.blocks.is_empty() {
        return false;
    }
    let effects = m.effects();
    let control = Control::new(m);
    let mut invariant = control.uniform_phis(m);
    let mut wave_uniform = vec![false; m.insts.len()];
    let mut last_scope = vec![None; m.blocks.len()];
    let mut next_scope = 0;
    let mut fresh_scope = || { next_scope += 1; next_scope };
    let mut broadcasts = HashMap::<_, u32>::new();
    let mut replacements = HashMap::new();
    for &b in &control.tree.order {
        let mut scope = match control.tree.preds[b].as_slice() {
            &[p] if control.same_iteration(p, b) && match m.blocks[p].term {
                Some(super::Term::Br(_)) => true,
                Some(super::Term::CondBr(c, t, f)) => t == f || uniform(m, c, &mut invariant, 48),
                _ => false,
            } => last_scope[p].unwrap_or_else(&mut fresh_scope),
            _ => fresh_scope(),
        };
        for &i in &m.blocks[b].body {
            let k = i as usize;
            if m.class(&effects, i) == Effect::Writes {
                scope = fresh_scope();
            }
            let mut same = |v| {
                matches!(v, V::Inst(j) if wave_uniform[j as usize]
                    && control.same_iteration(control.owner[j as usize], b))
                    || uniform(m, v, &mut invariant, 48)
            };
            let alike = match &m.insts[k].op {
                Op::Bin(_, a, b) | Op::Cmp(_, a, b) => same(*a) && same(*b),
                Op::Cast(_, v) | Op::Extract(v, _) => same(*v),
                Op::Select(c, a, b) => same(*c) && same(*a) && same(*b),
                Op::Call(f, args) => {
                    let name = m.funcs[*f as usize].name.as_str();
                    match (name, args.as_slice()) {
                        (name, [opcode, v])
                            if name.starts_with("dx.op.waveReadLaneFirst.")
                                && m.int_k(*opcode) == Some((32, 118)) =>
                        {
                            if same(*v) {
                                let v = replacements.get(v).copied().unwrap_or(*v);
                                replacements.insert(V::Inst(i), v);
                            } else if let Some(&prior) = broadcasts.get(&(scope, *v))
                                && control.dominates(control.owner[prior as usize], b)
                            {
                                replacements.insert(V::Inst(i), V::Inst(prior));
                            } else {
                                broadcasts.insert((scope, *v), i);
                            }
                            true
                        }
                        (
                            "dx.op.bufferLoad.f32" | "dx.op.rawBufferLoad.f32",
                            [_, handle, address, rest @ ..],
                        ) => {
                            is_srv(m, *handle)
                                && same(*handle)
                                && same(*address)
                                && rest.iter().all(|&v| matches!(v, V::Const(_)) || same(v))
                        }
                        _ if name == "dx.op.binaryWithTwoOuts.i32"
                            || name.starts_with("dx.op.getDimensions.")
                            || matches!(name, "dx.op.createHandleFromHeap" | "dx.op.annotateHandle")
                            || name.starts_with("dx.op.binary.")
                            || name.starts_with("dx.op.unary.")
                            || name.starts_with("dx.op.tertiary.") =>
                        {
                            args.iter().copied().all(same)
                        }
                        _ => false,
                    }
                }
                _ => false,
            };
            wave_uniform[k] = alike;
        }
        last_scope[b] = Some(scope);
    }
    substitute(m, &replacements);
    !replacements.is_empty()
}

fn is_srv(m: &Module, handle: V) -> bool {
    let V::Inst(id) = handle else { return false };
    let Op::Call(f, args) = &m.insts[id as usize].op else {
        return false;
    };
    if m.funcs[*f as usize].name != "dx.op.annotateHandle" {
        return false;
    }
    let [_, _, V::Const(props)] = args[..] else {
        return false;
    };
    let Const::Aggregate(parts) = &m.consts[props as usize].1 else {
        return false;
    };
    parts
        .first()
        .is_some_and(|&kind| matches!(m.int_k(V::Const(kind)), Some((32, 10 | 11 | 12))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emit::bitcode::{Attr, Term};

    fn function(m: &mut Module, name: &str, args: Vec<super::super::Ty>, opaque: bool) -> V {
        let t = m.int(32);
        let signature = m.func_ty(t, args);
        m.ptr(signature);
        m.function(
            name,
            signature,
            if opaque { None } else { Some(Attr::ReadNone) },
            false,
        )
    }

    #[test]
    fn descriptor_pair_moves_only_to_a_point_that_must_use_it() {
        for skip in [false, true] {
            let mut m = Module::default();
            let i32t = m.int(32);
            let i1t = m.int(1);
            let group = function(&mut m, "dx.op.groupId.i32", vec![i32t; 2], false);
            let create = function(
                &mut m,
                "dx.op.createHandleFromHeap",
                vec![i32t, i32t, i1t, i1t],
                false,
            );
            let annotate = function(&mut m, "dx.op.annotateHandle", vec![i32t; 3], false);
            let sink = function(&mut m, "sink", vec![i32t], true);
            let entry = m.new_block();
            let left = m.new_block();
            let right = m.new_block();
            let right_use = m.new_block();
            let end = m.new_block();
            let k = m.i32(0);
            let offset = m.i32(32);
            let yes = m.bool(false);
            let condition = m.undef(i1t);
            let base = m.call(entry, group, vec![k, k]);
            m.terminate(entry, Term::CondBr(condition, left, right));
            for b in [left, right_use] {
                let index = m.bin(b, Bin::Add, base, offset);
                let h = m.call(b, create, vec![k, index, yes, yes]);
                let h = m.call(b, annotate, vec![k, h, k]);
                m.call(b, sink, vec![h]);
                m.terminate(b, Term::Br(end));
            }
            let next = if skip {
                Term::CondBr(condition, right_use, end)
            } else {
                Term::Br(right_use)
            };
            m.terminate(right, next);
            m.terminate(end, Term::Ret);
            assert_eq!(descriptors(&mut m), !skip);
            assert_eq!(m.blocks[entry].body.len(), if skip { 1 } else { 4 });
        }
    }

    #[test]
    fn loop_handle_moves_to_entry_only_if_the_first_iteration_uses_it() {
        for may_skip in [false, true] {
            let mut m = Module::default();
            let i32t = m.int(32);
            let i1t = m.int(1);
            let create = function(
                &mut m, "dx.op.createHandleFromHeap", vec![i32t, i32t, i1t, i1t], false,
            );
            let annotate = function(&mut m, "dx.op.annotateHandle", vec![i32t; 3], false);
            let sink = function(&mut m, "sink", vec![i32t], true);
            let entry = m.new_block();
            let head = m.new_block();
            let body = m.new_block();
            let exit = m.new_block();
            let code = m.i32(0);
            let slot = m.i32(15);
            let flag = m.bool(false);
            let condition = m.undef(i1t);
            m.terminate(entry, Term::Br(head));
            m.terminate(head, if may_skip { Term::CondBr(condition, body, exit) } else { Term::Br(body) });
            let handle = m.call(body, create, vec![code, slot, flag, flag]);
            let annotated = m.call(body, annotate, vec![code, handle, code]);
            m.call(body, sink, vec![annotated]);
            m.terminate(body, Term::CondBr(condition, head, exit));
            m.terminate(exit, Term::Ret);
            assert_eq!(descriptors(&mut m), !may_skip);
            assert_eq!(m.blocks[entry].body.len(), if may_skip { 0 } else { 2 });
        }
    }

    #[test]
    fn raw_components_coalesce_up_to_but_not_across_a_write() {
        let mut m = Module::default();
        let i32t = m.int(32);
        let i8t = m.int(8);
        let f32t = m.float();
        let ret = m.named_struct("test.load", vec![f32t; 4]);
        let sig = m.func_ty(ret, vec![i32t, i32t, i32t, i32t, i8t, i32t]);
        m.ptr(sig);
        let raw = m.function("dx.op.rawBufferLoad.f32", sig, Some(Attr::ReadOnly), false);
        let fence = function(&mut m, "fence", vec![], true);
        let sink = function(&mut m, "sink", vec![f32t; 3], true);
        let b = m.new_block();
        let k = m.i32(0);
        let u = m.undef(i32t);
        let mask = m.i8(1);
        let align = m.i32(4);
        let second = m.i32(4);
        let third = m.i32(8);
        let property_type = m.named_struct("test.properties", vec![i32t; 2]);
        let kind = m.i32(11);
        let props = m.aggregate(property_type, &[kind, k]);
        let annotate = function(
            &mut m,
            "dx.op.annotateHandle",
            vec![i32t, i32t, property_type],
            false,
        );
        let opcode = m.i32(216);
        let handle = m.call(b, annotate, vec![opcode, k, props]);
        let a = m.call(b, raw, vec![k, handle, k, u, mask, align]);
        let x = m.extract(b, a, 0);
        let c = m.call(b, raw, vec![k, handle, second, u, mask, align]);
        let y = m.extract(b, c, 0);
        m.call(b, fence, vec![]);
        let d = m.call(b, raw, vec![k, handle, third, u, mask, align]);
        let z = m.extract(b, d, 0);
        m.call(b, sink, vec![x, y, z]);
        m.terminate(b, Term::Ret);
        raw_loads(&mut m);
        let V::Inst(y) = y else { panic!() };
        let V::Inst(z) = z else { panic!() };
        assert!(matches!(m.insts[y as usize].op, Op::Extract(base, 1) if base == a));
        assert!(matches!(m.insts[z as usize].op, Op::Extract(base, 0) if base == d));
    }

    #[test]
    fn a_broadcast_proves_uniformity_only_inside_its_lane_scope() {
        let mut m = Module::default();
        let i32t = m.int(32);
        let input = function(&mut m, "input", vec![], false);
        let wave = function(&mut m, "dx.op.waveReadLaneFirst.i32", vec![i32t; 2], true);
        let sink = function(&mut m, "sink", vec![i32t; 2], true);
        let entry = m.new_block();
        let next = m.new_block();
        let k = m.i32(118);
        let input = m.call(entry, input, vec![]);
        let a = m.call(entry, wave, vec![k, input]);
        let nested = m.call(entry, wave, vec![k, a]);
        m.terminate(entry, Term::Br(next));
        let later = m.call(next, wave, vec![k, input]);
        let result = m.call(next, sink, vec![nested, later]);
        m.terminate(next, Term::Ret);
        assert!(first_lanes(&mut m));
        let V::Inst(result) = result else { panic!() };
        assert!(matches!(&m.insts[result as usize].op, Op::Call(_, args) if args == &[a, a]));
    }

    #[test]
    fn induction_is_uniform_until_a_varying_backedge() {
        for varying in [false, true] {
            let mut m = Module::default();
            let i32t = m.int(32);
            let wave = function(&mut m, "dx.op.waveReadLaneFirst.i32", vec![i32t; 2], true);
            let sink = function(&mut m, "sink", vec![i32t], true);
            let entry = m.new_block();
            let header = m.new_block();
            let exit = m.new_block();
            let zero = m.i32(0);
            let one = m.i32(1);
            let opcode = m.i32(118);
            let counter = m.phi(header, i32t);
            let broadcast = m.call(header, wave, vec![opcode, counter]);
            let observed = m.call(header, sink, vec![broadcast]);
            let next = m.bin(header, Bin::Add, counter, one);
            let i1t = m.int(1);
            let cond = if varying { m.undef(i1t) } else { m.cmp(header, 32, next, one) };
            m.set_phi(counter, vec![(zero, entry), (next, header)]);
            m.terminate(entry, Term::Br(header));
            m.terminate(header, Term::CondBr(cond, header, exit));
            m.terminate(exit, Term::Ret);
            assert_eq!(first_lanes(&mut m), !varying);
            let V::Inst(observed) = observed else { unreachable!() };
            assert!(matches!(&m.insts[observed as usize].op, Op::Call(_, args)
                if args == &[if varying { broadcast } else { counter }]));
        }
    }

    #[test]
    fn a_broadcast_result_stays_uniform_in_a_subset_of_the_defining_lanes() {
        let mut m = Module::default();
        let i32t = m.int(32);
        let i1t = m.int(1);
        let input = function(&mut m, "input", vec![], false);
        let wave = function(&mut m, "dx.op.waveReadLaneFirst.i32", vec![i32t; 2], true);
        let sink = function(&mut m, "sink", vec![i32t; 2], true);
        let entry = m.new_block();
        let then = m.new_block();
        let exit = m.new_block();
        let code = m.i32(118);
        let v = m.call(entry, input, vec![]);
        let all = m.call(entry, wave, vec![code, v]);
        let condition = m.undef(i1t);
        m.terminate(entry, Term::CondBr(condition, then, exit));
        let subset = m.call(then, wave, vec![code, v]);
        let redundant = m.call(then, wave, vec![code, all]);
        let used = m.call(then, sink, vec![subset, redundant]);
        m.terminate(then, Term::Br(exit));
        m.terminate(exit, Term::Ret);
        assert!(first_lanes(&mut m));
        let V::Inst(used) = used else { unreachable!() };
        assert!(matches!(&m.insts[used as usize].op, Op::Call(_, args) if args == &[subset, all]));
    }
}
