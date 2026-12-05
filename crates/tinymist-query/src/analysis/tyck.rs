//! Type checking on source file

use std::{collections::hash_map::Entry, sync::Arc};

use rustc_hash::{FxHashMap, FxHashSet};
use tinymist_derive::BindTyCtx;

use super::{
    BuiltinTy, DependencyAdmission, DynTypeBounds, FlowVarKind, SharedContext, TyCtxMut, TypeInfo,
    TypeVar, TypeVarBounds, prelude::*,
};
use crate::{
    docs::UntypedDefDocs,
    syntax::{Decl, DeclExpr, Expr, ExprInfo, ScopeId, UnaryOp},
    ty::*,
};

mod apply;
mod docs;
mod flow;
mod scope;
mod select;
mod solver;
mod syntax;
mod witness;

pub(crate) use apply::*;
pub(crate) use flow::*;
pub(crate) use scope::{CachedScopeType, scope_type_check_cached, type_check_file_incremental};
pub(crate) use select::*;
pub(crate) use solver::*;
pub(crate) use witness::{
    CalleeWitnessCache, ReverseCallIndex, apply_concrete_witness_overlay,
    apply_introspector_witness_overlay, observed_witness_for_param,
};

/// Owns all type-check state for one stable dependency component.
#[allow(dead_code)]
struct TypeEnv {
    ctx: Arc<SharedContext>,
    component: FxHashSet<TypstFileId>,
    exprs: Arc<FxHashMap<TypstFileId, ExprInfo>>,
    results: FxHashMap<TypstFileId, Arc<TypeInfo>>,
    component_vars: FxHashMap<DeclExpr, TypeVarBounds>,
}

impl TypeEnv {
    fn new(
        ctx: Arc<SharedContext>,
        component: impl IntoIterator<Item = TypstFileId>,
        exprs: Arc<FxHashMap<TypstFileId, ExprInfo>>,
        results: FxHashMap<TypstFileId, Arc<TypeInfo>>,
    ) -> Self {
        let component: FxHashSet<_> = component.into_iter().collect();
        assert!(
            exprs.len() == component.len() && exprs.keys().all(|fid| component.contains(fid)),
            "expression results must cover the complete type-check component"
        );
        assert!(
            results.is_empty()
                || (results.len() == component.len()
                    && results.keys().all(|fid| component.contains(fid))),
            "previous type results must cover the complete component or be empty"
        );

        Self {
            ctx,
            component,
            exprs,
            results,
            component_vars: FxHashMap::default(),
        }
    }

    /// Returns the type variable shared by every member of the component for
    /// an in-component declaration. The variable is created by whichever
    /// member first references the declaration.
    fn component_var(&mut self, decl: &DeclExpr) -> Option<TypeVarBounds> {
        let fid = decl.file_id()?;
        if !self.component.contains(&fid) {
            return None;
        }

        Some(
            self.component_vars
                .entry(decl.clone())
                .or_insert_with(|| {
                    TypeVarBounds::new(
                        TypeVar {
                            name: decl.name().clone(),
                            def: decl.clone(),
                        },
                        DynTypeBounds::default(),
                    )
                })
                .clone(),
        )
    }

    fn expr_info(&mut self, importer: TypstFileId, fid: TypstFileId) -> Option<ExprInfo> {
        if let Some(cached) = self.exprs.get(&fid) {
            return Some(cached.clone());
        }

        match self.ctx.dependency_admission(importer, fid) {
            DependencyAdmission::Reachable => self.ctx.expr_stage_by_id(fid),
            DependencyAdmission::SameComponent => {
                unreachable!("same-component expression is missing from TypeEnv")
            }
            DependencyAdmission::Unresolved | DependencyAdmission::Rejected => None,
        }
    }

    fn external_type_info(&mut self, importer: TypstFileId, ei: ExprInfo) -> Option<Arc<TypeInfo>> {
        let ctx = self.ctx.clone();
        if self.component.contains(&ei.fid) {
            panic!(
                "same-component type lookup for {:?} bypassed shared component variables",
                ei.fid
            );
        }

        if ctx.dependency_admission(importer, ei.fid) != DependencyAdmission::Reachable {
            return None;
        }
        let source = ctx
            .source_by_id(ei.fid)
            .expect("an imported expression result must have a source");
        Some(ctx.type_check(&source))
    }

    fn check_all(mut self, members: &[TypstFileId]) -> FxHashMap<TypstFileId, Arc<TypeInfo>> {
        if self.results.len() == self.component.len() {
            return self.results;
        }

        for fid in members.iter().rev() {
            let ei = self
                .exprs
                .get(fid)
                .unwrap_or_else(|| panic!("component expression batch is missing {fid:?}"))
                .clone();
            let guard = self.ctx.query_stat(*fid, "type_check");
            guard.miss();
            let type_info = type_check(ei, &mut self);
            self.results.insert(*fid, type_info);
        }

        self.results
    }
}

/// Type checks every member of a stable component in one standardized
/// environment and returns only completed results.
#[allow(dead_code)]
pub(super) fn type_check_component(
    ctx: Arc<SharedContext>,
    members: &[TypstFileId],
    exprs: Arc<FxHashMap<TypstFileId, ExprInfo>>,
    previous: FxHashMap<TypstFileId, Arc<TypeInfo>>,
) -> FxHashMap<TypstFileId, Arc<TypeInfo>> {
    TypeEnv::new(ctx, members.iter().copied(), exprs, previous).check_all(members)
}

/// Type checking at the source unit level.
#[allow(dead_code)]
#[typst_macros::time(span = ei.source.root().span())]
fn type_check(ei: ExprInfo, env: &mut TypeEnv) -> Arc<TypeInfo> {
    let ctx = env.ctx.clone();
    let mut info = TypeInfo::default();
    info.valid = true;
    info.fid = Some(ei.fid);
    info.revision = ei.revision;

    // Retrieve expression information for the source.
    let root = ei.root.clone();

    let mut checker = TypeChecker {
        ctx,
        ei,
        info,
        env: Some(env),
        call_cache: Default::default(),
        module_exports: Default::default(),
        checking_module_exports: Default::default(),
        overwritten_vars: Default::default(),
        live_input_vars: Default::default(),
        input_contract_bounds: Default::default(),
        solver: SolverState::default(),
        flow_env: Default::default(),
        scope_oracle: None,
        current_scope: None,
        readonly_vars: Default::default(),
        recorded_deps: Default::default(),
        outgoing_calls: Default::default(),
    };

    let type_check_start = tinymist_std::time::Instant::now();

    checker.check(&root);

    let exports = checker
        .ei
        .exports
        .clone()
        .into_iter()
        .map(|(k, v)| (k.clone(), checker.check(v)))
        .collect();
    checker.info.exports = exports;

    let elapsed = type_check_start.elapsed();
    crate::log_debug_ct!("Type checking on {:?} took {elapsed:?}", checker.ei.fid);

    for expr in checker.ei.exports.values() {
        if let Expr::Decl(decl) = expr
            && !checker.info.scheme_roots.contains_key(decl)
            && !checker.info.external_scheme_sources.contains_key(decl)
            && let Some(var_bounds) = checker.info.vars.get(decl)
        {
            checker
                .info
                .scheme_roots
                .insert(decl.clone(), var_bounds.as_type());
        }
    }

    Arc::new(checker.info)
}

type CallCacheDesc = (
    Interned<SigTy>,
    Interned<SigTy>,
    Option<Vec<Interned<SigTy>>>,
);

pub(crate) struct TypeChecker<'a> {
    ctx: Arc<SharedContext>,
    ei: ExprInfo,

    info: TypeInfo,
    module_exports: FxHashMap<(TypstFileId, Interned<str>), Option<Ty>>,
    checking_module_exports: FxHashSet<(TypstFileId, Interned<str>)>,

    call_cache: FxHashSet<CallCacheDesc>,
    overwritten_vars: FxHashSet<DeclExpr>,
    // A binder remains live while the current flow value can still be the function input.
    live_input_vars: FxHashSet<DeclExpr>,
    input_contract_bounds: FxHashMap<DeclExpr, DynTypeBounds>,
    solver: SolverState,
    flow_env: NarrowMap,

    /// Read-only oracle for per-scope checking (`Some` = strict per-scope mode).
    scope_oracle: Option<&'a mut dyn ScopeOracle>,
    /// Current scope being checked in per-scope mode.
    current_scope: Option<ScopeId>,
    /// Foreign variables whose local mirrors in `self.info.vars` are strictly
    /// read-only and must never be mutated by this scope's solver.
    readonly_vars: FxHashSet<DeclExpr>,
    /// Span-free dependencies queried via `scope_oracle` (`ScopeDep -> interface_hash`).
    recorded_deps: FxHashMap<ScopeDep, u128>,
    /// Outgoing call arguments observed inside this scope (`callee -> args`).
    outgoing_calls: FxHashMap<CalleeKey, Vec<Interned<ArgsTy>>>,

    env: Option<&'a mut TypeEnv>,
}

impl TyCtx for TypeChecker<'_> {
    fn global_bounds(&self, var: &Interned<TypeVar>, pol: bool) -> Option<DynTypeBounds> {
        self.info.global_bounds(var, pol)
    }

    fn local_bind_of(&self, var: &Interned<TypeVar>) -> Option<Ty> {
        self.info.local_bind_of(var)
    }
}

