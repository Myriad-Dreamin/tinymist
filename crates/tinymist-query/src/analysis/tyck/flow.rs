//! Flow-sensitive type narrowing for Typst conditionals, early-exit guards,
//! and assertions, backed by MLstruct boolean connectives (`Inter` / `Neg`)
//! and Disjoint-Tag DNF normalization.

use rustc_hash::FxHashMap;
use typst::foundations::Value;
use typst::syntax::ast;

use super::*;
use crate::syntax::{ArgExpr, DeclExpr, Expr, UnaryOp};
use crate::ty::dnf::normalize_boolean;

/// A map of variable declarations to narrowing predicate types active in a
/// branch or post-guard flow state.
pub(crate) type NarrowMap = FxHashMap<DeclExpr, Ty>;

/// Positive (`then`) and negative (`else`) narrowing environments extracted
/// from a boolean condition expression.
#[derive(Default, Debug, Clone)]
pub(crate) struct BranchNarrowing {
    pub then_env: NarrowMap,
    pub else_env: NarrowMap,
}

impl BranchNarrowing {
    fn swap(self) -> Self {
        Self {
            then_env: self.else_env,
            else_env: self.then_env,
        }
    }

    fn is_empty(&self) -> bool {
        self.then_env.is_empty() && self.else_env.is_empty()
    }
}

/// Merges two narrowing maps conjunctively (`cur & next`).
pub(crate) fn merge_narrow_maps(dst: &mut NarrowMap, src: NarrowMap) {
    for (decl, ty) in src {
        dst.entry(decl)
            .and_modify(|existing| {
                let combined = Ty::from_inter(vec![existing.clone(), ty.clone()]);
                *existing = normalize_boolean(&combined);
            })
            .or_insert(ty);
    }
}

