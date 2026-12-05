//! Compact polymorphic type schemes ([`PolyScheme`]) built with MLscript
//! polar variable analysis, Tarjan SCC coalescing, and unipolar variable
//! elimination.
//!
//! Cross-file exports cache one `Arc<PolyScheme>` per exported declaration on
//! [`TypeInfo::export_schemes`]. Importing files instantiate the scheme in
//! `O(|scheme|)` by allocating fresh variables only for the surviving
//! quantified variables (e.g. 1 variable `C` for CeTZ's `process.many` and
//! `grouping.get-ctx`, and 0 variables for `canvas.canvas`).

use rustc_hash::{FxHashMap, FxHashSet};

use crate::syntax::{Decl, DeclExpr};
use crate::ty::dnf::normalize_boolean;
use crate::ty::hints::PolarHints;
use crate::ty::prelude::*;

/// Base `DefId` reserved for canonical quantified variables inside a
/// [`PolyScheme`]. Disjoint from `docs.rs` (`0..`) and `solver.rs` (`1 << 60`).
pub const SCHEME_VAR_ID_BASE: u64 = 1u64 << 61;

/// Maximum AST nodes visited while building a single [`PolyScheme`].
const SCHEME_NODE_BUDGET: usize = 4096;

/// Maximum quantified variables kept in a single [`PolyScheme`].
const MAX_SCHEME_VARS: usize = 32;

/// A quantified type variable inside a compact [`PolyScheme`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SchemeVar {
    /// Human-readable variable name (for hover/diagnostics).
    pub name: Interned<str>,
    /// Canonical quantified variable declaration (`Decl::generated`).
    pub def: DeclExpr,
    /// Lower bounds of this variable (referencing only concrete types and
    /// quantified variables of the enclosing [`PolyScheme`]).
    pub lbs: Vec<Ty>,
    /// Upper bounds of this variable.
    pub ubs: Vec<Ty>,
    /// Whether this variable was weakened (`FlowVarKind::Weak`).
    pub is_weak: bool,
    /// Orthogonal polar value hints attached to this boundary slot.
    pub hints: PolarHints,
}

/// A compact, self-contained polymorphic type scheme exported across files
/// (`forall vars . body`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PolyScheme {
    /// Surviving quantified variables (typically bipolar variables or
    /// hint-bearing parameter slots).
    pub vars: Vec<SchemeVar>,
    /// Canonical body type referencing only concrete types and `vars`.
    pub body: Ty,
}

impl PolyScheme {
    /// Builds a compact [`PolyScheme`] for `root` from the constraint graph in
    /// `vars`, applying MLscript polar variable analysis, Tarjan SCC
    /// coalescing, and single-polarity variable elimination.
    pub fn build(vars: &FxHashMap<DeclExpr, TypeVarBounds>, root: &Ty) -> Self {
        Self::build_inner(vars, None, root)
    }

    /// Builds a compact [`PolyScheme`] reading primary `vars` with read-only
    /// `fallback` vars (zero HashMap cloning for per-scope lazy schemes).
    pub fn build_with_fallback(
        vars: &FxHashMap<DeclExpr, TypeVarBounds>,
        fallback: &FxHashMap<DeclExpr, TypeVarBounds>,
        root: &Ty,
    ) -> Self {
        let fb = (!fallback.is_empty()).then_some(fallback);
        Self::build_inner(vars, fb, root)
    }

    fn build_inner(
        vars: &FxHashMap<DeclExpr, TypeVarBounds>,
        fallback: Option<&FxHashMap<DeclExpr, TypeVarBounds>>,
        root: &Ty,
    ) -> Self {
        let mut builder = SchemeBuilder::new(vars, fallback);
        builder.analyze(root, true, true);
        builder.compute_sccs();
        let body = builder.rebuild(root, true);
        builder.finalize(body)
    }

    /// Returns true if this scheme contains no quantified variables (monomorphic).
    pub fn is_monomorphic(&self) -> bool {
        self.vars.is_empty()
    }

    /// Returns true if `def` is a canonical scheme-quantified variable.
    pub fn is_scheme_var(def: &DeclExpr) -> bool {
        matches!(def.as_ref(), Decl::Generated(_))
    }

    /// Computes a span-free 128-bit structural fingerprint of this scheme for
    /// incremental early-cutoff comparisons.
    pub fn fingerprint(&self) -> u128 {
        super::scope::fingerprint_scheme(self)
    }
}

