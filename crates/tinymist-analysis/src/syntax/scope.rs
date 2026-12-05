//! Per-scope syntax index (`FileScope` and `FuncScope`), sequential top-level
//! file items, capture/callee extraction, and position-independent structural
//! body fingerprinting for incremental type checking.

use std::cmp::Reverse;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use rustc_hash::{FxHashMap, FxHashSet};
use typst::syntax::{Source, Span, SyntaxKind};

use crate::adt::interner::Interned;
use crate::docs::DocString;
use crate::prelude::TypstFileId;
use crate::syntax::{ArgExpr, Decl, DeclExpr, Expr, FuncExpr, Pattern, PatternSig, RefExpr};
use crate::ty::{BuiltinTy, Ty};

/// Span-independent structural identifier for a named function scope within a
/// source file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ScopeKey {
    /// File containing the function definition.
    pub fid: TypstFileId,
    /// Declared function name.
    pub name: Interned<str>,
    /// 0-based ordinal distinguishing multiple top-level definitions with the
    /// same name (sequential shadowing) in source order.
    pub ordinal: u32,
}

/// Identifies a type-checking scope unit.
///
/// The only semantic difference between [`ScopeId::File`] and [`ScopeId::Func`]
/// is that a file scope evaluates top-level statements sequentially and exports
/// its `let` bindings in order, whereas a function scope produces a single
/// polymorphic scheme for its signature and return type.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ScopeId {
    /// Top-level file scope.
    File(TypstFileId),
    /// Top-level named function scope (`#let f(...) = ...`).
    Func(ScopeKey),
}

impl ScopeId {
    /// Returns the file id that owns this scope.
    pub fn file_id(&self) -> TypstFileId {
        match self {
            ScopeId::File(fid) => *fid,
            ScopeId::Func(key) => key.fid,
        }
    }
}

/// One top-level statement in a [`ScopeId::File`], preserved in exact Typst
/// sequential evaluation order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileScopeItem {
    /// A top-level named function `#let f(...) = ...` lowered into its own
    /// lazy [`ScopeId::Func`].
    Func {
        /// Function declaration expression.
        decl: DeclExpr,
        /// Independent function scope identifier.
        scope_id: ScopeId,
    },
    /// Any other top-level statement (`#let x = ...`, `#import ...`, `#set`,
    /// `#show`, or bare expression), evaluated sequentially by the file scope.
    Stmt {
        /// Top-level expression.
        expr: Expr,
        /// Top-level declarations introduced by this statement (in order).
        bound_decls: Vec<DeclExpr>,
    },
}

/// Self-contained syntactic summary of a single scope.
#[derive(Debug, Clone)]
pub struct ScopeBody {
    /// Identifier of this scope.
    pub scope_id: ScopeId,
    /// Enclosing parent scope (`None` for [`ScopeId::File`]).
    pub parent: Option<ScopeId>,
    /// Declaration for [`ScopeId::Func`] (`None` for [`ScopeId::File`]).
    pub decl: Option<DeclExpr>,
    /// Function expression for [`ScopeId::Func`] (`None` for [`ScopeId::File`]).
    pub func: Option<Interned<FuncExpr>>,
    /// Source byte range covering this scope (`None` if detached).
    pub range: Option<Range<usize>>,
    /// External or enclosing declarations referenced (captured) inside this
    /// scope, deduplicated and sorted deterministically.
    pub captures: Vec<DeclExpr>,
    /// Direct callee declarations invoked inside this scope, deduplicated and
    /// sorted deterministically.
    pub callees: Vec<DeclExpr>,
    /// Syntactically invoked callee symbol names (direct calls, module-qualified
    /// calls `m.f(...)`, partial applications `f.with(...)`, and `#show: f`),
    /// deduplicated and sorted deterministically for O(1) cross-file filtering.
    pub called_names: Vec<Interned<str>>,
    /// Lazily computed position-independent structural fingerprint of this scope.
    body_fingerprint: OnceLock<u128>,
}

/// Per-file scope index attached to [`crate::syntax::ExprInfoRepr`].
#[derive(Debug, Clone, Default)]
pub struct ScopeIndex {
    /// All scopes in this file (always includes [`ScopeId::File`]).
    pub scopes: FxHashMap<ScopeId, Arc<ScopeBody>>,
    /// Maps declarations in this file to their owning scope:
    /// - a top-level `Decl::Func` maps to its own [`ScopeId::Func`];
    /// - declarations inside a `FuncScope` map to that [`ScopeId::Func`];
    /// - top-level non-func declarations map to [`ScopeId::File`].
    pub decl_to_scope: FxHashMap<DeclExpr, ScopeId>,
    /// Sequential top-level items of [`ScopeId::File`] in source order.
    pub file_items: Vec<FileScopeItem>,
    /// Sorted `(byte_range, ScopeId::Func)` entries for cursor-to-scope lookup.
    pub func_ranges: Vec<(Range<usize>, ScopeId)>,
    /// Span-free `(name, ordinal)` identity for every top-level declaration.
    pub decl_ordinals: FxHashMap<DeclExpr, (Interned<str>, u32)>,
    /// Reverse lookup from span-free `(name, ordinal)` to current-revision `DeclExpr`.
    pub ordinal_to_decl: FxHashMap<(Interned<str>, u32), DeclExpr>,
    /// Subset of top-level `FileScope` declarations that are actually captured
    /// by at least one same-file `FuncScope` (need immediate sequential prefix
    /// freezing during `FileScope` execution).
    pub captured_file_decls: FxHashSet<DeclExpr>,
}

