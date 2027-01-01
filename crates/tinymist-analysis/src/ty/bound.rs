use std::ops::Deref;

use typst::foundations::{self, Func};

use crate::syntax::DeclExpr;
use crate::ty::prelude::*;

/// A trait for checking the bounds of a type.
pub trait BoundChecker: Sized + TyCtx {
    /// Collects the bounds of a type.
    fn collect(&mut self, ty: &Ty, pol: bool);

    /// Collects the bounds of a type while preserving the active traversal
    /// context (cycle guard, step budget, and recursion depth limit).
    fn collect_with_ctx(&mut self, ty: &Ty, pol: bool, _ctx: &mut BoundCheckContext) {
        self.collect(ty, pol);
    }

    /// Checks the bounds of a variable.
    fn check_var(&mut self, u: &Interned<TypeVar>, pol: bool, ctx: &mut BoundCheckContext) {
        ctx.check_var_rec(u, pol, self);
    }

    /// Checks the bounds of a variable recursively.
    fn check_var_rec(&mut self, u: &Interned<TypeVar>, pol: bool) {
        let mut ctx = BoundCheckContext::default();
        ctx.check_var_rec(u, pol, self);
    }
}

/// A predicate for checking the bounds of a type.
#[derive(BindTyCtx)]
#[bind(0)]
pub struct BoundPred<'a, T: TyCtx, F>(pub &'a T, pub F);

impl<'a, T: TyCtx, F> BoundPred<'a, T, F> {
    /// Creates a new bound predicate.
    pub fn new(t: &'a T, f: F) -> Self {
        Self(t, f)
    }
}

impl<T: TyCtx, F> BoundChecker for BoundPred<'_, T, F>
where
    F: FnMut(&Ty, bool),
{
    fn collect(&mut self, ty: &Ty, pol: bool) {
        self.1(ty, pol);
    }
}

/// A source of documentation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DocSource {
    /// A variable source.
    Var(Interned<TypeVar>),
    /// An (value) instance source.
    Ins(Interned<InsTy>),
    /// A builtin type source.
    Builtin(BuiltinTy),
}

impl DocSource {
    /// Casts doc source to a function.
    pub fn as_func(&self) -> Option<Func> {
        match self {
            Self::Var(..) => None,
            Self::Builtin(BuiltinTy::Type(ty)) => Some(ty.constructor().ok()?),
            Self::Builtin(BuiltinTy::Element(ty)) => Some((*ty).into()),
            Self::Builtin(..) => None,
            Self::Ins(ins_ty) => match &ins_ty.val {
                foundations::Value::Func(func) => Some(func.clone()),
                foundations::Value::Type(ty) => Some(ty.constructor().ok()?),
                _ => None,
            },
        }
    }
}

impl Ty {
    /// Checks if the given type has bounds (is combinated).
    pub fn has_bounds(&self) -> bool {
        matches!(self, Ty::Union(_) | Ty::Inter(_) | Ty::Let(_) | Ty::Var(_))
    }

