//! MLstruct Disjoint-Tag Boolean Algebra & Disjunctive Normal Form (DNF).
//!
//! Typst's runtime value types (`none`, `auto`, `bool`, `int`, `float`, `str`,
//! `array`, `dictionary`, `content`, `function`, `length`, `color`, ...) are
//! mutually disjoint nominal tags. This matches MLstruct's disjoint `ClassTag`
//! assumption, allowing first-class unions (`|`), intersections (`&`), and
//! negations (`~`) to simplify in O(1) per conjunct pair:
//!
//! - `(dict | none) & ~none` -> `dict`
//! - `(array | dict | str) & ~array & ~dict` -> `str`
//! - `int & str` -> `never` (`Bot`)
//! - `("left" | "center") & ("center" | "right")` -> `"center"`
//! - `"left" | str` -> `str` (pure algebraic absorption; hints live in `ValueHints`)

use typst::foundations::{
    Array, AutoValue, Bytes, Content, Decimal, Dict, Element, Func, Label, Module, NoneValue, Str,
    Type, Value,
};
use typst::layout::{Alignment, Angle, Dir, Fr, Length, Ratio, Rel};
use typst::visualize::{Color, Gradient, Tiling};

use super::{BuiltinTy, InsTy, Interned, RecordExtTy, RecordTy, SigTy, Ty, TypeVar};

/// Hard cap on the number of disjunctive clauses in a single [`Dnf`] to prevent
/// exponential blowup on pathological Typst packages.
pub const MAX_DNF_CLAUSES: usize = 16;

/// Mutually disjoint Typst runtime type tags (MLstruct `ClassTag` equivalent).
#[allow(missing_docs)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TypstTag {
    None,
    Auto,
    Bool,
    Int,
    Float,
    Decimal,
    Str,
    Bytes,
    Length,
    Angle,
    Ratio,
    Fraction,
    Relative,
    Color,
    Gradient,
    Tiling,
    Alignment,
    Direction,
    Label,
    Type,
    Module,
    Args,
    Pattern,
    Array,
    Dict,
    Func,
    Content,
    Other(Type),
}

impl TypstTag {
    /// Maps a Typst runtime [`Type`] to its disjoint [`TypstTag`].
    pub fn from_typst_type(ty: Type) -> Self {
        if ty == Type::of::<NoneValue>() {
            Self::None
        } else if ty == Type::of::<AutoValue>() {
            Self::Auto
        } else if ty == Type::of::<bool>() {
            Self::Bool
        } else if ty == Type::of::<i64>() {
            Self::Int
        } else if ty == Type::of::<f64>() {
            Self::Float
        } else if ty == Type::of::<Decimal>() {
            Self::Decimal
        } else if ty == Type::of::<Str>() {
            Self::Str
        } else if ty == Type::of::<Bytes>() {
            Self::Bytes
        } else if ty == Type::of::<Length>() {
            Self::Length
        } else if ty == Type::of::<Angle>() {
            Self::Angle
        } else if ty == Type::of::<Ratio>() {
            Self::Ratio
        } else if ty == Type::of::<Fr>() {
            Self::Fraction
        } else if ty == Type::of::<Rel>() {
            Self::Relative
        } else if ty == Type::of::<Color>() {
            Self::Color
        } else if ty == Type::of::<Gradient>() {
            Self::Gradient
        } else if ty == Type::of::<Tiling>() {
            Self::Tiling
        } else if ty == Type::of::<Alignment>() {
            Self::Alignment
        } else if ty == Type::of::<Dir>() {
            Self::Direction
        } else if ty == Type::of::<Label>() {
            Self::Label
        } else if ty == Type::of::<Type>() {
            Self::Type
        } else if ty == Type::of::<Module>() {
            Self::Module
        } else if ty == Type::of::<typst::foundations::Args>() {
            Self::Args
        } else if ty == Type::of::<Array>() {
            Self::Array
        } else if ty == Type::of::<Dict>() {
            Self::Dict
        } else if ty == Type::of::<Func>() {
            Self::Func
        } else if ty == Type::of::<Content>() {
            Self::Content
        } else {
            Self::Other(ty)
        }
    }

    /// Maps a runtime [`Value`] to its disjoint [`TypstTag`].
    pub fn from_value(val: &Value) -> Self {
        Self::from_typst_type(val.ty())
    }