impl ScopeIndex {
    /// Builds the scope index for `fid` from its lowered root expression and
    /// docstrings.
    pub fn build(
        fid: TypstFileId,
        source: &Source,
        root: &Expr,
        docstrings: &FxHashMap<DeclExpr, Arc<DocString>>,
    ) -> Self {
        let file_scope_id = ScopeId::File(fid);
        let top_exprs: &[Expr] = match root {
            Expr::Block(items) => items.as_slice(),
            other => std::slice::from_ref(other),
        };

        // Pass 1: assign stable top-level ordinals to every top-level
        // declaration (including sequential shadowing `x#0`, `x#1`, `f#0`, ...).
        let mut name_ordinals: FxHashMap<Interned<str>, u32> = FxHashMap::default();
        let mut top_decl_ordinals: FxHashMap<DeclExpr, (Interned<str>, u32)> = FxHashMap::default();
        let mut decl_to_scope: FxHashMap<DeclExpr, ScopeId> = FxHashMap::default();
        let mut func_scope_ids: FxHashMap<DeclExpr, ScopeId> = FxHashMap::default();

        for item in top_exprs {
            match item {
                Expr::Func(func) if matches!(func.decl.as_ref(), Decl::Func(..)) => {
                    let name = func.decl.name().clone();
                    let ord = next_ordinal(&mut name_ordinals, &name);
                    let scope_id = ScopeId::Func(ScopeKey {
                        fid,
                        name: name.clone(),
                        ordinal: ord,
                    });
                    top_decl_ordinals.insert(func.decl.clone(), (name, ord));
                    decl_to_scope.insert(func.decl.clone(), scope_id.clone());
                    func_scope_ids.insert(func.decl.clone(), scope_id);
                }
                other => {
                    let mut bound = Vec::new();
                    collect_top_level_bound_decls(other, &mut bound);
                    for d in bound {
                        let name = d.name().clone();
                        let ord = next_ordinal(&mut name_ordinals, &name);
                        top_decl_ordinals.insert(d.clone(), (name, ord));
                        decl_to_scope.insert(d, file_scope_id.clone());
                    }
                }
            }
        }

        // Pass 2: build `FileScopeItem`s and independent `FuncScope` bodies.
        let mut scopes: FxHashMap<ScopeId, Arc<ScopeBody>> = FxHashMap::default();
        let mut file_items = Vec::with_capacity(top_exprs.len());
        let mut func_ranges = Vec::new();

        let mut file_captures_set: FxHashSet<DeclExpr> = FxHashSet::default();
        let mut file_callees_set: FxHashSet<DeclExpr> = FxHashSet::default();
        let mut file_called_names_set: FxHashSet<Interned<str>> = FxHashSet::default();
        let mut file_local_decls: FxHashSet<DeclExpr> = top_decl_ordinals.keys().cloned().collect();
        let mut captured_file_decls: FxHashSet<DeclExpr> = FxHashSet::default();
        let _ = docstrings;

        for item in top_exprs {
            match item {
                Expr::Func(func) if matches!(func.decl.as_ref(), Decl::Func(..)) => {
                    let scope_id = func_scope_ids
                        .get(&func.decl)
                        .cloned()
                        .expect("top-level func scope registered in pass 1");

                    let mut local_decls = FxHashSet::default();
                    local_decls.insert(func.decl.clone());
                    collect_func_local_decls(func, &mut local_decls);
                    for d in &local_decls {
                        decl_to_scope
                            .entry(d.clone())
                            .or_insert_with(|| scope_id.clone());
                    }

                    let mut captures_set = FxHashSet::default();
                    let mut callees_set = FxHashSet::default();
                    let mut called_names_set = FxHashSet::default();
                    collect_refs_in_func(
                        func,
                        &local_decls,
                        &mut captures_set,
                        &mut callees_set,
                        &mut called_names_set,
                    );

                    for c in &captures_set {
                        if decl_to_scope.get(c) == Some(&file_scope_id) {
                            captured_file_decls.insert(c.clone());
                        }
                    }

                    let mut captures: Vec<DeclExpr> = captures_set.into_iter().collect();
                    captures.sort();
                    let mut callees: Vec<DeclExpr> = callees_set.into_iter().collect();
                    callees.sort();
                    let mut called_names: Vec<Interned<str>> =
                        called_names_set.into_iter().collect();
                    called_names.sort();

                    let range = func_byte_range(source, func);
                    if let Some(r) = range.clone() {
                        func_ranges.push((r, scope_id.clone()));
                    }

                    scopes.insert(
                        scope_id.clone(),
                        Arc::new(ScopeBody {
                            scope_id: scope_id.clone(),
                            parent: Some(file_scope_id.clone()),
                            decl: Some(func.decl.clone()),
                            func: Some(func.clone()),
                            range,
                            captures,
                            callees,
                            called_names,
                            body_fingerprint: OnceLock::new(),
                        }),
                    );

                    file_items.push(FileScopeItem::Func {
                        decl: func.decl.clone(),
                        scope_id,
                    });
                }
                other => {
                    let mut bound_decls = Vec::new();
                    collect_top_level_bound_decls(other, &mut bound_decls);
                    // Also record inner block/closure declarations inside this
                    // top-level statement as owned by the FileScope.
                    let mut stmt_locals = FxHashSet::default();
                    collect_expr_local_decls(other, &mut stmt_locals);
                    for d in &stmt_locals {
                        file_local_decls.insert(d.clone());
                        decl_to_scope
                            .entry(d.clone())
                            .or_insert_with(|| file_scope_id.clone());
                    }

                    collect_refs_in_expr(
                        other,
                        &file_local_decls,
                        &mut file_captures_set,
                        &mut file_callees_set,
                        &mut file_called_names_set,
                    );

                    file_items.push(FileScopeItem::Stmt {
                        expr: other.clone(),
                        bound_decls,
                    });
                }
            }
        }

        func_ranges.sort_by_key(|(r, _)| (r.start, Reverse(r.end)));

        let mut file_captures: Vec<DeclExpr> = file_captures_set.into_iter().collect();
        file_captures.sort();
        let mut file_callees: Vec<DeclExpr> = file_callees_set.into_iter().collect();
        file_callees.sort();
        let mut file_called_names: Vec<Interned<str>> =
            file_called_names_set.into_iter().collect();
        file_called_names.sort();

        scopes.insert(
            file_scope_id.clone(),
            Arc::new(ScopeBody {
                scope_id: file_scope_id.clone(),
                parent: None,
                decl: None,
                func: None,
                range: Some(0..source.text().len()),
                captures: file_captures,
                callees: file_callees,
                called_names: file_called_names,
                body_fingerprint: OnceLock::new(),
            }),
        );

        let ordinal_to_decl: FxHashMap<(Interned<str>, u32), DeclExpr> = top_decl_ordinals
            .iter()
            .map(|(decl, key)| (key.clone(), decl.clone()))
            .collect();

        Self {
            scopes,
            decl_to_scope,
            file_items,
            func_ranges,
            decl_ordinals: top_decl_ordinals,
            ordinal_to_decl,
            captured_file_decls,
        }
    }