    /// Converts a type to doc source.
    pub fn as_source(&self) -> Option<DocSource> {
        match self {
            Ty::Builtin(ty @ (BuiltinTy::Type(..) | BuiltinTy::Element(..))) => {
                Some(DocSource::Builtin(ty.clone()))
            }
            Ty::Value(ty) => match &ty.val {
                foundations::Value::Type(..) | foundations::Value::Func(..) => {
                    Some(DocSource::Ins(ty.clone()))
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// Gets the sources of the given type.
    pub fn sources(&self) -> Vec<DocSource> {
        let mut results = vec![];
        fn collect(ty: &Ty, results: &mut Vec<DocSource>) {
            use Ty::*;
            if let Some(src) = ty.as_source() {
                results.push(src);
                return;
            }
            match ty {
                Any | Boolean(_) | If(..) | Builtin(..) | Value(..) => {}
                Dict(..) | WithRecord(..) | Array(..) | Tuple(..) | Func(..) | Args(..)
                | Pattern(..) => {}
                Unary(..) | Binary(..) | Neg(..) => {}
                Param(ty) => {
                    // todo: doc source can be param ty
                    collect(&ty.ty, results);
                }
                Union(ty) | Inter(ty) => {
                    for ty in ty.iter() {
                        collect(ty, results);
                    }
                }
                Let(ty) => {
                    for ty in ty.ubs.iter() {
                        collect(ty, results);
                    }
                    for ty in ty.lbs.iter() {
                        collect(ty, results);
                    }
                }
                Var(ty) => {
                    results.push(DocSource::Var(ty.clone()));
                }
                With(ty) => collect(&ty.sig, results),
                Select(ty) => {
                    // todo: do this correctly
                    if matches!(ty.select.deref(), "with" | "where") {
                        collect(&ty.ty, results);
                    }

                    // collect(&ty.ty, results)
                }
            }
        }

        collect(self, &mut results);
        results
    }

    /// Profiles the bounds of the given type.
    pub fn bounds(&self, pol: bool, checker: &mut impl BoundChecker) {
        let mut ctx = BoundCheckContext::default();
        ctx.ty(self, pol, checker);
    }
}

/// A context for checking the bounds of a type.
#[derive(Default)]
pub struct BoundCheckContext {
    visiting: FxHashSet<(DeclExpr, bool)>,
    visited_nodes: FxHashSet<(std::mem::Discriminant<Ty>, usize, bool)>,
    kept_temps: Vec<Ty>,
    steps: usize,
    depth: usize,
    shadow_depth: usize,
}

impl BoundCheckContext {
    const STEP_BUDGET: usize = 100_000;
    const MAX_DEPTH: usize = 64;

    /// Enters one traversal step, enforcing both total step and recursion depth
    /// limits. Callers that receive `true` must pair it with [`Self::leave`].
    pub fn enter(&mut self) -> bool {
        if self.steps >= Self::STEP_BUDGET || self.depth >= Self::MAX_DEPTH {
            return false;
        }
        self.steps += 1;
        self.depth += 1;
        true
    }

    /// Leaves one traversal step previously entered via [`Self::enter`].
    pub fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    /// Pins a temporary `Ty` (e.g. from `normalize_boolean`) for the lifetime
    /// of this traversal so `interned_id()` raw addresses cannot be recycled.
    pub(crate) fn keep_temp(&mut self, ty: Ty) {
        self.kept_temps.push(ty);
    }

    /// Enters a context-dependent scope (e.g. `WithRecord` field shadowing or
    /// `With` partial-application args) where node-level memoization must be
    /// bypassed so scoped visits do not suppress other contexts.
    pub(crate) fn enter_shadow(&mut self) {
        self.shadow_depth += 1;
    }

    /// Leaves a field-shadowing scope entered via [`Self::enter_shadow`].
    pub(crate) fn leave_shadow(&mut self) {
        self.shadow_depth = self.shadow_depth.saturating_sub(1);
    }

    /// Checks the bounds of multiple types.
    fn tys<'a>(&mut self, tys: impl Iterator<Item = &'a Ty>, pol: bool, c: &mut impl BoundChecker) {
        for ty in tys {
            self.ty(ty, pol, c);
        }
    }

    /// Recursively checks a variable while preserving this traversal's cycle guard.
    pub fn check_var_rec(
        &mut self,
        u: &Interned<TypeVar>,
        pol: bool,
        checker: &mut impl BoundChecker,
    ) {
        if !self.enter() {
            return;
        }

        let key = (u.def.clone(), pol);
        if !self.visiting.insert(key.clone()) {
            self.leave();
            return;
        }

        if let Some(w) = checker.global_bounds(u, pol) {
            self.tys(w.ubs.iter(), pol, checker);
            self.tys(w.lbs.iter(), !pol, checker);
        }

        self.visiting.remove(&key);
        self.leave();
    }

    /// Checks the bounds of a type.
    pub fn ty(&mut self, ty: &Ty, pol: bool, checker: &mut impl BoundChecker) {
        if !self.enter() {
            return;
        }

        if self.shadow_depth == 0
            && matches!(ty, Ty::Union(_) | Ty::Inter(_) | Ty::Let(_))
            && let Some((disc, addr)) = ty.interned_id()
            && !self.visited_nodes.insert((disc, addr, pol))
        {
            self.leave();
            return;
        }

        match ty {
            Ty::Union(u) => {
                self.tys(u.iter(), pol, checker);
            }
            Ty::Inter(u) => {
                let norm = super::dnf::normalize_boolean(ty);
                if matches!(norm, Ty::Builtin(BuiltinTy::Never)) {
                    // Contradictory intersection has no inhabited surface.
                } else if norm != *ty {
                    self.keep_temp(norm.clone());
                    self.ty(&norm, pol, checker);
                } else {
                    self.tys(u.iter(), pol, checker);
                }
            }
            Ty::Neg(_) => {
                let norm = super::dnf::normalize_boolean(ty);
                if !matches!(norm, Ty::Builtin(BuiltinTy::Never)) && norm != *ty {
                    self.keep_temp(norm.clone());
                    self.ty(&norm, pol, checker);
                }
            }
            Ty::Let(u) => {
                self.tys(u.ubs.iter(), pol, checker);
                self.tys(u.lbs.iter(), !pol, checker);
            }
            Ty::Var(u) => checker.check_var(u, pol, self),
            // todo: calculate these operators
            // Ty::Select(_) => {}
            // Ty::Unary(_) => {}
            // Ty::Binary(_) => {}
            // Ty::If(_) => {}
            ty => checker.collect_with_ctx(ty, pol, self),
        }

        self.leave();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::Decl;

    struct HookChecker {
        bounds: FxHashMap<DeclExpr, DynTypeBounds>,
        hooks: Vec<DeclExpr>,
    }

    impl TyCtx for HookChecker {
        fn local_bind_of(&self, _var: &Interned<TypeVar>) -> Option<Ty> {
            None
        }

        fn global_bounds(&self, var: &Interned<TypeVar>, _pol: bool) -> Option<DynTypeBounds> {
            self.bounds.get(&var.def).cloned()
        }
    }

    impl BoundChecker for HookChecker {
        fn collect(&mut self, _ty: &Ty, _pol: bool) {}

        fn check_var(&mut self, var: &Interned<TypeVar>, pol: bool, ctx: &mut BoundCheckContext) {
            self.hooks.push(var.def.clone());
            ctx.check_var_rec(var, pol, self);
        }
    }

    #[test]
    fn custom_var_hook_preserves_cycle_guard() {
        let a = TypeVar::new("a".into(), Decl::lit("a").into());
        let b = TypeVar::new("b".into(), Decl::lit("b").into());

        let mut a_bounds = DynTypeBounds::default();
        a_bounds.ubs.insert_mut(Ty::Var(b.clone()));
        let mut b_bounds = DynTypeBounds::default();
        b_bounds.ubs.insert_mut(Ty::Var(a.clone()));

        let mut checker = HookChecker {
            bounds: [(a.def.clone(), a_bounds), (b.def.clone(), b_bounds)]
                .into_iter()
                .collect(),
            hooks: vec![],
        };

        Ty::Var(a.clone()).bounds(true, &mut checker);

        assert_eq!(
            checker.hooks,
            vec![a.def.clone(), b.def.clone(), a.def.clone()]
        );
    }
}
