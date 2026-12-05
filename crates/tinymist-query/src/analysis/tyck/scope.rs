//! Per-scope read-only type checking (`FileScope` sequential engine +
//! `FuncScope` lazy polymorphic engine) and compatibility `TypeInfo` assembly.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};
use tinymist_analysis::syntax::{
    Decl, DeclExpr, Expr, ExprInfo, FileScopeItem, ScopeBody, ScopeId, ScopeIndex,
};
use tinymist_analysis::ty::{
    ArgsTy, BuiltinTy, PolyScheme, ScopeOracle, ScopeTypeInfo, ScopeTypeResult, Ty, TypeInfo,
    TypeVar, TypeVarBounds, fingerprint_ty,
};
use typst::syntax::ast::BinOp;

use super::{SharedContext, SolverState, TypeChecker, TypeEnv, TypstFileId};
use crate::adt::interner::Interned;
use crate::docs::UntypedDefDocs;

/// Maximum fixpoint iterations for mutually recursive function scopes (`f <-> g`).
const MAX_CYCLE_ITERS: usize = 2;

/// Maximum outgoing call sites recorded per callee within a single scope.
pub(super) const MAX_OUTGOING_CALLS_PER_CALLEE: usize = 8;

/// Computes a deterministic, span-free 36-bit tag identifying `scope_id` so
/// scope-local generated `DefId`s never collide when multiple scopes are
/// assembled into a single compatibility [`TypeInfo`].
pub(crate) fn scope_fresh_tag(scope_id: &ScopeId) -> u64 {
    let mut h = DefaultHasher::new();
    match scope_id {
        ScopeId::File(fid) => {
            0u8.hash(&mut h);
            fid.hash(&mut h);
        }
        ScopeId::Func(key) => {
            1u8.hash(&mut h);
            key.fid.hash(&mut h);
            key.name.as_ref().hash(&mut h);
            key.ordinal.hash(&mut h);
        }
    }
    // Keep non-zero 36-bit tag (disjoint from legacy tag 0).
    let raw = h.finish() & ((1u64 << 36) - 1);
    if raw == 0 { 1 } else { raw }
}

/// Type-checks a single named top-level function scope (`#let f(...) = ...`)
/// strictly read-only with respect to all other scopes via `oracle`.
pub(crate) fn check_func_scope(
    ctx: Arc<SharedContext>,
    ei: ExprInfo,
    scope_body: &ScopeBody,
    oracle: &mut dyn ScopeOracle,
) -> Arc<ScopeTypeInfo> {
    let scope_id = scope_body.scope_id.clone();
    let func = scope_body
        .func
        .as_ref()
        .expect("FuncScope must carry a FuncExpr");
    let def_id = func.decl.clone();

    let mut info = TypeInfo::default();
    info.valid = true;
    info.fid = Some(ei.fid);
    info.revision = ei.revision;

    let mut solver = SolverState::default();
    solver.scope_fresh_tag = scope_fresh_tag(&scope_id);

    let mut checker = TypeChecker {
        ctx,
        ei,
        info,
        module_exports: Default::default(),
        checking_module_exports: Default::default(),
        call_cache: Default::default(),
        overwritten_vars: Default::default(),
        live_input_vars: Default::default(),
        input_contract_bounds: Default::default(),
        solver,
        flow_env: Default::default(),
        scope_oracle: Some(oracle),
        current_scope: Some(scope_id.clone()),
        readonly_vars: Default::default(),
        recorded_deps: Default::default(),
        outgoing_calls: Default::default(),
        env: None,
    };

    checker.check_func(func);

    let sig = checker
        .info
        .scheme_roots
        .get(&def_id)
        .cloned()
        .unwrap_or(Ty::Any);
    let scheme = Arc::new(PolyScheme::build(&checker.info.vars, &sig));
    let scheme_hash = scheme.fingerprint();

    let outgoing_calls = simplify_outgoing_calls(&checker.info, checker.outgoing_calls);
    let (local_vars, external_vars) =
        partition_scope_vars(checker.info.vars, &checker.readonly_vars);
    let deps = finalize_deps(checker.recorded_deps);

    Arc::new(ScopeTypeInfo {
        scope_id,
        body_fingerprint: scope_body.body_fingerprint,
        deps,
        local_vars,
        external_vars,
        var_docs: checker.info.var_docs,
        mapping: checker.info.mapping,
        outgoing_calls,
        result: ScopeTypeResult::Func {
            sig,
            scheme,
            scheme_hash,
        },
    })
}