    /// Maps a [`BuiltinTy`] to its disjoint [`TypstTag`], if it corresponds to
    /// a single runtime tag (compound shorthands like `Stroke` or `Margin`
    /// return `None` because they accept multiple runtime tags).
    pub fn from_builtin(builtin: &BuiltinTy) -> Option<Self> {
        match builtin {
            BuiltinTy::None | BuiltinTy::FlowNone => Some(Self::None),
            BuiltinTy::Auto => Some(Self::Auto),
            BuiltinTy::Float => Some(Self::Float),
            BuiltinTy::Length => Some(Self::Length),
            BuiltinTy::Color => Some(Self::Color),
            BuiltinTy::Dir => Some(Self::Direction),
            BuiltinTy::Label | BuiltinTy::CiteLabel | BuiltinTy::RefLabel => Some(Self::Label),
            BuiltinTy::Args => Some(Self::Args),
            BuiltinTy::Content(..) | BuiltinTy::Space => Some(Self::Content),
            BuiltinTy::Module(..) => Some(Self::Module),
            BuiltinTy::Element(..) => Some(Self::Func),
            BuiltinTy::Type(ty) => Some(Self::from_typst_type(*ty)),
            BuiltinTy::TypeType(_) => Some(Self::Type),
            // Compound shorthands (accept multiple runtime tags) or meta-types:
            BuiltinTy::Stroke
            | BuiltinTy::Margin
            | BuiltinTy::Inset
            | BuiltinTy::Outset
            | BuiltinTy::Radius
            | BuiltinTy::TextSize
            | BuiltinTy::TextFont
            | BuiltinTy::TextFeature
            | BuiltinTy::TextLang
            | BuiltinTy::TextRegion
            | BuiltinTy::Path(..)
            | BuiltinTy::Tag(..)
            | BuiltinTy::Clause
            | BuiltinTy::Undef
            | BuiltinTy::Break
            | BuiltinTy::Continue
            | BuiltinTy::Never
            | BuiltinTy::Infer => None,
        }
    }

    /// Converts this tag back to its canonical [`Ty`].
    pub fn to_ty(self) -> Ty {
        match self {
            Self::None => Ty::Builtin(BuiltinTy::None),
            Self::Auto => Ty::Builtin(BuiltinTy::Auto),
            Self::Bool => Ty::Boolean(None),
            Self::Int => Ty::Builtin(BuiltinTy::Type(Type::of::<i64>())),
            Self::Float => Ty::Builtin(BuiltinTy::Type(Type::of::<f64>())),
            Self::Decimal => Ty::Builtin(BuiltinTy::Type(Type::of::<Decimal>())),
            Self::Str => Ty::Builtin(BuiltinTy::Type(Type::of::<Str>())),
            Self::Bytes => Ty::Builtin(BuiltinTy::Type(Type::of::<Bytes>())),
            Self::Length => Ty::Builtin(BuiltinTy::Type(Type::of::<Length>())),
            Self::Angle => Ty::Builtin(BuiltinTy::Type(Type::of::<Angle>())),
            Self::Ratio => Ty::Builtin(BuiltinTy::Type(Type::of::<Ratio>())),
            Self::Fraction => Ty::Builtin(BuiltinTy::Type(Type::of::<Fr>())),
            Self::Relative => Ty::Builtin(BuiltinTy::Type(Type::of::<Rel>())),
            Self::Color => Ty::Builtin(BuiltinTy::Type(Type::of::<Color>())),
            Self::Gradient => Ty::Builtin(BuiltinTy::Type(Type::of::<Gradient>())),
            Self::Tiling => Ty::Builtin(BuiltinTy::Type(Type::of::<Tiling>())),
            Self::Alignment => Ty::Builtin(BuiltinTy::Type(Type::of::<Alignment>())),
            Self::Direction => Ty::Builtin(BuiltinTy::Type(Type::of::<Dir>())),
            Self::Label => Ty::Builtin(BuiltinTy::Type(Type::of::<Label>())),
            Self::Type => Ty::Builtin(BuiltinTy::Type(Type::of::<Type>())),
            Self::Module => Ty::Builtin(BuiltinTy::Type(Type::of::<Module>())),
            Self::Args => Ty::Builtin(BuiltinTy::Args),
            Self::Pattern => Ty::Builtin(BuiltinTy::Type(Type::of::<typst::foundations::Args>())),
            Self::Array => Ty::Builtin(BuiltinTy::Type(Type::of::<Array>())),
            Self::Dict => Ty::Builtin(BuiltinTy::Type(Type::of::<Dict>())),
            Self::Func => Ty::Builtin(BuiltinTy::Type(Type::of::<Func>())),
            Self::Content => Ty::Builtin(BuiltinTy::Content(None)),
            Self::Other(ty) => Ty::Builtin(BuiltinTy::Type(ty)),
        }
    }
}