impl TypeChecker<'_> {
    /// Extracts branch-sensitive variable narrowings from a condition `Expr`:
    /// - `type(x) == T` / `type(x) != T` -> `x & T` / `x & ~T`
    /// - `x == none` / `x != none` -> `x & None` / `x & ~None`
    /// - `x == auto` / `x != auto` -> `x & Auto` / `x & ~Auto`
    /// - `"k" in d` -> `d & {k: any}`
    /// - `not c`, `c1 and c2`, `c1 or c2` via De Morgan's laws.
    pub(crate) fn extract_branch_narrowing(&self, cond: &Expr) -> BranchNarrowing {
        match cond {
            Expr::Unary(un) if un.op == UnaryOp::Not => {
                self.extract_branch_narrowing(&un.lhs).swap()
            }
            Expr::Binary(bin) => {
                let [lhs, rhs] = bin.operands();
                match bin.op {
                    ast::BinOp::And => {
                        let mut a = self.extract_branch_narrowing(lhs);
                        let b = self.extract_branch_narrowing(rhs);
                        merge_narrow_maps(&mut a.then_env, b.then_env);
                        // De Morgan: `~(A & B) = ~A | ~B`, so no conjunctive else narrowing
                        // unless one side is empty; stay sound by clearing `else_env`.
                        a.else_env.clear();
                        a
                    }
                    ast::BinOp::Or => {
                        let mut a = self.extract_branch_narrowing(lhs);
                        let b = self.extract_branch_narrowing(rhs);
                        // De Morgan: `~(A | B) = ~A & ~B`.
                        a.then_env.clear();
                        merge_narrow_maps(&mut a.else_env, b.else_env);
                        a
                    }
                    ast::BinOp::Eq => self.extract_eq_narrowing(lhs, rhs),
                    ast::BinOp::Neq => self.extract_eq_narrowing(lhs, rhs).swap(),
                    ast::BinOp::In => self.extract_in_narrowing(lhs, rhs),
                    ast::BinOp::NotIn => self.extract_in_narrowing(lhs, rhs).swap(),
                    _ => BranchNarrowing::default(),
                }
            }
            _ => BranchNarrowing::default(),
        }
    }

    fn extract_eq_narrowing(&self, lhs: &Expr, rhs: &Expr) -> BranchNarrowing {
        // Pattern 1: `type(x) == T` or `T == type(x)`
        if let Some((decl, ty)) = self
            .match_typeof_eq(lhs, rhs)
            .or_else(|| self.match_typeof_eq(rhs, lhs))
        {
            let mut res = BranchNarrowing::default();
            res.then_env.insert(decl.clone(), ty.clone());
            res.else_env.insert(decl, Ty::Neg(ty.into()));
            return res;
        }

        // Pattern 2: `x == none` / `x == auto` (or reversed)
        if let Some((decl, ty)) = self
            .match_singleton_eq(lhs, rhs)
            .or_else(|| self.match_singleton_eq(rhs, lhs))
        {
            let mut res = BranchNarrowing::default();
            res.then_env.insert(decl.clone(), ty.clone());
            res.else_env.insert(decl, Ty::Neg(ty.into()));
            return res;
        }

        BranchNarrowing::default()
    }

    fn extract_in_narrowing(&self, key_expr: &Expr, container_expr: &Expr) -> BranchNarrowing {
        let Some(decl) = Self::extract_ref_decl(container_expr) else {
            return BranchNarrowing::default();
        };
        let Some(key_str) = Self::extract_const_str(key_expr) else {
            return BranchNarrowing::default();
        };
        let mut res = BranchNarrowing::default();
        res.then_env
            .insert(decl, Ty::Dict(RecordTy::new(vec![(key_str, Ty::Any)])));
        res
    }

    fn match_typeof_eq(&self, maybe_typeof: &Expr, maybe_ty: &Expr) -> Option<(DeclExpr, Ty)> {
        let Expr::Apply(apply) = maybe_typeof else {
            return None;
        };
        if !Self::is_typeof_callee(&apply.callee) {
            return None;
        }
        let Expr::Args(args) = &apply.args else {
            return None;
        };
        if args.args.len() != 1 {
            return None;
        }
        let ArgExpr::Pos(arg) = &args.args[0] else {
            return None;
        };
        let decl = Self::extract_ref_decl(arg)?;
        let ty = Self::extract_typst_type_expr(maybe_ty)?;
        Some((decl, ty))
    }

    fn match_singleton_eq(&self, maybe_var: &Expr, maybe_lit: &Expr) -> Option<(DeclExpr, Ty)> {
        let decl = Self::extract_ref_decl(maybe_var)?;
        let ty = Self::extract_singleton_expr(maybe_lit)?;
        Some((decl, ty))
    }

    fn is_typeof_callee(expr: &Expr) -> bool {
        match expr {
            Expr::Ref(r) => {
                r.decl.name().as_ref() == "type"
                    || matches!(
                        &r.term,
                        Some(Ty::Builtin(BuiltinTy::Type(t))) if *t == typst::foundations::Type::of::<typst::foundations::Type>()
                    )
                    || matches!(
                        &r.term,
                        Some(Ty::Value(v)) if matches!(v.val, Value::Type(t) if t == typst::foundations::Type::of::<typst::foundations::Type>())
                    )
            }
            Expr::Select(sel) => sel.key.name().as_ref() == "type",
            _ => false,
        }
    }

    pub(crate) fn extract_ref_decl(expr: &Expr) -> Option<DeclExpr> {
        match expr {
            Expr::Ref(r) => Some(r.decl.clone()),
            _ => None,
        }
    }

    fn extract_const_str(expr: &Expr) -> Option<Interned<str>> {
        match expr {
            Expr::Type(Ty::Value(ins)) => match &ins.val {
                Value::Str(s) => Some(Interned::new_str(s.as_str())),
                _ => None,
            },
            _ => None,
        }
    }

    fn extract_singleton_expr(expr: &Expr) -> Option<Ty> {
        let resolve = |ty: &Ty| match ty {
            Ty::Builtin(BuiltinTy::None) => Some(Ty::Builtin(BuiltinTy::None)),
            Ty::Builtin(BuiltinTy::Auto) => Some(Ty::Builtin(BuiltinTy::Auto)),
            Ty::Value(ins) => match ins.val {
                Value::None => Some(Ty::Builtin(BuiltinTy::None)),
                Value::Auto => Some(Ty::Builtin(BuiltinTy::Auto)),
                _ => None,
            },
            _ => None,
        };
        match expr {
            Expr::Type(ty) => resolve(ty),
            Expr::Ref(r) => r.term.as_ref().and_then(resolve).or_else(|| {
                match r.decl.name().as_ref() {
                    "none" => Some(Ty::Builtin(BuiltinTy::None)),
                    "auto" => Some(Ty::Builtin(BuiltinTy::Auto)),
                    _ => None,
                }
            }),
            _ => None,
        }
    }

    fn extract_typst_type_expr(expr: &Expr) -> Option<Ty> {
        let resolve_ty_val = |ty: &Ty| -> Option<Ty> {
            match ty {
                Ty::Builtin(BuiltinTy::Type(t)) | Ty::Builtin(BuiltinTy::TypeType(t)) => {
                    if *t == typst::foundations::Type::of::<typst::foundations::NoneValue>() {
                        Some(Ty::Builtin(BuiltinTy::None))
                    } else if *t == typst::foundations::Type::of::<typst::foundations::AutoValue>()
                    {
                        Some(Ty::Builtin(BuiltinTy::Auto))
                    } else {
                        Some(Ty::Builtin(BuiltinTy::Type(*t)))
                    }
                }
                Ty::Value(ins) => match ins.val {
                    Value::Type(t) => {
                        if t == typst::foundations::Type::of::<typst::foundations::NoneValue>() {
                            Some(Ty::Builtin(BuiltinTy::None))
                        } else if t
                            == typst::foundations::Type::of::<typst::foundations::AutoValue>()
                        {
                            Some(Ty::Builtin(BuiltinTy::Auto))
                        } else {
                            Some(Ty::Builtin(BuiltinTy::Type(t)))
                        }
                    }
                    _ => None,
                },
                _ => None,
            }
        };

        match expr {
            Expr::Type(ty) => resolve_ty_val(ty),
            Expr::Ref(r) => r.term.as_ref().and_then(resolve_ty_val),
            Expr::Select(sel) => {
                // Handle `std.length`, `std.array`, `std.dictionary`, etc.
                let name = sel.key.name();
                let ty = match name.as_ref() {
                    "none" => return Some(Ty::Builtin(BuiltinTy::None)),
                    "auto" => return Some(Ty::Builtin(BuiltinTy::Auto)),
                    "bool" => typst::foundations::Type::of::<bool>(),
                    "int" => typst::foundations::Type::of::<i64>(),
                    "float" => typst::foundations::Type::of::<f64>(),
                    "str" => typst::foundations::Type::of::<typst::foundations::Str>(),
                    "array" => typst::foundations::Type::of::<typst::foundations::Array>(),
                    "dictionary" => typst::foundations::Type::of::<typst::foundations::Dict>(),
                    "content" => typst::foundations::Type::of::<typst::foundations::Content>(),
                    "function" => typst::foundations::Type::of::<typst::foundations::Func>(),
                    "length" => typst::foundations::Type::of::<typst::layout::Length>(),
                    "color" => typst::foundations::Type::of::<typst::visualize::Color>(),
                    _ => return None,
                };
                Some(Ty::Builtin(BuiltinTy::Type(ty)))
            }
            _ => None,
        }
    }

    /// Applies `narrow` into `self.flow_env` (conjunctively intersecting with
    /// any existing narrowing on each declaration).
    pub(crate) fn apply_narrowing(&mut self, narrow: NarrowMap) {
        merge_narrow_maps(&mut self.flow_env, narrow);
    }

    /// Returns the narrowed view of `base` for `decl` if a flow-sensitive
    /// narrowing is currently active in `self.flow_env`.
    pub(crate) fn narrow_var_ty(&self, decl: &DeclExpr, base: Ty) -> Ty {
        let Some(pred) = self.flow_env.get(decl) else {
            return base;
        };
        // If the variable has concrete lower bounds already, evaluate the
        // boolean narrowing directly on a flattened view while keeping `base`
        // (so downstream constraints still flow into the original variable).
        if let Ty::Var(var) = &base
            && let Some(entry) = self.info.vars.get(&var.def)
        {
            let lbs: Vec<Ty> = entry.bounds.bounds().read().lbs.iter().cloned().collect();
            if !lbs.is_empty() && lbs.iter().all(|b| !matches!(b, Ty::Var(_))) {
                let concrete = Ty::from_types(lbs.into_iter());
                let narrowed = normalize_boolean(&Ty::from_inter(vec![concrete, pred.clone()]));
                if !matches!(narrowed, Ty::Builtin(BuiltinTy::Never) | Ty::Any) {
                    return Ty::from_inter(vec![base, narrowed]);
                }
            }
        }
        Ty::from_inter(vec![base, pred.clone()])
    }

    /// Extracts positive narrowing from `assert(cond, ...)` statements so
    /// subsequent statements benefit from asserted type/non-none facts.
    pub(crate) fn extract_assert_narrowing(&self, expr: &Expr) -> NarrowMap {
        let Expr::Apply(apply) = expr else {
            return NarrowMap::default();
        };
        let is_assert = match &apply.callee {
            Expr::Ref(r) => r.decl.name().as_ref() == "assert",
            _ => false,
        };
        if !is_assert {
            return NarrowMap::default();
        }
        let Expr::Args(args) = &apply.args else {
            return NarrowMap::default();
        };
        if let Some(ArgExpr::Pos(cond)) = args.args.first() {
            let bn = self.extract_branch_narrowing(cond);
            if !bn.is_empty() {
                return bn.then_env;
            }
        }
        NarrowMap::default()
    }
}