/// Type-checks a top-level `FileScope` sequentially in source order, publishing
/// each `let` binding's frozen type immediately as its statement completes
/// while leaving top-level `FuncScope`s lazy.
pub(crate) fn check_file_scope(
    ctx: Arc<SharedContext>,
    ei: ExprInfo,
    oracle: &mut dyn ScopeOracle,
) -> Arc<ScopeTypeInfo> {
    let scope_id = ScopeId::File(ei.fid);
    let body_fingerprint = ei
        .scope_index
        .scopes
        .get(&scope_id)
        .map(|b| b.body_fingerprint)
        .unwrap_or(0);

    let mut info = TypeInfo::default();
    info.valid = true;
    info.fid = Some(ei.fid);
    info.revision = ei.revision;

    let mut solver = SolverState::default();
    solver.scope_fresh_tag = scope_fresh_tag(&scope_id);

    let file_items = ei.scope_index.file_items.clone();
    let exports_map = ei.exports.clone();

    let mut checker = TypeChecker {
        ctx,
        ei,
        info,
        module_exports: Default::default(),
        checking_module_exports: Default::default(),
        call_cache: Default::default(),
        overwritten_vars: Default::default(),
        live_input_vars: Default::default(),
        input_contract_bounds: Default::default(),
        solver,
        flow_env: Default::default(),
        scope_oracle: Some(oracle),
        current_scope: Some(scope_id.clone()),
        readonly_vars: Default::default(),
        recorded_deps: Default::default(),
        outgoing_calls: Default::default(),
        env: None,
    };

    let mut seq_exports: Vec<(DeclExpr, Ty)> = Vec::new();
    let mut export_hashes: FxHashMap<DeclExpr, u128> = FxHashMap::default();
    let mut seq_export_idx: FxHashMap<DeclExpr, usize> = FxHashMap::default();

    for item in &file_items {
        match item {
            FileScopeItem::Func { .. } => {
                // Top-level named functions are independent lazy FuncScopes.
                // Never eagerly check their bodies here.
            }
            FileScopeItem::Stmt {
                expr, bound_decls, ..
            } => {
                let child_ty = checker.check(expr);
                checker.apply_block_narrowing(expr, &child_ty);

                let mut to_publish: Vec<DeclExpr> = bound_decls.clone();
                collect_assigned_local_decls(
                    expr,
                    &checker.ei.scope_index,
                    &scope_id,
                    &mut to_publish,
                );

                for d in to_publish {
                    if checker.readonly_vars.contains(&d) {
                        continue;
                    }
                    let Some(vb) = checker.info.vars.get(&d) else {
                        continue;
                    };
                    let var_ty = vb.as_type();
                    let frozen_ty = checker.info.simplify(var_ty.clone(), true);
                    let hash = fingerprint_ty(&frozen_ty);
                    let opt_scheme = if is_callable_ty(&frozen_ty)
                        || checker.info.scheme_roots.contains_key(&d)
                    {
                        let root = checker.info.scheme_roots.get(&d).cloned().unwrap_or(var_ty);
                        Some(Arc::new(PolyScheme::build(&checker.info.vars, &root)))
                    } else {
                        None
                    };
                    if let Some(oracle) = checker.scope_oracle.as_deref_mut() {
                        oracle.publish_prefix_binding(
                            d.clone(),
                            frozen_ty.clone(),
                            hash,
                            opt_scheme,
                        );
                    }
                    export_hashes.insert(d.clone(), hash);
                    if let Some(&idx) = seq_export_idx.get(&d) {
                        seq_exports[idx].1 = frozen_ty;
                    } else {
                        seq_export_idx.insert(d.clone(), seq_exports.len());
                        seq_exports.push((d, frozen_ty));
                    }
                }
            }
        }
    }

    // Populate named module exports without eagerly checking same-file FuncScopes.
    let mut named_exports = FxHashMap::default();
    for (k, v) in exports_map.iter() {
        if let Expr::Decl(d) = v
            && matches!(
                checker.ei.scope_index.decl_to_scope.get(d),
                Some(ScopeId::Func(_))
            )
        {
            let var = TypeVar {
                name: d.name().clone(),
                def: d.clone(),
            };
            named_exports.insert(k.clone(), Ty::Var(var.into()));
        } else {
            let ty = checker.check(v);
            named_exports.insert(k.clone(), ty);
        }
    }

    let outgoing_calls = simplify_outgoing_calls(&checker.info, checker.outgoing_calls);
    let (local_vars, external_vars) =
        partition_scope_vars(checker.info.vars, &checker.readonly_vars);
    let deps = finalize_deps(checker.recorded_deps);

    Arc::new(ScopeTypeInfo {
        scope_id,
        body_fingerprint,
        deps,
        local_vars,
        external_vars,
        var_docs: checker.info.var_docs,
        mapping: checker.info.mapping,
        outgoing_calls,
        result: ScopeTypeResult::File {
            seq_exports,
            named_exports,
            export_hashes,
        },
    })
}

