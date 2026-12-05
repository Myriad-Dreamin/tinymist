use std::hash::Hash;
use std::num::NonZeroUsize;
use std::ops::DerefMut;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::{collections::HashSet, ops::Deref};

use comemo::{Track, Tracked};
use ecow::EcoString;
use lsp_types::Url;
use parking_lot::Mutex;
use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
use rustc_hash::FxHashMap;
use tinymist_analysis::docs::DocString;
use tinymist_analysis::stats::{AllocStats, QueryStatReportEntry};
use tinymist_analysis::syntax::{ScopeId, classify_def_loosely};
use tinymist_analysis::ty::{BuiltinTy, InsTy, ScopeTypeInfo, ScopeTypeResult, term_value};
use tinymist_analysis::{DynLabel, IntrospectorFacts, analyze_expr_, analyze_import_, extract_introspector_facts};
use tinymist_lint::{KnownIssues, LintInfo};
use tinymist_project::{LspComputeGraph, LspWorld, TaskWhen};
use tinymist_std::hash::{FxDashMap, hash128};
use tinymist_std::typst::TypstDocument;
use tinymist_world::debug_loc::DataSource;
use tinymist_world::package::registry::PackageIndexEntry;
use tinymist_world::vfs::{PathResolution, WorkspaceResolver};
use tinymist_world::{DETACHED_ENTRY, EntryReader};
use typst::diag::{At, FileError, FileResult, SourceDiagnostic, SourceResult, StrResult};
use typst::foundations::{Bytes, IntoValue, Module, NativeElement, StyleChain, Styles};
use typst::introspection::Introspector;
use typst::introspection::PagedPosition as Position;
use typst::model::BibliographyElem;
use typst::syntax::package::PackageManifest;
use typst::syntax::{Span, VirtualPath};
use typst_shim::eval::{Eval, eval_compat};
use typst_shim::syntax::VirtualPathExt;

use super::{
    AnalysisComponent, CachedScopeType, CalleeWitnessCache, ComponentCoordinator,
    DependencyAdmission, ExprStage, LspQuerySnapshot, ReverseCallIndex,
    apply_concrete_witness_overlay, apply_introspector_witness_overlay,
    observed_witness_for_param, scope_type_check_cached, type_check_file_incremental,
};
use crate::adt::revision::{RevisionLock, RevisionManager, RevisionManagerLike, RevisionSlot};
use crate::analysis::prelude::*;
use crate::analysis::{
    AnalysisStats, BibInfo, CompletionFeat, Definition, PathKind, QueryStatGuard,
    SemanticTokenCache, SemanticTokenContext, SemanticTokens, Signature, SignatureTarget, Ty,
    TypeInfo, analyze_signature, bib_info, definition, post_type_check,
};
use crate::docs::{DefDocs, TidyModuleDocs};
use crate::syntax::{
    Decl, DefKind, ExprInfo, LexicalScope, ModuleDependency, SyntaxClass, classify_syntax,
    construct_module_dependencies, is_mark, resolve_id_by_path, scan_workspace_files,
};
use crate::upstream::{Tooltip, tooltip_};
use crate::{
    ColorTheme, CompilerQueryRequest, LspPosition, LspRange, LspWorldExt, PositionEncoding,
};

macro_rules! interned_str {
    ($name:ident, $value:expr) => {
        static $name: LazyLock<Interned<str>> = LazyLock::new(|| $value.into());
    };
}

/// The analysis data holds globally.
#[derive(Default, Clone)]
pub struct Analysis {
    /// The position encoding for the workspace.
    pub position_encoding: PositionEncoding,
    /// Whether to allow overlapping semantic tokens.
    pub allow_overlapping_token: bool,
    /// Whether to allow multiline semantic tokens.
    pub allow_multiline_token: bool,
    /// Whether to remove html from markup content in responses.
    pub remove_html: bool,
    /// Whether to add client-side code lens.
    pub support_client_codelens: bool,
    /// Whether to utilize the extended `tinymist.resolveCodeAction` at client
    /// side.
    ///
    /// The extended feature by `tinymist.resolveCodeAction`:
    /// - supports Snippet edit.
    ///
    /// The example implementation can be found in the VS Code extension.
    pub extended_code_action: bool,
    /// Tinymist's completion features.
    pub completion_feat: CompletionFeat,
    /// The editor's color theme.
    pub color_theme: ColorTheme,
    /// When to trigger the lint.
    pub lint: TaskWhen,
    /// The periscope provider.
    pub periscope: Option<Arc<dyn PeriscopeProvider + Send + Sync>>,
    /// The global worker resources for analysis.
    pub workers: Arc<AnalysisGlobalWorkers>,
    /// The local package cache.
    pub local_packages: Arc<Mutex<OnceLock<EcoVec<PackageIndexEntry>>>>,
    /// The semantic token cache.
    pub tokens_caches: Arc<Mutex<SemanticTokenCache>>,
    /// The global caches for analysis.
    pub caches: AnalysisGlobalCaches,
    /// Whether Layer 2 may read package `[template]` documents as read-only
    /// concrete call sources (default `false`).
    pub typing_from_template_documents: bool,
    /// The revision-managed cache for analysis.
    pub analysis_rev_cache: Arc<Mutex<AnalysisRevCache>>,
    /// The statistics about the analyzers.
    pub stats: Arc<AnalysisStats>,
}

impl Analysis {
    /// Enters the analysis context.
    pub fn enter(&self, g: LspComputeGraph) -> LocalContextGuard {
        self.enter_(g, self.lock_revision(None))
    }

    /// Enters the analysis context.
    pub(crate) fn enter_(&self, g: LspComputeGraph, mut lg: AnalysisRevLock) -> LocalContextGuard {
        let lifetime = self.caches.lifetime.fetch_add(1, Ordering::SeqCst);
        let slot = self
            .analysis_rev_cache
            .lock()
            .find_revision(g.world().revision(), &lg);
        let tokens = lg.tokens.take();
        LocalContextGuard {
            _rev_lock: lg,
            local: LocalContext {
                tokens,
                caches: AnalysisLocalCaches::default(),
                shared: Arc::new(SharedContext {
                    slot,
                    lifetime,
                    graph: g,
                    analysis: self.clone(),
                }),
            },
        }
    }

    /// Gets a snapshot for language queries.
    pub fn query_snapshot(
        self: Arc<Self>,
        snap: LspComputeGraph,
        req: Option<&CompilerQueryRequest>,
    ) -> LspQuerySnapshot {
        let rev_lock = self.lock_revision(req);
        LspQuerySnapshot {
            snap,
            analysis: self,
            rev_lock,
        }
    }

    /// Locks the revision in *main thread*.
    #[must_use]
    pub fn lock_revision(&self, req: Option<&CompilerQueryRequest>) -> AnalysisRevLock {
        let mut grid = self.analysis_rev_cache.lock();

        AnalysisRevLock {
            tokens: match req {
                Some(CompilerQueryRequest::SemanticTokensFull(req)) => Some(
                    SemanticTokenCache::acquire(self.tokens_caches.clone(), &req.path, None),
                ),
                Some(CompilerQueryRequest::SemanticTokensDelta(req)) => {
                    Some(SemanticTokenCache::acquire(
                        self.tokens_caches.clone(),
                        &req.path,
                        Some(&req.previous_result_id),
                    ))
                }
                _ => None,
            },
            inner: grid.manager.lock_estimated(),
            grid: self.analysis_rev_cache.clone(),
        }
    }

    /// Heavy-document compilation threshold in microseconds (`15 ms`).
    pub const HEAVY_DOC_THRESHOLD_US: u64 = 15_000;
    /// Heavy-trace threshold in microseconds (`15 ms` in production; `500 ms`
    /// in unoptimized debug tests so synthetic tiny fixtures never trip it).
    #[cfg(not(test))]
    pub const HEAVY_TRACE_THRESHOLD_US: u64 = 15_000;
    /// Heavy-trace threshold in debug tests.
    #[cfg(test)]
    pub const HEAVY_TRACE_THRESHOLD_US: u64 = 500_000;

    /// Records a main compilation duration sample into the exponential moving
    /// average (`alpha = 0.25`) used for cost-aware LSP trace gating.
    pub fn record_compile_duration(&self, elapsed: std::time::Duration) {
        let sample_us = elapsed.as_micros().min(u64::MAX as u128) as u64;
        let _ = self.caches.compile_ema_us.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |prev| {
                if prev == 0 {
                    Some(sample_us)
                } else {
                    Some((prev.saturating_mul(3).saturating_add(sample_us)) / 4)
                }
            },
        );
    }

    /// Returns the smoothed main compilation duration in milliseconds.
    pub fn compile_ema_ms(&self) -> f64 {
        self.caches.compile_ema_us.load(Ordering::Relaxed) as f64 / 1000.0
    }

    /// Records a synchronous `typst::trace` (`analyze_expr` / `tooltip`) duration
    /// into the trace EMA so documents whose traces are expensive stay fast even
    /// when `main_compile` is cached or aborted early by syntax errors.
    pub fn record_trace_duration(&self, elapsed: std::time::Duration) {
        let sample_us = elapsed.as_micros().min(u64::MAX as u128) as u64;
        let _ = self.caches.trace_ema_us.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |prev| {
                if prev == 0 {
                    Some(sample_us)
                } else {
                    Some((prev.saturating_mul(3).saturating_add(sample_us)) / 4)
                }
            },
        );
    }

    /// Returns `true` when either the active project's compilation EMA or its
    /// runtime trace EMA meets or exceeds the heavy-document threshold
    /// (`>= 15 ms`), triggering zero-sync-trace static-first LSP hot paths.
    pub fn is_heavy_document(&self) -> bool {
        self.caches.compile_ema_us.load(Ordering::Relaxed) >= Self::HEAVY_DOC_THRESHOLD_US
            || self.caches.trace_ema_us.load(Ordering::Relaxed) >= Self::HEAVY_TRACE_THRESHOLD_US
    }

    /// Updates the stale-while-revalidate `IntrospectorFacts` snapshot off the
    /// LSP main thread whenever a background compilation produces a document.
    pub fn update_introspector_facts(&self, world: &dyn World, doc: &TypstDocument) {
        let doc_ptr = match doc {
            TypstDocument::Paged(d) => Arc::as_ptr(d) as usize,
            TypstDocument::Html(d) => Arc::as_ptr(d) as usize,
        };
        {
            let guard = self.caches.introspector_facts.lock();
            if let Some((cached_ptr, _)) = guard.as_ref()
                && *cached_ptr == doc_ptr
            {
                return;
            }
        }
        let extracted = Arc::new(extract_introspector_facts(world, doc));
        *self.caches.introspector_facts.lock() = Some((doc_ptr, extracted));
    }

    /// Clear all cached resources.
    pub fn clear_cache(&self) {
        self.caches.signatures.clear();
        self.caches.docstrings.clear();
        self.caches.def_signatures.clear();
        self.caches.static_signatures.clear();
        self.caches.reverse_calls.lock().clear();
        self.caches.callee_witnesses.clear();
        *self.caches.introspector_facts.lock() = None;
        self.caches.compile_ema_us.store(0, Ordering::Relaxed);
        self.caches.trace_ema_us.store(0, Ordering::Relaxed);
        self.caches.terms.clear();
        *self.local_packages.lock() = OnceLock::default();
        self.tokens_caches.lock().clear();
        self.analysis_rev_cache.lock().clear();
    }

    /// Report the statistics of the analysis.
    pub fn report_query_stats(&self) -> String {
        self.stats.report()
    }

    /// Report the structured statistics of the analysis.
    pub fn report_query_stats_json(&self) -> Vec<QueryStatReportEntry> {
        self.stats.report_json()
    }

    /// Report the statistics of the allocation.
    pub fn report_alloc_stats(&self) -> String {
        AllocStats::report()
    }

    /// Get configured trigger suggest command.
    pub fn trigger_suggest(&self, context: bool) -> Option<Interned<str>> {
        interned_str!(INTERNED, "editor.action.triggerSuggest");

        (self.completion_feat.trigger_suggest && context).then(|| INTERNED.clone())
    }

    /// Get configured trigger parameter hints command.
    pub fn trigger_parameter_hints(&self, context: bool) -> Option<Interned<str>> {
        interned_str!(INTERNED, "editor.action.triggerParameterHints");
        (self.completion_feat.trigger_parameter_hints && context).then(|| INTERNED.clone())
    }

    /// Get configured trigger suggest after snippet command.
    ///
    /// > VS Code doesn't do that... Auto triggering suggestion only happens on
    /// > typing (word starts or trigger characters). However, you can use
    /// > editor.action.triggerSuggest as command on a suggestion to "manually"
    /// > retrigger suggest after inserting one
    pub fn trigger_on_snippet(&self, context: bool) -> Option<Interned<str>> {
        if !self.completion_feat.trigger_on_snippet_placeholders {
            return None;
        }

        self.trigger_suggest(context)
    }

    /// Get configured trigger on positional parameter hints command.
    pub fn trigger_on_snippet_with_param_hint(&self, context: bool) -> Option<Interned<str>> {
        interned_str!(INTERNED, "tinymist.triggerSuggestAndParameterHints");
        if !self.completion_feat.trigger_on_snippet_placeholders {
            return self.trigger_parameter_hints(context);
        }

        (self.completion_feat.trigger_suggest_and_parameter_hints && context)
            .then(|| INTERNED.clone())
    }
}