    /// Returns the innermost scope containing byte `offset` in `fid`.
    pub fn scope_at_offset(&self, fid: TypstFileId, offset: usize) -> ScopeId {
        let mut best: Option<(&Range<usize>, &ScopeId)> = None;
        for (range, sid) in &self.func_ranges {
            if range.start > offset {
                break;
            }
            if offset <= range.end {
                match best {
                    None => best = Some((range, sid)),
                    Some((prev, _)) if (range.end - range.start) <= (prev.end - prev.start) => {
                        best = Some((range, sid));
                    }
                    _ => {}
                }
            }
        }
        best.map(|(_, sid)| sid.clone())
            .unwrap_or(ScopeId::File(fid))
    }

    /// Lazily computes and caches the span-free 128-bit structural body
    /// fingerprint of `scope_id` (deferred out of `expr_stage` so cold runs and
    /// untouched sibling functions never pay AST hashing cost).
    pub fn scope_fingerprint(
        &self,
        fid: TypstFileId,
        scope_id: &ScopeId,
        docstrings: &FxHashMap<DeclExpr, Arc<DocString>>,
    ) -> u128 {
        let Some(body) = self.scopes.get(scope_id) else {
            return 0;
        };
        *body.body_fingerprint.get_or_init(|| match scope_id {
            ScopeId::Func(_) => {
                if let Some(func) = &body.func {
                    fingerprint_func_scope(
                        fid,
                        func,
                        docstrings.get(&func.decl).map(|d| d.as_ref()),
                        &self.decl_ordinals,
                    )
                } else {
                    0
                }
            }
            ScopeId::File(_) => {
                let mut file_hasher = FingerprintHasher::new();
                file_hasher.write_tag(0xF11E);
                for item in &self.file_items {
                    match item {
                        FileScopeItem::Func { scope_id, .. } => {
                            file_hasher.write_tag(0xF001);
                            if let ScopeId::Func(k) = scope_id {
                                file_hasher.write_str(&k.name);
                                file_hasher.write_u32(k.ordinal);
                            }
                        }
                        FileScopeItem::Stmt { expr, .. } => {
                            let fp = fingerprint_stmt(fid, expr, docstrings, &self.decl_ordinals);
                            file_hasher.write_tag(0x57A7);
                            file_hasher.write_u128(fp);
                        }
                    }
                }
                file_hasher.finish()
            }
        })
    }

    /// Returns the innermost scope containing `span` in `source`.
    pub fn scope_at_span(&self, source: &Source, span: Span) -> ScopeId {
        if let Some(node) = source.find(span) {
            let range = node.range();
            self.scope_at_offset(source.id(), range.start)
        } else {
            ScopeId::File(source.id())
        }
    }
}

fn next_ordinal(map: &mut FxHashMap<Interned<str>, u32>, name: &Interned<str>) -> u32 {
    let entry = map.entry(name.clone()).or_insert(0);
    let ord = *entry;
    *entry += 1;
    ord
}

fn func_byte_range(source: &Source, func: &FuncExpr) -> Option<Range<usize>> {
    let decl_span = func.decl.span();
    if let Some(node) = source.find(decl_span) {
        let mut cur = Some(node);
        while let Some(n) = cur {
            if matches!(n.kind(), SyntaxKind::LetBinding | SyntaxKind::Closure) {
                return Some(n.range());
            }
            cur = n.parent().cloned();
        }
    }
    let a = source.find(decl_span).map(|n| n.range());
    let b = source.find(func.body.span()).map(|n| n.range());
    match (a, b) {
        (Some(ra), Some(rb)) => Some(ra.start.min(rb.start)..ra.end.max(rb.end)),
        (Some(ra), None) => Some(ra),
        (None, Some(rb)) => Some(rb),
        (None, None) => None,
    }
}

fn collect_top_level_bound_decls(expr: &Expr, out: &mut Vec<DeclExpr>) {
    match expr {
        Expr::Let(let_expr) => collect_pattern_decls(&let_expr.pattern, out),
        Expr::Import(imp) => {
            out.push(imp.decl.decl.clone());
        }
        Expr::Func(func) => {
            out.push(func.decl.clone());
        }
        _ => {}
    }
}

fn collect_pattern_decls(pat: &Pattern, out: &mut Vec<DeclExpr>) {
    match pat {
        Pattern::Simple(d) => out.push(d.clone()),
        Pattern::Sig(sig) => {
            for p in &sig.pos {
                collect_pattern_decls(p, out);
            }
            for (d, _) in &sig.named {
                out.push(d.clone());
            }
            if let Some((d, _)) = &sig.spread_left {
                out.push(d.clone());
            }
            if let Some((d, _)) = &sig.spread_right {
                out.push(d.clone());
            }
        }
        Pattern::Expr(_) => {}
    }
}

