//! Flow-sensitive type narrowing for Typst conditionals, early-exit guards,
//! and assertions, backed by boolean connectives (`Inter` / `Neg`)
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
        let Some(decl) = self.extract_ref_decl(container_expr) else {
            return BranchNarrowing::default();
        };
        let Some(key_str) = Self::extract_const_str(key_expr) else {
            return BranchNarrowing::default();
        };
        // In Typst, `"k" in x` succeeds for dictionaries containing `"k"`,
        // as well as strings, arrays, and modules.
        let record = Ty::Dict(RecordTy::new(vec![(key_str, Ty::Any)]));
        let container_ty = Ty::from_types(
            [
                record,
                Ty::Builtin(BuiltinTy::Type(typst::foundations::Type::of::<
                    typst::foundations::Str,
                >())),
                Ty::Builtin(BuiltinTy::Type(typst::foundations::Type::of::<
                    typst::foundations::Array,
                >())),
                Ty::Builtin(BuiltinTy::Type(typst::foundations::Type::of::<
                    typst::foundations::Module,
                >())),
            ]
            .into_iter(),
        );
        let mut res = BranchNarrowing::default();
        res.then_env.insert(decl, container_ty);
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
        let decl = self.extract_ref_decl(arg)?;
        let ty = Self::extract_typst_type_expr(maybe_ty)?;
        Some((decl, ty))
    }

    fn match_singleton_eq(&self, maybe_var: &Expr, maybe_lit: &Expr) -> Option<(DeclExpr, Ty)> {
        let decl = self.extract_ref_decl(maybe_var)?;
        let ty = Self::extract_singleton_expr(maybe_lit)?;
        Some((decl, ty))
    }

    fn is_typeof_callee(expr: &Expr) -> bool {
        match expr {
            Expr::Ref(r) => {
                r.root.is_none()
                    && (r.decl.name().as_ref() == "type"
                        || matches!(
                            &r.term,
                            Some(Ty::Builtin(BuiltinTy::Type(t))) if *t == typst::foundations::Type::of::<typst::foundations::Type>()
                        )
                        || matches!(
                            &r.term,
                            Some(Ty::Value(v)) if matches!(v.val, Value::Type(t) if t == typst::foundations::Type::of::<typst::foundations::Type>())
                        ))
            }
            Expr::Select(sel) => {
                sel.key.name().as_ref() == "type"
                    && matches!(&sel.lhs, Expr::Ref(r) if r.root.is_none() && r.decl.name().as_ref() == "std")
            }
            _ => false,
        }
    }

    pub(crate) fn extract_ref_decl(&self, expr: &Expr) -> Option<DeclExpr> {
        match expr {
            Expr::Decl(decl) => Some(decl.clone()),
            Expr::Ref(r) => {
                if self.info.vars.contains_key(&r.decl) {
                    Some(r.decl.clone())
                } else if let Some(root) = &r.root {
                    self.extract_ref_decl(root)
                } else {
                    None
                }
            }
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
        match expr {
            Expr::Type(Ty::Builtin(BuiltinTy::None)) => Some(Ty::Builtin(BuiltinTy::None)),
            Expr::Type(Ty::Builtin(BuiltinTy::Auto)) => Some(Ty::Builtin(BuiltinTy::Auto)),
            Expr::Type(Ty::Value(ins)) => match ins.val {
                Value::None => Some(Ty::Builtin(BuiltinTy::None)),
                Value::Auto => Some(Ty::Builtin(BuiltinTy::Auto)),
                _ => None,
            },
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
            Expr::Select(sel) if matches!(&sel.lhs, Expr::Ref(r) if r.root.is_none() && r.decl.name().as_ref() == "std") =>
            {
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
        Ty::from_inter(vec![base, pred.clone()])
    }

    /// Extracts positive narrowing from `assert(cond, ...)` statements so
    /// subsequent statements benefit from asserted type/non-none facts.
    pub(crate) fn extract_assert_narrowing(&self, expr: &Expr) -> NarrowMap {
        let Expr::Apply(apply) = expr else {
            return NarrowMap::default();
        };
        let is_assert = match &apply.callee {
            Expr::Ref(r) => r.root.is_none() && r.decl.name().as_ref() == "assert",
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

#let extend(x: (a: 1)) = x + (b: 2)
#let extended = extend(x: (c: 3))

#let join-ext(v) = {
  (x: 1)
  v + (y: 2)
}
#let joined = join-ext((z: 3))
"#;
        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);
                let ty_desc = |name: &str| {
                    let v = info
                        .vars
                        .values()
                        .find(|v| v.name().as_ref() == name)
                        .unwrap_or_else(|| panic!("{name} must exist"));
                    format!("{:?}", info.simplify(v.as_type(), true))
                };

                let desc = ty_desc("merged");
                assert!(
                    desc.contains("\"a\"") && desc.contains("\"b\"") && desc.contains("\"c\""),
                    "expected merged dict with a, b, c, got: {desc}"
                );
                assert!(
                    !desc.contains("\"old\""),
                    "expected b to be overridden from \"old\" to 2, got: {desc}"
                );

                let ext_desc = ty_desc("extended");
                assert!(
                    ext_desc.contains("\"b\"") && ext_desc.contains("\"c\""),
                    "expected extend(x: (c: 3)) to preserve caller field c alongside b, got: {ext_desc}"
                );

                let joined_desc = ty_desc("joined");
                assert!(
                    joined_desc.contains("\"x\"")
                        && joined_desc.contains("\"y\"")
                        && joined_desc.contains("\"z\""),
                    "expected join-ext((z: 3)) to preserve x, y, and base z, got: {joined_desc}"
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

    #[test]
    fn flow_narrowing_keys_by_binding_and_preserves_str_in() {
        let source = r#"
#let inspect(x) = {
  if x == none {
    return none
  }
  let guarded = x
  guarded
}
#let _c1 = inspect(none)
#let _c2 = inspect((alpha: 1))

#let check-str(s) = {
  if "k" in s {
    let member = s
    member
  }
}
#let _c3 = check-str("ok")
"#;
        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);
                let guarded = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "guarded")
                    .expect("guarded must exist");
                let guarded_ty = format!("{:?}", info.simplify(guarded.as_type(), true));
                assert!(
                    guarded_ty.contains("alpha") && !guarded_ty.contains("None"),
                    "expected guarded to drop None and keep alpha, got: {guarded_ty}"
                );

                let member = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "member")
                    .expect("member must exist");
                let member_ty = info.simplify(member.as_type(), true);
                assert!(
                    !matches!(member_ty, Ty::Builtin(BuiltinTy::Never)),
                    "expected \"k\" in str not to collapse to Never, got: {member_ty:?}"
                );
            });
        });
    }

    #[test]
    fn guarded_callback_and_block_reassignment_and_shadowed_type() {
        let source = r#"
#let finish(callback) = {
  if callback == none { return none }
  callback((title: "Report"))
}
#let finished = finish(data => data)