/// A single conjunction of atomic constraints in a [`Dnf`].
///
/// Represents `pos_tag & ~neg_tags & pos_lit & ~neg_lits & record & tuple &
/// array_elem & funcs & pos_vars & ~neg_vars & extra`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Conjunct {
    /// Positive disjoint tag (at most one, since distinct tags intersect to `Bot`).
    pub pos_tag: Option<TypstTag>,
    /// Excluded disjoint tags (`~none`, `~array`, ...).
    pub neg_tags: Vec<TypstTag>,
    /// Narrowed literal singleton (implies `pos_tag == Some(tag(lit))`).
    pub pos_lit: Option<Interned<InsTy>>,
    /// Excluded literal singletons (`~"foo"`, `~true`, ...).
    pub neg_lits: Vec<Interned<InsTy>>,
    /// Refined content element (`Content(Some(elem))`).
    pub content_elem: Option<Element>,
    /// Intersected record fields (implies `pos_tag == Some(TypstTag::Dict)`).
    pub record: Option<Interned<RecordTy>>,
    /// Tuple structure (implies `pos_tag == Some(TypstTag::Array)`).
    pub tuple: Option<Interned<Vec<Ty>>>,
    /// Array element constraint (implies `pos_tag == Some(TypstTag::Array)`).
    pub array_elem: Option<Ty>,
    /// Intersected/overloaded function signatures (implies `pos_tag == Some(TypstTag::Func)`).
    pub funcs: Vec<Interned<SigTy>>,
    /// Positive type variable constraints.
    pub pos_vars: Vec<Interned<TypeVar>>,
    /// Negated type variable constraints.
    pub neg_vars: Vec<Interned<TypeVar>>,
    /// Residual atomic types (e.g., `WithRecord`, `Select`, `Binary`, `With`, compound builtins).
    pub extra: Vec<Ty>,
}

impl Conjunct {
    /// Top conjunct (unconstrained `any`).
    pub fn top() -> Self {
        Self::default()
    }

    /// Returns true if this conjunct is completely unconstrained (`Top`).
    pub fn is_top(&self) -> bool {
        self.pos_tag.is_none()
            && self.neg_tags.is_empty()
            && self.pos_lit.is_none()
            && self.neg_lits.is_empty()
            && self.content_elem.is_none()
            && self.record.is_none()
            && self.tuple.is_none()
            && self.array_elem.is_none()
            && self.funcs.is_empty()
            && self.pos_vars.is_empty()
            && self.neg_vars.is_empty()
            && self.extra.is_empty()
    }

    /// Creates a conjunct for a single positive [`TypstTag`].
    pub fn tag(tag: TypstTag) -> Self {
        Self {
            pos_tag: Some(tag),
            ..Self::default()
        }
    }

    /// Creates a conjunct for a negated [`TypstTag`] (`~tag`).
    pub fn neg_tag(tag: TypstTag) -> Self {
        Self {
            neg_tags: vec![tag],
            ..Self::default()
        }
    }

    /// Creates a conjunct for a positive literal singleton.
    pub fn literal(ins: Interned<InsTy>) -> Self {
        Self {
            pos_tag: Some(TypstTag::from_value(&ins.val)),
            pos_lit: Some(ins),
            ..Self::default()
        }
    }

    /// Creates a conjunct for a positive type variable.
    pub fn var(v: Interned<TypeVar>) -> Self {
        Self {
            pos_vars: vec![v],
            ..Self::default()
        }
    }