/// Assembles a full-file compatibility [`TypeInfo`] from a file's `FileScope`
/// and its checked `FuncScope`s.
///
/// Owned `local_vars` from every scope are merged first so they always take
/// precedence over read-only `external_vars` mirrors.
pub(crate) fn assemble_type_info(
    ei: &ExprInfo,
    file_scope: &ScopeTypeInfo,
    func_scopes: &FxHashMap<ScopeId, Arc<ScopeTypeInfo>>,
) -> Arc<TypeInfo> {
    let mut info = TypeInfo::default();
    info.valid = true;
    info.fid = Some(ei.fid);
    info.revision = ei.revision;

    let mut all_scopes: Vec<&ScopeTypeInfo> = Vec::with_capacity(1 + func_scopes.len());
    all_scopes.push(file_scope);
    for (sid, sinfo) in func_scopes {
        if sid.file_id() == ei.fid {
            all_scopes.push(sinfo.as_ref());
        }
    }

    // Pass 1: merge strictly owned `local_vars`, `var_docs`, `mapping`, and FuncScope schemes.
    for sinfo in &all_scopes {
        for (decl, bounds) in &sinfo.local_vars {
            info.vars.insert(decl.clone(), bounds.clone());
        }
        for (decl, docs) in &sinfo.var_docs {
            info.var_docs
                .entry(decl.clone())
                .or_insert_with(|| docs.clone());
        }
        for (span, tys) in &sinfo.mapping {
            info.mapping
                .entry(*span)
                .or_default()
                .extend(tys.iter().cloned());
        }
        if let ScopeTypeResult::Func { sig, scheme, .. } = &sinfo.result
            && let Some(body) = ei.scope_index.scopes.get(&sinfo.scope_id)
            && let Some(decl) = &body.decl
        {
            info.scheme_roots.insert(decl.clone(), sig.clone());
            info.cache_scheme(decl.clone(), scheme.clone());
        }
    }

    // Pass 2: fill read-only mirrors for cross-file external vars not owned by this file.
    for sinfo in &all_scopes {
        for (decl, bounds) in &sinfo.external_vars {
            info.vars
                .entry(decl.clone())
                .or_insert_with(|| bounds.clone());
        }
    }

    // Exports from FileScope.
    if let ScopeTypeResult::File { named_exports, .. } = &file_scope.result {
        info.exports = named_exports.clone();
    }

    // Ensure every exported non-func decl also has a lazy scheme root.
    for expr in ei.exports.values() {
        if let Expr::Decl(decl) = expr
            && !info.scheme_roots.contains_key(decl)
            && !info.external_scheme_sources.contains_key(decl)
            && let Some(var_bounds) = info.vars.get(decl)
        {
            info.scheme_roots.insert(decl.clone(), var_bounds.as_type());
        }
    }

    Arc::new(info)
}

