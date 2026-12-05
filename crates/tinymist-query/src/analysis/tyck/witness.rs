//! Layer 2 Post-`TypeInfo` Concrete Witness Network ("标记推导").
//!
//! Strictly decoupled from Layer 1 symbolic type checking:
//! - Never mutates any `ScopeTypeInfo`, `TypeVarBounds`, or `PolyScheme`.
//! - Lazily simplifies caller `outgoing_calls` on demand while preserving
//!   caller parameter references for multi-hop symbolic forwarding
//!   (`h(a) -> g(a)` and `h(cfg) -> g(cfg.theme)`).
//! - Maintains an incrementally delta-updated reverse call index
//!   (`ReverseCallIndex`) and a callee witness cache (`CalleeWitnessCache`)
//!   keyed by span-free `ScopeId` / `CalleeKey`, so editing a callee's body
//!   hits in O(1) without traversing callers.
//! - Squeezes observed concrete witnesses (lower bounds) against Layer 1
//!   upper bounds (`UB`) and control-flow predicates (`flow_env` / `Ty::Inter`)
//!   via `normalize_boolean` so closed enum UBs are never polluted and
//!   impossible arms (e.g. `none` under `if x != none`) are filtered out.

use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};
use tinymist_analysis::syntax::{Decl, DeclExpr, ExprInfo, Pattern, ScopeBody, ScopeId};
use tinymist_analysis::ty::{
    ArgsTy, BuiltinTy, CalleeKey, RecordExtTy, RecordTy, ScopeTypeInfo, SelectTy, Ty, TypeInfo,
    TypeInterface, normalize_boolean,
};
use tinymist_std::hash::FxDashMap;
use tinymist_world::vfs::WorkspaceResolver;
use tinymist_world::{EntryReader, ShadowApi};
use typst::World;
use typst::foundations::{Dict, Type};
use typst::syntax::{FileId as TypstFileId, LinkedNode, RootedPath, SyntaxKind, VirtualPath, VirtualRoot, ast::{self, AstNode}};
use typst_shim::syntax::VirtualPathExt;

use super::scope::{scope_type_check, scope_type_check_cached};
use crate::analysis::prelude::*;
use crate::analysis::{PathKind, SharedContext};
use crate::syntax::scan_workspace_files;

/// Maximum distinct caller scopes inspected for a single callee witness query.
const MAX_WITNESS_CALLERS: usize = 6;

/// Maximum multi-hop forwarding depth (`f0 -> f1 -> ... -> f4`).
const MAX_WITNESS_HOPS: usize = 4;

/// Maximum memoized `(ScopeId, ParamSlotKey)` nodes explored per query.
const MAX_WITNESS_NODES: usize = 16;

/// Maximum workspace files scanned syntactically as a cold-start fallback.
const MAX_WORKSPACE_SCAN_FILES: usize = 64;

/// Span-free parameter slot identity within a `FuncScope`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum ParamSlotKey {
    Pos(usize),
    Named(Interned<str>),
}

/// Incrementally delta-updated reverse call index (`callee -> caller scopes`).
///
/// Updated in O(deg) whenever Layer 1 publishes a `ScopeTypeInfo`. Never stores
/// heavy `ArgsTy` payloads — those remain inside the revision-managed
/// `ScopeTypeInfo` cache.
#[derive(Default)]
pub(crate) struct ReverseCallIndex {
    scope_callees: FxHashMap<ScopeId, Box<[CalleeKey]>>,
    incoming: FxHashMap<CalleeKey, FxHashSet<ScopeId>>,
}

impl ReverseCallIndex {
    /// Applies an O(deg) incremental delta update for `caller`'s outgoing callees.
    pub(crate) fn update_scope(
        &mut self,
        caller: &ScopeId,
        callees: impl IntoIterator<Item = CalleeKey>,
    ) {
        let mut next: Vec<CalleeKey> = callees.into_iter().collect();
        next.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| fid_sort_key(a.fid).cmp(&fid_sort_key(b.fid))));
        next.dedup();
        let next_box = next.into_boxed_slice();

        if let Some(prev) = self.scope_callees.get(caller)
            && *prev == next_box
        {
            return;
        }

        if let Some(prev) = self.scope_callees.remove(caller) {
            for old_key in prev.iter() {
                if let Some(set) = self.incoming.get_mut(old_key) {
                    set.remove(caller);
                    if set.is_empty() {
                        self.incoming.remove(old_key);
                    }
                }
            }
        }

        if !next_box.is_empty() {
            for key in next_box.iter() {
                self.incoming
                    .entry(key.clone())
                    .or_default()
                    .insert(caller.clone());
            }
            self.scope_callees.insert(caller.clone(), next_box);
        }
    }

    /// Returns all currently indexed caller scopes for `callee`.
    pub(crate) fn callers_of(&self, callee: &CalleeKey) -> Vec<ScopeId> {
        let Some(set) = self.incoming.get(callee) else {
            return Vec::new();
        };
        let mut out: Vec<ScopeId> = set.iter().cloned().collect();
        out.sort_by(|a, b| scope_sort_key(a).cmp(&scope_sort_key(b)));
        out
    }

    /// Clears all indexed call edges.
    pub(crate) fn clear(&mut self) {
        self.scope_callees.clear();
        self.incoming.clear();
    }
}

fn fid_sort_key(fid: Option<TypstFileId>) -> Option<String> {
    fid.map(|f| format!("{:?}:{}", f.root(), f.vpath().get_without_slash()))
}

fn scope_sort_key(scope: &ScopeId) -> (String, u8, Option<Interned<str>>, u32) {
    match scope {
        ScopeId::File(fid) => (fid_sort_key(Some(*fid)).unwrap_or_default(), 0, None, 0),
        ScopeId::Func(f) => (
            fid_sort_key(Some(f.fid)).unwrap_or_default(),
            1,
            Some(f.name.clone()),
            f.ordinal,
        ),
    }
}

/// Cached Layer 2 parameter witnesses for a single `FuncScope`, validated
/// strictly against caller fingerprints (NOT the callee's own body!).
#[derive(Clone)]
struct CachedCalleeWitnesses {
    /// `(caller_scope_id, caller_body_fingerprint)` pairs observed during computation.
    caller_deps: Arc<[(ScopeId, u128)]>,
    /// Number of indexed callers in `ReverseCallIndex` for this callee at build time.
    indexed_caller_count: usize,
    /// Observed concrete witness per parameter slot (pre-UB-squeezing).
    param_witnesses: Arc<FxHashMap<ParamSlotKey, Ty>>,
    /// Whether `typing_from_template_documents` was enabled when built.
    from_templates: bool,
    /// Analysis revision when computed (used only when `caller_deps` was empty).
    revision: usize,
}

/// Concurrent cache of Layer 2 concrete parameter witnesses keyed by callee `ScopeId`.
///
/// Editing a callee's body does NOT change any caller's `body_fingerprint`, so
/// Layer 2 hits in O(1) while typing inside a function.
#[derive(Default)]
pub(crate) struct CalleeWitnessCache {
    entries: FxDashMap<ScopeId, CachedCalleeWitnesses>,
}

impl CalleeWitnessCache {
    /// Clears all cached callee witnesses.
    pub(crate) fn clear(&self) {
        self.entries.clear();
    }

    fn get_valid(
        &self,
        ctx: &Arc<SharedContext>,
        scope_id: &ScopeId,
        callee_key: &CalleeKey,
        from_templates: bool,
    ) -> Option<Arc<FxHashMap<ParamSlotKey, Ty>>> {
        let entry = self.entries.get(scope_id)?.clone();
        if entry.from_templates != from_templates {
            return None;
        }
        let current_indexed = ctx.analysis.caches.reverse_calls.lock().callers_of(callee_key).len();
        if current_indexed != entry.indexed_caller_count {
            return None;
        }
        if entry.caller_deps.is_empty() {
            // Re-probe on new revision in case a newly opened/edited caller now calls us.
            if entry.revision != ctx.revision() {
                return None;
            }
            return Some(entry.param_witnesses.clone());
        }
        for (caller_scope, expected_fp) in entry.caller_deps.iter() {
            let caller_fid = caller_scope.file_id();
            let caller_ei = ctx.expr_stage_by_id(caller_fid)?;
            let current_fp =
                caller_ei
                    .scope_index
                    .scope_fingerprint(caller_fid, caller_scope, &caller_ei.docstrings);
            if current_fp != *expected_fp {
                return None;
            }
        }
        Some(entry.param_witnesses.clone())
    }

    fn insert(&self, scope_id: ScopeId, entry: CachedCalleeWitnesses) {
        self.entries.insert(scope_id, entry);
    }
}