/// The periscope provider.
pub trait PeriscopeProvider {
    /// Resolve telescope image at the given position.
    fn periscope_at(
        &self,
        _ctx: &mut LocalContext,
        _doc: &TypstDocument,
        _pos: Position,
    ) -> Option<String> {
        None
    }
}

/// The local context guard that performs gc once dropped.
pub struct LocalContextGuard {
    /// The guarded local context
    pub local: LocalContext,
    /// The revision lock
    _rev_lock: AnalysisRevLock,
}

impl Deref for LocalContextGuard {
    type Target = LocalContext;

    fn deref(&self) -> &Self::Target {
        &self.local
    }
}

impl DerefMut for LocalContextGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.local
    }
}

// todo: gc in new thread
impl Drop for LocalContextGuard {
    fn drop(&mut self) {
        self.gc();
    }
}

impl LocalContextGuard {
    fn gc(&self) {
        let lifetime = self.lifetime;
        loop {
            let latest_clear_lifetime = self.analysis.caches.clear_lifetime.load(Ordering::Relaxed);
            if latest_clear_lifetime >= lifetime {
                return;
            }

            if self.analysis.caches.clear_lifetime.compare_exchange(
                latest_clear_lifetime,
                lifetime,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) != Ok(latest_clear_lifetime)
            {
                continue;
            }

            break;
        }

        let retainer = |l: u64| lifetime.saturating_sub(l) < 60;
        let caches = &self.analysis.caches;
        caches.def_signatures.retain(|(l, _)| retainer(*l));
        caches.static_signatures.retain(|(l, _)| retainer(*l));
        caches.terms.retain(|(l, _)| retainer(*l));
        caches.signatures.retain(|(l, _)| retainer(*l));
        caches.docstrings.retain(|(l, _)| retainer(*l));
    }
}

/// The local context for analyzers. In addition to the shared context, it also
/// holds mutable local caches.
pub struct LocalContext {
    /// The created semantic token context.
    pub(crate) tokens: Option<SemanticTokenContext>,
    /// Local caches for analysis.
    pub caches: AnalysisLocalCaches,
    /// The shared context
    pub shared: Arc<SharedContext>,
}

impl Deref for LocalContext {
    type Target = Arc<SharedContext>;

    fn deref(&self) -> &Self::Target {
        &self.shared
    }
}

impl DerefMut for LocalContext {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.shared
    }
}

impl LocalContext {
    /// Set list of packages for LSP-based completion.
    /// Heavy-trace threshold in debug tests.
    #[cfg(test)]
    pub fn test_package_list(&mut self, f: impl FnOnce() -> Vec<PackageIndexEntry> + Clone) {
        self.world().registry.test_package_list(f.clone());
        self.analysis
            .local_packages
            .lock()
            .get_or_init(|| f().into_iter().collect());
    }

    /// Set the files for LSP-based completion.
    /// Heavy-trace threshold in debug tests.
    #[cfg(test)]
    pub fn test_completion_files(&mut self, f: impl FnOnce() -> Vec<TypstFileId>) {
        self.caches.completion_files.get_or_init(f);
    }

    /// Set the files for analysis.
    /// Heavy-trace threshold in debug tests.
    #[cfg(test)]
    pub fn test_files(&mut self, f: impl FnOnce() -> Vec<TypstFileId>) {
        self.caches.root_files.get_or_init(f);
    }

    /// Get all the source files in the workspace.
    pub(crate) fn completion_files(&self, pref: &PathKind) -> impl Iterator<Item = &TypstFileId> {
        let regexes = pref.ext_matcher();
        self.caches
            .completion_files
            .get_or_init(|| {
                if let Some(root) = self.world().entry_state().workspace_root() {
                    scan_workspace_files(&root, PathKind::Special.ext_matcher(), |path| {
                        VirtualPath::virtualize(&root, &root.join(path))
                            .ok()
                            .map(|path| WorkspaceResolver::workspace_file(Some(&root), path))
                    })
                    .into_iter()
                    .flatten()
                    .collect()
                } else {
                    vec![]
                }
            })
            .iter()
            .filter(move |fid| {
                fid.vpath()
                    .as_rooted_path_compat()
                    .extension()
                    .and_then(|path| path.to_str())
                    .is_some_and(|path| regexes.is_match(path))
            })
    }

    /// Get all the source files in the workspace.
    pub fn source_files(&self) -> &Vec<TypstFileId> {
        self.caches.root_files.get_or_init(|| {
            self.completion_files(&PathKind::Source {
                allow_package: false,
            })
            .copied()
            .collect()
        })
    }

    /// Get the module dependencies of the workspace.
    pub fn module_dependencies(&mut self) -> &HashMap<TypstFileId, ModuleDependency> {
        if self.caches.module_deps.get().is_some() {
            self.caches.module_deps.get().unwrap()
        } else {
            // may cause multiple times to calculate, but it is okay because we have mutable
            // reference to self.
            let deps = construct_module_dependencies(self);
            self.caches.module_deps.get_or_init(|| deps)
        }
    }

    /// Get all depended files in the workspace, inclusively.
    pub fn depended_source_files(&self) -> EcoVec<TypstFileId> {
        let mut ids = self.depended_files();
        let preference = PathKind::Source {
            allow_package: false,
        };
        ids.retain(|id| preference.is_match(id.vpath().as_rooted_path_compat()));
        ids
    }

    /// Get all depended file ids of a compilation, inclusively.
    /// Note: must be called after compilation.
    pub fn depended_files(&self) -> EcoVec<TypstFileId> {
        self.world().depended_files()
    }

    /// Get the shared context.
    pub fn shared(&self) -> &Arc<SharedContext> {
        &self.shared
    }

    /// Get the shared context.
    pub fn shared_(&self) -> Arc<SharedContext> {
        self.shared.clone()
    }

    /// Fork a new context for searching in the workspace.
    pub fn fork_for_search(&mut self) -> SearchCtx<'_> {
        SearchCtx {
            ctx: self,
            searched: Default::default(),
            worklist: Default::default(),
        }
    }

    pub(crate) fn preload_package(&self, entry_point: TypstFileId) {
        self.shared_().preload_package(entry_point);
    }

    pub(crate) fn preload_expr_stages<I>(&self, files: I)
    where
        I: IntoIterator<Item = TypstFileId>,
    {
        self.shared_().preload_expr_stages(files);
    }

    pub(crate) fn with_vm<T>(&self, f: impl FnOnce(&mut typst_shim::eval::Vm) -> T) -> T {
        crate::upstream::with_vm((self.world() as &dyn World).track(), f)
    }

    pub(crate) fn const_eval(&self, rr: ast::Expr<'_>) -> Option<Value> {
        SharedContext::const_eval(rr)
    }

    pub(crate) fn mini_eval(&self, rr: ast::Expr<'_>) -> Option<Value> {
        self.const_eval(rr)
            .or_else(|| self.with_vm(|vm| rr.eval(vm).ok()))
    }

    pub(crate) fn cached_tokens(&mut self, source: &Source) -> (SemanticTokens, Option<String>) {
        let tokens = crate::analysis::semantic_tokens::get_semantic_tokens(self.shared(), source);

        let result_id = self.tokens.as_ref().map(|t| {
            let id = t.next.revision;
            t.next
                .data
                .set(tokens.clone())
                .unwrap_or_else(|_| panic!("unexpected slot overwrite {id}"));
            id.to_string()
        });
        (tokens, result_id)
    }

    /// Get the expression information of a source file.
    pub(crate) fn expr_stage_by_id(&mut self, fid: TypstFileId) -> Option<ExprInfo> {
        Some(self.expr_stage(&self.source_by_id(fid).ok()?))
    }

    /// Get the expression information of a source file.
    pub(crate) fn expr_stage(&mut self, source: &Source) -> ExprInfo {
        let id = source.id();
        let cache = &self.caches.modules.entry(id).or_default().expr_stage;
        cache.get_or_init(|| self.shared.expr_stage(source)).clone()
    }

    /// Get the type check information of a source file.
    pub(crate) fn type_check(&mut self, source: &Source) -> Arc<TypeInfo> {
        let id = source.id();
        let cache = &self.caches.modules.entry(id).or_default().type_check;
        cache.get_or_init(|| self.shared.type_check(source)).clone()
    }

    pub(crate) fn lint(
        &mut self,
        source: &Source,
        known_issues: &KnownIssues,
    ) -> EcoVec<SourceDiagnostic> {
        self.shared.lint(source, known_issues).diagnostics
    }

    /// Get the type check information of a source file.
    pub(crate) fn type_check_by_id(&mut self, id: TypstFileId) -> Arc<TypeInfo> {
        let cache = &self.caches.modules.entry(id).or_default().type_check;
        cache
            .clone()
            .get_or_init(|| {
                let source = self.source_by_id(id).ok();
                source
                    .map(|s| self.shared.type_check(&s))
                    .unwrap_or_default()
            })
            .clone()
    }

    pub(crate) fn type_of_span(&mut self, s: Span) -> Option<Ty> {
        self.shared.simplified_type_of_span(s)
    }

    pub(crate) fn def_docs(&mut self, def: &Definition) -> Option<DefDocs> {
        // let plain_docs = sym.head.docs.as_deref();
        // let plain_docs = plain_docs.or(sym.head.oneliner.as_deref());
        match def.decl.kind() {
            DefKind::Function => {
                let sig = self.sig_of_def(def.clone())?;
                let docs = crate::docs::sig_docs(self.shared(), &sig)?;
                Some(DefDocs::Function(Box::new(docs)))
            }
            DefKind::Struct | DefKind::Constant | DefKind::Variable => {
                let docs = crate::docs::var_docs(self.shared(), def.decl.span())?;
                Some(DefDocs::Variable(docs))
            }
            DefKind::Module => {
                let ei = self.expr_stage_by_id(def.decl.file_id()?)?;
                Some(DefDocs::Module(TidyModuleDocs {
                    docs: ei.module_docstring.docs.clone().unwrap_or_default(),
                }))
            }
            DefKind::Reference => None,
        }
    }
}

