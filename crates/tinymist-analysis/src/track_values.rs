//! Dynamic analysis of an expression or import statement.

use std::sync::Arc;

use comemo::Track;
use ecow::*;
use rustc_hash::FxHashMap;
use tinymist_std::typst::{TypstDocument, TypstPagedDocument};
use typst::World;
use typst::engine::{Engine, Route, Sink, Traced};
use typst::foundations::{Array, Context, Dict, Label, NativeElement, Scopes, Str, Styles, Type, Value};
use typst::introspection::{EmptyIntrospector, Location, MetadataElem, State};
use typst::model::BibliographyElem;
use typst::syntax::{LinkedNode, Span, SyntaxKind, SyntaxNode, ast};
use typst_shim::eval::Vm;
use typst_shim::is_syntax_only;

use crate::adt::interner::Interned;
use crate::stats::GLOBAL_STATS;
use crate::ty::{BuiltinTy, InsTy, RecordTy, Ty};

/// Try to determine a set of possible values for an expression.
pub fn analyze_expr(world: &dyn World, node: &LinkedNode) -> EcoVec<(Value, Option<Styles>)> {
    if let Some(parent) = node.parent()
        && parent.kind() == SyntaxKind::FieldAccess
        && node.index() > 0
    {
        return analyze_expr(world, parent);
    }

    analyze_expr_(world, node.get())
}

/// Try to determine a set of possible values for an expression.
#[typst_macros::time(span = node.span())]
pub fn analyze_expr_(world: &dyn World, node: &SyntaxNode) -> EcoVec<(Value, Option<Styles>)> {
    let Some(expr) = node.cast::<ast::Expr>() else {
        return eco_vec![];
    };

    let val = match expr {
        ast::Expr::None(_) => Value::None,
        ast::Expr::Auto(_) => Value::Auto,
        ast::Expr::Bool(v) => Value::Bool(v.get()),
        ast::Expr::Int(v) => Value::Int(v.get()),
        ast::Expr::Float(v) => Value::Float(v.get()),
        ast::Expr::Numeric(v) => Value::numeric(v.get()),
        ast::Expr::Str(v) => Value::Str(v.get().into()),
        _ => {
            if node.kind() == SyntaxKind::Contextual
                && let Some(child) = node.children().last()
            {
                return analyze_expr_(world, child);
            }

            // Only traces if not in syntax-only mode because typst::trace requires
            // compilation information.
            if is_syntax_only() {
                return eco_vec![];
            }

            let _guard = GLOBAL_STATS.stat(node.span().id(), "analyze_expr");
            return typst::trace::<TypstPagedDocument>(world, node.span());
        }
    };

    eco_vec![(val, None)]
}

/// Try to load a module from the current source file.
#[typst_macros::time(span = source.span())]
pub fn analyze_import_(world: &dyn World, source: &SyntaxNode) -> (Option<Value>, Option<Value>) {
    let source_span = source.span();
    let Some((source, _)) = analyze_expr_(world, source).into_iter().next() else {
        return (None, None);
    };
    if source.scope().is_some() {
        return (Some(source.clone()), Some(source));
    }

    let _guard = GLOBAL_STATS.stat(source_span.id(), "analyze_import");

    let library = world.library();
    let introspector = EmptyIntrospector;
    let traced = Traced::default();
    let mut sink = Sink::new();
    let engine = Engine {
        library,
        world: world.track(),
        route: Route::default(),
        introspector: typst::utils::Protected::new(introspector.track()),
        traced: traced.track(),
        sink: sink.track_mut(),
    };

    let context = Context::none();
    let mut vm = Vm::new(
        engine,
        context.track(),
        Scopes::new(Some(library)),
        Span::detached(),
    );
    let module = match source.clone() {
        Value::Str(path) => typst_shim::eval::import(&mut vm.engine, &path, source_span)
            .ok()
            .map(Value::Module),
        Value::Module(module) => Some(Value::Module(module)),
        _ => None,
    };

    (Some(source), module)
}

/// A label with a description and details.
#[derive(Debug, Clone)]
pub struct DynLabel {
    /// The label itself.
    pub label: Label,
    /// A description of the label.
    pub label_desc: Option<EcoString>,
    /// Additional details about the label.
    pub detail: Option<EcoString>,
    /// The title of the bibliography entry. Not present for non-bibliography
    /// labels.
    pub bib_title: Option<EcoString>,
}