/// Read-only Layer 2 Concrete Witness overlay for LSP completion/hover inside a
/// `FuncScope`.
///
/// Resolves multi-hop concrete callsite witnesses (same-file, cross-file,
/// `#show: template.with(...)`, and optional `typingFromTemplateDocuments`),
/// then squeezes them through Layer 1 `UB` and `flow_env` (`Ty::Inter`).
pub(crate) fn apply_concrete_witness_overlay(
    ctx: &Arc<SharedContext>,
    ei: &ExprInfo,
    scope_id: &ScopeId,
    ty_chk: &TypeInfo,
    node: &LinkedNode,
    raw_ty: &Ty,
    simplified: Ty,
) -> Ty {
    let flow_preds = collect_enclosing_flow_predicates(node);
    let has_flow_narrow = !flow_preds.is_empty();
    if !needs_witness_overlay(&simplified)
        && !raw_ty_needs_witness_overlay(raw_ty, &simplified)
        && !(has_flow_narrow
            && matches!(
                simplified,
                Ty::Builtin(BuiltinTy::None | BuiltinTy::Never | BuiltinTy::Undef)
            ))
    {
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

    let param_slots = extract_param_slots(func_expr);
    if param_slots.is_empty() {
        return simplified;
    }

    // Discover which unannotated parameters of this FuncScope flow into `raw_ty`.
    let mut referenced_params: FxHashSet<DeclExpr> = FxHashSet::default();
    collect_referenced_params(raw_ty, ty_chk, &param_slots, &mut referenced_params, 0);
    if referenced_params.is_empty() {
        return simplified;
    }

    let param_witnesses = get_or_compute_callee_witnesses(ctx, ei, scope_id, func_decl);
    if param_witnesses.is_empty() {
        return simplified;
    }

    // Build squeezed param -> witness replacement map (LB & UB).
    let mut replacements: FxHashMap<DeclExpr, Ty> = FxHashMap::default();
    for param_decl in referenced_params {
        let Some(slot) = param_slots.get(&param_decl) else {
            continue;
        };
        let Some(raw_witness) = param_witnesses.get(slot) else {
            continue;
        };
        if let Some(mut squeezed) = squeeze_param_witness(ty_chk, &param_decl, raw_witness) {
            if let Some(pred) = flow_preds.get(param_decl.name().as_ref()) {
                let narrowed = normalize_boolean(&Ty::from_inter([squeezed.clone(), pred.clone()].into_iter()));
                if !matches!(narrowed, Ty::Builtin(BuiltinTy::Never) | Ty::Any) {
                    squeezed = narrowed;
                }
            }
            replacements.insert(param_decl, squeezed);
        }
    }
    if replacements.is_empty() {
        return simplified;
    }

    // Substitute squeezed witnesses into `raw_ty` (preserving `Ty::Inter` flow
    // narrowing predicates, aliases `let c = ctx`, and selections `ctx.marks`),
    // normalize boolean intersections, and simplify read-only.
    let patched = substitute_overlay_ty(raw_ty, ty_chk, &replacements, 0);
    let normalized = normalize_overlay_intersections(patched);
    let overlay_simplified = ty_chk.simplify(normalized, false);
    let overlay_simplified = normalize_overlay_intersections(overlay_simplified);

    if matches!(
        overlay_simplified,
        Ty::Any | Ty::Builtin(BuiltinTy::Never | BuiltinTy::Undef)
    ) {
        simplified
    } else if matches!(simplified, Ty::Any)
        || is_unresolved_select(&simplified)
        || is_bare_dict_ty(&simplified)
        || is_open_narrowed_ty(&simplified)
        || raw_ty_needs_witness_overlay(raw_ty, &simplified)
        || (has_flow_narrow
            && matches!(
                simplified,
                Ty::Builtin(BuiltinTy::None | BuiltinTy::Never | BuiltinTy::Undef)
            ))
    {
        overlay_simplified
    } else {
        Ty::from_types([simplified, overlay_simplified].into_iter())
    }
}

/// Returns the Layer 2 observed concrete witness type for a function parameter
/// declaration (for Hover / Docs reference display), strictly read-only and
/// returning `None` if the parameter already has a closed Layer 1 type or no
/// concrete witness was observed.
pub(crate) fn observed_witness_for_param(
    ctx: &Arc<SharedContext>,
    source: &crate::Source,
    decl: &DeclExpr,
) -> Option<Ty> {
    if !matches!(decl.as_ref(), Decl::Var(..)) {
        return None;
    }
    let ei = ctx.expr_stage(source);
    let scope_id = ei.scope_index.scope_at_span(source, decl.span());
    let ScopeId::Func(_) = &scope_id else {
        return None;
    };
    let scope_body = ei.scope_index.scopes.get(&scope_id)?;
    let (Some(func_decl), Some(func_expr)) = (&scope_body.decl, &scope_body.func) else {
        return None;
    };
    let param_slots = extract_param_slots(func_expr);
    let slot = param_slots.get(decl)?;

    let cached = scope_type_check_cached(ctx.clone(), &scope_id, false)?;
    let ty_chk = cached.single_type_info(&ei);
    if has_concrete_lower_bound(&ty_chk, decl) {
        return None;
    }
    if has_closed_enum_ub(&ty_chk, decl) {
        return None;
    }

    let witnesses = get_or_compute_callee_witnesses(ctx, &ei, &scope_id, func_decl);
    let raw_witness = witnesses.get(slot)?;
    let squeezed = squeeze_param_witness(&ty_chk, decl, raw_witness)?;
    if matches!(
        squeezed,
        Ty::Any | Ty::Builtin(BuiltinTy::Never | BuiltinTy::Undef)
    ) {
        return None;
    }
    Some(squeezed)
}

fn get_or_compute_callee_witnesses(
    ctx: &Arc<SharedContext>,
    ei: &ExprInfo,
    scope_id: &ScopeId,
    func_decl: &DeclExpr,
) -> Arc<FxHashMap<ParamSlotKey, Ty>> {
    let callee_key = CalleeKey::from_decl(func_decl);
    let from_templates = ctx.analysis.typing_from_template_documents;

    if let Some(hit) = ctx
        .analysis
        .caches.callee_witnesses
        .get_valid(ctx, scope_id, &callee_key, from_templates)
    {
        return hit;
    }

    let mut walker = WitnessWalker {
        ctx: ctx.clone(),
        from_templates,
        memo: FxHashMap::default(),
        visiting: FxHashSet::default(),
        caller_deps: FxHashMap::default(),
        nodes_visited: 0,
    };

    let param_slots: Vec<ParamSlotKey> = ei
        .scope_index
        .scopes
        .get(scope_id)
        .and_then(|b| b.func.as_ref())
        .map(|f| extract_param_slots(f).into_values().collect())
        .unwrap_or_default();

    let mut result_map: FxHashMap<ParamSlotKey, Ty> = FxHashMap::default();
    if !param_slots.is_empty() {
        let resolved = walker.resolve_scope_params(ei, scope_id, func_decl, &param_slots, 0);
        for (slot, ty) in resolved {
            if !is_trivial_witness(&ty) {
                result_map.insert(slot, ty);
            }
        }
    }

    let indexed_caller_count = ctx.analysis.caches.reverse_calls.lock().callers_of(&callee_key).len();
    let caller_deps: Arc<[(ScopeId, u128)]> = walker.caller_deps.into_iter().collect::<Vec<_>>().into();
    let param_witnesses = Arc::new(result_map);

    ctx.analysis.caches.callee_witnesses.insert(
        scope_id.clone(),
        CachedCalleeWitnesses {
            caller_deps,
            indexed_caller_count,
            param_witnesses: param_witnesses.clone(),
            from_templates,
            revision: ctx.revision(),
        },
    );

    param_witnesses
}

struct WitnessWalker {
    ctx: Arc<SharedContext>,
    from_templates: bool,
    memo: FxHashMap<(ScopeId, ParamSlotKey), Ty>,
    visiting: FxHashSet<(ScopeId, ParamSlotKey)>,
    caller_deps: FxHashMap<ScopeId, u128>,
    nodes_visited: usize,
}

impl WitnessWalker {
    /// Resolves concrete witnesses for a set of parameter slots of `callee_scope`
    /// using bounded multi-hop caller traversal and node memoization.
    fn resolve_scope_params(
        &mut self,
        callee_ei: &ExprInfo,
        callee_scope: &ScopeId,
        callee_decl: &DeclExpr,
        slots: &[ParamSlotKey],
        hop: usize,
    ) -> FxHashMap<ParamSlotKey, Ty> {
        let mut out: FxHashMap<ParamSlotKey, Ty> = FxHashMap::default();
        if hop >= MAX_WITNESS_HOPS || self.nodes_visited >= MAX_WITNESS_NODES {
            return out;
        }

        // Split requested slots into already-memoized vs pending.
        let mut pending: Vec<ParamSlotKey> = Vec::new();
        for slot in slots {
            let key = (callee_scope.clone(), slot.clone());
            if let Some(cached) = self.memo.get(&key) {
                if !is_trivial_witness(cached) {
                    out.insert(slot.clone(), cached.clone());
                }
            } else if !self.visiting.contains(&key) {
                pending.push(slot.clone());
            }
        }
        if pending.is_empty() {
            return out;
        }

        for slot in &pending {
            self.visiting.insert((callee_scope.clone(), slot.clone()));
            self.nodes_visited += 1;
        }

        let callee_key = CalleeKey::from_decl(callee_decl);
        let candidates = self.discover_candidate_callers(callee_ei, callee_scope, callee_decl, &callee_key);

        let mut slot_arms: FxHashMap<ParamSlotKey, Vec<Ty>> = FxHashMap::default();
        let mut callers_used = 0usize;

        for (caller_scope, caller_ei) in candidates {
            if callers_used >= MAX_WITNESS_CALLERS {
                break;
            }
            if &caller_scope == callee_scope {
                continue;
            }

            let Some(caller_info) = scope_type_check(self.ctx.clone(), &caller_scope, false) else {
                continue;
            };
            let calls = simplified_outgoing_calls_for(&caller_ei, &caller_info, &callee_key);
            if calls.is_empty() {
                continue;
            }

            callers_used += 1;
            self.caller_deps
                .entry(caller_scope.clone())
                .or_insert(caller_info.body_fingerprint);

            let caller_param_slots = caller_ei
                .scope_index
                .scopes
                .get(&caller_scope)
                .and_then(|b| b.func.as_ref())
                .map(|f| extract_param_slots(f))
                .unwrap_or_default();
            let caller_decl = caller_ei
                .scope_index
                .scopes
                .get(&caller_scope)
                .and_then(|b| b.decl.clone());

            for args in &calls {
                for slot in &pending {
                    let arg_ty = match slot {
                        ParamSlotKey::Pos(idx) => args.pos(*idx),
                        ParamSlotKey::Named(name) => args.named(name),
                    };
                    let Some(arg_ty) = arg_ty else {
                        continue;
                    };
                    if is_trivial_witness(arg_ty) {
                        continue;
                    }

                    let concrete = self.resolve_arg_across_hops(
                        arg_ty,
                        &caller_ei,
                        &caller_scope,
                        caller_decl.as_ref(),
                        &caller_param_slots,
                        hop,
                    );
                    if let Some(ty) = concrete
                        && !is_trivial_witness(&ty)
                    {
                        slot_arms.entry(slot.clone()).or_default().push(ty);
                    }
                }
            }

            // Early stop once every pending slot has a rich concrete Dict witness.
            if pending
                .iter()
                .all(|s| slot_arms.get(s).is_some_and(|arms| arms.iter().any(is_rich_concrete_ty)))
            {
                break;
            }
        }

        for slot in pending {
            let key = (callee_scope.clone(), slot.clone());
            self.visiting.remove(&key);
            let joined = slot_arms
                .remove(&slot)
                .map(|v| {
                    let mut deduped: Vec<Ty> = Vec::with_capacity(v.len());
                    for ty in v {
                        if !deduped.contains(&ty) {
                            deduped.push(ty);
                        }
                    }
                    deduped
                })
                .filter(|v| !v.is_empty())
                .map(|v| Ty::from_types(v.into_iter()))
                .unwrap_or(Ty::Any);
            self.memo.insert(key, joined.clone());
            if !is_trivial_witness(&joined) {
                out.insert(slot, joined);
            }
        }

        out
    }

    /// Resolves an outgoing argument expression from `caller_scope`.
    /// If `arg_ty` references any of `caller_scope`'s own parameters (e.g.
    /// `h(a) = g(a)` or `h(cfg) = g(cfg.theme)`), recursively resolves those
    /// caller parameters at `hop + 1`, substitutes them, and simplifies.
    fn resolve_arg_across_hops(
        &mut self,
        arg_ty: &Ty,
        caller_ei: &ExprInfo,
        caller_scope: &ScopeId,
        caller_decl: Option<&DeclExpr>,
        caller_param_slots: &FxHashMap<DeclExpr, ParamSlotKey>,
        hop: usize,
    ) -> Option<Ty> {
        let mut needed_caller_params: FxHashSet<DeclExpr> = FxHashSet::default();
        collect_direct_param_vars(arg_ty, caller_param_slots, &mut needed_caller_params, 0);

        if needed_caller_params.is_empty() {
            return Some(arg_ty.clone());
        }

        if hop + 1 >= MAX_WITNESS_HOPS || self.nodes_visited >= MAX_WITNESS_NODES {
            return None;
        }
        let caller_decl = caller_decl?;

        let slots_to_resolve: Vec<ParamSlotKey> = needed_caller_params
            .iter()
            .filter_map(|d| caller_param_slots.get(d).cloned())
            .collect();
        if slots_to_resolve.is_empty() {
            return None;
        }

        let resolved_slots = self.resolve_scope_params(
            caller_ei,
            caller_scope,
            caller_decl,
            &slots_to_resolve,
            hop + 1,
        );
        if resolved_slots.is_empty() {
            return None;
        }

        let mut replacements: FxHashMap<DeclExpr, Ty> = FxHashMap::default();
        for decl in needed_caller_params {
            if let Some(slot) = caller_param_slots.get(&decl)
                && let Some(ty) = resolved_slots.get(slot)
            {
                replacements.insert(decl, ty.clone());
            }
        }
        if replacements.is_empty() {
            return None;
        }

        let empty_ti = TypeInfo::default();
        let substituted = substitute_overlay_ty(arg_ty, &empty_ti, &replacements, 0);
        let simplified = empty_ti.simplify(substituted, false);
        let simplified = normalize_overlay_intersections(simplified);
        if is_trivial_witness(&simplified) || contains_any_var(&simplified, 0) {
            None
        } else {
            Some(simplified)
        }
    }

    /// Discovers candidate caller scopes in priority order without ever running
    /// full-file `type_check`:
    /// 1. Already-indexed `ReverseCallIndex` callers.
    /// 2. Same-file scopes matching `callees` or `called_names`.
    /// 3. Workspace files (`main`, open shadow files, depended files, bounded
    ///    workspace scan) filtered syntactically by `ExprInfo::imports` and
    ///    `ScopeBody::called_names`.
    /// 4. Optional package `[template]` entrypoint when `typingFromTemplateDocuments`
    ///    is explicitly enabled (`true`).
    fn discover_candidate_callers(
        &self,
        callee_ei: &ExprInfo,
        callee_scope: &ScopeId,
        callee_decl: &DeclExpr,
        callee_key: &CalleeKey,
    ) -> Vec<(ScopeId, ExprInfo)> {
        let mut out: Vec<(ScopeId, ExprInfo)> = Vec::new();
        let mut seen: FxHashSet<ScopeId> = FxHashSet::default();
        seen.insert(callee_scope.clone());

        let callee_fid = callee_ei.fid;
        let callee_name = callee_decl.name();

        // Priority 1: Already-indexed ReverseCallIndex callers (O(1)).
        for caller_scope in self.ctx.analysis.caches.reverse_calls.lock().callers_of(callee_key) {
            if seen.insert(caller_scope.clone())
                && let Some(caller_ei) = self.ctx.expr_stage_by_id(caller_scope.file_id())
                && caller_ei.scope_index.scopes.contains_key(&caller_scope)
            {
                out.push((caller_scope, caller_ei));
            }
        }

        // Priority 2: Same-file scopes matching `callees` or `called_names`.
        for body in callee_ei.scope_index.scopes.values() {
            if seen.contains(&body.scope_id) {
                continue;
            }
            if scope_may_call_local(body, callee_decl, callee_name)
                && seen.insert(body.scope_id.clone())
            {
                out.push((body.scope_id.clone(), callee_ei.clone()));
            }
        }

        // Priority 3: Workspace files (main -> open shadow files -> depended -> bounded scan).
        let mut candidate_fids: Vec<TypstFileId> = Vec::new();
        let mut seen_fids: FxHashSet<TypstFileId> = FxHashSet::default();
        seen_fids.insert(callee_fid);

        let world = self.ctx.world();
        let main_fid = world.main();
        if seen_fids.insert(main_fid) {
            candidate_fids.push(main_fid);
        }
        let ws_root = world
            .entry_state()
            .workspace_root()
            .or_else(|| world.entry_state().root());
        for fid in world.shadow_ids() {
            if seen_fids.insert(fid) {
                candidate_fids.push(fid);
            }
        }
        if let Some(root) = &ws_root {
            for path in world.shadow_paths() {
                if let Ok(vp) = VirtualPath::virtualize(root, &path) {
                    let fid = WorkspaceResolver::workspace_file(Some(root), vp);
                    if seen_fids.insert(fid) {
                        candidate_fids.push(fid);
                    }
                }
            }
        }
        for fid in world.depended_files() {
            if seen_fids.insert(fid) {
                candidate_fids.push(fid);
            }
        }
        if candidate_fids.len() < MAX_WORKSPACE_SCAN_FILES
            && let Some(root) = ws_root
        {
            let regex = PathKind::Source {
                allow_package: false,
            }
            .ext_matcher();
            let scanned = scan_workspace_files(&root, regex, |path| {
                VirtualPath::virtualize(&root, &root.join(path))
                    .ok()
                    .map(|vp| WorkspaceResolver::workspace_file(Some(&root), vp))
            });
            for fid in scanned.into_iter().flatten() {
                if candidate_fids.len() >= MAX_WORKSPACE_SCAN_FILES {
                    break;
                }
                if seen_fids.insert(fid) {
                    candidate_fids.push(fid);
                }
            }
        }

        for fid in candidate_fids {
            if out.len() >= MAX_WITNESS_CALLERS * 2 {
                break;
            }
            if !is_typst_source_fid(fid) {
                continue;
            }
            // Priority 3 is strictly workspace files; never silently read package
            // templates or other package files here (Priority 4 handles templates
            // only when `typingFromTemplateDocuments` is explicitly enabled).
            if fid != main_fid && matches!(fid.root(), VirtualRoot::Package(_)) {
                continue;
            }
            let Some(caller_ei) = self.ctx.expr_stage_by_id(fid) else {
                continue;
            };
            if !file_may_import_callee(&caller_ei, callee_fid) {
                continue;
            }
            for body in caller_ei.scope_index.scopes.values() {
                if seen.contains(&body.scope_id) {
                    continue;
                }
                if scope_may_call_by_name(body, callee_name) && seen.insert(body.scope_id.clone()) {
                    out.push((body.scope_id.clone(), caller_ei.clone()));
                }
            }
        }

        // Priority 4: Optional package `[template]` document (ONLY if explicitly opted in).
        if self.from_templates
            && out.len() < MAX_WITNESS_CALLERS
            && let Some(tpl_fid) = resolve_package_template_entrypoint(&self.ctx, callee_fid)
            && let Some(tpl_ei) = self.ctx.expr_stage_by_id(tpl_fid)
        {
            for body in tpl_ei.scope_index.scopes.values() {
                if seen.contains(&body.scope_id) {
                    continue;
                }
                if (scope_may_call_by_name(body, callee_name)
                    || matches!(body.scope_id, ScopeId::File(_)))
                    && seen.insert(body.scope_id.clone())
                {
                    out.push((body.scope_id.clone(), tpl_ei.clone()));
                }
            }
        }

        out
    }
}

/// Lazily simplifies a caller scope's raw `outgoing_calls` for `callee_key`,
/// caching the result inside `caller_info.simplified_outgoing_calls`.
///
/// Crucially preserves references to `caller_scope`'s own parameters (`Ty::Var`
/// and `Ty::Select(Ty::Var(p), k)`) so Layer 2 can perform multi-hop symbolic
/// substitution (`h(cfg) -> g(cfg.theme)`).
fn simplified_outgoing_calls_for(
    caller_ei: &ExprInfo,
    caller_info: &ScopeTypeInfo,
    callee_key: &CalleeKey,
) -> Vec<Interned<ArgsTy>> {
    if let Some(cached) = caller_info
        .simplified_outgoing_calls
        .lock()
        .get(callee_key)
        .cloned()
    {
        return cached;
    }

    let Some(raw_calls) = caller_info.outgoing_calls.get(callee_key) else {
        return Vec::new();
    };

    let caller_param_decls: FxHashSet<DeclExpr> = caller_ei
        .scope_index
        .scopes
        .get(&caller_info.scope_id)
        .and_then(|b| b.func.as_ref())
        .map(|f| extract_param_slots(f).into_keys().collect())
        .unwrap_or_default();

    // Build a lightweight read-only TypeInfo view strictly from this caller's vars.
    let mut caller_ti = TypeInfo::default();
    caller_ti.valid = true;
    caller_ti.fid = Some(caller_ei.fid);
    for (k, v) in &caller_info.local_vars {
        caller_ti.vars.insert(k.clone(), v.clone());
    }
    for (k, v) in &caller_info.external_vars {
        caller_ti.vars.entry(k.clone()).or_insert_with(|| v.clone());
    }

    let simplified: Vec<Interned<ArgsTy>> = raw_calls
        .iter()
        .map(|args| {
            let mut next = args.as_ref().clone();
            next.inputs = args
                .inputs
                .iter()
                .map(|arg| {
                    if caller_param_decls.is_empty() {
                        caller_ti.simplify(arg.clone(), false)
                    } else {
                        simplify_preserving_params(arg, &caller_ti, &caller_param_decls, 0)
                    }
                })
                .collect::<Vec<_>>()
                .into();
            Interned::new(next)
        })
        .collect();

    caller_info
        .simplified_outgoing_calls
        .lock()
        .insert(callee_key.clone(), simplified.clone());
    simplified
}

/// Simplifies an outgoing argument inside a caller `FuncScope` while keeping
/// unannotated references to `caller_params` intact for multi-hop propagation.
fn simplify_preserving_params(
    ty: &Ty,
    caller_ti: &TypeInfo,
    caller_params: &FxHashSet<DeclExpr>,
    depth: usize,
) -> Ty {
    if depth >= 6 {
        return caller_ti.simplify(ty.clone(), false);
    }
    if !references_any_caller_param(ty, caller_ti, caller_params, 0) {
        return caller_ti.simplify(ty.clone(), false);
    }
    match ty {
        Ty::Var(v) => {
            if caller_params.contains(&v.def) {
                return ty.clone();
            }
            if let Some(bounds) = caller_ti.vars.get(&v.def) {
                let lbs: Vec<Ty> = bounds.bounds.bounds().read().lbs.iter().cloned().collect();
                let mapped: Vec<Ty> = lbs
                    .iter()
                    .map(|lb| simplify_preserving_params(lb, caller_ti, caller_params, depth + 1))
                    .filter(|t| !matches!(t, Ty::Any | Ty::Builtin(BuiltinTy::Undef)))
                    .collect();
                if !mapped.is_empty() {
                    return Ty::from_types(mapped.into_iter());
                }
            }
            ty.clone()
        }
        Ty::Select(sel) => {
            let base = simplify_preserving_params(&sel.ty, caller_ti, caller_params, depth + 1);
            if matches!(base, Ty::Dict(_) | Ty::WithRecord(_)) {
                caller_ti.simplify(
                    Ty::Select(SelectTy::new(base.into(), sel.select.clone())),
                    false,
                )
            } else {
                Ty::Select(SelectTy::new(base.into(), sel.select.clone()))
            }
        }
        Ty::Dict(rec) => {
            let fields: Vec<(Interned<str>, Ty)> = rec
                .interface()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        simplify_preserving_params(v, caller_ti, caller_params, depth + 1),
                    )
                })
                .collect();
            Ty::Dict(RecordTy::new(fields))
        }
        Ty::WithRecord(ext) => {
            let base = simplify_preserving_params(&ext.base, caller_ti, caller_params, depth + 1);
            let fields: Vec<(Interned<str>, Ty)> = ext
                .fields
                .interface()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        simplify_preserving_params(v, caller_ti, caller_params, depth + 1),
                    )
                })
                .collect();
            Ty::WithRecord(RecordExtTy::new(base.into(), RecordTy::new(fields)))
        }
        Ty::Union(items) => Ty::from_types(
            items
                .iter()
                .map(|t| simplify_preserving_params(t, caller_ti, caller_params, depth + 1)),
        ),
        Ty::Inter(items) => Ty::from_inter(
            items
                .iter()
                .map(|t| simplify_preserving_params(t, caller_ti, caller_params, depth + 1)),
        ),
        _ => caller_ti.simplify(ty.clone(), false),
    }
}