/// A concurrent per-request cache for expensive shared computations.
///
/// Uses lock-free `FxDashMap<K, V>` instead of blocking `OnceLock` so nested
/// Rayon work-stealing inside `init` can never self-deadlock on a stolen task
/// requesting the same key on the same worker thread.
#[derive(Clone)]
pub struct SharedQueryCache<K, V> {
    slots: Arc<FxDashMap<K, V>>,
}

impl<K, V> Default for SharedQueryCache<K, V>
where
    K: Eq + Hash,
{
    fn default() -> Self {
        Self {
            slots: Arc::new(FxDashMap::default()),
        }
    }
}

impl<K, V> SharedQueryCache<K, V>
where
    K: Eq + Hash,
    V: Clone,
{
    /// Gets a cached value for `key`, computing and caching it if absent.
    pub fn get_or_init(&self, key: K, init: impl FnOnce() -> V) -> V {
        if let Some(existing) = self.slots.get(&key) {
            return existing.clone();
        }
        let value = init();
        self.slots.entry(key).or_insert(value).clone()
    }
}

/// The shared analysis context for analyzers.
pub struct SharedContext {
    /// The caches lifetime tick for analysis.
    pub lifetime: u64,
    // The world surface for Typst compiler.
    // pub world: LspWorld,
    /// The project snapshot with shared compute cache.
    pub graph: LspComputeGraph,
    /// The analysis data
    pub analysis: Analysis,
    /// The using analysis revision slot
    slot: Arc<RevisionSlot<AnalysisRevSlot>>,
}

/// Extracts one member's result from a complete component batch.
fn component_member<T: Clone>(
    kind: &str,
    component: &AnalysisComponent,
    result: &FxHashMap<TypstFileId, T>,
    fid: TypstFileId,
) -> T {
    result
        .get(&fid)
        .unwrap_or_else(|| {
            panic!(
                "{kind} component {:?} is missing requested file {fid:?}",
                component.members
            )
        })
        .clone()
}

impl SharedContext {
    pub(super) fn components(&self) -> &ComponentCoordinator {
        &self.slot.components
    }

    /// Gets the revision of current analysis
    pub fn revision(&self) -> usize {
        self.slot.revision
    }

    /// Gets the position encoding during session.
    pub(crate) fn position_encoding(&self) -> PositionEncoding {
        self.analysis.position_encoding
    }

    /// Gets the world surface for Typst compiler.
    pub fn world(&self) -> &LspWorld {
        self.graph.world()
    }

    /// Gets the success document.
    pub fn success_doc(&self) -> Option<&TypstDocument> {
        self.graph.snap.success_doc.as_ref()
    }

    /// Converts an LSP position to a Typst position.
    pub fn to_typst_pos(&self, position: LspPosition, src: &Source) -> Option<usize> {
        crate::to_typst_position(position, self.analysis.position_encoding, src)
    }

    /// Converts an LSP position with some offset.
    pub fn to_typst_pos_offset(
        &self,
        source: &Source,
        position: LspPosition,
        shift: usize,
    ) -> Option<usize> {
        let offset = self.to_typst_pos(position, source)?;
        Some(ceil_char_boundary(source.text(), offset + shift))
    }

    /// Converts a Typst offset to an LSP position.
    pub fn to_lsp_pos(&self, typst_offset: usize, src: &Source) -> LspPosition {
        crate::to_lsp_position(typst_offset, self.analysis.position_encoding, src)
    }

    /// Converts an LSP range to a Typst range.
    pub fn to_typst_range(&self, position: LspRange, src: &Source) -> Option<Range<usize>> {
        crate::to_typst_range(position, self.analysis.position_encoding, src)
    }

    /// Converts a Typst range to an LSP range.
    pub fn to_lsp_range(&self, position: Range<usize>, src: &Source) -> LspRange {
        crate::to_lsp_range(position, src, self.analysis.position_encoding)
    }

    /// Converts a Typst range to an LSP range.
    pub fn to_lsp_range_(&self, position: Range<usize>, fid: TypstFileId) -> Option<LspRange> {
        let ext = fid
            .vpath()
            .as_rootless_path_compat()
            .extension()
            .and_then(|ext| ext.to_str());
        // yaml/yml/bib
        if matches!(ext, Some("yaml" | "yml" | "bib")) {
            let bytes = self.file_by_id(fid).ok()?;
            let bytes_len = bytes.len();
            let loc = loc_info(bytes)?;
            // binary search
            let start = find_loc(bytes_len, &loc, position.start, self.position_encoding())?;
            let end = find_loc(bytes_len, &loc, position.end, self.position_encoding())?;
            return Some(LspRange { start, end });
        }

        let source = self.source_by_id(fid).ok()?;

        Some(self.to_lsp_range(position, &source))
    }

    /// Resolves the real path for a file id.
    pub fn path_for_id(&self, id: TypstFileId) -> Result<PathResolution, FileError> {
        self.world().path_for_id(id)
    }

    /// Resolves the uri for a file id.
    pub fn uri_for_id(&self, fid: TypstFileId) -> Result<Url, FileError> {
        self.world().uri_for_id(fid)
    }

    /// Gets file's id by its path
    pub fn file_id_by_path(&self, path: &Path) -> FileResult<TypstFileId> {
        self.world().file_id_by_path(path)
    }

    /// Gets the content of a file by file id.
    pub fn file_by_id(&self, fid: TypstFileId) -> FileResult<Bytes> {
        self.world().file(fid)
    }

    /// Gets the source of a file by file id.
    pub fn source_by_id(&self, fid: TypstFileId) -> FileResult<Source> {
        self.world().source(fid)
    }

    /// Gets the source of a file by file path.
    pub fn source_by_path(&self, path: &Path) -> FileResult<Source> {
        self.source_by_id(self.file_id_by_path(path)?)
    }

