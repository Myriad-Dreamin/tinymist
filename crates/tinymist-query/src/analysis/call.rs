//! Hybrid analysis for function calls.

use tinymist_derive::BindTyCtx;

use super::prelude::*;
use super::{SharedContext, Signature};
use crate::analysis::{PrimarySignature, SignatureTarget, analyze_signature};
use crate::ty::{DynTypeBounds, Iface, SelectChecker, TyCtx, TypeInfo, TypeInterface, TypeVar};

/// Describes kind of a parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamKind {
    /// A positional parameter.
    Positional,
    /// A named parameter.
    Named,
    /// A rest (spread) parameter.
    Rest,
}

/// Describes a function call parameter.
#[derive(Debug, Clone)]
pub struct CallParamInfo {
    /// The parameter's kind.
    pub kind: ParamKind,
    /// Whether the parameter is a content block.
    pub is_content_block: bool,
    /// The name of the parameter.
    pub param_name: StrRef,
}

/// Describes a function call.
#[derive(Debug, Clone)]
pub struct CallInfo {
    /// The called function's signature.
    pub signature: Signature,
    /// The mapping of arguments syntax nodes to their respective parameter
    /// info.
    pub arg_mapping: HashMap<SyntaxNode, CallParamInfo>,
}

/// Gets the callee and argument nodes for a normal or math call.
pub fn call_parts<'a>(node: &LinkedNode<'a>) -> Option<(LinkedNode<'a>, LinkedNode<'a>)> {
    match node.cast::<ast::Expr>()? {
        ast::Expr::FuncCall(call) => {
            let callee = call.callee();
            // todo: reduce many such patterns
            if !callee.hash() && !matches!(callee, ast::Expr::MathIdent(_)) {
                return None;
            }

            let callee_node = node.find(callee.span())?;
            let args_node = node.find(call.args().span())?;
            Some((callee_node, args_node))
        }
        ast::Expr::MathCall(call) => {
            let callee_node = node.find(call.callee().to_untyped().span())?;
            let args_node = node.find(call.args().span())?;
            Some((callee_node, args_node))
        }
        _ => None,
    }
}

/// Checks whether the first positional parameter of the signature is a `self`
/// that is implicitly passed by a method call, e.g. `(1, 2).fold(..)`, but not
/// `array.fold((1, 2), ..)`.
pub(crate) fn has_bound_self(
    ctx: &Arc<SharedContext>,
    source: &Source,
    callee: &LinkedNode,
    sig: &Signature,
) -> bool {
    let Some(ast::Expr::FieldAccess(access)) = callee.cast::<ast::Expr>() else {
        return false;
    };
    // The signature of `f.with` or `f.where` is the one of `f` itself.
    if matches!(access.field().as_str(), "with" | "where") {
        return false;
    }
    let first = sig.primary().get_pos(0);
    if first.is_none_or(|param| param.name.as_ref() != "self") {
        return false;
    }

    let info = ctx.type_check(source);
    let mut checker = StaticFieldChecker {
        info: &info,
        is_static: false,
    };
    if let Some(ty) = info.type_of_span(access.target().span()) {
        ty.select(&access.field().get().into(), true, &mut checker);
    }

    !checker.is_static
}

/// Checks whether a field is selected from a scope or a dictionary, instead of
/// being a method of the receiver.
#[derive(BindTyCtx)]
#[bind(info)]
struct StaticFieldChecker<'a> {
    info: &'a TypeInfo,
    is_static: bool,
}

impl SelectChecker for StaticFieldChecker<'_> {
    fn select(&mut self, iface: Iface, key: &StrRef, _pol: bool) {
        self.is_static |= match iface {
            Iface::TypeType { .. }
            | Iface::Func { .. }
            | Iface::Module { .. }
            | Iface::ModuleVal { .. } => true,
            Iface::Dict(dict) => dict.field_by_name(key).is_some(),
            Iface::Value { val, .. } => val.contains(key),
            _ => false,
        };
    }
}

// todo: cache call
/// Analyzes a function call.
#[typst_macros::time(span = node.span())]
pub fn analyze_call(
    ctx: &mut LocalContext,
    source: Source,
    node: LinkedNode,
) -> Option<Arc<CallInfo>> {
    log::trace!("func call found: {node:?}");
    let (callee_node, args_node) = call_parts(&node)?;
    Some(Arc::new(analyze_call_no_cache(
        ctx,
        source,
        callee_node,
        args_node,
    )?))
}

