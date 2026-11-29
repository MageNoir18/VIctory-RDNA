//! Conservative uniformity proofs for values and loop recurrences.

use super::{Const, Module, Op, Term, Tree, V};
use std::collections::HashSet;

pub(super) fn uniform(m: &Module, v: V, memo: &mut [Option<bool>], depth: u32) -> bool {
    match v {
        V::Const(i) => match &m.consts[i as usize].1 {
            Const::Undef => false,
            Const::Aggregate(fields) => {
                fields.iter().all(|&i| uniform(m, V::Const(i), memo, depth))
            }
            _ => true,
        },
        V::Inst(i) if depth != 0 => {
            let i = i as usize;
            if let Some(value) = memo[i] {
                return value;
            }
            let mut same = |v| uniform(m, v, memo, depth - 1);
            let value = match &m.insts[i].op {
                Op::Bin(_, a, b) | Op::Cmp(_, a, b) => same(*a) && same(*b),
                Op::Cast(_, v) | Op::Extract(v, _) => same(*v),
                Op::Select(c, a, b) => same(*c) && same(*a) && same(*b),
                Op::Call(f, args) => {
                    let name = m.funcs[*f as usize].name.as_str();
                    (matches!(
                        name,
                        "dx.op.groupId.i32"
                            | "dx.op.createHandleFromBinding"
                            | "dx.op.createHandle"
                            | "dx.op.createHandleFromHeap"
                            | "dx.op.annotateHandle"
                            | "dx.op.binaryWithTwoOuts.i32"
                    ) || name.starts_with("dx.op.cbufferLoadLegacy.")
                        || name.starts_with("dx.op.getDimensions.")
                        || name.starts_with("dx.op.binary.")
                        || name.starts_with("dx.op.unary.")
                        || name.starts_with("dx.op.tertiary."))
                        && args.iter().copied().all(same)
                }
                _ => false,
            };
            memo[i] = Some(value);
            value
        }
        _ => false,
    }
}

pub(super) struct Loop {
    pub(super) header: usize,
    pub(super) entry: usize,
    pub(super) body: HashSet<usize>,
}

pub(super) struct Control {
    pub(super) tree: Tree,
    pub(super) owner: Vec<usize>,
    pub(super) loops: Vec<Loop>,
    spans: Vec<(usize, usize)>,
    containing: Vec<Vec<usize>>,
    reducible: bool,
}

impl Control {
    pub(super) fn new(m: &Module) -> Self {
        let tree = m.dominator_tree();
        let mut spans = vec![(0, 0); m.blocks.len()];
        let mut sequence = 0;
        let mut work = vec![(0, false)];
        while let Some((b, exit)) = work.pop() {
            if exit {
                spans[b].1 = sequence;
            } else {
                spans[b].0 = sequence;
                sequence += 1;
                work.push((b, true));
                work.extend(tree.children[b].iter().rev().map(|&child| (child, false)));
            }
        }
        let mut owner = vec![usize::MAX; m.insts.len()];
        for &b in &tree.order {
            for &i in m.blocks[b].body.iter().chain(&m.blocks[b].phis) {
                owner[i as usize] = b;
            }
        }
        let mut rank = vec![0; m.blocks.len()];
        for (i, &b) in tree.order.iter().enumerate() {
            rank[b] = i;
        }
        let mut control = Self {
            tree,
            owner,
            loops: Vec::new(),
            spans,
            containing: vec![Vec::new(); m.blocks.len()],
            reducible: true,
        };
        for &header in &control.tree.order {
            let (mut pending, entries): (Vec<_>, Vec<_>) = control.tree.preds[header]
                .iter()
                .copied()
                .partition(|&p| control.dominates(header, p));
            control.reducible &= entries.iter().all(|&p| rank[p] < rank[header]);
            if pending.is_empty() {
                continue;
            }
            let mut body = HashSet::from([header]);
            while let Some(b) = pending.pop() {
                if body.insert(b) {
                    pending.extend(&control.tree.preds[b]);
                }
            }
            for &b in &body {
                control.containing[b].push(header);
            }
            if let [entry] = entries[..]
                && body.iter().all(|&b| control.dominates(header, b))
            {
                control.loops.push(Loop {
                    header,
                    entry,
                    body,
                });
            }
        }
        control
    }

    pub(super) fn dominates(&self, a: usize, b: usize) -> bool {
        self.spans[a].0 <= self.spans[b].0 && self.spans[b].0 < self.spans[a].1
    }

    pub(super) fn available(&self, v: V, block: usize) -> bool {
        match v {
            V::Inst(i) => {
                let owner = self.owner[i as usize];
                owner != usize::MAX && self.dominates(owner, block)
            }
            _ => true,
        }
    }

    // A wave value defined in a loop may come from a different iteration in
    // each lane after the exit reconverges. Within that loop, a dominated
    // use can only see the defining dynamic iteration.
    pub(super) fn same_iteration(&self, from: usize, to: usize) -> bool {
        from == to
            || (self.reducible
                && self.dominates(from, to)
                && self.containing[from]
                    .iter()
                    .all(|header| self.containing[to].contains(header)))
    }

    pub(super) fn uniform_phis(&self, m: &Module) -> Vec<Option<bool>> {
        let mut proven = vec![None; m.insts.len()];
        for lp in &self.loops {
            let mut phis = m.blocks[lp.header].phis.clone();
            while !phis.is_empty() {
                let mut assumed = proven.clone();
                for &i in &phis {
                    assumed[i as usize] = Some(true);
                }
                let mut same = |v| uniform(m, v, &mut assumed, 48);
                let count = phis.len();
                phis.retain(|&i| {
                    let Op::Phi(incoming) = &m.insts[i as usize].op else {
                        unreachable!()
                    };
                    incoming.iter().all(|&(v, _)| same(v))
                });
                if phis.len() != count {
                    continue;
                }
                // A varying exit or backedge can desynchronize otherwise
                // identical recurrences.
                if lp.body.iter().all(|&b| match m.blocks[b].term {
                    Some(Term::CondBr(c, t, f)) if t != f => same(c),
                    _ => true,
                }) {
                    for i in phis {
                        proven[i as usize] = Some(true);
                    }
                }
                break;
            }
        }
        proven
    }
}