/// Checks every member of a type-check component using the per-scope read-only
/// engine and assembles a compatibility [`TypeInfo`] for each member.
pub(super) fn check_component_with_scopes(
    env: &mut TypeEnv,
    members: &[TypstFileId],
) -> FxHashMap<TypstFileId, Arc<TypeInfo>> {
    let mut driver = ComponentScopeDriver::new(env);
    let mut results = FxHashMap::default();

    for &fid in members.iter().rev() {
        let ei = driver
            .env
            .exprs
            .get(&fid)
            .unwrap_or_else(|| panic!("component expression batch is missing {fid:?}"))
            .clone();
        let guard = driver.env.ctx.query_stat(fid, "type_check");
        guard.miss();

        let type_check_start = tinymist_std::time::Instant::now();
        driver.current_fid = fid;

        // 1. Evaluate FileScope sequentially (top-level FuncScopes stay lazy).
        let file_scope = driver
            .demand_scope(&ScopeId::File(fid))
            .expect("FileScope must succeed for component member");

        // 2. Demand every remaining FuncScope in this file to assemble the
        //    complete compatibility TypeInfo (Step 4 will demand only the
        //    cursor scope for LSP hover/completion).
        let func_ids: Vec<ScopeId> = ei
            .scope_index
            .file_items
            .iter()
            .filter_map(|item| match item {
                FileScopeItem::Func { scope_id, .. } => Some(scope_id.clone()),
                FileScopeItem::Stmt { .. } => None,
            })
            .collect();
        let mut func_scopes = FxHashMap::default();
        for sid in func_ids {
            if let Some(sinfo) = driver.demand_scope(&sid) {
                func_scopes.insert(sid, sinfo);
            }
        }

        let info = assemble_type_info(&ei, &file_scope, &func_scopes);
        let elapsed = type_check_start.elapsed();
        crate::log_debug_ct!("Per-scope type checking on {fid:?} took {elapsed:?}");
        results.insert(fid, info);
    }

    results
}

/// Concrete [`ScopeOracle`] driving per-scope checking for one dependency
/// component (handling sequential `FileScope` prefix exports, lazy `FuncScope`
/// checking, bounded mutual-recursion fixpoint, and external file lookup).
struct ComponentScopeDriver<'a> {
    env: &'a mut TypeEnv,
    current_fid: TypstFileId,
    /// Completed per-scope results within this component.
    scope_cache: FxHashMap<ScopeId, Arc<ScopeTypeInfo>>,
    /// Sequential prefix bindings published by `FileScope`s in source order.
    prefix_bindings: FxHashMap<DeclExpr, (Ty, u128, Option<Arc<PolyScheme>>)>,
    /// Active scopes currently on the call stack (for cycle detection).
    active_scopes: Vec<ScopeId>,
    /// Parallel stack tracking whether each active frame encountered a cycle back-edge.
    cycle_hit_stack: Vec<bool>,
    /// Scopes that were hit as cycle back-edge targets (cycle heads).
    cycle_roots: FxHashSet<ScopeId>,
    /// Current iteration approximation for active cycle-head `FuncScope`s.
    cycle_approx: FxHashMap<ScopeId, (Arc<PolyScheme>, u128)>,
    /// External file `TypeInfo` cache within this driver to avoid redundant lookups.
    ext_type_infos: FxHashMap<TypstFileId, Option<(ExprInfo, Arc<TypeInfo>)>>,
}

impl<'a> ComponentScopeDriver<'a> {
    fn new(env: &'a mut TypeEnv) -> Self {
        Self {
            env,
            current_fid: *tinymist_world::DETACHED_ENTRY,
            scope_cache: FxHashMap::default(),
            prefix_bindings: FxHashMap::default(),
            active_scopes: Vec::new(),
            cycle_hit_stack: Vec::new(),
            cycle_roots: FxHashSet::default(),
            cycle_approx: FxHashMap::default(),
            ext_type_infos: FxHashMap::default(),
        }
    }

    fn mark_cycle(&mut self, target: &ScopeId) {
        if let Some(pos) = self.active_scopes.iter().position(|s| s == target) {
            self.cycle_roots.insert(target.clone());
            for flag in &mut self.cycle_hit_stack[pos..] {
                *flag = true;
            }
        }
    }