    /// Intersects `self` with `other`. Returns `None` if unsatisfiable (`Bot`).
    pub fn intersect(&self, other: &Self) -> Option<Self> {
        let mut out = self.clone();

        // 1. Disjoint positive tags
        match (out.pos_tag, other.pos_tag) {
            (Some(a), Some(b)) if a != b => return None,
            (None, Some(b)) => out.pos_tag = Some(b),
            _ => {}
        }

        // 2. Merge negated tags
        for &nt in &other.neg_tags {
            if !out.neg_tags.contains(&nt) {
                out.neg_tags.push(nt);
            }
        }
        // Check pos_tag vs neg_tags; if pos_tag is set, all distinct neg_tags are redundant!
        if let Some(pt) = out.pos_tag {
            if out.neg_tags.contains(&pt) {
                return None;
            }
            out.neg_tags.clear();
        } else {
            out.neg_tags.sort();
            out.neg_tags.dedup();
        }

        // 3. Positive literal singletons
        match (&out.pos_lit, &other.pos_lit) {
            (Some(a), Some(b)) if a.val != b.val => return None,
            (None, Some(b)) => out.pos_lit = Some(b.clone()),
            _ => {}
        }

        // 4. Negated literal singletons
        for nl in &other.neg_lits {
            if !out.neg_lits.iter().any(|x| x.val == nl.val) {
                out.neg_lits.push(nl.clone());
            }
        }
        if let Some(pl) = &out.pos_lit {
            if out.neg_lits.iter().any(|nl| nl.val == pl.val) {
                return None;
            }
            out.neg_lits.clear();
        } else if let Some(pt) = out.pos_tag {
            // Drop negated literals of other tags (already excluded by pos_tag).
            out.neg_lits
                .retain(|nl| TypstTag::from_value(&nl.val) == pt);
            // Special boolean exhaustion: `bool & ~true == false`, `bool & ~false == true`
            if pt == TypstTag::Bool {
                let has_not_true = out.neg_lits.iter().any(|nl| nl.val == Value::Bool(true));
                let has_not_false = out.neg_lits.iter().any(|nl| nl.val == Value::Bool(false));
                if has_not_true && has_not_false {
                    return None;
                }
                if has_not_true {
                    out.pos_lit = Some(InsTy::new(Value::Bool(false)));
                    out.neg_lits.clear();
                } else if has_not_false {
                    out.pos_lit = Some(InsTy::new(Value::Bool(true)));
                    out.neg_lits.clear();
                }
            }
        }

        // 5. Content element refinement
        match (out.content_elem, other.content_elem) {
            (Some(a), Some(b)) if a != b => return None,
            (None, Some(b)) => out.content_elem = Some(b),
            _ => {}
        }

        // 6. Records (field-wise intersection)
        match (&out.record, &other.record) {
            (Some(a), Some(b)) => out.record = Some(a.merge_inter(b)),
            (None, Some(b)) => out.record = Some(b.clone()),
            _ => {}
        }

        // 7. Tuples & array element
        match (&out.tuple, &other.tuple) {
            (Some(a), Some(b)) => {
                if a != b {
                    // Keep tighter structural info if same length; otherwise keep first.
                    if a.len() == b.len() {
                        let merged: Vec<Ty> = a
                            .iter()
                            .zip(b.iter())
                            .map(|(x, y)| Ty::from_inter([x.clone(), y.clone()].into_iter()))
                            .collect();
                        out.tuple = Some(merged.into());
                    }
                }
            }
            (None, Some(b)) => out.tuple = Some(b.clone()),
            _ => {}
        }
        match (&out.array_elem, &other.array_elem) {
            (Some(a), Some(b)) if a != b => {
                out.array_elem = Some(Ty::from_inter([a.clone(), b.clone()].into_iter()));
            }
            (None, Some(b)) => out.array_elem = Some(b.clone()),
            _ => {}
        }

        // 8. Functions (overloaded intersection)
        for f in &other.funcs {
            if !out.funcs.contains(f) {
                out.funcs.push(f.clone());
            }
        }

        // 9. Type variables: `v & ~v == Bot`
        for v in &other.pos_vars {
            if !out.pos_vars.contains(v) {
                out.pos_vars.push(v.clone());
            }
        }
        for v in &other.neg_vars {
            if !out.neg_vars.contains(v) {
                out.neg_vars.push(v.clone());
            }
        }
        if out.pos_vars.iter().any(|pv| out.neg_vars.contains(pv)) {
            return None;
        }

        // 10. Residual extras
        for e in &other.extra {
            if !out.extra.contains(e) {
                out.extra.push(e.clone());
            }
        }

        Some(out)
    }

    /// Returns true if `self` is provably a subtype of (subsumed by) `other`
    /// in pure algebraic DNF (used for union absorption like `"left" | str = str`).
    pub fn subsumed_by(&self, other: &Self) -> bool {
        if other.is_top() {
            return true;
        }
        if self == other {
            return true;
        }
        // Only simplify pure tag/literal/content/record-free cases without extra vars
        // so we never unsoundly drop structural or variable constraints.
        if !other.pos_vars.is_empty()
            || !other.neg_vars.is_empty()
            || !other.extra.is_empty()
            || !other.funcs.is_empty()
            || other.record.is_some()
            || other.tuple.is_some()
            || other.array_elem.is_some()
        {
            return false;
        }

        // Check tag subsumption
        if let Some(ot) = other.pos_tag {
            if self.pos_tag != Some(ot) {
                return false;
            }
            if let Some(ol) = &other.pos_lit {
                if self.pos_lit.as_ref().map(|x| &x.val) != Some(&ol.val) {
                    return false;
                }
            }
            if let Some(oe) = other.content_elem {
                if self.content_elem != Some(oe) {
                    return false;
                }
            }
            for onl in &other.neg_lits {
                let excluded_in_self = self.pos_lit.as_ref().is_some_and(|pl| pl.val != onl.val)
                    || self.neg_lits.iter().any(|nl| nl.val == onl.val);
                if !excluded_in_self {
                    return false;
                }
            }
            return true;
        }

        // `other` has only `neg_tags` / `neg_lits`
        if !other.neg_tags.is_empty() {
            for ont in &other.neg_tags {
                let excluded =
                    self.pos_tag.is_some_and(|pt| pt != *ont) || self.neg_tags.contains(ont);
                if !excluded {
                    return false;
                }
            }
            return other.neg_lits.is_empty();
        }

        false
    }