/// Find all labels and details for them.
///
/// Returns:
/// - All labels and descriptions for them, if available
/// - A split offset: All labels before this offset belong to nodes, all after
///   belong to a bibliography.
#[typst_macros::time]
pub fn analyze_labels(document: &TypstDocument) -> (Vec<DynLabel>, usize) {
    let mut output = vec![];

    let _guard = GLOBAL_STATS.stat(None, "analyze_labels");

    // Labels in the document.
    for elem in document.introspector().query_labelled() {
        let Some(label) = elem.label() else { continue };
        let (is_derived, details) = {
            let derived = elem
                .get_by_name("caption")
                .or_else(|_| elem.get_by_name("body"));

            match derived {
                Ok(Value::Content(content)) => (true, content.plain_text()),
                Ok(Value::Str(s)) => (true, s.into()),
                Ok(_) => (false, elem.plain_text()),
                Err(_) => (false, elem.plain_text()),
            }
        };
        output.push(DynLabel {
            label,
            label_desc: Some(if is_derived {
                details.clone()
            } else {
                eco_format!("{}(..)", elem.func().name())
            }),
            detail: Some(details),
            bib_title: None,
        });
    }

    let split = output.len();

    // Bibliography keys.
    for (label, detail) in BibliographyElem::keys(document.introspector().track()) {
        output.push(DynLabel {
            label,
            label_desc: detail.clone(),
            detail: detail.clone(),
            bib_title: detail,
        });
    }

    (output, split)
}


/// Maximum recursive nesting depth for [`project_runtime_value`].
pub const MAX_PROJECT_DEPTH: u8 = 4;
/// Maximum sorted dictionary keys projected per dict in [`project_runtime_value`].
pub const MAX_PROJECT_DICT_KEYS: usize = 256;
/// Maximum array elements sampled and folded into `Ty::Array` in [`project_runtime_value`].
pub const MAX_PROJECT_ARRAY_SAMPLES: usize = 32;
/// Maximum string byte length kept as a literal `Ty::Value` at depth <= 1.
pub const MAX_PROJECT_STR_BYTES: usize = 64;
/// Maximum state update replays per key during [`extract_introspector_facts`].
const MAX_STATE_UPDATES_PER_KEY: usize = 64;
/// Maximum total `StateUpdate::Func` invocations per document extraction.
const MAX_TOTAL_STATE_FUNC_REPLAYS: usize = 256;
/// Maximum distinct state keys extracted per document.
const MAX_STATE_KEYS: usize = 128;
/// Maximum `MetadataElem` nodes inspected per document.
const MAX_METADATA_ELEMS: usize = 512;

/// Runtime facts extracted once from a compiled [`TypstDocument::introspector()`]
/// with zero extra compilation and zero global `comemo` cache pollution.
#[derive(Debug, Default, Clone)]
pub struct IntrospectorFacts {
    /// Observed runtime values of `state(key)` projected to bounded [`Ty`].
    pub states: FxHashMap<EcoString, Ty>,
    /// Observed runtime values of labelled `metadata(val) <lbl>` projected to bounded [`Ty`].
    pub metadata_by_label: FxHashMap<EcoString, Ty>,
    /// Union of all `metadata(val)` values observed in the document.
    pub all_metadata: Option<Ty>,
    /// Cached `(labels, split)` from [`analyze_labels`] for O(1) reuse and
    /// stale-while-revalidate during broken-syntax typing.
    pub labels: Arc<(Vec<DynLabel>, usize)>,
}