fn collect_pattern_sig_decls(sig: &PatternSig, out: &mut FxHashSet<DeclExpr>) {
    let mut vec = Vec::new();
    for p in &sig.pos {
        collect_pattern_decls(p, &mut vec);
    }
    for (d, _) in &sig.named {
        vec.push(d.clone());
    }
    if let Some((d, _)) = &sig.spread_left {
        vec.push(d.clone());
    }
    if let Some((d, _)) = &sig.spread_right {
        vec.push(d.clone());
    }
    out.extend(vec);
}

fn collect_func_local_decls(func: &FuncExpr, out: &mut FxHashSet<DeclExpr>) {
    collect_pattern_sig_decls(&func.params, out);
    for (_, default_pat) in &func.params.named {
        if let Pattern::Expr(e) = default_pat.as_ref() {
            collect_expr_local_decls(e, out);
        }
    }
    collect_expr_local_decls(&func.body, out);
}

fn collect_expr_local_decls(expr: &Expr, out: &mut FxHashSet<DeclExpr>) {
    match expr {
        Expr::Block(items) => {
            for item in items.iter() {
                collect_expr_local_decls(item, out);
            }
        }
        Expr::Array(a) | Expr::Dict(a) | Expr::Args(a) => {
            for arg in &a.args {
                match arg {
                    ArgExpr::Pos(e) | ArgExpr::Spread(e) => collect_expr_local_decls(e, out),
                    ArgExpr::Named(pair) => collect_expr_local_decls(&pair.1, out),
                    ArgExpr::NamedRt(pair) => {
                        collect_expr_local_decls(&pair.0, out);
                        collect_expr_local_decls(&pair.1, out);
                    }
                }
            }
        }
        Expr::Pattern(p) => {
            let mut vec = Vec::new();
            collect_pattern_decls(p, &mut vec);
            out.extend(vec);
        }
        Expr::Element(el) => {
            for c in &el.content {
                collect_expr_local_decls(c, out);
            }
        }
        Expr::Unary(u) => collect_expr_local_decls(&u.lhs, out),
        Expr::Binary(b) => {
            collect_expr_local_decls(&b.operands.0, out);
            collect_expr_local_decls(&b.operands.1, out);
        }
        Expr::Apply(a) => {
            collect_expr_local_decls(&a.callee, out);
            collect_expr_local_decls(&a.args, out);
        }
        Expr::Func(f) => {
            out.insert(f.decl.clone());
            collect_func_local_decls(f, out);
        }
        Expr::Let(l) => {
            let mut vec = Vec::new();
            collect_pattern_decls(&l.pattern, &mut vec);
            out.extend(vec);
            if let Some(b) = &l.body {
                collect_expr_local_decls(b, out);
            }
        }
        Expr::Show(s) => {
            if let Some(sel) = &s.selector {
                collect_expr_local_decls(sel, out);
            }
            collect_expr_local_decls(&s.edit, out);
        }
        Expr::Set(s) => {
            collect_expr_local_decls(&s.target, out);
            collect_expr_local_decls(&s.args, out);
            if let Some(c) = &s.cond {
                collect_expr_local_decls(c, out);
            }
        }
        Expr::ContentRef(c) => {
            if let Some(b) = &c.body {
                collect_expr_local_decls(b, out);
            }
        }
        Expr::Select(s) => collect_expr_local_decls(&s.lhs, out),
        Expr::Import(i) => {
            out.insert(i.decl.decl.clone());
            collect_expr_local_decls(&i.source, out);
        }
        Expr::Include(i) => collect_expr_local_decls(&i.source, out),
        Expr::Contextual(e) => collect_expr_local_decls(e, out),
        Expr::Conditional(i) => {
            collect_expr_local_decls(&i.cond, out);
            collect_expr_local_decls(&i.then, out);
            collect_expr_local_decls(&i.else_, out);
        }
        Expr::WhileLoop(w) => {
            collect_expr_local_decls(&w.cond, out);
            collect_expr_local_decls(&w.body, out);
        }
        Expr::ForLoop(f) => {
            let mut vec = Vec::new();
            collect_pattern_decls(&f.pattern, &mut vec);
            out.extend(vec);
            collect_expr_local_decls(&f.iter, out);
            collect_expr_local_decls(&f.body, out);
        }
        Expr::Ref(_) | Expr::Type(_) | Expr::Decl(_) | Expr::Star => {}
    }
}

fn record_callee_expr(
    callee: &Expr,
    callees: &mut FxHashSet<DeclExpr>,
    called_names: &mut FxHashSet<Interned<str>>,
) {
    match callee {
        Expr::Ref(r) => {
            if let Some(Expr::Decl(target)) = &r.root {
                callees.insert(target.clone());
                let name = target.name();
                if !name.is_empty() {
                    called_names.insert(name.clone());
                }
            } else if r.decl.is_def() {
                callees.insert(r.decl.clone());
            }
            let name = r.decl.name();
            if !name.is_empty() {
                called_names.insert(name.clone());
            }
        }
        Expr::Select(sel) => {
            let key_name = sel.key.name();
            if key_name.as_ref() == "with" {
                record_callee_expr(&sel.lhs, callees, called_names);
            } else if !key_name.is_empty() {
                called_names.insert(key_name.clone());
            }
        }
        _ => {}
    }
}