    /// Converts this conjunct back into a clean [`Ty`].
    pub fn to_ty(&self) -> Ty {
        if self.is_top() {
            return Ty::Any;
        }
        let mut parts: Vec<Ty> = Vec::new();

        if let Some(lit) = &self.pos_lit {
            if let Value::Bool(b) = lit.val {
                parts.push(Ty::Boolean(Some(b)));
            } else {
                parts.push(Ty::Value(lit.clone()));
            }
        } else if let Some(elem) = self.content_elem {
            parts.push(Ty::Builtin(BuiltinTy::Content(Some(elem))));
        } else if let Some(rec) = &self.record {
            parts.push(Ty::Dict(rec.clone()));
        } else if let Some(tup) = &self.tuple {
            parts.push(Ty::Tuple(tup.clone()));
        } else if let Some(arr) = &self.array_elem {
            parts.push(Ty::Array(arr.clone().into()));
        } else if !self.funcs.is_empty() {
            for f in &self.funcs {
                parts.push(Ty::Func(f.clone()));
            }
        } else if let Some(tag) = self.pos_tag {
            parts.push(tag.to_ty());
        }

        // If a record/tuple/array/func also had an additional structural piece
        if self.pos_lit.is_none() {
            if self.record.is_some() && !self.funcs.is_empty() {
                for f in &self.funcs {
                    parts.push(Ty::Func(f.clone()));
                }
            }
            if self.tuple.is_some()
                && let Some(arr) = &self.array_elem
            {
                parts.push(Ty::Array(arr.clone().into()));
            }
        }

        for &nt in &self.neg_tags {
            parts.push(Ty::Neg(nt.to_ty().into()));
        }
        for nl in &self.neg_lits {
            let lit_ty = match nl.val {
                Value::Bool(b) => Ty::Boolean(Some(b)),
                _ => Ty::Value(nl.clone()),
            };
            parts.push(Ty::Neg(lit_ty.into()));
        }
        for v in &self.pos_vars {
            parts.push(Ty::Var(v.clone()));
        }
        for v in &self.neg_vars {
            parts.push(Ty::Neg(Ty::Var(v.clone()).into()));
        }
        parts.extend(self.extra.iter().cloned());

        Ty::from_inter(parts.into_iter())
    }
}

/// Disjunctive Normal Form (`C_1 | C_2 | ... | C_n`).
/// An empty `clauses` vector represents `Bot` (`never`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Dnf {
    /// Disjunctive clauses (empty means `Bot` / `never`).
    pub clauses: Vec<Conjunct>,
}

impl Dnf {
    /// Bottom (`never`): empty disjunction.
    pub fn bot() -> Self {
        Self { clauses: vec![] }
    }

    /// Top (`any`): single unconstrained conjunct.
    pub fn top() -> Self {
        Self {
            clauses: vec![Conjunct::top()],
        }
    }

    /// Single conjunct DNF.
    pub fn single(c: Conjunct) -> Self {
        Self { clauses: vec![c] }
    }

    /// Returns true if this DNF is `Bot` (`never`).
    pub fn is_bot(&self) -> bool {
        self.clauses.is_empty()
    }

    /// Returns true if this DNF is `Top` (`any`).
    pub fn is_top(&self) -> bool {
        self.clauses.len() == 1 && self.clauses[0].is_top()
    }

    /// Inserts a conjunct into `self`, applying subsumption/absorption and the
    /// `MAX_DNF_CLAUSES` cap.
    pub fn push_clause(&mut self, clause: Conjunct) {
        if self.is_top() {
            return;
        }
        if clause.is_top() {
            self.clauses.clear();
            self.clauses.push(clause);
            return;
        }
        // If any existing clause already subsumes `clause`, skip it.
        if self.clauses.iter().any(|c| clause.subsumed_by(c)) {
            return;
        }
        // Remove existing clauses subsumed by the new `clause`.
        self.clauses.retain(|c| !c.subsumed_by(&clause));
        if self.clauses.len() >= MAX_DNF_CLAUSES {
            // Budget cap: soundly widen to `Top` rather than exploding.
            self.clauses.clear();
            self.clauses.push(Conjunct::top());
            return;
        }
        self.clauses.push(clause);
    }

    /// Disjunction (`a | b`).
    pub fn union(mut a: Self, b: Self) -> Self {
        for c in b.clauses {
            a.push_clause(c);
        }
        a
    }

    /// Conjunction (`a & b`) via distribution + disjoint-tag contradiction pruning.
    pub fn intersect(a: &Self, b: &Self) -> Self {
        if a.is_bot() || b.is_bot() {
            return Self::bot();
        }
        if a.is_top() {
            return b.clone();
        }
        if b.is_top() {
            return a.clone();
        }
        let mut out = Self::bot();
        for ca in &a.clauses {
            for cb in &b.clauses {
                if let Some(merged) = ca.intersect(cb) {
                    out.push_clause(merged);
                    if out.is_top() {
                        return out;
                    }
                }
            }
        }
        out
    }