fn references_any_caller_param(
    ty: &Ty,
    caller_ti: &TypeInfo,
    caller_params: &FxHashSet<DeclExpr>,
    depth: usize,
) -> bool {
    if depth >= 6 {
        return false;
    }
    match ty {
        Ty::Var(v) => {
            if caller_params.contains(&v.def) {
                return true;
            }
            if let Some(bounds) = caller_ti.vars.get(&v.def) {
                let lbs: Vec<Ty> = bounds.bounds.bounds().read().lbs.iter().cloned().collect();
                return lbs
                    .iter()
                    .any(|lb| references_any_caller_param(lb, caller_ti, caller_params, depth + 1));
            }
            false
        }
        Ty::Select(sel) => references_any_caller_param(&sel.ty, caller_ti, caller_params, depth + 1),
        Ty::Dict(rec) => rec
            .interface()
            .any(|(_, v)| references_any_caller_param(v, caller_ti, caller_params, depth + 1)),
        Ty::WithRecord(ext) => {
            references_any_caller_param(&ext.base, caller_ti, caller_params, depth + 1)
                || ext.fields.interface().any(|(_, v)| {
                    references_any_caller_param(v, caller_ti, caller_params, depth + 1)
                })
        }
        Ty::Union(items) | Ty::Inter(items) => items
            .iter()
            .any(|t| references_any_caller_param(t, caller_ti, caller_params, depth + 1)),
        Ty::Let(b) => b
            .lbs
            .iter()
            .any(|lb| references_any_caller_param(lb, caller_ti, caller_params, depth + 1)),
        _ => false,
    }
}

