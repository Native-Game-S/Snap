//! Control-flow structurisation (decision 0003): the program as one lane
//! runs it, without EXEC.
//!
//! Lane masks (EXEC, compare and carry results, the SGPRs they are saved
//! in) become per-lane booleans ([`Bools`]). A branch on a wave-wide test of
//! a mask (`s_cbranch_execz`, `vccz`, SCC of a mask operation) becomes a
//! branch on the lane's own bit: compiled code only skips work that lanes
//! outside the mask would not change, or tests a value that is the same in
//! every lane, so either way each lane can decide alone. A path-sensitive
//! pass then proves, for each vector instruction, that EXEC holds in every
//! lane that reaches it; what it cannot prove stays as the instruction's
//! guard, a per-lane `if` around it.
//!
//! The control-flow graph keeps its shape and must be reducible (DXIL's
//! only requirement). Helper lanes of a pixel shader count as live: on PC
//! their side effects are dropped too, and what they compute is only read
//! through derivatives.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

use crate::ShaderError;
use crate::gfx10::{Fields, NULL, Operand};
use crate::ir::{EXEC, Exit, Inst, Program, Reg, VCC, Value};

/// A per-lane boolean: a node of [`Bools`]. Equal functions are equal nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Bool(u32);

impl Bool {
    pub const FALSE: Bool = Bool(0);
    pub const TRUE: Bool = Bool(1);
}

/// What a variable of [`Bools`] stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Atom {
    /// The lane's bit of the compare or carry result in this VALU-written
    /// value, before EXEC masking.
    Lane(Value),
    /// An SCC value, the same in every lane.
    Uniform(Value),
    /// A lane mask joined at a block entry, by its low dword's phi.
    Phi(Value),
    /// `s_wqm` result: some lane of the quad is in the source mask.
    Quad(Value),
    /// Pixel-shader helper lane (`WQM(entry_exec) & ~entry_exec` -> `dx.op.isHelperLane.i1`).
    Helper,
    /// A mask the pass cannot see into (loaded, built from scalars, an
    /// EXEC write it does not follow): the lane's bit of the register pair
    /// this value is a dword of.
    Opaque(Value),
    /// A constant mask other than all lanes or none.
    Constant(u64),
}

/// Compact boolean operation that constructed a [`Bool`] node.
///
/// Every operand strictly precedes the node in creation order (`arg.0 < node.0`)
/// and has support contained in the node's ROBDD support, so traversing `expr`
/// is strictly acyclic, SSA-dominance-safe, and semantically identical to the
/// canonical ROBDD on every truth assignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoolOp {
    And(Bool, Bool),
    Or(Bool, Bool),
    Not(Bool),
    Xor(Bool, Bool),
    Ite(Bool, Bool, Bool),
}

/// Reduced ordered binary decision diagrams over [`Atom`]s.
#[derive(Debug, Clone)]
pub struct Bools {
    /// (variable, low, high); nodes 0 and 1 are the constants.
    nodes: Vec<(u32, Bool, Bool)>,
    /// Optional compact DAG expression for each node, parallel to `nodes`.
    expr: Vec<Option<BoolOp>>,
    /// Bitmask of atoms (`v < 128`) in each node's exact ROBDD support.
    support_lo: Vec<u128>,
    /// True when every atom in each node's ROBDD support has `v < 128`.
    support_exact: Vec<bool>,
    unique: Map<(u32, Bool, Bool), Bool>,
    memo: Map<(Bool, Bool, Bool), Bool>,
    atoms: Vec<Atom>,
    /// Reverse-postorder index of the block that defines each atom.
    born: Vec<usize>,
    ids: Map<Atom, u32>,
    overflow: bool,
}

/// The tables below have small integer keys; SipHash dominated run time.
type Map<K, V> = HashMap<K, V, BuildHasherDefault<Fx>>;

/// FxHash's multiply-rotate step.
#[derive(Default)]
struct Fx(u64);

impl Hasher for Fx {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(u64::from(b));
        }
    }

    fn write_u32(&mut self, n: u32) {
        self.write_u64(u64::from(n));
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
}

const TERMINAL: u32 = u32::MAX;
const MAX_NODES: usize = 1 << 21;
/// Case splits [`Bools::meet`] makes before it gives up.
const MAX_MEET: usize = 1 << 16;
/// Conditions [`Meets`] keeps; past that, they are searched anew.
const MAX_MEETS: usize = 1 << 18;

/// What [`Bools::meet`] found out about one [`Bools`], for its later calls:
/// the condition sets proven unsatisfiable by every lane.
#[derive(Debug, Default)]
pub struct Meets {
    none: HashSet<Box<[u32]>, BuildHasherDefault<Fx>>,
}

impl Bools {
    fn new() -> Self {
        Bools {
            nodes: vec![
                (TERMINAL, Bool::FALSE, Bool::FALSE),
                (TERMINAL, Bool::TRUE, Bool::TRUE),
            ],
            expr: vec![None, None],
            support_lo: vec![0, 0],
            support_exact: vec![true, true],
            unique: Map::default(),
            memo: Map::default(),
            atoms: Vec::new(),
            born: Vec::new(),
            ids: Map::default(),
            overflow: false,
        }
    }

    /// The atom tested at the top of `b` and the results when it is false
    /// and true; `None` for the constants.
    pub fn node(&self, b: Bool) -> Option<(Atom, Bool, Bool)> {
        let (v, lo, hi) = self.nodes[b.0 as usize];
        (v != TERMINAL).then(|| (self.atoms[v as usize], lo, hi))
    }

    /// Compact boolean operation that built `b`, if one was recorded.
    pub fn expr(&self, b: Bool) -> Option<BoolOp> {
        self.expr[b.0 as usize]
    }

    /// The atoms `b` depends on, in variable order.
    pub fn support(&self, b: Bool) -> Vec<Atom> {
        let mut vars = self.vars(b);
        vars.sort_unstable();
        vars.into_iter().map(|v| self.atoms[v as usize]).collect()
    }

    fn vars(&self, b: Bool) -> Vec<u32> {
        let (mut seen, mut vars, mut stack) = (Vec::new(), Vec::new(), vec![b]);
        while let Some(b) = stack.pop() {
            let (v, lo, hi) = self.nodes[b.0 as usize];
            if v == TERMINAL || seen.contains(&b) {
                continue;
            }
            seen.push(b);
            if !vars.contains(&v) {
                vars.push(v);
            }
            stack.extend([lo, hi]);
        }
        vars
    }

    fn atom(&mut self, atom: Atom, born: usize) -> Bool {
        let v = *self.ids.entry(atom).or_insert_with(|| {
            self.atoms.push(atom);
            self.born.push(born);
            (self.atoms.len() - 1) as u32
        });
        self.mk(v, Bool::FALSE, Bool::TRUE)
    }

    fn mk(&mut self, v: u32, lo: Bool, hi: Bool) -> Bool {
        if lo == hi {
            return lo;
        }
        if let Some(&b) = self.unique.get(&(v, lo, hi)) {
            return b;
        }
        if self.nodes.len() >= MAX_NODES {
            // The caller fails once it sees `overflow`.
            self.overflow = true;
            return Bool::FALSE;
        }
        let exact = v < 128
            && self.support_exact[lo.0 as usize]
            && self.support_exact[hi.0 as usize];
        let mask = if exact {
            (1u128 << v) | self.support_lo[lo.0 as usize] | self.support_lo[hi.0 as usize]
        } else {
            0
        };
        let b = Bool(self.nodes.len() as u32);
        self.nodes.push((v, lo, hi));
        self.expr.push(None);
        self.support_lo.push(mask);
        self.support_exact.push(exact);
        self.unique.insert((v, lo, hi), b);
        b
    }

    fn is_literal(&self, b: Bool) -> bool {
        matches!(
            self.nodes[b.0 as usize],
            (TERMINAL, _, _) | (_, Bool::FALSE, Bool::TRUE) | (_, Bool::TRUE, Bool::FALSE)
        )
    }

    fn support_subset(&self, sub: Bool, sup: Bool) -> bool {
        if sub == sup || sub == Bool::FALSE || sub == Bool::TRUE {
            return true;
        }
        if self.support_exact[sub.0 as usize] && self.support_exact[sup.0 as usize] {
            return (self.support_lo[sub.0 as usize] & !self.support_lo[sup.0 as usize]) == 0;
        }
        let mut sup_vars = self.vars(sup);
        sup_vars.sort_unstable();
        self.vars(sub)
            .into_iter()
            .all(|v| sup_vars.binary_search(&v).is_ok())
    }

    fn record_expr(&mut self, r: Bool, op: BoolOp) {
        if self.expr[r.0 as usize].is_some() || self.is_literal(r) {
            return;
        }
        let ok = |arg: Bool| {
            arg != Bool::FALSE
                && arg != Bool::TRUE
                && arg.0 < r.0
                && self.support_subset(arg, r)
        };
        let valid = match op {
            BoolOp::Not(a) => ok(a),
            BoolOp::And(a, b) | BoolOp::Or(a, b) | BoolOp::Xor(a, b) => ok(a) && ok(b),
            BoolOp::Ite(f, g, h) => ok(f) && ok(g) && ok(h),
        };
        if valid {
            self.expr[r.0 as usize] = Some(op);
        }
    }

    /// Cofactors of `b` for `v`, which is `b`'s top variable or above it.
    fn split(&self, b: Bool, v: u32) -> (Bool, Bool) {
        match self.nodes[b.0 as usize] {
            (bv, lo, hi) if bv == v => (lo, hi),
            _ => (b, b),
        }
    }

    fn ite(&mut self, f: Bool, g: Bool, h: Bool) -> Bool {
        if f == Bool::TRUE || g == h {
            return g;
        }
        if f == Bool::FALSE {
            return h;
        }
        if (g, h) == (Bool::TRUE, Bool::FALSE) {
            return f;
        }
        if let Some(&r) = self.memo.get(&(f, g, h)) {
            return r;
        }
        let top = |b: Bool| self.nodes[b.0 as usize].0;
        let v = top(f).min(top(g)).min(top(h));
        let ((f0, f1), (g0, g1), (h0, h1)) = (self.split(f, v), self.split(g, v), self.split(h, v));
        let lo = self.ite(f0, g0, h0);
        let hi = self.ite(f1, g1, h1);
        let r = self.mk(v, lo, hi);
        self.memo.insert((f, g, h), r);
        r
    }

    fn and(&mut self, a: Bool, b: Bool) -> Bool {
        let r = self.ite(a, b, Bool::FALSE);
        self.record_expr(r, BoolOp::And(a, b));
        r
    }

    fn or(&mut self, a: Bool, b: Bool) -> Bool {
        let r = self.ite(a, Bool::TRUE, b);
        self.record_expr(r, BoolOp::Or(a, b));
        r
    }

    fn not(&mut self, a: Bool) -> Bool {
        let r = self.ite(a, Bool::FALSE, Bool::TRUE);
        self.record_expr(r, BoolOp::Not(a));
        r
    }

    fn xor(&mut self, a: Bool, b: Bool) -> Bool {
        let nb = self.not(b);
        let r = self.ite(a, nb, b);
        self.record_expr(r, BoolOp::Xor(a, b));
        r
    }

    fn cselect(&mut self, f: Bool, g: Bool, h: Bool) -> Bool {
        match (g, h) {
            (Bool::TRUE, _) => self.or(f, h),
            (_, Bool::FALSE) => self.and(f, g),
            (Bool::FALSE, _) => {
                let nf = self.not(f);
                self.and(nf, h)
            }
            (_, Bool::TRUE) => {
                let nf = self.not(f);
                self.or(nf, g)
            }
            _ => {
                let r = self.ite(f, g, h);
                self.record_expr(r, BoolOp::Ite(f, g, h));
                r
            }
        }
    }

    /// Whether some lane can satisfy every `(b, holds)` of `all` at once:
    /// `b` where `holds`, its negation where not. Yes when the search grows
    /// too large to finish.
    pub fn meet(&self, all: &[(Bool, bool)]) -> bool {
        self.meet_seen(all, &mut Meets::default())
    }

    /// [`Self::meet`], which looks up in `seen` what earlier calls on these
    /// `Bools` found out and adds what it finds. The answer is the one
    /// `meet` gives.
    pub fn meet_seen(&self, all: &[(Bool, bool)], seen: &mut Meets) -> bool {
        self.meet_within(all, MAX_MEET, seen)
    }

    /// [`Self::meet_seen`] with `budget` case splits.
    fn meet_within(&self, all: &[(Bool, bool)], mut budget: usize, seen: &mut Meets) -> bool {
        let mut work = all
            .iter()
            .map(|&(b, holds)| b.0 << 1 | u32::from(holds))
            .collect();
        self.meet_in(0, &mut work, &mut budget, seen)
    }

