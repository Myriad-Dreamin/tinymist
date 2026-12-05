//! Per-scope type-checking outputs ([`ScopeTypeInfo`]), read-only cross-scope
//! query interface ([`ScopeOracle`]), and span-free 128-bit structural
//! fingerprinting for early-cutoff incremental validation.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;

use rustc_hash::FxHashMap;
use typst::syntax::Span;

use crate::docs::UntypedDefDocs;
use crate::prelude::TypstFileId;
use crate::syntax::{Decl, DeclExpr, ScopeId};
use crate::ty::hints::ValueHints;
use crate::ty::prelude::*;
use crate::ty::scheme::PolyScheme;

/// Span-free dependency identity recorded when one scope reads an interface
/// from another scope (same-file or cross-file).
///
/// Because every variant is completely independent of source byte spans, edits
/// that shift line numbers in a dependency file never break early-cutoff
/// validation in downstream scopes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ScopeDep {
    /// Dependency on a named `FuncScope`'s canonical [`PolyScheme`] hash.
    FuncScope(ScopeId),
    /// Dependency on a top-level `FileScope` binding's frozen type hash,
    /// identified span-freely by `(file, name, ordinal)`.
    FileBinding {
        /// Defining file id.
        fid: TypstFileId,
        /// Binding name.
        name: Interned<str>,
        /// Sequential 0-based ordinal distinguishing shadowed top-level bindings.
        ordinal: u32,
    },
    /// Dependency on a named module export (`fid.name`).
    ModuleExport {
        /// Exporting module file id.
        fid: TypstFileId,
        /// Exported symbol name.
        name: Interned<str>,
    },
}

/// Output specific to either a [`ScopeId::Func`] or a [`ScopeId::File`].
#[derive(Debug, Clone)]
pub enum ScopeTypeResult {
    /// Output of checking a named function scope: its raw signature and a
    /// lazily constructed compact canonical [`PolyScheme`] + 128-bit hash.
    Func {
        /// Function signature type (possibly wrapped in `Ty::With` for defaults).
        sig: Ty,
        /// Lazily built `(PolyScheme, scheme_hash)` — never computed for
        /// uncalled functions in cold single-revision runs.
        lazy_scheme: Arc<OnceLock<(Arc<PolyScheme>, u128)>>,
    },
    /// Output of checking a top-level file scope: sequential `let` exports in
    /// exact source order, final named module exports, and lazy per-decl frozen
    /// types and hashes for early-cutoff.
    File {
        /// Top-level bindings exported sequentially in source order
        /// (distinguishing shadowed declarations by `DeclExpr`).
        seq_exports: Vec<(DeclExpr, Ty)>,
        /// Final exported module interface keyed by symbol name.
        named_exports: FxHashMap<StrRef, Ty>,
        /// Span-free 128-bit hash of each exported declaration's frozen type
        /// (populated eagerly for captured bindings, lazily for uncaptured ones).
        export_hashes: Arc<Mutex<FxHashMap<DeclExpr, u128>>>,
        /// O(1) lookup map of each top-level exported declaration's frozen type.
        export_types: Arc<Mutex<FxHashMap<DeclExpr, Ty>>>,
    },
}

/// Span-free callee identity used to index outgoing/incoming calls across
/// revisions even when edits shift source spans inside the callee file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CalleeKey {
    /// Defining file id (`None` for detached/builtin declarations).
    pub fid: Option<TypstFileId>,
    /// Callee symbol name.
    pub name: StrRef,
}

impl CalleeKey {
    /// Builds a span-free [`CalleeKey`] from a callee declaration.
    pub fn from_decl(decl: &DeclExpr) -> Self {
        Self {
            fid: decl.file_id(),
            name: decl.name().clone(),
        }
    }
}