/// Projects a Typst runtime [`Value`] into a strictly bounded static [`Ty`],
/// preventing oversized dictionaries, deep nesting, or giant arrays from causing
/// OOM or solver blowups.
pub fn project_runtime_value(val: &Value, depth: u8) -> Ty {
    match val {
        Value::None => Ty::Builtin(BuiltinTy::None),
        Value::Auto => Ty::Builtin(BuiltinTy::Auto),
        Value::Bool(b) => Ty::Boolean(Some(*b)),
        Value::Str(s) => {
            if depth <= 1 && s.len() <= MAX_PROJECT_STR_BYTES {
                Ty::Value(InsTy::new(val.clone()))
            } else {
                Ty::Builtin(BuiltinTy::Type(Type::of::<Str>()))
            }
        }
        Value::Content(_) => Ty::Builtin(BuiltinTy::Content(None)),
        Value::Dict(dict) => {
            if depth >= MAX_PROJECT_DEPTH {
                return Ty::Builtin(BuiltinTy::Type(Type::of::<Dict>()));
            }
            let mut entries: Vec<(&str, &Value)> =
                dict.iter().map(|(k, v)| (k.as_str(), v)).collect();
            entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
            entries.truncate(MAX_PROJECT_DICT_KEYS);
            let fields: Vec<(Interned<str>, Ty)> = entries
                .into_iter()
                .map(|(k, v)| (Interned::new_str(k), project_runtime_value(v, depth + 1)))
                .collect();
            Ty::Dict(RecordTy::new(fields))
        }
        Value::Array(arr) => {
            if depth >= MAX_PROJECT_DEPTH || arr.is_empty() {
                return Ty::Array(Ty::Any.into());
            }
            let mut arms: Vec<Ty> = Vec::new();
            for item in arr.iter().take(MAX_PROJECT_ARRAY_SAMPLES) {
                let projected = project_runtime_value(item, depth + 1);
                if !arms.contains(&projected) {
                    arms.push(projected);
                }
            }
            let elem_ty = if arms.is_empty() {
                Ty::Any
            } else {
                Ty::from_types(arms.into_iter())
            };
            Ty::Array(elem_ty.into())
        }
        Value::Module(m) => {
            if depth >= MAX_PROJECT_DEPTH {
                return Ty::Builtin(BuiltinTy::Type(val.ty()));
            }
            let mut entries: Vec<(&str, &Value)> = m
                .scope()
                .iter()
                .map(|(k, b)| (k.as_str(), b.read()))
                .collect();
            entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
            entries.truncate(MAX_PROJECT_DICT_KEYS);
            let fields: Vec<(Interned<str>, Ty)> = entries
                .into_iter()
                .map(|(k, v)| (Interned::new_str(k), project_runtime_value(v, depth + 1)))
                .collect();
            Ty::Dict(RecordTy::new(fields))
        }
        _ => Ty::Builtin(BuiltinTy::Type(val.ty())),
    }
}