    /// The search of [`Self::meet`] for the conditions `work[at..]` (a node
    /// doubled, plus one where it must hold), which it takes off `work`.
    ///
    /// The search is a case split on the top variable. Because ROBDDs share
    /// subgraphs across diamond control flow, `seen.none` memoizes condition
    /// sets already proven unsatisfiable so re-entering a shared subproblem
    /// returns `false` in O(1) without re-splitting exponentially; `budget`
    /// bounds only fresh splits. An entry is inserted into `seen.none` only
    /// when both cofactors returned `false` (no budget exhaustion), so every
    /// cached `false` is exact and sound.
    fn meet_in(
        &self,
        at: usize,
        work: &mut Vec<u32>,
        budget: &mut usize,
        seen: &mut Meets,
    ) -> bool {
        // Constants either fail or say nothing.
        let mut kept = at;
        for i in at..work.len() {
            let (b, holds) = (work[i] >> 1, work[i] & 1 != 0);
            if b > Bool::TRUE.0 {
                work[kept] = work[i];
                kept += 1;
            } else if (b == Bool::TRUE.0) != holds {
                work.truncate(at);
                return false;
            }
        }
        work.truncate(kept);
        if kept == at {
            work.truncate(at);
            return true;
        }
        // As a set: neither order nor repeats change the search, and a direct
        // contradiction `(x, false) && (x, true)` fails in O(1) with 0 splits.
        work[at..].sort_unstable();
        let mut end = at + 1;
        for i in at + 1..kept {
            let cur = work[i];
            let prev = work[end - 1];
            if (cur ^ 1) == prev {
                work.truncate(at);
                return false;
            }
            if cur != prev {
                work[end] = cur;
                end += 1;
            }
        }
        work.truncate(end);
        if seen.none.contains(&work[at..]) {
            work.truncate(at);
            return false;
        }
        if *budget == 0 {
            work.truncate(at);
            return true;
        }
        *budget -= 1;
        let top = |code: u32| self.nodes[(code >> 1) as usize].0;
        let v = work[at..].iter().map(|&c| top(c)).min().expect("not empty");
        let mut found = false;
        for value in [false, true] {
            for i in at..end {
                let (lo, hi) = self.split(Bool(work[i] >> 1), v);
                work.push((if value { hi } else { lo }).0 << 1 | work[i] & 1);
            }
            if self.meet_in(end, work, budget, seen) {
                found = true;
                break;
            }
        }
        if !found && seen.none.len() < MAX_MEETS {
            seen.none.insert(work[at..end].into());
        }
        work.truncate(at);
        found
    }

    /// Read-only ROBDD implication check (`a & !b == FALSE`) without creating nodes.
    fn implies_ro(
        &self,
        a: Bool,
        b: Bool,
        memo: &mut Map<(Bool, Bool), bool>,
        budget: &mut usize,
    ) -> Option<bool> {
        if a == Bool::FALSE || b == Bool::TRUE || a == b {
            return Some(true);
        }
        if a == Bool::TRUE || b == Bool::FALSE {
            return Some(false);
        }
        if let Some(&r) = memo.get(&(a, b)) {
            return Some(r);
        }
        if *budget == 0 {
            return None;
        }
        *budget -= 1;
        let top = |x: Bool| self.nodes[x.0 as usize].0;
        let v = top(a).min(top(b));
        let ((a0, a1), (b0, b1)) = (self.split(a, v), self.split(b, v));
        let r = match self.implies_ro(a0, b0, memo, budget)? {
            false => false,
            true => self.implies_ro(a1, b1, memo, budget)?,
        };
        memo.insert((a, b), r);
        Some(r)
    }

    /// Read-only ROBDD disjointness check (`a & b == FALSE`) without creating nodes.
    fn disjoint_ro(
        &self,
        a: Bool,
        b: Bool,
        memo: &mut Map<(Bool, Bool), bool>,
        budget: &mut usize,
    ) -> Option<bool> {
        if a == Bool::FALSE || b == Bool::FALSE {
            return Some(true);
        }
        if a == Bool::TRUE || b == Bool::TRUE || a == b {
            return Some(false);
        }
        if let Some(&r) = memo.get(&(a, b)) {
            return Some(r);
        }
        if *budget == 0 {
            return None;
        }
        *budget -= 1;
        let top = |x: Bool| self.nodes[x.0 as usize].0;
        let v = top(a).min(top(b));
        let ((a0, a1), (b0, b1)) = (self.split(a, v), self.split(b, v));
        let r = match self.disjoint_ro(a0, b0, memo, budget)? {
            false => false,
            true => self.disjoint_ro(a1, b1, memo, budget)?,
        };
        memo.insert((a, b), r);
        Some(r)
    }

    pub(crate) fn implies(&self, a: Bool, b: Bool) -> bool {
        let mut budget = usize::MAX;
        self.implies_ro(a, b, &mut Map::default(), &mut budget)
            .expect("unbounded implies_ro")
    }

    /// `b` with every atom born at reverse-postorder index `from` or later
    /// existentially quantified: what still holds once those are redefined.
    fn forget(&mut self, b: Bool, from: usize, memo: &mut Map<Bool, Bool>) -> Bool {
        let (v, lo, hi) = self.nodes[b.0 as usize];
        if v == TERMINAL {
            return b;
        }
        if let Some(&r) = memo.get(&b) {
            return r;
        }
        let lo = self.forget(lo, from, memo);
        let hi = self.forget(hi, from, memo);
        let r = if self.born[v as usize] >= from {
            self.or(lo, hi)
        } else {
            self.mk(v, lo, hi)
        };
        memo.insert(b, r);
        r
    }

    fn restrict(&mut self, b: Bool, v: u32, value: bool, memo: &mut Map<Bool, Bool>) -> Bool {
        let (bv, lo, hi) = self.nodes[b.0 as usize];
        if bv == TERMINAL || bv > v {
            return b;
        }
        if bv == v {
            return if value { hi } else { lo };
        }
        if let Some(&r) = memo.get(&b) {
            return r;
        }
        let l = self.restrict(lo, v, value, memo);
        let h = self.restrict(hi, v, value, memo);
        let r = self.mk(bv, l, h);
        memo.insert(b, r);
        r
    }

    /// `b` simplified assuming `known` holds in every active lane.
    ///
    /// Preserves exact equivalence with `b` whenever `known` holds, never
    /// introduces atoms outside `support(b)`, and preserves compact [`BoolOp`]
    /// DAGs through simplification.
    fn given(&mut self, b: Bool, known: Bool) -> Bool {
        if b == Bool::FALSE || b == Bool::TRUE || known == Bool::TRUE {
            return b;
        }
        let mut imp_memo = Map::default();
        let mut disj_memo = Map::default();
        let mut simp_memo = Map::default();
        let mut atom_forced = Map::default();
        self.simplify_under(
            b,
            known,
            &mut imp_memo,
            &mut disj_memo,
            &mut simp_memo,
            &mut atom_forced,
        )
    }

    fn simplify_under(
        &mut self,
        b: Bool,
        known: Bool,
        imp_memo: &mut Map<(Bool, Bool), bool>,
        disj_memo: &mut Map<(Bool, Bool), bool>,
        simp_memo: &mut Map<Bool, Bool>,
        atom_forced: &mut Map<u32, Option<bool>>,
    ) -> Bool {
        if b == Bool::FALSE || b == Bool::TRUE {
            return b;
        }
        if let Some(&r) = simp_memo.get(&b) {
            return r;
        }
        const STEP_BUDGET: usize = 4096;
        let mut budget = STEP_BUDGET;
        if self.implies_ro(known, b, imp_memo, &mut budget) == Some(true) {
            simp_memo.insert(b, Bool::TRUE);
            return Bool::TRUE;
        }
        let mut budget = STEP_BUDGET;
        if self.disjoint_ro(known, b, disj_memo, &mut budget) == Some(true) {
            simp_memo.insert(b, Bool::FALSE);
            return Bool::FALSE;
        }
        let r = if let Some(op) = self.expr[b.0 as usize] {
            match op {
                BoolOp::Not(x) => {
                    let x2 = self.simplify_under(
                        x,
                        known,
                        imp_memo,
                        disj_memo,
                        simp_memo,
                        atom_forced,
                    );
                    if x2 == x { b } else { self.not(x2) }
                }
                BoolOp::And(x, y) => {
                    let x2 = self.simplify_under(
                        x,
                        known,
                        imp_memo,
                        disj_memo,
                        simp_memo,
                        atom_forced,
                    );
                    if x2 == Bool::FALSE {
                        Bool::FALSE
                    } else {
                        let y2 = self.simplify_under(
                            y,
                            known,
                            imp_memo,
                            disj_memo,
                            simp_memo,
                            atom_forced,
                        );
                        if x2 == x && y2 == y {
                            b
                        } else {
                            self.and(x2, y2)
                        }
                    }
                }
                BoolOp::Or(x, y) => {
                    let x2 = self.simplify_under(
                        x,
                        known,
                        imp_memo,
                        disj_memo,
                        simp_memo,
                        atom_forced,
                    );
                    if x2 == Bool::TRUE {
                        Bool::TRUE
                    } else {
                        let y2 = self.simplify_under(
                            y,
                            known,
                            imp_memo,
                            disj_memo,
                            simp_memo,
                            atom_forced,
                        );
                        if x2 == x && y2 == y {
                            b
                        } else {
                            self.or(x2, y2)
                        }
                    }
                }
                BoolOp::Xor(x, y) => {
                    let x2 = self.simplify_under(
                        x,
                        known,
                        imp_memo,
                        disj_memo,
                        simp_memo,
                        atom_forced,
                    );
                    let y2 = self.simplify_under(
                        y,
                        known,
                        imp_memo,
                        disj_memo,
                        simp_memo,
                        atom_forced,
                    );
                    if x2 == x && y2 == y {
                        b
                    } else {
                        self.xor(x2, y2)
                    }
                }
                BoolOp::Ite(f, g, h) => {
                    let f2 = self.simplify_under(
                        f,
                        known,
                        imp_memo,
                        disj_memo,
                        simp_memo,
                        atom_forced,
                    );
                    if f2 == Bool::TRUE {
                        self.simplify_under(g, known, imp_memo, disj_memo, simp_memo, atom_forced)
                    } else if f2 == Bool::FALSE {
                        self.simplify_under(h, known, imp_memo, disj_memo, simp_memo, atom_forced)
                    } else {
                        let g2 = self.simplify_under(
                            g,
                            known,
                            imp_memo,
                            disj_memo,
                            simp_memo,
                            atom_forced,
                        );
                        let h2 = self.simplify_under(
                            h,
                            known,
                            imp_memo,
                            disj_memo,
                            simp_memo,
                            atom_forced,
                        );
                        if f2 == f && g2 == g && h2 == h {
                            b
                        } else {
                            self.cselect(f2, g2, h2)
                        }
                    }
                }
            }
        } else if self.is_literal(b) {
            b
        } else {
            // Node built without a `BoolOp` (e.g. from `forget`): restrict atoms forced by `known`.
            let mut cur = b;
            for v in self.vars(b) {
                let forced = if let Some(&f) = atom_forced.get(&v) {
                    f
                } else {
                    let x = self.mk(v, Bool::FALSE, Bool::TRUE);
                    let mut b1 = STEP_BUDGET;
                    let f = if self.implies_ro(known, x, imp_memo, &mut b1) == Some(true) {
                        Some(true)
                    } else {
                        let mut b2 = STEP_BUDGET;
                        if self.disjoint_ro(known, x, disj_memo, &mut b2) == Some(true) {
                            Some(false)
                        } else {
                            None
                        }
                    };
                    atom_forced.insert(v, f);
                    f
                };
                if let Some(val) = forced {
                    cur = self.restrict(cur, v, val, &mut Map::default());
                }
            }
            cur
        };
        simp_memo.insert(b, r);
        r
    }
}

/// How a lane leaves a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneExit {
    Jump(usize),
    /// To `taken` in lanes where `when` holds. A condition over
    /// [`Atom::Uniform`]s only is a uniform branch.
    Branch {
        when: Bool,
        taken: usize,
        not_taken: usize,
    },
    End,
    Indirect,
}

/// A [`Program`] as one lane runs it: same blocks, per-lane branches.
#[derive(Debug, Clone)]
pub struct Structured {
    pub bools: Bools,
    /// Per block.
    pub exits: Vec<LaneExit>,
    /// Per block and instruction: the condition, beyond reaching it, under
    /// which a lane runs a vector instruction; `None` when reaching it is
    /// enough (lanes outside EXEC then never get there, so a VGPR write
    /// needs no old value). Always `None` for scalar instructions.
    pub guards: Vec<Vec<Option<Bool>>>,
    /// Per block: what holds in every lane that enters it (over forward
    /// edges; a loop header forgets what its loop redefines).
    pub reach: Vec<Bool>,
    /// Per block: what holds in every non-demoted lane that enters it
    /// (equals [`Self::reach`] when no block has [`Self::demote_kill`]).
    pub alive: Vec<Bool>,
    /// Per block: for a pixel-shader WQM demote-to-helper branch (`s_andn2` +
    /// `s_cbranch_scc0 L_null` followed by `s_wqm` on the live mask), the
    /// per-lane discard predicate simplified under `reach[b]`. The block's
    /// exit becomes `LaneExit::Jump(not_taken)` so demoted lanes continue as
    /// helper lanes for quad derivatives and quad reads.
    pub demote_kill: Vec<Option<Bool>>,
    /// The lane's bit of each lane-mask value, by its low dword's value.
    pub masks: HashMap<Value, Bool>,
    /// Per `(block, inst_index)` simplified lane mask for mask-reading VALU
    /// instructions (`v_cndmask_b32`, `v_div_fmas_*`, `v_*_co_ci_*`), simplified
    /// under the instruction's active-lane condition (`execs[n][i]` and `cond[n]`).
    pub inst_masks: HashMap<(usize, usize), Bool>,
    /// Exact Wave64 pairs for checking masks at their uses.
    paired_masks: Map<Key, Bool>,
    /// Wave64 masks: low dword's value by the high dword's.
    pub highs: HashMap<Value, Value>,
    /// Masks (low dwords) set only in lanes whose EXEC bit is set where
    /// they are written: every such lane reaches the writing block, so a
    /// ballot there gives the mask as data. No split low dword, as in
    /// `masks`.
    pub active: HashSet<Value>,
    /// Incoming lane boolean per predecessor edge (in block predecessor order)
    /// for each [`Atom::Phi`] id.
    pub phi_masks: HashMap<Value, Vec<Bool>>,
    /// Blocks whose closing branch the whole wave takes together ([`structure_wide`]): its
    /// `when` is still the lane's own bit; the wave goes by all of them.
    pub wide: HashSet<usize>,
    /// Per block closed by a branch on a lane mask: whether the console takes it when some
    /// lane's `when` holds (`true`) or when every lane's does (`false`).
    pub wave_any: Vec<Option<bool>>,
    /// SCC values a mask operation sets when some lane's bit of its result is set, with that
    /// lane bit: as data such an SCC is "some lane of the wave has it".
    pub scc_some: HashMap<Value, Bool>,
}

