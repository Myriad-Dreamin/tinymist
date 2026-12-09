//! Subtyping constraint solver with biunification, level-based
//! extrusion (`extrude`), boolean DNF
//! decomposition, equirecursive coinductive caching, and orthogonal
//! `ValueHints` propagation.

use std::sync::LazyLock;

use rustc_hash::{FxHashMap, FxHashSet};

use super::*;
use crate::prelude::DefId;
use crate::syntax::{Decl, DeclExpr, UnaryOp};
use crate::ty::dnf::{TypstTag, normalize_boolean};

/// Base `DefId` reserved for deterministic solver-fresh type variables.
/// Kept disjoint from `docs.rs` (`0..`) and `scheme.rs` (`1 << 61`).
pub(crate) const SOLVER_FRESH_ID_BASE: u64 = 1u64 << 60;

/// Per-file safety budgets preventing pathological packages from causing
/// super-linear blowup in constraint propagation or recursive freshening.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SolverBudget {
    /// Maximum number of `constrain` invocations per file.
    pub max_constrain_steps: usize,
    /// Maximum recursion depth for nested `constrain_sub` calls.
    pub max_constrain_depth: usize,
    /// Maximum number of lower or upper bounds stored on a single type variable.
    pub max_var_bounds: usize,
}

impl Default for SolverBudget {
    fn default() -> Self {
        Self {
            max_constrain_steps: 25_000,
            max_constrain_depth: 64,
            max_var_bounds: 32,
        }
    }
}

/// Solver state embedded inside [`TypeChecker`].
#[derive(Default)]
pub(crate) struct SolverState {
    /// Current polymorphism nesting level (0 = file top-level).
    pub current_level: u32,
    /// Creation level of local/solver type variables (absent defaults to 0).
    pub var_levels: FxHashMap<DeclExpr, u32>,
    /// Monotonic counter for deterministic solver-fresh variables.
    pub fresh_counter: u64,
    /// Coinductive cache of already-processed `(lhs, rhs)` constraints.
    pub seen: FxHashSet<(Ty, Ty)>,
    /// Active function declarations being instantiated (cycle guard).
    pub active_instantiations: Vec<DeclExpr>,
    /// Number of `constrain` steps executed so far in this file.
    pub constrain_steps: usize,
    /// Current recursion depth of `constrain_sub`.
    pub constrain_depth: usize,
    /// Configured safety budgets.
    pub budget: SolverBudget,
}