fn collect_refs_in_func(
    func: &FuncExpr,
    local_decls: &FxHashSet<DeclExpr>,
    captures: &mut FxHashSet<DeclExpr>,
    callees: &mut FxHashSet<DeclExpr>,
    called_names: &mut FxHashSet<Interned<str>>,
) {
    for p in &func.params.pos {
        if let Pattern::Expr(e) = p.as_ref() {
            collect_refs_in_expr(e, local_decls, captures, callees, called_names);
        }
    }
    for (_, p) in &func.params.named {
        if let Pattern::Expr(e) = p.as_ref() {
            collect_refs_in_expr(e, local_decls, captures, callees, called_names);
        }
    }
    if let Some((_, p)) = &func.params.spread_left
        && let Pattern::Expr(e) = p.as_ref()
    {
        collect_refs_in_expr(e, local_decls, captures, callees, called_names);
    }
    if let Some((_, p)) = &func.params.spread_right
        && let Pattern::Expr(e) = p.as_ref()
    {
        collect_refs_in_expr(e, local_decls, captures, callees, called_names);
    }
    collect_refs_in_expr(&func.body, local_decls, captures, callees, called_names);
}

fn collect_refs_in_expr(
    expr: &Expr,
    local_decls: &FxHashSet<DeclExpr>,
    captures: &mut FxHashSet<DeclExpr>,
    callees: &mut FxHashSet<DeclExpr>,
    called_names: &mut FxHashSet<Interned<str>>,
) {
    match expr {
        Expr::Block(items) => {
            for item in items.iter() {
                collect_refs_in_expr(item, local_decls, captures, callees, called_names);
            }
        }
        Expr::Array(a) | Expr::Dict(a) | Expr::Args(a) => {
            for arg in &a.args {
                match arg {
                    ArgExpr::Pos(e) | ArgExpr::Spread(e) => {
                        collect_refs_in_expr(e, local_decls, captures, callees, called_names);
                    }
                    ArgExpr::Named(pair) => {
                        collect_refs_in_expr(&pair.1, local_decls, captures, callees, called_names);
                    }
                    ArgExpr::NamedRt(pair) => {
                        collect_refs_in_expr(&pair.0, local_decls, captures, callees, called_names);
                        collect_refs_in_expr(&pair.1, local_decls, captures, callees, called_names);
                    }
                }
            }
        }
        Expr::Pattern(p) => {
            if let Pattern::Expr(e) = p.as_ref() {
                collect_refs_in_expr(e, local_decls, captures, callees, called_names);
            }
        }
        Expr::Element(el) => {
            for c in &el.content {
                collect_refs_in_expr(c, local_decls, captures, callees, called_names);
            }
        }
        Expr::Unary(u) => collect_refs_in_expr(&u.lhs, local_decls, captures, callees, called_names),
        Expr::Binary(b) => {
            collect_refs_in_expr(&b.operands.0, local_decls, captures, callees, called_names);
            collect_refs_in_expr(&b.operands.1, local_decls, captures, callees, called_names);
        }
        Expr::Apply(a) => {
            record_callee_expr(&a.callee, callees, called_names);
            collect_refs_in_expr(&a.callee, local_decls, captures, callees, called_names);
            collect_refs_in_expr(&a.args, local_decls, captures, callees, called_names);
        }
        Expr::Func(f) => collect_refs_in_func(f, local_decls, captures, callees, called_names),
        Expr::Let(l) => {
            if let Some(b) = &l.body {
                collect_refs_in_expr(b, local_decls, captures, callees, called_names);
            }
        }
        Expr::Show(s) => {
            if let Some(sel) = &s.selector {
                collect_refs_in_expr(sel, local_decls, captures, callees, called_names);
            }
            record_callee_expr(&s.edit, callees, called_names);
            collect_refs_in_expr(&s.edit, local_decls, captures, callees, called_names);
        }
        Expr::Set(s) => {
            collect_refs_in_expr(&s.target, local_decls, captures, callees, called_names);
            collect_refs_in_expr(&s.args, local_decls, captures, callees, called_names);
            if let Some(c) = &s.cond {
                collect_refs_in_expr(c, local_decls, captures, callees, called_names);
            }
        }
        Expr::Ref(r) => collect_ref_expr(r, local_decls, captures, callees, called_names),
        Expr::ContentRef(c) => {
            if let Some(b) = &c.body {
                collect_refs_in_expr(b, local_decls, captures, callees, called_names);
            }
        }
        Expr::Select(s) => collect_refs_in_expr(&s.lhs, local_decls, captures, callees, called_names),
        Expr::Import(i) => collect_refs_in_expr(&i.source, local_decls, captures, callees, called_names),
        Expr::Include(i) => collect_refs_in_expr(&i.source, local_decls, captures, callees, called_names),
        Expr::Contextual(e) => collect_refs_in_expr(e, local_decls, captures, callees, called_names),
        Expr::Conditional(i) => {
            collect_refs_in_expr(&i.cond, local_decls, captures, callees, called_names);
            collect_refs_in_expr(&i.then, local_decls, captures, callees, called_names);
            collect_refs_in_expr(&i.else_, local_decls, captures, callees, called_names);
        }
        Expr::WhileLoop(w) => {
            collect_refs_in_expr(&w.cond, local_decls, captures, callees, called_names);
            collect_refs_in_expr(&w.body, local_decls, captures, callees, called_names);
        }
        Expr::ForLoop(f) => {
            collect_refs_in_expr(&f.iter, local_decls, captures, callees, called_names);
            collect_refs_in_expr(&f.body, local_decls, captures, callees, called_names);
        }
        Expr::Decl(d) => {
            if d.is_def() && !local_decls.contains(d) {
                captures.insert(d.clone());
            }
        }
        Expr::Type(_) | Expr::Star => {}
    }
}