    /// Boolean negation (`~self`) via De Morgan's laws.
    pub fn negate(a: &Self) -> Self {
        if a.is_bot() {
            return Self::top();
        }
        if a.is_top() {
            return Self::bot();
        }
        // ~(C_1 | ... | C_n) = (~C_1) & ... & (~C_n)
        let mut acc = Self::top();
        for c in &a.clauses {
            let neg_c = negate_conjunct(c);
            acc = Self::intersect(&acc, &neg_c);
            if acc.is_bot() {
                return acc;
            }
        }
        acc
    }

    /// Converts an arbitrary [`Ty`] into normalized [`Dnf`].
    pub fn from_ty(ty: &Ty) -> Self {
        Self::from_ty_depth(ty, 0)
    }

    fn from_ty_depth(ty: &Ty, depth: usize) -> Self {
        if depth > 24 {
            return Self::top();
        }
        match ty {
            Ty::Any => Self::top(),
            Ty::Builtin(BuiltinTy::Never) => Self::bot(),
            Ty::Builtin(BuiltinTy::Undef | BuiltinTy::Clause | BuiltinTy::Infer) => Self::top(),
            Ty::Boolean(None) => Self::single(Conjunct::tag(TypstTag::Bool)),
            Ty::Boolean(Some(b)) => Self::single(Conjunct::literal(InsTy::new(Value::Bool(*b)))),
            Ty::Value(v) => match &v.val {
                Value::None => Self::single(Conjunct::tag(TypstTag::None)),
                Value::Auto => Self::single(Conjunct::tag(TypstTag::Auto)),
                Value::Bool(b) => Self::single(Conjunct::literal(InsTy::new(Value::Bool(*b)))),
                _ => Self::single(Conjunct::literal(v.clone())),
            },
            Ty::Builtin(BuiltinTy::Content(Some(elem))) => Self::single(Conjunct {
                pos_tag: Some(TypstTag::Content),
                content_elem: Some(*elem),
                ..Conjunct::default()
            }),
            Ty::Builtin(b) => {
                if let Some(tag) = TypstTag::from_builtin(b) {
                    Self::single(Conjunct::tag(tag))
                } else {
                    Self::single(Conjunct {
                        extra: vec![ty.clone()],
                        ..Conjunct::default()
                    })
                }
            }
            Ty::Dict(rec) => Self::single(Conjunct {
                pos_tag: Some(TypstTag::Dict),
                record: Some(rec.clone()),
                ..Conjunct::default()
            }),
            Ty::WithRecord(ext) => resolve_with_record(ext, depth + 1),
            Ty::Tuple(tup) => Self::single(Conjunct {
                pos_tag: Some(TypstTag::Array),
                tuple: Some(tup.clone()),
                ..Conjunct::default()
            }),
            Ty::Array(elem) => Self::single(Conjunct {
                pos_tag: Some(TypstTag::Array),
                array_elem: Some(elem.as_ref().clone()),
                ..Conjunct::default()
            }),
            Ty::Func(sig) => Self::single(Conjunct {
                pos_tag: Some(TypstTag::Func),
                funcs: vec![sig.clone()],
                ..Conjunct::default()
            }),
            Ty::Var(v) => Self::single(Conjunct::var(v.clone())),
            Ty::Union(types) => {
                let mut acc = Self::bot();
                for t in types.iter() {
                    acc = Self::union(acc, Self::from_ty_depth(t, depth + 1));
                }
                acc
            }
            Ty::Inter(types) => {
                let mut acc = Self::top();
                for t in types.iter() {
                    let sub = Self::from_ty_depth(t, depth + 1);
                    acc = Self::intersect(&acc, &sub);
                    if acc.is_bot() {
                        break;
                    }
                }
                acc
            }
            Ty::Neg(inner) => Self::negate(&Self::from_ty_depth(inner, depth + 1)),
            Ty::If(if_ty) => match if_ty.cond.as_ref() {
                Ty::Boolean(Some(true)) => Self::from_ty_depth(&if_ty.then, depth + 1),
                Ty::Boolean(Some(false)) => Self::from_ty_depth(&if_ty.else_, depth + 1),
                _ => {
                    let t = Self::from_ty_depth(&if_ty.then, depth + 1);
                    let e = Self::from_ty_depth(&if_ty.else_, depth + 1);
                    Self::union(t, e)
                }
            },
            Ty::Let(bounds) => {
                // Positive lower-bound view when converting frozen bounds to DNF
                if !bounds.lbs.is_empty() {
                    let mut acc = Self::bot();
                    for lb in &bounds.lbs {
                        acc = Self::union(acc, Self::from_ty_depth(lb, depth + 1));
                    }
                    acc
                } else if !bounds.ubs.is_empty() {
                    let mut acc = Self::top();
                    for ub in &bounds.ubs {
                        let sub = Self::from_ty_depth(ub, depth + 1);
                        acc = Self::intersect(&acc, &sub);
                    }
                    acc
                } else {
                    Self::top()
                }
            }
            Ty::With(_)
            | Ty::Args(_)
            | Ty::Pattern(_)
            | Ty::Param(_)
            | Ty::Select(_)
            | Ty::Unary(_)
            | Ty::Binary(_) => Self::single(Conjunct {
                extra: vec![ty.clone()],
                ..Conjunct::default()
            }),
        }
    }