    /// Classifies the syntax under a span that can be operated on by IDE
    /// functionality.
    pub fn classify_span<'s>(&self, source: &'s Source, span: Span) -> Option<SyntaxClass<'s>> {
        let node = LinkedNode::new(source.root()).find(span)?;
        let cursor = node.offset() + 1;
        classify_syntax(node, cursor)
    }

    /// Classifies the syntax under position that can be operated on by IDE
    /// functionality. It is preferred to select a decl if it is at the starts
    /// of some mark.
    pub fn classify_for_decl<'s>(
        &self,
        source: &'s Source,
        position: LspPosition,
    ) -> Option<SyntaxClass<'s>> {
        let cursor = self.to_typst_pos_offset(source, position, 1)?;
        let mut node = LinkedNode::new(source.root()).leaf_at_compat(cursor)?;

        // In the case that the cursor is at the end of an identifier.
        // e.g. `f(x|)`, we will select the `x`
        if cursor == node.offset() + 1 && is_mark(node.kind()) {
            let prev_leaf = node.prev_leaf();
            if let Some(prev_leaf) = prev_leaf
                && prev_leaf.range().end == node.offset()
            {
                node = prev_leaf;
            }
        }

        classify_syntax(node, cursor)
    }

    /// Resolves extra font information.
    pub fn font_info(&self, font: typst::text::Font) -> Option<Arc<DataSource>> {
        self.world().font_resolver.describe_font(&font)
    }

    /// Gets the packages other than that in the preview namespace and their
    /// descriptions.
    pub fn non_preview_packages(&self) -> EcoVec<PackageIndexEntry> {
        #[cfg(feature = "local-registry")]
        let it = || {
            crate::package::list_package(
                self.world(),
                crate::package::PackageFilter::ExceptFor(EcoString::inline("preview")),
            )
        };
        #[cfg(not(feature = "local-registry"))]
        let it = || Default::default();
        self.analysis.local_packages.lock().get_or_init(it).clone()
    }

    pub(crate) fn const_eval(rr: ast::Expr<'_>) -> Option<Value> {
        Some(match rr {
            ast::Expr::None(_) => Value::None,
            ast::Expr::Auto(_) => Value::Auto,
            ast::Expr::Bool(v) => Value::Bool(v.get()),
            ast::Expr::Int(v) => Value::Int(v.get()),
            ast::Expr::Float(v) => Value::Float(v.get()),
            ast::Expr::Numeric(v) => Value::numeric(v.get()),
            ast::Expr::Str(v) => Value::Str(v.get().into()),
            _ => return None,
        })
    }

    /// Gets a module by file id.
    pub fn module_by_id(&self, fid: TypstFileId) -> SourceResult<Module> {
        let source = self.source_by_id(fid).at(Span::detached())?;
        self.module_by_src(source)
    }

    /// Gets a module by string.
    pub fn module_by_str(&self, rr: String) -> Option<Module> {
        let src = Source::new(*DETACHED_ENTRY, rr);
        self.module_by_src(src).ok()
    }

    /// Gets (Creates) a module by source.
    pub fn module_by_src(&self, source: Source) -> SourceResult<Module> {
        eval_compat(&self.world(), &source)
    }

    /// Gets a module value from a given source file.
    pub fn module_by_syntax(self: &Arc<Self>, source: &SyntaxNode) -> Option<Value> {
        self.module_term_by_syntax(source, true)
            .and_then(|ty| ty.value())
    }

    /// Gets a module term from a given source file. If `value` is true, it will
    /// prefer to get a value instead of a term.
    pub fn module_term_by_syntax(self: &Arc<Self>, source: &SyntaxNode, value: bool) -> Option<Ty> {
        let (src, scope) = self.analyze_import(source);
        if let Some(scope) = scope {
            return Some(match scope {
                Value::Module(m) if m.file_id().is_some() => {
                    Ty::Builtin(BuiltinTy::Module(Decl::module(m.file_id()?).into()))
                }
                scope => Ty::Value(InsTy::new(scope)),
            });
        }

        match src {
            Some(Value::Str(s)) => {
                let id = resolve_id_by_path(self.world(), source.span().id()?, s.as_str())?;

                Some(if value {
                    Ty::Value(InsTy::new(Value::Module(self.module_by_id(id).ok()?)))
                } else {
                    Ty::Builtin(BuiltinTy::Module(Decl::module(id).into()))
                })
            }
            _ => None,
        }
    }

    /// Gets the expression information of a source file.
    pub(crate) fn expr_stage_by_id(self: &Arc<Self>, fid: TypstFileId) -> Option<ExprInfo> {
        Some(self.expr_stage(&self.source_by_id(fid).ok()?))
    }

    fn previous_expr_component(
        self: &Arc<Self>,
        component: &AnalysisComponent,
        sources: &[Source],
    ) -> Option<FxHashMap<TypstFileId, ExprInfo>> {
        if sources.len() != component.members.len()
            || sources
                .iter()
                .zip(component.members.iter())
                .any(|(source, member)| source.id() != *member)
        {
            return None;
        }
        let is_immutable_preview_pkg = !component.members.is_empty()
            && component
                .members
                .iter()
                .all(|fid| matches!(fid.root(), typst::syntax::VirtualRoot::Package(p) if p.namespace == "preview"));

        // An unresolved site can select a different target even when its
        // source text is unchanged. Every member of an SCC has the same
        // condensation-DAG closure, so one query covers the complete batch.
        // Versioned `@preview` packages are sandboxed from workspace files and
        // still validate source and reachable-export hashes below.
        if !is_immutable_preview_pkg
            && self
                .slot
                .components
                .has_unresolved_dependencies(component.members[0])
        {
            return None;
        }

        // One consistent snapshot of the dependency identities; None means a
        // concurrent merge retracted this owner, and expr_stage retries from
        // the fresh component.
        let deps = self.slot.components.member_dependencies(component)?;

        let mut previous = FxHashMap::default();
        for source in sources {
            let key = Self::expr_history_key(source, component, &deps);
            let info = self.slot.expr_stage.previous(&key)?;
            if info.fid != source.id()
                || info.source.lines().len_bytes() != source.lines().len_bytes()
                || hash128(&info.source) != hash128(source)
            {
                return None;
            }
            previous.insert(source.id(), info);
        }

        // Internal imports are valid because every member source was accepted
        // as one batch above. Only external completed exports need comparison.
        for (&importer, info) in &previous {
            for (&target, old_exports) in &info.imports {
                match self.dependency_admission(importer, target) {
                    DependencyAdmission::SameComponent => {
                        if !previous.contains_key(&target) {
                            return None;
                        }
                    }
                    DependencyAdmission::Reachable => {
                        let current = self.expr_stage_by_id(target)?.exports.clone();
                        if old_exports.size() != current.size()
                            || hash128(old_exports) != hash128(&current)
                        {
                            return None;
                        }
                    }
                    DependencyAdmission::Unresolved => {
                        if !is_immutable_preview_pkg {
                            return None;
                        }
                    }
                    DependencyAdmission::Rejected => {
                        return None;
                    }
                }
            }
        }

        Some(previous)
    }

    /// Builds one member's expression history key from a dependency snapshot
    /// taken while `component` owned its group.
    fn expr_history_key(
        source: &Source,
        component: &AnalysisComponent,
        deps: &FxHashMap<TypstFileId, Vec<TypstFileId>>,
    ) -> u128 {
        hash128(&(source, component.members.as_ref(), &deps[&source.id()]))
    }

    /// Hashes every current expression input that can affect a component's
    /// type results. The component membership is included separately from its
    /// transitive condensation-DAG closure, so a changed SCC partition also
    /// invalidates the batch.
    #[allow(dead_code)]
    fn type_component_fingerprint(
        self: &Arc<Self>,
        component: &AnalysisComponent,
        exprs: &FxHashMap<TypstFileId, ExprInfo>,
    ) -> u128 {
        let inputs: Vec<_> = self
            .slot
            .components
            .reachable_files(component.members[0])
            .into_iter()
            .map(|fid| {
                let hash = exprs
                    .get(&fid)
                    .cloned()
                    .or_else(|| self.expr_stage_by_id(fid))
                    .map(|info| hash128(&info));
                (fid, hash)
            })
            .collect();

        hash128(&(component.members.as_ref(), inputs))
    }

    fn expr_component(
        self: &Arc<Self>,
        component: &Arc<AnalysisComponent>,
    ) -> Arc<FxHashMap<TypstFileId, ExprInfo>> {
        let result = component
            .expr_stage
            .get_or_init(|| {
                let sources: Vec<_> = component
                    .members
                    .iter()
                    .map(|&fid| {
                        self.source_by_id(fid).unwrap_or_else(|err| {
                            panic!(
                                "sealed expression component contains unreadable {fid:?}: {err:?}"
                            )
                        })
                    })
                    .collect();
                if let Some(previous) = self.previous_expr_component(component, &sources) {
                    return Arc::new(previous);
                }

                let mut route = ExprStage::new(self.clone(), sources.iter().cloned());
                let mut result = FxHashMap::default();

                for source in sources {
                    let info = route.analyze(self.clone(), source.clone());
                    result.insert(source.id(), info);
                }

                for (&fid, info) in &result {
                    for imported in info.imports.keys() {
                        match self.slot.components.record_dependency(fid, *imported) {
                            DependencyAdmission::SameComponent
                            | DependencyAdmission::Reachable => {}
                            DependencyAdmission::Unresolved => {
                                crate::log_debug_ct!(
                                    "expression analysis kept unresolved import {fid:?} -> {imported:?} as no-wait"
                                );
                            }
                            DependencyAdmission::Rejected => {
                                log::warn!(
                                    "dependency admission missed import {fid:?} -> {imported:?}; keeping it as no-wait"
                                );
                            }
                        }
                    }
                }

                Arc::new(result)
            })
            .clone();

        // A late dynamic edge can redirect this owner to a fresh SCC while the
        // initializer is running. The old batch is complete, but obsolete —
        // its same-component imports used no-wait fallbacks — so it must
        // never enter revision history. The ownership check, the dependency
        // identity reads, and the batch publication run in one critical
        // section so no merge can interleave between them.
        self.slot.components.commit_current(component, |deps| {
            for info in result.values() {
                let key = Self::expr_history_key(&info.source, component, deps);
                self.slot.expr_stage.publish(key, info.clone());
            }
        });

        result
    }

    /// Gets the expression information of a source file.
    pub(crate) fn expr_stage(self: &Arc<Self>, source: &Source) -> ExprInfo {
        loop {
            let component = self.analysis_component(source.id());
            let result = component
                .expr_stage
                .get()
                .cloned()
                .unwrap_or_else(|| self.expr_component(&component));
            if !component.is_current() {
                continue;
            }

            return component_member("expression", &component, &result, source.id());
        }
    }

    pub(crate) fn external_exports_of(
        self: &Arc<Self>,
        importer: TypstFileId,
        source: &Source,
    ) -> Option<Arc<LazyHash<LexicalScope>>> {
        // Commit the resolved edge before acquiring another component's result
        // slot. A cycle redirects this route to a fresh component, so this
        // obsolete pass uses a no-wait fallback and is retried by expr_stage.
        match self
            .slot
            .components
            .record_dependency(importer, source.id())
        {
            DependencyAdmission::Reachable => Some(self.expr_stage(source).exports.clone()),
            DependencyAdmission::SameComponent => {
                // A dependency discovered by the full pass can merge the route
                // currently being computed. Finish this obsolete batch without
                // reading another owner; expr_stage will retry from the fresh
                // component before publishing or returning it.
                None
            }
            DependencyAdmission::Unresolved => None,
            DependencyAdmission::Rejected => {
                log::warn!(
                    "rejected expression dependency {importer:?} -> {:?}; using empty exports",
                    source.id()
                );
                None
            }
        }
    }

    /// Looks up a scope already verified/computed in the current revision.
    pub(super) fn current_scope_type(&self, scope_id: &ScopeId) -> Option<CachedScopeType> {
        self.slot.scope_types.current(scope_id)
    }

    /// Looks up a scope from an earlier revision for early-cutoff validation.
    pub(super) fn previous_scope_type(&self, scope_id: &ScopeId) -> Option<CachedScopeType> {
        self.slot.scope_types.previous(scope_id)
    }

    /// Publishes or upgrades a verified scope result for the current revision.
    pub(super) fn publish_scope_type(
        &self,
        scope_id: ScopeId,
        entry: CachedScopeType,
    ) -> CachedScopeType {
        self.analysis
            .caches
            .reverse_calls
            .lock()
            .update_scope(&scope_id, entry.info.outgoing_calls.keys().cloned());
        self.slot.scope_types.replace(scope_id, entry)
    }

    /// Marks `fid` as having executed at least one scope miss in this revision.
    /// Returns `true` on the first miss for `fid` so `type_check` stats count
    /// once per file per revision.
    pub(super) fn mark_file_type_checked(&self, fid: TypstFileId) -> bool {
        self.slot.type_checked_files.insert(fid, ()).is_none()
    }

    /// Acquires exclusive in-flight ownership of `scope_id` for the current
    /// revision, or waits cleanly for the owning thread to finish (unless a
    /// wait-for cycle is detected, in which case it returns `CycleFallback`).
    pub(super) fn acquire_in_flight_scope(&self, scope_id: ScopeId) -> InFlightScopeClaim {
        self.slot.in_flight_scopes.acquire(scope_id)
    }

    /// Demands a single scope (`FileScope` or `FuncScope`) on demand using the
    /// per-scope incremental cache with dependency-interface early-cutoff.
    #[allow(dead_code)]
    pub(crate) fn scope_type_check(
        self: &Arc<Self>,
        scope_id: &ScopeId,
        need_fresh_spans: bool,
    ) -> Option<Arc<ScopeTypeInfo>> {
        scope_type_check_cached(self.clone(), scope_id, need_fresh_spans).map(|c| c.info)
    }

    /// Demands ONLY the single scope enclosing `span` (plus its transitive
    /// read-only dependencies via early-cutoff) and returns a lightweight
    /// single-scope [`TypeInfo`] for LSP hover/completion queries.
    pub(crate) fn type_check_scope_at(
        self: &Arc<Self>,
        source: &Source,
        span: Span,
    ) -> Arc<TypeInfo> {
        let component = self.analysis_component(source.id());
        if component.is_current()
            && let Some(result) = component.type_check.get()
            && let Some(ti) = result.get(&source.id())
        {
            return ti.clone();
        }
        let ei = self.expr_stage(source);
        let scope_id = ei.scope_index.scope_at_span(source, span);
        if let Some(cached) = scope_type_check_cached(self.clone(), &scope_id, true) {
            return cached.single_type_info(&ei);
        }
        self.type_check(source)
    }

    /// Gets the full-file compatibility type check information of a source file,
    /// reusing every unchanged scope across revisions via early-cutoff.
    pub(crate) fn type_check(self: &Arc<Self>, source: &Source) -> Arc<TypeInfo> {
        loop {
            let component = self.analysis_component(source.id());
            if let Some(result) = component.type_check.get() {
                if !component.is_current() {
                    continue;
                }
                return component_member("type", &component, result, source.id());
            }

            let exprs = self.expr_component(&component);
            if !component.is_current() {
                continue;
            }

            let mut checked = FxHashMap::default();
            for &fid in component.members.iter().rev() {
                let ei = exprs
                    .get(&fid)
                    .unwrap_or_else(|| panic!("component expression batch is missing {fid:?}"));
                let info = type_check_file_incremental(self.clone(), ei);
                checked.insert(fid, info);
            }
            let result = component
                .type_check
                .get_or_init(|| Arc::new(checked))
                .clone();

            if !component.is_current() {
                continue;
            }

            return component_member("type", &component, &result, source.id());
        }
    }

    /// Gets the lint result of a source file.
    #[typst_macros::time(span = source.root().span())]
    pub(crate) fn lint(self: &Arc<Self>, source: &Source, issues: &KnownIssues) -> LintInfo {
        let ei = self.expr_stage(source);
        let guard = self.query_stat(source.id(), "lint");
        self.slot.lint.compute(hash128(&(&ei, issues)), |_| {
            guard.miss();
            tinymist_lint::lint_file(self.world(), &ei, issues.clone())
        })
    }

    pub(crate) fn type_of_func(self: &Arc<Self>, func: Func) -> Signature {
        crate::log_debug_ct!("convert runtime func {func:?}");
        analyze_signature(self, SignatureTarget::Convert(func)).unwrap()
    }

    pub(crate) fn type_of_value(self: &Arc<Self>, val: &Value) -> Ty {
        crate::log_debug_ct!("convert runtime value {val:?}");

        // todo: check performance on peeking signature source frequently
        let cache_key = val;
        let cached = self
            .analysis
            .caches
            .terms
            .m
            .get(&hash128(&cache_key))
            .and_then(|slot| (cache_key == &slot.1.0).then_some(slot.1.1.clone()));
        if let Some(cached) = cached {
            return cached;
        }

        let res = term_value(val);

        self.analysis
            .caches
            .terms
            .m
            .entry(hash128(&cache_key))
            .or_insert_with(|| (self.lifetime, (cache_key.clone(), res.clone())));

        res
    }

    /// Gets the definition from a source location.
    pub(crate) fn def_of_span(self: &Arc<Self>, source: &Source, span: Span) -> Option<Definition> {
        let syntax = self.classify_span(source, span)?;
        definition(self, source, syntax)
    }

    /// Gets the definition from static analysis.
    ///
    /// Passing a `doc` (compiled result) can help resolve dynamic things, e.g.
    /// label definitions.
    pub(crate) fn def_of_syntax(
        self: &Arc<Self>,
        source: &Source,
        syntax: SyntaxClass,
    ) -> Option<Definition> {
        definition(self, source, syntax)
    }

    /// Gets the definition from static analysis or dynamic analysis.
    ///
    /// Note: while this has best quality in typst, it is expensive.
    /// Use it if you know it is only called `O(1)` times to serve a user LSP
    /// request, e.g. resolve a function definition for `completion`.
    /// Otherwise, use `def_of_syntax`, e.g. resolves all definitions for
    /// package docs.
    pub(crate) fn def_of_syntax_or_dyn(
        self: &Arc<Self>,
        source: &Source,
        syntax: SyntaxClass,
    ) -> Option<Definition> {
        let def = self.def_of_syntax(source, syntax.clone());
        match def.as_ref().map(|d| d.decl.kind()) {
            // todo: DefKind::Function
            Some(DefKind::Reference | DefKind::Module | DefKind::Function) => return def,
            Some(DefKind::Struct | DefKind::Constant | DefKind::Variable) | None => {}
        }

        // Checks that we resolved a high-equality definition.
        let know_ty_well = def
            .as_ref()
            .and_then(|d| self.simplified_type_of_span(d.decl.span()))
            .filter(|ty| !matches!(ty, Ty::Any))
            .is_some();
        if know_ty_well {
            return def;
        }

        // On heavy documents (`compile_ema_ms >= 15 ms`), avoid synchronous
        // `typst::trace` when a static definition is already available.
        if self.analysis.is_heavy_document() && def.is_some() {
            return def;
        }

        let def_ref = def.as_ref();
        let def_name = || Some(def_ref?.name().clone());
        let dyn_def = self
            .analyze_expr(syntax.node())
            .iter()
            .find_map(|(value, _)| {
                let def = Definition::from_value(value.clone(), def_name)?;
                None.or_else(|| {
                    let source = self.source_by_id(def.decl.file_id()?).ok()?;
                    let node = LinkedNode::new(source.root()).find(def.decl.span())?;
                    let def_at_the_span = classify_def_loosely(node)?;
                    self.def_of_span(&source, def_at_the_span.name()?.span())
                })
                .or(Some(def))
            });

        // Uses the dynamic definition or the fallback definition.
        dyn_def.or(def)
    }

    pub(crate) fn simplified_type_of_span(self: &Arc<Self>, span: Span) -> Option<Ty> {
        let source = self.source_by_id(span.id()?).ok()?;
        let (ti, ty) = self.type_of_span_(&source, span)?;
        Some(ti.simplify(ty, false))
    }

    pub(crate) fn type_of_span(self: &Arc<Self>, span: Span) -> Option<Ty> {
        let source = self.source_by_id(span.id()?).ok()?;
        Some(self.type_of_span_(&source, span)?.1)
    }

    pub(crate) fn type_of_span_(
        self: &Arc<Self>,
        source: &Source,
        span: Span,
    ) -> Option<(Arc<TypeInfo>, Ty)> {
        // Fast path: if full-file TypeInfo is already materialized in this
        // revision (e.g. during SCIP/packageDocs), serve in O(1) with zero cloning.
        let component = self.analysis_component(source.id());
        if component.is_current()
            && let Some(result) = component.type_check.get()
            && let Some(ti) = result.get(&source.id())
        {
            let ty = ti.type_of_span(span)?;
            return Some((ti.clone(), ty));
        }

        let ei = self.expr_stage(source);
        let scope_id = ei.scope_index.scope_at_span(source, span);

        // 1. Try cached scope first without forcing span refresh (handles
        //    unchanged files and top-level `FuncScope` decl spans with 0 work!).
        if let Some(cached) = scope_type_check_cached(self.clone(), &scope_id, false) {
            if let Some(ty) = cached.info.type_of_span(span) {
                return Some((cached.single_type_info(&ei), ty));
            }
            if let ScopeTypeResult::Func { sig, .. } = &cached.info.result
                && ei
                    .scope_index
                    .scopes
                    .get(&scope_id)
                    .and_then(|b| b.decl.as_ref())
                    .is_some_and(|d| d.span() == span)
            {
                return Some((cached.single_type_info(&ei), sig.clone()));
            }
        }

        // 2. Refresh ONLY this single scope if spans shifted after an edit.
        if let Some(cached) = scope_type_check_cached(self.clone(), &scope_id, true)
            && let Some(ty) = cached.info.type_of_span(span)
        {
            return Some((cached.single_type_info(&ei), ty));
        }

        // 3. Fallback for spans not contained in the resolved scope mapping.
        let ti = self.type_check(source);
        let ty = ti.type_of_span(span)?;
        Some((ti, ty))
    }

    pub(crate) fn post_type_of_node(self: &Arc<Self>, node: LinkedNode) -> Option<Ty> {
        let id = node.span().id()?;
        let source = self.source_by_id(id).ok()?;
        let ei = self.expr_stage(&source);
        let scope_id = ei.scope_index.scope_at_span(&source, node.span());
        let ty_chk = scope_type_check_cached(self.clone(), &scope_id, true)
            .map(|c| c.single_type_info(&ei))
            .unwrap_or_else(|| self.type_check(&source));

        let span_ty = ty_chk.type_of_span(node.span());
        let raw_ty =
            post_type_check(self.clone(), &ty_chk, node.clone()).or_else(|| span_ty.clone())?;
        let simplified = ty_chk.simplify(raw_ty.clone(), false);
        let overlay_source = span_ty.as_ref().unwrap_or(&raw_ty);
        let witnessed = apply_concrete_witness_overlay(
            self,
            &ei,
            &scope_id,
            &ty_chk,
            &node,
            overlay_source,
            simplified,
        );
        Some(apply_introspector_witness_overlay(
            self,
            &node,
            &ei,
            &ty_chk,
            witnessed,
        ))
    }

    /// Returns cached runtime facts (`State`, `Metadata`, `Labels`) extracted
    /// from the latest successful `TypstDocument::introspector()`.
    ///
    /// - When a compiled `success_doc` is present, extracts at most once per
    ///   document identity (`< 0.5 ms`, 0 extra compiles, 0 `comemo` pollution).
    /// - When `success_doc` is temporarily absent (e.g. broken syntax during
    ///   active typing), returns the stale-while-revalidate snapshot in O(1).
    pub(crate) fn introspector_facts(&self) -> Option<Arc<IntrospectorFacts>> {
        if let Some(doc) = self.success_doc() {
            let doc_ptr = match doc {
                TypstDocument::Paged(d) => Arc::as_ptr(d) as usize,
                TypstDocument::Html(d) => Arc::as_ptr(d) as usize,
            };
            {
                let guard = self.analysis.caches.introspector_facts.lock();
                if let Some((cached_ptr, facts)) = guard.as_ref()
                    && *cached_ptr == doc_ptr
                {
                    return Some(facts.clone());
                }
            }
            let extracted = Arc::new(extract_introspector_facts(self.world(), doc));
            *self.analysis.caches.introspector_facts.lock() = Some((doc_ptr, extracted.clone()));
            return Some(extracted);
        }
        self.analysis
            .caches
            .introspector_facts
            .lock()
            .as_ref()
            .map(|(_, facts)| facts.clone())
    }

    /// Lightweight AST-only `<label>` + literal `#bibliography("...")` fallback
    /// used when no compiled `TypstDocument` is available (`syntaxOnly` mode or
    /// brand-new uncompiled documents).
    pub(crate) fn static_labels_and_bib(self: &Arc<Self>, current_fid: TypstFileId) -> (Vec<DynLabel>, usize) {
        use typst::foundations::Label;
        use typst::syntax::{SyntaxKind, ast};

        const MAX_FILES: usize = 64;
        let mut queue: Vec<TypstFileId> = Vec::new();
        let mut visited: HashSet<TypstFileId> = HashSet::new();

        let main_fid = self.world().main();
        for fid in [current_fid, main_fid] {
            if visited.insert(fid) {
                queue.push(fid);
            }
        }

        let mut labels: Vec<DynLabel> = Vec::new();
        let mut seen_labels: HashSet<EcoString> = HashSet::new();
        let mut bib_files: Vec<(TypstFileId, Bytes)> = Vec::new();
        let mut seen_bib_fids: HashSet<TypstFileId> = HashSet::new();

        let mut idx = 0usize;
        while idx < queue.len() && idx < MAX_FILES {
            let fid = queue[idx];
            idx += 1;
            let Ok(source) = self.source_by_id(fid) else {
                continue;
            };
            let ei = self.expr_stage(&source);
            for &imp_fid in ei.imports.keys() {
                if visited.len() < MAX_FILES && visited.insert(imp_fid) {
                    queue.push(imp_fid);
                }
            }

            // Iterative AST walk for `<label>`, `#include "..."`, and `#bibliography("...")`.
            let mut stack = vec![source.root()];
            while let Some(node) = stack.pop() {
                match node.kind() {
                    SyntaxKind::Label => {
                        if let Some(lbl) = node.cast::<ast::Label>() {
                            let name: EcoString = lbl.get().into();
                            if !name.is_empty()
                                && seen_labels.insert(name.clone())
                                && let Some(valid) = Label::new(typst::utils::PicoStr::intern(name.as_str()))
                            {
                                labels.push(DynLabel {
                                    label: valid,
                                    label_desc: Some("label".into()),
                                    detail: Some(eco_format!("<{name}>")),
                                    bib_title: None,
                                });
                            }
                        }
                    }
                    SyntaxKind::ModuleInclude => {
                        if let Some(inc) = node.cast::<ast::ModuleInclude>()
                            && let ast::Expr::Str(s) = inc.source()
                            && let Some(inc_fid) =
                                resolve_id_by_path(self.world(), fid, &s.get())
                            && visited.len() < MAX_FILES
                            && visited.insert(inc_fid)
                        {
                            queue.push(inc_fid);
                        }
                    }
                    SyntaxKind::FuncCall => {
                        if let Some(call) = node.cast::<ast::FuncCall>()
                            && let ast::Expr::Ident(callee) = call.callee()
                            && callee.as_str() == "bibliography"
                        {
                            for arg in call.args().items() {
                                if let ast::Arg::Pos(expr) = arg {
                                    let mut paths: Vec<EcoString> = Vec::new();
                                    match expr {
                                        ast::Expr::Str(s) => paths.push(s.get()),
                                        ast::Expr::Array(arr) => {
                                            for item in arr.items() {
                                                if let ast::ArrayItem::Pos(ast::Expr::Str(s)) =
                                                    item
                                                {
                                                    paths.push(s.get());
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                    for bib_path in paths {
                                        if let Some(bib_fid) =
                                            resolve_id_by_path(self.world(), fid, &bib_path)
                                            && seen_bib_fids.insert(bib_fid)
                                            && let Ok(bytes) = self.world().file(bib_fid)
                                        {
                                            bib_files.push((bib_fid, bytes));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
                for child in node.children() {
                    stack.push(child);
                }
            }
        }

        let split = labels.len();

        if !bib_files.is_empty() {
            let csl_style = StyleChain::default()
                .get_cloned(BibliographyElem::style)
                .derived;
            if let Some(info) = bib_info(csl_style, bib_files.into_iter()) {
                for (key, entry) in &info.entries {
                    if let Some(valid) = Label::new(typst::utils::PicoStr::intern(key.as_str())) {
                        let title: Option<EcoString> = entry
                            .raw_entry
                            .as_ref()
                            .and_then(|e| e.title())
                            .map(|t| t.value.to_string().into());
                        labels.push(DynLabel {
                            label: valid,
                            label_desc: title.clone(),
                            detail: title.clone(),
                            bib_title: title,
                        });
                    }
                }
            }
        }

        (labels, split)
    }

    /// Returns the Layer 2 observed concrete witness for a function parameter
    /// declaration (strictly read-only, never mutating Layer 1 signatures).
    pub(crate) fn observed_witness_for_decl(
        self: &Arc<Self>,
        decl: &tinymist_analysis::syntax::DeclExpr,
    ) -> Option<Ty> {
        let fid = decl.file_id()?;
        let source = self.source_by_id(fid).ok()?;
        observed_witness_for_param(self, &source, decl)
    }

    pub(crate) fn sig_of_def(self: &Arc<Self>, def: Definition) -> Option<Signature> {
        crate::log_debug_ct!("check definition func {def:?}");
        let source = def.decl.file_id().and_then(|id| self.source_by_id(id).ok());
        analyze_signature(self, SignatureTarget::Def(source, def))
    }

    pub(crate) fn def_docs(self: &Arc<Self>, def: &Definition) -> Option<DefDocs> {
        match def.decl.kind() {
            DefKind::Function => {
                let sig = self.sig_of_def(def.clone())?;
                let docs = crate::docs::sig_docs(self, &sig)?;
                Some(DefDocs::Function(Box::new(docs)))
            }
            DefKind::Struct | DefKind::Constant | DefKind::Variable => {
                let docs = crate::docs::var_docs(self, def.decl.span())?;
                Some(DefDocs::Variable(docs))
            }
            DefKind::Module => {
                let ei = self.expr_stage_by_id(def.decl.file_id()?)?;
                Some(DefDocs::Module(TidyModuleDocs {
                    docs: ei.module_docstring.docs.clone().unwrap_or_default(),
                }))
            }
            DefKind::Reference => None,
        }
    }

    pub(crate) fn sig_of_type(self: &Arc<Self>, ti: &TypeInfo, ty: Ty) -> Option<Signature> {
        super::sig_of_type(self, ti, ty)
    }

    pub(crate) fn sig_of_type_or_dyn(
        self: &Arc<Self>,
        ti: &TypeInfo,
        callee_ty: Ty,
        callee: &SyntaxNode,
    ) -> Option<Signature> {
        self.sig_of_type(ti, callee_ty).or_else(|| {
            self.analyze_expr(callee).iter().find_map(|(value, _)| {
                let Value::Func(callee) = value else {
                    return None;
                };

                // Converts with cache
                analyze_signature(self, SignatureTarget::Runtime(callee.clone()))
            })
        })
    }

    /// Try to find imported target from the current source file.
    /// This function will try to resolves target statically.
    ///
    /// ## Returns
    /// The first value is the resolved source.
    /// The second value is the resolved scope.
    pub fn analyze_import(&self, source: &SyntaxNode) -> (Option<Value>, Option<Value>) {
        if let Some(v) = source.cast::<ast::Expr>().and_then(Self::const_eval) {
            return (Some(v), None);
        }
        let token = &self.analysis.workers.import;
        token.enter(|| analyze_import_(self.world(), source))
    }

    /// Try to load a module from the current source file.
    pub fn analyze_expr(&self, source: &SyntaxNode) -> EcoVec<(Value, Option<Styles>)> {
        let token = &self.analysis.workers.expression;
        let t0 = std::time::Instant::now();
        let res = token.enter(|| analyze_expr_(self.world(), source));
        if !typst_shim::is_syntax_only() {
            self.analysis.record_trace_duration(t0.elapsed());
        }
        res
    }

    /// Get bib info of a source file.
    pub fn analyze_bib(&self, introspector: &dyn Introspector) -> Option<Arc<BibInfo>> {
        let world = self.world();
        let world = (world as &dyn World).track();

        analyze_bib(world, introspector.track())
    }

    /// Describe the item under the cursor.
    ///
    /// Passing a `document` (from a previous compilation) is optional, but
    /// enhances the autocompletions. Label completions, for instance, are
    /// only generated when the document is available.
    pub fn tooltip(&self, source: &Source, cursor: usize) -> Option<Tooltip> {
        let token = &self.analysis.workers.tooltip;
        let t0 = std::time::Instant::now();
        let res = token.enter(|| tooltip_(self.world(), source, cursor));
        if !typst_shim::is_syntax_only() {
            self.analysis.record_trace_duration(t0.elapsed());
        }
        res
    }

    /// Get the manifest of a package by file id.
    pub fn get_manifest(&self, toml_id: TypstFileId) -> StrResult<PackageManifest> {
        crate::package::get_manifest(self.world(), toml_id)
    }

    /// Compute the signature of a function.
    pub fn compute_signature(
        self: &Arc<Self>,
        func: SignatureTarget,
        compute: impl FnOnce(&Arc<Self>) -> Option<Signature> + Send + Sync + 'static,
    ) -> Option<Signature> {
        let res = match func {
            SignatureTarget::Def(src, def) => self
                .analysis
                .caches
                .def_signatures
                .entry(hash128(&(src, def.clone())), self.lifetime),
            SignatureTarget::SyntaxFast(source, span) => {
                let cache_key = (source, span, true);
                self.analysis
                    .caches
                    .static_signatures
                    .entry(hash128(&cache_key), self.lifetime)
            }
            SignatureTarget::Syntax(source, span) => {
                let cache_key = (source, span);
                self.analysis
                    .caches
                    .static_signatures
                    .entry(hash128(&cache_key), self.lifetime)
            }
            SignatureTarget::Convert(rt) => self
                .analysis
                .caches
                .signatures
                .entry(hash128(&(&rt, true)), self.lifetime),
            SignatureTarget::Runtime(rt) => self
                .analysis
                .caches
                .signatures
                .entry(hash128(&rt), self.lifetime),
        };
        if let Some(cached) = res.get() {
            return cached.clone();
        }
        if rayon::current_thread_index().is_some() {
            let val = compute(self);
            let _ = res.set(val.clone());
            return val;
        }
        res.get_or_init(|| compute(self)).clone()
    }

    pub(crate) fn compute_docstring(
        self: &Arc<Self>,
        fid: TypstFileId,
        docs: String,
        kind: DefKind,
    ) -> Option<Arc<DocString>> {
        let res = self
            .analysis
            .caches
            .docstrings
            .entry(hash128(&(fid, &docs, kind)), self.lifetime);
        if let Some(cached) = res.get() {
            return cached.clone();
        }
        if rayon::current_thread_index().is_some() {
            let val =
                crate::syntax::docs::do_compute_docstring(self, fid, docs, kind).map(Arc::new);
            let _ = res.set(val.clone());
            return val;
        }
        res.get_or_init(|| {
            crate::syntax::docs::do_compute_docstring(self, fid, docs, kind).map(Arc::new)
        })
        .clone()
    }

    /// Remove html tags from markup content if necessary.
    pub fn remove_html(&self, markup: EcoString) -> EcoString {
        if !self.analysis.remove_html {
            return markup;
        }

        static REMOVE_HTML_COMMENT_REGEX: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r#"<!--[\s\S]*?-->"#).unwrap());
        REMOVE_HTML_COMMENT_REGEX
            .replace_all(&markup, "")
            .trim()
            .into()
    }

    pub(super) fn query_stat(&self, id: TypstFileId, query: &'static str) -> QueryStatGuard {
        self.analysis.stats.stat(Some(id), query)
    }

    /// Starts statistics collection for a full expression analysis.
    pub(super) fn expr_stage_stat(&self, id: TypstFileId) -> QueryStatGuard {
        self.query_stat(id, "expr_stage")
    }

    /// Check on a module before really needing them. But we likely use them
    /// after a while.
    pub(crate) fn prefetch_type_check(self: &Arc<Self>, _fid: TypstFileId) {
        // crate::log_debug_ct!("prefetch type check {fid:?}");
        // let this = self.clone();
        // rayon::spawn(move || {
        //     let Some(source) = this.world().source(fid).ok() else {
        //         return;
        //     };
        //     this.type_check(&source);
        //     // crate::log_debug_ct!("prefetch type check end {fid:?}");
        // });
    }

    pub(crate) fn preload_expr_stages<I>(self: Arc<Self>, files: I)
    where
        I: IntoIterator<Item = TypstFileId>,
    {
        let files: Vec<_> = files.into_iter().collect();
        let load = |fid: &TypstFileId| {
            crate::log_debug_ct!("preload expr_stage {fid:?}");
            let Some(source) = self.source_by_id(*fid).ok() else {
                return;
            };
            self.expr_stage(&source);
        };
        if rayon::current_thread_index().is_none() {
            files.par_iter().for_each(load);
        } else {
            files.iter().for_each(load);
        }
    }

    pub(crate) fn preload_package(self: Arc<Self>, entry_point: TypstFileId) {
        crate::log_debug_ct!("preload package start {entry_point:?}");

        #[derive(Clone)]
        struct Preloader {
            shared: Arc<SharedContext>,
            analyzed: Arc<Mutex<HashSet<TypstFileId>>>,
        }

        impl Preloader {
            fn work(&self, fid: TypstFileId) {
                crate::log_debug_ct!("preload package {fid:?}");
                let Some(source) = self.shared.source_by_id(fid).ok() else {
                    return;
                };
                let exprs = self.shared.expr_stage(&source);
                self.shared.type_check(&source);
                exprs.imports.iter().for_each(|(fid, _)| {
                    if !self.analyzed.lock().insert(*fid) {
                        return;
                    }
                    self.work(*fid);
                })
            }
        }

        let preloader = Preloader {
            shared: self,
            analyzed: Arc::new(Mutex::new(HashSet::from([entry_point]))),
        };

        preloader.work(entry_point);
    }
}

// Needed by recursive computation
type DeferredCompute<T> = Arc<OnceLock<T>>;

#[derive(Clone)]
struct IncrCacheMap<K, V> {
    revision: usize,
    global: Arc<Mutex<FxDashMap<K, (usize, V)>>>,
    prev: Arc<Mutex<FxHashMap<K, DeferredCompute<V>>>>,
    next: Arc<Mutex<FxHashMap<K, DeferredCompute<V>>>>,
}

impl<K: Eq + Hash, V> Default for IncrCacheMap<K, V> {
    fn default() -> Self {
        Self {
            revision: 0,
            global: Arc::default(),
            prev: Arc::default(),
            next: Arc::default(),
        }
    }
}

impl<K, V> IncrCacheMap<K, V> {
    /// Returns only a completed value from an earlier revision.
    fn previous(&self, key: &K) -> Option<V>
    where
        K: Clone + Eq + Hash,
        V: Clone,
    {
        let prev = self.prev.lock().get(key).cloned();
        let prev = prev.and_then(|prev| prev.get().cloned());
        prev.or_else(|| {
            let global = self.global.lock();
            global
                .get(key)
                .filter(|global| global.0 <= self.revision)
                .map(|global| global.1.clone())
        })
    }

    /// Returns a value already computed or verified in the current revision.
    fn current(&self, key: &K) -> Option<V>
    where
        K: Eq + Hash,
        V: Clone,
    {
        let next = self.next.lock().get(key).cloned();
        next.and_then(|slot| slot.get().cloned())
    }

    /// Publishes or replaces a completed value for the current revision (used
    /// when upgrading an early-cutoff scope entry with freshly computed spans).
    fn replace(&self, key: K, value: V) -> V
    where
        K: Clone + Eq + Hash,
        V: Clone,
    {
        let slot = DeferredCompute::default();
        let _ = slot.get_or_init(|| value.clone());
        self.next.lock().insert(key.clone(), slot);
        let global = self.global.lock();
        global.insert(key, (self.revision, value.clone()));
        value
    }

    /// Publishes a completed value for this revision.
    fn publish(&self, key: K, value: V) -> V
    where
        K: Clone + Eq + Hash,
        V: Clone,
    {
        let next = self.next.lock().entry(key.clone()).or_default().clone();
        next.get_or_init(|| {
            self.publish_global(key, value.clone());
            value
        })
        .clone()
    }

    fn compute(&self, key: K, compute: impl FnOnce(Option<V>) -> V) -> V
    where
        K: Clone + Eq + Hash,
        V: Clone,
    {
        let next = self.next.lock().entry(key.clone()).or_default().clone();

        next.get_or_init(|| self.compute_and_publish(key, compute))
            .clone()
    }

    fn compute_and_publish(&self, key: K, compute: impl FnOnce(Option<V>) -> V) -> V
    where
        K: Clone + Eq + Hash,
        V: Clone,
    {
        let res = compute(self.previous(&key));
        self.publish_global(key, res.clone());
        res
    }

    fn publish_global(&self, key: K, value: V)
    where
        K: Clone + Eq + Hash,
        V: Clone,
    {
        let global = self.global.lock();
        let entry = global.entry(key);
        use dashmap::mapref::entry::Entry;
        match entry {
            Entry::Occupied(mut entry) => {
                let (revision, _) = entry.get();
                if *revision < self.revision {
                    entry.insert((self.revision, value));
                }
            }
            Entry::Vacant(entry) => {
                entry.insert((self.revision, value));
            }
        }
    }

    fn crawl(&self, revision: usize) -> Self {
        Self {
            revision,
            prev: self.next.clone(),
            global: self.global.clone(),
            next: Default::default(),
        }
    }
}

#[cfg(test)]
mod incr_cache_tests {
    use super::IncrCacheMap;

    #[test]
    fn panicked_initializer_leaves_slot_empty() {
        let cache = IncrCacheMap::<u8, u8>::default();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            cache.compute(1, |_| panic!("test panic"))
        }));

        assert!(result.is_err());
        assert_eq!(cache.compute(1, |_| 2), 2);
    }

    #[test]
    fn older_revision_does_not_read_newer_global_value() {
        let cache = IncrCacheMap::<u8, u8>::default();
        let newer = cache.crawl(2);
        assert_eq!(newer.compute(1, |_| 20), 20);

        let older = cache.crawl(1);
        assert_eq!(
            older.compute(1, |prev| {
                assert_eq!(prev, None);
                10
            }),
            10
        );
        assert_eq!(
            older.compute(1, |_| panic!("completed value must be reused")),
            10
        );
    }
}

#[derive(Clone)]
struct CacheMap<T> {
    m: Arc<FxDashMap<u128, (u64, T)>>,
    // pub alloc: AllocStats,
}

impl<T> Default for CacheMap<T> {
    fn default() -> Self {
        Self {
            m: Default::default(),
            // alloc: Default::default(),
        }
    }
}

impl<T> CacheMap<T> {
    fn clear(&self) {
        self.m.clear();
    }

    fn retain(&self, mut f: impl FnMut(&mut (u64, T)) -> bool) {
        self.m.retain(|_k, v| f(v));
    }
}

impl<T: Default + Clone> CacheMap<T> {
    fn entry(&self, key: u128, lifetime: u64) -> T {
        let entry = self.m.entry(key);
        let entry = entry.or_insert_with(|| (lifetime, T::default()));
        entry.1.clone()
    }
}

/// Shared workers to limit resource usage
#[derive(Default)]
pub struct AnalysisGlobalWorkers {
    /// A possible long running import dynamic analysis task
    import: RateLimiter,
    /// A possible long running expression dynamic analysis task
    expression: RateLimiter,
    /// A possible long running tooltip dynamic analysis task
    tooltip: RateLimiter,
}

/// A global (compiler server spanned) cache for all level of analysis results
/// of a module.
#[derive(Default, Clone)]
pub struct AnalysisGlobalCaches {
    lifetime: Arc<AtomicU64>,
    clear_lifetime: Arc<AtomicU64>,
    def_signatures: CacheMap<DeferredCompute<Option<Signature>>>,
    static_signatures: CacheMap<DeferredCompute<Option<Signature>>>,
    signatures: CacheMap<DeferredCompute<Option<Signature>>>,
    docstrings: CacheMap<DeferredCompute<Option<Arc<DocString>>>>,
    terms: CacheMap<(Value, Ty)>,
    /// Incrementally delta-updated reverse call index (`callee -> caller scopes`).
    pub(crate) reverse_calls: Arc<Mutex<ReverseCallIndex>>,
    /// Cached Layer 2 concrete parameter witnesses keyed by callee `ScopeId`.
    pub(crate) callee_witnesses: Arc<CalleeWitnessCache>,
    /// Stale-while-revalidate runtime facts extracted once per compiled
    /// `TypstDocument::introspector()` (0 extra compiles, 0 comemo pollution).
    pub(crate) introspector_facts: Arc<Mutex<Option<(usize, Arc<IntrospectorFacts>)>>>,
    /// Exponential moving average of main compilation duration in microseconds.
    pub(crate) compile_ema_us: Arc<AtomicU64>,
    /// Exponential moving average of `typst::trace` duration in microseconds.
    pub(crate) trace_ema_us: Arc<AtomicU64>,
}

/// A local (lsp request spanned) cache for all level of analysis results of a
/// module.
///
/// You should not hold it across requests, because input like source code may
/// change.
#[derive(Default)]
pub struct AnalysisLocalCaches {
    modules: HashMap<TypstFileId, ModuleAnalysisLocalCache>,
    completion_files: OnceLock<Vec<TypstFileId>>,
    root_files: OnceLock<Vec<TypstFileId>>,
    module_deps: OnceLock<HashMap<TypstFileId, ModuleDependency>>,
}

/// A local cache for module-level analysis results of a module.
///
/// You should not hold it across requests, because input like source code may
/// change.
#[derive(Default)]
pub struct ModuleAnalysisLocalCache {
    expr_stage: OnceLock<ExprInfo>,
    type_check: OnceLock<Arc<TypeInfo>>,
}

/// A revision-managed (per input change) cache for all level of analysis
/// results of a module.
#[derive(Default)]
pub struct AnalysisRevCache {
    default_slot: AnalysisRevSlot,
    manager: RevisionManager<AnalysisRevSlot>,
}

impl RevisionManagerLike for AnalysisRevCache {
    fn gc(&mut self, rev: usize) {
        self.manager.gc(rev);

        // todo: the following code are time consuming.
        {
            let mut max_ei = FxHashMap::default();
            let es = self.default_slot.expr_stage.global.lock();
            for r in es.iter() {
                let rev: &mut usize = max_ei.entry(r.1.fid).or_default();
                *rev = (*rev).max(r.1.revision);
            }
            es.retain(|_, r| r.1.revision == *max_ei.get(&r.1.fid).unwrap_or(&0));
        }

        {
            let mut max_ti = FxHashMap::default();
            let ts = self.default_slot.type_check.global.lock();
            for r in ts.iter() {
                let rev: &mut usize = max_ti.entry(r.1.fid).or_default();
                *rev = (*rev).max(r.1.revision);
            }
            ts.retain(|_, r| r.1.revision == *max_ti.get(&r.1.fid).unwrap_or(&0));
        }

        {
            let mut max_li = FxHashMap::default();
            let ts = self.default_slot.lint.global.lock();
            for r in ts.iter() {
                let rev: &mut usize = max_li.entry(r.1.fid).or_default();
                *rev = (*rev).max(r.1.revision);
            }
            ts.retain(|_, r| r.1.revision == *max_li.get(&r.1.fid).unwrap_or(&0));
        }
    }
}

impl AnalysisRevCache {
    fn clear(&mut self) {
        self.manager.clear();
        self.default_slot = Default::default();
    }

    /// Find the last revision slot by revision number.
    fn find_revision(
        &mut self,
        revision: NonZeroUsize,
        lg: &AnalysisRevLock,
    ) -> Arc<RevisionSlot<AnalysisRevSlot>> {
        lg.inner.access(revision);
        self.manager.find_revision(revision, |slot_base| {
            log::debug!("analysis revision {} is created", revision.get());
            slot_base
                .map(|slot| slot.data.crawl(revision.get()))
                .unwrap_or_else(|| self.default_slot.crawl(revision.get()))
        })
    }
}

/// A lock for revision.
pub struct AnalysisRevLock {
    inner: RevisionLock,
    tokens: Option<SemanticTokenContext>,
    grid: Arc<Mutex<AnalysisRevCache>>,
}

impl Drop for AnalysisRevLock {
    fn drop(&mut self) {
        let mut mu = self.grid.lock();
        let gc_revision = mu.manager.unlock(&mut self.inner);

        if let Some(gc_revision) = gc_revision {
            let grid = self.grid.clone();
            rayon::spawn(move || {
                grid.lock().gc(gc_revision);
            });
        }
    }
}

/// Completion slot shared between the thread computing a `ScopeId` and any
/// concurrent threads waiting on its result.
struct InFlightScopeSlot {
    state: std::sync::Mutex<Option<Option<Arc<ScopeTypeInfo>>>>,
    cv: std::sync::Condvar,
}

impl InFlightScopeSlot {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(None),
            cv: std::sync::Condvar::new(),
        }
    }

    fn resolve(&self, result: Option<Arc<ScopeTypeInfo>>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(result);
        self.cv.notify_all();
    }

    fn wait(&self) -> Option<Arc<ScopeTypeInfo>> {
        // If we are on a Rayon worker thread, yield to Rayon's work-stealer
        // first so any nested `par_iter` latch owned by the scope's computing
        // thread can make progress instead of deadlocking on an OS condvar.
        if rayon::current_thread_index().is_some() {
            for _ in 0..32 {
                {
                    let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(res) = guard.as_ref() {
                        return res.clone();
                    }
                }
                if matches!(rayon::yield_now(), Some(rayon::Yield::Idle) | None) {
                    break;
                }
            }
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while guard.is_none() {
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                // Break any hidden cross-runtime (e.g. Rayon latch <-> Condvar)
                // wait cycle cleanly by falling back to local computation.
                return None;
            };
            let (next_guard, timeout) = self
                .cv
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
            if timeout.timed_out() && guard.is_none() {
                return None;
            }
        }
        guard.clone().flatten()
    }
}

#[derive(Default)]
struct InFlightScopeTable {
    computing: FxHashMap<ScopeId, (std::thread::ThreadId, Arc<InFlightScopeSlot>)>,
    /// Functional wait-for graph (`waiter -> owner`), strictly acyclic.
    waiting_on: FxHashMap<std::thread::ThreadId, std::thread::ThreadId>,
}

/// Deadlock-free revision-local coordinator deduplicating concurrent per-scope
/// type checks across Rayon workers and LSP threads.
#[derive(Default)]
struct InFlightScopeCoordinator {
    table: Arc<std::sync::Mutex<InFlightScopeTable>>,
}

pub(super) enum InFlightScopeClaim {
    /// Current thread owns computation of `scope_id`; drop/complete wakes waiters.
    Claimed(InFlightScopeGuard),
    /// Current thread waited for another thread and received its published result
    /// (or `None` if the owner could not publish due to an outer cycle).
    Waited(Option<Arc<ScopeTypeInfo>>),
    /// Waiting would create a wait-for cycle (mutual recursion across threads);
    /// caller must compute locally without blocking.
    CycleFallback,
}

pub(super) struct InFlightScopeGuard {
    table: Arc<std::sync::Mutex<InFlightScopeTable>>,
    scope_id: ScopeId,
    slot: Arc<InFlightScopeSlot>,
    completed: bool,
}

impl InFlightScopeGuard {
    pub(super) fn complete(mut self, result: Option<Arc<ScopeTypeInfo>>) {
        self.completed = true;
        {
            let mut table = self.table.lock().unwrap_or_else(|e| e.into_inner());
            table.computing.remove(&self.scope_id);
        }
        self.slot.resolve(result);
    }
}

impl Drop for InFlightScopeGuard {
    fn drop(&mut self) {
        if !self.completed {
            {
                let mut table = self.table.lock().unwrap_or_else(|e| e.into_inner());
                table.computing.remove(&self.scope_id);
            }
            self.slot.resolve(None);
        }
    }
}

impl InFlightScopeCoordinator {
    fn acquire(&self, scope_id: ScopeId) -> InFlightScopeClaim {
        let me = std::thread::current().id();
        let wait_slot = {
            let mut table = self.table.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((owner, slot)) = table.computing.get(&scope_id).cloned() {
                // Acyclicity check on functional wait-for graph: follow `owner -> ...`.
                let mut cur = owner;
                let mut is_cycle = cur == me;
                while !is_cycle {
                    if let Some(&next) = table.waiting_on.get(&cur) {
                        if next == me {
                            is_cycle = true;
                        } else {
                            cur = next;
                        }
                    } else {
                        break;
                    }
                }
                if is_cycle {
                    return InFlightScopeClaim::CycleFallback;
                }
                table.waiting_on.insert(me, owner);
                slot
            } else {
                let slot = Arc::new(InFlightScopeSlot::new());
                table.computing.insert(scope_id.clone(), (me, slot.clone()));
                return InFlightScopeClaim::Claimed(InFlightScopeGuard {
                    table: self.table.clone(),
                    scope_id,
                    slot,
                    completed: false,
                });
            }
        };

        let waited = wait_slot.wait();
        {
            let mut table = self.table.lock().unwrap_or_else(|e| e.into_inner());
            table.waiting_on.remove(&me);
        }
        InFlightScopeClaim::Waited(waited)
    }
}

#[derive(Default)]
struct AnalysisRevSlot {
    revision: usize,
    components: ComponentCoordinator,
    expr_stage: IncrCacheMap<u128, ExprInfo>,
    #[allow(dead_code)]
    type_check: IncrCacheMap<u128, Arc<TypeInfo>>,
    scope_types: IncrCacheMap<ScopeId, CachedScopeType>,
    in_flight_scopes: InFlightScopeCoordinator,
    type_checked_files: FxDashMap<TypstFileId, ()>,
    lint: IncrCacheMap<u128, LintInfo>,
}

impl AnalysisRevSlot {
    fn crawl(&self, revision: usize) -> Self {
        Self {
            revision,
            // Import membership and all in-flight ownership are revision-local.
            components: ComponentCoordinator::default(),
            expr_stage: self.expr_stage.crawl(revision),
            type_check: self.type_check.crawl(revision),
            scope_types: self.scope_types.crawl(revision),
            in_flight_scopes: InFlightScopeCoordinator::default(),
            type_checked_files: FxDashMap::default(),
            lint: self.lint.crawl(revision),
        }
    }
}

impl Drop for AnalysisRevSlot {
    fn drop(&mut self) {
        log::debug!("analysis revision {} is dropped", self.revision);
    }
}

fn ceil_char_boundary(text: &str, mut cursor: usize) -> usize {
    // while is not char boundary, move cursor to right
    while cursor < text.len() && !text.is_char_boundary(cursor) {
        cursor += 1;
    }

    cursor.min(text.len())
}

#[typst_macros::time]
#[comemo::memoize]
fn analyze_bib(
    world: Tracked<dyn World + '_>,
    introspector: Tracked<dyn Introspector + '_>,
) -> Option<Arc<BibInfo>> {
    let bib_elems = introspector.query(&BibliographyElem::ELEM.select());
    let bib_elem = bib_elems.iter().next()?.to_packed::<BibliographyElem>()?;

    // todo: it doesn't respect the style chain which can be get from
    // `analyze_expr`
    let csl_style = bib_elem.style.get_cloned(StyleChain::default()).derived;

    let Value::Array(paths) = bib_elem.sources.clone().into_value() else {
        return None;
    };
    let elem_fid = bib_elem.span().id()?;
    let files = paths
        .into_iter()
        .flat_map(|path| path.cast().ok())
        .flat_map(|bib_path: EcoString| {
            let bib_fid = resolve_id_by_path(world.deref(), elem_fid, &bib_path)?;
            Some((bib_fid, world.file(bib_fid).ok()?))
        });

    bib_info(csl_style, files)
}

#[comemo::memoize]
fn loc_info(bytes: Bytes) -> Option<EcoVec<(usize, String)>> {
    let mut loc = EcoVec::new();
    let mut offset = 0;
    for line in bytes.split(|byte| *byte == b'\n') {
        loc.push((offset, String::from_utf8(line.to_owned()).ok()?));
        offset += line.len() + 1;
    }
    Some(loc)
}

fn find_loc(
    len: usize,
    loc: &EcoVec<(usize, String)>,
    mut offset: usize,
    encoding: PositionEncoding,
) -> Option<LspPosition> {
    if offset > len {
        offset = len;
    }

    let r = match loc.binary_search_by_key(&offset, |line| line.0) {
        Ok(i) => i,
        Err(i) => i - 1,
    };

    let (start, s) = loc.get(r)?;
    let byte_offset = offset.saturating_sub(*start);

    let column_prefix = if byte_offset <= s.len() {
        &s[..byte_offset]
    } else {
        let line = (r + 1) as u32;
        return Some(LspPosition { line, character: 0 });
    };

    let line = r as u32;
    let character = match encoding {
        PositionEncoding::Utf8 => column_prefix.chars().count(),
        PositionEncoding::Utf16 => column_prefix.chars().map(|ch| ch.len_utf16()).sum(),
    } as u32;

    Some(LspPosition { line, character })
}

/// The context for searching in the workspace.
pub struct SearchCtx<'a> {
    /// The inner analysis context.
    pub ctx: &'a mut LocalContext,
    /// The set of files that have been searched.
    pub searched: HashSet<TypstFileId>,
    /// The files that need to be searched.
    pub worklist: Vec<TypstFileId>,
}

impl SearchCtx<'_> {
    /// Push a file to the worklist.
    pub fn push(&mut self, fid: TypstFileId) -> bool {
        if self.searched.insert(fid) {
            self.worklist.push(fid);
            true
        } else {
            false
        }
    }

    /// Push the dependents of a file to the worklist.
    pub fn push_dependents(&mut self, fid: TypstFileId) {
        let deps = self.ctx.module_dependencies().get(&fid);
        let dependents = deps.map(|dep| dep.dependents.clone()).into_iter().flatten();
        for dep in dependents {
            self.push(dep);
        }
    }
}

/// A rate limiter on some (cpu-heavy) action
#[derive(Default)]
pub struct RateLimiter {
    token: std::sync::Mutex<()>,
}

impl RateLimiter {
    /// Executes some (cpu-heavy) action with rate limit
    #[must_use]
    pub fn enter<T>(&self, f: impl FnOnce() -> T) -> T {
        let _c = self.token.lock().unwrap();
        f()
    }
}