/// Squeezes an observed concrete witness `raw_witness` (lower bound) against
/// Layer 1's parameter upper bounds (`UB`).
///
/// - If the parameter already has a **closed enum/literal UB** (e.g.
///   `assert(kind in ("markup", "math"))`), returns `None` so Layer 1's closed
///   contract stays authoritative and unpolluted.
/// - Otherwise intersects `raw_witness` with any constraining type/negation UB
///   (e.g. `dictionary`, `~none`) via `normalize_boolean`, filtering out noisy
///   witness arms while preserving rich dictionary schemas.
fn squeeze_param_witness(ty_chk: &TypeInfo, param_decl: &DeclExpr, raw_witness: &Ty) -> Option<Ty> {
    if has_closed_enum_ub(ty_chk, param_decl) {
        return None;
    }

    let Some(bounds) = ty_chk.vars.get(param_decl) else {
        return Some(raw_witness.clone());
    };
    let ubs: Vec<Ty> = bounds.bounds.bounds().read().ubs.iter().cloned().collect();
    if ubs.is_empty() {
        return Some(raw_witness.clone());
    }

    let mut current = raw_witness.clone();
    for ub in ubs {
        let simp_ub = ty_chk.simplify(ub, true);
        if matches!(
            simp_ub,
            Ty::Any | Ty::Builtin(BuiltinTy::Undef | BuiltinTy::Never | BuiltinTy::None) | Ty::Var(_)
        ) {
            continue;
        }
        // Only apply boolean squeezing for type-level/negation constraints;
        // structural partial `Ty::Dict` UBs are unioned/preserved rather than
        // dropping extra observed fields.
        if matches!(
            simp_ub,
            Ty::Builtin(_) | Ty::Neg(_) | Ty::Boolean(_) | Ty::Value(_) | Ty::Union(_) | Ty::Inter(_)
        ) {
            let squeezed = normalize_boolean(&Ty::from_inter([current.clone(), simp_ub].into_iter()));
            if !matches!(squeezed, Ty::Builtin(BuiltinTy::Never) | Ty::Any) {
                current = squeezed;
            }
        }
    }

    Some(current)
}

fn has_closed_enum_ub(ty_chk: &TypeInfo, decl: &DeclExpr) -> bool {
    let Some(bounds) = ty_chk.vars.get(decl) else {
        return false;
    };
    let ubs: Vec<Ty> = bounds.bounds.bounds().read().ubs.iter().cloned().collect();
    ubs.iter().any(|ub| {
        let s = ty_chk.simplify(ub.clone(), true);
        is_closed_enum_ty(&s)
    })
}

fn is_closed_enum_ty(ty: &Ty) -> bool {
    match ty {
        Ty::Value(_) | Ty::Boolean(Some(_)) => true,
        Ty::Union(items) if !items.is_empty() => items.iter().all(is_closed_enum_ty),
        _ => false,
    }
}

fn is_bare_dict_ty(ty: &Ty) -> bool {
    matches!(ty, Ty::Builtin(BuiltinTy::Type(t)) if *t == Type::of::<Dict>())
}

fn is_open_narrowed_ty(ty: &Ty) -> bool {
    match ty {
        Ty::Neg(_) => true,
        Ty::Inter(items) => items
            .iter()
            .any(|t| matches!(t, Ty::Any | Ty::Var(_) | Ty::Neg(_)) || is_bare_dict_ty(t)),
        Ty::Union(items) => items
            .iter()
            .all(|t| matches!(t, Ty::Any | Ty::Select(_)) || is_bare_dict_ty(t) || is_open_narrowed_ty(t)),
        _ => false,
    }
}

fn needs_witness_overlay(ty: &Ty) -> bool {
    if is_closed_enum_ty(ty) {
        return false;
    }
    matches!(ty, Ty::Any)
        || is_unresolved_select(ty)
        || is_bare_dict_ty(ty)
        || is_open_narrowed_ty(ty)
}

/// Detects when `raw_ty` is a flow-narrowed intersection (such as
/// `Inter([Var(x), Neg(None)])` from `if x != none { x. }`) whose Layer 1
/// simplification collapsed to `None`/`Never` solely due to `possible_ever_be(none)`.
fn raw_ty_needs_witness_overlay(raw_ty: &Ty, simplified: &Ty) -> bool {
    matches!(
        raw_ty,
        Ty::Inter(_) | Ty::Neg(_)
    ) && matches!(
        simplified,
        Ty::Any | Ty::Builtin(BuiltinTy::None | BuiltinTy::Never | BuiltinTy::Undef)
    )
}

fn is_unresolved_select(ty: &Ty) -> bool {
    match ty {
        Ty::Select(_) => true,
        Ty::Union(items) => items.iter().all(|t| matches!(t, Ty::Any | Ty::Select(_))),
        _ => false,
    }
}

fn is_trivial_witness(ty: &Ty) -> bool {
    matches!(
        ty,
        Ty::Any | Ty::Builtin(BuiltinTy::Undef | BuiltinTy::Never)
    )
}

fn is_rich_concrete_ty(ty: &Ty) -> bool {
    match ty {
        Ty::Dict(rec) => rec.interface().next().is_some(),
        Ty::WithRecord(_) => true,
        Ty::Union(items) => items.iter().any(is_rich_concrete_ty),
        _ => false,
    }
}

fn contains_any_var(ty: &Ty, depth: usize) -> bool {
    if depth >= 6 {
        return false;
    }
    match ty {
        Ty::Var(_) => true,
        Ty::Select(sel) => contains_any_var(&sel.ty, depth + 1),
        Ty::Dict(rec) => rec.interface().any(|(_, v)| contains_any_var(v, depth + 1)),
        Ty::WithRecord(ext) => {
            contains_any_var(&ext.base, depth + 1)
                || ext
                    .fields
                    .interface()
                    .any(|(_, v)| contains_any_var(v, depth + 1))
        }
        Ty::Union(items) | Ty::Inter(items) => {
            items.iter().any(|t| contains_any_var(t, depth + 1))
        }
        _ => false,
    }
}

fn extract_param_slots(
    func_expr: &tinymist_analysis::syntax::FuncExpr,
) -> FxHashMap<DeclExpr, ParamSlotKey> {
    let mut param_slots: FxHashMap<DeclExpr, ParamSlotKey> = FxHashMap::default();
    for (idx, pat) in func_expr.params.pos.iter().enumerate() {
        if let Pattern::Simple(d) = pat.as_ref() {
            param_slots.insert(d.clone(), ParamSlotKey::Pos(idx));
        }
    }
    for (d, _) in &func_expr.params.named {
        param_slots.insert(d.clone(), ParamSlotKey::Named(d.name().clone()));
    }
    param_slots
}

fn has_concrete_lower_bound(ty_chk: &TypeInfo, decl: &DeclExpr) -> bool {
    let Some(bounds) = ty_chk.vars.get(decl) else {
        return false;
    };
    let b = bounds.bounds.bounds().read();
    b.lbs.iter().any(|lb| {
        !matches!(
            lb,
            Ty::Any
                | Ty::Var(_)
                | Ty::Builtin(BuiltinTy::Undef | BuiltinTy::Never | BuiltinTy::None)
        )
    })
}

fn collect_direct_param_vars(
    ty: &Ty,
    param_slots: &FxHashMap<DeclExpr, ParamSlotKey>,
    out: &mut FxHashSet<DeclExpr>,
    depth: usize,
) {
    if depth >= 6 {
        return;
    }
    match ty {
        Ty::Var(v) => {
            if param_slots.contains_key(&v.def) {
                out.insert(v.def.clone());
            }
        }
        Ty::Select(sel) => collect_direct_param_vars(&sel.ty, param_slots, out, depth + 1),
        Ty::Dict(rec) => {
            for (_, v) in rec.interface() {
                collect_direct_param_vars(v, param_slots, out, depth + 1);
            }
        }
        Ty::WithRecord(ext) => {
            collect_direct_param_vars(&ext.base, param_slots, out, depth + 1);
            for (_, v) in ext.fields.interface() {
                collect_direct_param_vars(v, param_slots, out, depth + 1);
            }
        }
        Ty::Union(items) | Ty::Inter(items) => {
            for item in items.iter() {
                collect_direct_param_vars(item, param_slots, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn collect_referenced_params(
    ty: &Ty,
    ty_chk: &TypeInfo,
    param_slots: &FxHashMap<DeclExpr, ParamSlotKey>,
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
            Ty::Select(SelectTy::new(base.into(), sel.select.clone()))
        }
        Ty::Dict(rec) => {
            let fields: Vec<(Interned<str>, Ty)> = rec
                .interface()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        substitute_overlay_ty(v, ty_chk, replacements, depth + 1),
                    )
                })
                .collect();
            Ty::Dict(RecordTy::new(fields))
        }
        Ty::WithRecord(ext) => {
            let base = substitute_overlay_ty(&ext.base, ty_chk, replacements, depth + 1);
            let fields: Vec<(Interned<str>, Ty)> = ext
                .fields
                .interface()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        substitute_overlay_ty(v, ty_chk, replacements, depth + 1),
                    )
                })
                .collect();
            Ty::WithRecord(RecordExtTy::new(base.into(), RecordTy::new(fields)))
        }
        Ty::Union(items) => Ty::from_types(
            items
                .iter()
                .map(|t| substitute_overlay_ty(t, ty_chk, replacements, depth + 1)),
        ),
        Ty::Inter(items) => Ty::from_inter(
            items
                .iter()
                .map(|t| substitute_overlay_ty(t, ty_chk, replacements, depth + 1)),
        ),
        _ => ty.clone(),
    }
}