/// Analyzes a function call without caching the result.
// todo: testing
pub fn analyze_call_no_cache(
    ctx: &mut LocalContext,
    source: Source,
    callee_node: LinkedNode,
    args_node: LinkedNode,
) -> Option<CallInfo> {
    let signature = analyze_signature(
        ctx.shared(),
        SignatureTarget::SyntaxFast(source.clone(), callee_node.span()),
    )?;
    log::trace!("got signature {signature:?}");

    let mut info = CallInfo {
        arg_mapping: HashMap::new(),
        signature: signature.clone(),
    };

    enum PosState {
        Init,
        Pos(usize),
        Variadic,
        Final,
    }

    struct PosBuilder {
        state: PosState,
        out_of_arg_list: bool,
        signature: Arc<PrimarySignature>,
    }

    impl PosBuilder {
        fn advance(&mut self, info: &mut CallInfo, arg: Option<SyntaxNode>) {
            let (kind, param) = match self.state {
                PosState::Init => {
                    if !self.signature.pos().is_empty() {
                        self.state = PosState::Pos(0);
                    } else if self.signature.has_spread_right() {
                        self.state = PosState::Variadic;
                    } else {
                        self.state = PosState::Final;
                    }

                    return;
                }
                PosState::Pos(pos) => {
                    if pos + 1 < self.signature.pos_size() {
                        self.state = PosState::Pos(pos + 1);
                    } else if self.signature.has_spread_right() {
                        self.state = PosState::Variadic;
                    } else {
                        self.state = PosState::Final;
                    }

                    (ParamKind::Positional, self.signature.get_pos(pos).unwrap())
                }
                PosState::Variadic => (ParamKind::Rest, self.signature.rest().unwrap()),
                PosState::Final => return,
            };

            if let Some(arg) = arg {
                let is_content_block =
                    self.out_of_arg_list && arg.kind() == SyntaxKind::ContentBlock;
                info.arg_mapping.insert(
                    arg,
                    CallParamInfo {
                        kind,
                        is_content_block,
                        param_name: param.name.clone(),
                    },
                );
            }
        }

        fn advance_rest(&mut self, info: &mut CallInfo, arg: Option<SyntaxNode>) {
            match self.state {
                PosState::Init => unreachable!(),
                // todo: not precise
                PosState::Pos(..) => {
                    if self.signature.has_spread_right() {
                        self.state = PosState::Variadic;
                    } else {
                        self.state = PosState::Final;
                    }
                }
                PosState::Variadic => {}
                PosState::Final => return,
            };

            let Some(rest) = self.signature.rest() else {
                return;
            };

            if let Some(arg) = arg {
                let is_content_block =
                    self.out_of_arg_list && arg.kind() == SyntaxKind::ContentBlock;
                info.arg_mapping.insert(
                    arg,
                    CallParamInfo {
                        kind: ParamKind::Rest,
                        is_content_block,
                        param_name: rest.name.clone(),
                    },
                );
            }
        }

        fn set_out_of_arg_list(&mut self, o: bool) {
            self.out_of_arg_list = o;
        }
    }

    let mut pos_builder = PosBuilder {
        state: PosState::Init,
        out_of_arg_list: true,
        signature: signature.primary().clone(),
    };
    pos_builder.advance(&mut info, None);

    if has_bound_self(ctx.shared(), &source, &callee_node, &signature) {
        pos_builder.advance(&mut info, None);
    }

    for args in signature.bindings().iter().rev() {
        for _arg in args.items.iter().filter(|arg| arg.name.is_none()) {
            pos_builder.advance(&mut info, None);
        }
    }

    for node in args_node.children() {
        match node.kind() {
            SyntaxKind::LeftParen => {
                pos_builder.set_out_of_arg_list(false);
                continue;
            }
            SyntaxKind::RightParen => {
                pos_builder.set_out_of_arg_list(true);
                continue;
            }
            _ => {}
        }
        let arg_tag = node.get().clone();
        let Some(arg) = node.cast::<ast::Arg>() else {
            continue;
        };

        match arg {
            ast::Arg::Named(named) => {
                let n = named.name().get().into();

                if let Some(param) = signature.primary().get_named(&n) {
                    info.arg_mapping.insert(
                        arg_tag,
                        CallParamInfo {
                            kind: ParamKind::Named,
                            is_content_block: false,
                            param_name: param.name.clone(),
                        },
                    );
                }
            }
            ast::Arg::Pos(..) => {
                pos_builder.advance(&mut info, Some(arg_tag));
            }
            ast::Arg::Spread(..) => pos_builder.advance_rest(&mut info, Some(arg_tag)),
        }
    }

    Some(info)
}
