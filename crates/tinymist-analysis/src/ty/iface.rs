use ecow::EcoString;
use typst::foundations::{Dict, Func, Module, Scope, Type};
use typst::syntax::FileId;

use super::{BoundCheckContext, BoundChecker};
use crate::{
    syntax::{Decl, DeclExpr},
    ty::prelude::*,
};

/// A type that represents the interface of a type.
#[derive(Debug, Clone, Copy)]
pub enum Iface<'a> {
    /// An array type.
    Array(&'a Interned<Ty>),
    /// A tuple type.
    Tuple(&'a Interned<Vec<Ty>>),
    /// A dictionary type.
    Dict(&'a Interned<RecordTy>),
    /// An arguments type.
    Args {
        /// The original type.
        at: &'a Ty,
    },
    /// A content type.
    Content {
        /// The element type.
        val: &'a typst::foundations::Element,
        /// The original type.
        at: &'a Ty,
    },
    /// A type type.
    TypeType {
        /// The type type.
        val: &'a typst::foundations::Type,
        /// The original type.
        at: &'a Ty,
    },
    /// A type.
    Type {
        /// The type.
        val: &'a typst::foundations::Type,
        /// The original type.
        at: &'a Ty,
    },
    /// A function type.
    Func {
        /// The function.
        val: &'a typst::foundations::Func,
        /// The original type.
        at: &'a Ty,
    },
    /// A value type.
    Value {
        /// The value.
        val: &'a Dict,
        /// The original type.
        at: &'a Ty,
    },
    /// A module type.
    Module {
        /// The module.
        val: FileId,
        /// The original type.
        at: &'a Ty,
    },
    /// A module value type.
    ModuleVal {
        /// The module value.
        val: &'a Module,
        /// The original type.
        at: &'a Ty,
    },
}

impl Iface<'_> {
    /// Converts the interface to a type.
    pub fn to_type(self) -> Ty {
        match self {
            Iface::Array(ty) => Ty::Array(ty.clone()),
            Iface::Tuple(tys) => Ty::Tuple(tys.clone()),
            Iface::Dict(dict) => Ty::Dict(dict.clone()),
            Iface::Args { at }
            | Iface::Content { at, .. }
            | Iface::TypeType { at, .. }
            | Iface::Type { at, .. }
            | Iface::Func { at, .. }
            | Iface::Value { at, .. }
            | Iface::Module { at, .. }
            | Iface::ModuleVal { at, .. } => at.clone(),
        }
    }

    /// Selects the given key from the interface.
    pub fn select(self, ctx: &mut impl TyCtxMut, key: &StrRef) -> Option<Ty> {
        crate::log_debug_ct!("iface shape: {self:?}");

        match self {
            Iface::Array(..) | Iface::Tuple(..) => {
                select_scope(Some(Type::of::<typst::foundations::Array>().scope()), key)
            }
            Iface::Dict(dict) => dict.field_by_name(key).cloned(),
            Iface::Args { at } => {
                if BuiltinSig::arguments_method(at, key).is_some() {
                    return None;
                }
                select_scope(Some(Type::of::<typst::foundations::Args>().scope()), key)
            }
            Iface::Content { val, .. } => select_scope(Some(val.scope()), key),
            // todo: distinguish TypeType and Type
            Iface::TypeType { val, .. } | Iface::Type { val, .. } => {
                select_scope(Some(val.scope()), key)
            }
            Iface::Func { val, .. } => select_scope(val.scope(), key),
            Iface::Value { val, at: _ } => ctx.type_of_dict(val).field_by_name(key).cloned(),
            Iface::Module { val, at: _ } => ctx.check_module_item(val, key),
            Iface::ModuleVal { val, at: _ } => ctx.type_of_module(val).field_by_name(key).cloned(),
        }
    }
}

/// Selects the given key from the given scope.
fn select_scope(scope: Option<&Scope>, key: &str) -> Option<Ty> {
    let scope = scope?;
    let sub = scope.get(key)?;
    let sub_span = sub.span();
    Some(Ty::Value(InsTy::new_at(sub.read().clone(), sub_span)))
}

/// A trait to check the interface of a type.
pub trait IfaceChecker: TyCtx {
    /// Checks the interface of the given type.
    fn check(&mut self, iface: Iface, ctx: &mut IfaceCheckContext, pol: bool) -> Option<()>;
}

impl Ty {
    /// Iterates over the signatures of the given type.
    pub fn iface_surface(
        &self,
        pol: bool,
        // iface_kind: IfaceSurfaceKind,
        checker: &mut impl IfaceChecker,
    ) {
        let context = IfaceCheckContext { args: Vec::new() };
        let mut worker = IfaceCheckDriver {
            ctx: context,
            checker,
            visited_vars: FxHashSet::default(),
            visited_nodes: FxHashSet::default(),
            shadowed_fields: FxHashSet::default(),
        };
        let mut bctx = BoundCheckContext::default();

        worker.ty(self, pol, &mut bctx);
    }
}

/// A context to check the interface of a type.
pub struct IfaceCheckContext {
    /// The arguments of the function.
    pub args: Vec<Interned<SigTy>>,
}

/// A driver to check the interface of a type.
#[derive(BindTyCtx)]
#[bind(checker)]
pub struct IfaceCheckDriver<'a> {
    ctx: IfaceCheckContext,
    checker: &'a mut dyn IfaceChecker,
    visited_vars: FxHashSet<(DeclExpr, bool)>,
    visited_nodes: FxHashSet<(std::mem::Discriminant<Ty>, usize, bool)>,
    shadowed_fields: FxHashSet<EcoString>,
}