/// Immutable type-checking result produced for a single [`ScopeId`].
///
/// Every variable in `local_vars` is strictly owned by this scope and is never
/// mutated by any other scope.
#[derive(Debug, Clone)]
pub struct ScopeTypeInfo {
    /// Scope identifier (`File` or `Func`).
    pub scope_id: ScopeId,
    /// Span-free structural fingerprint of the scope's syntax body.
    pub body_fingerprint: u128,
    /// External/enclosing dependencies read via [`ScopeOracle`] while checking
    /// this scope: span-free `(ScopeDep, dep_interface_hash)` pairs for
    /// incremental early-cutoff validation.
    pub deps: Vec<(ScopeDep, u128)>,
    /// Type variables owned strictly by this scope.
    pub local_vars: FxHashMap<DeclExpr, TypeVarBounds>,
    /// Strictly read-only mirrors of foreign variables referenced inside this
    /// scope (enabling single-scope simplification without whole-file assembly).
    pub external_vars: FxHashMap<DeclExpr, TypeVarBounds>,
    /// Checked documentation attached to definitions in this scope.
    pub var_docs: FxHashMap<DeclExpr, Arc<UntypedDefDocs>>,
    /// Compact flat span-to-type witness table strictly inside this scope.
    pub mapping: Box<[(Span, Ty)]>,
    /// Raw outgoing call arguments recorded during Layer 1 symbolic checking,
    /// keyed span-freely by [`CalleeKey`]. Lazily simplified on demand by
    /// Layer 2 (`simplified_outgoing_calls`), eliminating eager simplification
    /// cost from Layer 1.
    pub outgoing_calls: FxHashMap<CalleeKey, Vec<Interned<ArgsTy>>>,
    /// Per-callee lazily simplified outgoing calls preserving caller parameter
    /// references for multi-hop symbolic substitution in Layer 2.
    pub simplified_outgoing_calls: Arc<Mutex<FxHashMap<CalleeKey, Vec<Interned<ArgsTy>>>>>,
    /// Scope-specific export result (`Func` scheme or `File` sequential exports).
    pub result: ScopeTypeResult,
}

impl ScopeTypeInfo {
    /// Gets the witnessed type at `site` inside this scope.
    pub fn type_of_span(&self, site: Span) -> Option<Ty> {
        let mut iter = self
            .mapping
            .iter()
            .filter_map(|(s, ty)| (*s == site).then(|| ty.clone()))
            .peekable();
        iter.peek()?;
        Some(Ty::iter_union(iter))
    }

    /// Lazily builds and returns the immutable [`PolyScheme`] and its 128-bit
    /// fingerprint if this is a `FuncScope`.
    pub fn func_scheme(&self) -> Option<(Arc<PolyScheme>, u128)> {
        match &self.result {
            ScopeTypeResult::Func { sig, lazy_scheme } => {
                let (scheme, hash) = lazy_scheme.get_or_init(|| {
                    let built = Arc::new(PolyScheme::build_with_fallback(
                        &self.local_vars,
                        &self.external_vars,
                        sig,
                    ));
                    let hash = built.fingerprint();
                    (built, hash)
                });
                Some((scheme.clone(), *hash))
            }
            ScopeTypeResult::File { .. } => None,
        }
    }

    /// Returns an already-built [`PolyScheme`] without triggering lazy
    /// construction (for forwarding into compatibility `TypeInfo` only when a
    /// callee was actually invoked).
    pub fn cached_func_scheme(&self) -> Option<Arc<PolyScheme>> {
        match &self.result {
            ScopeTypeResult::Func { lazy_scheme, .. } => lazy_scheme.get().map(|(s, _)| s.clone()),
            ScopeTypeResult::File { .. } => None,
        }
    }