impl TyCtxMut for TypeChecker<'_> {
    type Snap = <TypeInfo as TyCtxMut>::Snap;

    fn start_scope(&mut self) -> Self::Snap {
        self.info.start_scope()
    }

    fn end_scope(&mut self, snap: Self::Snap) {
        self.info.end_scope(snap)
    }

    fn bind_local(&mut self, var: &Interned<TypeVar>, ty: Ty) {
        self.info.bind_local(var, ty);
    }

    fn type_of_func(&mut self, func: &Func) -> Option<Interned<SigTy>> {
        Some(self.ctx.type_of_func(func.clone()).type_sig())
    }

    fn type_of_value(&mut self, val: &Value) -> Ty {
        self.ctx.type_of_value(val)
    }

    fn check_module_item(&mut self, fid: TypstFileId, name: &StrRef) -> Option<Ty> {
        let key = (fid, name.clone());
        if let Some(cached) = self.module_exports.get(&key) {
            return cached.clone();
        }

        if !self.checking_module_exports.insert(key.clone()) {
            return None;
        }

        let result = if self.scope_oracle.is_some() {
            let found = self
                .scope_oracle
                .as_deref_mut()
                .unwrap()
                .module_export(fid, name);
            found.map(|(opt_decl, ty, dep, hash)| {
                if let Some(target) = opt_decl {
                    if matches!(target.as_ref(), Decl::Module(_)) {
                        self.recorded_deps.entry(dep).or_insert(hash);
                        Ty::Builtin(BuiltinTy::Module(target))
                    } else {
                        Ty::Var(self.get_var(&target))
                    }
                } else {
                    self.recorded_deps.entry(dep).or_insert(hash);
                    ty
                }
            })
        } else if let Some(env) = self.env.as_deref_mut() {
            env.expr_info(self.ei.fid, fid)
                .and_then(|ei| ei.exports.get(name).cloned())
                .map(|expr| self.check(&expr))
        } else {
            None
        };

        self.checking_module_exports.remove(&key);
        self.module_exports.insert(key, result.clone());
        result
    }
}