impl BoundChecker for IfaceCheckDriver<'_> {
    fn collect(&mut self, ty: &Ty, pol: bool) {
        let mut bctx = BoundCheckContext::default();
        self.ty(ty, pol, &mut bctx);
    }

    fn collect_with_ctx(&mut self, ty: &Ty, pol: bool, ctx: &mut BoundCheckContext) {
        self.ty(ty, pol, ctx);
    }

    fn check_var(&mut self, u: &Interned<TypeVar>, pol: bool, ctx: &mut BoundCheckContext) {
        if self.shadowed_fields.is_empty() && !self.visited_vars.insert((u.def.clone(), pol)) {
            return;
        }
        ctx.check_var_rec(u, pol, self);
    }
}

impl IfaceCheckDriver<'_> {
    /// Determines whether to check the array as an interface.
    fn array_as_iface(&self) -> bool {
        true
    }

    /// Determines whether to check the dictionary as an interface.
    fn dict_as_iface(&self) -> bool {
        true
    }

    /// Determines whether to check the value as an interface.
    fn value_as_iface(&self) -> bool {
        true
    }

    /// Emits a `RecordTy`, filtering out any fields currently shadowed by an
    /// enclosing `WithRecord` override.
    fn check_record(&mut self, sig: &Interned<RecordTy>, pol: bool) {
        if self.shadowed_fields.is_empty()
            || !sig
                .names
                .names
                .iter()
                .any(|n| self.shadowed_fields.contains(n.as_ref()))
        {
            self.checker.check(Iface::Dict(sig), &mut self.ctx, pol);
            return;
        }
        let filtered: Vec<(StrRef, Ty)> = sig
            .interface()
            .filter(|(name, _)| !self.shadowed_fields.contains(name.as_ref()))
            .map(|(name, ty)| (name.clone(), ty.clone()))
            .collect();
        if !filtered.is_empty() {
            let rec = RecordTy::new(filtered);
            self.checker.check(Iface::Dict(&rec), &mut self.ctx, pol);
        }
    }

    /// Checks the interface of the given type.
    fn ty(&mut self, at: &Ty, pol: bool, bctx: &mut BoundCheckContext) {
        crate::log_debug_ct!("check iface ty: {at:?}");

        if !bctx.enter() {
            return;
        }
        if self.shadowed_fields.is_empty()
            && let Some((disc, addr)) = at.interned_id()
            && !self.visited_nodes.insert((disc, addr, pol))
        {
            bctx.leave();
            return;
        }

        match at {
            Ty::Builtin(BuiltinTy::Stroke) if self.dict_as_iface() => {
                self.check_record(&FLOW_STROKE_DICT, pol);
            }
            Ty::Builtin(BuiltinTy::Margin) if self.dict_as_iface() => {
                self.check_record(&FLOW_MARGIN_DICT, pol);
            }
            Ty::Builtin(BuiltinTy::Inset) if self.dict_as_iface() => {
                self.check_record(&FLOW_INSET_DICT, pol);
            }
            Ty::Builtin(BuiltinTy::Outset) if self.dict_as_iface() => {
                self.check_record(&FLOW_OUTSET_DICT, pol);
            }
            Ty::Builtin(BuiltinTy::Radius) if self.dict_as_iface() => {
                self.check_record(&FLOW_RADIUS_DICT, pol);
            }
            Ty::Builtin(BuiltinTy::TextFont) if self.dict_as_iface() => {
                self.check_record(&FLOW_TEXT_FONT_DICT, pol);
            }
            Ty::Builtin(BuiltinTy::Args) => {
                self.checker.check(Iface::Args { at }, &mut self.ctx, pol);
            }
            Ty::Value(ins_ty) => {
                // todo: deduplicate checking early
                if self.value_as_iface() {
                    match &ins_ty.val {
                        Value::Module(val) => {
                            self.checker
                                .check(Iface::ModuleVal { val, at }, &mut self.ctx, pol);
                        }
                        Value::Dict(dict) => {
                            if self.shadowed_fields.is_empty()
                                || !dict
                                    .iter()
                                    .any(|(k, _)| self.shadowed_fields.contains(k.as_str()))
                            {
                                self.checker.check(
                                    Iface::Value { val: dict, at },
                                    &mut self.ctx,
                                    pol,
                                );
                            } else {
                                let filtered: Dict = dict
                                    .iter()
                                    .filter(|(k, _)| !self.shadowed_fields.contains(k.as_str()))
                                    .map(|(k, v)| (k.clone(), v.clone()))
                                    .collect();
                                if !filtered.is_empty() {
                                    self.checker.check(
                                        Iface::Value { val: &filtered, at },
                                        &mut self.ctx,
                                        pol,
                                    );
                                }
                            }
                        }
                        Value::Type(ty) => {
                            self.checker
                                .check(Iface::TypeType { val: ty, at }, &mut self.ctx, pol);
                        }
                        Value::Func(func) => {
                            self.checker
                                .check(Iface::Func { val: func, at }, &mut self.ctx, pol);
                        }
                        Value::Args(..) => {
                            self.checker.check(Iface::Args { at }, &mut self.ctx, pol);
                        }
                        Value::None
                        | Value::Auto
                        | Value::Bool(_)
                        | Value::Int(_)
                        | Value::Float(_)
                        | Value::Length(..)
                        | Value::Angle(..)
                        | Value::Ratio(..)
                        | Value::Relative(..)
                        | Value::Fraction(..)
                        | Value::Color(..)
                        | Value::Gradient(..)
                        | Value::Tiling(..)
                        | Value::Symbol(..)
                        | Value::Version(..)
                        | Value::Str(..)
                        | Value::Bytes(..)
                        | Value::Label(..)
                        | Value::Datetime(..)
                        | Value::Decimal(..)
                        | Value::Duration(..)
                        | Value::Content(..)
                        | Value::Styles(..)
                        | Value::Array(..)
                        | Value::Dyn(..) => {
                            self.checker.check(
                                Iface::Type {
                                    val: &ins_ty.val.ty(),
                                    at,
                                },
                                &mut self.ctx,
                                pol,
                            );
                        }
                    }
                }
            }
            // todo: more builtin types to check
            Ty::Builtin(BuiltinTy::Content(Some(elem))) if self.value_as_iface() => {
                self.checker
                    .check(Iface::Content { val: elem, at }, &mut self.ctx, pol);
            }
            Ty::Builtin(BuiltinTy::Content(..)) if self.value_as_iface() => {
                let ty = Type::of::<typst::foundations::Content>();
                self.checker
                    .check(Iface::Type { val: &ty, at }, &mut self.ctx, pol);
            }
            Ty::Unary(un) if un.op == crate::syntax::UnaryOp::Context && self.value_as_iface() => {
                let ty = Type::of::<typst::foundations::Content>();
                self.checker
                    .check(Iface::Type { val: &ty, at }, &mut self.ctx, pol);
            }
            Ty::Builtin(BuiltinTy::Type(ty)) if self.value_as_iface() => {
                // todo: distinguish between element and function
                self.checker
                    .check(Iface::Type { val: ty, at }, &mut self.ctx, pol);
            }
            Ty::Builtin(BuiltinTy::Element(elem)) if self.value_as_iface() => {
                self.checker.check(
                    Iface::Func {
                        val: &Func::from(*elem),
                        at,
                    },
                    &mut self.ctx,
                    pol,
                );
            }
            Ty::Builtin(BuiltinTy::Module(module)) => {
                if let Decl::Module(m) = module.as_ref() {
                    self.checker
                        .check(Iface::Module { val: m.fid, at }, &mut self.ctx, pol);
                }
            }
            // Ty::Func(..) if self.value_as_iface() => {
            //     self.checker.check(Iface::Type(sig), &mut self.ctx, pol);
            // }
            // Ty::Array(sig) if self.array_as_sig() => {
            //     // let sig = FlowSignature::array_cons(*sig.clone(), true);
            //     self.checker.check(Iface::ArrayCons(sig), &mut self.ctx, pol);
            // }
            // // todo: tuple
            // Ty::Tuple(_) => {}
            Ty::Dict(sig) if self.dict_as_iface() => {
                self.check_record(sig, pol);
            }
            Ty::WithRecord(ext) if self.dict_as_iface() => {
                self.check_record(&ext.fields, pol);
                let mut added = Vec::new();
                for name in ext.fields.names.names.iter() {
                    let key = EcoString::from(name.as_ref());
                    if self.shadowed_fields.insert(key.clone()) {
                        added.push(key);
                    }
                }
                bctx.enter_shadow();
                bctx.ty(&ext.base, pol, self);
                bctx.leave_shadow();
                for name in added {
                    self.shadowed_fields.remove(&name);
                }
            }
            Ty::Tuple(sig) if self.array_as_iface() => {
                // self.check_dict_signature(sig, pol, self.checker);
                self.checker.check(Iface::Tuple(sig), &mut self.ctx, pol);
            }
            Ty::Array(sig) if self.array_as_iface() => {
                // self.check_dict_signature(sig, pol, self.checker);
                self.checker.check(Iface::Array(sig), &mut self.ctx, pol);
            }
            Ty::Args(..) => {
                self.checker.check(Iface::Args { at }, &mut self.ctx, pol);
            }
            Ty::Dict(..) | Ty::WithRecord(..) => {
                self.checker.check(
                    Iface::Type {
                        val: &Type::of::<typst::foundations::Dict>(),
                        at,
                    },
                    &mut self.ctx,
                    pol,
                );
            }
            Ty::Tuple(..) | Ty::Array(..) => {
                self.checker.check(
                    Iface::Type {
                        val: &Type::of::<typst::foundations::Array>(),
                        at,
                    },
                    &mut self.ctx,
                    pol,
                );
            }
            Ty::Inter(items) => {
                let norm = super::dnf::normalize_boolean(at);
                if norm != *at {
                    bctx.keep_temp(norm.clone());
                    self.ty(&norm, pol, bctx);
                } else {
                    for item in items.iter() {
                        self.ty(item, pol, bctx);
                    }
                }
            }
            Ty::Neg(_) => {
                let norm = super::dnf::normalize_boolean(at);
                if norm != *at {
                    bctx.keep_temp(norm.clone());
                    self.ty(&norm, pol, bctx);
                }
            }
            Ty::If(if_ty) => {
                self.ty(&if_ty.then, pol, bctx);
                self.ty(&if_ty.else_, pol, bctx);
            }
            Ty::Binary(bin) if bin.op == typst::syntax::ast::BinOp::Add => {
                let [lhs, rhs] = bin.operands();
                self.ty(lhs, pol, bctx);
                self.ty(rhs, pol, bctx);
            }
            Ty::Var(..) => bctx.ty(at, pol, self),
            _ if at.has_bounds() => bctx.ty(at, pol, self),
            _ => {}
        }

        bctx.leave();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::Decl;
    use typst::syntax::ast::BinOp;

    struct DictKeyCollector {
        bounds: FxHashMap<DeclExpr, DynTypeBounds>,
        keys: Vec<String>,
    }

    impl TyCtx for DictKeyCollector {
        fn local_bind_of(&self, _var: &Interned<TypeVar>) -> Option<Ty> {
            None
        }

        fn global_bounds(&self, var: &Interned<TypeVar>, _pol: bool) -> Option<DynTypeBounds> {
            self.bounds.get(&var.def).cloned()
        }
    }

    impl IfaceChecker for DictKeyCollector {
        fn check(&mut self, iface: Iface, _ctx: &mut IfaceCheckContext, _pol: bool) -> Option<()> {
            if let Iface::Dict(rec) = iface {
                for name in rec.names.names.iter() {
                    self.keys.push(name.as_ref().to_owned());
                }
            }
            Some(())
        }
    }

    #[test]
    fn cyclic_if_and_binary_var_does_not_stack_overflow() {
        let a = TypeVar::new("a".into(), Decl::lit("a").into());
        let rec = RecordTy::new(vec![("alpha".into(), Ty::Any)]);

        let cyclic_if = Ty::If(IfTy::new(
            Ty::Boolean(None).into(),
            Ty::Var(a.clone()).into(),
            Ty::Dict(rec.clone()).into(),
        ));
        let cyclic_add = Ty::Binary(TypeBinary::new(
            BinOp::Add,
            Ty::Var(a.clone()),
            Ty::Dict(rec),
        ));

        let mut a_bounds = DynTypeBounds::default();
        a_bounds.ubs.insert_mut(cyclic_if);
        a_bounds.lbs.insert_mut(cyclic_add);

        let mut collector = DictKeyCollector {
            bounds: [(a.def.clone(), a_bounds)].into_iter().collect(),
            keys: Vec::new(),
        };

        Ty::Var(a).iface_surface(true, &mut collector);
        assert!(collector.keys.iter().any(|k| k == "alpha"));
    }
}