impl TypeChecker<'_> {
    /// Allocates a fresh type variable at the given polymorphism `level`.
    pub(crate) fn fresh_var(
        &mut self,
        name: impl Into<Interned<str>>,
        level: u32,
    ) -> Interned<TypeVar> {
        let id = SOLVER_FRESH_ID_BASE + self.solver.fresh_counter;
        self.solver.fresh_counter += 1;

        let def: DeclExpr = Decl::generated(DefId(id)).into();
        let var = TypeVar {
            name: name.into(),
            def: def.clone(),
        };
        let bounds = TypeVarBounds::new(var, DynTypeBounds::default());
        let var = bounds.var.clone();
        self.info.vars.insert(def.clone(), bounds);
        self.solver.var_levels.insert(def, level);
        var
    }

    /// Returns the polymorphism level of a type variable (defaults to 0).
    pub(crate) fn var_level(&self, def: &DeclExpr) -> u32 {
        self.solver.var_levels.get(def).copied().unwrap_or(0)
    }

    /// Records a type variable's level if not already recorded.
    pub(crate) fn record_var_level(&mut self, def: &DeclExpr, level: u32) {
        self.solver.var_levels.entry(def.clone()).or_insert(level);
    }

    /// Subtyping constraint `lhs <: rhs` with full
    /// biunification transitive closure, level extrusion, boolean connectives,
    /// coinductive caching, and orthogonal `ValueHints` propagation.
    pub(crate) fn constrain_sub(&mut self, lhs: &Ty, rhs: &Ty) {
        if lhs == rhs {
            return;
        }
        // Bottom (`Never`/`Undef`) on LHS or Top (`Any`/`Undef`) on RHS are trivially satisfied.
        if matches!(lhs, Ty::Builtin(BuiltinTy::Never | BuiltinTy::Undef))
            || matches!(rhs, Ty::Any | Ty::Builtin(BuiltinTy::Undef))
        {
            return;
        }

        // Enforce per-file step/depth budgets and coinductive equirecursive cache.
        if self.solver.constrain_steps >= self.solver.budget.max_constrain_steps
            || self.solver.constrain_depth >= self.solver.budget.max_constrain_depth
        {
            return;
        }
        let skip_seen = matches!((lhs, rhs), (Ty::Value(_), Ty::Var(_)));
        if !skip_seen && !self.solver.seen.insert((lhs.clone(), rhs.clone())) {
            return;
        }
        self.solver.constrain_steps += 1;
        self.solver.constrain_depth += 1;
        self.constrain_sub_inner(lhs, rhs);
        self.solver.constrain_depth -= 1;
    }

    fn constrain_sub_inner(&mut self, lhs: &Ty, rhs: &Ty) {
        static FLOW_STROKE_DICT_TYPE: LazyLock<Ty> =
            LazyLock::new(|| Ty::Dict(FLOW_STROKE_DICT.clone()));
        static FLOW_MARGIN_DICT_TYPE: LazyLock<Ty> =
            LazyLock::new(|| Ty::Dict(FLOW_MARGIN_DICT.clone()));
        static FLOW_INSET_DICT_TYPE: LazyLock<Ty> =
            LazyLock::new(|| Ty::Dict(FLOW_INSET_DICT.clone()));
        static FLOW_OUTSET_DICT_TYPE: LazyLock<Ty> =
            LazyLock::new(|| Ty::Dict(FLOW_OUTSET_DICT.clone()));
        static FLOW_RADIUS_DICT_TYPE: LazyLock<Ty> =
            LazyLock::new(|| Ty::Dict(FLOW_RADIUS_DICT.clone()));
        static FLOW_TEXT_FONT_DICT_TYPE: LazyLock<Ty> =
            LazyLock::new(|| Ty::Dict(FLOW_TEXT_FONT_DICT.clone()));

        fn type_value_instance(ty: &Ty) -> Option<Ty> {
            match ty {
                Ty::Builtin(ty @ BuiltinTy::Type(..)) => Some(Ty::Builtin(ty.clone())),
                Ty::Value(val) => match val.val {
                    Value::Type(ty) => Some(Ty::Builtin(BuiltinTy::Type(ty))),
                    _ => None,
                },
                _ => None,
            }
        }

        match (lhs, rhs) {
            // 1. Variable-to-variable biunification (bidirectional + transitive closure)
            (Ty::Var(v), Ty::Var(w)) => {
                self.constrain_var_var(v, w);
            }
            // 2. Variable upper bound
            (Ty::Var(v), rhs) => {
                self.constrain_var_rhs(v, rhs);
            }
            // 3. Variable lower bound
            (lhs, Ty::Var(v)) => {
                self.constrain_lhs_var(lhs, v);
            }

            // 4. Parametric wrapper unwrapping
            (Ty::Param(lhs), rhs) => {
                self.constrain_sub(&lhs.ty, rhs);
            }
            (lhs, Ty::Param(rhs)) => {
                self.constrain_sub(lhs, &rhs.ty);
            }

            // 5. Frozen Let-bounds unfolding
            (Ty::Let(bounds), rhs) => {
                for lb in bounds.lbs.iter() {
                    self.constrain_sub(lb, rhs);
                }
            }
            (lhs, Ty::Let(bounds)) => {
                for ub in bounds.ubs.iter() {
                    self.constrain_sub(lhs, ub);
                }
            }

            // 6. Conditional branches on LHS split covariantly
            (Ty::If(if_ty), rhs) => {
                self.constrain_sub(&if_ty.then, rhs);
                self.constrain_sub(&if_ty.else_, rhs);
            }

            // 8. Field selection back-propagation
            (Ty::Select(sel), rhs) => {
                if !Self::ty_depth_exceeds(rhs, 6) {
                    let dict = Ty::Dict(RecordTy::new(vec![(sel.select.clone(), rhs.clone())]));
                    self.constrain_sub(sel.ty.as_ref(), &dict);
                }
            }

            // 7. Boolean connectives: Union, Inter, Neg
            (Ty::Union(types), rhs) => {
                for ty in types.iter() {
                    self.constrain_sub(ty, rhs);
                }
            }
            (lhs, Ty::Inter(types)) => {
                for ty in types.iter() {
                    self.constrain_sub(lhs, ty);
                }
            }
            (Ty::Inter(types), rhs) => {
                self.constrain_from_inter(types, rhs);
            }
            (lhs, Ty::Union(types)) => {
                self.constrain_into_union(lhs, types);
            }
            (Ty::Neg(a), Ty::Neg(b)) => {
                self.constrain_sub(b, a);
            }
            (Ty::Neg(_), _) | (_, Ty::Neg(_)) => {}

            // 9. Arrays and tuples
            (Ty::Array(lhs), Ty::Array(rhs)) => {
                self.constrain_sub(lhs, rhs);
            }
            (Ty::Tuple(lhs), Ty::Array(rhs)) => {
                for elem in lhs.iter() {
                    if let Some(spread) = Self::spread_operand(elem) {
                        self.constrain_sub(spread, &Ty::Array(rhs.clone()));
                    } else {
                        self.constrain_sub(elem, rhs);
                    }
                }
            }
            (Ty::Array(lhs), Ty::Tuple(rhs)) => {
                for r in rhs.iter() {
                    self.constrain_sub(lhs, r);
                }
            }
            (Ty::Tuple(lhs), Ty::Tuple(rhs)) => {
                self.constrain_tuple_positions(lhs, rhs.iter());
            }
            (Ty::Tuple(lhs), Ty::Pattern(rhs)) => {
                self.constrain_tuple_positions(lhs, rhs.positional_params());
            }

            // 10. Records and record extensions (`WithRecord`)
            (Ty::Dict(lhs), Ty::Dict(rhs)) => {
                for (key, lhs, rhs) in lhs.common_iface_fields(rhs) {
                    crate::log_debug_ct!("constrain record item {key} {lhs:?} ⪯ {rhs:?}");
                    self.constrain_sub(lhs, rhs);
                }
            }
            (Ty::WithRecord(lhs_ext), Ty::Dict(rhs)) => {
                let mut base_reqs = vec![];
                for (key, rhs_ty) in rhs.interface() {
                    if let Some(lhs_ty) = lhs_ext.fields.field_by_name(key) {
                        self.constrain_sub(lhs_ty, rhs_ty);
                    } else {
                        base_reqs.push((key.clone(), rhs_ty.clone()));
                    }
                }
                if !base_reqs.is_empty() {
                    let req = Ty::Dict(RecordTy::new(base_reqs));
                    self.constrain_sub(&lhs_ext.base, &req);
                }
            }
            (Ty::Dict(lhs), Ty::WithRecord(rhs_ext)) => {
                self.constrain_sub(&Ty::Dict(lhs.clone()), &Ty::Dict(rhs_ext.fields.clone()));
                self.constrain_sub(&Ty::Dict(lhs.clone()), &rhs_ext.base);
            }
            (Ty::WithRecord(lhs_ext), Ty::WithRecord(rhs_ext)) => {
                self.constrain_sub(
                    &Ty::Dict(lhs_ext.fields.clone()),
                    &Ty::Dict(rhs_ext.fields.clone()),
                );
                self.constrain_sub(&lhs_ext.base, &rhs_ext.base);
            }

            // 11. Builtin structured dictionary domains
            (lhs, Ty::Builtin(BuiltinTy::Stroke)) => {
                if lhs.is_dict() {
                    self.constrain_sub(lhs, &FLOW_STROKE_DICT_TYPE);
                }
            }
            (Ty::Builtin(BuiltinTy::Stroke), rhs) => {
                if rhs.is_dict() {
                    self.constrain_sub(&FLOW_STROKE_DICT_TYPE, rhs);
                }
            }
            (lhs, Ty::Builtin(BuiltinTy::Margin)) => {
                if lhs.is_dict() {
                    self.constrain_sub(lhs, &FLOW_MARGIN_DICT_TYPE);
                }
            }
            (Ty::Builtin(BuiltinTy::Margin), rhs) => {
                if rhs.is_dict() {
                    self.constrain_sub(&FLOW_MARGIN_DICT_TYPE, rhs);
                }
            }
            (lhs, Ty::Builtin(BuiltinTy::Inset)) => {
                if lhs.is_dict() {
                    self.constrain_sub(lhs, &FLOW_INSET_DICT_TYPE);
                }
            }
            (Ty::Builtin(BuiltinTy::Inset), rhs) => {
                if rhs.is_dict() {
                    self.constrain_sub(&FLOW_INSET_DICT_TYPE, rhs);
                }
            }
            (lhs, Ty::Builtin(BuiltinTy::Outset)) => {
                if lhs.is_dict() {
                    self.constrain_sub(lhs, &FLOW_OUTSET_DICT_TYPE);
                }
            }
            (Ty::Builtin(BuiltinTy::Outset), rhs) => {
                if rhs.is_dict() {
                    self.constrain_sub(&FLOW_OUTSET_DICT_TYPE, rhs);
                }
            }
            (lhs, Ty::Builtin(BuiltinTy::Radius)) => {
                if lhs.is_dict() {
                    self.constrain_sub(lhs, &FLOW_RADIUS_DICT_TYPE);
                }
            }
            (Ty::Builtin(BuiltinTy::Radius), rhs) => {
                if rhs.is_dict() {
                    self.constrain_sub(&FLOW_RADIUS_DICT_TYPE, rhs);
                }
            }
            (lhs, Ty::Builtin(BuiltinTy::TextFont)) => {
                if lhs.is_dict() {
                    self.constrain_sub(lhs, &FLOW_TEXT_FONT_DICT_TYPE);
                }
            }
            (Ty::Builtin(BuiltinTy::TextFont), rhs) => {
                if rhs.is_dict() {
                    self.constrain_sub(&FLOW_TEXT_FONT_DICT_TYPE, rhs);
                }
            }

            // 12. Unary / TypeOf constraints
            (Ty::Unary(lhs), Ty::Unary(rhs)) if lhs.op == rhs.op => {
                self.constrain_sub(&lhs.lhs, &rhs.lhs);
            }
            (Ty::Unary(lhs), rhs) if lhs.op == UnaryOp::TypeOf => {
                if let Some(rhs) = type_value_instance(rhs) {
                    crate::log_debug_ct!("constrain type of {lhs:?} ⪯ {rhs:?}");
                    self.constrain_sub(&lhs.lhs, &rhs);
                }
            }
            (lhs, Ty::Unary(rhs)) if rhs.op == UnaryOp::TypeOf => {
                if let Some(lhs) = type_value_instance(lhs) {
                    crate::log_debug_ct!("constrain type of {lhs:?} ⪯ {rhs:?}");
                    self.constrain_sub(&lhs, &rhs.lhs);
                }
            }

            // 13. Functions: parameter contravariance AND return covariance
            (Ty::Func(lhs), Ty::Func(rhs)) => {
                crate::log_debug_ct!("constrain func {lhs:?} ⪯ {rhs:?}");
                self.constrain_func_subtyping(lhs, rhs);
            }
            (Ty::With(lhs_with), Ty::Func(rhs)) => {
                self.constrain_with_func(lhs, lhs_with, rhs);
            }
            (Ty::Func(lhs), Ty::With(rhs)) => {
                if rhs.with.positional_params().len() == 0 {
                    self.constrain_sub(&Ty::Func(lhs.clone()), &rhs.sig);
                }
            }
            (Ty::With(lhs_with), Ty::With(rhs)) => {
                if rhs.with.positional_params().len() == 0 {
                    self.constrain_sub(&Ty::With(lhs_with.clone()), &rhs.sig);
                }
            }

            _ => {
                crate::log_debug_ct!("constrain {lhs:?} ⪯ {rhs:?}");
            }
        }
    }

    /// Constrains two function signatures `lhs <: rhs`:
    /// - Parameters are contravariant (`rhs_param <: lhs_param`).
    /// - Return types are covariant (`lhs.body <: rhs.body`).
    fn constrain_func_subtyping(&mut self, lhs: &Interned<SigTy>, rhs: &Interned<SigTy>) {
        // Match positional and named parameters via `SigTy::matches`.
        for (lhs_param, rhs_param) in lhs.matches(rhs, None) {
            self.constrain_sig_input(rhs_param, lhs_param);
        }

        // Return type covariance.
        if let (Some(lhs_ret), Some(rhs_ret)) = (&lhs.body, &rhs.body) {
            self.constrain_sub(lhs_ret, rhs_ret);
        }
    }

    /// Constrains a partially applied function `lhs = f.with(args_w)` against an
    /// expected function type `rhs = (args_r) => ret_r`, respecting positional
    /// parameter shifts and named arguments already bound by `.with(...)`.
    fn constrain_with_func(
        &mut self,
        lhs: &Ty,
        _lhs_with: &Interned<SigWithTy>,
        rhs: &Interned<SigTy>,
    ) {
        let mut withs = Vec::new();
        let mut cur = lhs;
        while let Ty::With(w) = cur {
            withs.push(w.with.clone());
            cur = &w.sig;
        }
        // Fast path when the underlying target is already a concrete `Ty::Func`
        // (including every function with default arguments): match directly
        // without allocating `SigCheckDriver` / `ApplyTypeChecker` on the stack.
        if let Ty::Func(lhs_sig) = cur {
            self.constrain_sig_inputs(lhs_sig, rhs, Some(&withs));
            if let (Some(lhs_ret), Some(rhs_ret)) = (&lhs_sig.body, &rhs.body) {
                self.constrain_sub(lhs_ret, rhs_ret);
            }
            return;
        }
        // Keep deep `ApplyTypeChecker` stack frames bounded.
        if self.solver.constrain_depth >= 16 {
            return;
        }
        let scheme_hit = self
            .resolve_callee_scheme(cur)
            .filter(|(decl, _)| !self.solver.active_instantiations.contains(decl));
        if let Some((fn_decl, scheme)) = scheme_hit {
            self.solver.active_instantiations.push(fn_decl.clone());
            let mut target = self.instantiate_scheme(&scheme, self.solver.current_level);
            for w in withs.into_iter().rev() {
                target = Ty::With(SigWithTy::new(target.into(), w));
            }
            let mut poly_worker = ApplyTypeChecker {
                base: self,
                call_site: Span::detached(),
                call_raw_for_with: None,
                resultant: vec![],
                matched_any: false,
            };
            target.call(rhs, true, &mut poly_worker);
            poly_worker.base.solver.active_instantiations.pop();
            if let Some(rhs_ret) = &rhs.body {
                for ret in poly_worker.resultant {
                    self.constrain_sub(&ret, rhs_ret);
                }
            }
            let is_same_file = fn_decl
                .file_id()
                .is_some_and(|fid| Self::same_file_id(fid, self.ei.fid));
            if is_same_file {
                let mut local_worker = ApplyTypeChecker {
                    base: self,
                    call_site: Span::detached(),
                    call_raw_for_with: None,
                    resultant: vec![],
                    matched_any: false,
                };
                lhs.call(rhs, true, &mut local_worker);
            }
        } else {
            let mut worker = ApplyTypeChecker {
                base: self,
                call_site: Span::detached(),
                call_raw_for_with: None,
                resultant: vec![],
                matched_any: false,
            };
            lhs.call(rhs, true, &mut worker);
            if let Some(rhs_ret) = &rhs.body {
                for ret in worker.resultant {
                    self.constrain_sub(&ret, rhs_ret);
                }
            }
        }
    }

    /// Biunification for `(Ty::Var(v), Ty::Var(w))` with level extrusion,
    /// non-redundant concrete transitive propagation, and `PolarHints` flow.
    fn constrain_var_var(&mut self, v: &Interned<TypeVar>, w: &Interned<TypeVar>) {
        if v.def == w.def {
            return;
        }
        let has_v = self.info.vars.contains_key(&v.def);
        let has_w = self.info.vars.contains_key(&w.def);
        if !has_v && !has_w {
            return;
        }

        // Level extrusion only when an active inner-scope variable escapes into
        // an enclosing scope (`target_level < self.solver.current_level`).
        let lv = self.var_level(&v.def);
        let lw = self.var_level(&w.def);
        let cur_lv = self.solver.current_level;
        if has_v && has_w && lv > lw && lw < cur_lv {
            let v_ext = self.extrude(&Ty::Var(v.clone()), true, lw);
            self.constrain_sub(&v_ext, &Ty::Var(w.clone()));
            return;
        }
        if has_v && has_w && lw > lv && lv < cur_lv {
            let w_ext = self.extrude(&Ty::Var(w.clone()), false, lv);
            self.constrain_sub(&Ty::Var(v.clone()), &w_ext);
            return;
        }

        let max_bounds = self.solver.budget.max_var_bounds;
        let mut v_concrete_lbs = Vec::new();
        let mut w_concrete_ubs = Vec::new();
        let mut v_pos_hints = ValueHints::empty();
        let mut w_neg_hints = ValueHints::empty();

        if let Some(v_entry) = self.info.vars.get(&v.def) {
            let mut vb = v_entry.bounds.bounds().write();
            if vb.ubs.size() < max_bounds {
                vb.ubs.insert_mut(Ty::Var(w.clone()));
            }
            v_pos_hints = vb.hints.pos.clone();
            for lb in vb.lbs.iter() {
                if !matches!(lb, Ty::Var(_)) {
                    v_concrete_lbs.push(lb.clone());
                }
            }
        }
        self.record_input_upper_bound(&v.def, Ty::Var(w.clone()));

        if let Some(w_entry) = self.info.vars.get(&w.def) {
            let mut wb = w_entry.bounds.bounds().write();
            if wb.lbs.size() < max_bounds {
                wb.lbs.insert_mut(Ty::Var(v.clone()));
            }
            wb.hints.pos.join_mut(&v_pos_hints);
            w_neg_hints = wb.hints.neg.clone();
            for ub in wb.ubs.iter() {
                if !matches!(ub, Ty::Var(_)) {
                    w_concrete_ubs.push(ub.clone());
                }
            }
        }
        self.record_input_lower_bound(&w.def, Ty::Var(v.clone()));

        if !w_neg_hints.is_empty()
            && let Some(v_entry) = self.info.vars.get(&v.def)
        {
            v_entry
                .bounds
                .bounds()
                .write()
                .hints
                .neg
                .join_mut(&w_neg_hints);
        }

        // Propagate concrete lower bounds of `v` into `w` and concrete upper
        // bounds of `w` into `v`. This maintains full biunification transitive
        // closure without creating O(V^2) var-to-var edges.
        let w_ty = Ty::Var(w.clone());
        for lb in v_concrete_lbs {
            self.constrain_sub(&lb, &w_ty);
        }
        let v_ty = Ty::Var(v.clone());
        for ub in w_concrete_ubs {
            self.constrain_sub(&v_ty, &ub);
        }
    }

    /// Returns true if `ty` has nesting depth strictly greater than `limit`
    /// (used to stop unbounded equirecursive unrolling of `Binary`/`If` terms).
    fn ty_depth_exceeds(ty: &Ty, limit: usize) -> bool {
        if limit == 0 {
            return true;
        }
        let next = limit - 1;
        match ty {
            Ty::Binary(b) => {
                let [l, r] = b.operands();
                Self::ty_depth_exceeds(l, next) || Self::ty_depth_exceeds(r, next)
            }
            Ty::If(i) => {
                Self::ty_depth_exceeds(&i.cond, next)
                    || Self::ty_depth_exceeds(&i.then, next)
                    || Self::ty_depth_exceeds(&i.else_, next)
            }
            Ty::Union(v) | Ty::Inter(v) | Ty::Tuple(v) => {
                v.iter().any(|t| Self::ty_depth_exceeds(t, next))
            }
            Ty::Let(b) => {
                b.lbs.iter().any(|t| Self::ty_depth_exceeds(t, next))
                    || b.ubs.iter().any(|t| Self::ty_depth_exceeds(t, next))
            }
            Ty::Dict(rec) => rec.types.iter().any(|t| Self::ty_depth_exceeds(t, next)),
            Ty::WithRecord(ext) => {
                Self::ty_depth_exceeds(&ext.base, next)
                    || ext
                        .fields
                        .types
                        .iter()
                        .any(|t| Self::ty_depth_exceeds(t, next))
            }
            Ty::Func(sig) | Ty::Args(sig) | Ty::Pattern(sig) => {
                sig.inputs.iter().any(|t| Self::ty_depth_exceeds(t, next))
                    || sig
                        .body
                        .as_ref()
                        .is_some_and(|b| Self::ty_depth_exceeds(b, next))
            }
            Ty::With(with) => {
                Self::ty_depth_exceeds(&with.sig, next)
                    || with
                        .with
                        .inputs
                        .iter()
                        .any(|t| Self::ty_depth_exceeds(t, next))
            }
            Ty::Param(p) => Self::ty_depth_exceeds(&p.ty, next),
            Ty::Array(e) | Ty::Neg(e) => Self::ty_depth_exceeds(e, next),
            Ty::Unary(u) => Self::ty_depth_exceeds(&u.lhs, next),
            Ty::Select(sel) => Self::ty_depth_exceeds(&sel.ty, next),
            _ => false,
        }
    }

    /// Biunification for `(Ty::Var(v), rhs)` where `rhs` is not a `Ty::Var`.
    fn constrain_var_rhs(&mut self, v: &Interned<TypeVar>, rhs: &Ty) {
        crate::log_debug_ct!("constrain var {v:?} ⪯ {rhs:?}");
        if !self.info.vars.contains_key(&v.def) {
            return;
        }

        let lv = self.var_level(&v.def);
        let rhs = self.extrude(rhs, false, lv);
        if matches!(rhs, Ty::Any) {
            return;
        }
        if matches!(rhs, Ty::Binary(_) | Ty::If(_)) && Self::ty_depth_exceeds(&rhs, 4) {
            return;
        }

        let max_bounds = self.solver.budget.max_var_bounds;
        let lbs_snapshot: Vec<Ty> = {
            let w = self.info.vars.get(&v.def).unwrap();
            let mut wb = w.bounds.bounds().write();
            if let Ty::Value(ins) = &rhs {
                wb.hints.neg.join_one_mut(ins.clone());
            }
            let inserted = !wb.ubs.contains(&rhs) && wb.ubs.size() < max_bounds;
            if inserted {
                wb.ubs.insert_mut(rhs.clone());
                wb.lbs.iter().cloned().collect()
            } else {
                Vec::new()
            }
        };
        self.record_input_upper_bound(&v.def, rhs.clone());

        for lb in lbs_snapshot {
            self.constrain_sub(&lb, &rhs);
        }
    }

    /// Biunification for `(lhs, Ty::Var(v))` where `lhs` is not a `Ty::Var`.
    fn constrain_lhs_var(&mut self, lhs: &Ty, v: &Interned<TypeVar>) {
        if !self.info.vars.contains_key(&v.def) {
            return;
        }
        if matches!(lhs, Ty::Any) {
            return;
        }
        let max_lhs_depth = match lhs {
            Ty::Binary(_) => 3,
            Ty::If(_) => 4,
            _ => usize::MAX,
        };
        if max_lhs_depth != usize::MAX
            && (Self::ty_depth_exceeds(lhs, max_lhs_depth)
                || Self::type_contains_var(lhs, &v.def) != Some(false))
        {
            return;
        }

        let lv = self.var_level(&v.def);
        let lhs = self.extrude(lhs, true, lv);

        // Extract literal value hint BEFORE weak-variable widening!
        let pos_hint = match &lhs {
            Ty::Value(ins) => Some(ins.clone()),
            _ => None,
        };

        let max_bounds = self.solver.budget.max_var_bounds;
        let (bound, ubs_snapshot) = {
            let w = self.info.vars.get(&v.def).unwrap();
            let bound = self.weaken_constraint(&lhs, &w.bounds);
            crate::log_debug_ct!("constrain var {v:?} ⪰ {bound:?}");
            let mut wb = w.bounds.bounds().write();
            if let Some(ins) = pos_hint {
                wb.hints.pos.join_one_mut(ins);
            }
            let inserted = !wb.lbs.contains(&bound) && wb.lbs.size() < max_bounds;
            let ubs = if inserted {
                wb.lbs.insert_mut(bound.clone());
                wb.ubs.iter().cloned().collect()
            } else {
                Vec::new()
            };
            (bound, ubs)
        };
        self.record_input_lower_bound(&v.def, bound.clone());

        for ub in ubs_snapshot {
            self.constrain_sub(&bound, &ub);
        }
    }

    /// RHS union rule: `lhs <: (U1 | U2 | ... | Un)`.
    ///
    /// Unlike the legacy code (which mistakenly treated RHS unions as
    /// intersections and constrained `lhs` against every arm), we use
    /// disjoint-tag compatibility to dispatch `lhs` ONLY to the compatible
    /// union arm(s), preventing false contradictions (e.g., `Tuple <: None | Array<F>`
    /// constrains only `Tuple <: Array<F>`).
    fn constrain_into_union(&mut self, lhs: &Ty, arms: &[Ty]) {
        if arms.is_empty() {
            return;
        }
        if arms.len() == 1 {
            self.constrain_sub(lhs, &arms[0]);
            return;
        }

        // Check if any arm is a negation `~B`: `A <: (Rest | ~B)` => `(A & B) <: Rest`.
        if let Some(neg_idx) = arms.iter().position(|t| matches!(t, Ty::Neg(_)))
            && let Ty::Neg(b) = &arms[neg_idx]
        {
            let rest: Vec<Ty> = arms
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != neg_idx)
                .map(|(_, t)| t.clone())
                .collect();
            let new_lhs = normalize_boolean(&Ty::from_inter(vec![lhs.clone(), b.as_ref().clone()]));
            if !matches!(new_lhs, Ty::Builtin(BuiltinTy::Never)) {
                let new_rhs = Ty::from_types(rest.into_iter());
                self.constrain_sub(&new_lhs, &new_rhs);
            }
            return;
        }

        // Always propagate `TypeOf` witness arms: `type(x)` evaluates to
        // `Union([Type(type), Unary(TypeOf, x)])`, so `int <: type(x)` must
        // reach the `TypeOf` arm.
        let mut matched_type_of = false;
        for arm in arms {
            if let Ty::Unary(u) = arm
                && u.op == UnaryOp::TypeOf
            {
                self.constrain_sub(lhs, arm);
                matched_type_of = true;
            }
        }
        if matched_type_of {
            return;
        }

        // Tag-dispatch: collect arms compatible with `lhs`.
        let lhs_tag = Self::concrete_tag(lhs);
        let mut compatible = Vec::new();
        for arm in arms {
            if Self::arm_compatible_with_lhs(lhs, lhs_tag, arm) {
                compatible.push(arm);
            }
        }

        // If exactly one arm is compatible (or all compatible arms are structured
        // matches like Dict/Stroke or Array/Tuple), constrain against them.
        if compatible.len() == 1 {
            self.constrain_sub(lhs, compatible[0]);
        } else if compatible.len() > 1 && lhs.is_dict() {
            // For dictionary literals constrained against e.g. `Stroke | Dict`,
            // only constrain against dictionary-like arms.
            for arm in compatible {
                if arm.is_dict() || Self::is_builtin_dict_domain(arm) {
                    self.constrain_sub(lhs, arm);
                }
            }
        } else if compatible.len() > 1
            && matches!(lhs, Ty::Array(_) | Ty::Tuple(_))
            && compatible
                .iter()
                .all(|arm| Self::concrete_tag(arm) == Some(TypstTag::Array))
        {
            // For array/tuple literals constrained against e.g. `Type(array) | Array<F>`,
            // constrain against the structured array/tuple arm(s).
            for arm in compatible {
                if matches!(arm, Ty::Array(_) | Ty::Tuple(_)) {
                    self.constrain_sub(lhs, arm);
                }
            }
        }
    }

    /// LHS intersection rule: `(A1 & A2 & ... & An) <: rhs`.
    fn constrain_from_inter(&mut self, arms: &[Ty], rhs: &Ty) {
        if arms.is_empty() {
            return;
        }
        if arms.len() == 1 {
            self.constrain_sub(&arms[0], rhs);
            return;
        }

        // Negation rewrite: `(Rest & ~B) <: C` => `Rest <: (B | C)`.
        if let Some(neg_idx) = arms.iter().position(|t| matches!(t, Ty::Neg(_)))
            && let Ty::Neg(b) = &arms[neg_idx]
        {
            let rest: Vec<Ty> = arms
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != neg_idx)
                .map(|(_, t)| t.clone())
                .collect();
            let new_lhs = Ty::from_inter(rest);
            let new_rhs = Ty::from_types([b.as_ref().clone(), rhs.clone()].into_iter());
            self.constrain_sub(&new_lhs, &new_rhs);
            return;
        }

        // Propagate into any type-variable or tag-compatible conjunct.
        let rhs_tag = Self::concrete_tag(rhs);
        for arm in arms {
            if matches!(arm, Ty::Var(_))
                || rhs_tag.is_none()
                || Self::concrete_tag(arm) == rhs_tag
                || (arm.is_dict() && Self::is_builtin_dict_domain(rhs))
            {
                self.constrain_sub(arm, rhs);
            }
        }
    }

    fn concrete_tag(ty: &Ty) -> Option<TypstTag> {
        match ty {
            Ty::Dict(_) | Ty::WithRecord(_) => Some(TypstTag::Dict),
            Ty::Array(_) | Ty::Tuple(_) => Some(TypstTag::Array),
            Ty::Func(_) | Ty::With(_) => Some(TypstTag::Func),
            Ty::Boolean(_) => Some(TypstTag::Bool),
            Ty::Value(ins) => Some(TypstTag::from_value(&ins.val)),
            Ty::Builtin(b) => TypstTag::from_builtin(b),
            Ty::Unary(u) if u.op == UnaryOp::Context => Some(TypstTag::Content),
            Ty::Binary(b)
                if matches!(
                    b.op,
                    typst::syntax::ast::BinOp::Assign
                        | typst::syntax::ast::BinOp::AddAssign
                        | typst::syntax::ast::BinOp::SubAssign
                        | typst::syntax::ast::BinOp::MulAssign
                        | typst::syntax::ast::BinOp::DivAssign
                ) =>
            {
                Some(TypstTag::None)
            }
            _ => None,
        }
    }

    fn is_builtin_dict_domain(ty: &Ty) -> bool {
        matches!(
            ty,
            Ty::Builtin(
                BuiltinTy::Stroke
                    | BuiltinTy::Margin
                    | BuiltinTy::Inset
                    | BuiltinTy::Outset
                    | BuiltinTy::Radius
                    | BuiltinTy::TextFont
            )
        )
    }

    fn arm_compatible_with_lhs(lhs: &Ty, lhs_tag: Option<TypstTag>, arm: &Ty) -> bool {
        if matches!(arm, Ty::Any | Ty::Var(_)) {
            return true;
        }
        if lhs.is_dict() && Self::is_builtin_dict_domain(arm) {
            return true;
        }
        match (lhs_tag, Self::concrete_tag(arm)) {
            (Some(lt), Some(rt)) => lt == rt,
            // Open/non-tagged LHS (e.g. Select, Unary): conservatively compatible.
            (None, _) | (_, None) => true,
        }
    }

    /// Level extrusion: copies any variable inside `ty` whose level
    /// exceeds `target_level` down to `target_level`, preserving polarity
    /// soundness (`v <: nv` in positive polarity, `nv <: v` in negative polarity).
    pub(crate) fn extrude(&mut self, ty: &Ty, pol: bool, target_level: u32) -> Ty {
        // Fast path: extrusion only applies while inside a scope strictly deeper
        // than `target_level` (escaping inner variables to an enclosing level).
        if self.solver.current_level <= target_level {
            return ty.clone();
        }
        let mut cache = FxHashMap::default();
        let mut node_cache = FxHashMap::default();
        let mut steps = 0usize;
        self.extrude_rec(
            ty,
            pol,
            target_level,
            &mut cache,
            &mut node_cache,
            0,
            &mut steps,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn extrude_rec(
        &mut self,
        ty: &Ty,
        pol: bool,
        target_level: u32,
        cache: &mut FxHashMap<(DeclExpr, bool), Interned<TypeVar>>,
        node_cache: &mut FxHashMap<(std::mem::Discriminant<Ty>, usize, bool), Ty>,
        depth: usize,
        steps: &mut usize,
    ) -> Ty {
        const MAX_EXTRUDE_DEPTH: usize = 64;
        const MAX_EXTRUDE_STEPS: usize = 4_096;

        if depth > MAX_EXTRUDE_DEPTH || *steps >= MAX_EXTRUDE_STEPS {
            return ty.clone();
        }
        *steps += 1;

        let node_key = ty.interned_id().map(|(disc, addr)| (disc, addr, pol));
        if let Some(key) = node_key
            && let Some(cached) = node_cache.get(&key)
        {
            return cached.clone();
        }

        let res = match ty {
            Ty::Any | Ty::Boolean(_) | Ty::Builtin(_) | Ty::Value(_) => ty.clone(),
            Ty::Var(v) => {
                let lv = self.var_level(&v.def);
                if lv <= target_level || !self.info.vars.contains_key(&v.def) {
                    return ty.clone();
                }
                if let Some(existing) = cache.get(&(v.def.clone(), pol)) {
                    return Ty::Var(existing.clone());
                }

                let nv = self.fresh_var(v.name.clone(), target_level);
                cache.insert((v.def.clone(), pol), nv.clone());

                let max_bounds = self.solver.budget.max_var_bounds;
                if pol {
                    // Positive extrusion: `v <: nv`.
                    let (v_lbs, v_pos_hints) = {
                        let v_entry = self.info.vars.get(&v.def).unwrap();
                        let mut vb = v_entry.bounds.bounds().write();
                        if vb.ubs.size() < max_bounds {
                            vb.ubs.insert_mut(Ty::Var(nv.clone()));
                        }
                        let lbs: Vec<Ty> = vb
                            .lbs
                            .iter()
                            .filter(|b| !matches!(b, Ty::Var(_)))
                            .cloned()
                            .collect();
                        (lbs, vb.hints.pos.clone())
                    };
                    {
                        let nv_entry = self.info.vars.get(&nv.def).unwrap();
                        let mut nvb = nv_entry.bounds.bounds().write();
                        nvb.lbs.insert_mut(Ty::Var(v.clone()));
                        nvb.hints.pos.join_mut(&v_pos_hints);
                    }
                    for lb in v_lbs {
                        let lb_ext = self.extrude_rec(
                            &lb,
                            true,
                            target_level,
                            cache,
                            node_cache,
                            depth + 1,
                            steps,
                        );
                        self.constrain_sub(&lb_ext, &Ty::Var(nv.clone()));
                    }
                } else {
                    // Negative extrusion: `nv <: v`.
                    let (v_ubs, v_neg_hints) = {
                        let v_entry = self.info.vars.get(&v.def).unwrap();
                        let mut vb = v_entry.bounds.bounds().write();
                        if vb.lbs.size() < max_bounds {
                            vb.lbs.insert_mut(Ty::Var(nv.clone()));
                        }
                        let ubs: Vec<Ty> = vb
                            .ubs
                            .iter()
                            .filter(|b| !matches!(b, Ty::Var(_)))
                            .cloned()
                            .collect();
                        (ubs, vb.hints.neg.clone())
                    };
                    {
                        let nv_entry = self.info.vars.get(&nv.def).unwrap();
                        let mut nvb = nv_entry.bounds.bounds().write();
                        nvb.ubs.insert_mut(Ty::Var(v.clone()));
                        nvb.hints.neg.join_mut(&v_neg_hints);
                    }
                    for ub in v_ubs {
                        let ub_ext = self.extrude_rec(
                            &ub,
                            false,
                            target_level,
                            cache,
                            node_cache,
                            depth + 1,
                            steps,
                        );
                        self.constrain_sub(&Ty::Var(nv.clone()), &ub_ext);
                    }
                }

                Ty::Var(nv)
            }
            other => other.map_children_polar(pol, &mut |child, p| {
                self.extrude_rec(child, p, target_level, cache, node_cache, depth + 1, steps)
            }),
        };

        if let Some(key) = node_key {
            node_cache.insert(key, res.clone());
        }
        res
    }

    /// Resolves a cached [`PolyScheme`] for an unambiguous call target
    /// (including `mod.f`, which `check_select` wraps as `Select(mod, "f") | Var(f)`).
    pub(crate) fn resolve_callee_scheme(&self, callee: &Ty) -> Option<(DeclExpr, Arc<PolyScheme>)> {
        match callee {
            Ty::Var(v) => self
                .info
                .get_or_build_scheme(&v.def)
                .map(|s| (v.def.clone(), s)),
            Ty::Union(items) => {
                // Only use the single-scheme fast path when there is exactly one
                // non-Select arm (e.g. `Select(mod, "f") | Var(f)`). If a union
                // contains multiple concrete targets (e.g. `alpha | beta`), fall
                // back to normal union call traversal so every target contributes.
                let mut single = None;
                for item in items.iter() {
                    if matches!(item, Ty::Select(_)) {
                        continue;
                    }
                    if single.is_some() {
                        return None;
                    }
                    single = Some(item);
                }
                single.and_then(|item| self.resolve_callee_scheme(item))
            }
            _ => None,
        }
    }

    /// Instantiates a compact [`PolyScheme`] at `target_level` in `O(|scheme|)`,
    /// allocating one fresh solver variable per surviving [`SchemeVar`].
    pub(crate) fn instantiate_scheme(&mut self, scheme: &PolyScheme, target_level: u32) -> Ty {
        if scheme.vars.is_empty() {
            return scheme.body.clone();
        }

        let mut subst = FxHashMap::default();
        let mut fresh_vars = Vec::with_capacity(scheme.vars.len());
        for sv in &scheme.vars {
            let fv = self.fresh_var(sv.name.clone(), target_level);
            if sv.is_weak
                && let Some(entry) = self.info.vars.get_mut(&fv.def)
            {
                entry.weaken();
            }
            if !sv.hints.is_empty()
                && let Some(entry) = self.info.vars.get(&fv.def)
            {
                entry.bounds.bounds().write().hints.join_mut(&sv.hints);
            }
            subst.insert(sv.def.clone(), fv.clone());
            fresh_vars.push((sv, fv));
        }

        if subst.is_empty() {
            return scheme.body.clone();
        }

        let mut memo = FxHashMap::default();
        for (sv, fv) in fresh_vars {
            let fv_ty = Ty::Var(fv);
            for lb in &sv.lbs {
                let lb_sub = Self::subst_scheme_vars(lb, &subst, &mut memo, 0);
                self.constrain_sub(&lb_sub, &fv_ty);
            }
            for ub in &sv.ubs {
                let ub_sub = Self::subst_scheme_vars(ub, &subst, &mut memo, 0);
                self.constrain_sub(&fv_ty, &ub_sub);
            }
        }

        Self::subst_scheme_vars(&scheme.body, &subst, &mut memo, 0)
    }

    fn subst_scheme_vars(
        ty: &Ty,
        subst: &FxHashMap<DeclExpr, Interned<TypeVar>>,
        memo: &mut FxHashMap<(std::mem::Discriminant<Ty>, usize), Ty>,
        depth: usize,
    ) -> Ty {
        const MAX_SUBST_DEPTH: usize = 64;
        if depth > MAX_SUBST_DEPTH {
            return ty.clone();
        }

        let node_key = ty.interned_id();
        if let Some(key) = node_key
            && let Some(cached) = memo.get(&key)
        {
            return cached.clone();
        }

        let res = match ty {
            Ty::Any | Ty::Boolean(_) | Ty::Builtin(_) | Ty::Value(_) => ty.clone(),
            Ty::Var(v) => subst
                .get(&v.def)
                .map(|fv| Ty::Var(fv.clone()))
                .unwrap_or_else(|| ty.clone()),
            other => other.map_children_polar(true, &mut |child, _| {
                Self::subst_scheme_vars(child, subst, memo, depth + 1)
            }),
        };

        if let Some(key) = node_key {
            memo.insert(key, res.clone());
        }
        res
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn higher_order_callback_ctx_propagates_single_file() {
        let source = concat!(
            "#let get-ctx(callback) = {\n",
            "  (ctx => {\n",
            "    let body = callback(ctx)\n",
            "    (ctx: ctx, body: body)\n",
            "  },)\n",
            "}\n",
            "#let run-el(ctx, ef) = {\n",
            "  let r = ef(ctx)\n",
            "  r\n",
            "}\n",
            "#let canvas(body) = {\n",
            "  let ctx = (version: \"0.5.2\", length: 1cm, debug: false, prev: (pt: (0, 0, 0)))\n",
            "  for el in body {\n",
            "    run-el(ctx, el)\n",
            "  }\n",
            "}\n",
            "#canvas(get-ctx(my-ctx => { my-ctx.version }))\n",
        );

        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);
                let my_ctx = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "my-ctx")
                    .expect("my-ctx param var must exist");
                let simplified = info.simplify(my_ctx.as_type(), false);
                let desc = format!("{simplified:?}");
                assert!(
                    desc.contains("version") && desc.contains("length") && desc.contains("prev"),
                    "expected my-ctx to receive ctx record fields, got: {desc}"
                );
            });
        });
    }

    #[test]
    fn biunification_transitivity_and_function_variance() {
        let source = concat!(
            "#let apply-it(f, x) = f(x)\n",
            "#let res = apply-it(v => v, (alpha: 1, beta: \"hi\"))\n",
        );

        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);
                let v_var = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "v")
                    .expect("callback param v must exist");
                let v_ty = format!("{:?}", info.simplify(v_var.as_type(), false));
                assert!(
                    v_ty.contains("alpha") && v_ty.contains("beta"),
                    "expected v to receive record from apply-it, got: {v_ty}"
                );
                let res_var = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "res")
                    .expect("res must exist");
                let res_ty = format!("{:?}", info.simplify(res_var.as_type(), true));
                assert!(
                    res_ty.contains("alpha") && res_ty.contains("beta"),
                    "expected res to receive covariant return type, got: {res_ty}"
                );
            });
        });
    }

    #[test]
    fn equirecursive_cycle_terminates_cleanly() {
        let source = "#let loop-fn(x) = loop-fn((next: x))
#let v = loop-fn(1)
";
        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);
                assert!(info.vars.values().any(|v| v.name().as_ref() == "loop-fn"));
            });
        });
    }

    #[test]
    fn value_hints_propagate_through_var_edges() {
        let source = r#"
#let id(x) = x
#let mode = "dark"
#let copied = mode
#let res = id(copied)
"#;
        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);
                let copied = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "copied")
                    .expect("copied must exist");
                let hints = copied.bounds.bounds().read().hints.pos.clone();
                assert!(
                    !hints.is_empty(),
                    "expected copied.hints.pos to receive literal hint from mode"
                );
            });
        });
    }

    #[test]
    fn cross_file_cetz_cps_chain_propagates_ctx() {
        let source = r#"
/// path: process.typ
#let element(ctx, element-func, compute-bounds: true) = {
  let element
  (ctx, ..element,) = element-func(ctx)
  (ctx: ctx, drawables: ())
}