fn collect_ref_expr(
    r: &RefExpr,
    local_decls: &FxHashSet<DeclExpr>,
    captures: &mut FxHashSet<DeclExpr>,
    callees: &mut FxHashSet<DeclExpr>,
    called_names: &mut FxHashSet<Interned<str>>,
) {
    if r.decl.is_def() && !local_decls.contains(&r.decl) {
        captures.insert(r.decl.clone());
    }
    if let Some(root) = &r.root {
        collect_refs_in_expr(root, local_decls, captures, callees, called_names);
    }
}

// ============================================================================
// Position-Independent 128-bit Structural Fingerprinting (Span-Free)
// ============================================================================

struct FingerprintHasher {
    sip: DefaultHasher,
    fnv: u64,
}

impl FingerprintHasher {
    fn new() -> Self {
        Self {
            sip: DefaultHasher::new(),
            fnv: 0xcbf29ce484222325,
        }
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        self.sip.write(bytes);
        for &b in bytes {
            self.fnv ^= b as u64;
            self.fnv = self.fnv.wrapping_mul(0x100000001b3);
        }
    }

    fn write_tag(&mut self, tag: u16) {
        self.write_bytes(&tag.to_le_bytes());
    }

    fn write_u8(&mut self, v: u8) {
        self.write_bytes(&[v]);
    }

    fn write_u32(&mut self, v: u32) {
        self.write_bytes(&v.to_le_bytes());
    }

    fn write_u128(&mut self, v: u128) {
        self.write_bytes(&v.to_le_bytes());
    }

    fn write_str(&mut self, s: &str) {
        self.write_u32(s.len() as u32);
        self.write_bytes(s.as_bytes());
    }

    fn write_hashable<T: Hash>(&mut self, val: &T) {
        let mut h = DefaultHasher::new();
        val.hash(&mut h);
        self.write_bytes(&h.finish().to_le_bytes());
    }

    fn finish(self) -> u128 {
        ((self.sip.finish() as u128) << 64) | (self.fnv as u128)
    }
}

struct FingerprintCtx<'a> {
    fid: TypstFileId,
    top_decl_ordinals: &'a FxHashMap<DeclExpr, (Interned<str>, u32)>,
    local_ids: FxHashMap<DeclExpr, u32>,
    next_local: u32,
    h: FingerprintHasher,
}

impl<'a> FingerprintCtx<'a> {
    fn new(
        fid: TypstFileId,
        top_decl_ordinals: &'a FxHashMap<DeclExpr, (Interned<str>, u32)>,
    ) -> Self {
        Self {
            fid,
            top_decl_ordinals,
            local_ids: FxHashMap::default(),
            next_local: 0,
            h: FingerprintHasher::new(),
        }
    }

    fn bind_local(&mut self, decl: &DeclExpr) {
        let id = self.next_local;
        self.next_local += 1;
        self.local_ids.insert(decl.clone(), id);
        self.h.write_tag(0xD001);
        self.h.write_u32(id);
        self.h.write_str(decl.name());
    }

    fn hash_decl_ref(&mut self, decl: &DeclExpr) {
        if let Some(&id) = self.local_ids.get(decl) {
            self.h.write_tag(0xD101);
            self.h.write_u32(id);
            return;
        }
        if let Some((name, ord)) = self.top_decl_ordinals.get(decl) {
            self.h.write_tag(0xD102);
            self.h.write_str(name);
            self.h.write_u32(*ord);
            return;
        }
        match decl.as_ref() {
            Decl::Module(m) => {
                self.h.write_tag(0xD103);
                self.h.write_hashable(&m.fid);
                self.h.write_str(&m.name);
            }
            _ => {
                self.h.write_tag(0xD104);
                let ext_fid = decl.file_id().filter(|f| *f != self.fid);
                self.h.write_hashable(&ext_fid);
                self.h.write_str(decl.name());
            }
        }
    }

    fn hash_docstring(&mut self, docs: Option<&DocString>) {
        let Some(docs) = docs else {
            self.h.write_u8(0);
            return;
        };
        self.h.write_u8(1);
        if let Some(ret) = &docs.res_ty {
            self.h.write_u8(1);
            self.hash_ty(ret);
        } else {
            self.h.write_u8(0);
        }
        self.h.write_u32(docs.vars.len() as u32);
        for (name, var_doc) in &docs.vars {
            self.h.write_str(name);
            if let Some(ty) = &var_doc.ty {
                self.h.write_u8(1);
                self.hash_ty(ty);
            } else {
                self.h.write_u8(0);
            }
        }
    }

    fn hash_ty(&mut self, ty: &Ty) {
        self.hash_ty_rec(ty, 0);
    }