impl Structured {
    pub(crate) fn mask_bits(&self, low: Value, high: Option<Value>) -> Option<Bool> {
        match high {
            Some(high) => self.paired_masks.get(&(low, high)),
            None => self.masks.get(&low),
        }
        .copied()
    }
}

/// Builds the per-lane form of `program`.
pub fn structure(program: &Program) -> Result<Structured, ShaderError> {
    structure_wide(program, &HashSet::new())
}

/// [`structure`], with the branches that close the blocks of `wide` kept as the console has
/// them: one decision for the whole wave (`s_cbranch_execz` and `vccz`: taken when no lane's
/// bit is set; `execnz` and `vccnz`: when some lane's is; SCC of a mask operation likewise,
/// [`Structured::wave_any`]), which every lane follows. A lane
/// then learns nothing about its own bit from the way it went, so past such a branch EXEC
/// stays a guard on every vector instruction, as it is on the console. For a console wave
/// run as two host waves, which exchange that decision and can then meet (a group barrier)
/// inside the branch.
pub fn structure_wide(program: &Program, wide: &HashSet<usize>) -> Result<Structured, ShaderError> {
    let mut l = Lanes::new(program)?;
    l.wide = wide.clone();
    loop {
        let execs = l.masks_in_order();
        let cond = l.paths()?;
        let (wrong, new_derived) = l.check_joins(&cond);
        if l.b.overflow {
            return Err(TOO_LARGE);
        }
        if wrong.is_empty() && new_derived.is_empty() {
            return l.finish(&execs, &cond);
        }
        l.unresolved.extend(wrong);
        l.derived_phis.extend(new_derived);
        l.reset();
    }
}

/// A lane mask by the values of its low and high dword (both the low one in
/// wave32).
type Key = (Value, Value);

struct Lanes<'a> {
    p: &'a Program,
    order: Vec<usize>,
    /// Reverse-postorder index per block.
    index: Vec<usize>,
    /// Per block, in predecessor order: (block, over its taken edge).
    incoming: Vec<Vec<(usize, bool)>>,
    /// Block and instruction index writing each value.
    defs: Map<Value, (usize, usize)>,
    /// Block and index of each phi value.
    phis: Map<Value, (usize, usize)>,
    /// Mask joins found wrong when resolved to a constant: atoms instead.
    unresolved: HashSet<Value>,
    /// Phi ids whose joins depend on EXEC or VALU results (including along
    /// back edges), carried across resets so their joins stay in `masks`.
    derived_phis: HashSet<Value>,
    b: Bools,
    /// Masks derived from EXEC and VALU results.
    masks: Map<Key, Bool>,
    /// Other values read as masks: constants, uniform selects, opaque ones.
    other: Map<Key, Bool>,
    /// Pairs read as masks that `mask` does not see: carry-ins, and pairs
    /// joins take over back edges.
    seen: Vec<Key>,
    /// For branches: SCC of a mask operation ("some lane is set") as the
    /// lane's own bit.
    scc_lane: Map<Value, Bool>,
    /// Joins resolved to a constant, to check once all edges are known.
    joins: Vec<Join>,
    /// [`Atom::Phi`] joins created in the current pass, resolved in
    /// `check_joins` and exported in `finish`.
    phi_joins: Vec<PhiJoin>,
    phi_join_ids: HashSet<Value>,
    /// Per block: what a lane knows on entry, over forward edges only.
    first: Vec<Bool>,
    /// Per block ending in a branch: when a lane takes it.
    when: Vec<Option<Bool>>,
    /// See [`Structured::active`].
    active: HashSet<Value>,
    /// See [`Structured::wide`].
    wide: HashSet<usize>,
    /// SCC values of [`Self::scc_lane`] that are set when EVERY lane's bit is (`s_cmp_eq` of
    /// two masks: "no lane differs"); the others are set when some lane's is.
    scc_every: HashSet<Value>,
    /// See [`Structured::wave_any`].
    wave_any: Vec<Option<bool>>,
    /// SSA copies of pre-WQM entry EXEC (exact non-helper lane mask at shader entry).
    entry_exec: HashSet<Key>,
    /// SSA lane masks proven to contain zero WQM helper lanes (subsets of `entry_exec`).
    no_helpers: HashSet<Key>,
    /// Whether an `s_wqm` instruction has been observed in the current pass.
    saw_wqm: bool,
    /// Per block: per-lane kill condition for detected PS WQM demote branches.
    demote_kill: Vec<Option<Bool>>,
}

/// A mask join taken as `value` in every lane that reaches `block`: each
/// incoming mask held (or failed) on its edge.
struct Join {
    block: usize,
    /// The phi value naming the join.
    id: Value,
    value: bool,
    derived: bool,
    args: Vec<Key>,
}

/// A mask join represented as [`Atom::Phi`], whose incoming edge masks are
/// resolved once every block (including loop back edges) has been visited.
struct PhiJoin {
    block: usize,
    id: Value,
    derived: bool,
    args: Vec<Key>,
}

struct SopMasks {
    dst: Option<(Key, Bool)>,
    exec: Option<(Key, Bool)>,
    /// Some operand derives from EXEC or a VALU result.
    derived: bool,
    /// For branches: SCC ("result is not zero") per lane.
    scc: Option<Bool>,
}

const MAX_ROUNDS: usize = 256;

impl<'a> Lanes<'a> {
    fn new(p: &'a Program) -> Result<Self, ShaderError> {
        let blocks = &p.blocks;
        let order = crate::ir::reverse_postorder(blocks);
        let mut index = vec![usize::MAX; blocks.len()];
        for (i, &b) in order.iter().enumerate() {
            index[b] = i;
        }
        check_reducible(p, &order, &index)?;
        let mut incoming = vec![Vec::new(); blocks.len()];
        let (mut defs, mut phis) = (Map::default(), Map::default());
        for (b, block) in blocks.iter().enumerate() {
            for (k, s) in block.exit.successors().into_iter().enumerate() {
                incoming[s].push((b, k == 0));
            }
            for (i, phi) in block.phis.iter().enumerate() {
                phis.insert(phi.value, (b, i));
            }
            for (i, inst) in block.insts.iter().enumerate() {
                for &(_, v) in &inst.writes {
                    defs.insert(v, (b, i));
                }
            }
        }
        Ok(Lanes {
            p,
            order,
            index,
            incoming,
            defs,
            phis,
            unresolved: HashSet::new(),
            derived_phis: HashSet::new(),
            b: Bools::new(),
            masks: Map::default(),
            other: Map::default(),
            seen: Vec::new(),
            scc_lane: Map::default(),
            joins: Vec::new(),
            phi_joins: Vec::new(),
            phi_join_ids: HashSet::new(),
            first: vec![Bool::FALSE; blocks.len()],
            when: vec![None; blocks.len()],
            active: HashSet::new(),
            wide: HashSet::new(),
            scc_every: HashSet::new(),
            wave_any: vec![None; blocks.len()],
            entry_exec: HashSet::new(),
            no_helpers: HashSet::new(),
            saw_wqm: false,
            demote_kill: vec![None; blocks.len()],
        })
    }

    fn reset(&mut self) {
        self.b = Bools::new();
        self.masks.clear();
        self.other.clear();
        self.seen.clear();
        self.scc_lane.clear();
        self.scc_every.clear();
        self.wave_any.fill(None);
        self.joins.clear();
        self.phi_joins.clear();
        self.phi_join_ids.clear();
        self.first.fill(Bool::FALSE);
        self.when.fill(None);
        self.active.clear();
        self.entry_exec.clear();
        self.no_helpers.clear();
        self.saw_wqm = false;
        self.demote_kill.fill(None);
    }

    /// Lane masks, branch conditions and forward-edge knowledge, block by
    /// block in reverse postorder; returns EXEC at each instruction reading it.
    fn masks_in_order(&mut self) -> Vec<Vec<Option<Bool>>> {
        let p = self.p;
        let input = |reg| p.inputs.iter().find(|i| i.0 == reg).map(|i| i.1);
        if let Some(lo) = input(Reg::S(EXEC)) {
            let hi = if p.wave64 {
                input(Reg::S(EXEC + 1)).unwrap_or(lo)
            } else {
                lo
            };
            self.masks.insert((lo, hi), Bool::TRUE);
            self.entry_exec.insert((lo, hi));
            self.no_helpers.insert((lo, hi));
            self.active.insert(lo);
        }
        let mut execs: Vec<Vec<Option<Bool>>> =
            p.blocks.iter().map(|b| vec![None; b.insts.len()]).collect();
        for n in 0..self.order.len() {
            let b = self.order[n];
            let mut c = if n == 0 { Bool::TRUE } else { Bool::FALSE };
            for k in 0..self.incoming[b].len() {
                let (q, taken) = self.incoming[b][k];
                if self.index[q] < n {
                    let e = self.edge(self.first[q], q, taken);
                    c = self.b.or(c, e);
                }
            }
            self.first[b] = c;
            // EXEC joined at the block's entry holds the lanes that arrive.
            for phi in &p.blocks[b].phis {
                if phi.reg == Reg::S(EXEC) {
                    self.active.insert(phi.value);
                }
            }
            // EXEC where known in this block (read or written so far).
            let mut now = None;
            for (i, inst) in p.blocks[b].insts.iter().enumerate() {
                if inst.read(Reg::S(EXEC)).is_some() {
                    let e = self.exec(inst);
                    execs[b][i] = Some(e);
                    now = Some(e);
                }
                self.step(inst, now);
                if let Some(k) = self.key(|r| inst.write(r), EXEC) {
                    now = self.masks.get(&k).or(self.other.get(&k)).copied();
                }
            }
            if let Exit::Branch { .. } = p.blocks[b].exit
                && let Some(last) = p.blocks[b].insts.last()
            {
                if let Some(kill) = self.detect_demote(b, last) {
                    self.demote_kill[b] = Some(kill);
                    self.when[b] = Some(Bool::FALSE);
                } else {
                    self.when[b] = Some(self.branch(last));
                    self.wave_any[b] = self.wave_kind(last);
                }
            }
        }
        execs
    }

    /// `c` narrowed by the branch at the end of `q` towards one successor.
    fn edge(&mut self, c: Bool, q: usize, taken: bool) -> Bool {
        if self.wide.contains(&q) {
            // the wave's decision: it says nothing about this lane's own bit
            return c;
        }
        match self.when[q] {
            Some(w) if taken => self.b.and(c, w),
            Some(w) => {
                let nw = self.b.not(w);
                self.b.and(c, nw)
            }
            None => c,
        }
    }

    /// Joins whose constant fails on some edge, and joins that need another
    /// pass because a later edge turned out to derive from EXEC or VALU.
    fn check_joins(&mut self, cond: &[Bool]) -> (Vec<Value>, Vec<Value>) {
        let mut wrong = Vec::new();
        let mut new_derived = Vec::new();
        let mut seen_derived = HashSet::new();
        let mut j = 0;
        let mut p = 0;
        // Checking an argument can resolve another join; it is checked too.
        while j < self.joins.len() || p < self.phi_joins.len() {
            while j < self.joins.len() {
                let (block, id, value, was_derived) = (
                    self.joins[j].block,
                    self.joins[j].id,
                    self.joins[j].value,
                    self.joins[j].derived,
                );
                let mut failed = false;
                for (n, a) in self.joins[j].args.clone().into_iter().enumerate() {
                    let (q, taken) = self.incoming[block][n];
                    let e = self.edge(cond[q], q, taken);
                    let (mut m, d) = self.mask(a);
                    if !was_derived
                        && d
                        && !self.derived_phis.contains(&id)
                        && seen_derived.insert(id)
                    {
                        new_derived.push(id);
                    }
                    if !value {
                        m = self.b.not(m);
                    }
                    if !failed && !self.b.implies(e, m) {
                        wrong.push(id);
                        failed = true;
                    }
                }
                j += 1;
            }
            while p < self.phi_joins.len() {
                let (id, was_derived) = (self.phi_joins[p].id, self.phi_joins[p].derived);
                for a in self.phi_joins[p].args.clone() {
                    let (_, d) = self.mask(a);
                    if !was_derived
                        && d
                        && !self.derived_phis.contains(&id)
                        && seen_derived.insert(id)
                    {
                        new_derived.push(id);
                    }
                }
                p += 1;
            }
        }
        (wrong, new_derived)
    }