/// Extracts `State`, `Metadata`, and `Label`/`Bibliography` facts from an
/// already-compiled [`TypstDocument::introspector()`].
///
/// Runs without invoking `typst::compile`, without mutating `World`, and
/// without touching global `comemo` caches (typically `< 0.5 ms`).
#[typst_macros::time]
pub fn extract_introspector_facts(world: &dyn World, doc: &TypstDocument) -> IntrospectorFacts {
    let _guard = GLOBAL_STATS.stat(None, "extract_introspector_facts");
    let introspector = doc.introspector();

    let mut facts = IntrospectorFacts::default();

    // 1. Extract State channel (`State::select_any()`), collecting distinct keys
    //    and sample update locations via public `Content::get_by_name("key")`.
    let mut state_keys: FxHashMap<EcoString, (Str, Vec<Location>)> = FxHashMap::default();
    for elem in introspector.query(&State::select_any()) {
        let Ok(Value::Str(key_str)) = elem.get_by_name("key") else {
            continue;
        };
        let key: EcoString = key_str.as_str().into();
        if !state_keys.contains_key(&key) && state_keys.len() >= MAX_STATE_KEYS {
            continue;
        }
        let entry = state_keys
            .entry(key)
            .or_insert_with(|| (key_str, Vec::new()));
        if entry.1.len() < MAX_STATE_UPDATES_PER_KEY
            && let Some(loc) = elem.location()
        {
            entry.1.push(loc);
        }
    }

    if !state_keys.is_empty() {
        let library = world.library();
        let traced = Traced::default();
        let mut sink = Sink::new();
        let mut engine = Engine {
            library,
            world: world.track(),
            route: Route::default(),
            introspector: typst::utils::Protected::new(introspector.track()),
            traced: traced.track(),
            sink: sink.track_mut(),
        };

        let mut total_evals = 0usize;
        for (key, (key_str, locs)) in state_keys {
            if total_evals >= MAX_TOTAL_STATE_FUNC_REPLAYS {
                break;
            }
            let Some(&sample_loc) = locs.last() else {
                continue;
            };
            let ctx = Context::new(Some(sample_loc), None);
            let mut observed: Vec<Ty> = Vec::new();

            // Evaluate `State::final_` with common initial seeds (the first seed
            // that replays cleanly without error wins; if a `StateUpdate::Set`
            // occurred, all seeds converge to the exact set value).
            let seeds = [
                Value::Dict(Dict::new()),
                Value::Array(Array::new()),
                Value::Int(0),
                Value::None,
            ];
            let mut winning_seed: Option<Value> = None;
            for seed in seeds {
                total_evals += 1;
                let st = State::new(key_str.clone(), seed.clone());
                if let Ok(val) = st.final_(&mut engine, ctx.track(), Span::detached()) {
                    let ty = project_runtime_value(&val, 0);
                    if !observed.contains(&ty) {
                        observed.push(ty);
                    }
                    winning_seed = Some(seed);
                    break;
                }
            }

            // If `final_` ended at `none` (e.g. a reset at document end) and there
            // were earlier updates, also probe an earlier update location so we
            // still capture the non-none payload schema.
            if let Some(seed) = winning_seed
                && locs.len() > 1
                && observed.iter().all(|t| matches!(t, Ty::Builtin(BuiltinTy::None)))
                && total_evals < MAX_TOTAL_STATE_FUNC_REPLAYS
            {
                let mid_loc = locs[locs.len() - 1];
                let mid_ctx = Context::new(Some(mid_loc), None);
                let st = State::new(key_str.clone(), seed);
                total_evals += 1;
                if let Ok(val) = st.get(&mut engine, mid_ctx.track(), Span::detached()) {
                    let ty = project_runtime_value(&val, 0);
                    if !observed.contains(&ty) {
                        observed.push(ty);
                    }
                }
            }

            if !observed.is_empty() {
                facts
                    .states
                    .insert(key, Ty::from_types(observed.into_iter()));
            }
        }
    }

    // 2. Extract Metadata channel (`MetadataElem::ELEM.select()`).
    let mut all_meta_arms: Vec<Ty> = Vec::new();
    let mut by_label_arms: FxHashMap<EcoString, Vec<Ty>> = FxHashMap::default();
    for elem in introspector
        .query(&MetadataElem::ELEM.select())
        .into_iter()
        .take(MAX_METADATA_ELEMS)
    {
        let Some(meta) = elem.to_packed::<MetadataElem>() else {
            continue;
        };
        let ty = project_runtime_value(&meta.value, 0);
        if !all_meta_arms.contains(&ty) {
            all_meta_arms.push(ty.clone());
        }
        if let Some(lbl) = elem.label() {
            let lbl_name: EcoString = lbl.resolve().as_str().into();
            let arms = by_label_arms.entry(lbl_name).or_default();
            if !arms.contains(&ty) {
                arms.push(ty);
            }
        }
    }
    if !all_meta_arms.is_empty() {
        facts.all_metadata = Some(Ty::from_types(all_meta_arms.into_iter()));
    }
    for (lbl, arms) in by_label_arms {
        if !arms.is_empty() {
            facts
                .metadata_by_label
                .insert(lbl, Ty::from_types(arms.into_iter()));
        }
    }

    // 3. Reuse analyze_labels for cached label & bibliography completions.
    facts.labels = Arc::new(analyze_labels(doc));

    facts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ty::TypeInterface;

    #[test]
    fn project_runtime_value_enforces_key_array_depth_and_str_bounds() {
        // 1. 5,000-key dictionary is capped at MAX_PROJECT_DICT_KEYS (256) sorted keys.
        let mut big_dict = Dict::new();
        for i in 0..5000 {
            big_dict.insert(eco_format!("k{i:04}").into(), Value::Int(i));
        }
        let dict_ty = project_runtime_value(&Value::Dict(big_dict), 0);
        match dict_ty {
            Ty::Dict(rec) => {
                assert_eq!(rec.interface().count(), MAX_PROJECT_DICT_KEYS);
            }
            other => panic!("expected bounded Ty::Dict, got: {other:?}"),
        }

        // 2. 10,000-element array folds to bounded Ty::Array (never Ty::Tuple).
        let big_arr: Array = (0..10_000).map(Value::Int).collect();
        let arr_ty = project_runtime_value(&Value::Array(big_arr), 0);
        assert!(
            matches!(arr_ty, Ty::Array(_)),
            "expected Ty::Array, got: {arr_ty:?}"
        );

        // 3. Depth > MAX_PROJECT_DEPTH widens dict to BuiltinTy::Type(Dict).
        let mut deep = Value::Dict(Dict::new());
        for _ in 0..6 {
            let mut d = Dict::new();
            d.insert("n".into(), deep);
            deep = Value::Dict(d);
        }
        let deep_ty = project_runtime_value(&deep, 0);
        let desc = format!("{deep_ty:?}");
        assert!(
            desc.contains("Type(dictionary)"),
            "expected deep dict to widen to Type(dictionary), got: {desc}"
        );

        // 4. Short string kept as literal at depth <= 1; >64B string widened to str.
        let short_ty = project_runtime_value(&Value::Str("dark".into()), 0);
        assert!(matches!(short_ty, Ty::Value(_)));
        let long_str = "x".repeat(100);
        let long_ty = project_runtime_value(&Value::Str(long_str.into()), 0);
        assert_eq!(long_ty, Ty::Builtin(BuiltinTy::Type(Type::of::<Str>())));

        // 5. Content folds to BuiltinTy::Content(None).
        let content_ty = project_runtime_value(&Value::Content(typst::foundations::Content::empty()), 0);
        assert_eq!(content_ty, Ty::Builtin(BuiltinTy::Content(None)));
    }
}