#let many(ctx, body, compute-bounds: true) = {
  let drawables = ()
  for el in body {
    let r = element(ctx, el, compute-bounds: compute-bounds)
    ctx = r.ctx
  }
  (ctx: ctx, drawables: drawables)
}

-----
/// path: canvas.typ
#import "process.typ"

/// - body (none, array): Elements to draw.
#let canvas(length: 1cm, debug: false, body) = context {
  let ctx = (
    version: "0.5.2",
    length: length,
    debug: debug,
    prev: (pt: (0.0, 0.0, 0.0)),
    marks: (marks: (:), mnemonics: (:)),
    shared-state: (:),
  )
  let (ctx, drawables) = process.many(ctx, body)
  []
}

-----
/// path: grouping.typ
#import "process.typ"

#let get-ctx(callback) = {
  (ctx => {
    let body = callback(ctx)
    if body != none {
      let (ctx, drawables) = process.many(ctx, body, compute-bounds: false)
      return (ctx: ctx, drawables: drawables)
    }
    return (ctx: ctx)
  },)
}

-----
#import "canvas.typ": canvas
#import "grouping.typ": get-ctx

#let line(a, b) = ((ctx => (ctx: ctx, drawables: ())),)

#canvas({
  line((0, 0), (1, 1))
  get-ctx(user-ctx => {
    user-ctx.version
  })
})
"#;

        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);
                let user_ctx = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "user-ctx")
                    .expect("user-ctx param must exist");
                let simplified = info.simplify(user_ctx.as_type(), false);
                let desc = format!("{simplified:?}");
                assert!(
                    desc.contains("version")
                        && desc.contains("length")
                        && desc.contains("debug")
                        && desc.contains("prev")
                        && desc.contains("marks")
                        && desc.contains("shared-state"),
                    "expected cross-file user-ctx to receive all ctx fields, got: {desc}"
                );
            });
        });
    }

    #[test]
    fn nested_get_ctx_propagates_ctx_through_callback_return() {
        let source = r#"
/// path: process.typ
#let element(ctx, element-func, compute-bounds: true) = {
  let element
  (ctx, ..element,) = element-func(ctx)
  (ctx: ctx, drawables: ())
}

