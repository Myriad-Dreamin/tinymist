//! Per-scope read-only type checking (`FileScope` sequential engine +
//! `FuncScope` lazy polymorphic engine), incremental early-cutoff driver
//! (`GlobalScopeDriver`), and compatibility `TypeInfo` assembly.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use tinymist_analysis::syntax::{
    Decl, DeclExpr, Expr, ExprInfo, FileScopeItem, ScopeBody, ScopeId, ScopeIndex,
};
use tinymist_analysis::ty::{
    ArgsTy, BuiltinTy, PolyScheme, ScopeDep, ScopeOracle, ScopeTypeInfo, ScopeTypeResult, Ty,
    TypeInfo, TypeVar, TypeVarBounds, fingerprint_ty,
};
use typst::syntax::ast::BinOp;

use super::super::global::InFlightScopeClaim;
use super::{SharedContext, SolverState, TypeChecker, TypstFileId};
use crate::adt::interner::Interned;
use crate::docs::UntypedDefDocs;

/// Maximum fixpoint iterations for mutually recursive function scopes (`f <-> g`).
const MAX_CYCLE_ITERS: usize = 2;

/// Maximum outgoing call sites recorded per callee within a single scope.
pub(super) const MAX_OUTGOING_CALLS_PER_CALLEE: usize = 8;

/// Cached per-scope type-checking entry stored in `AnalysisRevSlot::scope_types`.
/// Summary of a mutual-recursion cycle SCC closed at a cycle-root scope,
/// enabling exact cycle-free early-cutoff validation on subsequent revisions
/// without publishing degraded open-cycle results for non-root members.
#[derive(Clone)]
pub(crate) struct CycleSccSummary {
    /// `(member_scope_id, body_fingerprint)` for every non-root cycle member
    /// visited while computing the root scope.
    pub members: Arc<[(ScopeId, u128)]>,
    /// Deduplicated external dependencies leaving the cycle SCC (`root ∪ members`).
    pub ext_deps: Arc<[(ScopeDep, u128)]>,
}

#[derive(Clone)]
pub(crate) struct CachedScopeType {
    /// Revision of the owning source file when `info.mapping` spans were produced.
    pub file_revision: usize,
    /// Span-free structural fingerprint of the scope's syntax body.
    pub body_fingerprint: u128,
    /// Immutable per-scope type-checking output.
    pub info: Arc<ScopeTypeInfo>,
    /// Non-`None` when this scope closed a mutual-recursion cycle SCC.
    pub cycle_scc: Option<CycleSccSummary>,
    /// Lazily materialized single-scope `TypeInfo` view (built at most once per
    /// cached scope revision instead of once per span lookup).
    single_ti: Arc<OnceLock<Arc<TypeInfo>>>,
}

impl CachedScopeType {
    pub(crate) fn new(
        file_revision: usize,
        body_fingerprint: u128,
        info: Arc<ScopeTypeInfo>,
    ) -> Self {
        Self::with_cycle_scc(file_revision, body_fingerprint, info, None)
    }

    pub(crate) fn with_cycle_scc(
        file_revision: usize,
        body_fingerprint: u128,
        info: Arc<ScopeTypeInfo>,
        cycle_scc: Option<CycleSccSummary>,
    ) -> Self {
        Self {
            file_revision,
            body_fingerprint,
            info,
            cycle_scc,
            single_ti: Arc::new(OnceLock::new()),
        }
    }

    pub(crate) fn single_type_info(&self, ei: &ExprInfo) -> Arc<TypeInfo> {
        self.single_ti
            .get_or_init(|| single_scope_type_info(ei, &self.info))
            .clone()
    }
}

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
    let body_fingerprint =
        checker
            .ei
            .scope_index
            .scope_fingerprint(checker.ei.fid, &scope_id, &checker.ei.docstrings);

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
        mapping: flatten_mapping(checker.info.mapping),
        outgoing_calls,
        result: ScopeTypeResult::Func {
            sig,
            lazy_scheme: Arc::new(OnceLock::new()),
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
        .scope_fingerprint(ei.fid, &scope_id, &ei.docstrings);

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
                    // Only eagerly simplify/hash bindings that are actually
                    // captured by at least one same-file FuncScope; uncaptured
                    // top-level bindings (e.g. 2,000+ fontawesome icons) are
                    // frozen lazily on demand if an external file imports them.
                    if !checker.ei.scope_index.captured_file_decls.contains(&d) {
                        continue;
                    }
                    let Some(vb) = checker.info.vars.get(&d) else {
                        continue;
                    };
                    let var_ty = vb.as_type();
                    let frozen_ty = checker.info.simplify(var_ty, true);
                    let hash = fingerprint_ty(&frozen_ty);
                    if let Some(oracle) = checker.scope_oracle.as_deref_mut() {
                        oracle.publish_prefix_binding(d.clone(), frozen_ty.clone(), hash, None);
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
        mapping: flatten_mapping(checker.info.mapping),
        outgoing_calls,
        result: ScopeTypeResult::File {
            export_types: Arc::new(Mutex::new(seq_exports.iter().cloned().collect())),
            seq_exports,
            named_exports,
            export_hashes: Arc::new(Mutex::new(export_hashes)),
        },
    })
}