    /// Converts this normalized [`Dnf`] back into a canonical [`Ty`].
    pub fn to_ty(&self) -> Ty {
        if self.is_bot() {
            return Ty::Builtin(BuiltinTy::Never);
        }
        if self.is_top() {
            return Ty::Any;
        }
        Ty::from_types(self.clauses.iter().map(Conjunct::to_ty))
    }
}

/// Resolves `WithRecord { base, fields }` in DNF by applying field overrides
/// to every record conjunct of `base`.
fn resolve_with_record(ext: &RecordExtTy, depth: usize) -> Dnf {
    let base = Dnf::from_ty_depth(&ext.base, depth);
    if base.is_top() || base.is_bot() {
        return Dnf::single(Conjunct {
            pos_tag: Some(TypstTag::Dict),
            record: Some(ext.fields.clone()),
            ..Conjunct::default()
        });
    }
    let mut out = Dnf::bot();
    for c in base.clauses {
        if let Some(rec) = c.record {
            let merged = rec.merge_override(&ext.fields);
            out.push_clause(Conjunct {
                pos_tag: Some(TypstTag::Dict),
                record: Some(merged),
                pos_vars: c.pos_vars,
                ..Conjunct::default()
            });
        } else if c.pos_tag.is_none() || c.pos_tag == Some(TypstTag::Dict) {
            out.push_clause(Conjunct {
                pos_tag: Some(TypstTag::Dict),
                record: Some(ext.fields.clone()),
                extra: vec![Ty::WithRecord(ext.clone().into())],
                ..Conjunct::default()
            });
        }
    }
    if out.is_bot() {
        Dnf::single(Conjunct {
            pos_tag: Some(TypstTag::Dict),
            record: Some(ext.fields.clone()),
            ..Conjunct::default()
        })
    } else {
        out
    }
}

/// Negates a single conjunct via De Morgan's law:
/// `~(A_1 & ... & A_k) = ~A_1 | ... | ~A_k`.
fn negate_conjunct(c: &Conjunct) -> Dnf {
    if c.is_top() {
        return Dnf::bot();
    }
    let mut out = Dnf::bot();
    if let Some(lit) = &c.pos_lit {
        // ~lit = ~tag(lit) | (tag(lit) & ~lit)
        let tag = TypstTag::from_value(&lit.val);
        out.push_clause(Conjunct::neg_tag(tag));
        let mut same_tag_diff = Conjunct::tag(tag);
        same_tag_diff.neg_lits.push(lit.clone());
        // Simplify bool negation immediately: `bool & ~true = false`
        if let Some(simplified) = same_tag_diff.intersect(&Conjunct::tag(tag)) {
            out.push_clause(simplified);
        }
    } else if let Some(tag) = c.pos_tag {
        out.push_clause(Conjunct::neg_tag(tag));
    }
    for &nt in &c.neg_tags {
        out.push_clause(Conjunct::tag(nt));
    }
    for nl in &c.neg_lits {
        out.push_clause(Conjunct::literal(nl.clone()));
    }
    for pv in &c.pos_vars {
        out.push_clause(Conjunct {
            neg_vars: vec![pv.clone()],
            ..Conjunct::default()
        });
    }
    for nv in &c.neg_vars {
        out.push_clause(Conjunct::var(nv.clone()));
    }
    // If conjunct only had opaque extras/structural constraints we can't precisely
    // negate, soundly approximate negation as `Top` (never falsely empty).
    if out.is_bot() {
        return Dnf::top();
    }
    out
}

/// Checks whether the singleton literal `ins` is type-coherent with `ty`
/// (`sing(ins) <= ty` in pure algebraic DNF). Powers `ValueHints::project`.
pub fn literal_subsumed_by(ins: &InsTy, ty: &Ty) -> bool {
    let dnf = Dnf::from_ty(ty);
    if dnf.is_top() {
        return true;
    }
    if dnf.is_bot() {
        return false;
    }
    let lit_tag = TypstTag::from_value(&ins.val);
    dnf.clauses.iter().any(|c| {
        if let Some(pt) = c.pos_tag
            && pt != lit_tag
        {
            return false;
        }
        if c.neg_tags.contains(&lit_tag) {
            return false;
        }
        if let Some(pl) = &c.pos_lit
            && pl.val != ins.val
        {
            return false;
        }
        if c.neg_lits.iter().any(|nl| nl.val == ins.val) {
            return false;
        }
        true
    })
}

