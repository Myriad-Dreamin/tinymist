//! Type checking on source file

use typst::foundations::{Element, Type};

use super::*;
use crate::analysis::ParamAttrs;
use crate::docs::{DocString, SignatureDocsT, TypelessParamDocs, UntypedDefDocs, VarDoc};
use crate::syntax::def::*;
use crate::ty::*;

static EMPTY_DOCSTRING: LazyLock<DocString> = LazyLock::new(DocString::default);
static EMPTY_VAR_DOC: LazyLock<VarDoc> = LazyLock::new(VarDoc::default);

impl TypeChecker<'_> {
    #[typst_macros::time(span = expr.span())]
    pub(crate) fn check_syntax(&mut self, expr: &Expr) -> Option<Ty> {
        Some(match expr {
            Expr::Block(exprs) => self.check_block(exprs),
            Expr::Array(elems) => self.check_array(elems.span, &elems.args),
            Expr::Dict(elems) => self.check_dict(elems.span, &elems.args),
            Expr::Args(args) => self.check_args(&args.args),
            // todo: check pattern correctly
            Expr::Pattern(pattern) => self.check_pattern_exp(pattern),
            Expr::Element(element) => self.check_element(element),
            Expr::Unary(unary) => self.check_unary(unary),
            Expr::Binary(binary) => self.check_binary(binary),
            Expr::Apply(apply) => self.check_apply(apply),
            Expr::Func(func) => self.check_func(func),
            Expr::Let(let_expr) => self.check_let(let_expr),
            Expr::Show(show) => self.check_show(show),
            Expr::Set(set) => self.check_set(set),
            Expr::Ref(reference) => self.check_ref(reference),
            Expr::ContentRef(content_ref) => self.check_content_ref(content_ref),
            Expr::Select(select) => self.check_select(select),
            Expr::Import(import) => self.check_import(import),
            Expr::Include(include) => self.check_include(include),
            Expr::Contextual(contextual) => self.check_contextual(contextual),
            Expr::Conditional(conditional) => self.check_conditional(conditional),
            Expr::WhileLoop(while_loop) => self.check_while_loop(while_loop),
            Expr::ForLoop(for_loop) => self.check_for_loop(for_loop),
            Expr::Type(ty) => self.check_type(ty),
            Expr::Decl(decl) => self.check_decl(decl),
            Expr::Star => self.check_star(),
        })
    }

    fn unique_const_string_key(&self, ty: &Ty) -> Option<Interned<str>> {
        fn unify(acc: &mut Option<Interned<str>>, next: Interned<str>) -> Option<()> {
            if acc.as_ref().is_some_and(|prev| prev != &next) {
                return None;
            }
            *acc = Some(next);
            Some(())
        }

        fn visit_lbs<'a>(
            this: &TypeChecker<'_>,
            lbs: impl IntoIterator<Item = &'a Ty>,
            acc: &mut Option<Interned<str>>,
            seen: &mut FxHashMap<DeclExpr, bool>,
        ) -> Option<()> {
            let mut any = false;
            for lb in lbs {
                any = true;
                visit(this, lb, acc, seen)?;
            }
            any.then_some(())
        }

        fn visit(
            this: &TypeChecker<'_>,
            ty: &Ty,
            acc: &mut Option<Interned<str>>,
            seen: &mut FxHashMap<DeclExpr, bool>,
        ) -> Option<()> {
            match ty {
                Ty::Value(ins) => match &ins.val {
                    Value::Str(s) => unify(acc, Interned::new_str(s.as_str())),
                    _ => None,
                },
                Ty::Var(v) => {
                    // The bounds of a variable may refer back to the variable
                    // itself (for example `i = f(i)` for a function `f` that
                    // returns one of its parameters, a shape reached by
                    // `while` loops calling functions with their own `while`
                    // loops). Bail out on an active cycle (no unique constant
                    // key) and skip already-completed variables in DAGs.
                    match seen.get(&v.def) {
                        Some(false) => return None,
                        Some(true) => return Some(()),
                        None => {
                            seen.insert(v.def.clone(), false);
                        }
                    }
                    let bounds = this.info.vars.get(&v.def)?;
                    let bounds_guard = bounds.bounds.bounds().read();
                    let res = visit_lbs(this, bounds_guard.lbs.iter(), acc, seen);
                    if res.is_some() {
                        seen.insert(v.def.clone(), true);
                    }
                    res
                }
                Ty::Let(bounds) => visit_lbs(this, bounds.lbs.iter(), acc, seen),
                Ty::Union(types) => {
                    for ty in types.iter() {
                        visit(this, ty, acc, seen)?;
                    }
                    Some(())
                }
                Ty::Param(p) => visit(this, &p.ty, acc, seen),
                _ => None,
            }
        }

        let mut acc = None;
        let mut seen = FxHashMap::default();
        visit(self, ty, &mut acc, &mut seen)?;
        acc
    }

    fn check_block(&mut self, exprs: &Interned<Vec<Expr>>) -> Ty {
        let mut joiner = Joiner::default();
        let saved_flow = self.flow_env.clone();

        for child in exprs.iter() {
            let child_ty = self.check(child);
            self.apply_block_narrowing(child, &child_ty);
            joiner.join(child_ty);
        }

        self.flow_env = saved_flow;
        joiner.finalize()
    }

    pub(super) fn apply_block_narrowing(&mut self, child: &Expr, child_ty: &Ty) {
        // Early-exit guard narrowing: if one branch of an `if` terminates
        // (`return` / `panic` / `break` / `continue`), narrow subsequent
        // statements in this block with the surviving branch's predicate.
        if let Expr::Conditional(if_expr) = child
            && let Ty::If(if_ty) = child_ty
        {
            let then_term = Joiner::split_control(if_ty.then.as_ref().clone()).terminal;
            let else_term = Joiner::split_control(if_ty.else_.as_ref().clone()).terminal;
            if then_term != else_term {
                let bn = self.extract_branch_narrowing(&if_expr.cond);
                if then_term {
                    self.apply_narrowing(bn.else_env);
                } else {
                    self.apply_narrowing(bn.then_env);
                }
            }
        } else {
            let assert_narrow = self.extract_assert_narrowing(child);
            if !assert_narrow.is_empty() {
                self.apply_narrowing(assert_narrow);
            }
        }
    }

    fn check_array(&mut self, arr_span: Span, elems: &[ArgExpr]) -> Ty {
        let mut elements = Vec::new();

        for elem in elems.iter() {
            match elem {
                ArgExpr::Pos(pos) => {
                    elements.push(self.check(pos));
                }
                ArgExpr::Spread(spread) => {
                    let spread = self.check(spread);
                    Self::push_tuple_spread(&mut elements, spread);
                }
                ArgExpr::NamedRt(..) | ArgExpr::Named(..) => unreachable!(),
            }
        }

        let res = Ty::Tuple(elements.into());
        self.info.witness_at_most(arr_span, res.clone());
        res
    }

    fn check_dict(&mut self, dict_span: Span, elems: &[ArgExpr]) -> Ty {
        let mut fields = Vec::new();

        for elem in elems.iter() {
            match elem {
                ArgExpr::Named(n) => {
                    let (name, value) = n.as_ref();
                    let name = name.name().clone();
                    let val = self.check(value);
                    fields.push((name, val));
                }
                ArgExpr::NamedRt(n) => {
                    let (name, value) = n.as_ref();
                    let key = self.check(name);
                    let val = self.check(value);
                    if let Some(const_key) = self.unique_const_string_key(&key) {
                        fields.push((const_key, val));
                    }
                }
                ArgExpr::Spread(spread) => {
                    let spread = self.check(spread);
                    Self::push_dict_spread(&mut fields, spread);
                }
                ArgExpr::Pos(..) => unreachable!(),
            }
        }

        let res = Ty::Dict(RecordTy::new(fields));
        self.info.witness_at_most(dict_span, res.clone());
        res
    }

    fn check_args(&mut self, args: &[ArgExpr]) -> Ty {
        let mut args_res = Vec::new();
        let mut named = vec![];
        let mut rest = None;

        for arg in args.iter() {
            match arg {
                ArgExpr::Pos(pos) => {
                    args_res.push(self.check(pos));
                }
                ArgExpr::Named(n) => {
                    let (name, value) = n.as_ref();
                    let name = name.name().clone();
                    let val = self.check(value);
                    named.push((name, val));
                }
                ArgExpr::NamedRt(n) => {
                    let (name, value) = n.as_ref();
                    let key = self.check(name);
                    let val = self.check(value);

                    if let Some(const_key) = self.unique_const_string_key(&key) {
                        named.push((const_key, val));
                    }
                }
                ArgExpr::Spread(spread) => {
                    let spread = self.check(spread);
                    Self::push_arg_spread(&mut args_res, &mut named, &mut rest, spread);
                }
            }
        }

        let args = ArgsTy::new(args_res.into_iter(), named, None, rest, None);

        Ty::Args(args.into())
    }

    fn push_tuple_spread(elements: &mut Vec<Ty>, spread: Ty) {
        match spread {
            Ty::Tuple(elems) => elements.extend(elems.iter().cloned()),
            Ty::Args(args) => {
                elements.extend(args.positional_params().cloned());
                if let Some(rest) = args.rest_param() {
                    Self::push_tuple_spread(elements, rest.clone());
                }
            }
            ty => elements.push(Ty::Unary(TypeUnary::new(UnaryOp::Spread, ty))),
        }
    }

    fn push_dict_spread(fields: &mut Vec<(Interned<str>, Ty)>, spread: Ty) {
        match spread {
            Ty::Dict(record) => fields.extend(
                record
                    .interface()
                    .map(|(name, ty)| (name.clone(), ty.clone())),
            ),
            Ty::Args(args) => fields.extend(
                args.named_params()
                    .map(|(name, ty)| (name.clone(), ty.clone())),
            ),
            _ => {}
        }
    }

    fn push_arg_spread(
        args_res: &mut Vec<Ty>,
        named: &mut Vec<(Interned<str>, Ty)>,
        rest: &mut Option<Ty>,
        spread: Ty,
    ) {
        match spread {
            Ty::Tuple(elems) => {
                for elem in elems.iter() {
                    if let Ty::Unary(unary) = elem
                        && unary.op == UnaryOp::Spread
                    {
                        Self::push_arg_spread(args_res, named, rest, unary.lhs.clone());
                        continue;
                    }

                    args_res.push(elem.clone());
                }
            }
            Ty::Args(args) => {
                args_res.extend(args.positional_params().cloned());
                named.extend(
                    args.named_params()
                        .map(|(name, ty)| (name.clone(), ty.clone())),
                );
                if let Some(rest_ty) = args.rest_param() {
                    *rest = Some(rest_ty.clone());
                }
            }
            Ty::Dict(record) => {
                named.extend(
                    record
                        .interface()
                        .map(|(name, ty)| (name.clone(), ty.clone())),
                );
            }
            Ty::Array(elem) => *rest = Some(Ty::Array(elem)),
            ty => *rest = Some(ty),
        }
    }

    fn check_pattern_exp(&mut self, pat: &Interned<Pattern>) -> Ty {
        self.check_pattern(None, pat, &EMPTY_DOCSTRING)
    }

    fn check_pattern(
        &mut self,
        base: Option<&Interned<Decl>>,
        pat: &Interned<Pattern>,
        docstring: &DocString,
    ) -> Ty {
        // todo: recursive doc constructing
        match pat.as_ref() {
            Pattern::Expr(expr) => self.check(expr),
            Pattern::Simple(decl) => {
                let ret = self.check_decl(decl);
                let var_doc = docstring.as_var();

                if let Some(annotated) = var_doc.ty.as_ref() {
                    self.constrain(&ret, annotated);
                }
                self.info
                    .var_docs
                    .insert(decl.clone(), var_doc.to_untyped());

                ret
            }
            Pattern::Sig(sig) => Ty::Pattern(self.check_pattern_sig(base, sig, docstring).0.into()),
        }
    }

    fn check_pattern_sig(
        &mut self,
        base: Option<&Interned<Decl>>,
        pat: &PatternSig,
        docstring: &DocString,
    ) -> (PatternTy, BTreeMap<Interned<str>, Ty>) {
        let mut pos_docs = vec![];
        let mut named_docs = BTreeMap::new();
        let mut rest_docs = None;

        let mut pos_all = vec![];
        let mut named_all = BTreeMap::new();
        let mut defaults = BTreeMap::new();
        let mut spread_right = None;

        // todo: combine with check_pattern
        for pos_expr in pat.pos.iter() {
            // pos.push(self.check_pattern(pattern, Ty::Any, docstring, root.clone()));
            let pos_ty = self.check_pattern_exp(pos_expr);
            if let Pattern::Simple(ident) = pos_expr.as_ref() {
                let name = ident.name().clone();

                let param_doc = docstring.get_var(&name).unwrap_or(&EMPTY_VAR_DOC);
                if let Some(annotated) = docstring.var_ty(&name) {
                    self.constrain(&pos_ty, annotated);
                }
                pos_docs.push(TypelessParamDocs {
                    name,
                    docs: param_doc.docs.clone(),
                    cano_type: (),
                    default: None,
                    attrs: ParamAttrs::positional(),
                });
            } else {
                pos_docs.push(TypelessParamDocs {
                    name: "_".into(),
                    docs: Default::default(),
                    cano_type: (),
                    default: None,
                    attrs: ParamAttrs::positional(),
                });
            }
            pos_all.push(pos_ty);
        }

        for (decl, named_expr) in pat.named.iter() {
            let name = decl.name().clone();
            let named_ty = self.check_pattern_exp(named_expr);
            let var = self.get_var(decl);
            let var_ty = Ty::Var(var.clone());
            if let Some(annotated) = docstring.var_ty(&name) {
                self.constrain(&var_ty, annotated);
            }
            // todo: this is less efficient than v.lbs.push(exp), we may have some idea to
            // optimize it, so I put a todo here.
            self.constrain(&named_ty, &var_ty);
            named_all.insert(name.clone(), var_ty);
            defaults.insert(name.clone(), named_ty);

            let param_doc = docstring.get_var(&name).unwrap_or(&EMPTY_VAR_DOC);
            named_docs.insert(
                name.clone(),
                TypelessParamDocs {
                    name: name.clone(),
                    docs: param_doc.docs.clone(),
                    cano_type: (),
                    default: Some(named_expr.repr()),
                    attrs: ParamAttrs::named(),
                },
            );
            self.info
                .var_docs
                .insert(decl.clone(), param_doc.to_untyped());
        }

        // todo: spread left/right
        if let Some((decl, _spread_expr)) = &pat.spread_right {
            let var = self.get_var(decl);
            let name = var.name.clone();
            let param_doc = docstring
                .get_var(&var.name.clone())
                .unwrap_or(&EMPTY_VAR_DOC);
            self.info
                .var_docs
                .insert(decl.clone(), param_doc.to_untyped());

            let term = Ty::Builtin(BuiltinTy::Args);
            let var_ty = Ty::Var(var);
            if let Some(annotated) = docstring.var_ty(&name) {
                self.constrain(&var_ty, annotated);
            }
            self.constrain(&term, &var_ty);
            spread_right = Some(var_ty);

            rest_docs = Some(TypelessParamDocs {
                name,
                docs: param_doc.docs.clone(),
                cano_type: (),
                default: None,
                attrs: ParamAttrs::variadic(),
            });
            // todo: ..(args)
        }

        let named: Vec<(Interned<str>, Ty)> = named_all.into_iter().collect();

        if let Some(base) = base {
            self.info.var_docs.insert(
                base.clone(),
                Arc::new(UntypedDefDocs::Function(Box::new(SignatureDocsT {
                    docs: docstring.docs.clone().unwrap_or_default(),
                    pos: pos_docs,
                    named: named_docs,
                    rest: rest_docs,
                    ret_ty: (),
                    hover_docs: Default::default(),
                }))),
            );
        }

        (
            PatternTy::new(pos_all.into_iter(), named, None, spread_right, None),
            defaults,
        )
    }

    fn check_element(&mut self, element: &Interned<ElementExpr>) -> Ty {
        for content in element.content.iter() {
            self.check(content);
        }

        Ty::Builtin(BuiltinTy::Content(Some(element.elem)))
    }

    fn check_unary(&mut self, unary: &Interned<UnExpr>) -> Ty {
        let op = unary.op;
        let lhs = self.check(&unary.lhs);
        if op == UnaryOp::Context {
            return Ty::Builtin(BuiltinTy::Content(None));
        }
        Ty::Unary(TypeUnary::new(op, lhs))
    }

    fn check_binary(&mut self, binary: &Interned<BinExpr>) -> Ty {
        let op = binary.op;
        let [lhs_expr, rhs_expr] = binary.operands();
        let is_assign_op = matches!(
            op,
            ast::BinOp::Assign
                | ast::BinOp::AddAssign
                | ast::BinOp::SubAssign
                | ast::BinOp::MulAssign
                | ast::BinOp::DivAssign
        );
        // For assignments, check RHS first (before invalidating LHS narrowing)
        // and resolve LHS without flow narrowing so the underlying Var is updated.
        let (lhs, rhs) = if is_assign_op {
            let rhs = self.check(rhs_expr);
            if let Some(decl) = Self::extract_ref_decl(lhs_expr) {
                self.flow_env.remove(&decl);
            }
            let lhs = self.check(lhs_expr);
            (lhs, rhs)
        } else {
            let lhs = self.check(lhs_expr);
            let rhs = self.check(rhs_expr);
            (lhs, rhs)
        };

        match op {
            ast::BinOp::Add | ast::BinOp::Sub | ast::BinOp::Mul | ast::BinOp::Div => {}
            ast::BinOp::Eq | ast::BinOp::Neq | ast::BinOp::Leq | ast::BinOp::Geq => {
                self.check_comparable(&lhs, &rhs);
                self.possible_ever_be(&lhs, &rhs);
                self.possible_ever_be(&rhs, &lhs);
            }
            ast::BinOp::Lt | ast::BinOp::Gt => {
                self.check_comparable(&lhs, &rhs);
            }
            ast::BinOp::And | ast::BinOp::Or => {
                self.constrain(&lhs, &Ty::Boolean(None));
                self.constrain(&rhs, &Ty::Boolean(None));
            }
            ast::BinOp::NotIn | ast::BinOp::In => {
                self.check_containing(&rhs, &lhs, op == ast::BinOp::In);
            }
            ast::BinOp::Assign => {
                self.check_assignable(&lhs, &rhs);
                self.constrain_assignment(&lhs, &rhs);
                return Ty::Builtin(BuiltinTy::None);
            }
            ast::BinOp::AddAssign
            | ast::BinOp::SubAssign
            | ast::BinOp::MulAssign
            | ast::BinOp::DivAssign => {
                self.check_assignable(&lhs, &rhs);
                return Ty::Builtin(BuiltinTy::None);
            }
        }

        if op == ast::BinOp::Add {
            if let Ty::Value(lhs_val) = &lhs
                && let Ty::Value(rhs_val) = &rhs
                && let Value::Str(lhs_str) = &lhs_val.val
                && let Value::Str(rhs_str) = &rhs_val.val
            {
                let mut combined = EcoString::with_capacity(lhs_str.len() + rhs_str.len());
                combined.push_str(lhs_str.as_str());
                combined.push_str(rhs_str.as_str());
                return Ty::Value(InsTy::new(Value::Str(combined.into())));
            }
            // Dictionary extension `d1 + d2` -> merged `Dict` or `WithRecord`.
            match (&lhs, &rhs) {
                (Ty::Dict(l), Ty::Dict(r)) => {
                    return Ty::Dict(l.merge_override(r));
                }
                (Ty::WithRecord(ext), Ty::Dict(r)) => {
                    return Ty::WithRecord(RecordExtTy::new(
                        ext.base.clone(),
                        ext.fields.merge_override(r),
                    ));
                }
                (_, Ty::Dict(r)) if lhs.is_dict() || matches!(&lhs, Ty::Var(_)) => {
                    let base = self.shallow_lower_bound(lhs.clone());
                    if let Ty::Dict(l) = base {
                        return Ty::Dict(l.merge_override(r));
                    }
                    return Ty::WithRecord(RecordExtTy::new(lhs.into(), r.clone()));
                }
                (Ty::Tuple(a), Ty::Tuple(b)) if a.len() + b.len() <= 64 => {
                    let mut elems = Vec::with_capacity(a.len() + b.len());
                    elems.extend(a.iter().cloned());
                    elems.extend(b.iter().cloned());
                    return Ty::Tuple(elems.into());
                }
                _ => {}
            }
        }

        Ty::Binary(TypeBinary::new(op, lhs, rhs))
    }

    fn check_select(&mut self, select: &Interned<SelectExpr>) -> Ty {
        let select_site = select.span;
        let ty = self.check(&select.lhs);
        let field = select.key.name().clone();
        crate::log_debug_ct!("field access: {select:?}[{select_site:?}] => {ty:?}.{field:?}");

        // todo: move this to base
        let base = Ty::Select(SelectTy::new(ty.clone().into(), field.clone()));
        let mut worker = SelectFieldChecker {
            base: self,
            resultant: vec![base],
        };
        ty.select(&field, true, &mut worker);
        let mut seen_res = FxHashSet::default();
        worker.resultant.retain(|t| seen_res.insert(t.clone()));
        let res = Ty::from_types(worker.resultant.into_iter());
        self.info.witness_at_least(select_site, res.clone());
        res
    }

    fn check_apply(&mut self, apply: &Interned<ApplyExpr>) -> Ty {
        let args = self.check(&apply.args);
        let callee = self.check(&apply.callee);
        self.summarize_mutation_call(&apply.callee, &args);

        // Treat `dict.at("key")` as `dict.key` when the key is a constant string.
        if let Expr::Select(select) = &apply.callee
            && select.key.name().as_ref() == "at"
            && let Ty::Args(args_ty) = &args
            && args_ty.positional_params().len() == 1
            && args_ty.named_params().len() == 0
            && args_ty.rest_param().is_none()
        {
            let key = args_ty
                .pos(0)
                .and_then(|ty| self.unique_const_string_key(ty));

            if let Some(key) = key {
                let base = self.check(&select.lhs);
                let res = Ty::Select(SelectTy::new(base.into(), key));
                self.info.witness_at_least(apply.span, res.clone());
                return res;
            }
        }

        crate::log_debug_ct!("func_call: {callee:?} with {args:?}");

        if let Ty::Args(args) = args {
            if Self::is_builtin_panic_callee(&callee) {
                let res = Ty::Builtin(BuiltinTy::Never);
                self.info.witness_at_least(apply.span, res.clone());
                return res;
            }

            let mut worker = ApplyTypeChecker {
                base: self,
                call_site: apply.callee.span(),
                call_raw_for_with: Some(callee.clone()),
                resultant: vec![],
                matched_any: false,
            };
            let scheme_hit = worker
                .base
                .resolve_callee_scheme(&callee)
                .filter(|(decl, _)| {
                    worker.base.solver.active_instantiations.len() < 3
                        && !worker.base.solver.active_instantiations.contains(decl)
                });
            if let Some((fn_decl, scheme)) = scheme_hit {
                // Instantiate the compact PolyScheme for sound polymorphic call
                // checking and cross-file higher-order callback propagation.
                worker
                    .base
                    .solver
                    .active_instantiations
                    .push(fn_decl.clone());
                let fresh_sig = worker
                    .base
                    .instantiate_scheme(&scheme, worker.base.solver.current_level);
                let mut poly_worker = ApplyTypeChecker {
                    base: worker.base,
                    call_site: Span::detached(),
                    call_raw_for_with: Some(callee.clone()),
                    resultant: vec![],
                    matched_any: false,
                };
                fresh_sig.call(&args, true, &mut poly_worker);
                poly_worker.base.solver.active_instantiations.pop();
                worker.matched_any = poly_worker.matched_any;
                worker.resultant = poly_worker.resultant;

                // In per-scope read-only mode, record outgoing call arguments
                // for read-only LSP overlays and NEVER mutate foreign callees.
                let foreign_target = if worker.base.scope_oracle.is_some() {
                    let target_decl = if matches!(fn_decl.as_ref(), Decl::Func(..)) {
                        Some(fn_decl.clone())
                    } else {
                        worker.base.resolve_callee_func_decl(&callee, 0)
                    };
                    target_decl.filter(|d| worker.base.is_foreign_decl(d))
                } else {
                    None
                };
                if let Some(target_decl) = foreign_target {
                    let entry = worker
                        .base
                        .outgoing_calls
                        .entry(CalleeKey::from_decl(&target_decl))
                        .or_default();
                    if entry.len() < super::scope::MAX_OUTGOING_CALLS_PER_CALLEE {
                        entry.push(args.clone());
                    }
                    worker
                        .base
                        .info
                        .witness_at_least(apply.callee.span(), callee.clone());
                } else {
                    // Legacy mode: preserve same-file caller flow into local helpers.
                    let is_same_file = fn_decl
                        .file_id()
                        .is_some_and(|fid| Self::same_file_id(fid, worker.base.ei.fid));
                    if is_same_file {
                        let mut local_worker = ApplyTypeChecker {
                            base: worker.base,
                            call_site: apply.callee.span(),
                            call_raw_for_with: Some(callee.clone()),
                            resultant: vec![],
                            matched_any: false,
                        };
                        callee.call(&args, true, &mut local_worker);
                    } else {
                        worker
                            .base
                            .info
                            .witness_at_least(apply.callee.span(), callee.clone());
                    }
                }
            } else {
                if worker.base.scope_oracle.is_some()
                    && let Some(fn_decl) = worker.base.resolve_callee_func_decl(&callee, 0)
                    && worker.base.is_foreign_decl(&fn_decl)
                {
                    let entry = worker.base.outgoing_calls.entry(CalleeKey::from_decl(&fn_decl)).or_default();
                    if entry.len() < super::scope::MAX_OUTGOING_CALLS_PER_CALLEE {
                        entry.push(args.clone());
                    }
                }
                callee.call(&args, true, &mut worker);
            }
            let matched_any = worker.matched_any;
            let mut resultant = worker.resultant;
            // MLscript higher-order call rule: when calling an unconstrained
            // variable or live callback parameter `f(args)`, emit `f <: (args) => ret`
            // so contravariant argument types flow into callbacks passed later.
            if let Ty::Var(callee_var) = &callee
                && !matches!(callee_var.def.as_ref(), Decl::Func(..) | Decl::Module(..))
                && (self.live_input_vars.contains(&callee_var.def)
                    || (!matched_any
                        && self.var_level(&callee_var.def) > 0
                        && self
                            .info
                            .vars
                            .get(&callee_var.def)
                            .is_some_and(|b| b.bounds.bounds().read().lbs.is_empty())))
            {
                let ret = Ty::Var(self.fresh_var("ret", self.solver.current_level));
                let call_sig = Ty::Func(args.as_ref().clone().with_body(ret.clone()).into());
                self.constrain(&callee, &call_sig);
                if !matched_any || resultant.is_empty() {
                    resultant.push(ret);
                }
            }
            let mut seen_res = FxHashSet::default();
            resultant.retain(|t| seen_res.insert(t.clone()));
            let res = Ty::from_types(resultant.into_iter());
            let res = self.materialize_tuple_spreads(res);
            self.info.witness_at_least(apply.span, res.clone());
            return res;
        }

        Ty::Any
    }

    fn is_builtin_panic_callee(callee: &Ty) -> bool {
        match callee {
            Ty::Value(ins_ty) => match &ins_ty.val {
                Value::Func(func) => func.name().is_some_and(|name| name == "panic"),
                _ => false,
            },
            Ty::Union(types) => types.iter().any(Self::is_builtin_panic_callee),
            _ => false,
        }
    }

    fn is_arguments_like(&self, ty: &Ty) -> bool {
        self.is_arguments_like_rec(ty, &mut FxHashSet::default())
    }

    fn is_arguments_like_rec(&self, ty: &Ty, visited: &mut FxHashSet<DeclExpr>) -> bool {
        match ty {
            Ty::Args(_) | Ty::Builtin(BuiltinTy::Args) => true,
            Ty::Var(var) => {
                if !visited.insert(var.def.clone()) {
                    return false;
                }
                let Some(bounds) = self.info.vars.get(&var.def) else {
                    return false;
                };
                let lbs = bounds.bounds.bounds().read().lbs.clone();
                lbs.iter().any(|lb| self.is_arguments_like_rec(lb, visited))
            }
            Ty::Let(bounds) => bounds
                .lbs
                .iter()
                .any(|lb| self.is_arguments_like_rec(lb, visited)),
            Ty::Union(types) => types
                .iter()
                .any(|ty| self.is_arguments_like_rec(ty, visited)),
            _ => false,
        }
    }

    fn materialize_tuple_spreads(&self, ty: Ty) -> Ty {
        match ty {
            Ty::Tuple(elems) => {
                let elems = elems
                    .iter()
                    .map(|elem| {
                        if let Ty::Unary(unary) = elem
                            && unary.op == UnaryOp::Spread
                        {
                            let lhs = match &unary.lhs {
                                Ty::Var(var) if self.live_input_vars.contains(&var.def) => {
                                    unary.lhs.clone()
                                }
                                lhs => self.info.simplify(lhs.clone(), true),
                            };
                            return Ty::Unary(TypeUnary::new(UnaryOp::Spread, lhs));
                        }

                        elem.clone()
                    })
                    .collect::<Vec<_>>();

                Ty::Tuple(elems.into())
            }
            ty => ty,
        }
    }

    fn summarize_mutation_call(&mut self, callee: &Expr, args: &Ty) {
        let Expr::Select(select) = callee else {
            return;
        };
        let method = select.key.name();
        let Ty::Args(args) = args else {
            return;
        };
        if args.named_params().len() != 0 || args.rest_param().is_some() {
            return;
        }

        match method.as_ref() {
            "push" if args.positional_params().len() == 1 => {
                let Some(elem) = args.pos(0).cloned() else {
                    return;
                };
                let receiver = self.check(&select.lhs);
                self.summarize_array_push(receiver, elem);
            }
            "insert" if args.positional_params().len() == 2 => {
                let (Some(key_ty), Some(val_ty)) = (args.pos(0).cloned(), args.pos(1).cloned())
                else {
                    return;
                };
                let key_ty = self.shallow_lower_bound(key_ty);
                let Ty::Value(ins_ty) = key_ty else {
                    return;
                };
                let Value::Str(key_str) = &ins_ty.val else {
                    return;
                };
                let key_ref: StrRef = key_str.as_str().into();
                let receiver = self.check(&select.lhs);
                self.summarize_dict_insert(receiver, key_ref, val_ty);
            }
            _ => {}
        }
    }

    fn summarize_dict_insert(&mut self, receiver: Ty, key: StrRef, val: Ty) {
        let Ty::Var(var) = receiver else {
            return;
        };
        if self.readonly_vars.contains(&var.def) {
            return;
        }
        let val = self.shallow_lower_bound(val);
        let Some(bounds) = self.info.vars.get_mut(&var.def) else {
            return;
        };

        let mut bounds = bounds.bounds.bounds().write();
        let added = RecordTy::new(vec![(key, val)]);
        let mut merged_any = false;
        let mut next_lbs = Vec::with_capacity(bounds.lbs.size() + 1);
        for lb in bounds.lbs.iter() {
            match lb {
                Ty::Dict(dict) => {
                    next_lbs.push(Ty::Dict(dict.merge_override(&added)));
                    merged_any = true;
                }
                Ty::WithRecord(ext) => {
                    let merged = ext.fields.merge_override(&added);
                    next_lbs.push(Ty::WithRecord(RecordExtTy::new(ext.base.clone(), merged)));
                    merged_any = true;
                }
                other => next_lbs.push(other.clone()),
            }
        }
        if !merged_any {
            next_lbs.push(Ty::Dict(added));
        }
        bounds.lbs = next_lbs.into_iter().collect();
    }

    pub(super) fn resolve_callee_func_decl(&self, callee: &Ty, depth: usize) -> Option<DeclExpr> {
        if depth >= 6 {
            return None;
        }
        match callee {
            Ty::Var(v) => {
                if matches!(v.def.as_ref(), Decl::Func(..)) {
                    return Some(v.def.clone());
                }
                if let Some(bounds) = self.info.vars.get(&v.def) {
                    let lbs: Vec<Ty> = bounds.bounds.bounds().read().lbs.iter().cloned().collect();
                    for lb in lbs {
                        if let Some(found) = self.resolve_callee_func_decl(&lb, depth + 1) {
                            return Some(found);
                        }
                    }
                }
                None
            }
            Ty::Select(sel) => {
                if let Some(mod_fid) = self.extract_module_fid(&sel.ty, 0)
                    && let Some(target_ei) = self.ctx.expr_stage_by_id(mod_fid)
                    && let Some(exp) = target_ei.exports.get(&sel.select)
                    && let Expr::Decl(d) = exp
                    && matches!(d.as_ref(), Decl::Func(..))
                {
                    return Some(d.clone());
                }
                None
            }
            Ty::Union(items) => items
                .iter()
                .find_map(|item| self.resolve_callee_func_decl(item, depth + 1)),
            _ => None,
        }
    }

    fn extract_module_fid(&self, ty: &Ty, depth: usize) -> Option<TypstFileId> {
        if depth >= 6 {
            return None;
        }
        match ty {
            Ty::Builtin(BuiltinTy::Module(d)) => d.file_id(),
            Ty::Var(v) => {
                if let Some(fid) = v.def.file_id()
                    && matches!(v.def.as_ref(), Decl::Module(..))
                {
                    return Some(fid);
                }
                if let Some(bounds) = self.info.vars.get(&v.def) {
                    let b = bounds.bounds.bounds().read();
                    let candidates: Vec<Ty> = b
                        .lbs
                        .iter()
                        .chain(b.ubs.iter())
                        .cloned()
                        .collect();
                    drop(b);
                    for cand in candidates {
                        if let Some(fid) = self.extract_module_fid(&cand, depth + 1) {
                            return Some(fid);
                        }
                    }
                }
                None
            }
            Ty::Union(items) => items
                .iter()
                .find_map(|item| self.extract_module_fid(item, depth + 1)),
            _ => None,
        }
    }

    fn summarize_array_push(&mut self, receiver: Ty, elem: Ty) {
        let Ty::Var(var) = receiver else {
            return;
        };
        if self.readonly_vars.contains(&var.def) {
            return;
        }
        let elem = self.shallow_lower_bound(elem);
        let Some(bounds) = self.info.vars.get_mut(&var.def) else {
            return;
        };

        let mut bounds = bounds.bounds.bounds().write();
        let mut elems = vec![elem];
        let mut kept_lbs = Vec::with_capacity(bounds.lbs.size());

        for lb in bounds.lbs.iter() {
            if Self::collect_array_builder_elems(lb, &mut elems) {
                continue;
            }
            kept_lbs.push(lb.clone());
        }

        let elem = Ty::from_types(elems.into_iter());
        kept_lbs.push(Ty::Array(elem.into()));
        bounds.lbs = kept_lbs.into_iter().collect();
    }

    fn collect_array_builder_elems(ty: &Ty, elems: &mut Vec<Ty>) -> bool {
        match ty {
            Ty::Array(elem) => {
                elems.push(elem.as_ref().clone());
                true
            }
            Ty::Tuple(items) => {
                for item in items.iter() {
                    if let Ty::Unary(unary) = item
                        && unary.op == UnaryOp::Spread
                    {
                        Self::collect_array_builder_elems(&unary.lhs, elems);
                    } else {
                        elems.push(item.clone());
                    }
                }
                true
            }
            _ => false,
        }
    }

    pub(super) fn shallow_lower_bound(&self, ty: Ty) -> Ty {
        match ty {
            Ty::Var(var) => {
                let Some(bounds) = self.info.vars.get(&var.def) else {
                    return Ty::Var(var);
                };
                let lbs = bounds
                    .bounds
                    .bounds()
                    .read()
                    .lbs
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>();
                if lbs.is_empty() {
                    return Ty::Var(var);
                }
                Ty::from_types(lbs.into_iter())
            }
            Ty::Let(bounds) if !bounds.lbs.is_empty() => Ty::from_types(bounds.lbs.iter().cloned()),
            Ty::Let(bounds) => Ty::Let(bounds),
            ty => ty,
        }
    }

    pub(super) fn check_func(&mut self, func: &Interned<FuncExpr>) -> Ty {
        let def_id = func.decl.clone();
        let outer_level = self.solver.current_level;
        let var = Ty::Var(self.get_var(&def_id));

        let docstring = self.check_docstring(&def_id);
        let docstring = docstring.as_deref().unwrap_or(&EMPTY_DOCSTRING);

        crate::log_debug_ct!("check closure: {func:?} with docs {docstring:#?}");

        self.solver.current_level = outer_level + 1;
        let (sig, defaults) = self.check_pattern_sig(Some(&def_id), &func.params, docstring);
        let input_bounds = self.snapshot_function_input_bounds(&sig);
        let input_defs = input_bounds
            .iter()
            .map(|(binder, _)| binder.def.clone())
            .collect::<Vec<_>>();
        let escaped_input_vars = self.live_input_vars.clone();
        for def in &input_defs {
            self.input_contract_bounds.remove(def);
            self.live_input_vars.insert(def.clone());
        }

        let saved_flow = std::mem::take(&mut self.flow_env);
        let body = Self::function_return_type(self.check(&func.body));
        self.flow_env = saved_flow;
        let res_ty = if let Some(annotated) = &docstring.res_ty {
            self.constrain(&body, annotated);
            self.function_annotated_return_type(body, annotated)
        } else {
            body
        };
        let res_ty = self.close_function_resultant_type(res_ty, &input_bounds, &escaped_input_vars);
        let sig = self.rebind_overwritten_function_inputs(sig, input_bounds, &escaped_input_vars);
        self.live_input_vars = escaped_input_vars;
        for def in input_defs {
            self.input_contract_bounds.remove(&def);
        }
        self.solver.current_level = outer_level;
        self.solver.poly_levels.insert(def_id.clone(), outer_level);

        // freeze the signature
        for inp in sig.inputs.iter() {
            self.weaken(inp);
        }

        let sig = sig.with_body(res_ty).into();
        let sig = if defaults.is_empty() {
            Ty::Func(sig)
        } else {
            let defaults: Vec<(Interned<str>, Ty)> = defaults.into_iter().collect();
            let with_defaults = SigWithTy {
                sig: Ty::Func(sig).into(),
                with: ArgsTy::new([].into_iter(), defaults, None, None, None).into(),
            };
            Ty::With(with_defaults.into())
        };

        self.constrain(&sig, &var);
        if matches!(func.decl.as_ref(), Decl::Func(..)) {
            self.info.scheme_roots.insert(def_id.clone(), sig);
            Ty::Builtin(BuiltinTy::None)
        } else {
            sig
        }
    }

    fn function_return_type(ty: Ty) -> Ty {
        match ty {
            Ty::Unary(unary) if unary.op == UnaryOp::Return => unary.lhs.clone(),
            Ty::If(if_ty) => Ty::If(IfTy::new(
                if_ty.cond.clone(),
                Self::function_return_type(if_ty.then.as_ref().clone()).into(),
                Self::function_return_type(if_ty.else_.as_ref().clone()).into(),
            )),
            ty => ty,
        }
    }

    fn is_open_return_body(ty: &Ty) -> bool {
        match ty {
            Ty::Any
            | Ty::Builtin(
                BuiltinTy::None | BuiltinTy::FlowNone | BuiltinTy::Undef | BuiltinTy::Never,
            ) => true,
            Ty::If(if_ty) => {
                Self::is_open_return_body(&if_ty.then) && Self::is_open_return_body(&if_ty.else_)
            }
            _ => false,
        }
    }

    fn function_annotated_return_type(&self, body: Ty, annotated: &Ty) -> Ty {
        if !Self::is_open_return_body(&body) || !self.annotation_has_information(annotated) {
            return body;
        }

        annotated.clone()
    }

    fn annotation_has_information(&self, annotated: &Ty) -> bool {
        match annotated {
            Ty::Any => false,
            Ty::Var(var) => self.info.vars.get(&var.def).is_some_and(|bounds| {
                let bounds = bounds.bounds.bounds().read();
                !bounds.lbs.is_empty() || !bounds.ubs.is_empty()
            }),
            Ty::Let(bounds) => !bounds.lbs.is_empty() || !bounds.ubs.is_empty(),
            _ => true,
        }
    }

    fn check_let(&mut self, let_expr: &Interned<LetExpr>) -> Ty {
        // todo: consistent pattern docs
        let docstring = self.check_docstring(&Decl::pattern(let_expr.span).into());
        let docstring = docstring.as_deref().unwrap_or(&EMPTY_DOCSTRING);

        let term = match &let_expr.body {
            Some(expr) => self.check(expr),
            None => Ty::Builtin(BuiltinTy::None),
        };
        if let Some(annotated) = &docstring.res_ty {
            self.constrain(&term, annotated);
        }
        let value = docstring.res_ty.clone().unwrap_or(term);

        let pat = self.check_pattern(None, &let_expr.pattern, docstring);
        self.constrain(&value, &pat);

        Ty::Builtin(BuiltinTy::None)
    }

    fn check_show(&mut self, show: &Interned<ShowExpr>) -> Ty {
        let selector = show.selector.as_ref().map(|sel| {
            let checked = self.check(sel);
            if Self::content_by_selector(checked.clone()).is_none()
                && let Some(where_base) = Self::extract_where_selector_base(sel)
            {
                return self.check(where_base);
            }
            checked
        });
        let transform = self.check(&show.edit);

        self.constraint_show(selector, transform);
        Ty::Builtin(BuiltinTy::None)
    }

    /// Extracts `elem` from `elem.where(...)` selectors so `#show heading.where(level: 1): it =>`
    /// preserves `Content(Some(HeadingElem))` for `it`.
    fn extract_where_selector_base(expr: &Expr) -> Option<&Expr> {
        let Expr::Apply(apply) = expr else {
            return None;
        };
        let Expr::Select(sel) = &apply.callee else {
            return None;
        };
        if sel.key.name().as_ref() == "where" {
            Some(&sel.lhs)
        } else {
            None
        }
    }

    fn constraint_show(&mut self, selector: Option<Ty>, transform: Ty) -> Option<()> {
        crate::log_debug_ct!("show on {selector:?}, transform {transform:?}");

        let selected = match selector {
            Some(selector) => Self::content_by_selector(selector)?,
            None => Ty::Builtin(BuiltinTy::Content(None)),
        };

        if self.scope_oracle.is_some()
            && let Ty::With(with) = &transform
            && let Some(fn_decl) = self.resolve_callee_func_decl(&with.sig, 0)
        {
            let entry = self.outgoing_calls.entry(CalleeKey::from_decl(&fn_decl)).or_default();
            if entry.len() < super::scope::MAX_OUTGOING_CALLS_PER_CALLEE {
                entry.push(with.with.clone());
            }
        }

        let show_fact = Ty::Func(SigTy::unary(selected, Ty::Any));
        crate::log_debug_ct!("check show_fact type {show_fact:?} value: {transform:?}");
        self.constrain(&transform, &show_fact);

        Some(())
    }

    pub(super) fn content_by_selector(selector: Ty) -> Option<Ty> {
        #[inline(always)]
        fn text_type() -> Ty {
            Ty::Builtin(BuiltinTy::Content(Some(
                Element::of::<typst::text::TextElem>(),
            )))
        }

        crate::log_debug_ct!("check selector {selector:?}");

        Some(match selector {
            Ty::With(with) => return Self::content_by_selector(with.sig.as_ref().clone()),
            Ty::Builtin(BuiltinTy::Type(ty)) => {
                if ty == Type::of::<typst::foundations::Regex>() {
                    text_type()
                } else {
                    return None;
                }
            }
            Ty::Builtin(BuiltinTy::Element(ty)) => Ty::Builtin(BuiltinTy::Content(Some(ty))),
            Ty::Value(ins_ty) => match &ins_ty.val {
                Value::Str(..) => text_type(),
                Value::Content(c) => Ty::Builtin(BuiltinTy::Content(Some(c.elem()))),
                Value::Func(f) => {
                    if let Some(elem) = f.to_element() {
                        Ty::Builtin(BuiltinTy::Content(Some(elem)))
                    } else {
                        return None;
                    }
                }
                Value::Dyn(value) => {
                    if value.ty() == Type::of::<typst::foundations::Regex>() {
                        text_type()
                    } else {
                        return None;
                    }
                }
                _ => return None,
            },
            _ => return None,
        })
    }

    // todo: merge with func call, and regard difference (may be here)
    fn check_set(&mut self, set: &Interned<SetExpr>) -> Ty {
        let callee = self.check(&set.target);
        let args = self.check(&set.args);
        let _cond = set.cond.as_ref().map(|cond| self.check(cond));

        crate::log_debug_ct!("set rule: {callee:?} with {args:?}");

        if let Ty::Args(args) = args {
            let mut worker = ApplyTypeChecker {
                base: self,
                // todo: call site
                call_site: Span::detached(),
                // call_site: set_rule.target().span(),
                call_raw_for_with: Some(callee.clone()),
                resultant: vec![],
                matched_any: false,
            };
            callee.call(&args, true, &mut worker);
            return Ty::from_types(worker.resultant.into_iter());
        }

        Ty::Any
    }

    fn check_ref(&mut self, r: &Interned<RefExpr>) -> Ty {
        let s = r.decl.span();
        let s = (!s.is_detached()).then_some(s);
        let of = self
            .info
            .vars
            .contains_key(&r.decl)
            .then(|| Ty::Var(self.get_var(&r.decl)));
        let of = of.or_else(|| r.root.as_ref().map(|of| self.check(of)));
        let of = of.or_else(|| r.term.clone());
        let of = of.map(|ty| self.narrow_var_ty(&r.decl, ty));
        if let Some((s, of)) = s.zip(of.as_ref()) {
            self.info.witness_at_most(s, of.clone());
        }

        of.unwrap_or(Ty::Any)
    }

    fn check_content_ref(&mut self, content_ref: &Interned<ContentRefExpr>) -> Ty {
        if let Some(body) = content_ref.body.as_ref() {
            self.check(body);
        }
        Ty::Builtin(BuiltinTy::Content(None))
    }

    fn check_path_source(&mut self, source: &Expr) -> Ty {
        let ty = self.check(source);
        self.constrain(
            &ty,
            &Ty::Builtin(BuiltinTy::Path(PathKind::Source {
                allow_package: true,
            })),
        );
        ty
    }

    fn check_import(&mut self, import: &Interned<ImportExpr>) -> Ty {
        self.check_path_source(&import.source);
        self.check_ref(&import.decl);
        Ty::Builtin(BuiltinTy::None)
    }

    fn check_include(&mut self, include: &Interned<IncludeExpr>) -> Ty {
        self.check_path_source(&include.source);
        Ty::Builtin(BuiltinTy::Content(None))
    }

    fn check_contextual(&mut self, expr: &Interned<Expr>) -> Ty {
        let _body = self.check(expr);

        Ty::Builtin(BuiltinTy::Content(None))
    }

    fn check_conditional(&mut self, if_expr: &Interned<IfExpr>) -> Ty {
        let cond = self.check(&if_expr.cond);
        let bn = self.extract_branch_narrowing(&if_expr.cond);
        let saved_flow = self.flow_env.clone();
        let branch_live_input_vars = self.live_input_vars.clone();

        self.apply_narrowing(bn.then_env);
        let then = self.check(&if_expr.then);
        let then_live_input_vars = self.live_input_vars.clone();

        self.flow_env = saved_flow.clone();
        self.live_input_vars = branch_live_input_vars;
        self.apply_narrowing(bn.else_env);
        let else_ = self.check(&if_expr.else_);

        self.flow_env = saved_flow;
        // The current value can still be the input if either branch leaves it untouched.
        self.live_input_vars.extend(then_live_input_vars);

        Ty::If(IfTy::new(cond.into(), then.into(), else_.into()))
    }

    fn check_while_loop(&mut self, while_loop: &Interned<WhileExpr>) -> Ty {
        let _cond = self.check(&while_loop.cond);
        let loop_live_input_vars = self.live_input_vars.clone();
        let _body = self.check(&while_loop.body);
        // A loop body may execute zero times.
        self.live_input_vars.extend(loop_live_input_vars);

        Ty::Any
    }

    fn check_for_loop(&mut self, for_loop: &Interned<ForExpr>) -> Ty {
        let iter = self.check(&for_loop.iter);
        let pattern = self.check_pattern_exp(&for_loop.pattern);

        // todo: This doesn't fully utilize the existing checkers. We have a better way
        // of implementing this check, add a constraint `array(iter) <: pattern`.
        // Note: this is not implemented yet in `TypeChecker::constrain`, so we need to
        // implement similar logic as following checking specific to loop
        // variables.
        if matches!(for_loop.pattern.as_ref(), Pattern::Simple(..)) {
            match &iter {
                Ty::Array(elem) => self.constrain(elem, &pattern),
                Ty::Tuple(elems) => self.constrain_tuple_iter_pattern(elems, &pattern),
                Ty::Var(var) => {
                    if let Some(bounds) = self.info.vars.get(&var.def) {
                        let lbs = bounds.bounds.bounds().read().lbs.clone();
                        for lb in lbs.iter() {
                            match lb {
                                Ty::Array(elem) => {
                                    self.constrain(elem, &pattern);
                                    self.constrain(&iter, &Ty::Array(pattern.clone().into()));
                                }
                                Ty::Tuple(elems) => {
                                    self.constrain_tuple_iter_pattern(elems, &pattern);
                                    let tuple = Ty::Tuple(Interned::new(
                                        elems.iter().map(|_| pattern.clone()).collect::<Vec<_>>(),
                                    ));
                                    self.constrain(&iter, &tuple);
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Ty::Let(bounds) => {
                    for lb in bounds.lbs.iter() {
                        match lb {
                            Ty::Array(elem) => self.constrain(elem, &pattern),
                            Ty::Tuple(elems) => self.constrain_tuple_iter_pattern(elems, &pattern),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        let loop_live_input_vars = self.live_input_vars.clone();
        let _body = self.check(&for_loop.body);
        // A loop body may execute zero times.
        self.live_input_vars.extend(loop_live_input_vars);

        // Reverse container constraint: if `iter` is an open variable (not known
        // to be a dictionary), propagate element constraints back as `iter <: Array<pattern>`.
        if matches!(for_loop.pattern.as_ref(), Pattern::Simple(..))
            && let Ty::Var(var) = &iter
            && let Some(bounds) = self.info.vars.get(&var.def)
        {
            let is_dict_like = bounds
                .bounds
                .bounds()
                .read()
                .lbs
                .iter()
                .any(|lb| lb.is_dict());
            if !is_dict_like {
                self.constrain(&iter, &Ty::Array(pattern.clone().into()));
            }
        }

        Ty::Any
    }

    fn constrain_tuple_iter_pattern(&mut self, elems: &[Ty], pattern: &Ty) {
        if let Some(elem) = self.tuple_iter_element_type(elems) {
            self.constrain(&elem, pattern);
        }
    }

    fn tuple_iter_element_type(&self, elems: &[Ty]) -> Option<Ty> {
        self.tuple_iter_element_type_rec(elems, &mut FxHashSet::default())
    }

    fn tuple_iter_element_type_rec(
        &self,
        elems: &[Ty],
        visited: &mut FxHashSet<DeclExpr>,
    ) -> Option<Ty> {
        let mut types = vec![];

        for elem in elems {
            if let Ty::Unary(unary) = elem
                && unary.op == UnaryOp::Spread
            {
                if let Some(elem) = self.spread_iter_element_type_rec(&unary.lhs, visited) {
                    types.push(elem);
                }
                continue;
            }

            types.push(elem.clone());
        }

        (!types.is_empty()).then(|| Ty::from_types(types.into_iter()))
    }

    fn spread_iter_element_type_rec(
        &self,
        source: &Ty,
        visited: &mut FxHashSet<DeclExpr>,
    ) -> Option<Ty> {
        match source {
            Ty::Array(elem) => Some(elem.as_ref().clone()),
            Ty::Tuple(elems) => self.tuple_iter_element_type_rec(elems, visited),
            Ty::Args(args) => self.args_iter_element_type_rec(args, visited),
            Ty::Var(var) if self.is_arguments_like(source) => Some(Ty::Unary(TypeUnary::new(
                UnaryOp::ElementOf,
                Ty::Var(var.clone()),
            ))),
            Ty::Var(var) => {
                if !visited.insert(var.def.clone()) {
                    return None;
                }
                let bounds = self.info.vars.get(&var.def)?;
                let lbs = bounds.bounds.bounds().read().lbs.clone();
                let elems = lbs
                    .iter()
                    .filter_map(|lb| self.spread_iter_element_type_rec(lb, visited))
                    .collect::<Vec<_>>();
                (!elems.is_empty()).then(|| Ty::from_types(elems.into_iter()))
            }
            Ty::Let(bounds) => {
                let elems = bounds
                    .lbs
                    .iter()
                    .filter_map(|lb| self.spread_iter_element_type_rec(lb, visited))
                    .collect::<Vec<_>>();
                (!elems.is_empty()).then(|| Ty::from_types(elems.into_iter()))
            }
            _ => Some(Ty::Unary(TypeUnary::new(
                UnaryOp::ElementOf,
                source.clone(),
            ))),
        }
    }

    fn args_iter_element_type_rec(
        &self,
        args: &ArgsTy,
        visited: &mut FxHashSet<DeclExpr>,
    ) -> Option<Ty> {
        let mut elems = args.positional_params().cloned().collect::<Vec<_>>();
        if let Some(rest) = args.rest_param()
            && let Some(elem) = self.spread_iter_element_type_rec(rest, visited)
        {
            elems.push(elem);
        }

        (!elems.is_empty()).then(|| Ty::from_types(elems.into_iter()))
    }

    fn check_type(&mut self, ty: &Ty) -> Ty {
        ty.clone()
    }

    pub(crate) fn check_decl(&mut self, decl: &Interned<Decl>) -> Ty {
        let v = Ty::Var(self.get_var(decl));
        match decl.kind() {
            DefKind::Reference => {
                self.constrain(&v, &Ty::Builtin(BuiltinTy::Label));
            }
            DefKind::Module => {
                let ty = if decl.is_def() {
                    Some(Ty::Builtin(BuiltinTy::Module(decl.clone())))
                } else {
                    self.ei.get_def(decl).map(|expr| self.check(&expr))
                };
                if let Some(ty) = ty {
                    self.constrain(&v, &ty);
                }
            }
            _ => {}
        }

        v
    }

    fn check_star(&mut self) -> Ty {
        Ty::Any
    }
}