    fn hash_ty_rec(&mut self, ty: &Ty, depth: usize) {
        if depth > 32 {
            self.h.write_tag(0x7FFF);
            return;
        }
        match ty {
            Ty::Any => self.h.write_tag(0x7000),
            Ty::Boolean(b) => {
                self.h.write_tag(0x7001);
                self.h.write_hashable(b);
            }
            Ty::Builtin(b) => {
                self.h.write_tag(0x7002);
                match b {
                    BuiltinTy::Module(d) => self.hash_decl_ref(d),
                    other => self.h.write_hashable(other),
                }
            }
            Ty::Value(v) => {
                // Hash value without its source Span.
                self.h.write_tag(0x7003);
                self.h.write_hashable(&v.val);
            }
            Ty::Var(v) => {
                self.h.write_tag(0x7004);
                self.hash_decl_ref(&v.def);
            }
            Ty::Array(e) => {
                self.h.write_tag(0x7005);
                self.hash_ty_rec(e, depth + 1);
            }
            Ty::Tuple(ts) => {
                self.h.write_tag(0x7006);
                self.h.write_u32(ts.len() as u32);
                for t in ts.iter() {
                    self.hash_ty_rec(t, depth + 1);
                }
            }
            Ty::Union(ts) => {
                self.h.write_tag(0x7007);
                self.h.write_u32(ts.len() as u32);
                for t in ts.iter() {
                    self.hash_ty_rec(t, depth + 1);
                }
            }
            Ty::Inter(ts) => {
                self.h.write_tag(0x7008);
                self.h.write_u32(ts.len() as u32);
                for t in ts.iter() {
                    self.hash_ty_rec(t, depth + 1);
                }
            }
            Ty::Neg(inner) => {
                self.h.write_tag(0x7009);
                self.hash_ty_rec(inner, depth + 1);
            }
            Ty::Dict(rec) => {
                self.h.write_tag(0x700A);
                self.h.write_u32(rec.names.names.len() as u32);
                for (n, t) in rec.names.names.iter().zip(rec.types.iter()) {
                    self.h.write_str(n);
                    self.hash_ty_rec(t, depth + 1);
                }
            }
            Ty::WithRecord(ext) => {
                self.h.write_tag(0x700B);
                self.hash_ty_rec(&ext.base, depth + 1);
                for (n, t) in ext.fields.names.names.iter().zip(ext.fields.types.iter()) {
                    self.h.write_str(n);
                    self.hash_ty_rec(t, depth + 1);
                }
            }
            Ty::Func(sig) | Ty::Args(sig) | Ty::Pattern(sig) => {
                self.h.write_tag(match ty {
                    Ty::Func(_) => 0x700C,
                    Ty::Args(_) => 0x700D,
                    _ => 0x700E,
                });
                self.h.write_u32(sig.inputs.len() as u32);
                for t in sig.inputs.iter() {
                    self.hash_ty_rec(t, depth + 1);
                }
                if let Some(b) = &sig.body {
                    self.h.write_u8(1);
                    self.hash_ty_rec(b, depth + 1);
                } else {
                    self.h.write_u8(0);
                }
            }
            Ty::Param(p) => {
                self.h.write_tag(0x700F);
                self.h.write_str(&p.name);
                self.hash_ty_rec(&p.ty, depth + 1);
            }
            Ty::Select(s) => {
                self.h.write_tag(0x7010);
                self.h.write_str(&s.select);
                self.hash_ty_rec(&s.ty, depth + 1);
            }
            Ty::Unary(u) => {
                self.h.write_tag(0x7011);
                self.h.write_u8(u.op as u8);
                self.hash_ty_rec(&u.lhs, depth + 1);
            }
            Ty::Binary(b) => {
                self.h.write_tag(0x7012);
                self.h.write_hashable(&b.op);
                let [l, r] = b.operands();
                self.hash_ty_rec(l, depth + 1);
                self.hash_ty_rec(r, depth + 1);
            }
            Ty::If(i) => {
                self.h.write_tag(0x7013);
                self.hash_ty_rec(&i.cond, depth + 1);
                self.hash_ty_rec(&i.then, depth + 1);
                self.hash_ty_rec(&i.else_, depth + 1);
            }
            Ty::With(w) => {
                self.h.write_tag(0x7014);
                self.hash_ty_rec(&w.sig, depth + 1);
                for t in w.with.inputs.iter() {
                    self.hash_ty_rec(t, depth + 1);
                }
            }
            Ty::Let(b) => {
                self.h.write_tag(0x7015);
                for t in &b.lbs {
                    self.hash_ty_rec(t, depth + 1);
                }
                self.h.write_tag(0x7016);
                for t in &b.ubs {
                    self.hash_ty_rec(t, depth + 1);
                }
            }
        }
    }

    fn hash_pattern(&mut self, pat: &Pattern) {
        match pat {
            Pattern::Simple(d) => {
                self.h.write_tag(0x5001);
                self.bind_local(d);
            }
            Pattern::Sig(sig) => {
                self.h.write_tag(0x5002);
                self.hash_pattern_sig(sig);
            }
            Pattern::Expr(e) => {
                self.h.write_tag(0x5003);
                self.hash_expr(e);
            }
        }
    }

    fn hash_pattern_sig(&mut self, sig: &PatternSig) {
        self.h.write_u32(sig.pos.len() as u32);
        for p in &sig.pos {
            self.hash_pattern(p);
        }
        self.h.write_u32(sig.named.len() as u32);
        for (d, p) in &sig.named {
            self.bind_local(d);
            self.hash_pattern(p);
        }
        if let Some((d, p)) = &sig.spread_left {
            self.h.write_u8(1);
            self.bind_local(d);
            self.hash_pattern(p);
        } else {
            self.h.write_u8(0);
        }
        if let Some((d, p)) = &sig.spread_right {
            self.h.write_u8(1);
            self.bind_local(d);
            self.hash_pattern(p);
        } else {
            self.h.write_u8(0);
        }
    }

    fn hash_func(&mut self, func: &FuncExpr) {
        self.h.write_tag(0x6001);
        self.bind_local(&func.decl);
        self.hash_pattern_sig(&func.params);
        self.hash_expr(&func.body);
    }