    fn open_cycle_scheme() -> (Arc<PolyScheme>, u128) {
        let scheme = Arc::new(PolyScheme {
            vars: Vec::new(),
            body: Ty::Any,
        });
        let hash = scheme.fingerprint();
        (scheme, hash)
    }

    fn external_info(&mut self, fid: TypstFileId) -> Option<(ExprInfo, Arc<TypeInfo>)> {
        if let Some(cached) = self.ext_type_infos.get(&fid) {
            return cached.clone();
        }
        let ei = self.env.expr_info(self.current_fid, fid);
        let entry = ei.and_then(|ei| {
            let ti = self.env.external_type_info(self.current_fid, ei.clone())?;
            Some((ei, ti))
        });
        self.ext_type_infos.insert(fid, entry.clone());
        entry
    }

    fn demand_scope(&mut self, scope_id: &ScopeId) -> Option<Arc<ScopeTypeInfo>> {
        if let Some(cached) = self.scope_cache.get(scope_id) {
            return Some(cached.clone());
        }
        if self.active_scopes.contains(scope_id) {
            self.mark_cycle(scope_id);
            return None;
        }

        let fid = scope_id.file_id();
        let ei = self.env.exprs.get(&fid)?.clone();
        let ctx = self.env.ctx.clone();
        let prev_fid = self.current_fid;
        self.current_fid = fid;

        self.active_scopes.push(scope_id.clone());
        self.cycle_hit_stack.push(false);

        let mut result = match scope_id {
            ScopeId::File(_) => check_file_scope(ctx.clone(), ei.clone(), self),
            ScopeId::Func(_) => {
                let body = ei.scope_index.scopes.get(scope_id)?.clone();
                check_func_scope(ctx.clone(), ei.clone(), &body, self)
            }
        };

        let hit_cycle = self.cycle_hit_stack.pop().unwrap_or(false);
        self.active_scopes.pop();

        // Bounded fixpoint convergence for cycle-head FuncScopes (`f <-> g`).
        let was_cycle_root = self.cycle_roots.remove(scope_id);
        let needs_fixpoint = matches!(
            &result.result,
            ScopeTypeResult::Func {
                sig: Ty::Any | Ty::Builtin(BuiltinTy::Never | BuiltinTy::Undef),
                ..
            }
        );
        if was_cycle_root && needs_fixpoint && matches!(scope_id, ScopeId::Func(_)) {
            if let Some(body) = ei.scope_index.scopes.get(scope_id).cloned() {
                let mut prev_hash = result.interface_hash();
                for _iter in 1..MAX_CYCLE_ITERS {
                    if let Some((scheme, hash)) = result.func_scheme() {
                        self.cycle_approx
                            .insert(scope_id.clone(), (scheme.clone(), hash));
                    }
                    self.active_scopes.push(scope_id.clone());
                    self.cycle_hit_stack.push(false);
                    let next = check_func_scope(ctx.clone(), ei.clone(), &body, self);
                    self.cycle_hit_stack.pop();
                    self.active_scopes.pop();
                    self.cycle_roots.remove(scope_id);

                    let next_hash = next.interface_hash();
                    result = next;
                    if next_hash == prev_hash {
                        break;
                    }
                    prev_hash = next_hash;
                }
                self.cycle_approx.remove(scope_id);
            }
        }

        self.current_fid = prev_fid;

        // Commit to cache unless this frame depended on an unresolved outer cycle
        // approximation (in which case a later demand will re-run cleanly).
        let outer_in_cycle = self.cycle_hit_stack.last().copied().unwrap_or(false);
        if (!hit_cycle || was_cycle_root) && !outer_in_cycle {
            self.scope_cache.insert(scope_id.clone(), result.clone());
        }

        Some(result)
    }
}