impl TypeChecker<'_> {
    fn check(&mut self, expr: &Expr) -> Ty {
        self.check_syntax(expr).unwrap_or(Ty::undef())
    }

    fn copy_doc_vars(
        &mut self,
        fr: &TypeVarBounds,
        var: &Interned<TypeVar>,
        base: &Interned<Decl>,
    ) -> Ty {
        let mut gen_var = var.as_ref().clone();
        let encoded = Interned::new(Decl::docs(base.clone(), var.clone()));
        gen_var.def = encoded.clone();
        crate::log_debug_ct!("copy var {fr:?} as {encoded:?}");
        let bounds = TypeVarBounds::new(gen_var, fr.bounds.bounds().read().clone());
        let var = bounds.as_type();
        self.info.vars.insert(encoded, bounds);
        var
    }

    pub(super) fn is_foreign_decl(&self, decl: &DeclExpr) -> bool {
        let Some(cur_scope) = &self.current_scope else {
            return false;
        };
        if matches!(
            decl.as_ref(),
            Decl::Generated(_) | Decl::Docs(_) | Decl::Pattern(_) | Decl::Module(_)
        ) {
            return false;
        }
        let Some(dfid) = decl.file_id() else {
            return false;
        };
        if !Self::same_file_id(dfid, self.ei.fid) {
            return true;
        }
        match self.ei.scope_index.decl_to_scope.get(decl) {
            Some(owner) => owner != cur_scope,
            None => false,
        }
    }

    fn get_var(&mut self, decl: &DeclExpr) -> Interned<TypeVar> {
        crate::log_debug_ct!("get_var {decl:?}");
        if self.scope_oracle.is_some() {
            let is_foreign = self.is_foreign_decl(decl);
            if let Some(existing) = self.info.vars.get(decl) {
                let var = existing.var.clone();
                if !is_foreign {
                    let s = decl.span();
                    if !s.is_detached() {
                        TypeInfo::witness_(s, Ty::Var(var.clone()), &mut self.info.mapping);
                    }
                }
                return var;
            }

            let name = decl.name().clone();
            let mut init = DynTypeBounds::default();
            let mut imported_docs = None;

            if is_foreign {
                self.readonly_vars.insert(decl.clone());
                let (opt_scheme, opt_binding, opt_docs) = {
                    let oracle = self.scope_oracle.as_deref_mut().unwrap();
                    let opt_scheme = oracle.scheme_of(decl);
                    let opt_binding = if opt_scheme.is_none() {
                        oracle.binding_type_of(decl)
                    } else {
                        None
                    };
                    let opt_docs = oracle.var_docs_of(decl);
                    (opt_scheme, opt_binding, opt_docs)
                };
                imported_docs = opt_docs;
                if let Some((scheme, dep, hash)) = opt_scheme {
                    self.recorded_deps.entry(dep).or_insert(hash);
                    self.info.cache_scheme(decl.clone(), scheme.clone());
                    let inst = self.instantiate_scheme(&scheme, 0);
                    init.lbs.insert_mut(inst);
                } else if let Some((ty, dep, hash)) = opt_binding {
                    self.recorded_deps.entry(dep).or_insert(hash);
                    if let Ty::Var(tv) = &ty
                        && matches!(tv.def.as_ref(), Decl::Func(..))
                        && tv.def != *decl
                    {
                        let resolved = self.get_var(&tv.def);
                        init.lbs.insert_mut(Ty::Var(resolved));
                    } else {
                        init.lbs.insert_mut(ty);
                    }
                }
            }

            let bounds = TypeVarBounds::new(
                TypeVar {
                    name,
                    def: decl.clone(),
                },
                init,
            );
            let var = bounds.var.clone();
            self.info.vars.insert(decl.clone(), bounds);

            if !is_foreign {
                self.record_var_level(decl, self.solver.current_level);
                let s = decl.span();
                if !s.is_detached() {
                    TypeInfo::witness_(s, Ty::Var(var.clone()), &mut self.info.mapping);
                }
            }
            if let Some(docs) = imported_docs {
                self.info.var_docs.entry(decl.clone()).or_insert(docs);
            }
            return var;
        }

        let mut imported_docs = None;
        let mut imported_input_bounds = vec![];
        let mut imported_scheme_source = None;
        let component_var = self
            .env
            .as_deref_mut()
            .and_then(|env| env.component_var(decl));
        let var = match self.info.vars.entry(decl.clone()) {
            Entry::Occupied(entry) => entry.get().var.clone(),
            Entry::Vacant(entry) => {
                if let Some(bounds) = component_var {
                    let var = bounds.var.clone();
                    entry.insert(bounds);
                    var
                } else {
                    let name = decl.name().clone();
                    let init = self
                        .env
                        .as_deref_mut()
                        .and_then(|env| Self::external_var_bounds(env, self.ei.fid, decl, &name))
                        .map(|(bounds, docs, input_bounds, scheme_source)| {
                            imported_docs = docs;
                            imported_input_bounds = input_bounds;
                            imported_scheme_source = scheme_source;
                            bounds
                        })
                        .unwrap_or_default();
                    let bounds = TypeVarBounds::new(
                        TypeVar {
                            name,
                            def: decl.clone(),
                        },
                        init,
                    );
                    let var = bounds.var.clone();
                    entry.insert(bounds);
                    var
                }
            }
        };
        let is_local_decl = decl
            .file_id()
            .is_none_or(|fid| Self::same_file_id(fid, self.ei.fid));
        if is_local_decl {
            self.record_var_level(decl, self.solver.current_level);
        }

        if let Some(docs) = imported_docs {
            self.info.var_docs.entry(decl.clone()).or_insert(docs);
        }
        if let Some(source) = imported_scheme_source {
            self.info
                .external_scheme_sources
                .entry(decl.clone())
                .or_insert(source);
        }
        for bounds in imported_input_bounds {
            self.info
                .vars
                .entry(bounds.var.def.clone())
                .or_insert(bounds);
        }

        let s = decl.span();
        if !s.is_detached() {
            TypeInfo::witness_(s, Ty::Var(var.clone()), &mut self.info.mapping);
        }
        var
    }

    fn external_var_bounds(
        env: &mut TypeEnv,
        current_fid: TypstFileId,
        decl: &DeclExpr,
        name: &Interned<str>,
    ) -> Option<(
        DynTypeBounds,
        Option<Arc<UntypedDefDocs>>,
        Vec<TypeVarBounds>,
        Option<(Arc<TypeInfo>, DeclExpr)>,
    )> {
        let fid = decl.file_id()?;
        if fid == current_fid {
            return None;
        }

        crate::log_debug_ct!("import_ty {name} from {fid:?}");

        let ext_def_use_info = env.expr_info(current_fid, fid)?;
        let ext_type_info = env.external_type_info(current_fid, ext_def_use_info.clone())?;
        let ext_def = ext_def_use_info.exports.get(name)?;

        // todo: rest expressions
        let Expr::Decl(decl) = ext_def else {
            return None;
        };

        let ext_ty = ext_type_info.vars.get(decl)?.as_type();
        let docs = ext_type_info.var_docs.get(decl).cloned();
        let scheme_source = Some((ext_type_info.clone(), decl.clone()));

        let def = ext_type_info.simplify(ext_ty, true);
        let input_bounds = Self::copy_external_input_bounds(&ext_type_info, &def);
        let mut bounds = DynTypeBounds::default();
        bounds.lbs.insert_mut(def);
        Some((bounds, docs, input_bounds, scheme_source))
    }

    #[allow(clippy::mutable_key_type)]
    fn copy_external_input_bounds(type_info: &TypeInfo, ty: &Ty) -> Vec<TypeVarBounds> {
        let mut pending = vec![];
        let mut seen = FxHashSet::default();
        let mut traversed = FxHashSet::default();
        Self::collect_signature_input_binders(
            ty,
            &FxHashSet::default(),
            &mut seen,
            &mut traversed,
            &mut pending,
        );

        let mut copied = vec![];
        let mut idx = 0;
        while idx < pending.len() {
            let (binder, escaped) = pending[idx].clone();
            idx += 1;

            let Some(source) = type_info.vars.get(&binder.def) else {
                continue;
            };
            let source_is_weak = matches!(&source.bounds, FlowVarKind::Weak(_));
            let bounds = source.bounds.bounds().read().freeze();

            for bound in bounds.lbs.iter().chain(&bounds.ubs) {
                Self::collect_signature_input_binders(
                    bound,
                    &escaped,
                    &mut seen,
                    &mut traversed,
                    &mut pending,
                );
            }

            let mut closer = FunctionResultantCloser::new(&type_info.vars, escaped);
            let bounds = closer.close_bounds(&bounds);
            let mut imported =
                TypeVarBounds::new(binder.as_ref().clone(), DynTypeBounds::from(bounds));
            if source_is_weak {
                imported.weaken();
            }
            copied.push(imported);
        }

        copied
    }

    #[allow(clippy::mutable_key_type)]
    fn collect_signature_input_binders(
        ty: &Ty,
        escaped: &FxHashSet<DeclExpr>,
        seen: &mut FxHashSet<DeclExpr>,
        traversed: &mut FxHashSet<Ty>,
        binders: &mut Vec<(Interned<TypeVar>, FxHashSet<DeclExpr>)>,
    ) {
        // Binder discovery is monotonic: the first full visit records every
        // binder reachable from this interned type, regardless of later scopes.
        if !traversed.insert(ty.clone()) {
            return;
        }

        match ty {
            Ty::Func(sig) => {
                let mut direct = vec![];
                let mut direct_seen = FxHashSet::default();
                let mut direct_traversed = FxHashSet::default();
                for input in sig.inputs() {
                    Self::collect_input_binders(
                        input,
                        &mut direct_seen,
                        &mut direct_traversed,
                        &mut direct,
                    );
                }

                let mut scope = escaped.clone();
                for binder in direct {
                    if seen.insert(binder.def.clone()) {
                        binders.push((binder.clone(), scope.clone()));
                    }
                    scope.insert(binder.def.clone());
                }

                for input in sig.inputs() {
                    Self::collect_signature_input_binders(input, &scope, seen, traversed, binders);
                }
                if let Some(body) = &sig.body {
                    Self::collect_signature_input_binders(body, &scope, seen, traversed, binders);
                }
            }
            Ty::With(with) => {
                Self::collect_signature_input_binders(&with.sig, escaped, seen, traversed, binders);
                for input in with.with.inputs() {
                    Self::collect_signature_input_binders(input, escaped, seen, traversed, binders);
                }
                if let Some(body) = &with.with.body {
                    Self::collect_signature_input_binders(body, escaped, seen, traversed, binders);
                }
            }
            Ty::Args(sig) | Ty::Pattern(sig) => {
                for input in sig.inputs() {
                    Self::collect_signature_input_binders(input, escaped, seen, traversed, binders);
                }
                if let Some(body) = &sig.body {
                    Self::collect_signature_input_binders(body, escaped, seen, traversed, binders);
                }
            }
            Ty::Param(param) => {
                Self::collect_signature_input_binders(&param.ty, escaped, seen, traversed, binders)
            }
            Ty::Union(types) | Ty::Tuple(types) => {
                for ty in types.iter() {
                    Self::collect_signature_input_binders(ty, escaped, seen, traversed, binders);
                }
            }
            Ty::Let(bounds) => {
                for ty in bounds.lbs.iter().chain(&bounds.ubs) {
                    Self::collect_signature_input_binders(ty, escaped, seen, traversed, binders);
                }
            }
            Ty::Dict(record) => {
                for ty in record.types.iter() {
                    Self::collect_signature_input_binders(ty, escaped, seen, traversed, binders);
                }
            }
            Ty::Array(elem) => {
                Self::collect_signature_input_binders(elem, escaped, seen, traversed, binders)
            }
            Ty::Select(select) => {
                Self::collect_signature_input_binders(&select.ty, escaped, seen, traversed, binders)
            }
            Ty::Unary(unary) => {
                Self::collect_signature_input_binders(&unary.lhs, escaped, seen, traversed, binders)
            }
            Ty::Neg(inner) => {
                Self::collect_signature_input_binders(inner, escaped, seen, traversed, binders)
            }
            Ty::Inter(types) => {
                for ty in types.iter() {
                    Self::collect_signature_input_binders(ty, escaped, seen, traversed, binders);
                }
            }
            Ty::WithRecord(ext) => {
                Self::collect_signature_input_binders(&ext.base, escaped, seen, traversed, binders);
                for ty in ext.fields.types.iter() {
                    Self::collect_signature_input_binders(ty, escaped, seen, traversed, binders);
                }
            }
            Ty::Binary(binary) => {
                let [lhs, rhs] = binary.operands();
                Self::collect_signature_input_binders(lhs, escaped, seen, traversed, binders);
                Self::collect_signature_input_binders(rhs, escaped, seen, traversed, binders);
            }
            Ty::If(if_ty) => {
                Self::collect_signature_input_binders(
                    &if_ty.cond,
                    escaped,
                    seen,
                    traversed,
                    binders,
                );
                Self::collect_signature_input_binders(
                    &if_ty.then,
                    escaped,
                    seen,
                    traversed,
                    binders,
                );
                Self::collect_signature_input_binders(
                    &if_ty.else_,
                    escaped,
                    seen,
                    traversed,
                    binders,
                );
            }
            Ty::Var(_) | Ty::Any | Ty::Boolean(_) | Ty::Builtin(_) | Ty::Value(_) => {}
        }
    }

    #[allow(clippy::mutable_key_type)]
    fn collect_input_binders(
        ty: &Ty,
        seen: &mut FxHashSet<DeclExpr>,
        traversed: &mut FxHashSet<Ty>,
        binders: &mut Vec<Interned<TypeVar>>,
    ) {
        if !traversed.insert(ty.clone()) {
            return;
        }

        match ty {
            Ty::Var(var) => {
                if seen.insert(var.def.clone()) {
                    binders.push(var.clone());
                }
            }
            Ty::Func(_) | Ty::With(_) => {}
            Ty::Param(param) => Self::collect_input_binders(&param.ty, seen, traversed, binders),
            Ty::Union(types) | Ty::Tuple(types) => {
                for ty in types.iter() {
                    Self::collect_input_binders(ty, seen, traversed, binders);
                }
            }
            Ty::Let(bounds) => {
                for ty in bounds.lbs.iter().chain(&bounds.ubs) {
                    Self::collect_input_binders(ty, seen, traversed, binders);
                }
            }
            Ty::Dict(record) => {
                for ty in record.types.iter() {
                    Self::collect_input_binders(ty, seen, traversed, binders);
                }
            }
            Ty::Array(elem) => Self::collect_input_binders(elem, seen, traversed, binders),
            Ty::Args(sig) | Ty::Pattern(sig) => {
                for input in sig.inputs() {
                    Self::collect_input_binders(input, seen, traversed, binders);
                }
            }
            Ty::Select(select) => Self::collect_input_binders(&select.ty, seen, traversed, binders),
            Ty::Unary(unary) => Self::collect_input_binders(&unary.lhs, seen, traversed, binders),
            Ty::Neg(inner) => Self::collect_input_binders(inner, seen, traversed, binders),
            Ty::Inter(types) => {
                for ty in types.iter() {
                    Self::collect_input_binders(ty, seen, traversed, binders);
                }
            }
            Ty::WithRecord(ext) => {
                Self::collect_input_binders(&ext.base, seen, traversed, binders);
                for ty in ext.fields.types.iter() {
                    Self::collect_input_binders(ty, seen, traversed, binders);
                }
            }
            Ty::Binary(binary) => {
                let [lhs, rhs] = binary.operands();
                Self::collect_input_binders(lhs, seen, traversed, binders);
                Self::collect_input_binders(rhs, seen, traversed, binders);
            }
            Ty::If(if_ty) => {
                Self::collect_input_binders(&if_ty.cond, seen, traversed, binders);
                Self::collect_input_binders(&if_ty.then, seen, traversed, binders);
                Self::collect_input_binders(&if_ty.else_, seen, traversed, binders);
            }
            Ty::Any | Ty::Boolean(_) | Ty::Builtin(_) | Ty::Value(_) => {}
        }
    }

    fn constrain_sig_inputs(
        &mut self,
        sig: &Interned<SigTy>,
        args: &Interned<SigTy>,
        with: Option<&Vec<Interned<SigTy>>>,
    ) {
        let call_desc = (sig.clone(), args.clone(), with.cloned());
        if !self.call_cache.insert(call_desc) {
            return;
        }

        let rest_bind = Self::rest_arg_bind(sig, args, with);

        for (arg_recv, arg_ins) in sig.matches(args, with) {
            if rest_bind.as_ref().is_some_and(
                |(rest_var, _)| matches!(arg_recv, Ty::Var(var) if var.def == rest_var.def),
            ) {
                continue;
            }
            if matches!(arg_recv, Ty::Var(var) if !self.info.vars.contains_key(&var.def)) {
                continue;
            }

            self.constrain_sig_input(arg_ins, arg_recv);
        }

        if let Some((rest_var, rest_ty)) = rest_bind
            && self.info.vars.contains_key(&rest_var.def)
        {
            self.constrain_sig_input(&rest_ty, &Ty::Var(rest_var));
        }
    }

    fn constrain_sig_input(&mut self, actual: &Ty, input: &Ty) {
        let Ty::Var(input_var) = input else {
            self.constrain(actual, input);
            return;
        };

        let is_external = input_var
            .def
            .file_id()
            .is_some_and(|fid| !Self::same_file_id(fid, self.ei.fid));
        if is_external {
            let contract = self.info.simplify(input.clone(), false);
            self.constrain(actual, &contract);
            return;
        }

        if matches!(input_var.def.as_ref(), Decl::Docs(..)) {
            // Rebound inputs keep call inference, but never retain a live caller flow variable.
            let input_bounds = self
                .info
                .vars
                .get(&input_var.def)
                .map(|input| input.bounds.bounds().read().freeze())
                .unwrap_or_default();
            let has_contract = !input_bounds.lbs.is_empty() || !input_bounds.ubs.is_empty();
            if has_contract {
                let contract = self.info.simplify(Ty::Let(input_bounds.into()), false);
                let actual_snapshot = self.close_lower_snapshot(actual);
                if !matches!(actual_snapshot, Ty::Any) {
                    self.constrain(&actual_snapshot, input);
                }
                self.constrain(actual, &contract);
            }
            return;
        }

        self.constrain(actual, input);
    }

    fn close_lower_snapshot(&self, ty: &Ty) -> Ty {
        let bounds = match ty {
            Ty::Var(var) => {
                let Some(bounds) = self.info.vars.get(&var.def) else {
                    return Ty::Any;
                };
                let bounds = bounds.bounds.bounds().read();
                TypeBounds {
                    lbs: bounds.lbs.iter().cloned().collect(),
                    ubs: vec![],
                }
            }
            Ty::Let(bounds) => TypeBounds {
                lbs: bounds.lbs.clone(),
                ubs: vec![],
            },
            ty => TypeBounds {
                lbs: vec![ty.clone()],
                ubs: vec![],
            },
        };
        if bounds.lbs.is_empty() {
            return Ty::Any;
        }

        let mut closer = FunctionResultantCloser::new(&self.info.vars, FxHashSet::default());
        let mut bounds = closer.close_bounds(&bounds);
        if bounds.ubs.is_empty() && bounds.lbs.len() == 1 {
            return bounds.lbs.pop().unwrap();
        }
        Ty::Let(bounds.into())
    }

    fn same_file_id(left: TypstFileId, right: TypstFileId) -> bool {
        left.root() == right.root() && left.vpath() == right.vpath()
    }

    #[allow(clippy::mutable_key_type)]
    fn snapshot_function_input_bounds(&self, sig: &SigTy) -> Vec<(Interned<TypeVar>, TypeBounds)> {
        let mut seen = FxHashSet::default();
        let mut traversed = FxHashSet::default();
        let mut binders = vec![];
        for input in sig.inputs() {
            Self::collect_input_binders(input, &mut seen, &mut traversed, &mut binders);
        }

        binders
            .into_iter()
            .map(|binder| {
                let bounds = self
                    .info
                    .vars
                    .get(&binder.def)
                    .map(|bounds| bounds.bounds.bounds().read().freeze())
                    .unwrap_or_default();
                (binder, bounds)
            })
            .collect()
    }

    fn close_function_resultant_type(
        &self,
        body: Ty,
        input_bounds: &[(Interned<TypeVar>, TypeBounds)],
        escaped: &FxHashSet<DeclExpr>,
    ) -> Ty {
        let mut resultant_params = escaped.clone();
        resultant_params.extend(
            input_bounds
                .iter()
                .map(|(binder, _)| &binder.def)
                .filter(|def| !self.overwritten_vars.contains(*def))
                .cloned(),
        );

        let mut closer = FunctionResultantCloser::new(&self.info.vars, resultant_params);

        closer.mutate(&body, true).unwrap_or(body)
    }

    fn rebind_overwritten_function_inputs(
        &mut self,
        mut sig: SigTy,
        input_bounds: Vec<(Interned<TypeVar>, TypeBounds)>,
        escaped: &FxHashSet<DeclExpr>,
    ) -> SigTy {
        let mut scope = escaped.clone();
        let mut replacements: Vec<(Interned<TypeVar>, Interned<TypeVar>)> = Vec::new();

        for (binder, mut bounds) in input_bounds {
            if !self.overwritten_vars.contains(&binder.def) {
                scope.insert(binder.def.clone());
                continue;
            }
            if let Some(input_bounds) = self.input_contract_bounds.get(&binder.def) {
                let input_bounds = input_bounds.freeze();
                bounds.lbs.extend(input_bounds.lbs);
                bounds.ubs.extend(input_bounds.ubs);
            }
            bounds.lbs.sort();
            bounds.lbs.dedup();
            bounds.ubs.sort();
            bounds.ubs.dedup();

            let mut closer = FunctionResultantCloser::new(&self.info.vars, scope.clone());
            let mut bounds = closer.close_bounds(&bounds);
            bounds.lbs.sort();
            bounds.lbs.dedup();
            bounds.ubs.sort();
            bounds.ubs.dedup();

            for (original, replacement) in &replacements {
                for bound in bounds.lbs.iter_mut().chain(&mut bounds.ubs) {
                    *bound =
                        Self::replace_var(bound.clone(), original, Ty::Var(replacement.clone()));
                }
            }

            let fresh_def: DeclExpr = Decl::docs(binder.def.clone(), binder.clone()).into();
            let fresh = TypeVar {
                name: binder.name.clone(),
                def: fresh_def.clone(),
            };
            let fresh_ubs: Vec<Ty> = bounds.ubs.clone();
            let fresh = TypeVarBounds::new(fresh, DynTypeBounds::from(bounds));
            let fresh_var = fresh.var.clone();
            self.info.vars.insert(fresh_def, fresh);
            // Keep bidirectional Var<->Var edges intact: any variable `w` that had
            // `binder <: w` before `binder` was overwritten must now point back to `fresh_var`.
            for ub in fresh_ubs {
                if let Ty::Var(w) = ub
                    && !self.readonly_vars.contains(&w.def)
                    && let Some(w_entry) = self.info.vars.get(&w.def)
                {
                    let mut wb = w_entry.bounds.bounds().write();
                    let new_lbs: Vec<Ty> = wb
                        .lbs
                        .iter()
                        .map(|t| Self::replace_var(t.clone(), &binder, Ty::Var(fresh_var.clone())))
                        .collect();
                    wb.lbs = new_lbs.into_iter().collect();
                    wb.lbs.insert_mut(Ty::Var(fresh_var.clone()));
                }
            }
            replacements.push((binder.clone(), fresh_var));
            scope.insert(binder.def.clone());
        }

        if !replacements.is_empty() {
            for (original, replacement) in &replacements {
                let lv = self.var_level(&original.def);
                self.record_var_level(&replacement.def, lv);
            }
            // Also update references to rebound parameters inside sibling parameter
            // bounds (e.g. `element(ctx, element-func)` where `element-func` is called
            // with `ctx` before `ctx` is reassigned).
            let mut sibling_defs = Vec::new();
            let mut seen_s = FxHashSet::default();
            let mut traversed_s = FxHashSet::default();
            for input in sig.inputs() {
                Self::collect_input_binders(
                    input,
                    &mut seen_s,
                    &mut traversed_s,
                    &mut sibling_defs,
                );
            }
            for sibling in sibling_defs {
                if self.overwritten_vars.contains(&sibling.def)
                    || self.readonly_vars.contains(&sibling.def)
                {
                    continue;
                }
                if let Some(entry) = self.info.vars.get(&sibling.def) {
                    let mut b = entry.bounds.bounds().write();
                    let new_lbs: Vec<Ty> = b
                        .lbs
                        .iter()
                        .map(|t| {
                            let mut cur = t.clone();
                            for (original, replacement) in &replacements {
                                cur =
                                    Self::replace_var(cur, original, Ty::Var(replacement.clone()));
                            }
                            cur
                        })
                        .collect();
                    let new_ubs: Vec<Ty> = b
                        .ubs
                        .iter()
                        .map(|t| {
                            let mut cur = t.clone();
                            for (original, replacement) in &replacements {
                                cur =
                                    Self::replace_var(cur, original, Ty::Var(replacement.clone()));
                            }
                            cur
                        })
                        .collect();
                    b.lbs = new_lbs.into_iter().collect();
                    b.ubs = new_ubs.into_iter().collect();
                }
            }
            let mut inputs = sig.inputs.as_ref().clone();
            for input in &mut inputs {
                for (original, replacement) in &replacements {
                    *input =
                        Self::replace_var(input.clone(), original, Ty::Var(replacement.clone()));
                }
            }
            sig.inputs = inputs.into();
        }

        sig
    }

    fn rest_arg_bind(
        sig: &Interned<SigTy>,
        args: &Interned<SigTy>,
        with: Option<&Vec<Interned<SigTy>>>,
    ) -> Option<(Interned<TypeVar>, Ty)> {
        let Ty::Var(rest_var) = sig.rest_param()? else {
            return None;
        };

        let fixed_pos = sig.positional_params().len();
        let rest_pos = with
            .into_iter()
            .flat_map(|withs| withs.iter().rev())
            .flat_map(|with| with.positional_params())
            .chain(args.positional_params())
            .skip(fixed_pos)
            .cloned()
            .collect::<Vec<_>>();

        let rest_named = args
            .named_params()
            .filter(|(name, _)| sig.named(name).is_none())
            .map(|(name, ty)| (name.clone(), ty.clone()))
            .collect::<Vec<_>>();

        let rest = args.rest_param().cloned();
        let rest_args = ArgsTy::new(rest_pos.into_iter(), rest_named, None, rest, None);

        Some((rest_var.clone(), Ty::Args(rest_args.into())))
    }

    fn collect_type_vars(
        ty: &Ty,
        vars: &mut FxHashSet<DeclExpr>,
        binders: &mut Vec<Interned<TypeVar>>,
    ) {
        let mut stack = vec![ty];
        let mut seen = FxHashSet::default();
        while let Some(ty) = stack.pop() {
            if let Some(id) = ty.interned_id()
                && !seen.insert(id)
            {
                continue;
            }
            match ty {
                Ty::Var(var) => {
                    if vars.insert(var.def.clone()) {
                        binders.push(var.clone());
                    }
                }
                Ty::Param(param) => stack.push(&param.ty),
                Ty::Union(types) | Ty::Tuple(types) | Ty::Inter(types) => {
                    stack.extend(types.iter());
                }
                Ty::Let(bounds) => {
                    stack.extend(bounds.lbs.iter());
                    stack.extend(bounds.ubs.iter());
                }
                Ty::Dict(record) => stack.extend(record.types.iter()),
                Ty::Array(elem) => stack.push(elem),
                Ty::Func(sig) | Ty::Args(sig) | Ty::Pattern(sig) => {
                    stack.extend(sig.inputs());
                    if let Some(body) = &sig.body {
                        stack.push(body);
                    }
                }
                Ty::With(with) => {
                    stack.push(&with.sig);
                    stack.extend(with.with.inputs());
                    if let Some(body) = &with.with.body {
                        stack.push(body);
                    }
                }
                Ty::Select(sel) => stack.push(&sel.ty),
                Ty::Unary(unary) => stack.push(&unary.lhs),
                Ty::Neg(inner) => stack.push(inner),
                Ty::WithRecord(ext) => {
                    stack.push(&ext.base);
                    stack.extend(ext.fields.types.iter());
                }
                Ty::Binary(binary) => {
                    let [lhs, rhs] = binary.operands();
                    stack.push(lhs);
                    stack.push(rhs);
                }
                Ty::If(if_ty) => {
                    stack.push(&if_ty.cond);
                    stack.push(&if_ty.then);
                    stack.push(&if_ty.else_);
                }
                Ty::Any | Ty::Boolean(_) | Ty::Builtin(_) | Ty::Value(_) => {}
            }
        }
    }

    fn constrain(&mut self, lhs: &Ty, rhs: &Ty) {
        self.constrain_ml(lhs, rhs);
    }

    fn constrain_tuple_positions<'a>(
        &mut self,
        lhs: &[Ty],
        rhs: impl ExactSizeIterator<Item = &'a Ty>,
    ) {
        for (idx, rhs) in rhs.enumerate() {
            let mut any = false;
            for lhs in self.tuple_pos_candidates(lhs, idx) {
                any = true;
                self.constrain(&lhs, rhs);
            }

            if !any && let Some(spread) = self.tuple_open_spread(lhs, idx) {
                self.constrain(spread, &Ty::Array(rhs.clone().into()));
            }
        }
    }

    fn record_input_lower_bound(&mut self, def: &DeclExpr, bound: Ty) {
        if self.live_input_vars.contains(def) {
            self.input_contract_bounds
                .entry(def.clone())
                .or_default()
                .lbs
                .insert_mut(bound);
        }
    }

    fn record_input_upper_bound(&mut self, def: &DeclExpr, bound: Ty) {
        // `Any` is the identity of an upper-bound intersection and carries no contract fact.
        if !matches!(bound, Ty::Any) && self.live_input_vars.contains(def) {
            self.input_contract_bounds
                .entry(def.clone())
                .or_default()
                .ubs
                .insert_mut(bound);
        }
    }

    fn tuple_pos_candidates(&self, elems: &[Ty], idx: usize) -> Vec<Ty> {
        let mut pos = 0;
        let mut candidates = vec![];

        for elem in elems {
            if let Some(spread) = Self::spread_operand(elem) {
                let spread_idx = idx.saturating_sub(pos);
                self.collect_spread_pos_candidates(spread, spread_idx, &mut candidates);
                if !candidates.is_empty() {
                    return candidates;
                }

                if let Some(len) = self.fixed_spread_len(spread) {
                    pos += len;
                    continue;
                }

                if idx >= pos {
                    return candidates;
                }
            } else if pos == idx {
                candidates.push(elem.clone());
                return candidates;
            } else {
                pos += 1;
            }
        }

        candidates
    }

    fn tuple_open_spread<'a>(&self, elems: &'a [Ty], idx: usize) -> Option<&'a Ty> {
        let mut pos = 0;

        for elem in elems {
            if let Some(spread) = Self::spread_operand(elem) {
                if idx >= pos {
                    if let Some(len) = self.fixed_spread_len(spread) {
                        if idx < pos + len {
                            return Some(spread);
                        }
                        pos += len;
                        continue;
                    }
                    return Some(spread);
                }
            } else if pos == idx {
                return None;
            } else {
                pos += 1;
            }
        }

        None
    }

    fn spread_operand(ty: &Ty) -> Option<&Ty> {
        let Ty::Unary(unary) = ty else {
            return None;
        };
        (unary.op == UnaryOp::Spread).then_some(&unary.lhs)
    }

    fn fixed_spread_len(&self, ty: &Ty) -> Option<usize> {
        self.fixed_spread_len_rec(ty, &mut FxHashSet::default())
    }

    fn fixed_spread_len_rec(&self, ty: &Ty, visited: &mut FxHashSet<DeclExpr>) -> Option<usize> {
        match ty {
            Ty::Tuple(elems) => Some(elems.len()),
            Ty::Args(args) if args.rest_param().is_none() => Some(args.positional_params().len()),
            Ty::Var(var) => {
                if !visited.insert(var.def.clone()) {
                    return None;
                }
                let bounds = self.info.vars.get(&var.def)?;
                let lbs = bounds.bounds.bounds().read().lbs.clone();
                let mut len = None;
                for lb in lbs.iter() {
                    let next = self.fixed_spread_len_rec(lb, visited)?;
                    if len.is_some_and(|prev| prev != next) {
                        return None;
                    }
                    len = Some(next);
                }
                len
            }
            Ty::Let(bounds) => {
                let mut len = None;
                for lb in bounds.lbs.iter() {
                    let next = self.fixed_spread_len_rec(lb, visited)?;
                    if len.is_some_and(|prev| prev != next) {
                        return None;
                    }
                    len = Some(next);
                }
                len
            }
            _ => None,
        }
    }

    fn collect_spread_pos_candidates(&self, ty: &Ty, idx: usize, candidates: &mut Vec<Ty>) {
        self.collect_spread_pos_candidates_rec(ty, idx, candidates, &mut FxHashSet::default());
    }

    fn collect_spread_pos_candidates_rec(
        &self,
        ty: &Ty,
        idx: usize,
        candidates: &mut Vec<Ty>,
        visited: &mut FxHashSet<DeclExpr>,
    ) {
        match ty {
            Ty::Array(elem) => candidates.push(elem.as_ref().clone()),
            Ty::Tuple(elems) => {
                if let Some(elem) = elems.get(idx) {
                    candidates.push(elem.clone());
                }
            }
            Ty::Args(args) => {
                if let Some(elem) = args.pos_or_rest(idx) {
                    candidates.push(elem);
                }
            }
            Ty::Var(var) => {
                if !visited.insert(var.def.clone()) {
                    return;
                }
                if let Some(bounds) = self.info.vars.get(&var.def) {
                    let lbs = bounds.bounds.bounds().read().lbs.clone();
                    for lb in lbs.iter() {
                        self.collect_spread_pos_candidates_rec(lb, idx, candidates, visited);
                    }
                }
            }
            Ty::Let(bounds) => {
                for lb in bounds.lbs.iter() {
                    self.collect_spread_pos_candidates_rec(lb, idx, candidates, visited);
                }
            }
            _ => {}
        }
    }

    fn check_comparable(&self, lhs: &Ty, rhs: &Ty) {
        let _ = lhs;
        let _ = rhs;
    }

    fn check_assignable(&self, lhs: &Ty, rhs: &Ty) {
        let _ = lhs;
        let _ = rhs;
    }

    fn constrain_assignment(&mut self, lhs: &Ty, rhs: &Ty) {
        match lhs {
            Ty::Var(var) => {
                if !self.assign_var(var, rhs) {
                    self.possible_ever_be(lhs, rhs);
                }
            }
            Ty::Tuple(_) | Ty::Pattern(_) => self.constrain(rhs, lhs),
            Ty::Union(types) => {
                for lhs in types.iter() {
                    self.constrain_assignment(lhs, rhs);
                }
            }
            Ty::Let(bounds) => {
                for lhs in bounds.lbs.iter().chain(bounds.ubs.iter()) {
                    self.constrain_assignment(lhs, rhs);
                }
            }
            _ => self.possible_ever_be(lhs, rhs),
        }

        if !self.live_input_vars.is_empty() {
            let mut vars = FxHashSet::default();
            let mut binders = vec![];
            Self::collect_type_vars(lhs, &mut vars, &mut binders);
            for binder in binders {
                self.live_input_vars.remove(&binder.def);
            }
        }
    }

    fn assign_var(&mut self, var: &Interned<TypeVar>, rhs: &Ty) -> bool {
        if self.readonly_vars.contains(&var.def) || !Self::assignment_rhs_overwrites(rhs) {
            return false;
        }

        let rhs_mentions_var = match Self::type_contains_var(rhs, &var.def) {
            Some(rhs_mentions_var) => rhs_mentions_var,
            None => return false,
        };

        let rhs = if rhs_mentions_var {
            let mut snapshot = self.shallow_lower_bound(Ty::Var(var.clone()));
            if !matches!(Self::type_contains_var(&snapshot, &var.def), Some(false)) {
                snapshot = Ty::Any;
            }

            let rhs = Self::replace_var(rhs.clone(), var, snapshot);
            if !matches!(Self::type_contains_var(&rhs, &var.def), Some(false)) {
                return false;
            }
            rhs
        } else {
            rhs.clone()
        };
        let rhs = self.shallow_lower_bound(rhs);
        // Preserve the input contract before the body-flow variable is overwritten.
        if self.live_input_vars.contains(&var.def)
            && let Some(bounds) = self.info.vars.get(&var.def)
        {
            let bounds = bounds.bounds.bounds().read().freeze();
            let input = self
                .input_contract_bounds
                .entry(var.def.clone())
                .or_default();
            for bound in bounds.lbs {
                input.lbs.insert_mut(bound);
            }
            for bound in bounds.ubs {
                input.ubs.insert_mut(bound);
            }
        }
        let Some(bounds) = self.info.vars.get_mut(&var.def) else {
            return false;
        };
        self.overwritten_vars.insert(var.def.clone());
        let mut bounds = bounds.bounds.bounds().write();
        bounds.lbs = [rhs].into_iter().collect();
        true
    }

    fn assignment_rhs_overwrites(rhs: &Ty) -> bool {
        !matches!(rhs, Ty::Any | Ty::Select(_) | Ty::Binary(_))
    }

    fn replace_var(ty: Ty, var: &Interned<TypeVar>, with: Ty) -> Ty {
        let mut replacer = VarReplacer {
            def: var.def.clone(),
            with,
        };
        ty.mutate(true, &mut replacer).unwrap_or(ty)
    }

    fn type_contains_var(ty: &Ty, def: &DeclExpr) -> Option<bool> {
        const NODE_BUDGET: usize = 4096;

        let mut stack = vec![ty];
        let mut seen = FxHashSet::default();
        let mut visited = 0usize;
        while let Some(ty) = stack.pop() {
            if let Some(id) = ty.interned_id()
                && !seen.insert(id)
            {
                continue;
            }
            visited += 1;
            if visited > NODE_BUDGET {
                return None;
            }

            match ty {
                Ty::Var(var) if var.def == *def => return Some(true),
                Ty::Param(param) => stack.push(&param.ty),
                Ty::Union(types) | Ty::Tuple(types) => stack.extend(types.iter()),
                Ty::Let(bounds) => {
                    stack.extend(bounds.lbs.iter());
                    stack.extend(bounds.ubs.iter());
                }
                Ty::Dict(record) => stack.extend(record.types.iter()),
                Ty::Array(elem) => stack.push(elem),
                Ty::Func(sig) | Ty::Args(sig) | Ty::Pattern(sig) => {
                    stack.extend(sig.inputs());
                    if let Some(body) = &sig.body {
                        stack.push(body);
                    }
                }
                Ty::With(with) => {
                    stack.push(&with.sig);
                    stack.extend(with.with.inputs());
                    if let Some(body) = &with.with.body {
                        stack.push(body);
                    }
                }
                Ty::Select(sel) => stack.push(&sel.ty),
                Ty::Unary(unary) => stack.push(&unary.lhs),
                Ty::Neg(inner) => stack.push(inner),
                Ty::Inter(types) => stack.extend(types.iter()),
                Ty::WithRecord(ext) => {
                    stack.push(&ext.base);
                    stack.extend(ext.fields.types.iter());
                }
                Ty::Binary(binary) => {
                    let [lhs, rhs] = binary.operands();
                    stack.push(lhs);
                    stack.push(rhs);
                }
                Ty::If(if_ty) => {
                    stack.push(&if_ty.cond);
                    stack.push(&if_ty.then);
                    stack.push(&if_ty.else_);
                }
                Ty::Var(_) | Ty::Any | Ty::Boolean(_) | Ty::Builtin(_) | Ty::Value(_) => {}
            }
        }

        Some(false)
    }

    fn check_containing(&mut self, container: &Ty, elem: &Ty, expected_in: bool) {
        let rhs = if expected_in {
            match container {
                Ty::Tuple(elements) => Ty::Union(elements.clone()),
                _ => Ty::Unary(TypeUnary::new(UnaryOp::ElementOf, container.clone())),
            }
        } else {
            // todo: remove not element of
            Ty::Unary(TypeUnary::new(UnaryOp::NotElementOf, container.clone()))
        };

        self.constrain(elem, &rhs);
    }

    fn possible_ever_be(&mut self, lhs: &Ty, rhs: &Ty) {
        // todo: instantiataion
        match rhs {
            Ty::Builtin(..) | Ty::Value(..) | Ty::Boolean(..) => {
                self.constrain(rhs, lhs);
            }
            _ => {}
        }
    }

    fn weaken(&mut self, v: &Ty) {
        match v {
            Ty::Var(v) => {
                if !self.readonly_vars.contains(&v.def)
                    && let Some(w) = self.info.vars.get_mut(&v.def)
                {
                    w.weaken();
                }
            }
            Ty::Any | Ty::Boolean(_) | Ty::Builtin(_) | Ty::Value(_) => {}
            Ty::Param(v) => {
                self.weaken(&v.ty);
            }
            Ty::Func(v) | Ty::Args(v) | Ty::Pattern(v) => {
                for ty in v.inputs() {
                    self.weaken(ty);
                }
            }
            Ty::With(v) => {
                self.weaken(&v.sig);
                for ty in v.with.inputs() {
                    self.weaken(ty);
                }
            }
            Ty::Dict(v) => {
                for (_, ty) in v.interface() {
                    self.weaken(ty);
                }
            }
            Ty::Array(v) => {
                self.weaken(v);
            }
            Ty::Tuple(v) => {
                for ty in v.iter() {
                    self.weaken(ty);
                }
            }
            Ty::Select(v) => {
                self.weaken(&v.ty);
            }
            Ty::Unary(v) => {
                self.weaken(&v.lhs);
            }
            Ty::Binary(v) => {
                let [lhs, rhs] = v.operands();
                self.weaken(lhs);
                self.weaken(rhs);
            }
            Ty::If(v) => {
                self.weaken(&v.cond);
                self.weaken(&v.then);
                self.weaken(&v.else_);
            }
            Ty::Union(v) | Ty::Inter(v) => {
                for ty in v.iter() {
                    self.weaken(ty);
                }
            }
            Ty::Neg(inner) => {
                self.weaken(inner);
            }
            Ty::WithRecord(ext) => {
                self.weaken(&ext.base);
                for ty in ext.fields.types.iter() {
                    self.weaken(ty);
                }
            }
            Ty::Let(v) => {
                for ty in v.lbs.iter() {
                    self.weaken(ty);
                }
                for ty in v.ubs.iter() {
                    self.weaken(ty);
                }
            }
        }
    }

    fn weaken_constraint(&self, term: &Ty, kind: &FlowVarKind) -> Ty {
        if matches!(kind, FlowVarKind::Strong(_)) {
            return term.clone();
        }

        if let Ty::Value(ins_ty) = term {
            return BuiltinTy::from_value(&ins_ty.val);
        }

        term.clone()
    }
}