#[cfg(test)]
mod tests {
    use crate::ty::{BuiltinTy, Ty};

    #[test]
    fn flow_narrowing_removes_none_after_early_return_guard() {
        let source = r#"
#let f(x) = {
  let v = if true { none } else { (alpha: 1, beta: "hi") }
  if v == none {
    return none
  }
  v
}
"#;
        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);
                let f_var = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "f")
                    .expect("f must exist");
                let Ty::Func(sig) = info.simplify(f_var.as_type(), true) else {
                    panic!("expected func");
                };
                let body = format!("{:?}", sig.body);
                assert!(
                    body.contains("alpha") && body.contains("beta"),
                    "expected narrowed record return type, got: {body}"
                );
            });
        });
    }

    #[test]
    fn block_joiner_concatenates_tuples_and_merges_dicts() {
        let source = r#"
#let t() = {
  (1, 2)
  (3, 4)
}
#let d() = {
  (a: 1)
  (b: "hi")
}
#let assign-then-dict() = {
  let x = 1
  x = 2
  (ok: true)
}
"#;
        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);
                let ret_of = |name: &str| {
                    let b = info
                        .vars
                        .values()
                        .find(|v| v.name().as_ref() == name)
                        .unwrap();
                    let Ty::Func(sig) = info.simplify(b.as_type(), true) else {
                        panic!("expected func for {name}");
                    };
                    sig.body.clone().unwrap()
                };

                let t_ret = ret_of("t");
                assert!(
                    matches!(&t_ret, Ty::Tuple(elems) if elems.len() == 4),
                    "expected 4-element concatenated tuple, got: {t_ret:?}"
                );

                let d_ret = format!("{:?}", ret_of("d"));
                assert!(
                    d_ret.contains("\"a\"") && d_ret.contains("\"b\""),
                    "expected merged dict with a and b, got: {d_ret}"
                );

                let a_ret = format!("{:?}", ret_of("assign-then-dict"));
                assert!(
                    a_ret.contains("\"ok\""),
                    "expected assignment to be none-like and preserve (ok: true), got: {a_ret}"
                );
            });
        });
    }

    #[test]
    fn dict_plus_dict_produces_merged_record() {
        let source = r#"
#let base = (a: 1, b: "old")
#let merged = base + (b: 2, c: true)
"#;
        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);
                let m = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "merged")
                    .expect("merged must exist");
                let ty = info.simplify(m.as_type(), true);
                let desc = format!("{ty:?}");
                assert!(
                    desc.contains("\"a\"") && desc.contains("\"b\"") && desc.contains("\"c\""),
                    "expected merged dict with a, b, c, got: {desc}"
                );
                assert!(
                    !desc.contains("\"old\""),
                    "expected b to be overridden from \"old\" to 2, got: {desc}"
                );
            });
        });
    }

    #[test]
    fn assignment_expression_has_none_type() {
        let source = r#"
#let f() = {
  let x = 1
  x = 2
}
"#;
        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);
                let f = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "f")
                    .unwrap();
                let Ty::Func(sig) = info.simplify(f.as_type(), true) else {
                    panic!("expected func");
                };
                assert_eq!(sig.body, Some(Ty::Builtin(BuiltinTy::None)));
            });
        });
    }
}