    fn hash_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Block(items) => {
                self.h.write_tag(0x1001);
                self.h.write_u32(items.len() as u32);
                for it in items.iter() {
                    self.hash_expr(it);
                }
            }
            Expr::Array(a) | Expr::Dict(a) | Expr::Args(a) => {
                self.h.write_tag(match expr {
                    Expr::Array(_) => 0x1002,
                    Expr::Dict(_) => 0x1003,
                    _ => 0x1004,
                });
                self.h.write_u32(a.args.len() as u32);
                for arg in &a.args {
                    match arg {
                        ArgExpr::Pos(e) => {
                            self.h.write_u8(1);
                            self.hash_expr(e);
                        }
                        ArgExpr::Named(pair) => {
                            self.h.write_u8(2);
                            self.h.write_str(pair.0.name());
                            self.hash_expr(&pair.1);
                        }
                        ArgExpr::NamedRt(pair) => {
                            self.h.write_u8(3);
                            self.hash_expr(&pair.0);
                            self.hash_expr(&pair.1);
                        }
                        ArgExpr::Spread(e) => {
                            self.h.write_u8(4);
                            self.hash_expr(e);
                        }
                    }
                }
            }
            Expr::Pattern(p) => {
                self.h.write_tag(0x1005);
                self.hash_pattern(p);
            }
            Expr::Element(el) => {
                self.h.write_tag(0x1006);
                self.h.write_hashable(&el.elem);
                self.h.write_u32(el.content.len() as u32);
                for c in &el.content {
                    self.hash_expr(c);
                }
            }
            Expr::Unary(u) => {
                self.h.write_tag(0x1007);
                self.h.write_u8(u.op as u8);
                self.hash_expr(&u.lhs);
            }
            Expr::Binary(b) => {
                self.h.write_tag(0x1008);
                self.h.write_hashable(&b.op);
                self.hash_expr(&b.operands.0);
                self.hash_expr(&b.operands.1);
            }
            Expr::Apply(a) => {
                self.h.write_tag(0x1009);
                self.hash_expr(&a.callee);
                self.hash_expr(&a.args);
            }
            Expr::Func(f) => self.hash_func(f),
            Expr::Let(l) => {
                self.h.write_tag(0x100A);
                if let Some(b) = &l.body {
                    self.h.write_u8(1);
                    self.hash_expr(b);
                } else {
                    self.h.write_u8(0);
                }
                self.hash_pattern(&l.pattern);
            }
            Expr::Show(s) => {
                self.h.write_tag(0x100B);
                if let Some(sel) = &s.selector {
                    self.h.write_u8(1);
                    self.hash_expr(sel);
                } else {
                    self.h.write_u8(0);
                }
                self.hash_expr(&s.edit);
            }
            Expr::Set(s) => {
                self.h.write_tag(0x100C);
                self.hash_expr(&s.target);
                self.hash_expr(&s.args);
                if let Some(c) = &s.cond {
                    self.h.write_u8(1);
                    self.hash_expr(c);
                } else {
                    self.h.write_u8(0);
                }
            }
            Expr::Ref(r) => {
                self.h.write_tag(0x100D);
                self.hash_decl_ref(&r.decl);
                if let Some(root) = &r.root {
                    self.h.write_u8(1);
                    self.hash_expr(root);
                } else {
                    self.h.write_u8(0);
                }
                if let Some(term) = &r.term {
                    self.h.write_u8(1);
                    self.hash_ty(term);
                } else {
                    self.h.write_u8(0);
                }
            }
            Expr::ContentRef(c) => {
                self.h.write_tag(0x100E);
                self.h.write_str(c.ident.name());
                if let Some(b) = &c.body {
                    self.h.write_u8(1);
                    self.hash_expr(b);
                } else {
                    self.h.write_u8(0);
                }
            }
            Expr::Select(s) => {
                self.h.write_tag(0x100F);
                self.h.write_str(s.key.name());
                self.hash_expr(&s.lhs);
            }
            Expr::Import(i) => {
                self.h.write_tag(0x1010);
                self.hash_expr(&i.source);
                self.hash_decl_ref(&i.decl.decl);
            }
            Expr::Include(i) => {
                self.h.write_tag(0x1011);
                self.hash_expr(&i.source);
            }
            Expr::Contextual(e) => {
                self.h.write_tag(0x1012);
                self.hash_expr(e);
            }
            Expr::Conditional(i) => {
                self.h.write_tag(0x1013);
                self.hash_expr(&i.cond);
                self.hash_expr(&i.then);
                self.hash_expr(&i.else_);
            }
            Expr::WhileLoop(w) => {
                self.h.write_tag(0x1014);
                self.hash_expr(&w.cond);
                self.hash_expr(&w.body);
            }
            Expr::ForLoop(f) => {
                self.h.write_tag(0x1015);
                self.hash_expr(&f.iter);
                self.hash_pattern(&f.pattern);
                self.hash_expr(&f.body);
            }
            Expr::Type(t) => {
                self.h.write_tag(0x1016);
                self.hash_ty(t);
            }
            Expr::Decl(d) => {
                self.h.write_tag(0x1017);
                self.hash_decl_ref(d);
            }
            Expr::Star => self.h.write_tag(0x1018),
        }
    }
}

fn fingerprint_func_scope(
    fid: TypstFileId,
    func: &FuncExpr,
    docs: Option<&DocString>,
    top_decl_ordinals: &FxHashMap<DeclExpr, (Interned<str>, u32)>,
) -> u128 {
    let mut ctx = FingerprintCtx::new(fid, top_decl_ordinals);
    ctx.hash_docstring(docs);
    ctx.hash_func(func);
    ctx.h.finish()
}

fn fingerprint_stmt(
    fid: TypstFileId,
    expr: &Expr,
    docstrings: &FxHashMap<DeclExpr, Arc<DocString>>,
    top_decl_ordinals: &FxHashMap<DeclExpr, (Interned<str>, u32)>,
) -> u128 {
    let mut ctx = FingerprintCtx::new(fid, top_decl_ordinals);
    if let Expr::Let(l) = expr {
        let mut bound = Vec::new();
        collect_pattern_decls(&l.pattern, &mut bound);
        for d in &bound {
            ctx.hash_docstring(docstrings.get(d).map(|ds| ds.as_ref()));
        }
    }
    ctx.hash_expr(expr);
    ctx.h.finish()
}