/// Normalizes a [`Ty`] through DNF and reconstructs its simplified [`Ty`].
pub fn normalize_boolean(ty: &Ty) -> Ty {
    Dnf::from_ty(ty).to_ty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::Decl;
    use crate::ty::def::TypeInterface;

    fn str_ty() -> Ty {
        Ty::Builtin(BuiltinTy::Type(Type::of::<Str>()))
    }
    fn int_ty() -> Ty {
        Ty::Builtin(BuiltinTy::Type(Type::of::<i64>()))
    }
    fn array_ty() -> Ty {
        Ty::Builtin(BuiltinTy::Type(Type::of::<Array>()))
    }
    fn dict_ty() -> Ty {
        Ty::Dict(RecordTy::new(vec![("width".into(), int_ty())]))
    }
    fn str_lit(s: &str) -> Ty {
        Ty::Value(InsTy::new(Value::Str(s.into())))
    }

    #[test]
    fn disjoint_tags_intersect_to_bot() {
        let inter = Ty::from_inter([int_ty(), str_ty()].into_iter());
        assert_eq!(normalize_boolean(&inter), Ty::Builtin(BuiltinTy::Never));
    }

    #[test]
    fn flow_narrowing_removes_none_and_excluded_tags() {
        // (dict | none) & ~none == dict
        let opt_dict = Ty::from_types([dict_ty(), Ty::Builtin(BuiltinTy::None)].into_iter());
        let narrowed =
            Ty::from_inter([opt_dict, Ty::Neg(Ty::Builtin(BuiltinTy::None).into())].into_iter());
        assert_eq!(normalize_boolean(&narrowed), dict_ty());

        // (array | dict | str) & ~array & ~dict == str
        let tri = Ty::from_types([array_ty(), dict_ty(), str_ty()].into_iter());
        let only_str = Ty::from_inter(
            [
                tri,
                Ty::Neg(array_ty().into()),
                Ty::Neg(Ty::Builtin(BuiltinTy::Type(Type::of::<Dict>())).into()),
            ]
            .into_iter(),
        );
        assert_eq!(normalize_boolean(&only_str), str_ty());
    }

    #[test]
    fn closed_enum_intersection_and_pure_absorption() {
        // ("left" | "center") & ("center" | "right") == "center"
        let left_center = Ty::from_types([str_lit("left"), str_lit("center")].into_iter());
        let center_right = Ty::from_types([str_lit("center"), str_lit("right")].into_iter());
        let inter = Ty::from_inter([left_center, center_right].into_iter());
        assert_eq!(normalize_boolean(&inter), str_lit("center"));

        // "left" | str == str (pure algebraic absorption)
        let absorbed = Ty::from_types([str_lit("left"), str_ty()].into_iter());
        assert_eq!(normalize_boolean(&absorbed), str_ty());

        // bool & ~true == false
        let bool_not_true = Ty::from_inter(
            [Ty::Boolean(None), Ty::Neg(Ty::Boolean(Some(true)).into())].into_iter(),
        );
        assert_eq!(normalize_boolean(&bool_not_true), Ty::Boolean(Some(false)));
    }

    #[test]
    fn de_morgan_and_var_contradiction() {
        let v = TypeVar::new("x".into(), Decl::lit("x").into());
        let contra = Ty::from_inter([Ty::Var(v.clone()), Ty::Neg(Ty::Var(v).into())].into_iter());
        assert_eq!(normalize_boolean(&contra), Ty::Builtin(BuiltinTy::Never));

        // ~(int | str) & int == never
        let not_int_or_str = Ty::Neg(Ty::from_types([int_ty(), str_ty()].into_iter()).into());
        let check = Ty::from_inter([not_int_or_str, int_ty()].into_iter());
        assert_eq!(normalize_boolean(&check), Ty::Builtin(BuiltinTy::Never));
    }

    #[test]
    fn with_record_merges_and_overrides_fields() {
        let base = Ty::Dict(RecordTy::new(vec![
            ("a".into(), int_ty()),
            ("b".into(), str_ty()),
        ]));
        let overrides = RecordTy::new(vec![
            ("b".into(), Ty::Boolean(Some(true))),
            ("c".into(), array_ty()),
        ]);
        let ext = Ty::WithRecord(RecordExtTy::new(base.into(), overrides));
        let norm = normalize_boolean(&ext);
        let Ty::Dict(rec) = norm else {
            panic!("expected merged Dict, got {norm:?}");
        };
        assert_eq!(rec.field_by_name(&"a".into()), Some(&int_ty()));
        assert_eq!(
            rec.field_by_name(&"b".into()),
            Some(&Ty::Boolean(Some(true)))
        );
        assert_eq!(rec.field_by_name(&"c".into()), Some(&array_ty()));
    }
}