struct SchemeBuilder<'a> {
    vars: &'a FxHashMap<DeclExpr, TypeVarBounds>,
    fallback: Option<&'a FxHashMap<DeclExpr, TypeVarBounds>>,

    /// Reachable variables visited in positive (`pol = true`) polarity.
    pos_vars: FxHashSet<DeclExpr>,
    /// Reachable variables visited in negative (`pol = false`) polarity.
    neg_vars: FxHashSet<DeclExpr>,
    /// Variables appearing directly in positive AST positions (outside var-to-var edges).
    direct_pos: FxHashSet<DeclExpr>,
    /// Variables appearing directly in negative AST positions (outside var-to-var edges).
    direct_neg: FxHashSet<DeclExpr>,
    /// All reachable variables in deterministic discovery order.
    discovered: Vec<DeclExpr>,
    discovered_set: FxHashSet<DeclExpr>,
    /// Guard against re-analyzing the same `(Ty, pol)` pair.
    analyze_seen_vars: FxHashSet<(DeclExpr, bool)>,
    analyze_seen_nodes: FxHashSet<(std::mem::Discriminant<Ty>, usize, bool)>,
    /// Budget counter across analysis and reconstruction.
    budget: usize,

    /// Directed var-to-var subtyping edges `u -> v` (`u <: v`) among discovered vars.
    edges: FxHashMap<DeclExpr, Vec<DeclExpr>>,
    /// SCC representative mapping `var -> rep`.
    scc_rep: FxHashMap<DeclExpr, DeclExpr>,
    /// Members belonging to each SCC representative.
    scc_members: FxHashMap<DeclExpr, Vec<DeclExpr>>,
    /// Polarities aggregated per SCC representative.
    rep_pos: FxHashSet<DeclExpr>,
    rep_neg: FxHashSet<DeclExpr>,

    /// Assigned canonical `SchemeVar` index for kept representatives.
    kept_index: FxHashMap<DeclExpr, usize>,
    /// Built `SchemeVar`s (populated as kept representatives are encountered).
    scheme_vars: Vec<SchemeVar>,
    /// Active reconstruction stack for cycle detection.
    active: FxHashSet<(DeclExpr, bool)>,
    /// Memo table for eliminated variables `(rep, pol) -> Ty`.
    rebuild_memo: FxHashMap<(DeclExpr, bool), Ty>,
    /// Memo table for rebuilt interned compound DAG nodes `(disc, ptr, pol) -> Ty`.
    rebuilt_nodes: FxHashMap<(std::mem::Discriminant<Ty>, usize, bool), Ty>,
    /// Counter incremented whenever `rebuild` breaks an eliminated-var cycle
    /// so partial cycle-broken results are never cached in `rebuilt_nodes`.
    cycle_hits: usize,
}

impl<'a> SchemeBuilder<'a> {
    const MAX_REBUILD_DEPTH: usize = 64;

    fn new(
        vars: &'a FxHashMap<DeclExpr, TypeVarBounds>,
        fallback: Option<&'a FxHashMap<DeclExpr, TypeVarBounds>>,
    ) -> Self {
        Self {
            vars,
            fallback,
            pos_vars: FxHashSet::default(),
            neg_vars: FxHashSet::default(),
            direct_pos: FxHashSet::default(),
            direct_neg: FxHashSet::default(),
            discovered: Vec::new(),
            discovered_set: FxHashSet::default(),
            analyze_seen_vars: FxHashSet::default(),
            analyze_seen_nodes: FxHashSet::default(),
            budget: SCHEME_NODE_BUDGET,
            edges: FxHashMap::default(),
            scc_rep: FxHashMap::default(),
            scc_members: FxHashMap::default(),
            rep_pos: FxHashSet::default(),
            rep_neg: FxHashSet::default(),
            kept_index: FxHashMap::default(),
            scheme_vars: Vec::new(),
            active: FxHashSet::default(),
            rebuild_memo: FxHashMap::default(),
            rebuilt_nodes: FxHashMap::default(),
            cycle_hits: 0,
        }
    }