fn normalize_overlay_intersections(ty: Ty) -> Ty {
    match &ty {
        Ty::Inter(_) | Ty::Neg(_) => normalize_boolean(&ty),
        Ty::Union(items) if items.iter().any(|t| matches!(t, Ty::Inter(_) | Ty::Neg(_))) => {
            normalize_boolean(&ty)
        }
        _ => ty,
    }
}

fn scope_may_call_local(body: &ScopeBody, callee_decl: &DeclExpr, callee_name: &StrRef) -> bool {
    body.callees.contains(callee_decl) || scope_may_call_by_name(body, callee_name)
}

fn scope_may_call_by_name(body: &ScopeBody, callee_name: &StrRef) -> bool {
    !callee_name.is_empty() && body.called_names.binary_search(callee_name).is_ok()
}

fn is_typst_source_fid(fid: TypstFileId) -> bool {
    fid.vpath()
        .as_rooted_path_compat()
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("typ"))
}

fn file_may_import_callee(caller_ei: &ExprInfo, callee_fid: TypstFileId) -> bool {
    if caller_ei.imports.contains_key(&callee_fid) {
        return true;
    }
    // If callee lives inside a package (e.g. `@preview/pkg:1.0.0/src/helper.typ`),
    // a caller importing the package root (`@preview/pkg:1.0.0`) may invoke it
    // via re-exports.
    if let VirtualRoot::Package(callee_pkg) = callee_fid.root() {
        return caller_ei
            .imports
            .keys()
            .any(|imp| matches!(imp.root(), VirtualRoot::Package(p) if p == callee_pkg));
    }
    // Also allow 1-hop re-export via same-workspace index files (`lib.typ` / `mod.typ`).
    !caller_ei.imports.is_empty()
}

fn resolve_package_template_entrypoint(
    ctx: &Arc<SharedContext>,
    callee_fid: TypstFileId,
) -> Option<TypstFileId> {
    let VirtualRoot::Package(pkg) = callee_fid.root() else {
        return None;
    };
    let toml_vpath = VirtualPath::new("typst.toml").ok()?;
    let toml_id = TypstFileId::new(RootedPath::new(
        VirtualRoot::Package(pkg.clone()),
        toml_vpath,
    ));
    let manifest = ctx.get_manifest(toml_id).ok()?;
    let tmpl_info = manifest.template.as_ref()?;
    let entry_vpath = VirtualPath::new(tmpl_info.path.as_str())
        .and_then(|p| p.join(tmpl_info.entrypoint.as_str()))
        .ok()?;
    Some(TypstFileId::new(RootedPath::new(
        VirtualRoot::Package(pkg.clone()),
        entry_vpath,
    )))
}


/// Collects lightweight read-only control-flow predicates active at `node`
/// (from enclosing `if x != none` / `if type(x) == dictionary` conditionals and
/// preceding `assert(...)` statements in the enclosing block) so Layer 2
/// concrete witnesses are squeezed without mutating Layer 1 constraints.
fn collect_enclosing_flow_predicates(node: &LinkedNode) -> FxHashMap<String, Ty> {
    let mut preds: FxHashMap<String, Ty> = FxHashMap::default();
    let target_offset = node.offset();
    let mut cur = node.parent();

    while let Some(anc) = cur {
        match anc.kind() {
            SyntaxKind::Closure => break,
            SyntaxKind::Conditional => {
                if let Some(cond) = anc.cast::<ast::Conditional>() {
                    let in_then = anc
                            .children()
                            .find(|c| c.get().span() == cond.if_body().to_untyped().span())
                            .is_some_and(|c| {
                                target_offset >= c.offset()
                                    && target_offset <= c.offset() + c.len()
                            });
                    let in_else = cond.else_body().is_some_and(|eb| {
                        anc.children()
                            .find(|c| c.get().span() == eb.to_untyped().span())
                            .is_some_and(|c| {
                                target_offset >= c.offset()
                                    && target_offset <= c.offset() + c.len()
                            })
                    });
                    if in_then || in_else {
                        let (then_p, else_p) = extract_ast_cond_predicates(cond.condition());
                        let chosen = if in_then { then_p } else { else_p };
                        for (name, ty) in chosen {
                            preds
                                .entry(name)
                                .and_modify(|e| {
                                    *e = normalize_boolean(&Ty::from_inter(
                                        [e.clone(), ty.clone()].into_iter(),
                                    ));
                                })
                                .or_insert(ty);
                        }
                    }
                }
            }
            SyntaxKind::CodeBlock => {
                for child in anc.children() {
                    if child.offset() >= target_offset {
                        break;
                    }
                    if let Some(call) = child.cast::<ast::FuncCall>()
                        && let ast::Expr::Ident(id) = call.callee()
                        && id.as_str() == "assert"
                        && let Some(ast::Arg::Pos(cond_expr)) = call.args().items().next()
                    {
                        let (then_p, _) = extract_ast_cond_predicates(cond_expr);
                        for (name, ty) in then_p {
                            preds
                                .entry(name)
                                .and_modify(|e| {
                                    *e = normalize_boolean(&Ty::from_inter(
                                        [e.clone(), ty.clone()].into_iter(),
                                    ));
                                })
                                .or_insert(ty);
                        }
                    }
                }
            }
            _ => {}
        }
        cur = anc.parent();
    }

    preds
}

fn extract_ast_cond_predicates(expr: ast::Expr) -> (Vec<(String, Ty)>, Vec<(String, Ty)>) {
    match expr {
        ast::Expr::Parenthesized(p) => extract_ast_cond_predicates(p.expr()),
        ast::Expr::Unary(u) if u.op() == ast::UnOp::Not => {
            let (t, e) = extract_ast_cond_predicates(u.expr());
            (e, t)
        }
        ast::Expr::Binary(bin) => match bin.op() {
            ast::BinOp::And => {
                let (mut t1, _) = extract_ast_cond_predicates(bin.lhs());
                let (t2, _) = extract_ast_cond_predicates(bin.rhs());
                t1.extend(t2);
                (t1, Vec::new())
            }
            ast::BinOp::Or => {
                let (_, mut e1) = extract_ast_cond_predicates(bin.lhs());
                let (_, e2) = extract_ast_cond_predicates(bin.rhs());
                e1.extend(e2);
                (Vec::new(), e1)
            }
            ast::BinOp::Eq => extract_ast_eq_predicate(bin.lhs(), bin.rhs()),
            ast::BinOp::Neq => {
                let (t, e) = extract_ast_eq_predicate(bin.lhs(), bin.rhs());
                (e, t)
            }
            _ => (Vec::new(), Vec::new()),
        },
        _ => (Vec::new(), Vec::new()),
    }
}

fn extract_ast_eq_predicate(
    lhs: ast::Expr,
    rhs: ast::Expr,
) -> (Vec<(String, Ty)>, Vec<(String, Ty)>) {
    // Pattern 1: `x == none` / `x == auto` (or reversed)
    let match_singleton = |var: ast::Expr, lit: ast::Expr| -> Option<(String, Ty)> {
        let ast::Expr::Ident(id) = var else {
            return None;
        };
        let ty = match lit {
            ast::Expr::None(_) => Ty::Builtin(BuiltinTy::None),
            ast::Expr::Auto(_) => Ty::Builtin(BuiltinTy::Auto),
            _ => return None,
        };
        Some((id.as_str().to_owned(), ty))
    };

    if let Some((name, ty)) = match_singleton(lhs, rhs).or_else(|| match_singleton(rhs, lhs)) {
        return (
            vec![(name.clone(), ty.clone())],
            vec![(name, Ty::Neg(ty.into()))],
        );
    }

    // Pattern 2: `type(x) == dictionary` (or reversed)
    let match_typeof = |call_expr: ast::Expr, ty_expr: ast::Expr| -> Option<(String, Ty)> {
        let ast::Expr::FuncCall(call) = call_expr else {
            return None;
        };
        let ast::Expr::Ident(callee) = call.callee() else {
            return None;
        };
        if callee.as_str() != "type" {
            return None;
        }
        let Some(ast::Arg::Pos(ast::Expr::Ident(var_id))) = call.args().items().next() else {
            return None;
        };
        let ast::Expr::Ident(ty_id) = ty_expr else {
            return None;
        };
        let ty = match ty_id.as_str() {
            "dictionary" => Ty::Builtin(BuiltinTy::Type(Type::of::<Dict>())),
            "str" => Ty::Builtin(BuiltinTy::Type(Type::of::<typst::foundations::Str>())),
            "array" => Ty::Builtin(BuiltinTy::Type(Type::of::<typst::foundations::Array>())),
            "int" => Ty::Builtin(BuiltinTy::Type(Type::of::<i64>())),
            "float" => Ty::Builtin(BuiltinTy::Type(Type::of::<f64>())),
            "bool" => Ty::Builtin(BuiltinTy::Type(Type::of::<bool>())),
            "content" => Ty::Builtin(BuiltinTy::Type(Type::of::<typst::foundations::Content>())),
            _ => return None,
        };
        Some((var_id.as_str().to_owned(), ty))
    };

    if let Some((name, ty)) = match_typeof(lhs, rhs).or_else(|| match_typeof(rhs, lhs)) {
        return (
            vec![(name.clone(), ty.clone())],
            vec![(name, Ty::Neg(ty.into()))],
        );
    }

    (Vec::new(), Vec::new())
}