    fn finish(
        mut self,
        execs: &[Vec<Option<Bool>>],
        cond: &[Bool],
    ) -> Result<Structured, ShaderError> {
        let phi_joins = std::mem::take(&mut self.phi_joins);
        let mut phi_masks = HashMap::with_capacity(phi_joins.len());
        for pj in phi_joins {
            let incoming: Vec<Bool> = pj
                .args
                .into_iter()
                .enumerate()
                .map(|(n, a)| {
                    let (q, taken) = self.incoming[pj.block][n];
                    let e = self.edge(cond[q], q, taken);
                    let m = self.mask(a).0;
                    self.b.given(m, e)
                })
                .collect();
            phi_masks.insert(pj.id, incoming);
        }
        let alive = self.alive(cond)?;
        let blocks = &self.p.blocks;
        let b = &mut self.b;
        let guards = blocks
            .iter()
            .enumerate()
            .map(|(n, block)| {
                block
                    .insts
                    .iter()
                    .zip(&execs[n])
                    .map(|(inst, exec)| match (exec, &inst.fields) {
                        (None, _)
                        | (_, Fields::Sop { .. } | Fields::Sopp { .. } | Fields::Smem { .. }) => {
                            None
                        }
                        (&Some(e), _) if b.implies(cond[n], e) => None,
                        (&Some(e), _) => Some(b.given(e, cond[n])),
                    })
                    .collect()
            })
            .collect();
        let demote_kill: Vec<Option<Bool>> = self
            .demote_kill
            .iter()
            .enumerate()
            .map(|(n, k)| k.map(|kb| b.given(kb, alive[n])))
            .collect();
        let exits = blocks
            .iter()
            .enumerate()
            .map(|(n, block)| match block.exit {
                Exit::Jump(t) => LaneExit::Jump(t),
                Exit::End => LaneExit::End,
                Exit::Indirect => LaneExit::Indirect,
                Exit::Branch { taken, not_taken } => {
                    if self.demote_kill[n].is_some() {
                        LaneExit::Jump(not_taken)
                    } else {
                        LaneExit::Branch {
                            when: b.given(self.when[n].unwrap_or(Bool::FALSE), cond[n]),
                            taken,
                            not_taken,
                        }
                    }
                }
            })
            .collect();
        // Exports go by low dword. A low dword read with two high dwords
        // (one rewritten alone) names no one mask: it is left out, so
        // lowering refuses what reads it instead of taking the other
        // pair's lanes 32-63. Not where the low dword holds a number: see
        // the shortcut in `mask`.
        let (mut high, mut split) = (Map::default(), HashSet::new());
        let keys = self.masks.keys().chain(self.other.keys());
        for &(lo, hi) in keys.chain(&self.seen) {
            if *high.entry(lo).or_insert(hi) != hi {
                split.insert(lo);
            }
        }
        self.masks.retain(|k, _| !split.contains(&k.0));
        self.active.retain(|lo| !split.contains(lo));
        let masks: HashMap<Value, Bool> = self.masks.iter().map(|(&(lo, _), &m)| (lo, m)).collect();
        let mut inst_masks = HashMap::new();
        for (n, block) in blocks.iter().enumerate() {
            for (i, inst) in block.insts.iter().enumerate() {
                let Fields::Valu(v) = &inst.fields else {
                    continue;
                };
                let name = inst.name();
                let mv = if name == "v_cndmask_b32" || name.contains("_co_ci_") {
                    match v.src.get(2) {
                        Some(&Operand::Scalar { code, .. }) if code != NULL => {
                            inst.read(Reg::S(code))
                        }
                        _ => None,
                    }
                } else if matches!(name, "v_div_fmas_f32" | "v_div_fmas_f64") {
                    inst.read(Reg::S(VCC))
                } else {
                    None
                };
                let Some(&m) = mv.and_then(|val| masks.get(&val)) else {
                    continue;
                };
                let mut simp = m;
                if let Some(e) = execs[n][i] {
                    simp = self.b.given(simp, e);
                }
                simp = self.b.given(simp, cond[n]);
                if simp != m {
                    inst_masks.insert((n, i), simp);
                }
            }
        }
        if self.b.overflow {
            return Err(TOO_LARGE);
        }
        Ok(Structured {
            masks,
            inst_masks,
            highs: self
                .masks
                .keys()
                .filter(|(lo, hi)| lo != hi)
                .map(|&(lo, hi)| (hi, lo))
                .collect(),
            paired_masks: if self.p.wave64 { self.masks } else { Map::default() },
            active: self.active,
            wide: self.wide,
            wave_any: self.wave_any,
            scc_some: self
                .scc_lane
                .iter()
                .filter(|(scc, _)| !self.scc_every.contains(scc))
                .map(|(&scc, &m)| (scc, m))
                .collect(),
            phi_masks,
            bools: self.b,
            exits,
            guards,
            reach: cond.to_vec(),
            alive,
            demote_kill,
        })
    }

    fn key(&self, value: impl Fn(Reg) -> Option<Value>, code: u8) -> Option<Key> {
        let lo = value(Reg::S(code))?;
        let hi = if self.p.wave64 {
            value(Reg::S(code + 1))?
        } else {
            lo
        };
        Some((lo, hi))
    }

    fn born(&self, v: Value) -> usize {
        match (self.defs.get(&v), self.phis.get(&v)) {
            (Some(&(b, _)), _) | (_, Some(&(b, _))) => self.index[b],
            _ => 0,
        }
    }

    fn exec(&mut self, inst: &Inst) -> Bool {
        match self.key(|r| inst.read(r), EXEC) {
            Some(k) => self.mask(k).0,
            None => Bool::TRUE,
        }
    }

    /// The mask a value pair holds, and whether it derives from EXEC or a
    /// VALU result.
    fn mask(&mut self, k: Key) -> (Bool, bool) {
        if let Some(&m) = self.masks.get(&k) {
            return (m, true);
        }
        if let Some(&m) = self.other.get(&k) {
            return (m, false);
        }
        let p = self.p;
        let (m, derived) = match self.join(k) {
            Some(join) => join,
            None => {
                let (lo, hi) = (self.defs.get(&k.0).copied(), self.defs.get(&k.1).copied());
                let def = |d: Option<(usize, usize)>| d.map(|(b, i)| &p.blocks[b].insts[i]);
                let m = match (lo, hi) {
                    (Some(at), Some(hi)) if at == hi => def(lo)
                        .and_then(|i| self.sop(i))
                        .and_then(|r| r.dst)
                        .map(|d| d.1),
                    _ => None,
                };
                // What an EXEC write the pass does not follow leaves there.
                let exec_write = |d: Option<(usize, usize)>, v: Value| {
                    def(d).is_some_and(|i| {
                        i.write(Reg::S(EXEC)) == Some(v) || i.write(Reg::S(EXEC + 1)) == Some(v)
                    })
                };
                let derived = exec_write(lo, k.0) || exec_write(hi, k.1);
                // shortcut: the atom names the pair by its low dword, and
                // lowering takes the high dword written beside it. For halves
                // written apart (two `s_mov_b32`) lanes 32-63 are wrong unless
                // lowering has no value for the low dword (EXEC, compares)
                // and refuses. Give the atom both dwords when such code
                // turns up.
                let m = m.unwrap_or_else(|| {
                    let born = self.born(k.0);
                    self.b.atom(Atom::Opaque(k.0), born)
                });
                (m, derived)
            }
        };
        let cache = if derived {
            &mut self.masks
        } else {
            &mut self.other
        };
        cache.insert(k, m);
        (m, derived)
    }

    /// A mask joined by phis at a block entry, and whether a mask coming in
    /// on a forward edge derives from EXEC or a VALU result. Where every
    /// lane arriving so far has the incoming mask set (or clear), the join
    /// is that constant, for a lane can only read it after arriving.
    fn join(&mut self, k: Key) -> Option<(Bool, bool)> {
        let p = self.p;
        let (lo, hi) = (self.phis.get(&k.0).copied(), self.phis.get(&k.1).copied());
        let block = match (lo, hi) {
            (Some((a, _)), Some((b, _))) if a != b => return None,
            (Some((b, _)), _) | (_, Some((b, _))) => b,
            _ => return None,
        };
        let target = &p.blocks[block];
        let arg = |phi: Option<(usize, usize)>, own: Value, n: usize| {
            phi.map_or(own, |(_, i)| target.phis[i].args[n])
        };
        let args: Vec<Key> = (0..target.preds.len())
            .map(|n| (arg(lo, k.0, n), arg(hi, k.1, n)))
            .collect();
        let id = lo.map_or(k.1, |_| k.0);
        let mut derived = self.derived_phis.contains(&id);
        // (edge condition, mask) per forward edge; back edges come later.
        let mut forward = Vec::new();
        for (n, &a) in args.iter().enumerate() {
            let (q, taken) = self.incoming[block][n];
            if self.index[q] < self.index[block] {
                let (m, d) = self.mask(a);
                derived |= d;
                let e = self.edge(self.first[q], q, taken);
                forward.push((e, m));
            } else {
                self.seen.push(a);
            }
        }
        if forward.len() == args.len()
            && let Some(&(_, m)) = forward.first()
            && forward.iter().all(|f| f.1 == m)
        {
            return Some((m, derived));
        }
        if !self.unresolved.contains(&id) {
            for value in [true, false] {
                let b = &mut self.b;
                let holds = forward.iter().all(|&(e, m)| {
                    let m = if value { m } else { b.not(m) };
                    b.implies(e, m)
                });
                if holds {
                    self.joins.push(Join {
                        block,
                        id,
                        value,
                        derived,
                        args,
                    });
                    let m = if value { Bool::TRUE } else { Bool::FALSE };
                    return Some((m, derived));
                }
            }
        }
        // If an earlier `PhiJoin` in the same block has identical incoming
        // masks on every forward edge and identical back-edge definitions
        // (e.g. a waterfall loop's `todo` register and `EXEC` both updated by
        // the same `s_*_wrexec_*` instruction), both phis hold the exact same
        // lane mask on every iteration by induction: reuse its `Atom::Phi`.
        let n_pj = self.phi_joins.len();
        for idx in 0..n_pj {
            if self.phi_joins[idx].block != block || self.phi_joins[idx].args.len() != args.len() {
                continue;
            }
            let pj_id = self.phi_joins[idx].id;
            let pj_derived = self.phi_joins[idx].derived;
            let pj_args = self.phi_joins[idx].args.clone();
            // Check back-edges first (read-only borrow of `self.defs`).
            let mut same = true;
            for (n, &a) in args.iter().enumerate() {
                let (q, _) = self.incoming[block][n];
                if self.index[q] < self.index[block] {
                    continue;
                }
                let b = pj_args[n];
                if a == b {
                    continue;
                }
                let ok = match (self.defs.get(&a.0), self.defs.get(&b.0)) {
                    (Some(&(ba, ia)), Some(&(bb, ib)))
                        if (ba, ia) == (bb, ib)
                            && p.blocks[ba].insts[ia].name().contains("_wrexec_") =>
                    {
                        !p.wave64
                            || (self.defs.get(&a.1) == Some(&(ba, ia))
                                && self.defs.get(&b.1) == Some(&(ba, ia)))
                    }
                    _ => false,
                };
                if !ok {
                    same = false;
                    break;
                }
            }
            if !same {
                continue;
            }
            let mut fi = 0usize;
            for n in 0..args.len() {
                let (q, _) = self.incoming[block][n];
                if self.index[q] < self.index[block] {
                    let (_, fm) = forward[fi];
                    fi += 1;
                    if self.mask(pj_args[n]).0 != fm {
                        same = false;
                        break;
                    }
                }
            }
            if same {
                if self.active.contains(&pj_id) {
                    self.active.insert(id);
                }
                let born = self.index[block];
                return Some((self.b.atom(Atom::Phi(pj_id), born), derived || pj_derived));
            }
        }
        if self.phi_join_ids.insert(id) {
            self.phi_joins.push(PhiJoin {
                block,
                id,
                derived,
                args,
            });
        }
        let born = self.index[block];
        Some((self.b.atom(Atom::Phi(id), born), derived))
    }

    fn operand(&mut self, inst: &Inst, op: &Operand) -> Option<(Bool, bool)> {
        let wave64 = self.p.wave64;
        let constant = |b: &mut Bools, v: u64| {
            let v = if wave64 { v } else { v & 0xFFFF_FFFF };
            match v {
                0 => Bool::FALSE,
                _ if v == u64::MAX >> (32 * u8::from(!wave64)) => Bool::TRUE,
                _ => b.atom(Atom::Constant(v), 0),
            }
        };
        Some(match *op {
            Operand::Scalar { code, .. } if code != NULL => {
                let k = self.key(|r| inst.read(r), code)?;
                self.mask(k)
            }
            Operand::Const(c @ 128..=208) => {
                let v = if c <= 192 {
                    i64::from(c) - 128
                } else {
                    192 - i64::from(c)
                };
                (constant(&mut self.b, v as u64), false)
            }
            Operand::Literal(x) => (constant(&mut self.b, u64::from(x)), false),
            _ => return None,
        })
    }