    /// Returns the interface fingerprint for early-cutoff comparison.
    pub fn interface_hash(&self) -> u128 {
        match &self.result {
            ScopeTypeResult::Func { .. } => self.func_scheme().map(|(_, h)| h).unwrap_or(0),
            ScopeTypeResult::File {
                seq_exports,
                export_hashes,
                ..
            } => {
                let hashes = export_hashes.lock();
                let mut h = TyFingerprinter::new();
                h.write_tag(0xF11E);
                h.write_u32(seq_exports.len() as u32);
                for (decl, _) in seq_exports {
                    h.write_str(decl.name());
                    h.write_u128(hashes.get(decl).copied().unwrap_or(0));
                }
                h.finish()
            }
        }
    }
}

/// Read-only oracle for querying types and polymorphic schemes owned by OTHER
/// scopes (both same-file and cross-file) without ever mutating them.
pub trait ScopeOracle {
    /// Read-only lookup of a function's immutable polymorphic scheme, its
    /// span-free dependency key, and its 128-bit interface hash.
    fn scheme_of(&mut self, decl: &DeclExpr) -> Option<(Arc<PolyScheme>, ScopeDep, u128)>;

    /// Read-only lookup of a value/binding's frozen type (from `FileScope`
    /// sequential prefix or external module export), its span-free dependency
    /// key, and its 128-bit hash.
    fn binding_type_of(&mut self, decl: &DeclExpr) -> Option<(Ty, ScopeDep, u128)>;

    /// Read-only lookup of a module export (`mod.item`), returning its
    /// optional declaration, frozen type, span-free dependency key, and 128-bit
    /// hash.
    fn module_export(
        &mut self,
        fid: TypstFileId,
        name: &StrRef,
    ) -> Option<(Option<DeclExpr>, Ty, ScopeDep, u128)>;

    /// Read-only lookup of raw documentation for an external/enclosing decl.
    fn var_docs_of(&mut self, decl: &DeclExpr) -> Option<Arc<UntypedDefDocs>>;

    /// Called exclusively by `FileScope` as it evaluates top-level statements
    /// sequentially to publish its own newly frozen `let` bindings into its
    /// prefix table before evaluating later statements.
    fn publish_prefix_binding(
        &mut self,
        _decl: DeclExpr,
        _ty: Ty,
        _hash: u128,
        _scheme: Option<Arc<PolyScheme>>,
    ) {
    }
}

/// Computes a span-free 128-bit structural fingerprint of `ty` in `O(|DAG|)`.
///
/// Two semantically identical types located at different source spans (e.g.
/// after inserting lines above a function) produce the exact same fingerprint.
pub fn fingerprint_ty(ty: &Ty) -> u128 {
    let mut fp = TyFingerprinter::new();
    let mut memo = FxHashMap::default();
    fp.hash_ty(ty, &mut memo, 0);
    fp.finish()
}

/// Computes a span-free 128-bit structural fingerprint of a canonical
/// [`PolyScheme`].
pub fn fingerprint_scheme(scheme: &PolyScheme) -> u128 {
    let mut fp = TyFingerprinter::new();
    let mut memo = FxHashMap::default();
    fp.write_tag(0x5C4E);
    fp.write_u32(scheme.vars.len() as u32);
    for sv in &scheme.vars {
        fp.write_str(&sv.name);
        fp.hash_decl(&sv.def);
        fp.write_u8(sv.is_weak as u8);
        fp.write_u32(sv.lbs.len() as u32);
        for lb in &sv.lbs {
            fp.hash_ty(lb, &mut memo, 0);
        }
        fp.write_u32(sv.ubs.len() as u32);
        for ub in &sv.ubs {
            fp.hash_ty(ub, &mut memo, 0);
        }
        fp.hash_hints(&sv.hints.pos);
        fp.hash_hints(&sv.hints.neg);
    }
    fp.hash_ty(&scheme.body, &mut memo, 0);
    fp.finish()
}

struct TyFingerprinter {
    sip: DefaultHasher,
    fnv: u64,
}

impl TyFingerprinter {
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

    fn write_u64(&mut self, v: u64) {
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
        self.write_u64(h.finish());
    }

    fn finish(self) -> u128 {
        ((self.sip.finish() as u128) << 64) | (self.fnv as u128)
    }