/// Read-only Layer 2 overlay backed by zero-cost `IntrospectorFacts`
/// (`State::select_any()` + `MetadataElem::ELEM.select()`), resolving:
/// - `state("k", ...).get()` / `.at(...)` / `.final()` (and `let s = state("k", ...); s.get()`)
/// - `query(<lbl>).first().value` / `.last().value` / `.at(i).value` (and `query(metadata)`)
/// - `#show metadata: it => it.value.` and `#show <lbl>: it => it.value.`
/// - Local variable aliases of the above (`let cur = s.get(); cur.`)
///
/// Strictly read-only (never mutates Layer 1 `ScopeTypeInfo`) and respects
/// enclosing `if x != none` / `type(x) == dictionary` flow predicates.
pub(crate) fn apply_introspector_witness_overlay(
    ctx: &Arc<SharedContext>,
    node: &LinkedNode,
    ei: &ExprInfo,
    ty_chk: &TypeInfo,
    current: Ty,
) -> Ty {
    let _ = (ei, ty_chk);
    if !needs_introspector_overlay(&current) {
        return current;
    }
    let Some(facts) = ctx.introspector_facts() else {
        return current;
    };
    if facts.states.is_empty() && facts.metadata_by_label.is_empty() && facts.all_metadata.is_none()
    {
        return current;
    }

    let Some(mut resolved) = resolve_node_from_introspector(ctx, node, &facts, 0) else {
        return current;
    };

    // Squeeze through enclosing flow predicates if `node` is an identifier.
    if let Some(ast::Expr::Ident(id)) = node.cast::<ast::Expr>() {
        let preds = collect_enclosing_flow_predicates(node);
        if let Some(pred) = preds.get(id.as_str()) {
            let narrowed =
                normalize_boolean(&Ty::from_inter([resolved.clone(), pred.clone()].into_iter()));
            if !matches!(narrowed, Ty::Builtin(BuiltinTy::Never) | Ty::Any) {
                resolved = narrowed;
            }
        }
    }

    if is_trivial_witness(&resolved) {
        return current;
    }

    if matches!(current, Ty::Any)
        || is_unresolved_select(&current)
        || is_bare_dict_ty(&current)
        || is_open_narrowed_ty(&current)
        || matches!(
            current,
            Ty::Builtin(BuiltinTy::None | BuiltinTy::Content(_))
        )
    {
        resolved
    } else {
        Ty::from_types([current, resolved].into_iter())
    }
}

fn needs_introspector_overlay(ty: &Ty) -> bool {
    needs_witness_overlay(ty)
        || matches!(ty, Ty::Builtin(BuiltinTy::None | BuiltinTy::Content(_)))
}

fn resolve_node_from_introspector(
    ctx: &Arc<SharedContext>,
    node: &LinkedNode,
    facts: &tinymist_analysis::IntrospectorFacts,
    depth: u8,
) -> Option<Ty> {
    if depth >= 4 {
        return None;
    }

    if let Some(expr) = node.cast::<ast::Expr>() {
        if let Some(ty) = resolve_expr_from_introspector(ctx, node, expr, facts, depth) {
            return Some(ty);
        }
    }

    if let Some(parent) = node.parent()
        && matches!(
            parent.kind(),
            SyntaxKind::FuncCall | SyntaxKind::FieldAccess | SyntaxKind::Parenthesized
        )
        && let Some(expr) = parent.cast::<ast::Expr>()
    {
        if let Some(ty) = resolve_expr_from_introspector(ctx, parent, expr, facts, depth) {
            return Some(ty);
        }
    }

    None
}

fn resolve_expr_from_introspector(
    ctx: &Arc<SharedContext>,
    node: &LinkedNode,
    expr: ast::Expr,
    facts: &tinymist_analysis::IntrospectorFacts,
    depth: u8,
) -> Option<Ty> {
    if depth >= 4 {
        return None;
    }
    match expr {
        ast::Expr::Parenthesized(p) => {
            resolve_expr_from_introspector(ctx, node, p.expr(), facts, depth + 1)
        }
        ast::Expr::FuncCall(call) => {
            if let ast::Expr::FieldAccess(fa) = call.callee() {
                let method = fa.field().as_str();
                if matches!(method, "get" | "at" | "final")
                    && let Some(key) = extract_state_key_from_expr(ctx, node, fa.target(), depth)
                    && let Some(ty) = facts.states.get(key.as_str())
                {
                    return Some(ty.clone());
                }
                if matches!(method, "first" | "last" | "at")
                    && let Some(meta_ty) =
                        extract_query_metadata_elem_ty(ctx, node, fa.target(), facts, depth)
                {
                    return Some(meta_ty);
                }
            }
            if let Some(meta_ty) = extract_query_metadata_elem_ty(ctx, node, expr, facts, depth) {
                return Some(Ty::Array(meta_ty.into()));
            }
            None
        }
        ast::Expr::FieldAccess(fa) => {
            let field_name = fa.field().as_str();
            let target_ty =
                resolve_expr_from_introspector(ctx, node, fa.target(), facts, depth + 1)?;
            let empty_ti = TypeInfo::default();
            let projected = empty_ti.simplify(
                Ty::Select(SelectTy::new(
                    target_ty.into(),
                    Interned::new_str(field_name),
                )),
                false,
            );
            (!is_unresolved_select(&projected) && !is_trivial_witness(&projected))
                .then_some(projected)
        }
        ast::Expr::Ident(id) => {
            let name = id.as_str();
            if let Some(show_ty) = resolve_show_metadata_param(node, name, facts) {
                return Some(show_ty);
            }
            with_let_initializer(ctx, node, name, Some(id.span()), |def_node, init_expr| {
                resolve_expr_from_introspector(ctx, def_node, init_expr, facts, depth + 1)
            })
        }
        _ => None,
    }
}

fn extract_state_key_from_expr(
    ctx: &Arc<SharedContext>,
    anchor: &LinkedNode,
    expr: ast::Expr,
    depth: u8,
) -> Option<EcoString> {
    if depth >= 4 {
        return None;
    }
    match expr {
        ast::Expr::Parenthesized(p) => extract_state_key_from_expr(ctx, anchor, p.expr(), depth + 1),
        ast::Expr::FuncCall(call) => {
            let is_state = match call.callee() {
                ast::Expr::Ident(id) => id.as_str() == "state",
                ast::Expr::FieldAccess(fa) => fa.field().as_str() == "state",
                _ => false,
            };
            if !is_state {
                return None;
            }
            if let Some(ast::Arg::Pos(ast::Expr::Str(s))) = call.args().items().next() {
                return Some(s.get());
            }
            None
        }
        ast::Expr::Ident(id) => {
            with_let_initializer(ctx, anchor, id.as_str(), Some(id.span()), |def_node, init_expr| {
                extract_state_key_from_expr(ctx, def_node, init_expr, depth + 1)
            })
        }
        _ => None,
    }
}

fn extract_query_metadata_elem_ty(
    ctx: &Arc<SharedContext>,
    anchor: &LinkedNode,
    expr: ast::Expr,
    facts: &tinymist_analysis::IntrospectorFacts,
    depth: u8,
) -> Option<Ty> {
    if depth >= 4 {
        return None;
    }
    match expr {
        ast::Expr::Parenthesized(p) => {
            extract_query_metadata_elem_ty(ctx, anchor, p.expr(), facts, depth + 1)
        }
        ast::Expr::FuncCall(call) => {
            let is_query = match call.callee() {
                ast::Expr::Ident(id) => id.as_str() == "query",
                ast::Expr::FieldAccess(fa) => fa.field().as_str() == "query",
                _ => false,
            };
            if !is_query {
                return None;
            }
            let Some(ast::Arg::Pos(sel)) = call.args().items().next() else {
                return None;
            };
            let val_ty = match sel {
                ast::Expr::Label(lbl) => facts.metadata_by_label.get(lbl.get()).cloned()?,
                ast::Expr::Ident(id) if id.as_str() == "metadata" => facts.all_metadata.clone()?,
                _ => return None,
            };
            Some(Ty::Dict(RecordTy::new(vec![(
                Interned::new_str("value"),
                val_ty,
            )])))
        }
        ast::Expr::Ident(id) => {
            with_let_initializer(ctx, anchor, id.as_str(), Some(id.span()), |def_node, init_expr| {
                extract_query_metadata_elem_ty(ctx, def_node, init_expr, facts, depth + 1)
            })
        }
        _ => None,
    }
}

fn resolve_show_metadata_param(
    node: &LinkedNode,
    ident_name: &str,
    facts: &tinymist_analysis::IntrospectorFacts,
) -> Option<Ty> {
    let mut cur = node.parent();
    while let Some(anc) = cur {
        if anc.kind() == SyntaxKind::Closure
            && let Some(closure) = anc.cast::<ast::Closure>()
        {
            let first_param = closure.params().children().next().and_then(|p| match p {
                ast::Param::Pos(ast::Pattern::Normal(ast::Expr::Ident(id))) => Some(id.as_str()),
                _ => None,
            });
            if first_param == Some(ident_name)
                && let Some(show_node) = anc.parent()
                && show_node.kind() == SyntaxKind::ShowRule
                && let Some(show) = show_node.cast::<ast::ShowRule>()
                && let Some(sel) = show.selector()
            {
                let val_ty = match sel {
                    ast::Expr::Ident(id) if id.as_str() == "metadata" => {
                        facts.all_metadata.clone()
                    }
                    ast::Expr::Label(lbl) => facts.metadata_by_label.get(lbl.get()).cloned(),
                    _ => None,
                };
                if let Some(vt) = val_ty {
                    return Some(Ty::Dict(RecordTy::new(vec![(
                        Interned::new_str("value"),
                        vt,
                    )])));
                }
            }
        }
        cur = anc.parent();
    }
    None
}

/// Finds the nearest preceding `let <name> = <init>` in enclosing blocks/root
/// (or across imports via `def_of_span`) and invokes `f` on `(def_node, init_expr)`
/// without any heap leaking.
fn with_let_initializer<R>(
    ctx: &Arc<SharedContext>,
    anchor: &LinkedNode,
    name: &str,
    ident_span: Option<typst::syntax::Span>,
    f: impl FnOnce(&LinkedNode, ast::Expr) -> Option<R>,
) -> Option<R> {
    let target_offset = anchor.offset();

    // 1. Search enclosing lexical blocks and file root in the current syntax tree.
    let mut cur = anchor.parent();
    while let Some(anc) = cur {
        if matches!(
            anc.kind(),
            SyntaxKind::CodeBlock | SyntaxKind::ContentBlock | SyntaxKind::Markup | SyntaxKind::Code
        ) {
            // Walk children preceding `target_offset` in reverse so the nearest shadowing binding wins.
            let children: Vec<LinkedNode> = anc
                .children()
                .filter(|c| c.offset() < target_offset)
                .collect();
            for child in children.into_iter().rev() {
                if let Some(let_node) = find_direct_let_binding(&child, name)
                    && let Some(lb) = let_node.cast::<ast::LetBinding>()
                    && let Some(init) = lb.init()
                {
                    return f(&let_node, init);
                }
            }
        }
        cur = anc.parent();
    }

    // 2. Fallback: cross-file imported binding via `def_of_span`.
    let lookup_span = ident_span.unwrap_or_else(|| anchor.span());
    let fid = lookup_span.id().or_else(|| anchor.span().id())?;
    let source = ctx.source_by_id(fid).ok()?;
    let def = ctx.def_of_span(&source, lookup_span)?;
    let def_fid = def.decl.file_id()?;
    if def_fid == fid {
        return None;
    }
    let def_source = ctx.source_by_id(def_fid).ok()?;
    let def_root = LinkedNode::new(def_source.root());
    let def_leaf = def_root.find(def.decl.span())?;
    let mut anc = Some(def_leaf);
    while let Some(n) = anc {
        if n.kind() == SyntaxKind::LetBinding
            && let Some(lb) = n.cast::<ast::LetBinding>()
            && let Some(init) = lb.init()
        {
            return f(&n, init);
        }
        anc = n.parent().cloned();
    }
    None
}