/// - body (array): Elements to draw.
#let many(ctx, body, compute-bounds: true) = {
  let drawables = ()
  for el in body {
    let r = element(ctx, el, compute-bounds: compute-bounds)
    ctx = r.ctx
  }
  (ctx: ctx, drawables: drawables)
}

-----
/// path: canvas.typ
#import "process.typ"

/// - body (none, array): Elements to draw.
#let canvas(length: 1cm, debug: false, body) = context {
  let ctx = (
    version: "0.5.2",
    length: length,
    debug: debug,
    prev: (pt: (0.0, 0.0, 0.0)),
    marks: (marks: (:), mnemonics: (:)),
    shared-state: (:),
  )
  let (ctx, drawables) = process.many(ctx, body)
  []
}

-----
/// path: grouping.typ
#import "process.typ"

#let get-ctx(callback) = {
  assert(type(callback) == function)
  (ctx => {
    let body = callback(ctx)
    if body != none {
      let (ctx, drawables) = process.many(ctx, body, compute-bounds: false)
      return (ctx: ctx, drawables: drawables)
    }
    return (ctx: ctx)
  },)
}

-----
#import "canvas.typ": canvas
#import "grouping.typ": get-ctx

#let line(a, b) = ((ctx => (ctx: ctx, drawables: ())),)