impl ScopeOracle for ComponentScopeDriver<'_> {
    fn scheme_of(&mut self, decl: &DeclExpr) -> Option<(Arc<PolyScheme>, u128)> {
        let fid = decl.file_id()?;
        if self.env.component.contains(&fid) {
            let scope_id = self
                .env
                .exprs
                .get(&fid)?
                .scope_index
                .decl_to_scope
                .get(decl)
                .cloned()?;
            match scope_id {
                ScopeId::Func(_) => {
                    if self.active_scopes.contains(&scope_id) {
                        self.mark_cycle(&scope_id);
                        return Some(
                            self.cycle_approx
                                .get(&scope_id)
                                .cloned()
                                .unwrap_or_else(Self::open_cycle_scheme),
                        );
                    }
                    let info = self.demand_scope(&scope_id)?;
                    info.func_scheme().map(|(s, h)| (s.clone(), h))
                }
                ScopeId::File(_) => {
                    if let Some((_, hash, opt_scheme)) = self.prefix_bindings.get(decl) {
                        return opt_scheme.as_ref().map(|s| (s.clone(), *hash));
                    }
                    if !self.active_scopes.contains(&scope_id) {
                        let _ = self.demand_scope(&scope_id);
                        if let Some((_, hash, opt_scheme)) = self.prefix_bindings.get(decl) {
                            return opt_scheme.as_ref().map(|s| (s.clone(), *hash));
                        }
                    }
                    None
                }
            }
        } else {
            let (ext_ei, ext_ti) = self.external_info(fid)?;
            if let Some(scheme) = ext_ti.get_or_build_scheme(decl) {
                let hash = scheme.fingerprint();
                return Some((scheme, hash));
            }
            if let Some(Expr::Decl(target)) = ext_ei.exports.get(decl.name())
                && let Some(scheme) = ext_ti.get_or_build_scheme(target)
            {
                let hash = scheme.fingerprint();
                return Some((scheme, hash));
            }
            None
        }
    }

    fn binding_type_of(&mut self, decl: &DeclExpr) -> Option<(Ty, u128)> {
        let fid = decl.file_id()?;
        if self.env.component.contains(&fid) {
            if let Some((ty, hash, _)) = self.prefix_bindings.get(decl) {
                return Some((ty.clone(), *hash));
            }
            let scope_id = self
                .env
                .exprs
                .get(&fid)?
                .scope_index
                .decl_to_scope
                .get(decl)
                .cloned()?;
            match scope_id {
                ScopeId::Func(_) => {
                    if self.active_scopes.contains(&scope_id) {
                        self.mark_cycle(&scope_id);
                        return Some((Ty::Any, 0));
                    }
                    let info = self.demand_scope(&scope_id)?;
                    match &info.result {
                        ScopeTypeResult::Func {
                            sig, scheme_hash, ..
                        } => Some((sig.clone(), *scheme_hash)),
                        _ => None,
                    }
                }
                ScopeId::File(_) => {
                    if !self.active_scopes.contains(&scope_id) {
                        let _ = self.demand_scope(&scope_id);
                        if let Some((ty, hash, _)) = self.prefix_bindings.get(decl) {
                            return Some((ty.clone(), *hash));
                        }
                    }
                    None
                }
            }
        } else {
            let (ext_ei, ext_ti) = self.external_info(fid)?;
            let target = if ext_ti.vars.contains_key(decl) {
                decl
            } else if let Some(Expr::Decl(d)) = ext_ei.exports.get(decl.name()) {
                d
            } else {
                return None;
            };
            let ext_ty = ext_ti.vars.get(target)?.as_type();
            let def = ext_ti.simplify(ext_ty, true);
            let hash = fingerprint_ty(&def);
            Some((def, hash))
        }
    }

    fn module_export(
        &mut self,
        fid: TypstFileId,
        name: &Interned<str>,
    ) -> Option<(Option<DeclExpr>, Ty, u128)> {
        let ext_ei = if let Some(ei) = self.env.exprs.get(&fid) {
            ei.clone()
        } else {
            self.env.expr_info(self.current_fid, fid)?
        };
        let ext_expr = ext_ei.exports.get(name)?.clone();
        let target_decl = match &ext_expr {
            Expr::Decl(d) => Some(d.clone()),
            Expr::Ref(r) => match &r.root {
                Some(Expr::Decl(d)) => Some(d.clone()),
                _ => None,
            },
            _ => None,
        };

        if let Some(target) = target_decl {
            if matches!(target.as_ref(), Decl::Module(_)) {
                let ty = Ty::Builtin(BuiltinTy::Module(target.clone()));
                let hash = fingerprint_ty(&ty);
                return Some((Some(target), ty, hash));
            }
            if let Some((scheme, hash)) = self.scheme_of(&target) {
                return Some((Some(target), scheme.body.clone(), hash));
            }
            if let Some((ty, hash)) = self.binding_type_of(&target) {
                return Some((Some(target), ty, hash));
            }
            return Some((Some(target), Ty::Any, 0));
        }

        // Non-declaration export expression (literal, dict, type, etc.).
        if self.env.component.contains(&fid) {
            let file_sid = ScopeId::File(fid);
            if !self.active_scopes.contains(&file_sid) {
                let file_info = self.demand_scope(&file_sid)?;
                if let ScopeTypeResult::File { named_exports, .. } = &file_info.result
                    && let Some(ty) = named_exports.get(name)
                {
                    return Some((None, ty.clone(), fingerprint_ty(ty)));
                }
            }
            None
        } else {
            let (_, ext_ti) = self.external_info(fid)?;
            let ty = ext_ti.exports.get(name)?.clone();
            let def = ext_ti.simplify(ty, true);
            let hash = fingerprint_ty(&def);
            Some((None, def, hash))
        }
    }

    fn var_docs_of(&mut self, decl: &DeclExpr) -> Option<Arc<UntypedDefDocs>> {
        let fid = decl.file_id()?;
        if self.env.component.contains(&fid) {
            let scope_id = self
                .env
                .exprs
                .get(&fid)?
                .scope_index
                .decl_to_scope
                .get(decl)?
                .clone();
            self.scope_cache
                .get(&scope_id)
                .and_then(|info| info.var_docs.get(decl).cloned())
        } else {
            let (ext_ei, ext_ti) = self.external_info(fid)?;
            ext_ti.var_docs.get(decl).cloned().or_else(|| {
                if let Some(Expr::Decl(target)) = ext_ei.exports.get(decl.name()) {
                    ext_ti.var_docs.get(target).cloned()
                } else {
                    None
                }
            })
        }
    }

    fn publish_prefix_binding(
        &mut self,
        decl: DeclExpr,
        ty: Ty,
        hash: u128,
        scheme: Option<Arc<PolyScheme>>,
    ) {
        self.prefix_bindings.insert(decl, (ty, hash, scheme));
    }
}

