use ecow::{EcoString, eco_format};
use tinymist_std::hash::hash128;
use tinymist_world::vfs::WorkspaceResolver;
use typst::foundations::Repr;

use super::{is_plain_value, term_value};
use crate::{ty::prelude::*, upstream::truncated_repr_};

impl Ty {
    /// Describes the given type.
    pub fn repr(&self) -> Option<EcoString> {
        let mut worker = TypeDescriber {
            repr: true,
            ..Default::default()
        };
        worker.describe_root(self)
    }

    /// Describes available value instances of the given type.
    pub fn value_repr(&self) -> Option<EcoString> {
        let mut worker = TypeDescriber {
            repr: true,
            value: true,
            ..Default::default()
        };
        worker.describe_root(self)
    }

    /// Describe the given type.
    pub fn describe(&self) -> Option<EcoString> {
        let mut worker = TypeDescriber::default();
        worker.describe_root(self)
    }

    // todo: extend this cache idea for all crate?
    // #[allow(clippy::mutable_key_type)]
    // let mut describe_cache = HashMap::<Ty, String>::new();
    // let doc_ty = |ty: Option<&Ty>| {
    //     let ty = ty?;
    //     let short = {
    //         describe_cache
    //             .entry(ty.clone())
    //             .or_insert_with(|| ty.describe().unwrap_or_else(||
    // "unknown".to_string()))             .clone()
    //     };

    //     Some((short, format!("{ty:?}")))
    // };
}

/// A worker to describe types.
#[derive(Default)]
struct TypeDescriber {
    /// Whether to describe the representation of the type.
    repr: bool,
    /// Whether to describe the value instances of the type.
    value: bool,
    /// The cache to describe types.
    described: HashMap<u128, EcoString>,
    /// Visited interned DAG node identities for the current `describe_root` call.
    visited: FxHashSet<(std::mem::Discriminant<Ty>, usize)>,
    /// Temporary normalized types pinned for the lifetime of `visited` so
    /// interned addresses cannot be recycled mid-traversal.
    kept_temps: Vec<Ty>,
    /// The results of the description.
    results: HashSet<EcoString>,
    /// The functions to describe.
    functions: Vec<Interned<SigTy>>,
}

impl TypeDescriber {
    /// Describes the given type.
    fn describe_root(&mut self, ty: &Ty) -> Option<EcoString> {
        let _ = TypeDescriber::describe_iter;
        // recursive structure
        if let Some(t) = self.described.get(&hash128(ty)) {
            return Some(t.clone());
        }

        let saved_visited = std::mem::take(&mut self.visited);
        let res = self.describe(ty);
        self.visited = saved_visited;
        if !res.is_empty() {
            return Some(res);
        }
        self.described.insert(hash128(ty), "$self".into());

        let mut results = std::mem::take(&mut self.results)
            .into_iter()
            .collect::<Vec<_>>();
        let functions = std::mem::take(&mut self.functions);
        if !functions.is_empty() {
            // todo: union signature
            // only first function is described
            let func = functions[0].clone();

            let mut res = EcoString::new();
            res.push('(');
            let mut not_first = false;
            for ty in func.positional_params() {
                if not_first {
                    res.push_str(", ");
                } else {
                    not_first = true;
                }
                res.push_str(self.describe_root(ty).as_deref().unwrap_or("any"));
            }
            for (name, ty) in func.named_params() {
                if not_first {
                    res.push_str(", ");
                } else {
                    not_first = true;
                }
                res.push_str(name);
                res.push_str(": ");
                res.push_str(self.describe_root(ty).as_deref().unwrap_or("any"));
            }
            if let Some(spread_right) = func.rest_param() {
                if not_first {
                    res.push_str(", ");
                }
                res.push_str("..: ");
                res.push_str(self.describe_root(spread_right).as_deref().unwrap_or("any"));
            }
            res.push_str(") => ");
            res.push_str(
                func.body
                    .as_ref()
                    .and_then(|ret| self.describe_root(ret))
                    .as_deref()
                    .unwrap_or("any"),
            );

            results.push(res);
        }

        if results.is_empty() {
            self.described.insert(hash128(ty), "any".into());
            return None;
        }

        results.sort();
        results.dedup();
        let res: EcoString = results.join(" | ").into();
        self.described.insert(hash128(ty), res.clone());
        Some(res)
    }

    /// Describes the given types.
    fn describe_iter(&mut self, ty: &[Ty]) {
        for ty in ty.iter() {
            let desc = self.describe(ty);
            if !desc.is_empty() {
                self.results.insert(desc);
            }
        }
    }

    /// Marks an interned `Ty` node as visited (keyed by variant discriminant +
    /// pointer address so `Union` and `Inter` sharing an interned `Vec<Ty>` stay
    /// distinct).
    fn visit_node(&mut self, ty: &Ty) -> bool {
        const MAX_DESCRIBE_NODES: usize = 2048;
        if self.visited.len() >= MAX_DESCRIBE_NODES {
            return false;
        }
        let Some(key) = ty.interned_id() else {
            return true;
        };
        self.visited.insert(key)
    }