fn find_direct_let_binding<'a>(node: &LinkedNode<'a>, name: &str) -> Option<LinkedNode<'a>> {
    match node.kind() {
        SyntaxKind::LetBinding => {
            let lb = node.cast::<ast::LetBinding>()?;
            if let ast::LetBindingKind::Normal(ast::Pattern::Normal(ast::Expr::Ident(id))) =
                lb.kind()
                && id.as_str() == name
            {
                return Some(node.clone());
            }
            None
        }
        SyntaxKind::Hash => node
            .children()
            .find_map(|c| find_direct_let_binding(&c, name)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tinymist_project::WorldComputeGraph;
    use tinymist_world::ShadowApi;
    use typst::syntax::{FileId, LinkedNode, RootedPath, VirtualPath, VirtualRoot};
    use typst_shim::syntax::LinkedNodeExt;

    use crate::analysis::Analysis;

    #[test]
    fn multi_hop_concrete_witness_and_field_forwarding() {
        let sources = r#"
// path: main.typ
#let g(theme) = {
  let a = theme.accent
  let f = theme.font
}

#let h(cfg) = {
  let t = cfg.theme
  g(t)
}

#let entry() = h((
  theme: (accent: red, font: "Inter"),
  debug: true,
))
"#;
        crate::tests::run_with_sources(sources, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let shared = ctx.shared_();

                // Layer 1 of `g` must stay unpolluted by concrete calls.
                let full = shared.type_check(&src);
                let g_off = src.text().find("#let g(theme)").unwrap();
                let param_theme = full
                    .vars
                    .values()
                    .find(|v| {
                        v.name().as_ref() == "theme"
                            && src.find(v.var.def.span()).is_some_and(|n| {
                                n.offset() >= g_off && n.offset() < g_off + 20
                            })
                    })
                    .expect("g param theme must exist");
                let lbs_desc = format!("{:?}", param_theme.bounds.bounds().read().lbs);
                assert!(
                    !lbs_desc.contains("accent"),
                    "Layer 1 FuncScope(g) must never be polluted by concrete calls, got: {lbs_desc}"
                );

                // Layer 2 resolves 2-hop field-forwarded `cfg.theme` -> `theme` inside `g`!
                let root = LinkedNode::new(src.root());
                let use_off = src.text().find("theme.accent").unwrap();
                let node = root.leaf_at_compat(use_off + 1).unwrap();
                let ty = shared
                    .post_type_of_node(node)
                    .expect("Layer 2 must resolve multi-hop field-forwarded theme");
                let desc = format!("{ty:?}");
                assert!(
                    desc.contains("accent") && desc.contains("font"),
                    "expected multi-hop witness to expose accent and font, got: {desc}"
                );
            });
        });
    }

    #[test]
    fn cross_file_concrete_witness_and_show_template_with() {
        let sources = r#"
// path: utils.typ
#let render(cfg) = {
  let t = cfg.title
  let b = cfg.badge
}

#let template(opts, body) = {
  let m = opts.margin
  let a = opts.accent
  body
}
-----
// path: main.typ
#import "utils.typ": render, template

#show: template.with((margin: 2cm, accent: red))

#let unused_sibling() = {
  let x = 1 + 2
  x
}

#render((title: "Report", badge: true))
"#;
        crate::tests::run_with_sources(sources, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let utils_path = path.with_file_name("utils.typ");
                let utils_src = ctx.source_by_path(&utils_path).unwrap();
                let shared = ctx.shared_();
                let root = LinkedNode::new(utils_src.root());

                // 1. Direct cross-file call `main.typ -> utils.typ:render`
                let cfg_off = utils_src.text().find("cfg.title").unwrap();
                let cfg_node = root.leaf_at_compat(cfg_off + 1).unwrap();
                let cfg_ty = shared
                    .post_type_of_node(cfg_node)
                    .expect("Layer 2 must resolve cross-file render(cfg)");
                let cfg_desc = format!("{cfg_ty:?}");
                assert!(
                    cfg_desc.contains("title") && cfg_desc.contains("badge"),
                    "expected cross-file render witness (title, badge), got: {cfg_desc}"
                );

                // 2. `#show: template.with((margin: 2cm, accent: red))`
                let opts_off = utils_src.text().find("opts.margin").unwrap();
                let opts_node = root.leaf_at_compat(opts_off + 1).unwrap();
                let opts_ty = shared
                    .post_type_of_node(opts_node)
                    .expect("Layer 2 must resolve cross-file show: template.with(opts)");
                let opts_desc = format!("{opts_ty:?}");
                assert!(
                    opts_desc.contains("margin") && opts_desc.contains("accent"),
                    "expected cross-file show: template.with witness (margin, accent), got: {opts_desc}"
                );
            });
        });
    }

    #[test]
    fn upper_bound_squeezing_preserves_closed_enum_and_filters_none() {
        let sources = r#"
// path: main.typ
#let pick(kind) = {
  assert(kind in ("markup", "math"))
  let k = kind
  k
}

#let use-opt(x) = {
  if x != none {
    let w = x.width
  }
}

#let c1() = pick("markup")
#let c2() = {
  use-opt(none)
  use-opt((width: 10pt, height: 20pt))
}
"#;
        crate::tests::run_with_sources(sources, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let shared = ctx.shared_();
                let root = LinkedNode::new(src.root());

                // 1. Closed enum UB (`"markup" | "math"`) is NOT shrunk to `"markup"`.
                let kind_off = src.text().find("let k = kind").unwrap() + "let k = ".len();
                let kind_node = root.leaf_at_compat(kind_off + 1).unwrap();
                let kind_ty = shared
                    .post_type_of_node(kind_node)
                    .expect("must resolve kind");
                let kind_desc = format!("{kind_ty:?}");
                assert!(
                    kind_desc.contains("markup") && kind_desc.contains("math"),
                    "closed enum UB must preserve both markup and math, got: {kind_desc}"
                );

                // 2. `if x != none` squeezes out `none` from witness `(none | (width, height))`.
                let x_off = src.text().find("x.width").unwrap();
                let x_node = root.leaf_at_compat(x_off + 1).unwrap();
                let x_ty = shared
                    .post_type_of_node(x_node)
                    .expect("must resolve x under if x != none");
                let x_desc = format!("{x_ty:?}");
                assert!(
                    x_desc.contains("width") && x_desc.contains("height"),
                    "expected squeezed dict witness with width & height, got: {x_desc}"
                );
                assert!(
                    !x_desc.contains("None"),
                    "expected `if x != none` to squeeze out None from witness, got: {x_desc}"
                );
            });
        });
    }

    #[test]
    fn callee_witness_cache_hits_across_callee_body_edit() {
        let sources = r#"
// path: utils.typ
#let render(cfg) = {
  let t = cfg.title
}
-----
// path: main.typ
#import "utils.typ": render
#render((title: "V1", author: "Alice"))
"#;
        crate::tests::run_with_sources(sources, |verse, path| {
            let utils_path = path.with_file_name("utils.typ");
            let analysis = Arc::new(Analysis::default());

            // Revision 1: populate Layer 2 witness cache for `utils.typ::render`.
            {
                let snap = WorldComputeGraph::from_world(verse.snapshot());
                let ctx = analysis.enter(snap);
                let shared = ctx.shared_();
                let src = shared.source_by_path(&utils_path).unwrap();
                let root = LinkedNode::new(src.root());
                let off = src.text().find("cfg.title").unwrap();
                let ty = shared
                    .post_type_of_node(root.leaf_at_compat(off + 1).unwrap())
                    .unwrap();
                assert!(format!("{ty:?}").contains("author"));
            }

            // Revision 2: insert lines and edit ONLY `utils.typ::render` body (shifting spans).
            let edited_utils = "\n\n// shifted lines\n#let render(cfg) = {\n  let a = cfg.author\n}\n";
            verse
                .map_shadow(&utils_path, typst::foundations::Bytes::from_string(edited_utils))
                .unwrap();
            {
                let snap = WorldComputeGraph::from_world(verse.snapshot());
                let ctx = analysis.enter(snap);
                let shared = ctx.shared_();
                let src = shared.source_by_path(&utils_path).unwrap();
                let root = LinkedNode::new(src.root());
                let off = src.text().find("cfg.author").unwrap();
                let ty = shared
                    .post_type_of_node(root.leaf_at_compat(off + 1).unwrap())
                    .unwrap();
                let desc = format!("{ty:?}");
                assert!(
                    desc.contains("title") && desc.contains("author"),
                    "CalleeWitnessCache must stay valid across callee body & span edits, got: {desc}"
                );
            }
        });
    }

    #[test]
    fn typing_from_template_documents_defaults_false_and_reads_when_enabled() {
        assert!(
            !Analysis::default().typing_from_template_documents,
            "typing_from_template_documents must default to false"
        );

        let sources = r#"
// path: main.typ
#import "@preview/demo:0.1.0": conf
"#;
        crate::tests::run_with_sources(sources, |verse, _path| {
            let pkg_spec: typst::syntax::package::PackageSpec =
                "@preview/demo:0.1.0".parse().unwrap();
            let root = VirtualRoot::Package(pkg_spec);

            let toml_id = FileId::new(RootedPath::new(
                root.clone(),
                VirtualPath::new("typst.toml").unwrap(),
            ));
            let lib_id = FileId::new(RootedPath::new(
                root.clone(),
                VirtualPath::new("lib.typ").unwrap(),
            ));
            let tpl_id = FileId::new(RootedPath::new(
                root,
                VirtualPath::new("template/main.typ").unwrap(),
            ));

            let toml_src = r#"[package]
name = "demo"
version = "0.1.0"
entrypoint = "lib.typ"

[template]
path = "template"
entrypoint = "main.typ"
"#;
            let lib_src = r#"#let conf(cfg, body) = {
  let p = cfg.paper
  body
}
"#;
            let tpl_src = r#"#import "@preview/demo:0.1.0": conf
#show: conf.with((paper: "a4", theme: "dark"))
= Hello
"#;

            verse
                .map_shadow_by_id(toml_id, typst::foundations::Bytes::from_string(toml_src))
                .unwrap();
            verse
                .map_shadow_by_id(lib_id, typst::foundations::Bytes::from_string(lib_src))
                .unwrap();
            verse
                .map_shadow_by_id(tpl_id, typst::foundations::Bytes::from_string(tpl_src))
                .unwrap();

            // 1. Default (`typing_from_template_documents = false`): template is NOT read.
            {
                let analysis = Arc::new(Analysis::default());
                let snap = WorldComputeGraph::from_world(verse.snapshot());
                let ctx = analysis.enter(snap);
                let shared = ctx.shared_();
                let lib_source = shared.source_by_id(lib_id).unwrap();
                let root_node = LinkedNode::new(lib_source.root());
                let off = lib_source.text().find("cfg.paper").unwrap();
                let ty = shared
                    .post_type_of_node(root_node.leaf_at_compat(off + 1).unwrap())
                    .unwrap();
                let desc = format!("{ty:?}");
                assert!(
                    !desc.contains("theme"),
                    "with typing_from_template_documents=false, template must NOT be read, got: {desc}"
                );
            }

            // 2. Opt-in (`typing_from_template_documents = true`): template supplies witness.
            {
                let mut analysis_val = Analysis::default();
                analysis_val.typing_from_template_documents = true;
                let analysis = Arc::new(analysis_val);
                let snap = WorldComputeGraph::from_world(verse.snapshot());
                let ctx = analysis.enter(snap);
                let shared = ctx.shared_();
                let lib_source = shared.source_by_id(lib_id).unwrap();
                let root_node = LinkedNode::new(lib_source.root());
                let off = lib_source.text().find("cfg.paper").unwrap();
                let ty = shared
                    .post_type_of_node(root_node.leaf_at_compat(off + 1).unwrap())
                    .unwrap();
                let desc = format!("{ty:?}");
                assert!(
                    desc.contains("paper") && desc.contains("theme"),
                    "with typing_from_template_documents=true, template must supply (paper, theme), got: {desc}"
                );
            }
        });
    }

    #[test]
    fn introspector_extracts_state_set_and_update_fn_and_survives_broken_syntax() {
        let sources = r#"
// path: main.typ
#let cfg = state("theme-cfg", (:))
#cfg.update((accent: red, font: "Inter"))
#cfg.update(c => {
  c.insert("radius", 4pt)
  c
})