    /// Lane-mask meaning of a lane-width scalar operation.
    fn sop(&mut self, inst: &Inst) -> Option<SopMasks> {
        let Fields::Sop { dst, src, .. } = &inst.fields else {
            return None;
        };
        let width = if self.p.wave64 { "_b64" } else { "_b32" };
        let op = inst.name().strip_prefix("s_")?.strip_suffix(width)?;
        let dst = match dst {
            Some(Operand::Scalar { code, .. }) if *code != NULL => {
                self.key(|r| inst.write(r), *code)
            }
            _ => None,
        };
        let exec_out = self.key(|r| inst.write(r), EXEC);
        let (save, f) = match (op.strip_suffix("_saveexec"), op.strip_suffix("_wrexec")) {
            (Some(f), _) => (Some(true), f),
            (_, Some(f)) => (Some(false), f),
            _ => (None, op),
        };
        let mut derived = exec_out.is_some() || save.is_some();
        let src_key = |n: usize, l: &Self| -> Option<Key> {
            let Operand::Scalar { code, .. } = *src.get(n)? else {
                return None;
            };
            (code != NULL).then(|| l.key(|r| inst.read(r), code))?
        };
        let mut arg = |n: usize, l: &mut Self| {
            let (m, d) = l.operand(inst, src.get(n)?)?;
            derived |= d;
            Some(m)
        };
        if let Some(saveexec) = save {
            let k0 = src_key(0, self);
            let k_exec_in = self.key(|r| inst.read(r), EXEC);
            let s = arg(0, self)?;
            let exec = self.exec(inst);
            let new = self.combine(f, s, exec)?;
            let saved = if saveexec { exec } else { new };
            if saveexec
                && let Some(d) = dst
                && let Some(ke) = k_exec_in
            {
                if self.entry_exec.contains(&ke) {
                    self.entry_exec.insert(d);
                    self.no_helpers.insert(d);
                } else if self.no_helpers.contains(&ke) {
                    self.no_helpers.insert(d);
                }
            }
            let new_no_helpers = match f {
                "and" => {
                    k0.is_some_and(|k| self.no_helpers.contains(&k))
                        || k_exec_in.is_some_and(|k| self.no_helpers.contains(&k))
                }
                "andn2" => k0.is_some_and(|k| self.no_helpers.contains(&k)),
                "andn1" => k_exec_in.is_some_and(|k| self.no_helpers.contains(&k)),
                _ => false,
            };
            if new_no_helpers {
                if let Some(e) = exec_out {
                    self.no_helpers.insert(e);
                }
                if !saveexec && let Some(d) = dst {
                    self.no_helpers.insert(d);
                }
            }
            return Some(SopMasks {
                dst: dst.map(|d| (d, saved)),
                exec: exec_out.map(|e| (e, new)),
                derived,
                scc: Some(new),
            });
        }
        let k0 = src_key(0, self);
        let k1 = src_key(1, self);
        let (result, scc) = match op {
            "mov" => {
                let m = arg(0, self)?;
                if let Some(k) = k0 {
                    if self.entry_exec.contains(&k) {
                        for out in dst.into_iter().chain(exec_out) {
                            self.entry_exec.insert(out);
                            self.no_helpers.insert(out);
                        }
                    } else if self.no_helpers.contains(&k) {
                        for out in dst.into_iter().chain(exec_out) {
                            self.no_helpers.insert(out);
                        }
                    }
                }
                (m, None)
            }
            "not" => {
                let a = arg(0, self)?;
                let r = self.b.not(a);
                (r, Some(r))
            }
            "wqm" => {
                self.saw_wqm = true;
                let _a = arg(0, self)?;
                let _lo = dst.or(exec_out)?.0;
                // Whole-quad mode activates every lane in any live 2x2 quad (including
                // helper lanes demoted by `dx.op.discard`). Lowering already treats
                // quad expansion as true (`Atom::Quad(_) => true`), while exports and
                // side-effecting ops keep their own post-WQM `s_and exec, live` masks
                // and `no_helpers` stays unset here so `Atom::Helper` detection works.
                (Bool::TRUE, Some(Bool::TRUE))
            }
            "cselect" => {
                let (a, c) = (arg(0, self)?, arg(1, self)?);
                let scc = inst.read(Reg::Scc)?;
                if self.clear_after_loop(scc) {
                    (c, None)
                } else {
                    let born = self.born(scc);
                    let u = self.b.atom(Atom::Uniform(scc), born);
                    (self.b.cselect(u, a, c), None)
                }
            }
            "andn2"
                if self.saw_wqm
                    && k1.is_some_and(|k| self.entry_exec.contains(&k))
                    && !k0.is_some_and(|k| self.no_helpers.contains(&k)) =>
            {
                // Post-WQM `a & ~entry_exec` isolates active WQM helper lanes (`a & Helper`)
                // instead of folding to `Bool::FALSE` via `WQM(TRUE) == TRUE`.
                let (a, _c) = (arg(0, self)?, arg(1, self)?);
                let h = self.b.atom(Atom::Helper, 0);
                let r = self.b.and(a, h);
                (r, Some(r))
            }
            "andn1"
                if self.saw_wqm
                    && k0.is_some_and(|k| self.entry_exec.contains(&k))
                    && !k1.is_some_and(|k| self.no_helpers.contains(&k)) =>
            {
                let (_a, c) = (arg(0, self)?, arg(1, self)?);
                let h = self.b.atom(Atom::Helper, 0);
                let r = self.b.and(c, h);
                (r, Some(r))
            }
            _ => {
                let (a, c) = (arg(0, self)?, arg(1, self)?);
                let r = self.combine(op, a, c)?;
                let res_no_helpers = match op {
                    "and" => {
                        k0.is_some_and(|k| self.no_helpers.contains(&k))
                            || k1.is_some_and(|k| self.no_helpers.contains(&k))
                    }
                    "andn2" => k0.is_some_and(|k| self.no_helpers.contains(&k)),
                    "andn1" => k1.is_some_and(|k| self.no_helpers.contains(&k)),
                    _ => false,
                };
                if res_no_helpers {
                    for out in dst.into_iter().chain(exec_out) {
                        self.no_helpers.insert(out);
                    }
                }
                (r, Some(r))
            }
        };
        Some(SopMasks {
            dst: dst.map(|d| (d, result)),
            exec: exec_out.map(|e| (e, result)),
            derived,
            scc,
        })
    }

    /// Whether SCC value `scc` is clear wherever it is read: the instruction before an
    /// `s_cbranch_execnz` that closes a loop wrote it as "the EXEC it leaves is not
    /// empty" (`s_andn2_wrexec`, say), and the wave leaves `do { .. } while (EXEC)`
    /// with EXEC empty. A read inside the loop or behind another way out of it sees a
    /// join of this value, not the value itself.
    fn clear_after_loop(&self, scc: Value) -> bool {
        let Some(&(b, i)) = self.defs.get(&scc) else {
            return false;
        };
        let block = &self.p.blocks[b];
        let (Some(writer), Some(last)) = (block.insts.get(i), block.insts.last()) else {
            return false;
        };
        let exec = writer.write(Reg::S(EXEC));
        let back = match block.exit {
            Exit::Branch { taken, .. } => self.index[taken] <= self.index[b],
            _ => false,
        };
        back && i + 2 == block.insts.len()
            && exec.is_some()
            && last.name() == "s_cbranch_execnz"
            && last.read(Reg::S(EXEC)) == exec
            && (!self.p.wave64 || last.read(Reg::S(EXEC + 1)) == writer.write(Reg::S(EXEC + 1)))
    }

    fn combine(&mut self, f: &str, a: Bool, c: Bool) -> Option<Bool> {
        let b = &mut self.b;
        Some(match f {
            "and" => b.and(a, c),
            "or" => b.or(a, c),
            "xor" => b.xor(a, c),
            "andn2" => {
                let nc = b.not(c);
                b.and(a, nc)
            }
            "orn2" => {
                let nc = b.not(c);
                b.or(a, nc)
            }
            "andn1" => {
                let na = b.not(a);
                b.and(na, c)
            }
            "orn1" => {
                let na = b.not(a);
                b.or(na, c)
            }
            "nand" => {
                let r = b.and(a, c);
                b.not(r)
            }
            "nor" => {
                let r = b.or(a, c);
                b.not(r)
            }
            "xnor" => {
                let r = b.xor(a, c);
                b.not(r)
            }
            _ => return None,
        })
    }