    fn hash_decl(&mut self, decl: &DeclExpr) {
        match decl.as_ref() {
            Decl::Generated(id) => {
                self.write_tag(0xD001);
                self.write_hashable(id);
            }
            Decl::Module(m) => {
                self.write_tag(0xD002);
                self.write_hashable(&m.fid);
                self.write_str(&m.name);
            }
            _ => {
                // Span-free identity for named declarations.
                self.write_tag(0xD003);
                self.write_hashable(&decl.file_id());
                self.write_str(decl.name());
            }
        }
    }

    fn hash_hints(&mut self, hints: &ValueHints) {
        match hints {
            ValueHints::Top => self.write_tag(0x4100),
            ValueHints::Finite(items) => {
                self.write_tag(0x4101);
                self.write_u32(items.len() as u32);
                for ins in items.iter() {
                    // Span-free value hash.
                    self.write_hashable(&ins.val);
                }
            }
        }
    }

    fn hash_ty(
        &mut self,
        ty: &Ty,
        memo: &mut FxHashMap<(std::mem::Discriminant<Ty>, usize), u128>,
        depth: usize,
    ) {
        const MAX_DEPTH: usize = 64;
        if depth >= MAX_DEPTH {
            self.write_tag(0x7FFF);
            return;
        }
        if let Some(id) = ty.interned_id() {
            if let Some(&cached) = memo.get(&id) {
                self.write_tag(0x7FFE);
                self.write_u128(cached);
                return;
            }
            let mut sub = TyFingerprinter::new();
            sub.hash_ty_inner(ty, memo, depth + 1);
            let sub_fp = sub.finish();
            memo.insert(id, sub_fp);
            self.write_u128(sub_fp);
            return;
        }
        self.hash_ty_inner(ty, memo, depth + 1);
    }