#let inspect() = context {
  let cur = cfg.get()
  let a = cur.accent
  let r = cur.radius
  [#a #r]
}
#inspect()
"#;
        crate::tests::run_with_sources(sources, |verse, path| {
            let analysis = Arc::new(Analysis::default());

            // Revision 1: compile document so `success_doc` populates `IntrospectorFacts`.
            let world1 = verse.snapshot();
            let doc1 = typst::compile::<tinymist_std::typst::TypstPagedDocument>(&world1)
                .output
                .expect("test doc must compile");
            let mut cs1 = tinymist_project::CompileSnapshot::from_world(world1);
            cs1.success_doc = Some(tinymist_std::typst::TypstDocument::Paged(Arc::new(doc1)));
            let snap1 = WorldComputeGraph::new(cs1);
            {
                let ctx = analysis.enter(snap1);
                let shared = ctx.shared_();
                let src = shared.source_by_path(&path).unwrap();
                let root = LinkedNode::new(src.root());
                let off = src.text().find("cur.accent").unwrap();
                let ty = shared
                    .post_type_of_node(root.leaf_at_compat(off + 1).unwrap())
                    .expect("IntrospectorFacts must resolve cur = cfg.get()");
                let desc = format!("{ty:?}");
                assert!(
                    desc.contains("accent") && desc.contains("font") && desc.contains("radius"),
                    "expected Introspector state replay to yield accent, font, radius; got: {desc}"
                );
            }

            // Revision 2: simulate broken syntax edit where `success_doc` is `None`.
            // Stale-while-revalidate snapshot must still resolve `cur.` in O(1)!
            let broken = r#"
#let cfg = state("theme-cfg", (:))
#let inspect() = context {
  let cur = cfg.get()
  let a = cur.accent
  let broken = (
}
"#;
            verse
                .map_shadow(&path, typst::foundations::Bytes::from_string(broken))
                .unwrap();
            {
                let snap2 = WorldComputeGraph::from_world(verse.snapshot());
                assert!(snap2.snap.success_doc.is_none());
                let ctx = analysis.enter(snap2);
                let shared = ctx.shared_();
                let src = shared.source_by_path(&path).unwrap();
                let root = LinkedNode::new(src.root());
                let off = src.text().find("cur.accent").unwrap();
                let ty = shared
                    .post_type_of_node(root.leaf_at_compat(off + 1).unwrap())
                    .expect("stale IntrospectorFacts must survive broken syntax");
                let desc = format!("{ty:?}");
                assert!(
                    desc.contains("accent") && desc.contains("radius"),
                    "expected stale snapshot to retain accent & radius, got: {desc}"
                );
            }
        });
    }

    #[test]
    fn introspector_extracts_metadata_query_and_show_metadata() {
        let sources = r#"
// path: main.typ
#metadata((author: "Ada", year: 2026)) <meta-info>

#show metadata: it => {
  let a = it.value.author
  [#a]
}

#context {
  let m = query(<meta-info>).first().value
  let y = m.year
  [#y]
}
"#;
        crate::tests::run_with_sources(sources, |verse, path| {
            let analysis = Arc::new(Analysis::default());
            let world = verse.snapshot();
            let doc = typst::compile::<tinymist_std::typst::TypstPagedDocument>(&world)
                .output
                .expect("metadata test doc must compile");
            let mut cs = tinymist_project::CompileSnapshot::from_world(world);
            cs.success_doc = Some(tinymist_std::typst::TypstDocument::Paged(Arc::new(doc)));
            let snap = WorldComputeGraph::new(cs);

            let ctx = analysis.enter(snap);
            let shared = ctx.shared_();
            let src = shared.source_by_path(&path).unwrap();
            let root = LinkedNode::new(src.root());

            // 1. `query(<meta-info>).first().value` via local alias `m`
            let m_off = src.text().find("m.year").unwrap();
            let m_ty = shared
                .post_type_of_node(root.leaf_at_compat(m_off + 1).unwrap())
                .expect("must resolve query(<meta-info>).first().value");
            let m_desc = format!("{m_ty:?}");
            assert!(
                m_desc.contains("author") && m_desc.contains("year"),
                "expected metadata query witness (author, year), got: {m_desc}"
            );

            // 2. `#show metadata: it => { let a = it.value.author }`
            let it_val_off = src.text().find("it.value.author").unwrap() + "it.".len();
            let it_val_node = root
                .leaf_at_compat(it_val_off + 1)
                .unwrap()
                .parent()
                .unwrap()
                .clone();
            let it_val_ty = shared
                .post_type_of_node(it_val_node)
                .expect("must resolve it.value inside #show metadata");
            let it_desc = format!("{it_val_ty:?}");
            assert!(
                it_desc.contains("author") && it_desc.contains("year"),
                "expected #show metadata it.value witness (author, year), got: {it_desc}"
            );
        });
    }

    #[test]
    fn syntax_only_static_labels_and_bib_fallback() {
        let sources = r#"
// path: refs.bib
@article{einstein1905,
  author = {Albert Einstein},
  title = {On the Electrodynamics of Moving Bodies},
  year = {1905}
}
-----
// path: main.typ
= Introduction <sec-intro>
#bibliography("refs.bib")
"#;
        crate::tests::run_with_sources(sources, |verse, path| {
            let analysis = Arc::new(Analysis::default());
            let snap = WorldComputeGraph::from_world(verse.snapshot());
            assert!(snap.snap.success_doc.is_none());
            let ctx = analysis.enter(snap);
            let shared = ctx.shared_();
            let src = shared.source_by_path(&path).unwrap();

            let (labels, split) = shared.static_labels_and_bib(src.id());
            let doc_labels: Vec<String> = labels[..split]
                .iter()
                .map(|l| l.label.resolve().as_str().to_owned())
                .collect();
            let bib_labels: Vec<String> = labels[split..]
                .iter()
                .map(|l| l.label.resolve().as_str().to_owned())
                .collect();

            assert!(
                doc_labels.iter().any(|l| l == "sec-intro"),
                "expected AST fallback label sec-intro, got: {doc_labels:?}"
            );
            assert!(
                bib_labels.iter().any(|l| l == "einstein1905"),
                "expected static bib fallback einstein1905, got: {bib_labels:?}"
            );
        });
    }

    #[test]
    fn cost_aware_heavy_doc_skips_sync_trace_and_serves_static_and_introspector() {
        let sources = r#"
// path: main.typ
#let render(cfg) = {
  cfg.
}
#render((title: "Hi", badge: true))
"#;
        crate::tests::run_with_sources(sources, |verse, path| {
            let analysis = Arc::new(Analysis::default());
            assert!(!analysis.is_heavy_document());

            // Simulate a heavy document whose main compile EMA is 45 ms (>= 15 ms).
            analysis.record_compile_duration(std::time::Duration::from_millis(45));
            assert!(analysis.is_heavy_document());
            assert!(analysis.compile_ema_ms() >= 40.0);

            let snap = WorldComputeGraph::from_world(verse.snapshot());
            let mut ctx = analysis.enter(snap);
            let src = ctx.source_by_path(&path).unwrap();
            let dot_off = src.text().find("cfg.").unwrap() + "cfg.".len();
            let pos = ctx.to_lsp_pos(dot_off, &src);

            let req = crate::CompletionRequest {
                path: path.clone(),
                position: pos,
                explicit: false,
                trigger_character: Some('.'),
            };
            let res = crate::SemanticRequest::request(req, &mut ctx)
                .expect("heavy-doc completion must succeed");
            let labels: Vec<String> = res.items.iter().map(|i| i.label.to_string()).collect();
            assert!(
                labels.iter().any(|l| l == "title") && labels.iter().any(|l| l == "badge"),
                "expected heavy-doc static+Layer2 completion to yield title & badge, got: {labels:?}"
            );

            // Verify 0 synchronous `analyze_expr` calls were recorded on analysis stats!
            let stats = analysis.report_query_stats();
            assert!(
                !stats.contains("analyze_expr"),
                "heavy doc active typing must trigger 0 synchronous analyze_expr calls, got: {stats}"
            );
        });
    }

    #[test]
    fn cross_file_func_scope_import_multi_hop_and_if_not_none_squeezing() {
        let sources = r#"
// path: chain.typ
#let f3(leaf) = {
  if leaf != none {
    let x = leaf.
  }
}
#let f2(c2) = f3(c2.inner)
#let f1(c1) = f2(c1)
-----
// path: main.typ
#import "chain.typ": f1, f3
#let run() = {
  f3(none)
  f1((inner: (color: blue, stroke: 2pt, dashed: true), outer: 1))
}
"#;
        crate::tests::run_with_sources(sources, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let chain_src = ctx.source_by_path(&path.with_file_name("chain.typ")).unwrap();
                let shared = ctx.shared_();
                let off = chain_src.text().find("leaf.").unwrap() + 1;
                let root = LinkedNode::new(chain_src.root());
                let leaf_node = root.leaf_at_compat(off).unwrap();
                let ty = shared
                    .post_type_of_node(leaf_node)
                    .expect("3-hop cross-file FuncScope witness must resolve leaf inside if != none");
                let desc = format!("{ty:?}");
                assert!(
                    desc.contains("color") && desc.contains("stroke") && desc.contains("dashed"),
                    "expected squeezed (color, stroke, dashed) record, got: {desc}"
                );
            });
        });
    }
}