fn is_callable_ty(ty: &Ty) -> bool {
    match ty {
        Ty::Func(_) | Ty::With(_) => true,
        Ty::Union(items) => items.iter().any(is_callable_ty),
        _ => false,
    }
}

fn collect_assigned_local_decls(
    expr: &Expr,
    scope_index: &ScopeIndex,
    file_scope_id: &ScopeId,
    out: &mut Vec<DeclExpr>,
) {
    if let Expr::Binary(bin) = expr
        && matches!(
            bin.op,
            BinOp::Assign
                | BinOp::AddAssign
                | BinOp::SubAssign
                | BinOp::MulAssign
                | BinOp::DivAssign
        )
    {
        match &bin.operands.0 {
            Expr::Ref(r) => {
                if let Some(Expr::Decl(d)) = &r.root
                    && scope_index.decl_to_scope.get(d) == Some(file_scope_id)
                    && !out.contains(d)
                {
                    out.push(d.clone());
                }
            }
            Expr::Decl(d) => {
                if scope_index.decl_to_scope.get(d) == Some(file_scope_id) && !out.contains(d) {
                    out.push(d.clone());
                }
            }
            _ => {}
        }
    }
}

fn simplify_outgoing_calls(
    info: &TypeInfo,
    raw_calls: FxHashMap<DeclExpr, Vec<Interned<ArgsTy>>>,
) -> FxHashMap<DeclExpr, Vec<Interned<ArgsTy>>> {
    raw_calls
        .into_iter()
        .map(|(callee, calls)| {
            let simplified = calls
                .into_iter()
                .map(|args| {
                    let mut next = args.as_ref().clone();
                    next.inputs = args
                        .inputs
                        .iter()
                        .map(|arg| info.simplify(arg.clone(), false))
                        .collect::<Vec<_>>()
                        .into();
                    Interned::new(next)
                })
                .collect();
            (callee, simplified)
        })
        .collect()
}