    fn hash_ty_inner(
        &mut self,
        ty: &Ty,
        memo: &mut FxHashMap<(std::mem::Discriminant<Ty>, usize), u128>,
        depth: usize,
    ) {
        match ty {
            Ty::Any => self.write_tag(0x7000),
            Ty::Boolean(b) => {
                self.write_tag(0x7001);
                self.write_hashable(b);
            }
            Ty::Builtin(b) => {
                self.write_tag(0x7002);
                match b {
                    BuiltinTy::Module(d) => self.hash_decl(d),
                    other => self.write_hashable(other),
                }
            }
            Ty::Value(v) => {
                // Span-free value hash so moving a literal across lines preserves Eq.
                self.write_tag(0x7003);
                self.write_hashable(&v.val);
            }
            Ty::Var(v) => {
                self.write_tag(0x7004);
                self.write_str(&v.name);
                self.hash_decl(&v.def);
            }
            Ty::Array(e) => {
                self.write_tag(0x7005);
                self.hash_ty(e, memo, depth);
            }
            Ty::Tuple(ts) => {
                self.write_tag(0x7006);
                self.write_u32(ts.len() as u32);
                for t in ts.iter() {
                    self.hash_ty(t, memo, depth);
                }
            }
            Ty::Union(ts) => {
                self.write_tag(0x7007);
                self.write_u32(ts.len() as u32);
                for t in ts.iter() {
                    self.hash_ty(t, memo, depth);
                }
            }
            Ty::Inter(ts) => {
                self.write_tag(0x7008);
                self.write_u32(ts.len() as u32);
                for t in ts.iter() {
                    self.hash_ty(t, memo, depth);
                }
            }
            Ty::Neg(inner) => {
                self.write_tag(0x7009);
                self.hash_ty(inner, memo, depth);
            }
            Ty::Dict(rec) => {
                self.write_tag(0x700A);
                self.write_u32(rec.names.names.len() as u32);
                for (n, t) in rec.names.names.iter().zip(rec.types.iter()) {
                    self.write_str(n);
                    self.hash_ty(t, memo, depth);
                }
            }
            Ty::WithRecord(ext) => {
                self.write_tag(0x700B);
                self.hash_ty(&ext.base, memo, depth);
                for (n, t) in ext.fields.names.names.iter().zip(ext.fields.types.iter()) {
                    self.write_str(n);
                    self.hash_ty(t, memo, depth);
                }
            }
            Ty::Func(sig) | Ty::Args(sig) | Ty::Pattern(sig) => {
                self.write_tag(match ty {
                    Ty::Func(_) => 0x700C,
                    Ty::Args(_) => 0x700D,
                    _ => 0x700E,
                });
                self.write_u32(sig.name_started);
                self.write_u32(sig.names.names.len() as u32);
                for n in sig.names.names.iter() {
                    self.write_str(n);
                }
                self.write_u8(sig.spread_left as u8);
                self.write_u8(sig.spread_right as u8);
                self.write_u32(sig.inputs.len() as u32);
                for t in sig.inputs.iter() {
                    self.hash_ty(t, memo, depth);
                }
                if let Some(b) = &sig.body {
                    self.write_u8(1);
                    self.hash_ty(b, memo, depth);
                } else {
                    self.write_u8(0);
                }
            }
            Ty::Param(p) => {
                self.write_tag(0x700F);
                self.write_str(&p.name);
                self.hash_ty(&p.ty, memo, depth);
            }
            Ty::Select(s) => {
                self.write_tag(0x7010);
                self.write_str(&s.select);
                self.hash_ty(&s.ty, memo, depth);
            }
            Ty::Unary(u) => {
                self.write_tag(0x7011);
                self.write_u8(u.op as u8);
                self.hash_ty(&u.lhs, memo, depth);
            }
            Ty::Binary(b) => {
                self.write_tag(0x7012);
                self.write_hashable(&b.op);
                let [l, r] = b.operands();
                self.hash_ty(l, memo, depth);
                self.hash_ty(r, memo, depth);
            }
            Ty::If(i) => {
                self.write_tag(0x7013);
                self.hash_ty(&i.cond, memo, depth);
                self.hash_ty(&i.then, memo, depth);
                self.hash_ty(&i.else_, memo, depth);
            }
            Ty::With(w) => {
                self.write_tag(0x7014);
                self.hash_ty(&w.sig, memo, depth);
                for t in w.with.inputs.iter() {
                    self.hash_ty(t, memo, depth);
                }
            }
            Ty::Let(b) => {
                self.write_tag(0x7015);
                for t in &b.lbs {
                    self.hash_ty(t, memo, depth);
                }
                self.write_tag(0x7016);
                for t in &b.ubs {
                    self.hash_ty(t, memo, depth);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use typst::foundations::Value;
    use typst::syntax::Source;

    #[test]
    fn fingerprint_ty_ignores_literal_spans_and_memoizes_shared_dag() {
        let src = Source::detached("#let a = 42\n#let b = 42\n");
        let s1 = src.root().children().next().unwrap().span();
        let s2 = src.root().children().last().unwrap().span();

        let t1 = Ty::Value(InsTy::new_at(Value::Int(42), s1));
        let t2 = Ty::Value(InsTy::new_at(Value::Int(42), s2));
        let t3 = Ty::Value(InsTy::new_at(Value::Int(43), s1));

        assert_eq!(fingerprint_ty(&t1), fingerprint_ty(&t2));
        assert_ne!(fingerprint_ty(&t1), fingerprint_ty(&t3));

        // Depth-30 shared DAG (2^30 paths) must hash in microseconds.
        let mut dag = Ty::Builtin(BuiltinTy::Args);
        for _ in 0..30 {
            dag = Ty::Binary(TypeBinary::new(
                typst::syntax::ast::BinOp::Add,
                dag.clone(),
                dag,
            ));
        }
        assert_ne!(fingerprint_ty(&dag), 0);
    }
}
