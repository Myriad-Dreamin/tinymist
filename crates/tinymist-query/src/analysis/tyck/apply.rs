//! Type checking at apply site

use super::*;
use crate::adt::interner::Interned;
use crate::ty::Sig;
use crate::{analysis::ApplyChecker, ty::ArgsTy};

#[derive(BindTyCtx)]
#[bind(base)]
pub struct ApplyTypeChecker<'a, 'b> {
    pub(super) base: &'a mut TypeChecker<'b>,
    pub call_site: Span,
    pub call_raw_for_with: Option<Ty>,
    pub resultant: Vec<Ty>,
    pub matched_any: bool,
}

impl ApplyChecker for ApplyTypeChecker<'_, '_> {
    fn apply(&mut self, sig: Sig, args: &Interned<ArgsTy>, pol: bool) {
        if !matches!(sig, Sig::TypeCons { val, .. } if val.constructor().is_err()) {
            self.matched_any = true;
        }
        let (sig, is_partialize) = match sig {
            Sig::Partialize(sig) => (*sig, true),
            sig => (sig, false),
        };

        if !is_partialize && let Some(ty) = sig.call(args, pol, self.base) {
            self.resultant.push(ty);
        }

        // todo: remove this after we implemented dependent types
        match sig {
            Sig::TypeCons { val, .. } => {
                if *val == typst::foundations::Type::of::<typst::foundations::Type>()
                    && let Some(p0) = args.pos(0)
                {
                    self.resultant
                        .push(Ty::Unary(TypeUnary::new(UnaryOp::TypeOf, p0.clone())));
                }
            }
            Sig::Builtin(BuiltinSig::TupleMap(this)) => {
                if let Some(p0) = args.pos(0) {
                    let mut resultants = vec![];
                    crate::log_debug_ct!("syntax check tuple map {this:?} {p0:?}");
                    let mut mapper = |base: &mut TypeChecker, sig: Sig<'_>, _pol| {
                        resultants.push(Ty::Any);

                        match sig {
                            Sig::TupleCons(cons) => {
                                let res = cons
                                    .iter()
                                    .map(|elem| {
                                        crate::log_debug_ct!(
                                            "tuple map check on tuple elem: {elem:?} {p0:?}"
                                        );
                                        let args = ArgsTy::unary(elem.clone(), Ty::Any);
                                        let mut mapper = ApplyTypeChecker {
                                            base,
                                            call_site: Span::detached(),
                                            call_raw_for_with: None,
                                            resultant: vec![],
                                            matched_any: false,
                                        };
                                        p0.call(&args, true, &mut mapper);
                                        Ty::from_types(mapper.resultant.into_iter())
                                    })
                                    .collect::<Vec<_>>();
                                self.resultant.push(Ty::Tuple(res.into()));
                            }
                            Sig::ArrayCons(elem) => {
                                crate::log_debug_ct!("array map check on array: {elem:?} {p0:?}");
                                let args = ArgsTy::unary(elem.as_ref().clone(), Ty::Any);
                                let mut mapper = ApplyTypeChecker {
                                    base,
                                    call_site: Span::detached(),
                                    call_raw_for_with: None,
                                    resultant: vec![],
                                    matched_any: false,
                                };
                                p0.call(&args, true, &mut mapper);
                                let res = Ty::from_types(mapper.resultant.into_iter());
                                self.resultant.push(Ty::Array(res.into()));
                            }
                            _ => {}
                        }
                    };
                    let mut worker = TupleChecker {
                        base: self.base,
                        driver: &mut mapper,
                    };
                    this.tuple_element_of(pol, &mut worker);
                    crate::log_debug_ct!("resultant: {resultants:?}");
                }
            }
            Sig::Builtin(BuiltinSig::TupleAt(this)) => {
                if let Some(p0) = args.pos(0) {
                    let mut resultants = vec![];
                    crate::log_debug_ct!("syntax check tuple at {this:?} {p0:?}");

                    // todo: caster
                    let arg_offset = match p0 {
                        Ty::Value(v) => match v.val {
                            Value::Int(arg_offset) => Ok(arg_offset as usize),
                            Value::Float(arg_offset) => Ok(arg_offset as usize),
                            _ => Err(p0),
                        },
                        ty => Err(ty),
                    };

                    let mut mapper = |_base: &mut TypeChecker, sig: Sig<'_>, _pol| {
                        resultants.push(Ty::Any);

                        match sig {
                            Sig::TupleCons(cons) => {
                                crate::log_debug_ct!(
                                    "tuple at check on tuple elem: {cons:?} {p0:?}"
                                );
                                let sel = match arg_offset {
                                    Ok(arg_offset) => cons.get(arg_offset).cloned(),
                                    Err(_) => None,
                                };

                                let res =
                                    sel.unwrap_or_else(|| Ty::from_types(cons.iter().cloned()));
                                self.resultant.push(res);
                            }
                            Sig::ArrayCons(elem) => {
                                crate::log_debug_ct!("array at check on array: {elem:?} {p0:?}");
                                self.resultant.push(elem.as_ref().clone());
                            }
                            _ => {}
                        }
                    };
                    let mut worker = TupleChecker {
                        base: self.base,
                        driver: &mut mapper,
                    };
                    this.tuple_element_of(pol, &mut worker);
                    crate::log_debug_ct!("resultant: {resultants:?}");
                }
            }
            Sig::Builtin(BuiltinSig::ArgumentsPos(this)) => {
                if args.positional_params().len() == 0
                    && args.named_params().len() == 0
                    && args.rest_param().is_none()
                {
                    let res = match this {
                        Ty::Args(args) => {
                            let mut elements =
                                args.positional_params().cloned().collect::<Vec<_>>();
                            if let Some(rest) = args.rest_param() {
                                elements
                                    .push(Ty::Unary(TypeUnary::new(UnaryOp::Spread, rest.clone())));
                            }
                            Ty::Tuple(elements.into())
                        }
                        Ty::Builtin(BuiltinTy::Args) => Ty::Array(Ty::Any.into()),
                        this => Ty::Tuple(
                            vec![Ty::Unary(TypeUnary::new(UnaryOp::Spread, this.clone()))].into(),
                        ),
                    };
                    self.resultant.push(res);
                }
            }
            Sig::Value { val, .. } if !is_partialize => {
                if let Some(name) = val.name() {
                    let size_dict = || {
                        let len_ty = Ty::Builtin(BuiltinTy::Type(typst::foundations::Type::of::<
                            typst::layout::Length,
                        >()));
                        Ty::Dict(RecordTy::new(vec![
                            ("width".into(), len_ty.clone()),
                            ("height".into(), len_ty),
                        ]))
                    };
                    match name {
                        "layout" => {
                            if let Some(cb) = args.pos(0) {
                                let cb_sig = Ty::Func(SigTy::unary(size_dict(), Ty::Any));
                                self.base.constrain(cb, &cb_sig);
                            }
                            self.resultant.push(Ty::Builtin(BuiltinTy::Content(None)));
                        }
                        "measure" => {
                            self.resultant.push(size_dict());
                        }
                        "query" => {
                            if let Some(sel) = args.pos(0) {
                                let resolved = self.base.shallow_lower_bound(sel.clone());
                                if let Some(elem_ty) = TypeChecker::content_by_selector(resolved) {
                                    self.resultant.push(Ty::Array(elem_ty.into()));
                                }
                            }
                        }
                        "here" => {
                            self.resultant.push(Ty::Builtin(BuiltinTy::Type(
                                typst::foundations::Type::of::<typst::introspection::Location>(),
                            )));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }

        let callee = sig.ty();

        let Some(SigShape { sig, withs }) = sig.shape(self.base) else {
            return;
        };
        self.base.constrain_sig_inputs(&sig, args, withs);

        if let Some(callee) = callee.clone() {
            self.base.info.witness_at_least(self.call_site, callee);
        }

        if is_partialize {
            crate::log_debug_ct!("Partialize location {sig:?} a.k.a {callee:?}");
            if let Some(Ty::Select(call_raw_for_with)) = self.call_raw_for_with.take() {
                if self.base.scope_oracle.is_some()
                    && let Some(fn_decl) =
                        self.base.resolve_callee_func_decl(&call_raw_for_with.ty, 0)
                    && self.base.is_foreign_decl(&fn_decl)
                {
                    let entry = self.base.outgoing_calls.entry(CalleeKey::from_decl(&fn_decl)).or_default();
                    if entry.len() < super::scope::MAX_OUTGOING_CALLS_PER_CALLEE {
                        entry.push(args.clone());
                    }
                }
                self.resultant.push(Ty::With(SigWithTy::new(
                    call_raw_for_with.ty.clone(),
                    args.clone(),
                )));
            }
        }
    }
}

trait TupleCheckDriver {
    fn check(&mut self, base: &mut TypeChecker, sig: Sig, pol: bool);
}

impl<T: FnMut(&mut TypeChecker, Sig, bool)> TupleCheckDriver for T {
    fn check(&mut self, base: &mut TypeChecker, sig: Sig, pol: bool) {
        self(base, sig, pol);
    }
}

#[derive(BindTyCtx)]
#[bind(base)]
pub struct TupleChecker<'a, 'b> {
    pub(super) base: &'a mut TypeChecker<'b>,
    driver: &'a mut dyn TupleCheckDriver,
}

impl ApplyChecker for TupleChecker<'_, '_> {
    fn apply(&mut self, sig: Sig, _args: &Interned<ArgsTy>, pol: bool) {
        self.driver.check(self.base, sig, pol);
    }
}