struct ControlSplit {
    normal: Option<Ty>,
    returns: Vec<Ty>,
    terminal: bool,
}

#[derive(Clone, Eq, Hash, PartialEq)]
enum FunctionResultantEnvironmentTransition {
    Visiting(DeclExpr),
    Params(Vec<DeclExpr>),
}

struct FunctionResultantCloser<'a> {
    vars: &'a FxHashMap<DeclExpr, TypeVarBounds>,
    params: FxHashSet<DeclExpr>,
    visiting: FxHashSet<DeclExpr>,
    visited: usize,
    steps: usize,
    depth: usize,
    environment: usize,
    environments: FxHashMap<(usize, FunctionResultantEnvironmentTransition), usize>,
    var_memo: FxHashMap<(usize, DeclExpr, bool), Option<Ty>>,
    node_memo: FxHashMap<(usize, std::mem::Discriminant<Ty>, usize, bool), Option<Ty>>,
}

impl<'a> FunctionResultantCloser<'a> {
    const NODE_BUDGET: usize = 4096;
    const STEP_BUDGET: usize = 16_384;
    const MAX_DEPTH: usize = 48;

    fn new(vars: &'a FxHashMap<DeclExpr, TypeVarBounds>, params: FxHashSet<DeclExpr>) -> Self {
        Self {
            vars,
            params,
            visiting: FxHashSet::default(),
            visited: 0,
            steps: 0,
            depth: 0,
            environment: 0,
            environments: FxHashMap::default(),
            var_memo: FxHashMap::default(),
            node_memo: FxHashMap::default(),
        }
    }