    /// Records the masks `inst` defines; `exec` is EXEC there, if known.
    fn step(&mut self, inst: &Inst, exec: Option<Bool>) {
        let name = inst.name();
        match &inst.fields {
            Fields::Sop { src, .. } => {
                let mut takes_mask = false;
                for s in src {
                    if let Operand::Scalar { code, .. } = *s
                        && code != NULL
                        && let Some(k) = self.key(|r| inst.read(r), code)
                    {
                        let phi = self.phis.contains_key(&k.0) || self.phis.contains_key(&k.1);
                        takes_mask |= self.masks.contains_key(&k) || phi && self.mask(k).1;
                    }
                }
                let touches_exec =
                    inst.write(Reg::S(EXEC)).is_some() || inst.read(Reg::S(EXEC)).is_some();
                if (takes_mask || touches_exec)
                    && let Some(r) = self.sop(inst).filter(|r| r.derived)
                {
                    for (k, m) in r.dst.into_iter().chain(r.exec) {
                        self.masks.insert(k, m);
                        // EXEC itself holds the lanes that run here.
                        if r.exec.is_some_and(|e| e.0 == k)
                            || exec.is_some_and(|e| self.b.implies(m, e))
                        {
                            self.active.insert(k.0);
                        }
                    }
                    if let (Some(scc), Some(m)) = (inst.write(Reg::Scc), r.scc) {
                        self.scc_lane.insert(scc, m);
                    }
                }
                // `s_cmp_eq/lg` of a mask: "no lane differs" per lane.
                let width = if self.p.wave64 { "64" } else { "32" };
                if takes_mask
                    && let (Some(rest), Some(scc)) =
                        (name.strip_prefix("s_cmp_"), inst.write(Reg::Scc))
                    && rest
                        .strip_suffix(width)
                        .is_some_and(|r| r == "eq_u" || r == "lg_u")
                    && let [a, c] = &src[..]
                    && let (Some((a, _)), Some((c, _))) =
                        (self.operand(inst, a), self.operand(inst, c))
                {
                    let ne = self.b.xor(a, c);
                    let m = if rest.starts_with("eq") {
                        self.b.not(ne)
                    } else {
                        ne
                    };
                    self.scc_lane.insert(scc, m);
                    if rest.starts_with("eq") {
                        self.scc_every.insert(scc);
                    }
                }
                // `s_bcnt1` of a mask every running lane sees alike (EXEC under a scalar
                // condition, or EXEC itself): its SCC, "some lane is set", is each lane's own
                // bit. A branch on it then reads no ballot.
                if takes_mask
                    && name.starts_with("s_bcnt1_i32_b")
                    && let Some(scc) = inst.write(Reg::Scc)
                    && let [a] = &src[..]
                    && let Some((m, true)) = self.operand(inst, a)
                {
                    let e = exec.unwrap_or(Bool::TRUE);
                    let own = self.b.given(m, e);
                    if self.b.implies(m, e)
                        && self.b.support(own).iter().all(|a| matches!(a, Atom::Uniform(_)))
                    {
                        self.scc_lane.insert(scc, own);
                    }
                }
            }
            Fields::Valu(v) => {
                let exec = self.exec(inst);
                let lane = |l: &mut Self, k: Key| {
                    let born = l.born(k.0);
                    let a = l.b.atom(Atom::Lane(k.0), born);
                    let m = l.b.and(exec, a);
                    l.masks.insert(k, m);
                    l.active.insert(k.0);
                };
                // A select reads a mask nothing else may: a join of compare
                // results is resolved here, as for EXEC. A carry-in is only
                // recorded for `finish`: resolving its join would turn a
                // refusal into a per-lane phi, wrong after a divergent branch.
                if (name == "v_cndmask_b32" || name.contains("_co_ci_"))
                    && let Some(&Operand::Scalar { code, .. }) = v.src.get(2)
                    && code != NULL
                    && let Some(k) = self.key(|r| inst.read(r), code)
                {
                    if name == "v_cndmask_b32" {
                        self.mask(k);
                    } else {
                        self.seen.push(k);
                    }
                }
                if matches!(name, "v_div_fmas_f32" | "v_div_fmas_f64")
                    && let Some(k) = self.key(|r| inst.read(r), VCC)
                {
                    self.mask(k);
                }
                if name.starts_with("v_cmpx") {
                    if let Some(k) = self.key(|r| inst.write(r), EXEC) {
                        lane(self, k);
                    }
                } else {
                    let compare = v.dst.filter(|_| name.starts_with("v_cmp"));
                    for op in compare.iter().chain(&v.carry) {
                        if let Operand::Scalar { code, .. } = *op
                            && let Some(k) = self.key(|r| inst.write(r), code)
                        {
                            lane(self, k);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// The per-lane condition under which a block's closing branch is taken.
    /// How the console decides the branch `inst` on a lane mask, in terms of the lanes' own
    /// `when` ([`Self::branch`]): taken when some lane's holds (`true`) or when every lane's
    /// does (`false`). `execnz`/`vccnz` ask for some set bit, `execz`/`vccz` for none; SCC
    /// of a mask operation is "some lane's bit is set", SCC of `s_cmp_eq` of two masks is
    /// "every lane's is" ([`Self::scc_every`]), and `scc0` branches on the opposite. None
    /// for a branch on a scalar condition.
    fn wave_kind(&self, inst: &Inst) -> Option<bool> {
        match inst.name() {
            "s_cbranch_execnz" | "s_cbranch_vccnz" => Some(true),
            "s_cbranch_execz" | "s_cbranch_vccz" => Some(false),
            n @ ("s_cbranch_scc0" | "s_cbranch_scc1") => {
                let scc = inst.read(Reg::Scc)?;
                self.scc_lane.get(&scc)?;
                // set: SCC is 1 when some lane's bit is set (every lane's, for a compare)
                let every = self.scc_every.contains(&scc);
                Some((n == "s_cbranch_scc1") != every)
            }
            _ => None,
        }
    }

    fn branch(&mut self, inst: &Inst) -> Bool {
        let exec = self.exec(inst);
        match inst.name() {
            "s_cbranch_execz" => self.b.not(exec),
            "s_cbranch_execnz" => exec,
            n @ ("s_cbranch_vccz" | "s_cbranch_vccnz") => {
                let vcc = match self.key(|r| inst.read(r), VCC) {
                    Some(k) => self.mask(k).0,
                    None => Bool::FALSE,
                };
                let any = self.b.and(vcc, exec);
                if n.ends_with("nz") {
                    any
                } else {
                    self.b.not(any)
                }
            }
            n => {
                let Some(scc) = inst.read(Reg::Scc) else {
                    return Bool::FALSE;
                };
                let set = match self.scc_lane.get(&scc) {
                    Some(&m) => m,
                    None => {
                        let born = self.born(scc);
                        self.b.atom(Atom::Uniform(scc), born)
                    }
                };
                if n == "s_cbranch_scc1" {
                    set
                } else {
                    self.b.not(set)
                }
            }
        }
    }

    /// True when `b` is a dead-wave pixel-shader null-export exit block
    /// (`exp null done` + `s_endpgm`, with only scalar setup and no side effects).
    fn is_null_export_exit(&self, b: usize) -> bool {
        let tb = &self.p.blocks[b];
        if tb.exit != Exit::End {
            return false;
        }
        let mut saw_null_done = false;
        for inst in &tb.insts {
            match inst.fields {
                Fields::Sop { .. } | Fields::Sopp { .. } => {}
                Fields::Exp {
                    target: 9,
                    done: true,
                    ..
                } => saw_null_done = true,
                _ => return false,
            }
        }
        saw_null_done
    }

    /// True when `not_taken` restores WQM from `live_key` before any vector
    /// or memory work (`s_wqm_b64`/`s_wqm_b32` reading `live_key`, allowing
    /// leading scalar moves such as unspilled lane saves).
    fn starts_with_wqm_of(&self, not_taken: usize, from: usize, live_key: Key) -> bool {
        let nb = &self.p.blocks[not_taken];
        let map_phi = |v: Value| {
            nb.preds
                .iter()
                .position(|&q| q == from)
                .and_then(|pi| {
                    nb.phis
                        .iter()
                        .find(|phi| phi.args.get(pi) == Some(&v))
                        .map(|phi| phi.value)
                })
                .unwrap_or(v)
        };
        let mut aliases = vec![(map_phi(live_key.0), map_phi(live_key.1))];
        let wqm_name = if self.p.wave64 { "s_wqm_b64" } else { "s_wqm_b32" };
        let mov_name = if self.p.wave64 { "s_mov_b64" } else { "s_mov_b32" };
        for inst in &nb.insts {
            match &inst.fields {
                Fields::Sopp { .. } => {}
                Fields::Sop { dst, src, .. } => {
                    if inst.name() == wqm_name {
                        if let Some(Operand::Scalar { code, .. }) = src.first()
                            && *code != NULL
                            && let Some(k) = self.key(|r| inst.read(r), *code)
                            && aliases.contains(&k)
                        {
                            return true;
                        }
                    } else if inst.name() == mov_name {
                        if let (
                            Some(Operand::Scalar { code: d, .. }),
                            Some(Operand::Scalar { code: s, .. }),
                        ) = (dst.as_ref(), src.first())
                            && *d != NULL
                            && *s != NULL
                            && let (Some(dk), Some(sk)) = (
                                self.key(|r| inst.write(r), *d),
                                self.key(|r| inst.read(r), *s),
                            )
                            && aliases.contains(&sk)
                            && !aliases.contains(&dk)
                        {
                            aliases.push(dk);
                        }
                    }
                }
                _ => break,
            }
        }
        false
    }

    /// Detects a pixel-shader WQM demote-to-helper branch at the end of `b`:
    /// `s_andn2_b{64,32} s[live], s[live], exec; s_cbranch_scc0 L_null`
    /// where `L_null` is an `exp null done; s_endpgm` block and `not_taken`
    /// immediately re-expands `s[live]` via `s_wqm_b{64,32}`.
    ///
    /// On RDNA2 this branch only exits when EVERY lane in the wave is dead;
    /// individually discarded lanes stay active in `not_taken` as WQM helper
    /// lanes so `ddx`/`ddy`, `Sample`, and `QuadReadLaneAt` see valid neighbor
    /// values across 2x2 quads. Returning `Some(!live)` tells lowering to emit
    /// inline `dx.op.discard(!live)` and fall through unconditionally.
    fn detect_demote(&mut self, b: usize, last: &Inst) -> Option<Bool> {
        if self.wide.contains(&b) || last.name() != "s_cbranch_scc0" {
            return None;
        }
        let Exit::Branch { taken, not_taken } = self.p.blocks[b].exit else {
            return None;
        };
        if taken == not_taken {
            return None;
        }
        let scc = last.read(Reg::Scc)?;
        if self.scc_every.contains(&scc) {
            return None;
        }
        let &live = self.scc_lane.get(&scc)?;
        let &(db, di) = self.defs.get(&scc)?;
        if db != b {
            return None;
        }
        let writer = &self.p.blocks[b].insts[di];
        let andn2 = if self.p.wave64 { "s_andn2_b64" } else { "s_andn2_b32" };
        if writer.name() != andn2 {
            return None;
        }
        let Fields::Sop {
            dst: Some(Operand::Scalar { code: dst_code, .. }),
            ..
        } = &writer.fields
        else {
            return None;
        };
        if *dst_code == NULL {
            return None;
        }
        let live_key = self.key(|r| writer.write(r), *dst_code)?;
        if !self.is_null_export_exit(taken) || !self.starts_with_wqm_of(not_taken, b, live_key) {
            return None;
        }
        Some(self.b.not(live))
    }

    /// What a non-demoted lane knows on entering each block, to a fixpoint.
    /// Identical to `cond` when no block has `demote_kill`.
    fn alive(&mut self, cond: &[Bool]) -> Result<Vec<Bool>, ShaderError> {
        if self.demote_kill.iter().all(Option::is_none) {
            return Ok(cond.to_vec());
        }
        let n = self.p.blocks.len();
        let mut alive = vec![Bool::FALSE; n];
        if let Some(&entry) = self.order.first() {
            alive[entry] = Bool::TRUE;
        }
        for _ in 0..MAX_ROUNDS {
            let mut changed = false;
            for i in 1..self.order.len() {
                let s = self.order[i];
                let mut c = Bool::FALSE;
                for k in 0..self.incoming[s].len() {
                    let (q, taken) = self.incoming[s][k];
                    let mut e = self.edge(alive[q], q, taken);
                    if !taken
                        && let Some(kill) = self.demote_kill[q]
                    {
                        let keep = self.b.not(kill);
                        e = self.b.and(e, keep);
                    }
                    if i <= self.index[q] {
                        e = self.b.forget(e, i, &mut Map::default());
                    }
                    c = self.b.or(c, e);
                }
                if c != alive[s] {
                    alive[s] = c;
                    changed = true;
                }
            }
            if self.b.overflow {
                return Err(TOO_LARGE);
            }
            if !changed {
                return Ok(alive);
            }
        }
        Err(ShaderError::Isa {
            offset: 0,
            reason: "lane conditions do not settle",
        })
    }

    /// What a lane knows on entering each block, to a fixpoint. A loop
    /// header forgets what the back edge says about atoms the loop redefines.
    fn paths(&mut self) -> Result<Vec<Bool>, ShaderError> {
        let n = self.p.blocks.len();
        let mut cond = vec![Bool::FALSE; n];
        if let Some(&entry) = self.order.first() {
            cond[entry] = Bool::TRUE;
        }
        for _ in 0..MAX_ROUNDS {
            let mut changed = false;
            for i in 1..self.order.len() {
                let s = self.order[i];
                let mut c = Bool::FALSE;
                for k in 0..self.incoming[s].len() {
                    let (q, taken) = self.incoming[s][k];
                    let mut e = self.edge(cond[q], q, taken);
                    if i <= self.index[q] {
                        e = self.b.forget(e, i, &mut Map::default());
                    }
                    c = self.b.or(c, e);
                }
                if c != cond[s] {
                    cond[s] = c;
                    changed = true;
                }
            }
            if self.b.overflow {
                return Err(TOO_LARGE);
            }
            if !changed {
                return Ok(cond);
            }
        }
        Err(ShaderError::Isa {
            offset: 0,
            reason: "lane conditions do not settle",
        })
    }
}

const TOO_LARGE: ShaderError = ShaderError::Isa {
    offset: 0,
    reason: "lane conditions too large",
};

/// `ir::build` splits irreducible loops; checked again because everything
/// here assumes a reducible graph.
fn check_reducible(p: &Program, order: &[usize], index: &[usize]) -> Result<(), ShaderError> {
    match crate::ir::irreducible_edge(&p.blocks, order, index) {
        Some((from, _)) => Err(ShaderError::Unsupported {
            offset: p.blocks[from].offset,
            what: "irreducible control flow",
        }),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir;

    const S_ENDPGM: u32 = 0xBF81_0000;

    fn build(words: &[u32], wave64: bool) -> Program {
        let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        ir::build(&code, wave64, 256).unwrap()
    }

    fn guarded(s: &Structured) -> usize {
        s.guards.iter().flatten().filter(|g| g.is_some()).count()
    }

    /// The search of [`Bools::meet`] with every case split made anew, as it
    /// was before [`Meets`].
    fn meet_anew(b: &Bools, mut all: Vec<(Bool, bool)>, budget: &mut usize) -> bool {
        let fails = |&(b, holds): &(Bool, bool)| b == if holds { Bool::FALSE } else { Bool::TRUE };
        if all.iter().any(fails) {
            return false;
        }
        all.retain(|&(b, _)| b != Bool::FALSE && b != Bool::TRUE);
        if all.is_empty() || *budget == 0 {
            return true;
        }
        *budget -= 1;
        let top = |x: Bool| b.nodes[x.0 as usize].0;
        let v = all.iter().map(|&(x, _)| top(x)).min().expect("not empty");
        [false, true].into_iter().any(|value| {
            let next = all
                .iter()
                .map(|&(x, holds)| {
                    let (lo, hi) = b.split(x, v);
                    (if value { hi } else { lo }, holds)
                })
                .collect();
            meet_anew(b, next, budget)
        })
    }

    #[test]
    fn a_search_that_remembers_answers_as_one_made_anew() {
        // Functions of 12 variables put together at random, and conditions
        // of two to five of them (repeats and constants among them), under
        // budgets that run out early, late and never: the answer, and where
        // no lane is found the budget left, are those of the search that
        // remembers nothing; with what one `Meets` gathered over all of
        // them, and with an empty one.
        let mut b = Bools::new();
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut random = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        let mut f: Vec<Bool> = (0..12).map(|i| b.atom(Atom::Constant(i + 2), 0)).collect();
        f.extend([Bool::FALSE, Bool::TRUE]);
        for _ in 0..120 {
            let (x, y) = (f[random(f.len())], f[random(f.len())]);
            let made = match random(4) {
                0 => b.and(x, y),
                1 => b.or(x, y),
                2 => b.xor(x, y),
                _ => b.not(x),
            };
            f.push(made);
        }
        let mut seen = Meets::default();
        let (mut none, mut some, mut gave_up) = (0, 0, 0);
        for _ in 0..1500 {
            let all: Vec<(Bool, bool)> = (0..2 + random(4))
                .map(|_| (f[random(f.len())], random(2) == 0))
                .collect();
            let exact = meet_anew(&b, all.clone(), &mut usize::MAX.clone());
            for budget in [0, 1, 2, 3, 5, 9, 20, 60, 250, 1000, MAX_MEET] {
                let mut left = budget;
                let anew = meet_anew(&b, all.clone(), &mut left);
                for fresh in [false, true] {
                    let mut empty = Meets::default();
                    let seen = if fresh { &mut empty } else { &mut seen };
                    let mut work = all
                        .iter()
                        .map(|&(x, holds)| x.0 << 1 | u32::from(holds))
                        .collect();
                    let mut mine = budget;
                    let found = b.meet_in(0, &mut work, &mut mine, seen);
                    assert!(work.is_empty());
                    // Soundness: `meet_in` must never claim UNSAT when a satisfying assignment exists.
                    if !found {
                        assert!(!exact, "unsound false for {all:?} within {budget}");
                    }
                    // Completeness: `meet_in` is at least as strong as unmemoized `meet_anew`.
                    if !anew {
                        assert!(!found, "weaker than meet_anew for {all:?} within {budget}");
                    }
                }
                let res = b.meet_within(&all, budget, &mut seen);
                if !res {
                    assert!(!exact, "unsound meet_within false for {all:?} within {budget}");
                }
                if !anew {
                    none += 1;
                } else if exact {
                    some += 1;
                } else {
                    gave_up += 1;
                }
            }
        }
        // Direct contradiction `(x, true) && (x, false)` must prove UNSAT with 0 splits.
        assert!(!b.meet_within(&[(f[100], true), (f[100], false)], 0, &mut seen));
        // All three outcomes came up, and searches were remembered.
        assert!(
            none > 100 && some > 100 && gave_up > 100,
            "{none} {some} {gave_up}"
        );
        assert!(seen.none.len() > 100);
    }

    #[test]
    fn divergent_if_becomes_a_lane_branch() {
        let p = build(
            &[
                0x7D84_0080, // v_cmp_eq_u32 vcc, 0, v0
                0xBE80_3C6A, // s_and_saveexec_b32 s0, vcc_lo
                0xBF88_0001, // s_cbranch_execz -> 16
                0x7E02_0280, // v_mov_b32 v1, 0
                0x887E_007E, // 16: s_or_b32 exec_lo, exec_lo, s0
                0x7E04_0280, // v_mov_b32 v2, 0
                S_ENDPGM,
            ],
            false,
        );
        let s = structure(&p).unwrap();
        let LaneExit::Branch {
            when,
            taken: 2,
            not_taken: 1,
        } = s.exits[0]
        else {
            panic!("{:?}", s.exits)
        };
        // Skipped exactly where the compare fails.
        let cmp = p.blocks[0].insts[0].write(Reg::S(VCC)).unwrap();
        assert_eq!(
            s.bools.node(when),
            Some((Atom::Lane(cmp), Bool::TRUE, Bool::FALSE))
        );
        assert_eq!(guarded(&s), 0, "{:?}", s.guards);
    }

    #[test]
    fn exec_narrowed_without_a_branch_leaves_a_guard() {
        let p = build(
            &[
                0x7DA4_0080, // v_cmpx_eq_u32 exec, 0, v0
                0x7E02_0280, // v_mov_b32 v1, 0
                S_ENDPGM,
            ],
            true,
        );
        let s = structure(&p).unwrap();
        assert_eq!(s.guards[0][0], None, "the compare runs in every lane");
        let g = s.guards[0][1].expect("guard");
        assert!(matches!(s.bools.support(g)[..], [Atom::Lane(_)]));
    }

    #[test]
    fn divergent_loop_exits_per_lane() {
        let p = build(
            &[
                0xBE82_0480, // s_mov_b64 s[2:3], 0
                0x4A00_0081, // 4: v_add_nc_u32 v0, 1, v0
                0x7D84_0080, // v_cmp_eq_u32 vcc, 0, v0
                0x8882_026A, // s_or_b64 s[2:3], vcc, s[2:3]
                0x8AFE_027E, // s_andn2_b64 exec, exec, s[2:3]
                0xBF89_FFFB, // s_cbranch_execnz -> 4
                0x88FE_027E, // s_or_b64 exec, exec, s[2:3]
                0x7E02_0280, // v_mov_b32 v1, 0
                S_ENDPGM,
            ],
            true,
        );
        let s = structure(&p).unwrap();
        assert_eq!(guarded(&s), 0, "{:?}", s.guards);
        let LaneExit::Branch {
            when,
            taken: 1,
            not_taken: 2,
        } = s.exits[1]
        else {
            panic!("{:?}", s.exits)
        };
        // Back while the lane's compare fails.
        assert!(matches!(
            s.bools.node(when),
            Some((Atom::Lane(_), Bool::TRUE, Bool::FALSE))
        ));
    }

    /// `s_cselect` on the SCC a lane loop ended with (the blend-shape skinning
    /// programs): the loop is left when no lane remains, so the select takes
    /// its second operand; it was a uniform atom whose value no lane has.
    #[test]
    fn a_select_on_the_condition_a_lane_loop_ended_with_takes_its_second_operand() {
        let cnd = 256 | (256 << 9) | (3 << 18);
        let p = build(
            &[
                0xBE83_037E, // 0: s_mov_b32 s3, exec_lo
                0xBE9C_037E, // s_mov_b32 s28, exec_lo
                0x7E3A_0507, // 8: v_readfirstlane_b32 s29, v7
                0x7DA4_0E1D, // v_cmpx_eq_u32 exec_lo, s29, v7
                0xBE9C_471C, // s_andn2_wrexec_b32 s28, s28
                0xBF89_FFFC, // s_cbranch_execnz -> 8
                0xBEFE_0303, // s_mov_b32 exec_lo, s3
                0x8503_807E, // s_cselect_b32 s3, exec_lo, 0
                0xD501_0001,
                cnd, // v_cndmask_b32 v1, v0, v0, s3
                S_ENDPGM,
            ],
            false,
        );
        let s = structure(&p).unwrap();
        let select = p
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .find(|i| i.name() == "s_cselect_b32")
            .expect("the select");
        let mask = select.write(Reg::S(3)).unwrap();
        assert_eq!(s.masks.get(&mask), Some(&Bool::FALSE));
    }

    #[test]
    fn scalar_branches_stay_uniform() {
        let p = build(
            &[
                0xBF06_0100, // s_cmp_eq_u32 s0, s1
                0xBF85_0001, // s_cbranch_scc1 -> 12
                0x7E02_0280, // v_mov_b32 v1, 0
                S_ENDPGM,    // 12
            ],
            true,
        );
        let s = structure(&p).unwrap();
        let LaneExit::Branch { when, .. } = s.exits[0] else {
            panic!()
        };
        assert!(matches!(s.bools.support(when)[..], [Atom::Uniform(_)]));
        assert_eq!(guarded(&s), 0);
    }

    #[test]
    fn a_mask_whose_high_dword_is_rewritten_is_not_the_compare() {
        for reader in [
            0x0202_0480, // v_cndmask_b32 v1, 0, v2, vcc
            0x5002_0480, // v_add_co_ci_u32 v1, vcc, 0, v2, vcc
        ] {
            let p = build(
                &[
                    0x7D84_0080, // v_cmp_eq_u32 vcc, 0, v0
                    0xBEEB_0380, // s_mov_b32 vcc_hi, 0
                    reader,
                    S_ENDPGM,
                ],
                true,
            );
            let s = structure(&p).unwrap();
            let lo = p.blocks[0].insts[2].read(Reg::S(VCC)).unwrap();
            assert_eq!(p.blocks[0].insts[0].write(Reg::S(VCC)), Some(lo));
            // The reader sees (compare low dword, 0): lanes 32-63 are clear.
            // The mask exported for that low dword must not be the compare.
            assert_ne!(
                s.masks.get(&lo).and_then(|&m| s.bools.node(m)),
                Some((Atom::Lane(lo), Bool::FALSE, Bool::TRUE)),
                "{reader:#x}: vcc_hi was zeroed after the compare"
            );
        }
    }

    #[test]
    fn a_mask_joined_over_a_back_edge_with_a_rewritten_high_dword_is_not_the_compare() {
        let p = build(
            &[
                0x7D84_0080, // v_cmp_eq_u32 vcc, 0, v0
                0x0202_0480, // 4: v_cndmask_b32 v1, 0, v2, vcc
                0x7D84_0280, // v_cmp_eq_u32 vcc, 0, v1
                0xBEEB_0380, // s_mov_b32 vcc_hi, 0
                0xBF85_FFFC, // s_cbranch_scc1 -> 4
                S_ENDPGM,
            ],
            true,
        );
        let s = structure(&p).unwrap();
        // The select reads the loop header's join; over the back edge it
        // takes (compare low dword, 0), which only the join sees.
        let lo = p.blocks[1].insts[1].write(Reg::S(VCC)).unwrap();
        assert_ne!(
            s.masks.get(&lo).and_then(|&m| s.bools.node(m)),
            Some((Atom::Lane(lo), Bool::FALSE, Bool::TRUE))
        );
    }

    #[test]
    fn irreducible_loops_are_split() {
        let p = build(
            &[
                0xBF06_0100, // s_cmp_eq_u32 s0, s1
                0xBF85_0001, // s_cbranch_scc1 -> 12, into the loop's middle
                0x8002_8102, // 8: s_add_u32 s2, s2, 1
                0xBF84_FFFE, // 12: s_cbranch_scc0 -> 8
                S_ENDPGM,
            ],
            false,
        );
        // The loop keeps 12 as its header; the entry into 8 gets a copy of it.
        let copy = &p.blocks[4];
        assert_eq!((copy.offset, copy.exit), (8, ir::Exit::Jump(2)));
        assert_eq!(p.blocks[0].exit.successors(), [2, 4]);
        assert_eq!(p.blocks[1].preds, [2]);
        assert!(structure(&p).is_ok());
    }

    #[test]
    fn mask_phi_joining_constant_and_compare_records_edge_bools() {
        let cnd = 258 | (259 << 9) | (2 << 18);
        let p = build(
            &[
                0xBF06_8000, // 0: s_cmp_eq_u32 s0, 0
                0xBF85_0002, // 4: s_cbranch_scc1 -> 16
                0xBE82_0380, // 8: s_mov_b32 s2, 0
                0xBF82_0002, // 12: s_branch -> 24
                0xD4C2_0002,
                0x0002_0080, // 16: v_cmp_eq_u32 s2, 0, v0
                0xD501_0001,
                cnd, // 24: v_cndmask_b32 v1, v2, v3, s2
                S_ENDPGM,
            ],
            false,
        );
        let s = structure(&p).unwrap();
        let phi = p
            .blocks
            .iter()
            .flat_map(|b| &b.phis)
            .find(|phi| phi.reg == Reg::S(2))
            .expect("mask phi for s2");
        assert_eq!(
            s.masks.get(&phi.value).and_then(|&m| s.bools.node(m)),
            Some((Atom::Phi(phi.value), Bool::FALSE, Bool::TRUE))
        );
        let edges = &s.phi_masks[&phi.value];
        assert_eq!(edges.len(), 2);
        assert!(edges.contains(&Bool::FALSE), "{edges:?}");
        assert!(
            edges
                .iter()
                .any(|&e| matches!(s.bools.support(e)[..], [Atom::Lane(_)])),
            "{edges:?}"
        );
    }

    #[test]
    fn loop_mask_accumulator_from_zero_tracks_phi_and_edges() {
        let cnd = 258 | (259 << 9) | (2 << 18);
        let p = build(
            &[
                0xBE82_0480, // 0: s_mov_b64 s[2:3], 0
                0xBE84_0380, // 4: s_mov_b32 s4, 0
                0xD501_0001,
                cnd,         // 8: v_cndmask_b32 v1, v2, v3, s[2:3]
                0x7D84_0080, // 16: v_cmp_eq_u32 vcc, 0, v0
                0x8882_026A, // 20: s_or_b64 s[2:3], vcc, s[2:3]
                0x8004_8104, // 24: s_add_u32 s4, s4, 1
                0xBF0A_8404, // 28: s_cmp_lt_u32 s4, 4
                0xBF85_FFF9, // 32: s_cbranch_scc1 -> 8
                0xD501_0004,
                cnd, // 36: v_cndmask_b32 v4, v2, v3, s[2:3]
                S_ENDPGM,
            ],
            true,
        );
        let s = structure(&p).unwrap();
        let phi = p
            .blocks
            .iter()
            .flat_map(|b| &b.phis)
            .find(|phi| phi.reg == Reg::S(2))
            .expect("loop mask phi for s[2:3]");
        assert!(s.masks.contains_key(&phi.value));
        let edges = &s.phi_masks[&phi.value];
        assert_eq!(edges.len(), 2);
        assert!(edges.contains(&Bool::FALSE), "{edges:?}");
        assert!(edges.iter().any(|&e| {
            let sup = s.bools.support(e);
            sup.contains(&Atom::Phi(phi.value)) && sup.iter().any(|a| matches!(a, Atom::Lane(_)))
        }));
    }

    #[test]
    fn loop_mask_phi_reset_to_constant_on_back_edge() {
        let cnd = 258 | (259 << 9) | (2 << 18);
        let p = build(
            &[
                0xD4C2_0002,
                0x0002_0080, // 0: v_cmp_eq_u32 s2, 0, v0
                0xBE84_0380, // 8: s_mov_b32 s4, 0
                0xD501_0001,
                cnd,         // 12: v_cndmask_b32 v1, v2, v3, s2
                0xBE82_0380, // 20: s_mov_b32 s2, 0
                0x8004_8104, // 24: s_add_u32 s4, s4, 1
                0xBF0A_8404, // 28: s_cmp_lt_u32 s4, 4
                0xBF85_FFFA, // 32: s_cbranch_scc1 -> 12
                S_ENDPGM,
            ],
            false,
        );
        let s = structure(&p).unwrap();
        let phi = p
            .blocks
            .iter()
            .flat_map(|b| &b.phis)
            .find(|phi| phi.reg == Reg::S(2))
            .expect("loop mask phi for s2");
        assert!(s.masks.contains_key(&phi.value));
        let edges = &s.phi_masks[&phi.value];
        assert_eq!(edges.len(), 2);
        assert!(edges.contains(&Bool::FALSE), "{edges:?}");
        assert!(
            edges
                .iter()
                .any(|&e| matches!(s.bools.support(e)[..], [Atom::Lane(_)])),
            "{edges:?}"
        );
    }

    #[test]
    fn wqm_andn2_entry_exec_yields_helper_atom() {
        // Exact `VEH_FLAKES_ON` idiom:
        //   s_mov_b64 s[68:69], exec
        //   s_wqm_b64 exec, exec
        //   s_andn2_b64 s[2:3], exec, s[68:69]
        //   v_cndmask_b32 v13, 0, 1, s[2:3]
        //   s_and_b64 exec, exec, s[68:69]
        //   s_andn2_b64 s[4:5], exec, s[68:69]  (post-WQM exit -> FALSE)
        let p = build(
            &[
                0xBEC4_047E, // s_mov_b64 s[68:69], exec
                0xBEFE_0A7E, // s_wqm_b64 exec, exec
                0x8A82_447E, // s_andn2_b64 s[2:3], exec, s[68:69]
                0xD501_000D,
                0x0009_0280, // v_cndmask_b32 v13, 0, 1, s[2:3]
                0x87FE_447E, // s_and_b64 exec, exec, s[68:69]
                0x8A84_447E, // s_andn2_b64 s[4:5], exec, s[68:69]
                S_ENDPGM,
            ],
            true,
        );
        let s = structure(&p).unwrap();
        let s2 = p.blocks[0].insts[2].write(Reg::S(2)).expect("s2 write");
        let m_helper = s.masks[&s2];
        assert_eq!(
            s.bools.node(m_helper),
            Some((Atom::Helper, Bool::FALSE, Bool::TRUE)),
            "post-WQM s_andn2(exec, entry_exec) must produce Atom::Helper"
        );
        let s4 = p.blocks[0].insts[5].write(Reg::S(4)).expect("s4 write");
        assert_eq!(
            s.masks[&s4],
            Bool::FALSE,
            "after s_and(exec, entry_exec) clears helpers, s_andn2(exec, entry_exec) must fold to FALSE"
        );
    }

    fn eval_bdd(b: &Bools, node: Bool, assign: u32) -> bool {
        let mut cur = node;
        while let Some((atom, lo, hi)) = b.node(cur) {
            let idx = match atom {
                Atom::Constant(k) => (k - 2) as u32,
                _ => panic!("unexpected atom {atom:?}"),
            };
            cur = if (assign >> idx) & 1 != 0 { hi } else { lo };
        }
        cur == Bool::TRUE
    }

    fn eval_dag(b: &Bools, node: Bool, assign: u32) -> bool {
        if node == Bool::FALSE {
            return false;
        }
        if node == Bool::TRUE {
            return true;
        }
        if let Some(op) = b.expr(node) {
            match op {
                BoolOp::Not(x) => !eval_dag(b, x, assign),
                BoolOp::And(x, y) => eval_dag(b, x, assign) && eval_dag(b, y, assign),
                BoolOp::Or(x, y) => eval_dag(b, x, assign) || eval_dag(b, y, assign),
                BoolOp::Xor(x, y) => eval_dag(b, x, assign) ^ eval_dag(b, y, assign),
                BoolOp::Ite(f, g, h) => {
                    if eval_dag(b, f, assign) {
                        eval_dag(b, g, assign)
                    } else {
                        eval_dag(b, h, assign)
                    }
                }
            }
        } else {
            let (atom, lo, hi) = b.node(node).expect("non-constant");
            let idx = match atom {
                Atom::Constant(k) => (k - 2) as u32,
                _ => panic!("unexpected atom {atom:?}"),
            };
            if (assign >> idx) & 1 != 0 {
                eval_dag(b, hi, assign)
            } else {
                eval_dag(b, lo, assign)
            }
        }
    }

    fn count_dag_nodes(b: &Bools, root: Bool) -> usize {
        let mut seen = HashSet::new();
        let mut stack = vec![root];
        let mut ops = 0usize;
        while let Some(x) = stack.pop() {
            if x == Bool::FALSE || x == Bool::TRUE || !seen.insert(x) {
                continue;
            }
            if let Some(op) = b.expr(x) {
                ops += 1;
                match op {
                    BoolOp::Not(a) => stack.push(a),
                    BoolOp::And(a, c) | BoolOp::Or(a, c) | BoolOp::Xor(a, c) => {
                        stack.push(a);
                        stack.push(c);
                    }
                    BoolOp::Ite(f, g, h) => {
                        stack.push(f);
                        stack.push(g);
                        stack.push(h);
                    }
                }
            } else if let Some((_, lo, hi)) = b.node(x) {
                if (lo, hi) != (Bool::FALSE, Bool::TRUE) {
                    ops += 1;
                    if (lo, hi) != (Bool::TRUE, Bool::FALSE) {
                        stack.push(lo);
                        stack.push(hi);
                    }
                }
            }
        }
        ops
    }

    fn count_bdd_nodes(b: &Bools, root: Bool) -> usize {
        let mut seen = HashSet::new();
        let mut stack = vec![root];
        let mut ops = 0usize;
        while let Some(x) = stack.pop() {
            if x == Bool::FALSE || x == Bool::TRUE || !seen.insert(x) {
                continue;
            }
            if let Some((_, lo, hi)) = b.node(x) {
                if (lo, hi) != (Bool::FALSE, Bool::TRUE) {
                    ops += 1;
                    if (lo, hi) != (Bool::TRUE, Bool::FALSE) {
                        stack.push(lo);
                        stack.push(hi);
                    }
                }
            }
        }
        ops
    }

    #[test]
    fn bool_op_dag_collapses_cube_face_explosion_and_given_eliminates_exec() {
        // Non-interleaved variable order (`a0..a5` then `b0..b5`) blows up
        // `!((a0 & b0) | ... | (a5 & b5))` to O(2^6) ROBDD nodes, while the
        // compact `BoolOp` DAG stays O(6) and `given(exec & cmp, exec)` -> `cmp`.
        let mut b = Bools::new();
        let a: Vec<Bool> = (0..6).map(|i| b.atom(Atom::Constant(i + 2), 0)).collect();
        let c: Vec<Bool> = (6..12).map(|i| b.atom(Atom::Constant(i + 2), 0)).collect();
        let mut acc = Bool::FALSE;
        for i in 0..6 {
            let p = b.and(a[i], c[i]);
            acc = b.or(acc, p);
        }
        let exec = b.not(acc);
        let cmp = b.atom(Atom::Constant(14), 0);
        let masked = b.and(exec, cmp);

        let bdd_exec = count_bdd_nodes(&b, exec);
        let dag_exec = count_dag_nodes(&b, exec);
        assert!(bdd_exec >= 60, "expected ROBDD blowup, got {bdd_exec}");
        assert!(dag_exec <= 13, "expected compact DAG, got {dag_exec}");

        let bdd_masked = count_bdd_nodes(&b, masked);
        let dag_masked = count_dag_nodes(&b, masked);
        assert!(bdd_masked >= 60, "expected masked ROBDD blowup, got {bdd_masked}");
        assert!(dag_masked <= 14, "expected compact masked DAG, got {dag_masked}");

        // Exhaustive truth-table equivalence across all 2^13 = 8192 assignments.
        for assign in 0..(1u32 << 13) {
            assert_eq!(eval_dag(&b, exec, assign), eval_bdd(&b, exec, assign));
            assert_eq!(eval_dag(&b, masked, assign), eval_bdd(&b, masked, assign));
        }

        // `given(exec & cmp, exec)` must collapse to just `cmp`!
        let simp = b.given(masked, exec);
        assert_eq!(simp, cmp, "expected exec & cmp given exec to simplify to cmp");
        assert_eq!(b.given(acc, exec), Bool::FALSE);
    }

    #[test]
    fn bool_op_random_equivalence_acyclicity_dominance_and_given() {
        let mut b = Bools::new();
        let mut state = 0xD1B5_4A32_D192_ED03_u64;
        let mut next = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        let mut f: Vec<Bool> = (0..10).map(|i| b.atom(Atom::Constant(i + 2), 0)).collect();
        f.extend([Bool::FALSE, Bool::TRUE]);

        // Cancellation test: `(x | y) & (!x | y) == y` must never reference `x`.
        let nx = b.not(f[0]);
        let p1 = b.or(f[0], f[1]);
        let p2 = b.or(nx, f[1]);
        let cancelled = b.and(p1, p2);
        assert_eq!(cancelled, f[1]);
        assert!(b.expr(cancelled).is_none());

        for _ in 0..140 {
            let x = f[next(f.len())];
            let y = f[next(f.len())];
            let z = f[next(f.len())];
            let made = match next(5) {
                0 => b.and(x, y),
                1 => b.or(x, y),
                2 => b.xor(x, y),
                3 => b.not(x),
                _ => b.cselect(x, y, z),
            };
            f.push(made);
        }

        // Verify strict acyclicity and support containment for every recorded expr.
        for id in 0..b.nodes.len() {
            let node = Bool(id as u32);
            if let Some(op) = b.expr(node) {
                let args: Vec<Bool> = match op {
                    BoolOp::Not(a) => vec![a],
                    BoolOp::And(a, c) | BoolOp::Or(a, c) | BoolOp::Xor(a, c) => vec![a, c],
                    BoolOp::Ite(c, t, e) => vec![c, t, e],
                };
                for arg in args {
                    assert!(arg.0 < node.0, "cycle or non-decreasing edge {arg:?} -> {node:?}");
                    assert!(b.support_subset(arg, node), "support leak {arg:?} -> {node:?}");
                }
            }
        }

        // Verify exact truth-table equality across all 2^10 = 1024 assignments.
        for &node in &f {
            for assign in 0..(1u32 << 10) {
                assert_eq!(eval_dag(&b, node, assign), eval_bdd(&b, node, assign));
            }
        }

        // Verify `given(node, known)` soundness and support containment on random pairs.
        for _ in 0..200 {
            let node = f[next(f.len())];
            let known = f[next(f.len())];
            let simp = b.given(node, known);
            assert!(
                b.support_subset(simp, node),
                "given introduced atom outside support"
            );
            for assign in 0..(1u32 << 10) {
                if eval_bdd(&b, known, assign) {
                    assert_eq!(eval_dag(&b, simp, assign), eval_bdd(&b, node, assign));
                    assert_eq!(eval_bdd(&b, simp, assign), eval_bdd(&b, node, assign));
                }
            }
        }
    }

    #[test]
    fn ps_wqm_demote_keeps_helper_lanes_and_tracks_alive() {
        // Canonical Xbox RDNA2 PS discard-in-WQM sequence:
        //   0: s_mov_b64 s[2:3], exec
        //   1: s_wqm_b64 exec, exec
        //   2: s_mov_b64 s[4:5], exec
        //   3: v_cmpx_lt_f32_e32 1.0, v0
        //   4: s_andn2_b64 s[2:3], s[2:3], exec
        //   5: s_cbranch_scc0 +9 (-> L_null at dw 15)
        //   6: s_wqm_b64 s[6:7], s[2:3]
        //   7: s_and_b64 exec, s[4:5], s[6:7]
        //   8: v_add_f32_e32 v2, v0, v1
        //   9..10: v_mov_b32_dpp v3, v2 quad_perm:[1,0,3,2]
        //   11: s_and_b64 exec, exec, s[2:3]
        //   12..13: exp mrt0 v2, v3, v0, v1 done vm
        //   14: s_endpgm
        //   15: s_mov_b64 exec, s[2:3]
        //   16..17: exp null off, off, off, off done vm
        //   18: s_endpgm
        let p = build(
            &[
                0xBE82_047E,
                0xBEFE_0A7E,
                0xBE84_047E,
                0x7C22_00F2,
                0x8A82_7E02,
                0xBF84_0009,
                0xBE86_0A02,
                0x87FE_0604,
                0x0604_0300,
                0x7E06_02FA,
                0xFF00_B102,
                0x87FE_027E,
                0xF800_180F,
                0x0100_0302,
                S_ENDPGM,
                0xBEFE_0402,
                0xF800_1890,
                0x0000_0000,
                S_ENDPGM,
            ],
            true,
        );
        let s = structure(&p).unwrap();
        // Block 0 must demote inline and fall through to block 1 (never branch to L_null).
        assert_eq!(s.exits[0], LaneExit::Jump(1), "{:?}", s.exits);
        let kill = s.demote_kill[0].expect("demote_kill on block 0");
        assert!(matches!(s.bools.support(kill)[..], [Atom::Lane(_)]));
        // Helper lanes still enter block 1 (`reach[1] == TRUE`), so WQM work in
        // block 1 has ZERO guards after `Atom::Quad` folding.
        assert_eq!(s.reach[1], Bool::TRUE);
        assert_eq!(s.guards[1][2], None, "v_add_f32 in WQM must be unguarded");
        assert_eq!(s.guards[1][3], None, "v_mov_b32_dpp in WQM must be unguarded");
        // Export after `s_and_b64 exec, exec, s[2:3]` has guard `live`, which is
        // already implied by `alive[1]` (`!kill`).
        let exp_guard = s.guards[1][5].expect("export guard after WQM exit");
        assert!(
            s.bools.implies(s.alive[1], exp_guard),
            "alive[1] must imply export guard"
        );
    }
}