    #[inline]
    fn var_get(&self, def: &DeclExpr) -> Option<&'a TypeVarBounds> {
        self.vars
            .get(def)
            .or_else(|| self.fallback.and_then(|fb| fb.get(def)))
    }

    #[inline]
    fn var_contains(&self, def: &DeclExpr) -> bool {
        self.vars.contains_key(def) || self.fallback.is_some_and(|fb| fb.contains_key(def))
    }

    fn take_budget(&mut self) -> bool {
        if self.budget == 0 {
            return false;
        }
        self.budget -= 1;
        true
    }

    fn record_var(&mut self, def: &DeclExpr) {
        if self.discovered_set.insert(def.clone()) {
            self.discovered.push(def.clone());
        }
    }

    fn record_edge(&mut self, from: &DeclExpr, to: &DeclExpr) {
        if from == to {
            return;
        }
        let list = self.edges.entry(from.clone()).or_default();
        if !list.contains(to) {
            list.push(to.clone());
        }
    }

    /// Phase 1: Traverse `ty` with polarity `pol` to determine which variables
    /// appear positively, negatively, or bipolarly, and collect var-to-var edges.
    fn analyze(&mut self, ty: &Ty, pol: bool, is_direct: bool) {
        if is_direct
            && let Ty::Var(v) = ty
            && self.var_contains(&v.def)
        {
            if pol {
                self.direct_pos.insert(v.def.clone());
            } else {
                self.direct_neg.insert(v.def.clone());
            }
        }
        if !self.take_budget() {
            return;
        }
        match ty {
            Ty::Var(v) => {
                if !self.analyze_seen_vars.insert((v.def.clone(), pol)) {
                    return;
                }
            }
            _ => {
                if let Some((disc, addr)) = ty.interned_id()
                    && !self.analyze_seen_nodes.insert((disc, addr, pol))
                {
                    return;
                }
            }
        }

        match ty {
            Ty::Var(v) => {
                let Some(entry) = self.var_get(&v.def) else {
                    return;
                };
                self.record_var(&v.def);
                let newly_marked = if pol {
                    self.pos_vars.insert(v.def.clone())
                } else {
                    self.neg_vars.insert(v.def.clone())
                };
                if !newly_marked {
                    return;
                }

                let (lbs, ubs) = {
                    let b = entry.bounds.bounds().read();
                    (
                        b.lbs.iter().cloned().collect::<Vec<_>>(),
                        b.ubs.iter().cloned().collect::<Vec<_>>(),
                    )
                };

                if pol {
                    for lb in &lbs {
                        if let Ty::Var(u) = lb
                            && self.var_contains(&u.def)
                        {
                            self.record_var(&u.def);
                            self.record_edge(&u.def, &v.def);
                        }
                        self.analyze(lb, true, !matches!(lb, Ty::Var(_)));
                    }
                } else {
                    for ub in &ubs {
                        if let Ty::Var(w) = ub
                            && self.var_contains(&w.def)
                        {
                            self.record_var(&w.def);
                            self.record_edge(&v.def, &w.def);
                        }
                        self.analyze(ub, false, !matches!(ub, Ty::Var(_)));
                    }
                }
            }
            Ty::Func(sig) => {
                for inp in sig.inputs() {
                    self.analyze(inp, !pol, true);
                }
                if let Some(body) = &sig.body {
                    self.analyze(body, pol, true);
                }
            }
            Ty::With(with) => {
                self.analyze(&with.sig, pol, true);
                for inp in with.with.inputs() {
                    self.analyze(inp, pol, true);
                }
            }
            Ty::Args(sig) | Ty::Pattern(sig) => {
                for inp in sig.inputs() {
                    self.analyze(inp, pol, true);
                }
                if let Some(body) = &sig.body {
                    self.analyze(body, pol, true);
                }
            }
            Ty::Dict(rec) => {
                for t in rec.types.iter() {
                    self.analyze(t, pol, true);
                }
            }
            Ty::WithRecord(ext) => {
                self.analyze(&ext.base, pol, true);
                for t in ext.fields.types.iter() {
                    self.analyze(t, pol, true);
                }
            }
            Ty::Array(elem) => self.analyze(elem, pol, true),
            Ty::Tuple(elems) | Ty::Union(elems) | Ty::Inter(elems) => {
                for t in elems.iter() {
                    self.analyze(t, pol, true);
                }
            }
            Ty::Neg(inner) => self.analyze(inner, !pol, true),
            Ty::Param(p) => self.analyze(&p.ty, pol, true),
            Ty::Select(sel) => self.analyze(&sel.ty, pol, true),
            Ty::Unary(u) => self.analyze(&u.lhs, pol, true),
            Ty::Binary(b) => {
                let [l, r] = b.operands();
                self.analyze(l, pol, true);
                self.analyze(r, pol, true);
            }
            Ty::If(if_ty) => {
                self.analyze(&if_ty.cond, pol, true);
                self.analyze(&if_ty.then, pol, true);
                self.analyze(&if_ty.else_, pol, true);
            }
            Ty::Let(bounds) => {
                for lb in &bounds.lbs {
                    self.analyze(lb, pol, true);
                }
                for ub in &bounds.ubs {
                    self.analyze(ub, !pol, true);
                }
            }
            Ty::Any | Ty::Boolean(_) | Ty::Builtin(_) | Ty::Value(_) => {}
        }
    }

    /// Phase 2: Tarjan's strongly connected components algorithm on the
    /// discovered var-to-var subtyping graph to collapse equivalence cycles
    /// (`a <: b` and `b <: a`) into a single representative.
    fn compute_sccs(&mut self) {
        struct Tarjan<'b> {
            edges: &'b FxHashMap<DeclExpr, Vec<DeclExpr>>,
            index: usize,
            indices: FxHashMap<DeclExpr, usize>,
            lowlink: FxHashMap<DeclExpr, usize>,
            on_stack: FxHashSet<DeclExpr>,
            stack: Vec<DeclExpr>,
            sccs: Vec<Vec<DeclExpr>>,
        }

        impl Tarjan<'_> {
            fn strongconnect(&mut self, v: DeclExpr) {
                let idx = self.index;
                self.index += 1;
                self.indices.insert(v.clone(), idx);
                self.lowlink.insert(v.clone(), idx);
                self.stack.push(v.clone());
                self.on_stack.insert(v.clone());

                if let Some(neighbors) = self.edges.get(&v) {
                    for w in neighbors {
                        if !self.indices.contains_key(w) {
                            self.strongconnect(w.clone());
                            let w_low = self.lowlink[w];
                            let v_low = self.lowlink.get_mut(&v).unwrap();
                            if w_low < *v_low {
                                *v_low = w_low;
                            }
                        } else if self.on_stack.contains(w) {
                            let w_idx = self.indices[w];
                            let v_low = self.lowlink.get_mut(&v).unwrap();
                            if w_idx < *v_low {
                                *v_low = w_idx;
                            }
                        }
                    }
                }

                if self.lowlink[&v] == self.indices[&v] {
                    let mut comp = Vec::new();
                    while let Some(w) = self.stack.pop() {
                        self.on_stack.remove(&w);
                        let done = w == v;
                        comp.push(w);
                        if done {
                            break;
                        }
                    }
                    self.sccs.push(comp);
                }
            }
        }

        let mut tarjan = Tarjan {
            edges: &self.edges,
            index: 0,
            indices: FxHashMap::default(),
            lowlink: FxHashMap::default(),
            on_stack: FxHashSet::default(),
            stack: Vec::new(),
            sccs: Vec::new(),
        };

        for v in &self.discovered {
            if !tarjan.indices.contains_key(v) {
                tarjan.strongconnect(v.clone());
            }
        }

        for comp in tarjan.sccs {
            let rep = comp[0].clone();
            let mut is_pos = false;
            let mut is_neg = false;
            for member in &comp {
                self.scc_rep.insert(member.clone(), rep.clone());
                if self.pos_vars.contains(member) {
                    is_pos = true;
                }
                if self.neg_vars.contains(member) {
                    is_neg = true;
                }
            }
            if is_pos {
                self.rep_pos.insert(rep.clone());
            }
            if is_neg {
                self.rep_neg.insert(rep.clone());
            }
            self.scc_members.insert(rep, comp);
        }

        // Exact MLscript polar-linear chain coalescing:
        // If `u <: v` is the sole upper bound of a direct-negative-only var `u`,
        // or the sole lower bound of a direct-positive-only var `v`, `u` and `v`
        // are equisatisfiably unified into one representative.
        let mut changed = true;
        while changed {
            changed = false;
            let reps: Vec<DeclExpr> = self.scc_members.keys().cloned().collect();
            for rep in reps {
                let Some(members) = self.scc_members.get(&rep).cloned() else {
                    continue;
                };
                let has_dpos = members.iter().any(|m| self.direct_pos.contains(m));
                let has_dneg = members.iter().any(|m| self.direct_neg.contains(m));

                let mut merge_target: Option<DeclExpr> = None;
                if !has_dpos && has_dneg {
                    let mut single_ub: Option<DeclExpr> = None;
                    let mut ok = true;
                    for m in &members {
                        if let Some(entry) = self.var_get(m) {
                            let b = entry.bounds.bounds().read();
                            for ub in b.ubs.iter() {
                                match ub {
                                    Ty::Var(w) if self.var_contains(&w.def) => {
                                        let w_rep = self.rep_of(&w.def);
                                        if w_rep == rep {
                                            continue;
                                        }
                                        if single_ub.as_ref().is_some_and(|prev| prev != &w_rep) {
                                            ok = false;
                                            break;
                                        }
                                        single_ub = Some(w_rep);
                                    }
                                    _ => {
                                        ok = false;
                                        break;
                                    }
                                }
                            }
                        }
                        if !ok {
                            break;
                        }
                    }
                    if ok {
                        merge_target = single_ub;
                    }
                } else if has_dpos && !has_dneg {
                    let mut single_lb: Option<DeclExpr> = None;
                    let mut ok = true;
                    for m in &members {
                        if let Some(entry) = self.var_get(m) {
                            let b = entry.bounds.bounds().read();
                            for lb in b.lbs.iter() {
                                match lb {
                                    Ty::Var(u) if self.var_contains(&u.def) => {
                                        let u_rep = self.rep_of(&u.def);
                                        if u_rep == rep {
                                            continue;
                                        }
                                        if single_lb.as_ref().is_some_and(|prev| prev != &u_rep) {
                                            ok = false;
                                            break;
                                        }
                                        single_lb = Some(u_rep);
                                    }
                                    _ => {
                                        ok = false;
                                        break;
                                    }
                                }
                            }
                        }
                        if !ok {
                            break;
                        }
                    }
                    if ok {
                        merge_target = single_lb;
                    }
                }

                if let Some(target) = merge_target
                    && target != rep
                    && self.scc_members.contains_key(&target)
                {
                    let moved = self.scc_members.remove(&rep).unwrap();
                    let was_pos = self.rep_pos.remove(&rep);
                    let was_neg = self.rep_neg.remove(&rep);
                    if was_pos {
                        self.rep_pos.insert(target.clone());
                    }
                    if was_neg {
                        self.rep_neg.insert(target.clone());
                    }
                    for m in &moved {
                        self.scc_rep.insert(m.clone(), target.clone());
                    }
                    self.scc_members.get_mut(&target).unwrap().extend(moved);
                    changed = true;
                }
            }
        }
    }

    fn rep_of(&self, def: &DeclExpr) -> DeclExpr {
        self.scc_rep
            .get(def)
            .cloned()
            .unwrap_or_else(|| def.clone())
    }

    /// Determines whether an SCC representative should survive as a quantified
    /// `SchemeVar` (bipolar variables survive; unipolar variables are
    /// eliminated inline).
    fn should_keep(&self, rep: &DeclExpr) -> bool {
        let is_bipolar = self.rep_pos.contains(rep) && self.rep_neg.contains(rep);
        if is_bipolar {
            return true;
        }
        // Preserve a negative-only variable if it carries explicit literal
        // value hints OR is a direct parameter carrying input-contract bounds
        // (default values, `possible_ever_be` checks, doc annotations, etc.)
        // so cross-scope and cross-file hover/completion preserve full types.
        if self.rep_neg.contains(rep)
            && let Some(members) = self.scc_members.get(rep)
            && members.iter().any(|m| {
                self.var_get(m).is_some_and(|b| {
                    let guard = b.bounds.bounds().read();
                    !guard.hints.neg.is_empty()
                        || (self.direct_neg.contains(m) && !guard.lbs.is_empty())
                })
            })
        {
            return true;
        }
        false
    }

    fn alloc_scheme_var(&mut self, rep: &DeclExpr, fallback_name: &Interned<str>) -> Ty {
        if let Some(&idx) = self.kept_index.get(rep) {
            let sv = &self.scheme_vars[idx];
            return Ty::Var(Interned::new(TypeVar {
                name: sv.name.clone(),
                def: sv.def.clone(),
            }));
        }

        if self.scheme_vars.len() >= MAX_SCHEME_VARS {
            return Ty::Any;
        }

        let idx = self.scheme_vars.len();
        let def: DeclExpr = Decl::generated(DefId(SCHEME_VAR_ID_BASE + idx as u64)).into();
        let name = self
            .vars
            .get(rep)
            .map(|b| b.name().clone())
            .unwrap_or_else(|| fallback_name.clone());

        let mut is_weak = false;
        let mut hints = PolarHints::default();
        let members = self
            .scc_members
            .get(rep)
            .cloned()
            .unwrap_or_else(|| vec![rep.clone()]);
        for m in &members {
            if let Some(entry) = self.var_get(m) {
                if matches!(entry.bounds, FlowVarKind::Weak(_)) {
                    is_weak = true;
                }
                hints.join_mut(&entry.bounds.bounds().read().hints);
            }
        }

        self.kept_index.insert(rep.clone(), idx);
        self.scheme_vars.push(SchemeVar {
            name: name.clone(),
            def: def.clone(),
            lbs: Vec::new(),
            ubs: Vec::new(),
            is_weak,
            hints,
        });

        Ty::Var(Interned::new(TypeVar { name, def }))
    }

    /// Phase 3: Reconstruct `ty` at polarity `pol`, eliminating unipolar
    /// variables inline and replacing kept bipolar variables with their
    /// canonical `SchemeVar`.
    fn rebuild(&mut self, ty: &Ty, pol: bool) -> Ty {
        self.rebuild_inner(ty, pol, 0)
    }

    fn rebuild_inner(&mut self, ty: &Ty, pol: bool, depth: usize) -> Ty {
        if depth > Self::MAX_REBUILD_DEPTH || !self.take_budget() {
            return Ty::Any;
        }

        let node_key = ty.interned_id().map(|(disc, addr)| (disc, addr, pol));
        if let Some(key) = node_key
            && let Some(cached) = self.rebuilt_nodes.get(&key)
        {
            return cached.clone();
        }
        let prev_cycles = self.cycle_hits;

        let res = match ty {
            Ty::Var(v) => {
                if !self.var_contains(&v.def) {
                    return ty.clone();
                }
                let rep = self.rep_of(&v.def);

                // Kept bipolar (or hint-bearing) variable -> canonical SchemeVar
                if self.should_keep(&rep) {
                    return self.alloc_scheme_var(&rep, &v.name);
                }

                // Unipolar variable -> eliminate inline!
                let key = (rep.clone(), pol);
                if let Some(cached) = self.rebuild_memo.get(&key) {
                    return cached.clone();
                }
                if !self.active.insert(key.clone()) {
                    // Recursive cycle on an eliminated var: break cleanly.
                    self.cycle_hits += 1;
                    return Ty::Any;
                }

                let members = self
                    .scc_members
                    .get(&rep)
                    .cloned()
                    .unwrap_or_else(|| vec![rep.clone()]);

                let result = if pol {
                    // Positive-only variable -> union of rebuilt lower bounds.
                    let mut raw_lbs = Vec::new();
                    for m in &members {
                        if let Some(entry) = self.var_get(m) {
                            let b = entry.bounds.bounds().read();
                            for lb in b.lbs.iter() {
                                if let Ty::Var(u) = lb
                                    && self.rep_of(&u.def) == rep
                                {
                                    continue;
                                }
                                raw_lbs.push(lb.clone());
                            }
                        }
                    }
                    let mut acc = Vec::new();
                    let mut seen = FxHashSet::default();
                    for lb in raw_lbs {
                        let r = self.rebuild_inner(&lb, true, depth + 1);
                        if !matches!(r, Ty::Any | Ty::Builtin(BuiltinTy::Never))
                            && seen.insert(r.clone())
                        {
                            acc.push(r);
                        }
                    }
                    if acc.is_empty() {
                        Ty::Any
                    } else if acc.len() == 1 {
                        acc.pop().unwrap()
                    } else {
                        Ty::from_types(acc.into_iter())
                    }
                } else {
                    // Negative-only variable -> intersection of rebuilt upper bounds.
                    let mut raw_ubs = Vec::new();
                    for m in &members {
                        if let Some(entry) = self.var_get(m) {
                            let b = entry.bounds.bounds().read();
                            for ub in b.ubs.iter() {
                                if let Ty::Var(w) = ub
                                    && self.rep_of(&w.def) == rep
                                {
                                    continue;
                                }
                                raw_ubs.push(ub.clone());
                            }
                        }
                    }
                    let mut acc = Vec::new();
                    let mut seen = FxHashSet::default();
                    for ub in raw_ubs {
                        let r = self.rebuild_inner(&ub, false, depth + 1);
                        if !matches!(r, Ty::Any) && seen.insert(r.clone()) {
                            acc.push(r);
                        }
                    }
                    if acc.is_empty() {
                        Ty::Any
                    } else if acc.len() == 1 {
                        acc.pop().unwrap()
                    } else {
                        Ty::from_inter(acc)
                    }
                };

                self.active.remove(&key);
                self.rebuild_memo.insert(key, result.clone());
                result
            }
            Ty::Func(sig) => {
                let inputs: Vec<Ty> = sig
                    .inputs
                    .iter()
                    .map(|t| self.rebuild_inner(t, !pol, depth + 1))
                    .collect();
                let body = sig
                    .body
                    .as_ref()
                    .map(|b| self.rebuild_inner(b, pol, depth + 1));
                let mut next = sig.as_ref().clone();
                next.inputs = inputs.into();
                next.body = body;
                Ty::Func(next.into())
            }
            Ty::With(with) => {
                let nsig = self.rebuild_inner(&with.sig, pol, depth + 1);
                let inputs: Vec<Ty> = with
                    .with
                    .inputs
                    .iter()
                    .map(|t| self.rebuild_inner(t, pol, depth + 1))
                    .collect();
                let mut next_with = with.with.as_ref().clone();
                next_with.inputs = inputs.into();
                Ty::With(SigWithTy::new(nsig.into(), next_with.into()))
            }
            Ty::Args(sig) | Ty::Pattern(sig) => {
                let inputs: Vec<Ty> = sig
                    .inputs
                    .iter()
                    .map(|t| self.rebuild_inner(t, pol, depth + 1))
                    .collect();
                let body = sig
                    .body
                    .as_ref()
                    .map(|b| self.rebuild_inner(b, pol, depth + 1));
                let mut next = sig.as_ref().clone();
                next.inputs = inputs.into();
                next.body = body;
                if matches!(ty, Ty::Args(_)) {
                    Ty::Args(next.into())
                } else {
                    Ty::Pattern(next.into())
                }
            }
            Ty::Dict(rec) => {
                let mut nrec = rec.as_ref().clone();
                nrec.types = rec
                    .types
                    .iter()
                    .map(|t| self.rebuild_inner(t, pol, depth + 1))
                    .collect::<Vec<_>>()
                    .into();
                Ty::Dict(nrec.into())
            }
            Ty::WithRecord(ext) => {
                let nbase = self.rebuild_inner(&ext.base, pol, depth + 1);
                let mut nrec = ext.fields.as_ref().clone();
                nrec.types = ext
                    .fields
                    .types
                    .iter()
                    .map(|t| self.rebuild_inner(t, pol, depth + 1))
                    .collect::<Vec<_>>()
                    .into();
                let fields = Interned::new(nrec);
                match nbase {
                    Ty::Dict(base_rec) => Ty::Dict(base_rec.merge_override(&fields)),
                    other => Ty::WithRecord(RecordExtTy::new(other.into(), fields)),
                }
            }
            Ty::Array(elem) => Ty::Array(self.rebuild_inner(elem, pol, depth + 1).into()),
            Ty::Tuple(elems) => Ty::Tuple(
                elems
                    .iter()
                    .map(|e| self.rebuild_inner(e, pol, depth + 1))
                    .collect::<Vec<_>>()
                    .into(),
            ),
            Ty::Union(items) => {
                let mut seen = FxHashSet::default();
                let rebuilt: Vec<Ty> = items
                    .iter()
                    .map(|t| self.rebuild_inner(t, pol, depth + 1))
                    .filter(|t| {
                        !matches!(t, Ty::Builtin(BuiltinTy::Never)) && seen.insert(t.clone())
                    })
                    .collect();
                Ty::from_types(rebuilt.into_iter())
            }
            Ty::Inter(items) => {
                let rebuilt: Vec<Ty> = items
                    .iter()
                    .map(|t| self.rebuild_inner(t, pol, depth + 1))
                    .collect();
                let raw = Ty::from_inter(rebuilt);
                normalize_boolean(&raw)
            }
            Ty::Neg(inner) => {
                let ni = self.rebuild_inner(inner, !pol, depth + 1);
                normalize_boolean(&Ty::Neg(ni.into()))
            }
            Ty::Param(p) => {
                let mut np = p.as_ref().clone();
                np.ty = self.rebuild_inner(&p.ty, pol, depth + 1);
                Ty::Param(np.into())
            }
            Ty::Select(sel) => Ty::Select(SelectTy::new(
                self.rebuild_inner(&sel.ty, pol, depth + 1).into(),
                sel.select.clone(),
            )),
            Ty::Unary(u) => Ty::Unary(TypeUnary::new(
                u.op,
                self.rebuild_inner(&u.lhs, pol, depth + 1),
            )),
            Ty::Binary(b) => {
                let [l, r] = b.operands();
                Ty::Binary(TypeBinary::new(
                    b.op,
                    self.rebuild_inner(l, pol, depth + 1),
                    self.rebuild_inner(r, pol, depth + 1),
                ))
            }
            Ty::If(if_ty) => Ty::If(IfTy::new(
                self.rebuild_inner(&if_ty.cond, pol, depth + 1).into(),
                self.rebuild_inner(&if_ty.then, pol, depth + 1).into(),
                self.rebuild_inner(&if_ty.else_, pol, depth + 1).into(),
            )),
            Ty::Let(bounds) => {
                let lbs: Vec<Ty> = bounds
                    .lbs
                    .iter()
                    .map(|t| self.rebuild_inner(t, pol, depth + 1))
                    .collect();
                let ubs: Vec<Ty> = bounds
                    .ubs
                    .iter()
                    .map(|t| self.rebuild_inner(t, !pol, depth + 1))
                    .collect();
                Ty::Let(TypeBounds { lbs, ubs }.into())
            }
            Ty::Any | Ty::Boolean(_) | Ty::Builtin(_) | Ty::Value(_) => ty.clone(),
        };

        if let Some(key) = node_key
            && self.cycle_hits == prev_cycles
        {
            self.rebuilt_nodes.insert(key, res.clone());
        }
        res
    }

    /// Populate bounds on all surviving `SchemeVar`s (fixed point in case a
    /// bound references another kept variable).
    fn finalize(mut self, body: Ty) -> PolyScheme {
        let mut cursor = 0;
        while cursor < self.scheme_vars.len() {
            let rep = self
                .kept_index
                .iter()
                .find_map(|(k, &idx)| (idx == cursor).then(|| k.clone()))
                .unwrap();
            let self_def = self.scheme_vars[cursor].def.clone();
            let members = self
                .scc_members
                .get(&rep)
                .cloned()
                .unwrap_or_else(|| vec![rep.clone()]);

            let mut raw_lbs = Vec::new();
            let mut raw_ubs = Vec::new();
            for m in &members {
                if let Some(entry) = self.var_get(m) {
                    let b = entry.bounds.bounds().read();
                    for lb in b.lbs.iter() {
                        if let Ty::Var(u) = lb
                            && self.rep_of(&u.def) == rep
                        {
                            continue;
                        }
                        raw_lbs.push(lb.clone());
                    }
                    for ub in b.ubs.iter() {
                        if let Ty::Var(w) = ub
                            && self.rep_of(&w.def) == rep
                        {
                            continue;
                        }
                        raw_ubs.push(ub.clone());
                    }
                }
            }

            let mut lbs = Vec::new();
            let mut seen_lb = FxHashSet::default();
            for lb in raw_lbs {
                let r = self.rebuild(&lb, true);
                if !matches!(r, Ty::Any | Ty::Builtin(BuiltinTy::Never))
                    && !matches!(&r, Ty::Var(v) if v.def == self_def)
                    && seen_lb.insert(r.clone())
                {
                    lbs.push(r);
                }
            }

            let mut ubs = Vec::new();
            let mut seen_ub = FxHashSet::default();
            for ub in raw_ubs {
                let r = self.rebuild(&ub, false);
                if !matches!(r, Ty::Any)
                    && !matches!(&r, Ty::Var(v) if v.def == self_def)
                    && seen_ub.insert(r.clone())
                {
                    ubs.push(r);
                }
            }

            lbs.sort();
            ubs.sort();
            self.scheme_vars[cursor].lbs = lbs;
            self.scheme_vars[cursor].ubs = ubs;
            cursor += 1;
        }

        PolyScheme {
            vars: self.scheme_vars,
            body,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::Decl;
    use typst::foundations::Value;

    fn mk_var(id: u64, name: &str) -> (DeclExpr, TypeVarBounds) {
        let def: DeclExpr = Decl::generated(DefId(id)).into();
        let tv = TypeVar {
            name: Interned::new_str(name),
            def: def.clone(),
        };
        (def, TypeVarBounds::new(tv, DynTypeBounds::default()))
    }

    #[test]
    fn bipolar_var_survives_and_unipolar_vars_eliminate() {
        // Model `process.many(ctx, body)`:
        //   ctx <: ctx_elem
        //   body <: Array<el>
        //   el <: (ctx_elem) => ret
        // Expected PolyScheme: 1 quantified var `C`,
        //   body = (C, Array<(C) => Any>) => Any
        let mut vars = FxHashMap::default();
        let (ctx_d, ctx_b) = mk_var(10, "ctx");
        let (ctx_e_d, ctx_e_b) = mk_var(11, "ctx_elem");
        let (body_d, body_b) = mk_var(12, "body");
        let (el_d, el_b) = mk_var(13, "el");
        let (ret_d, ret_b) = mk_var(14, "ret");

        ctx_b
            .bounds
            .bounds()
            .write()
            .ubs
            .insert_mut(ctx_e_b.as_type());
        ctx_e_b
            .bounds
            .bounds()
            .write()
            .lbs
            .insert_mut(ctx_b.as_type());
        body_b
            .bounds
            .bounds()
            .write()
            .ubs
            .insert_mut(Ty::Array(el_b.as_type().into()));
        let ef_sig = Ty::Func(SigTy::unary(ctx_e_b.as_type(), ret_b.as_type()));
        el_b.bounds.bounds().write().ubs.insert_mut(ef_sig);

        let many_sig = Ty::Func(
            SigTy::new(
                [ctx_b.as_type(), body_b.as_type()].into_iter(),
                [],
                None,
                None,
                Some(Ty::Any),
            )
            .into(),
        );

        vars.insert(ctx_d, ctx_b);
        vars.insert(ctx_e_d, ctx_e_b);
        vars.insert(body_d, body_b);
        vars.insert(el_d, el_b);
        vars.insert(ret_d, ret_b);

        let scheme = PolyScheme::build(&vars, &many_sig);
        assert_eq!(
            scheme.vars.len(),
            1,
            "expected exactly 1 bipolar var C, got: {scheme:?}"
        );
        let c_ty = Ty::Var(Interned::new(TypeVar {
            name: scheme.vars[0].name.clone(),
            def: scheme.vars[0].def.clone(),
        }));
        let Ty::Func(sig) = &scheme.body else {
            panic!("expected Func body, got {:?}", scheme.body);
        };
        assert_eq!(sig.pos(0), Some(&c_ty));
        let expected_body_param = Ty::Array(Ty::Func(SigTy::unary(c_ty, Ty::Any)).into());
        assert_eq!(sig.pos(1), Some(&expected_body_param));
    }

    #[test]
    fn monomorphic_canvas_eliminates_all_vars() {
        // Model `canvas(body)` where `C1` has lb `Ctx_dict` and `body <: Array<(C1) => Any>`.
        let mut vars = FxHashMap::default();
        let (c1_d, c1_b) = mk_var(20, "C1");
        let (body_d, body_b) = mk_var(21, "body");
        let ctx_dict = Ty::Dict(RecordTy::new(vec![(
            Interned::new_str("version"),
            Ty::Value(InsTy::new(Value::Str("0.5.2".into()))),
        )]));
        c1_b.bounds
            .bounds()
            .write()
            .lbs
            .insert_mut(ctx_dict.clone());
        body_b.bounds.bounds().write().ubs.insert_mut(Ty::Array(
            Ty::Func(SigTy::unary(c1_b.as_type(), Ty::Any)).into(),
        ));
        let canvas_sig = Ty::Func(SigTy::unary(
            body_b.as_type(),
            Ty::Builtin(BuiltinTy::Content(None)),
        ));
        vars.insert(c1_d, c1_b);
        vars.insert(body_d, body_b);

        let scheme = PolyScheme::build(&vars, &canvas_sig);
        assert!(
            scheme.is_monomorphic(),
            "expected 0 quantified vars for canvas, got: {scheme:?}"
        );
        let desc = format!("{:?}", scheme.body);
        assert!(
            desc.contains("version"),
            "expected Ctx_dict inlined: {desc}"
        );
    }

    #[test]
    fn scc_cycle_coalesces_to_single_var() {
        // a <: b and b <: a, used in `(a) => b` -> collapses to 1 var!
        let mut vars = FxHashMap::default();
        let (a_d, a_b) = mk_var(30, "a");
        let (b_d, b_b) = mk_var(31, "b");
        a_b.bounds.bounds().write().ubs.insert_mut(b_b.as_type());
        a_b.bounds.bounds().write().lbs.insert_mut(b_b.as_type());
        b_b.bounds.bounds().write().ubs.insert_mut(a_b.as_type());
        b_b.bounds.bounds().write().lbs.insert_mut(a_b.as_type());
        let fn_sig = Ty::Func(SigTy::unary(a_b.as_type(), b_b.as_type()));
        vars.insert(a_d, a_b);
        vars.insert(b_d, b_b);

        let scheme = PolyScheme::build(&vars, &fn_sig);
        assert_eq!(
            scheme.vars.len(),
            1,
            "expected SCC a<->b to coalesce into 1 var, got: {scheme:?}"
        );
        let Ty::Func(sig) = &scheme.body else {
            panic!("expected Func");
        };
        assert_eq!(sig.pos(0), sig.body.as_ref());
    }
}