    fn enter_environment(&mut self, transition: FunctionResultantEnvironmentTransition) -> usize {
        let parent = self.environment;
        let key = (parent, transition);
        let environment = if let Some(environment) = self.environments.get(&key) {
            *environment
        } else {
            let environment = self.environments.len() + 1;
            self.environments.insert(key, environment);
            environment
        };
        self.environment = environment;
        parent
    }

    #[allow(clippy::mutable_key_type)]
    fn close_scoped_sig(&mut self, sig: &SigTy, pol: bool) -> Option<SigTy> {
        let mut seen = FxHashSet::default();
        let mut traversed = FxHashSet::default();
        let mut binders = vec![];
        for input in sig.inputs() {
            TypeChecker::collect_input_binders(input, &mut seen, &mut traversed, &mut binders);
        }
        let inserted = binders
            .into_iter()
            .filter_map(|binder| {
                self.params
                    .insert(binder.def.clone())
                    .then_some(binder.def.clone())
            })
            .collect::<Vec<_>>();
        let parent_environment = (!inserted.is_empty()).then(|| {
            self.enter_environment(FunctionResultantEnvironmentTransition::Params(
                inserted.clone(),
            ))
        });

        let inputs = self.mutate_vec(&sig.inputs, pol);
        let body = self.mutate_option(sig.body.as_ref(), pol);

        for def in &inserted {
            self.params.remove(def);
        }
        if let Some(parent_environment) = parent_environment {
            self.environment = parent_environment;
        }
        if inputs.is_none() && body.is_none() {
            return None;
        }

        let mut sig = sig.clone();
        if let Some(inputs) = inputs {
            sig.inputs = inputs;
        }
        if let Some(body) = body {
            sig.body = body;
        }
        Some(sig)
    }