/// Builds a lightweight, self-contained [`TypeInfo`] covering ONLY a single
/// [`ScopeTypeInfo`] (used by LSP cursor queries without checking sibling
/// scopes).
pub(crate) fn single_scope_type_info(ei: &ExprInfo, scope_info: &ScopeTypeInfo) -> Arc<TypeInfo> {
    let mut info = TypeInfo::default();
    info.valid = true;
    info.fid = Some(ei.fid);
    info.revision = ei.revision;

    for (decl, bounds) in &scope_info.local_vars {
        info.vars.insert(decl.clone(), bounds.clone());
    }
    for (decl, bounds) in &scope_info.external_vars {
        info.vars
            .entry(decl.clone())
            .or_insert_with(|| bounds.clone());
    }
    for (decl, docs) in &scope_info.var_docs {
        info.var_docs.insert(decl.clone(), docs.clone());
    }
    info.mapping.reserve(scope_info.mapping.len());
    for (span, ty) in &scope_info.mapping {
        info.mapping.entry(*span).or_default().insert(ty.clone());
    }

    match &scope_info.result {
        ScopeTypeResult::Func { sig, .. } => {
            if let Some(body) = ei.scope_index.scopes.get(&scope_info.scope_id)
                && let Some(decl) = &body.decl
            {
                info.scheme_roots.insert(decl.clone(), sig.clone());
                if let Some(scheme) = scope_info.cached_func_scheme() {
                    info.cache_scheme(decl.clone(), scheme);
                }
            }
        }
        ScopeTypeResult::File { named_exports, .. } => {
            info.exports = named_exports.clone();
        }
    }

    Arc::new(info)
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
        info.mapping.reserve(sinfo.mapping.len());
        for (span, ty) in &sinfo.mapping {
            info.mapping.entry(*span).or_default().insert(ty.clone());
        }
        if let ScopeTypeResult::Func { sig, .. } = &sinfo.result
            && let Some(body) = ei.scope_index.scopes.get(&sinfo.scope_id)
            && let Some(decl) = &body.decl
        {
            info.scheme_roots.insert(decl.clone(), sig.clone());
            if let Some(scheme) = sinfo.cached_func_scheme() {
                info.cache_scheme(decl.clone(), scheme);
            }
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

/// Checks a single scope on demand using `SharedContext`'s revision-managed
/// per-scope incremental cache with dependency-interface early-cutoff.
pub(crate) fn scope_type_check(
    ctx: Arc<SharedContext>,
    scope_id: &ScopeId,
    need_fresh_spans: bool,
) -> Option<Arc<ScopeTypeInfo>> {
    let mut driver = GlobalScopeDriver::new(ctx);
    driver.demand_scope(scope_id, need_fresh_spans)
}

pub(crate) fn scope_type_check_cached(
    ctx: Arc<SharedContext>,
    scope_id: &ScopeId,
    need_fresh_spans: bool,
) -> Option<CachedScopeType> {
    let mut driver = GlobalScopeDriver::new(ctx);
    let info = driver.demand_scope(scope_id, need_fresh_spans)?;
    if let Some(cached) = driver.ctx.current_scope_type(scope_id) {
        return Some(cached);
    }
    let fid = scope_id.file_id();
    let ei = driver.expr_info(fid)?;
    let body_fp = ei
        .scope_index
        .scope_fingerprint(fid, scope_id, &ei.docstrings);
    Some(CachedScopeType::new(ei.revision, body_fp, info))
}

/// Type-checks a complete file using the per-scope incremental cache with
/// early-cutoff, reusing any unchanged scopes from previous revisions and
/// assembling a compatibility [`TypeInfo`].
pub(crate) fn type_check_file_incremental(ctx: Arc<SharedContext>, ei: &ExprInfo) -> Arc<TypeInfo> {
    let mut driver = GlobalScopeDriver::new(ctx);
    driver.check_full_file(ei)
}

/// Global per-scope incremental [`ScopeOracle`] backed by
/// [`SharedContext`]'s revision-managed `scope_types` cache.
///
/// Guarantees:
/// - **Strict Cross-Scope Read-Only**: every foreign scope is accessed through
///   immutable `Arc<ScopeTypeInfo>` / `Arc<PolyScheme>`.
/// - **True Early-Cutoff**: if a scope's span-free `body_fingerprint` matches
///   its previous revision AND every recorded span-free `(ScopeDep, hash)` still
///   resolves to the exact same interface hash, the previous `Arc<ScopeTypeInfo>`
///   is reused with **0 recomputations**.
/// - **Deadlock-Free Concurrency**: uses non-blocking `current()` / `previous()`
///   / `publish()` on `IncrCacheMap` rather than holding cross-file locks while
///   recursing.
pub(crate) struct GlobalScopeDriver {
    ctx: Arc<SharedContext>,
    /// Local ExprInfo cache for this driver invocation.
    expr_cache: FxHashMap<TypstFileId, Option<ExprInfo>>,
    /// Local scope cache for this driver invocation (also mirrors published scopes).
    local_scopes: FxHashMap<ScopeId, Arc<ScopeTypeInfo>>,
    /// Sequential prefix bindings published by in-progress `FileScope`s in source order.
    prefix_bindings: FxHashMap<DeclExpr, (Ty, u128, Option<Arc<PolyScheme>>)>,
    /// Active scopes currently being computed on this call stack.
    active_scopes: Vec<ScopeId>,
    /// Parallel stack tracking whether each active frame hit a cycle back-edge.
    cycle_hit_stack: Vec<bool>,
    /// Scopes hit as cycle back-edge targets (cycle heads).
    cycle_roots: FxHashSet<ScopeId>,
    /// Current iteration approximation for active cycle-head `FuncScope`s.
    cycle_approx: FxHashMap<ScopeId, (Arc<PolyScheme>, u128)>,
    /// Non-root cycle members recorded during an active cycle computation:
    /// `member_scope -> (body_fp, recorded_deps)` for building `CycleSccSummary`
    /// once the outermost cycle root finishes.
    cycle_member_records: FxHashMap<ScopeId, (u128, Vec<(ScopeDep, u128)>)>,
    /// Scopes currently undergoing early-cutoff dependency validation (cycle guard).
    validating: FxHashSet<ScopeId>,
}

impl GlobalScopeDriver {
    pub(crate) fn new(ctx: Arc<SharedContext>) -> Self {
        Self {
            ctx,
            expr_cache: FxHashMap::default(),
            local_scopes: FxHashMap::default(),
            prefix_bindings: FxHashMap::default(),
            active_scopes: Vec::new(),
            cycle_hit_stack: Vec::new(),
            cycle_roots: FxHashSet::default(),
            cycle_approx: FxHashMap::default(),
            cycle_member_records: FxHashMap::default(),
            validating: FxHashSet::default(),
        }
    }

    fn expr_info(&mut self, fid: TypstFileId) -> Option<ExprInfo> {
        if let Some(cached) = self.expr_cache.get(&fid) {
            return cached.clone();
        }
        let ei = self.ctx.expr_stage_by_id(fid);
        self.expr_cache.insert(fid, ei.clone());
        ei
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

    /// Computes a span-free [`ScopeDep`] for a declaration in `fid`.
    fn dep_for_decl(&self, ei: &ExprInfo, decl: &DeclExpr) -> ScopeDep {
        let fid = ei.fid;
        if let Some(sid @ ScopeId::Func(_)) = ei.scope_index.decl_to_scope.get(decl) {
            return ScopeDep::FuncScope(sid.clone());
        }
        if let Some((name, ordinal)) = ei.scope_index.decl_ordinals.get(decl) {
            return ScopeDep::FileBinding {
                fid,
                name: name.clone(),
                ordinal: *ordinal,
            };
        }
        ScopeDep::ModuleExport {
            fid,
            name: decl.name().clone(),
        }
    }

    /// Resolves the current 128-bit interface hash of a span-free [`ScopeDep`]
    /// during early-cutoff validation.
    fn current_dep_hash(&mut self, dep: &ScopeDep) -> Option<u128> {
        match dep {
            ScopeDep::FuncScope(sid) => {
                if self.active_scopes.contains(sid) || self.validating.contains(sid) {
                    return None;
                }
                self.demand_scope(sid, false).map(|s| s.interface_hash())
            }
            ScopeDep::FileBinding { fid, name, ordinal } => {
                let ei = self.expr_info(*fid)?;
                let decl = ei
                    .scope_index
                    .ordinal_to_decl
                    .get(&(name.clone(), *ordinal))?
                    .clone();
                if let Some((_, hash, _)) = self.prefix_bindings.get(&decl) {
                    return Some(*hash);
                }
                let file_sid = ScopeId::File(*fid);
                if self.active_scopes.contains(&file_sid) || self.validating.contains(&file_sid) {
                    return None;
                }
                let file_info = self.demand_scope(&file_sid, false)?;
                self.resolve_file_binding(&ei, &file_info, &decl)
                    .map(|(_, hash)| hash)
            }
            ScopeDep::ModuleExport { fid, name } => {
                self.module_export(*fid, name).map(|(_, _, _, hash)| hash)
            }
        }
    }

    /// Resolves `(frozen_ty, hash)` for a top-level `FileScope` binding,
    /// lazily simplifying and hashing uncaptured bindings on first external read.
    fn resolve_file_binding(
        &self,
        ei: &ExprInfo,
        file_info: &ScopeTypeInfo,
        decl: &DeclExpr,
    ) -> Option<(Ty, u128)> {
        let ScopeTypeResult::File {
            export_types,
            export_hashes,
            ..
        } = &file_info.result
        else {
            return None;
        };

        if let Some(ty) = export_types.lock().get(decl).cloned() {
            let hash = {
                let mut hashes = export_hashes.lock();
                *hashes
                    .entry(decl.clone())
                    .or_insert_with(|| fingerprint_ty(&ty))
            };
            return Some((ty, hash));
        }

        // Uncaptured binding: simplify lazily from `file_info.local_vars`.
        let vb = file_info.local_vars.get(decl)?;
        let ti = if let Some(cached) = self.ctx.current_scope_type(&file_info.scope_id) {
            cached.single_type_info(ei)
        } else {
            single_scope_type_info(ei, file_info)
        };
        let frozen_ty = ti.simplify(vb.as_type(), true);
        let hash = fingerprint_ty(&frozen_ty);
        export_types.lock().insert(decl.clone(), frozen_ty.clone());
        export_hashes.lock().insert(decl.clone(), hash);
        Some((frozen_ty, hash))
    }

    /// Checks whether `dep` targets a scope contained inside `scc_set`.
    fn dep_in_scc(&mut self, dep: &ScopeDep, scc_set: &FxHashSet<ScopeId>) -> bool {
        match dep {
            ScopeDep::FuncScope(sid) => scc_set.contains(sid),
            ScopeDep::FileBinding { fid, .. } => scc_set.contains(&ScopeId::File(*fid)),
            ScopeDep::ModuleExport { fid, name } => {
                if scc_set.contains(&ScopeId::File(*fid)) {
                    return true;
                }
                if let Some(ext_ei) = self.expr_info(*fid)
                    && let Some(Expr::Decl(decl)) = ext_ei.exports.get(name)
                    && let Some(sid) = ext_ei.scope_index.decl_to_scope.get(decl)
                {
                    return scc_set.contains(sid);
                }
                false
            }
        }
    }

    /// Builds a cycle-free [`CycleSccSummary`] for a completed cycle root
    /// (covering both self-recursion and multi-scope mutual recursion) from
    /// `root_deps` and the recorded non-root `cycle_member_records`.
    fn build_cycle_scc_summary(
        &mut self,
        root_sid: &ScopeId,
        root_deps: &[(ScopeDep, u128)],
    ) -> CycleSccSummary {
        let records = std::mem::take(&mut self.cycle_member_records);
        let mut scc_set: FxHashSet<ScopeId> = FxHashSet::default();
        scc_set.insert(root_sid.clone());
        let mut members = Vec::with_capacity(records.len());
        for (sid, (fp, _)) in &records {
            scc_set.insert(sid.clone());
            members.push((sid.clone(), *fp));
        }

        let mut ext_map: FxHashMap<ScopeDep, u128> = FxHashMap::default();
        for (dep, hash) in root_deps {
            if !self.dep_in_scc(dep, &scc_set) {
                ext_map.entry(dep.clone()).or_insert(*hash);
            }
        }
        for (_, (_, mdeps)) in records {
            for (dep, hash) in mdeps {
                if !self.dep_in_scc(&dep, &scc_set) {
                    ext_map.entry(dep).or_insert(hash);
                }
            }
        }

        let ext_deps: Vec<(ScopeDep, u128)> = ext_map.into_iter().collect();
        CycleSccSummary {
            members: members.into_boxed_slice().into(),
            ext_deps: ext_deps.into_boxed_slice().into(),
        }
    }

    /// Attempts to validate and reuse `cached` from a previous revision via
    /// true dependency-interface early-cutoff (including cycle-SCC summaries).
    fn validate_cached(
        &mut self,
        scope_id: &ScopeId,
        ei: &ExprInfo,
        body_fp: u128,
        need_fresh_spans: bool,
        cached: &CachedScopeType,
    ) -> bool {
        if cached.body_fingerprint != body_fp {
            return false;
        }
        if need_fresh_spans && cached.file_revision != ei.revision {
            return false;
        }
        if !self.validating.insert(scope_id.clone()) {
            return false;
        }

        let mut all_match = true;
        if let Some(scc) = &cached.cycle_scc {
            // 1. Verify every non-root cycle member's span-free body fingerprint.
            for (member_sid, prev_fp) in scc.members.iter() {
                let Some(mei) = self.expr_info(member_sid.file_id()) else {
                    all_match = false;
                    break;
                };
                if !mei.scope_index.scopes.contains_key(member_sid) {
                    all_match = false;
                    break;
                }
                let cur_fp = mei.scope_index.scope_fingerprint(
                    member_sid.file_id(),
                    member_sid,
                    &mei.docstrings,
                );
                if cur_fp != *prev_fp {
                    all_match = false;
                    break;
                }
            }
            // 2. Verify every external dependency leaving the cycle SCC.
            if all_match {
                for (dep, prev_hash) in scc.ext_deps.iter() {
                    if self.current_dep_hash(dep) != Some(*prev_hash) {
                        all_match = false;
                        break;
                    }
                }
            }
        } else {
            for (dep, prev_hash) in &cached.info.deps {
                if self.current_dep_hash(dep) != Some(*prev_hash) {
                    all_match = false;
                    break;
                }
            }
        }

        self.validating.remove(scope_id);
        all_match
    }

    pub(crate) fn demand_scope(
        &mut self,
        scope_id: &ScopeId,
        need_fresh_spans: bool,
    ) -> Option<Arc<ScopeTypeInfo>> {
        let fid = scope_id.file_id();
        let ei = self.expr_info(fid)?;
        let body = ei.scope_index.scopes.get(scope_id)?.clone();
        let body_fp = ei
            .scope_index
            .scope_fingerprint(fid, scope_id, &ei.docstrings);

        // 1. Check current-revision cache first (O(1) hit).
        if let Some(cached) = self.ctx.current_scope_type(scope_id)
            && (!need_fresh_spans || cached.file_revision == ei.revision)
        {
            self.local_scopes
                .insert(scope_id.clone(), cached.info.clone());
            return Some(cached.info);
        }

        // 2. Cycle guard on active stack.
        if self.active_scopes.contains(scope_id) {
            self.mark_cycle(scope_id);
            return None;
        }

        // 3. Early-cutoff validation against previous revision.
        if let Some(prev) = self.ctx.previous_scope_type(scope_id)
            && self.validate_cached(scope_id, &ei, body_fp, need_fresh_spans, &prev)
        {
            let _stat = self.ctx.query_stat(fid, "scope_type_check");
            // Republish validated entry into current revision (preserving its
            // original `file_revision` so span-freshness remains exact!).
            self.ctx.publish_scope_type(scope_id.clone(), prev.clone());
            self.local_scopes
                .insert(scope_id.clone(), prev.info.clone());
            return Some(prev.info);
        }

        // 3b. Deduplicate concurrent misses across Rayon/LSP threads without
        //     risking deadlock (wait-for cycle detection falls back locally).
        let in_flight_guard = match self.ctx.acquire_in_flight_scope(scope_id.clone()) {
            InFlightScopeClaim::Claimed(guard) => {
                // Double-check current cache in case the previous owner just published.
                if let Some(cached) = self.ctx.current_scope_type(scope_id)
                    && (!need_fresh_spans || cached.file_revision == ei.revision)
                {
                    guard.complete(Some(cached.info.clone()));
                    self.local_scopes
                        .insert(scope_id.clone(), cached.info.clone());
                    return Some(cached.info);
                }
                Some(guard)
            }
            InFlightScopeClaim::Waited(Some(info)) => {
                self.local_scopes.insert(scope_id.clone(), info.clone());
                return Some(info);
            }
            InFlightScopeClaim::Waited(None) => {
                if let Some(cached) = self.ctx.current_scope_type(scope_id)
                    && (!need_fresh_spans || cached.file_revision == ei.revision)
                {
                    self.local_scopes
                        .insert(scope_id.clone(), cached.info.clone());
                    return Some(cached.info);
                }
                None
            }
            InFlightScopeClaim::CycleFallback => None,
        };

        // 4. Cache miss: compute this scope strictly read-only.
        let scope_guard = self.ctx.query_stat(fid, "scope_type_check");
        scope_guard.miss();

        let file_guard = self.ctx.mark_file_type_checked(fid).then(|| {
            let g = self.ctx.query_stat(fid, "type_check");
            g.miss();
            g
        });

        self.active_scopes.push(scope_id.clone());
        self.cycle_hit_stack.push(false);

        let mut result = match scope_id {
            ScopeId::File(_) => check_file_scope(self.ctx.clone(), ei.clone(), self),
            ScopeId::Func(_) => check_func_scope(self.ctx.clone(), ei.clone(), &body, self),
        };

        let hit_cycle = self.cycle_hit_stack.pop().unwrap_or(false);
        self.active_scopes.pop();

        // Bounded fixpoint convergence for cycle-head FuncScopes whose iteration 0
        // yielded a purely open return type.
        let was_cycle_root = self.cycle_roots.remove(scope_id);
        let needs_fixpoint = matches!(
            &result.result,
            ScopeTypeResult::Func {
                sig: Ty::Any | Ty::Builtin(BuiltinTy::Never | BuiltinTy::Undef),
                ..
            }
        );
        if was_cycle_root && needs_fixpoint && matches!(scope_id, ScopeId::Func(_)) {
            let mut prev_hash = result.interface_hash();
            for _iter in 1..MAX_CYCLE_ITERS {
                self.cycle_member_records.clear();
                if let Some((scheme, hash)) = result.func_scheme() {
                    self.cycle_approx.insert(scope_id.clone(), (scheme, hash));
                }
                self.active_scopes.push(scope_id.clone());
                self.cycle_hit_stack.push(false);
                let next = check_func_scope(self.ctx.clone(), ei.clone(), &body, self);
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

        drop(file_guard);
        drop(scope_guard);

        let outer_in_cycle = self.cycle_hit_stack.last().copied().unwrap_or(false);
        if (!hit_cycle || was_cycle_root) && !outer_in_cycle {
            let cycle_scc =
                was_cycle_root.then(|| self.build_cycle_scc_summary(scope_id, &result.deps));
            let entry =
                CachedScopeType::with_cycle_scc(ei.revision, body_fp, result.clone(), cycle_scc);
            self.ctx.publish_scope_type(scope_id.clone(), entry);
            self.local_scopes.insert(scope_id.clone(), result.clone());
            if let Some(guard) = in_flight_guard {
                guard.complete(Some(result.clone()));
            }
        } else {
            self.cycle_member_records
                .insert(scope_id.clone(), (body_fp, result.deps.clone()));
            if let Some(guard) = in_flight_guard {
                guard.complete(None);
            }
        }

        Some(result)
    }

    pub(crate) fn check_full_file(&mut self, ei: &ExprInfo) -> Arc<TypeInfo> {
        let fid = ei.fid;
        self.expr_cache.insert(fid, Some(ei.clone()));

        let type_check_start = tinymist_std::time::Instant::now();

        let file_sid = ScopeId::File(fid);
        let is_cold = self.ctx.current_scope_type(&file_sid).is_none()
            && self.ctx.previous_scope_type(&file_sid).is_none();
        let _full_file_guard = if is_cold && self.ctx.mark_file_type_checked(fid) {
            let g = self.ctx.query_stat(fid, "type_check");
            g.miss();
            Some(g)
        } else {
            None
        };

        // 1. Demand FileScope sequentially (reusing cached entry via early-cutoff
        //    if top-level statements and their dependencies are unchanged).
        let file_scope = self
            .demand_scope(&file_sid, false)
            .expect("FileScope must exist");

        // 2. Demand every top-level FuncScope — in parallel via Rayon when there
        //    are >= 4 functions (safe because every FuncScope is strictly read-only
        //    and `IncrCacheMap` never blocks across threads).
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
        if func_ids.len() >= 4 {
            let ctx = self.ctx.clone();
            let ei_clone = ei.clone();
            let checked: Vec<(ScopeId, Arc<ScopeTypeInfo>)> = func_ids
                .par_iter()
                .filter_map(|sid| {
                    let mut worker = GlobalScopeDriver::new(ctx.clone());
                    worker.expr_cache.insert(fid, Some(ei_clone.clone()));
                    worker
                        .demand_scope(sid, false)
                        .map(|sinfo| (sid.clone(), sinfo))
                })
                .collect();
            for (sid, sinfo) in checked {
                func_scopes.insert(sid, sinfo);
            }
        } else {
            for sid in func_ids {
                if let Some(sinfo) = self.demand_scope(&sid, false) {
                    func_scopes.insert(sid, sinfo);
                }
            }
        }

        let info = assemble_type_info(ei, &file_scope, &func_scopes);
        let elapsed = type_check_start.elapsed();
        crate::log_debug_ct!("Incremental per-scope type checking on {fid:?} took {elapsed:?}");
        info
    }
}

impl ScopeOracle for GlobalScopeDriver {
    fn scheme_of(&mut self, decl: &DeclExpr) -> Option<(Arc<PolyScheme>, ScopeDep, u128)> {
        let fid = decl.file_id()?;
        let ei = self.expr_info(fid)?;
        let scope_id = ei.scope_index.decl_to_scope.get(decl).cloned()?;
        match scope_id {
            ScopeId::Func(_) => {
                let dep = ScopeDep::FuncScope(scope_id.clone());
                if self.active_scopes.contains(&scope_id) {
                    self.mark_cycle(&scope_id);
                    let (scheme, hash) = self
                        .cycle_approx
                        .get(&scope_id)
                        .cloned()
                        .unwrap_or_else(Self::open_cycle_scheme);
                    return Some((scheme, dep, hash));
                }
                let info = self.demand_scope(&scope_id, false)?;
                info.func_scheme().map(|(s, h)| (s, dep, h))
            }
            ScopeId::File(_) => {
                let dep = self.dep_for_decl(&ei, decl);
                if let Some((ty, hash, opt_scheme)) = self.prefix_bindings.get_mut(decl) {
                    if let Some(s) = opt_scheme {
                        return Some((s.clone(), dep, *hash));
                    }
                    if is_callable_ty(ty) {
                        let built = Arc::new(PolyScheme::build(&FxHashMap::default(), ty));
                        *opt_scheme = Some(built.clone());
                        return Some((built, dep, *hash));
                    }
                    return None;
                }
                if !self.active_scopes.contains(&scope_id) {
                    let file_info = self.demand_scope(&scope_id, false)?;
                    if let Some((ty, hash)) = self.resolve_file_binding(&ei, &file_info, decl)
                        && is_callable_ty(&ty)
                    {
                        let built = Arc::new(PolyScheme::build_with_fallback(
                            &file_info.local_vars,
                            &file_info.external_vars,
                            &ty,
                        ));
                        self.prefix_bindings
                            .insert(decl.clone(), (ty, hash, Some(built.clone())));
                        return Some((built, dep, hash));
                    }
                }
                None
            }
        }
    }

    fn binding_type_of(&mut self, decl: &DeclExpr) -> Option<(Ty, ScopeDep, u128)> {
        let fid = decl.file_id()?;
        let ei = self.expr_info(fid)?;
        let dep = self.dep_for_decl(&ei, decl);

        if let Some((ty, hash, _)) = self.prefix_bindings.get(decl) {
            return Some((ty.clone(), dep, *hash));
        }

        let scope_id = ei.scope_index.decl_to_scope.get(decl).cloned()?;
        match scope_id {
            ScopeId::Func(_) => {
                if self.active_scopes.contains(&scope_id) {
                    self.mark_cycle(&scope_id);
                    return Some((Ty::Any, dep, 0));
                }
                let info = self.demand_scope(&scope_id, false)?;
                match &info.result {
                    ScopeTypeResult::Func { sig, .. } => {
                        let hash = info.interface_hash();
                        Some((sig.clone(), dep, hash))
                    }
                    _ => None,
                }
            }
            ScopeId::File(_) => {
                if !self.active_scopes.contains(&scope_id) {
                    let file_info = self.demand_scope(&scope_id, false)?;
                    if let Some((ty, hash)) = self.resolve_file_binding(&ei, &file_info, decl) {
                        return Some((ty, dep, hash));
                    }
                }
                None
            }
        }
    }

    fn module_export(
        &mut self,
        fid: TypstFileId,
        name: &Interned<str>,
    ) -> Option<(Option<DeclExpr>, Ty, ScopeDep, u128)> {
        let ext_ei = self.expr_info(fid)?;
        let ext_expr = ext_ei.exports.get(name)?.clone();
        let target_decl = match &ext_expr {
            Expr::Decl(d) => Some(d.clone()),
            Expr::Ref(r) => match &r.root {
                Some(Expr::Decl(d)) => Some(d.clone()),
                _ => None,
            },
            _ => None,
        };

        let mod_dep = ScopeDep::ModuleExport {
            fid,
            name: name.clone(),
        };

        if let Some(target) = target_decl {
            if matches!(target.as_ref(), Decl::Module(_)) {
                let ty = Ty::Builtin(BuiltinTy::Module(target.clone()));
                let hash = fingerprint_ty(&ty);
                return Some((Some(target), ty, mod_dep, hash));
            }
            if let Some((scheme, dep, hash)) = self.scheme_of(&target) {
                return Some((Some(target), scheme.body.clone(), dep, hash));
            }
            if let Some((ty, dep, hash)) = self.binding_type_of(&target) {
                return Some((Some(target), ty, dep, hash));
            }
            return Some((Some(target), Ty::Any, mod_dep, 0));
        }

        // Non-declaration export expression (literal, dict, type, etc.).
        let file_sid = ScopeId::File(fid);
        if !self.active_scopes.contains(&file_sid) {
            let file_info = self.demand_scope(&file_sid, false)?;
            if let ScopeTypeResult::File { named_exports, .. } = &file_info.result
                && let Some(ty) = named_exports.get(name)
            {
                return Some((None, ty.clone(), mod_dep, fingerprint_ty(ty)));
            }
        }
        None
    }

    fn var_docs_of(&mut self, decl: &DeclExpr) -> Option<Arc<UntypedDefDocs>> {
        let fid = decl.file_id()?;
        let ei = self.expr_info(fid)?;
        let scope_id = ei.scope_index.decl_to_scope.get(decl)?.clone();
        if let Some(info) = self.local_scopes.get(&scope_id) {
            return info.var_docs.get(decl).cloned();
        }
        self.ctx
            .current_scope_type(&scope_id)
            .and_then(|c| c.info.var_docs.get(decl).cloned())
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

fn flatten_mapping(
    mapping: FxHashMap<typst::syntax::Span, FxHashSet<Ty>>,
) -> Box<[(typst::syntax::Span, Ty)]> {
    let mut flat = Vec::with_capacity(mapping.len());
    for (span, tys) in mapping {
        for ty in tys {
            flat.push((span, ty));
        }
    }
    flat.into_boxed_slice()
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

fn finalize_deps(recorded: FxHashMap<ScopeDep, u128>) -> Vec<(ScopeDep, u128)> {
    recorded.into_iter().collect()
}

/// Maximum same-file caller scopes inspected for a read-only LSP callsite
/// argument overlay.
const MAX_OVERLAY_CALLERS: usize = 8;

enum ParamSlot {
    Pos(usize),
    Named(Interned<str>),
}

/// Read-only LSP overlay for unannotated `FuncScope` parameters (such as
/// `#let draw-box(ctx) = { ctx. }` called via `get-ctx(ctx => draw-box(ctx))`).
///
/// Reads ONLY already-simplified `outgoing_calls` from same-file caller scopes
/// whose `ScopeBody::callees` contains the target function. Never mutates the
/// target `FuncScope`'s cached `ScopeTypeInfo`, `local_vars`, or `PolyScheme`.
pub(crate) fn apply_callsite_arg_overlay(
    ctx: &Arc<SharedContext>,
    ei: &ExprInfo,
    scope_id: &ScopeId,
    ty_chk: &TypeInfo,
    raw_ty: &Ty,
    simplified: Ty,
) -> Ty {
    if !needs_callsite_overlay(&simplified) {
        return simplified;
    }
    let ScopeId::Func(_) = scope_id else {
        return simplified;
    };
    let Some(scope_body) = ei.scope_index.scopes.get(scope_id) else {
        return simplified;
    };
    let (Some(func_decl), Some(func_expr)) = (&scope_body.decl, &scope_body.func) else {
        return simplified;
    };

    // Map each simple parameter of this FuncScope to its positional/named slot.
    let mut param_slots: FxHashMap<DeclExpr, ParamSlot> = FxHashMap::default();
    for (idx, pat) in func_expr.params.pos.iter().enumerate() {
        if let tinymist_analysis::syntax::Pattern::Simple(d) = pat.as_ref() {
            param_slots.insert(d.clone(), ParamSlot::Pos(idx));
        }
    }
    for (d, _) in &func_expr.params.named {
        param_slots.insert(d.clone(), ParamSlot::Named(d.name().clone()));
    }
    if param_slots.is_empty() {
        return simplified;
    }

    // Discover which unannotated parameters of this FuncScope flow into `raw_ty`.
    let mut referenced_params: FxHashSet<DeclExpr> = FxHashSet::default();
    collect_referenced_params(raw_ty, ty_chk, &param_slots, &mut referenced_params, 0);
    if referenced_params.is_empty() {
        return simplified;
    }

    // Collect read-only outgoing_calls from same-file caller scopes whose
    // precomputed `callees` list references `func_decl`.
    let mut caller_args: Vec<Interned<ArgsTy>> = Vec::new();
    let mut callers_checked = 0usize;
    for caller_body in ei.scope_index.scopes.values() {
        if callers_checked >= MAX_OVERLAY_CALLERS {
            break;
        }
        if &caller_body.scope_id == scope_id {
            continue;
        }
        if !caller_body.callees.contains(func_decl) {
            continue;
        }
        callers_checked += 1;
        if let Some(caller_info) = scope_type_check(ctx.clone(), &caller_body.scope_id, false)
            && let Some(calls) = caller_info.outgoing_calls.get(func_decl)
        {
            caller_args.extend(calls.iter().cloned());
        }
    }
    if caller_args.is_empty() {
        return simplified;
    }

    // Build param -> joined callsite argument type map.
    let mut replacements: FxHashMap<DeclExpr, Ty> = FxHashMap::default();
    for param_decl in referenced_params {
        let Some(slot) = param_slots.get(&param_decl) else {
            continue;
        };
        let mut arg_tys = Vec::new();
        for args in &caller_args {
            let arg_ty = match slot {
                ParamSlot::Pos(idx) => args.pos(*idx),
                ParamSlot::Named(name) => args.named(name),
            };
            if let Some(ty) = arg_ty
                && !matches!(
                    ty,
                    Ty::Any | Ty::Builtin(BuiltinTy::Undef | BuiltinTy::Never)
                )
            {
                arg_tys.push(ty.clone());
            }
        }
        if !arg_tys.is_empty() {
            replacements.insert(param_decl, Ty::from_types(arg_tys.into_iter()));
        }
    }
    if replacements.is_empty() {
        return simplified;
    }

    // Substitute overlay types into `raw_ty` (resolving local aliases like
    // `let c = ctx` and field selections like `ctx.marks`) and simplify read-only.
    let patched = substitute_overlay_ty(raw_ty, ty_chk, &replacements, 0);
    let overlay_simplified = ty_chk.simplify(patched, false);
    if matches!(overlay_simplified, Ty::Any) {
        simplified
    } else if matches!(simplified, Ty::Any) || is_unresolved_select(&simplified) {
        overlay_simplified
    } else {
        Ty::from_types([simplified, overlay_simplified].into_iter())
    }
}

fn needs_callsite_overlay(ty: &Ty) -> bool {
    matches!(ty, Ty::Any) || is_unresolved_select(ty)
}

fn is_unresolved_select(ty: &Ty) -> bool {
    match ty {
        Ty::Select(_) => true,
        Ty::Union(items) => items.iter().all(|t| matches!(t, Ty::Any | Ty::Select(_))),
        _ => false,
    }
}

fn has_concrete_lower_bound(ty_chk: &TypeInfo, decl: &DeclExpr) -> bool {
    let Some(bounds) = ty_chk.vars.get(decl) else {
        return false;
    };
    let b = bounds.bounds.bounds().read();
    b.lbs.iter().any(|lb| {
        !matches!(
            lb,
            Ty::Any | Ty::Var(_) | Ty::Builtin(BuiltinTy::Undef | BuiltinTy::Never)
        )
    })
}

fn collect_referenced_params(
    ty: &Ty,
    ty_chk: &TypeInfo,
    param_slots: &FxHashMap<DeclExpr, ParamSlot>,
    out: &mut FxHashSet<DeclExpr>,
    depth: usize,
) {
    if depth >= 6 {
        return;
    }
    match ty {
        Ty::Var(v) => {
            if param_slots.contains_key(&v.def) {
                if !has_concrete_lower_bound(ty_chk, &v.def) {
                    out.insert(v.def.clone());
                }
            } else if let Some(bounds) = ty_chk.vars.get(&v.def) {
                let lbs: Vec<Ty> = bounds.bounds.bounds().read().lbs.iter().cloned().collect();
                for lb in lbs {
                    collect_referenced_params(&lb, ty_chk, param_slots, out, depth + 1);
                }
            }
        }
        Ty::Select(sel) => {
            collect_referenced_params(&sel.ty, ty_chk, param_slots, out, depth + 1);
        }
        Ty::Union(items) | Ty::Inter(items) => {
            for item in items.iter() {
                collect_referenced_params(item, ty_chk, param_slots, out, depth + 1);
            }
        }
        Ty::Let(b) => {
            for lb in &b.lbs {
                collect_referenced_params(lb, ty_chk, param_slots, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn substitute_overlay_ty(
    ty: &Ty,
    ty_chk: &TypeInfo,
    replacements: &FxHashMap<DeclExpr, Ty>,
    depth: usize,
) -> Ty {
    if depth >= 6 {
        return ty.clone();
    }
    match ty {
        Ty::Var(v) => {
            if let Some(rep) = replacements.get(&v.def) {
                return rep.clone();
            }
            if let Some(bounds) = ty_chk.vars.get(&v.def) {
                let lbs: Vec<Ty> = bounds.bounds.bounds().read().lbs.iter().cloned().collect();
                let mut mapped = Vec::new();
                for lb in lbs {
                    let sub = substitute_overlay_ty(&lb, ty_chk, replacements, depth + 1);
                    if sub != lb {
                        mapped.push(sub);
                    }
                }
                if !mapped.is_empty() {
                    return Ty::from_types(mapped.into_iter());
                }
            }
            ty.clone()
        }
        Ty::Select(sel) => {
            let base = substitute_overlay_ty(&sel.ty, ty_chk, replacements, depth + 1);
            Ty::Select(tinymist_analysis::ty::SelectTy::new(
                base.into(),
                sel.select.clone(),
            ))
        }
        Ty::Union(items) => Ty::from_types(
            items
                .iter()
                .map(|t| substitute_overlay_ty(t, ty_chk, replacements, depth + 1)),
        ),
        _ => ty.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tinymist_project::WorldComputeGraph;
    use tinymist_world::ShadowApi;
    use typst::foundations::Bytes;
    use typst::syntax::Source;
    use typst_shim::syntax::LinkedNodeExt;

    use crate::analysis::Analysis;

    fn scope_misses_for(analysis: &Analysis, src: &Source) -> u64 {
        let key = format!("{:?}", src.id()).replace('\\', "/");
        analysis
            .report_query_stats_json()
            .into_iter()
            .find(|e| e.query == "scope_type_check" && e.file.as_deref() == Some(key.as_str()))
            .map(|e| e.missing)
            .unwrap_or(0)
    }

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
                    "expected out1 to resolve to 2 via sequential prefix export, got: {out1_desc}"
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
                // other scopes must NOT pollute `id`'s parameter `x`.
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

    #[test]
    fn intra_file_edit_isolates_sibling_func_scopes() {
        let rev1 = r#"
#let fn_a(x) = (a: x + 1)
#let fn_b(y) = (b: y * 2)
#let fn_c(z) = (c: z - 3)
"#;
        let rev2 = r#"
#let fn_a(x) = (a: x + 1)
#let fn_b(y) = {
  // added lines shifting fn_c spans
  let tmp = y * 3
  (b: tmp, extra: true)
}
#let fn_c(z) = (c: z - 3)
"#;

        crate::tests::run_with_sources(rev1, |verse, path| {
            let analysis = Arc::new(Analysis::default());

            // Revision 1: cold check all scopes (FileScope + 3 FuncScopes = 4 misses).
            let misses_after_rev1 = {
                let g1 = WorldComputeGraph::from_world(verse.snapshot());
                let ctx1 = analysis.enter_(g1, analysis.lock_revision(None));
                let src1 = ctx1.source_by_path(&path).unwrap();
                let _ = ctx1.shared_().type_check(&src1);
                scope_misses_for(&analysis, &src1)
            };
            assert_eq!(
                misses_after_rev1, 4,
                "expected 4 initial scope misses (File + fn_a + fn_b + fn_c)"
            );

            // Edit ONLY fn_b (shifting fn_c's byte offsets & spans) and advance revision.
            verse
                .map_shadow(&path, Bytes::from_string(rev2.to_owned()))
                .unwrap();
            verse.increment_revision(|_| {});

            // Revision 2: ONLY fn_b should recompute; FileScope, fn_a, and fn_c
            // must all hit early-cutoff (delta misses == 1).
            let misses_after_rev2 = {
                let g2 = WorldComputeGraph::from_world(verse.snapshot());
                let ctx2 = analysis.enter_(g2, analysis.lock_revision(None));
                let src2 = ctx2.source_by_path(&path).unwrap();
                let _ = ctx2.shared_().type_check(&src2);
                scope_misses_for(&analysis, &src2)
            };
            assert_eq!(
                misses_after_rev2 - misses_after_rev1,
                1,
                "editing fn_b must recompute ONLY fn_b (0 misses for FileScope, fn_a, fn_c), got delta={}",
                misses_after_rev2 - misses_after_rev1
            );
        });
    }

    #[test]
    fn static_show_where_layout_measure_query_and_dict_insert_infer_types() {
        let src = r#"
#show heading.where(level: 1): it => {
  let b = it.body
  b
}
#let lay() = layout(size => {
  let w = size.width
  w
})
#let meas() = measure([hi]).width
#let qh() = query(heading)
#let build() = {
  let d = (a: 1)
  d.insert("b", "ok")
  d
}
"#;
        crate::tests::run_with_sources(src, |verse, path| {
            let analysis = Arc::new(Analysis::default());
            let g = WorldComputeGraph::from_world(verse.snapshot());
            let ctx = analysis.enter_(g, analysis.lock_revision(None));
            let s = ctx.source_by_path(&path).unwrap();
            let info = ctx.shared_().type_check(&s);

            let find_ty = |name: &str| {
                let v = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == name)
                    .unwrap_or_else(|| panic!("missing var {name}"));
                format!("{:?}", info.simplify(v.as_type(), true))
            };
            let meas = find_ty("meas");
            assert!(
                meas.contains("length"),
                "expected length from measure().width, got {meas}"
            );
            let qh = find_ty("qh");
            assert!(
                qh.contains("Array<") && qh.contains("heading"),
                "expected Array<heading> from query(heading), got {qh}"
            );
            let build = find_ty("build");
            assert!(
                build.contains("\"a\"") && build.contains("\"b\""),
                "expected dict keys a and b, got {build}"
            );
            let w = find_ty("w");
            assert!(
                w.contains("length"),
                "expected length from layout(size => size.width), got {w}"
            );
            let it = find_ty("it");
            assert!(
                it.contains("heading"),
                "expected heading content in show heading.where(...), got {it}"
            );
        });
    }

    #[test]
    fn mutually_recursive_cycle_hits_early_cutoff_across_revisions() {
        let sources = r#"
// path: cycle.typ
#let f(n) = if n <= 0 { 1 } else { g(n - 1) }
#let g(n) = if n <= 0 { "done" } else { f(n - 1) }
-----
// path: main.typ
#import "cycle.typ": f
#let caller() = f(3)
"#;
        let main_v2 = r#"
#import "cycle.typ": f
#let caller() = {
  let _ = 1 + 1
  f(3)
}
"#;

        crate::tests::run_with_sources(sources, |verse, path| {
            let cycle_path = path.parent().unwrap().join("cycle.typ");
            let analysis = Arc::new(Analysis::default());

            let cycle_misses_1 = {
                let g1 = WorldComputeGraph::from_world(verse.snapshot());
                let ctx1 = analysis.enter_(g1, analysis.lock_revision(None));
                let main_src = ctx1.source_by_path(&path).unwrap();
                let cycle_src = ctx1.source_by_path(&cycle_path).unwrap();
                let _ = ctx1.shared_().type_check(&main_src);
                scope_misses_for(&analysis, &cycle_src)
            };
            assert!(cycle_misses_1 >= 1, "cold revision must check cycle.typ");

            verse
                .map_shadow(&path, Bytes::from_string(main_v2.to_owned()))
                .unwrap();
            verse.increment_revision(|_| {});

            let cycle_misses_2 = {
                let g2 = WorldComputeGraph::from_world(verse.snapshot());
                let ctx2 = analysis.enter_(g2, analysis.lock_revision(None));
                let main_src = ctx2.source_by_path(&path).unwrap();
                let cycle_src = ctx2.source_by_path(&cycle_path).unwrap();
                let _ = ctx2.shared_().type_check(&main_src);
                scope_misses_for(&analysis, &cycle_src)
            };
            assert_eq!(
                cycle_misses_2, cycle_misses_1,
                "unchanged mutually-recursive cycle.typ must hit early-cutoff with 0 new misses (r1={cycle_misses_1}, r2={cycle_misses_2})"
            );
        });
    }

    #[test]
    fn cross_file_early_cutoff_stops_at_unchanged_poly_scheme() {
        let sources = r#"
// path: helper.typ
#let helper(x) = {
  let tmp = x + 1
  x
}
-----
// path: main.typ
#import "helper.typ": helper

#let use_helper() = helper(42)
#let out = use_helper()
"#;
        let helper_v2 = r#"
// inserted comment shifting every span in helper.typ
#let helper(x) = {
  let tmp = x + 999
  let extra = tmp * 2
  x
}
"#;

        crate::tests::run_with_sources(sources, |verse, path| {
            let helper_path = path.parent().unwrap().join("helper.typ");
            let analysis = Arc::new(Analysis::default());

            // Revision 1: cold check main.typ (demands helper.typ::helper).
            let (main_misses_1, helper_misses_1) = {
                let g1 = WorldComputeGraph::from_world(verse.snapshot());
                let ctx1 = analysis.enter_(g1, analysis.lock_revision(None));
                let main_src = ctx1.source_by_path(&path).unwrap();
                let helper_src = ctx1.source_by_path(&helper_path).unwrap();
                let info = ctx1.shared_().type_check(&main_src);
                let out = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "out")
                    .expect("out must exist");
                assert!(format!("{:?}", info.simplify(out.as_type(), false)).contains("42"));
                (
                    scope_misses_for(&analysis, &main_src),
                    scope_misses_for(&analysis, &helper_src),
                )
            };
            assert!(main_misses_1 >= 2);
            assert!(helper_misses_1 >= 1);

            // Edit helper.typ body without changing helper's PolyScheme (`forall x. (x) => x`).
            verse
                .map_shadow(&helper_path, Bytes::from_string(helper_v2.to_owned()))
                .unwrap();
            verse.increment_revision(|_| {});

            // Revision 2: helper::helper re-checks, produces identical scheme_hash,
            // and main.typ hits 100% early-cutoff (0 new scope misses in main.typ!).
            let (main_misses_2, helper_misses_2) = {
                let g2 = WorldComputeGraph::from_world(verse.snapshot());
                let ctx2 = analysis.enter_(g2, analysis.lock_revision(None));
                let main_src = ctx2.source_by_path(&path).unwrap();
                let helper_src = ctx2.source_by_path(&helper_path).unwrap();
                let _ = ctx2.shared_().type_check(&main_src);
                (
                    scope_misses_for(&analysis, &main_src),
                    scope_misses_for(&analysis, &helper_src),
                )
            };
            assert_eq!(
                helper_misses_2 - helper_misses_1,
                1,
                "edited helper::helper should recompute once"
            );
            assert_eq!(
                main_misses_2 - main_misses_1,
                0,
                "main.typ must have 0 scope recomputations via cross-file early-cutoff!"
            );
        });
    }

    #[test]
    fn helper_fn_callsite_arg_overlay_is_readonly_and_completes_ctx() {
        let sources = r#"
// path: cetz_mini.typ
/// - body (array): Elements.
#let canvas(body) = {
  let ctx = (
    version: "0.5.2",
    length: 1cm,
    marks: (marks: (:), mnemonics: (:)),
  )
  for el in body {
    el(ctx)
  }
  []
}
#let get-ctx(cb) = (ctx => cb(ctx),)
-----
// path: main.typ
#import "cetz_mini.typ": canvas, get-ctx

#let draw-box(ctx) = {
  let c = ctx
  let v = ctx.version
  let m = c.marks
}

#let my-diagram() = canvas({
  get-ctx(ctx => draw-box(ctx))
})
"#;

        crate::tests::run_with_sources(sources, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let shared = ctx.shared_();

                // 1. Verify `draw-box` itself stays strictly read-only (no ctx pollution).
                let full = shared.type_check(&src);
                let draw_box_ctx = full
                    .vars
                    .values()
                    .find(|v| {
                        v.name().as_ref() == "ctx" && src.text()[..].contains("draw-box(ctx)")
                    })
                    .expect("ctx var must exist");
                // Find the specific `ctx` inside `draw-box` by span offset.
                let draw_box_off = src.text().find("draw-box(ctx)").unwrap();
                let param_ctx = full
                    .vars
                    .values()
                    .find(|v| {
                        v.name().as_ref() == "ctx"
                            && src.find(v.var.def.span()).is_some_and(|n| {
                                n.offset() >= draw_box_off && n.offset() < draw_box_off + 20
                            })
                    })
                    .expect("draw-box param ctx must exist");
                let lbs_desc = format!("{:?}", param_ctx.bounds.bounds().read().lbs);
                assert!(
                    !lbs_desc.contains("version"),
                    "FuncScope(draw-box) must remain strictly read-only, got lbs: {lbs_desc}"
                );
                let _ = draw_box_ctx;

                // 2. Verify read-only LSP overlay resolves `ctx` inside `draw-box` to all ctx fields!
                let root = typst::syntax::LinkedNode::new(src.root());
                let ctx_use_off = src.text().find("ctx.version").unwrap();
                let ctx_node = root.leaf_at_compat(ctx_use_off + 1).unwrap();
                let ctx_ty = shared
                    .post_type_of_node(ctx_node)
                    .expect("overlay must resolve ctx inside draw-box");
                let ctx_desc = format!("{ctx_ty:?}");
                assert!(
                    ctx_desc.contains("version")
                        && ctx_desc.contains("length")
                        && ctx_desc.contains("marks"),
                    "expected callsite overlay to provide ctx fields inside draw-box, got: {ctx_desc}"
                );

                // 3. Verify read-only LSP overlay also resolves `c.marks` via local alias `let c = ctx`!
                let marks_off = src.text().find("c.marks").unwrap() + 2;
                let marks_node = root
                    .leaf_at_compat(marks_off)
                    .unwrap()
                    .parent()
                    .unwrap()
                    .clone();
                let marks_ty = shared
                    .post_type_of_node(marks_node)
                    .expect("overlay must resolve c.marks inside draw-box");
                let marks_desc = format!("{marks_ty:?}");
                assert!(
                    marks_desc.contains("mnemonics"),
                    "expected callsite overlay to resolve c.marks.mnemonics, got: {marks_desc}"
                );
            });
        });
    }
}