#let reassign-after-assert(value) = {
  assert(type(value) == str)
  { value = (title: "Report") }
  let report = value
  report
}

#let shadowed-type-check(x) = {
  let type(v) = str
  if type(x) == str {
    let kept = x
    kept
  }
}
#let _s = shadowed-type-check((title: "Report"))
"#;
        crate::tests::run_with_sources(source, |verse, path| {
            crate::tests::run_with_ctx(verse, path, &|ctx, path| {
                let src = ctx.source_by_path(&path).unwrap();
                let info = ctx.type_check(&src);

                let finished = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "finished")
                    .expect("finished must exist");
                let finished_ty = format!("{:?}", info.simplify(finished.as_type(), true));
                assert!(
                    finished_ty.contains("title"),
                    "expected guarded callback to propagate title, got: {finished_ty}"
                );

                let report = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "report")
                    .expect("report must exist");
                let report_ty = format!("{:?}", info.simplify(report.as_type(), true));
                assert!(
                    report_ty.contains("title") && !report_ty.contains("Never"),
                    "expected block reassignment to invalidate outer assert narrowing, got: {report_ty}"
                );

                let kept = info
                    .vars
                    .values()
                    .find(|v| v.name().as_ref() == "kept")
                    .expect("kept must exist");
                let kept_ty = format!("{:?}", info.simplify(kept.as_type(), true));
                assert!(
                    kept_ty.contains("title") && !kept_ty.contains("Never"),
                    "expected shadowed type() not to falsely narrow to str/Never, got: {kept_ty}"
                );
            });
        });
    }
}