    fn lower_bounds_of(&mut self, var: &Interned<TypeVar>) -> Option<Ty> {
        self.visited += 1;
        if self.visited > Self::NODE_BUDGET {
            return Some(Ty::Any);
        }

        if self.params.contains(&var.def) {
            return None;
        }
        if !self.visiting.insert(var.def.clone()) {
            return Some(Ty::Any);
        }
        let parent_environment = self.enter_environment(
            FunctionResultantEnvironmentTransition::Visiting(var.def.clone()),
        );

        let bounds = self
            .vars
            .get(&var.def)
            .map(|bounds| bounds.bounds.bounds().read().freeze());
        let result = match bounds {
            Some(bounds) if !bounds.lbs.is_empty() || !bounds.ubs.is_empty() => {
                Some(Ty::Let(Interned::new(self.close_bounds(&bounds))))
            }
            _ => Some(Ty::Any),
        };

        self.environment = parent_environment;
        self.visiting.remove(&var.def);
        result
    }

    fn close_bounds(&mut self, bounds: &TypeBounds) -> TypeBounds {
        let lbs = bounds
            .lbs
            .iter()
            .map(|bound| self.mutate(bound, false).unwrap_or_else(|| bound.clone()))
            .collect();
        let ubs = bounds
            .ubs
            .iter()
            .map(|bound| match bound {
                Ty::Var(_) => bound.clone(),
                _ => self.mutate(bound, true).unwrap_or_else(|| bound.clone()),
            })
            .collect();
        TypeBounds { lbs, ubs }
    }
}