    fn describe(&mut self, ty: &Ty) -> EcoString {
        match ty {
            Ty::Var(..) => {}
            Ty::Union(types) => {
                if self.visit_node(ty) {
                    self.describe_iter(types);
                }
            }
            Ty::Inter(items) => {
                if !self.visit_node(ty) {
                    return EcoString::new();
                }
                let norm = super::dnf::normalize_boolean(ty);
                if norm != *ty {
                    self.kept_temps.push(norm.clone());
                    return self.describe(&norm);
                }
                let concrete: Vec<Ty> = items
                    .iter()
                    .filter(|t| !matches!(t, Ty::Var(_) | Ty::Neg(_) | Ty::Any))
                    .cloned()
                    .collect();
                if !concrete.is_empty() {
                    self.describe_iter(&concrete);
                    return EcoString::new();
                }
                return "any".into();
            }
            Ty::Neg(_) => {
                let norm = super::dnf::normalize_boolean(ty);
                if norm != *ty {
                    self.kept_temps.push(norm.clone());
                    return self.describe(&norm);
                }
                return "any".into();
            }
            Ty::Let(bounds) => {
                if self.visit_node(ty) {
                    self.describe_iter(&bounds.lbs);
                    self.describe_iter(&bounds.ubs);
                }
            }
            Ty::Func(func) => {
                self.functions.push(func.clone());
            }
            Ty::Dict(..) | Ty::WithRecord(..) => {
                return "dictionary".into();
            }
            Ty::Tuple(..) => {
                return "array".into();
            }
            Ty::Array(..) => {
                return "array".into();
            }
            // todo: sig with
            Ty::With(w) => {
                return self.describe(&w.sig);
            }
            Ty::Builtin(BuiltinTy::Content(Some(elem))) => {
                return elem.name().into();
            }
            Ty::Builtin(BuiltinTy::Content(None) | BuiltinTy::Space) => {
                return "content".into();
            }
            // Doesn't provide any information, hence we doesn't describe it intermediately here.
            Ty::Any
            | Ty::Builtin(
                BuiltinTy::Clause | BuiltinTy::Undef | BuiltinTy::Never | BuiltinTy::Infer,
            ) => {}
            Ty::Builtin(BuiltinTy::FlowNone | BuiltinTy::None) => {
                return "none".into();
            }
            Ty::Builtin(BuiltinTy::Auto) => {
                return "auto".into();
            }
            Ty::Boolean(..) if self.repr => {
                return "bool".into();
            }
            Ty::Boolean(None) => {
                return "bool".into();
            }
            Ty::Boolean(Some(b)) => {
                return eco_format!("{b}");
            }
            Ty::Builtin(b) => {
                return b.describe();
            }
            Ty::Value(v) if matches!(v.val, Value::Module(..)) => {
                let Value::Module(m) = &v.val else {
                    return "module".into();
                };

                return match (m.name(), m.file_id()) {
                    (Some(name), ..) => eco_format!("module({name:?})"),
                    (None, file_id) => {
                        eco_format!("module({:?})", WorkspaceResolver::display(file_id))
                    }
                };
            }
            Ty::Value(v) if !is_plain_value(&v.val) => return self.describe(&term_value(&v.val)),
            Ty::Value(v) if self.value => return truncated_repr_::<181>(&v.val),
            Ty::Value(v) if self.repr => return v.val.ty().short_name().into(),
            Ty::Value(v) => return v.val.repr(),
            Ty::Param(..) => {
                return "param".into();
            }
            Ty::Args(..) => {
                return "arguments".into();
            }
            Ty::Pattern(..) => {
                return "pattern".into();
            }
            Ty::If(if_ty) => {
                if !self.visit_node(ty) {
                    return EcoString::new();
                }
                let t = self.describe(&if_ty.then);
                if !t.is_empty() {
                    self.results.insert(t);
                }
                let e = self.describe(&if_ty.else_);
                if !e.is_empty() {
                    self.results.insert(e);
                }
            }
            Ty::Binary(bin) => {
                use typst::syntax::ast::BinOp;
                match bin.op {
                    BinOp::Eq
                    | BinOp::Neq
                    | BinOp::Lt
                    | BinOp::Gt
                    | BinOp::Leq
                    | BinOp::Geq
                    | BinOp::And
                    | BinOp::Or
                    | BinOp::In
                    | BinOp::NotIn => return "bool".into(),
                    BinOp::Assign
                    | BinOp::AddAssign
                    | BinOp::SubAssign
                    | BinOp::MulAssign
                    | BinOp::DivAssign => return "none".into(),
                    _ => return "any".into(),
                }
            }
            Ty::Unary(un) => {
                use crate::syntax::UnaryOp;
                match un.op {
                    UnaryOp::Not => return "bool".into(),
                    UnaryOp::TypeOf => return "type".into(),
                    UnaryOp::Context => return "content".into(),
                    _ => return "any".into(),
                }
            }
            Ty::Select(..) => return "any".into(),
        }

        EcoString::new()
    }
}