#let my-diagram() = canvas({
  get-ctx(ctx1 => {
    line((0, 0), (1, 1))
    get-ctx(ctx2 => {
      ctx2.version
    })
  })
})
"#;

        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);
                for param_name in ["ctx1", "ctx2"] {
                    let var = info
                        .vars
                        .values()
                        .find(|v| v.name().as_ref() == param_name)
                        .unwrap_or_else(|| panic!("{param_name} param must exist"));
                    let simplified = info.simplify(var.as_type(), false);
                    let desc = format!("{simplified:?}");
                    assert!(
                        desc.contains("version")
                            && desc.contains("length")
                            && desc.contains("debug")
                            && desc.contains("prev")
                            && desc.contains("marks")
                            && desc.contains("shared-state"),
                        "expected nested {param_name} to receive all ctx fields, got: {desc}"
                    );
                }
            });
        });
    }

    #[test]
    fn nested_function_preserves_captured_enclosing_param() {
        let source = r#"
#let echo(d: "fallback") = {
  let get() = d
  get()
}
#let demo(title) = {
  let result = echo(d: (title: title))
  result
}
"#;
        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);
                let result = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "result")
                    .expect("result must exist");
                let desc = format!("{:?}", info.simplify(result.as_type(), true));
                assert!(
                    desc.contains("title"),
                    "expected nested function to preserve captured param d, got: {desc}"
                );
            });
        });
    }

    #[test]
    fn union_callee_preserves_all_target_return_types() {
        let source = r#"
#let alpha() = 1
#let beta() = "text"
#let run(flag) = {
  let actions = if flag { (go: alpha) } else { (go: beta) }
  let out = (actions.go)()
  out
}
"#;
        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);
                let out = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "out")
                    .expect("out must exist");
                let desc = format!("{:?}", info.simplify(out.as_type(), true));
                assert!(
                    desc.contains('1') && desc.contains("text"),
                    "expected union callee to preserve both return types, got: {desc}"
                );
            });
        });
    }

    #[test]
    fn reassigned_function_invalidates_cached_scheme() {
        let source = r#"
#let render() = 1
#let first = render()
#{ render = () => "new" }
#let second = render()
"#;
        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);
                let second = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "second")
                    .expect("second must exist");
                let desc = format!("{:?}", info.simplify(second.as_type(), true));
                assert!(
                    desc.contains("new"),
                    "expected reassigned render() to return \"new\", got: {desc}"
                );
            });
        });
    }

    #[test]
    fn higher_order_with_partial_application_shifts_params() {
        let source = r#"
#let run(callback) = callback((alpha: 1))
#let choose(prefix, config) = config
#let out = run(choose.with("prefix"))

#let invoke(cb) = cb()
#let capture(..options) = options
#let opts = invoke(capture.with(accent: red))
"#;
        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);
                let out = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "out")
                    .expect("out must exist");
                let desc = format!("{:?}", info.simplify(out.as_type(), true));
                assert!(
                    desc.contains("alpha"),
                    "expected choose.with(\"prefix\") to bind config to (alpha: 1), got: {desc}"
                );
                let opts = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "opts")
                    .expect("opts must exist");
                let opts_desc = format!("{:?}", info.simplify(opts.as_type(), true));
                assert!(
                    opts_desc.contains("accent"),
                    "expected capture.with(accent: red) to retain named rest arg, got: {opts_desc}"
                );
            });
        });
    }
}