impl TyMutator for FunctionResultantCloser<'_> {
    fn mutate(&mut self, ty: &Ty, pol: bool) -> Option<Ty> {
        self.steps += 1;
        if self.steps > Self::STEP_BUDGET
            || self.visited > Self::NODE_BUDGET
            || self.depth >= Self::MAX_DEPTH
        {
            return None;
        }

        let env = self.environment;
        if let Ty::Var(var) = ty {
            let key = (env, var.def.clone(), pol);
            if let Some(result) = self.var_memo.get(&key) {
                return result.clone();
            }
            self.depth += 1;
            let result = if matches!(var.def.as_ref(), Decl::Generated(_))
                && (!pol
                    || self
                        .vars
                        .get(&var.def)
                        .is_some_and(|b| b.bounds.bounds().read().lbs.is_empty()))
            {
                None
            } else {
                self.lower_bounds_of(var)
            };
            self.depth -= 1;
            self.var_memo.insert(key, result.clone());
            return result;
        }

        let node_key = ty.interned_id().map(|(disc, addr)| (env, disc, addr, pol));
        if let Some(key) = node_key
            && let Some(result) = self.node_memo.get(&key)
        {
            return result.clone();
        }

        self.depth += 1;
        let result = match ty {
            Ty::Let(bounds) => Some(Ty::Let(Interned::new(self.close_bounds(bounds)))),
            Ty::Func(sig) => self
                .close_scoped_sig(sig, pol)
                .map(|sig| Ty::Func(Interned::new(sig))),
            Ty::Pattern(sig) => self
                .close_scoped_sig(sig, pol)
                .map(|sig| Ty::Pattern(Interned::new(sig))),
            _ => self.mutate_rec(ty, pol),
        };
        self.depth -= 1;

        if let Some(key) = node_key {
            self.node_memo.insert(key, result.clone());
        }
        result
    }
}

struct Joiner {
    break_or_continue_or_return: bool,
    definite: Ty,
    possibles: Vec<Ty>,
    returns: Vec<Ty>,
}
impl Joiner {
    fn finalize(self) -> Ty {
        crate::log_debug_ct!(
            "join: {:?} {:?} returns {:?}",
            self.possibles,
            self.definite,
            self.returns
        );

        let normal = Self::finalize_normal(self.definite, self.possibles);
        if self.returns.is_empty() {
            if self.break_or_continue_or_return {
                return Ty::Builtin(BuiltinTy::Never);
            }
            return normal;
        }

        let returned = Self::finalize_types(self.returns);
        if self.break_or_continue_or_return {
            return Ty::Unary(TypeUnary::new(UnaryOp::Return, returned));
        }

        if Self::is_none_like(&normal) {
            return Ty::Any;
        }
        if normal == returned {
            return normal;
        }

        Ty::from_types([normal, returned].into_iter())
    }

    fn finalize_normal(definite: Ty, possibles: Vec<Ty>) -> Ty {
        if possibles.is_empty() {
            return definite;
        }
        if possibles.len() == 1 {
            return possibles.into_iter().next().unwrap();
        }

        // let mut definite = definite.clone();
        // for p in &possibles {
        //     definite = definite.join(p);
        // }

        // crate::log_debug_ct!("possibles: {:?} {:?}", definite, possibles);

        Ty::Any
    }

    fn finalize_types(types: Vec<Ty>) -> Ty {
        if types.len() == 1 {
            return types.into_iter().next().unwrap();
        }

        Ty::from_types(types.into_iter())
    }

    fn is_none_like(ty: &Ty) -> bool {
        use typst::foundations::{NoneValue, Type, Value};
        match ty {
            Ty::Builtin(
                BuiltinTy::Space | BuiltinTy::None | BuiltinTy::Clause | BuiltinTy::FlowNone,
            ) => true,
            Ty::Builtin(BuiltinTy::Type(ty)) => *ty == Type::of::<NoneValue>(),
            Ty::Value(v) => matches!(v.val, Value::None),
            _ => false,
        }
    }

    fn is_content_like(ty: &Ty) -> bool {
        use typst::foundations::{Content, Type, Value};
        match ty {
            Ty::Builtin(BuiltinTy::Content(..)) => true,
            Ty::Builtin(BuiltinTy::Type(ty)) => *ty == Type::of::<Content>(),
            Ty::Value(v) => matches!(v.val, Value::Content(..)),
            _ => false,
        }
    }

    fn split_control(child: Ty) -> ControlSplit {
        match child {
            Ty::Unary(unary) if unary.op == UnaryOp::Return => ControlSplit {
                normal: None,
                returns: vec![unary.lhs.clone()],
                terminal: true,
            },
            Ty::Builtin(BuiltinTy::Break | BuiltinTy::Continue | BuiltinTy::Never) => {
                ControlSplit {
                    normal: None,
                    returns: vec![],
                    terminal: true,
                }
            }
            Ty::If(if_ty) => {
                let then = Self::split_control(if_ty.then.as_ref().clone());
                let else_ = Self::split_control(if_ty.else_.as_ref().clone());

                let mut returns = then.returns;
                returns.extend(else_.returns);

                let then_normal = then.normal.filter(|ty| !Self::is_none_like(ty));
                let else_normal = else_.normal.filter(|ty| !Self::is_none_like(ty));
                let normal = if then_normal.is_none() && else_normal.is_none() {
                    None
                } else {
                    Some(Ty::If(IfTy::new(
                        if_ty.cond.clone(),
                        then_normal.unwrap_or(Ty::Builtin(BuiltinTy::None)).into(),
                        else_normal.unwrap_or(Ty::Builtin(BuiltinTy::None)).into(),
                    )))
                };

                ControlSplit {
                    normal,
                    returns,
                    terminal: then.terminal && else_.terminal,
                }
            }
            normal if Self::is_none_like(&normal) => ControlSplit {
                normal: None,
                returns: vec![],
                terminal: false,
            },
            normal => ControlSplit {
                normal: Some(normal),
                returns: vec![],
                terminal: false,
            },
        }
    }

    fn join(&mut self, child: Ty) {
        if self.break_or_continue_or_return {
            return;
        }

        let ControlSplit {
            normal,
            returns,
            terminal,
        } = Self::split_control(child);

        self.returns.extend(returns);
        if let Some(normal) = normal {
            self.join_normal(normal);
        }
        if terminal {
            self.break_or_continue_or_return = true;
        }
    }

    fn join_normal(&mut self, child: Ty) {
        if Self::is_none_like(&child) {
            return;
        }
        if matches!(self.definite, Ty::Any) && !matches!(child, Ty::Any) {
            self.definite = Ty::Builtin(BuiltinTy::None);
        }
        if Self::is_content_like(&self.definite) && Self::is_content_like(&child) {
            self.definite = Ty::Builtin(BuiltinTy::Content(None));
            return;
        }
        // Typst block collection join semantics (`{ e1; e2 }`):
        match (&self.definite, &child) {
            // Preserve a known tuple/array even if a sibling expression inferred `Any`
            // (e.g. a CeTZ draw block mixing an opaque helper call with `get-ctx(...)`).
            (Ty::Tuple(_), Ty::Any) | (Ty::Array(_), Ty::Any) => {
                return;
            }
            (Ty::Tuple(a), Ty::Tuple(b)) => {
                if a.len() + b.len() <= 64 {
                    let mut elems = Vec::with_capacity(a.len() + b.len());
                    elems.extend(a.iter().cloned());
                    elems.extend(b.iter().cloned());
                    self.definite = Ty::Tuple(elems.into());
                } else {
                    let merged: Vec<Ty> = a.iter().chain(b.iter()).cloned().collect();
                    let elem = Ty::from_types(merged.into_iter());
                    self.definite = Ty::Array(elem.into());
                }
                return;
            }
            (Ty::Tuple(a), Ty::Array(b)) => {
                let mut elems = Vec::with_capacity(a.len() + 1);
                elems.extend(a.iter().cloned());
                elems.push(Ty::Unary(TypeUnary::new(
                    UnaryOp::Spread,
                    Ty::Array(b.clone()),
                )));
                self.definite = Ty::Tuple(elems.into());
                return;
            }
            (Ty::Array(a), Ty::Tuple(b)) => {
                let mut elems = Vec::with_capacity(b.len() + 1);
                elems.push(Ty::Unary(TypeUnary::new(
                    UnaryOp::Spread,
                    Ty::Array(a.clone()),
                )));
                elems.extend(b.iter().cloned());
                self.definite = Ty::Tuple(elems.into());
                return;
            }
            (Ty::Array(a), Ty::Array(b)) => {
                let elem = Ty::from_types([a.as_ref().clone(), b.as_ref().clone()].into_iter());
                self.definite = Ty::Array(elem.into());
                return;
            }
            (Ty::Dict(a), Ty::Dict(b)) => {
                self.definite = Ty::Dict(a.merge_override(b));
                return;
            }
            (Ty::WithRecord(a), Ty::Dict(b)) => {
                self.definite =
                    Ty::WithRecord(RecordExtTy::new(a.base.clone(), a.fields.merge_override(b)));
                return;
            }
            (Ty::Dict(a), Ty::WithRecord(b)) => {
                self.definite = Ty::WithRecord(RecordExtTy::new(
                    Ty::Dict(a.clone()).into(),
                    b.fields.clone(),
                ));
                return;
            }
            _ => {}
        }

        match (child, &self.definite) {
            (Ty::Any, _) => self.definite = Ty::Any,
            (Ty::Var(var), _) => self.possibles.push(Ty::Var(var)),
            // todo: check possibles
            (Ty::Array(arr), Ty::Builtin(BuiltinTy::None)) => self.definite = Ty::Array(arr),
            (Ty::Array(..), _) => self.definite = Ty::undef(),
            (Ty::Tuple(elems), Ty::Builtin(BuiltinTy::None)) => self.definite = Ty::Tuple(elems),
            (Ty::Tuple(..), _) => self.definite = Ty::undef(),
            // todo: mystery flow none
            // todo: possible some style (auto)
            (Ty::Builtin(ty), Ty::Builtin(BuiltinTy::None)) => self.definite = Ty::Builtin(ty),
            (Ty::Builtin(..), _) => self.definite = Ty::undef(),
            // todo: value join
            (Ty::Value(ins_ty), Ty::Builtin(BuiltinTy::None)) => self.definite = Ty::Value(ins_ty),
            (Ty::Value(..), _) => self.definite = Ty::undef(),
            (Ty::Func(func), Ty::Builtin(BuiltinTy::None)) => self.definite = Ty::Func(func),
            (Ty::Func(..), _) => self.definite = Ty::undef(),
            (Ty::Dict(dict), Ty::Builtin(BuiltinTy::None)) => self.definite = Ty::Dict(dict),
            (Ty::Dict(..), _) => self.definite = Ty::undef(),
            (Ty::With(with), Ty::Builtin(BuiltinTy::None)) => self.definite = Ty::With(with),
            (Ty::With(..), _) => self.definite = Ty::undef(),
            (Ty::Args(args), Ty::Builtin(BuiltinTy::None)) => self.definite = Ty::Args(args),
            (Ty::Args(..), _) => self.definite = Ty::undef(),
            (Ty::Pattern(pat), Ty::Builtin(BuiltinTy::None)) => self.definite = Ty::Pattern(pat),
            (Ty::Pattern(..), _) => self.definite = Ty::undef(),
            (Ty::Select(sel), Ty::Builtin(BuiltinTy::None)) => self.definite = Ty::Select(sel),
            (Ty::Select(..), _) => self.definite = Ty::undef(),
            (Ty::Unary(unary), Ty::Builtin(BuiltinTy::None)) => self.definite = Ty::Unary(unary),
            (Ty::Unary(..), _) => self.definite = Ty::undef(),
            (Ty::Binary(binary), Ty::Builtin(BuiltinTy::None)) => {
                self.definite = Ty::Binary(binary)
            }
            (Ty::Binary(..), _) => self.definite = Ty::undef(),
            (Ty::If(if_ty), Ty::Builtin(BuiltinTy::None)) => self.definite = Ty::If(if_ty),
            (Ty::If(..), _) => self.definite = Ty::undef(),
            (Ty::Union(types), Ty::Builtin(BuiltinTy::None)) => self.definite = Ty::Union(types),
            (Ty::Union(..), _) => self.definite = Ty::undef(),
            (Ty::Inter(types), Ty::Builtin(BuiltinTy::None)) => self.definite = Ty::Inter(types),
            (Ty::Inter(..), _) => self.definite = Ty::undef(),
            (Ty::Neg(inner), Ty::Builtin(BuiltinTy::None)) => self.definite = Ty::Neg(inner),
            (Ty::Neg(..), _) => self.definite = Ty::undef(),
            (Ty::WithRecord(ext), Ty::Builtin(BuiltinTy::None)) => {
                self.definite = Ty::WithRecord(ext)
            }
            (Ty::WithRecord(..), _) => self.definite = Ty::undef(),
            (Ty::Let(bounds), Ty::Builtin(BuiltinTy::None)) => self.definite = Ty::Let(bounds),
            (Ty::Let(..), _) => self.definite = Ty::undef(),
            (Ty::Param(param), Ty::Builtin(BuiltinTy::None)) => self.definite = Ty::Param(param),
            (Ty::Param(..), _) => self.definite = Ty::undef(),
            (Ty::Boolean(b), Ty::Builtin(BuiltinTy::None)) => self.definite = Ty::Boolean(b),
            (Ty::Boolean(..), _) => self.definite = Ty::undef(),
        }
    }
}
impl Default for Joiner {
    fn default() -> Self {
        Self {
            break_or_continue_or_return: false,
            definite: Ty::Builtin(BuiltinTy::None),
            possibles: Vec::new(),
            returns: Vec::new(),
        }
    }
}