fn partition_scope_vars(
    all_vars: FxHashMap<DeclExpr, TypeVarBounds>,
    readonly_vars: &FxHashSet<DeclExpr>,
) -> (
    FxHashMap<DeclExpr, TypeVarBounds>,
    FxHashMap<DeclExpr, TypeVarBounds>,
) {
    let mut local_vars = FxHashMap::default();
    let mut external_vars = FxHashMap::default();
    for (k, v) in all_vars {
        if readonly_vars.contains(&k) {
            external_vars.insert(k, v);
        } else {
            local_vars.insert(k, v);
        }
    }
    (local_vars, external_vars)
}

fn finalize_deps(recorded: FxHashMap<DeclExpr, u128>) -> Vec<(DeclExpr, u128)> {
    let mut deps: Vec<(DeclExpr, u128)> = recorded.into_iter().collect();
    deps.sort_by(|(a, _), (b, _)| a.cmp(b));
    deps
}

#[cfg(test)]
mod tests {

    #[test]
    fn file_scope_sequential_let_exports_no_false_cycle_and_preserves_shadowing() {
        let source = r#"
#let cfg = (scale: 2)
#let f() = cfg.scale
#let out1 = f()
#let cfg = (scale: "shadowed")
#let g() = cfg.scale
#let out2 = g()
"#;

        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);

                let out1 = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "out1")
                    .expect("out1 must exist");
                let out1_ty = info.simplify(out1.as_type(), false);
                let out1_desc = format!("{out1_ty:?}");
                assert!(
                    out1_desc.contains("2") && !out1_desc.contains("shadowed"),
                    "expected out1 to resolve to Int(2) via sequential prefix export, got: {out1_desc}"
                );

                let out2 = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "out2")
                    .expect("out2 must exist");
                let out2_ty = info.simplify(out2.as_type(), false);
                let out2_desc = format!("{out2_ty:?}");
                assert!(
                    out2_desc.contains("shadowed"),
                    "expected out2 to resolve to shadowed str, got: {out2_desc}"
                );
            });
        });
    }

    #[test]
    fn func_scope_is_strictly_readonly_across_callers() {
        let source = r#"
#let id(x) = x
#let caller1() = id(42)
#let caller2() = id("hello")
#let r1 = caller1()
#let r2 = caller2()
"#;

        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);

                let r1 = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "r1")
                    .expect("r1 must exist");
                let r1_desc = format!("{:?}", info.simplify(r1.as_type(), false));
                assert!(r1_desc.contains("42"), "expected r1=42, got: {r1_desc}");

                let r2 = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "r2")
                    .expect("r2 must exist");
                let r2_desc = format!("{:?}", info.simplify(r2.as_type(), false));
                assert!(
                    r2_desc.contains("hello"),
                    "expected r2=\"hello\", got: {r2_desc}"
                );

                // Strictly read-only: calling `id(42)` and `id("hello")` from
                // other scopes must NOT pollute `id`'s parameter `x`!
                let x_param = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "x")
                    .expect("id param x must exist");
                let x_lbs = x_param.bounds.bounds().read().lbs.clone();
                let x_lbs_desc = format!("{x_lbs:?}");
                assert!(
                    !x_lbs_desc.contains("42") && !x_lbs_desc.contains("hello"),
                    "FuncScope(id) parameter x must not be mutated by callers, got lbs: {x_lbs_desc}"
                );
            });
        });
    }

    #[test]
    fn mutually_recursive_func_scopes_converge_without_stack_overflow() {
        let source = r#"
#let even(n) = if n == 0 { true } else { odd(n - 1) }
#let odd(n) = if n == 0 { false } else { even(n - 1) }
#let res = even(4)
"#;

        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);

                let res = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "res")
                    .expect("res must exist");
                let res_desc = format!("{:?}", info.simplify(res.as_type(), false));
                assert!(
                    res_desc.contains("true")
                        || res_desc.contains("false")
                        || res_desc.contains("Bool"),
                    "expected mutually recursive even(4) to yield bool, got: {res_desc}"
                );
            });
        });
    }
}