struct VarReplacer {
    def: DeclExpr,
    with: Ty,
}

impl TyMutator for VarReplacer {
    fn mutate(&mut self, ty: &Ty, pol: bool) -> Option<Ty> {
        if let Ty::Var(var) = ty
            && var.def == self.def
        {
            return Some(self.with.clone());
        }

        self.mutate_rec(ty, pol)
    }
}

#[cfg(test)]
mod function_resultant_closer_tests {
    use super::*;

    #[test]
    #[allow(clippy::mutable_key_type)]
    fn signature_binder_collection_visits_shared_type_once() {
        const DEPTH: usize = 16;

        let def: DeclExpr = Decl::lit("input").into();
        let var = TypeVar::new("input".into(), def);
        let var_ty = Ty::Var(var);
        let mut shared = Ty::Func(SigTy::unary(var_ty.clone(), var_ty));
        for _ in 0..DEPTH {
            shared = Ty::Tuple(vec![shared.clone(), shared].into());
        }

        let mut seen = FxHashSet::default();
        let mut traversed = FxHashSet::default();
        let mut binders = vec![];
        TypeChecker::collect_signature_input_binders(
            &shared,
            &FxHashSet::default(),
            &mut seen,
            &mut traversed,
            &mut binders,
        );

        assert_eq!(binders.len(), 1);
        assert!(binders[0].1.is_empty());
        assert_eq!(traversed.len(), DEPTH + 2);
    }

    #[test]
    fn memo_isolated_by_signature_binder_scope() {
        let def: DeclExpr = Decl::lit("input").into();
        let var = TypeVar::new("input".into(), def.clone());
        let var_ty = Ty::Var(var.clone());
        let bound = Ty::Boolean(Some(true));

        let mut var_bounds = DynTypeBounds::default();
        var_bounds.lbs.insert_mut(bound.clone());
        let mut vars = FxHashMap::default();
        vars.insert(def, TypeVarBounds::new(var.as_ref().clone(), var_bounds));

        let scoped = Ty::Func(SigTy::unary(var_ty.clone(), var_ty.clone()));
        let body = Ty::Tuple(vec![var_ty.clone(), scoped.clone(), var_ty.clone()].into());
        let mut closer = FunctionResultantCloser::new(&vars, FxHashSet::default());

        let closed = closer.mutate(&body, true).expect("outer variables close");
        let Ty::Tuple(items) = closed else {
            panic!("expected tuple resultant");
        };
        let expected = Ty::Let(
            TypeBounds {
                lbs: vec![bound],
                ubs: vec![],
            }
            .into(),
        );

        assert_eq!(items.as_ref(), &[expected.clone(), scoped, expected]);
        assert_eq!(closer.visited, 2);
    }
}

#[cfg(test)]
mod type_check_stats_tests {
    use typst::syntax::Source;

    #[test]
    fn type_check_stats_measure_work_across_imports() {
        let sources = concat!(
            "// path: tyck-stats/dep.typ\n",
            "#let f(x) = (x, 1)\n",
            "-----\n",
            "// path: tyck-stats/main.typ\n",
            "#import \"dep.typ\": f\n",
            "#let y = f(1)\n",
        );

        crate::tests::run_with_sources(sources, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let shared = ctx.shared_();
                let main_src = shared.source_by_path(&path).unwrap();
                let dep_src = shared
                    .source_by_path(&path.parent().unwrap().join("dep.typ"))
                    .unwrap();

                shared.type_check(&main_src);
                shared.type_check(&main_src);

                let stats = ctx.shared().analysis.report_query_stats_json();
                let stat_of = |file: Option<String>| {
                    stats
                        .iter()
                        .find(|e| e.query == "type_check" && e.file == file)
                        .cloned()
                        .unwrap()
                };
                let key = |src: &Source| format!("{:?}", src.id()).replace('\\', "/");
                let main_stat = stat_of(Some(key(&main_src)));
                let dep_stat = stat_of(Some(key(&dep_src)));
                let total_stat = stat_of(None);

                assert_eq!((main_stat.count, main_stat.missing), (1, 1));
                assert_eq!((dep_stat.count, dep_stat.missing), (1, 1));
                assert_eq!(total_stat.count, 2);
                assert!(main_stat.total_ms >= dep_stat.total_ms);
            });
        });
    }
}

#[cfg(test)]
mod context_type_tests {
    use super::*;

    #[test]
    fn context_returns_content_and_keeps_inner_constraints() {
        let source = "#let styled(c) = context text(fill: c)[hi]\n#let val = context (1 + 2)\n";
        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);
                let var_ty = |name: &str, pol: bool| {
                    let bounds = info
                        .vars
                        .values()
                        .find(|v| v.name().as_ref() == name)
                        .unwrap();
                    info.simplify(bounds.as_type(), pol)
                };

                assert_eq!(var_ty("val", true), Ty::Builtin(BuiltinTy::Content(None)));
                let Ty::Func(sig) = var_ty("styled", true) else {
                    panic!("expected function signature for styled");
                };
                assert_eq!(sig.body, Some(Ty::Builtin(BuiltinTy::Content(None))));
                let param_ty = var_ty("c", false);
                assert_ne!(
                    param_ty,
                    Ty::Any,
                    "parameter constraint inside context body must still be inferred"
                );
            });
        });
    }
}

#[cfg(test)]
mod block_join_tests {
    use super::*;

    #[test]
    fn block_preserves_return_after_void_and_local_func_and_joins_content() {
        let source = concat!(
            "#let after-assert(x) = { assert(x != none); (x,) }\n",
            "#let after-insert(..a) = { let d = a.named(); if true { d.insert(\"k\", 1) }; [ok] }\n",
            "#let after-local-fn(x) = { let helper(v) = (v,); helper(x) }\n",
            "#let two-content() = { [alpha]; [beta] }\n",
        );
        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);
                let ret_of = |name: &str| {
                    let bounds = info
                        .vars
                        .values()
                        .find(|v| v.name().as_ref() == name)
                        .unwrap();
                    let Ty::Func(sig) = info.simplify(bounds.as_type(), true) else {
                        panic!("expected func for {name}");
                    };
                    sig.body.clone().unwrap()
                };

                assert!(matches!(ret_of("after-assert"), Ty::Tuple(_)));
                assert!(matches!(
                    ret_of("after-insert"),
                    Ty::Builtin(BuiltinTy::Content(_))
                ));
                assert!(matches!(ret_of("after-local-fn"), Ty::Tuple(_)));
                assert_eq!(ret_of("two-content"), Ty::Builtin(BuiltinTy::Content(None)));
            });
        });
    }
}
