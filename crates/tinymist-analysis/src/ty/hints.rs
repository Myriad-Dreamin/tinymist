//! Bounded polar `ValueHints` lattice for completion suggestions.
//!
//! `ValueHints` forms a finite-height bounded lattice `H_K`:
//! - Elements are finite sets of at most `K` distinct hintable literal values,
//!   plus a top element `Top` representing overflow (> `K` literals).
//! - Order: `S1 <= S2` iff `S1 ⊆ S2`, and `x <= Top` for all `x`.
//! - Join (`∨`): set union if `|S1 ∪ S2| <= K`, else `Top`.
//! - Meet (`∧`): set intersection; `x ∧ Top = x`.
//!
//! This structure satisfies commutativity, associativity, idempotence, and
//! absorption (order-independent!), and has finite height `K + 1`, so monotone
//! propagation over cyclic constraint graphs always terminates at a unique
//! fixed point.
//!
//! `ValueHints` is strictly orthogonal to the subtyping lattice `Ty`: it
//! never feeds back into subtyping constraints, and completion projects hints
//! through the solved type (`sing(v) <= ty`) to enforce type coherence.

use std::cmp::Ordering;

use ecow::EcoVec;
use typst::foundations::Value;

use super::dnf::literal_subsumed_by;
use super::{InsTy, Interned, Ty};

/// Default maximum number of distinct literal hints kept before widening to `Top`.
pub const DEFAULT_HINT_CAP: usize = 32;

/// Maximum UTF-8 byte length of a string literal eligible as a completion hint.
const MAX_HINT_STR_LEN: usize = 64;

/// Returns whether a runtime [`Value`] is a small, plain literal suitable for
/// value completion hints.
pub fn is_hintable_value(val: &Value) -> bool {
    match val {
        Value::None
        | Value::Auto
        | Value::Bool(_)
        | Value::Int(_)
        | Value::Decimal(_)
        | Value::Length(_)
        | Value::Angle(_)
        | Value::Ratio(_)
        | Value::Relative(_)
        | Value::Fraction(_)
        | Value::Color(_)
        | Value::Label(_) => true,
        Value::Float(f) => f.is_finite(),
        Value::Str(s) => s.len() <= MAX_HINT_STR_LEN && !s.as_str().contains('\n'),
        Value::Dyn(d) => matches!(d.ty().short_name(), "alignment" | "direction"),
        _ => false,
    }
}

/// A bounded saturated lattice element of completion value hints (`H_K`).
#[derive(Clone, Debug)]
pub enum ValueHints {
    /// At most `DEFAULT_HINT_CAP` sorted, value-deduplicated literal hints.
    Finite(EcoVec<Interned<InsTy>>),
    /// More than `DEFAULT_HINT_CAP` distinct literals were joined: open domain,
    /// emit no literal spam during completion.
    Top,
}

impl PartialEq for ValueHints {
    /// Semantic lattice equality matching `is_subset_of` (ignores `InsTy::syntax`
    /// provenance so absorption and antisymmetry hold unconditionally, while
    /// keeping distinct runtime value variants such as `Int(1)` vs `Float(1.0)`
    /// separate to stay consistent with `Hash`).
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Top, Self::Top) => true,
            (Self::Finite(a), Self::Finite(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .zip(b.iter())
                        .all(|(x, y)| same_hint_val(&x.val, &y.val))
            }
            _ => false,
        }
    }
}

impl Eq for ValueHints {}

impl std::hash::Hash for ValueHints {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        if let Self::Finite(items) = self {
            items.len().hash(state);
            for item in items.iter() {
                item.val.hash(state);
            }
        }
    }
}

impl Default for ValueHints {
    fn default() -> Self {
        Self::empty()
    }
}

impl ValueHints {
    /// Bottom element (`∅`): no hints.
    pub const fn empty() -> Self {
        Self::Finite(EcoVec::new())
    }

    /// Top element (`⊤_H`): overflowed open literal domain.
    pub const fn top() -> Self {
        Self::Top
    }

    /// Creates a singleton hint set if `ins.val` is hintable; otherwise `empty()`.
    pub fn singleton(ins: Interned<InsTy>) -> Self {
        if !is_hintable_value(&ins.val) {
            return Self::empty();
        }
        let ins = canonicalize_hint_ins(ins);
        let mut items = EcoVec::with_capacity(1);
        items.push(ins);
        Self::Finite(items)
    }

    /// Creates a singleton hint set from a plain [`Value`] if hintable.
    pub fn from_value(val: Value) -> Self {
        if !is_hintable_value(&val) {
            return Self::empty();
        }
        Self::singleton(InsTy::new(val))
    }

    /// Returns true if no hints are stored (bottom).
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Finite(items) if items.is_empty())
    }

    /// Returns true if this hint set has widened to `Top`.
    pub fn is_top(&self) -> bool {
        matches!(self, Self::Top)
    }

    /// Returns the finite hint slice, or an empty slice for `Top`.
    pub fn as_finite(&self) -> &[Interned<InsTy>] {
        match self {
            Self::Finite(items) => items.as_slice(),
            Self::Top => &[],
        }
    }

    /// Partial order check: `self ⊑ other`.
    pub fn is_subset_of(&self, other: &Self) -> bool {
        match (self, other) {
            (_, Self::Top) => true,
            (Self::Top, Self::Finite(_)) => false,
            (Self::Finite(a), Self::Finite(b)) => {
                if a.len() > b.len() {
                    return false;
                }
                let mut bi = 0;
                for item in a.iter() {
                    while bi < b.len() && cmp_hint_val(&b[bi], item) == Ordering::Less {
                        bi += 1;
                    }
                    if bi >= b.len() || cmp_hint_val(&b[bi], item) != Ordering::Equal {
                        return false;
                    }
                    bi += 1;
                }
                true
            }
        }
    }

    /// Lattice join (`self ∨ other`).
    pub fn join(&self, other: &Self) -> Self {
        self.join_capped(other, DEFAULT_HINT_CAP)
    }

    /// Lattice join with an explicit cap `cap` (exposed for testing lattice laws).
    pub fn join_capped(&self, other: &Self, cap: usize) -> Self {
        match (self, other) {
            (Self::Top, _) | (_, Self::Top) => Self::Top,
            (Self::Finite(a), Self::Finite(b)) => {
                if a.is_empty() {
                    return Self::Finite(b.clone());
                }
                if b.is_empty() {
                    return Self::Finite(a.clone());
                }
                let mut out = EcoVec::with_capacity((a.len() + b.len()).min(cap));
                let (mut i, mut j) = (0, 0);
                while i < a.len() && j < b.len() {
                    let chosen = match cmp_hint_val(&a[i], &b[j]) {
                        Ordering::Less => {
                            let x = a[i].clone();
                            i += 1;
                            x
                        }
                        Ordering::Greater => {
                            let x = b[j].clone();
                            j += 1;
                            x
                        }
                        Ordering::Equal => {
                            let x = pick_preferred_hint(&a[i], &b[j]);
                            i += 1;
                            j += 1;
                            x
                        }
                    };
                    if out.len() >= cap {
                        return Self::Top;
                    }
                    out.push(chosen);
                }
                for rem in &a[i..] {
                    if out.len() >= cap {
                        return Self::Top;
                    }
                    out.push(rem.clone());
                }
                for rem in &b[j..] {
                    if out.len() >= cap {
                        return Self::Top;
                    }
                    out.push(rem.clone());
                }
                Self::Finite(out)
            }
        }
    }

    /// In-place lattice join. Returns `true` if `self` grew in the lattice order.
    pub fn join_mut(&mut self, other: &Self) -> bool {
        if other.is_empty() || self.is_top() {
            return false;
        }
        if other.is_top() {
            *self = Self::Top;
            return true;
        }
        let next = self.join(other);
        let grew = next != *self;
        *self = next;
        grew
    }

    /// In-place join with a single literal instance. Returns `true` if `self`
    /// grew in the lattice order.
    pub fn join_one_mut(&mut self, ins: Interned<InsTy>) -> bool {
        if !is_hintable_value(&ins.val) || self.is_top() {
            return false;
        }
        let ins = canonicalize_hint_ins(ins);
        let Self::Finite(items) = self else {
            return false;
        };
        match items.binary_search_by(|existing| cmp_hint_val(existing, &ins)) {
            Ok(idx) => {
                let preferred = pick_preferred_hint(&items[idx], &ins);
                if preferred != items[idx] {
                    items.make_mut()[idx] = preferred;
                }
                false
            }
            Err(idx) => {
                if items.len() >= DEFAULT_HINT_CAP {
                    *self = Self::Top;
                } else {
                    items.insert(idx, ins);
                }
                true
            }
        }
    }

    /// Lattice meet (`self ∧ other`).
    pub fn meet(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::Top, x) | (x, Self::Top) => x.clone(),
            (Self::Finite(a), Self::Finite(b)) => {
                let mut out = EcoVec::new();
                let (mut i, mut j) = (0, 0);
                while i < a.len() && j < b.len() {
                    match cmp_hint_val(&a[i], &b[j]) {
                        Ordering::Less => i += 1,
                        Ordering::Greater => j += 1,
                        Ordering::Equal => {
                            out.push(pick_preferred_hint(&a[i], &b[j]));
                            i += 1;
                            j += 1;
                        }
                    }
                }
                Self::Finite(out)
            }
        }
    }

    /// Type-coherent projection: keeps only hints `v` such that `sing(v) <= ty`.
    /// Returns an empty vector if `self` is `Top`.
    pub fn project(&self, ty: &Ty) -> Vec<Interned<InsTy>> {
        let Self::Finite(items) = self else {
            return Vec::new();
        };
        items
            .iter()
            .filter(|ins| literal_subsumed_by(ins, ty))
            .cloned()
            .collect()
    }
}

/// Polar pair of value hints `(H+, H-)` attached to type variables and scheme
/// boundary slots.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct PolarHints {
    /// Positive (producer) hints: literal values that may flow out of this slot.
    pub pos: ValueHints,
    /// Negative (consumer) hints: literal values expected/tested by consumers.
    pub neg: ValueHints,
}

impl PolarHints {
    /// Returns true if both `pos` and `neg` hints are empty.
    pub fn is_empty(&self) -> bool {
        self.pos.is_empty() && self.neg.is_empty()
    }

    /// Joins `other` component-wise into `self`. Returns `true` if either grew
    /// in the lattice order.
    pub fn join_mut(&mut self, other: &Self) -> bool {
        let a = self.pos.join_mut(&other.pos);
        let b = self.neg.join_mut(&other.neg);
        a || b
    }
}

/// Canonicalizes `-0.0` to `+0.0` so equal floats have identical bit hashes.
fn canonicalize_hint_ins(ins: Interned<InsTy>) -> Interned<InsTy> {
    if let Value::Float(f) = ins.val
        && f == 0.0
        && f.is_sign_negative()
    {
        return Interned::new(InsTy {
            val: Value::Float(0.0),
            syntax: ins.syntax.clone(),
        });
    }
    ins
}

/// Variant-sensitive value equality so Typst's cross-type numeric `==`
/// (`Int(1) == Float(1.0)`) stays consistent with `Value`'s `Hash` and tag
/// projection.
fn same_hint_val(a: &Value, b: &Value) -> bool {
    std::mem::discriminant(a) == std::mem::discriminant(b) && a == b
}

/// Deterministic comparison of two hint instances by runtime value variant and
/// payload only (ignoring `InsTy::syntax` provenance).
fn cmp_hint_val(a: &Interned<InsTy>, b: &Interned<InsTy>) -> Ordering {
    if same_hint_val(&a.val, &b.val) {
        return Ordering::Equal;
    }
    a.val
        .ty()
        .short_name()
        .cmp(b.val.ty().short_name())
        .then_with(|| a.cmp(b))
}

/// When two hint instances have equal runtime values, deterministically keep
/// the one carrying documentation/syntax metadata.
fn pick_preferred_hint(a: &Interned<InsTy>, b: &Interned<InsTy>) -> Interned<InsTy> {
    match (&a.syntax, &b.syntax) {
        (Some(_), None) => a.clone(),
        (None, Some(_)) => b.clone(),
        _ => a.min(b).clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ty::BuiltinTy;
    use typst::foundations::Type;

    fn str_hint(s: &str) -> ValueHints {
        ValueHints::from_value(Value::Str(s.into()))
    }

    fn int_hint(n: i64) -> ValueHints {
        ValueHints::from_value(Value::Int(n))
    }

    #[test]
    fn lattice_laws_hold_including_overflow_to_top() {
        let cap = 3;
        let a = str_hint("a").join_capped(&str_hint("b"), cap);
        let b = str_hint("b").join_capped(&str_hint("c"), cap);
        let c = str_hint("c").join_capped(&str_hint("d"), cap);
        let top = ValueHints::top();
        let bot = ValueHints::empty();

        // Commutativity
        assert_eq!(a.join_capped(&b, cap), b.join_capped(&a, cap));
        assert_eq!(a.meet(&b), b.meet(&a));

        // Associativity — critically holds even across the cap boundary!
        let lhs = a.join_capped(&b, cap).join_capped(&c, cap);
        let rhs = a.join_capped(&b.join_capped(&c, cap), cap);
        assert_eq!(lhs, ValueHints::Top);
        assert_eq!(lhs, rhs);

        // Idempotence
        assert_eq!(a.join_capped(&a, cap), a);
        assert_eq!(a.meet(&a), a);

        // Identity / absorbing
        assert_eq!(a.join_capped(&bot, cap), a);
        assert_eq!(a.join_capped(&top, cap), top);
        assert_eq!(a.meet(&top), a);
        assert_eq!(a.meet(&bot), bot);

        // Absorption: a ∨ (a ∧ b) = a and a ∧ (a ∨ b) = a (even when a ∨ b = Top!)
        assert_eq!(a.join_capped(&a.meet(&b), cap), a);
        assert_eq!(a.meet(&a.join_capped(&b, cap)), a);
        let x = a.join_capped(&c, cap); // overflows to Top
        assert_eq!(x, ValueHints::Top);
        assert_eq!(a.meet(&x), a);
        assert_eq!(top.join_capped(&top.meet(&a), cap), top);

        // Partial order
        assert!(bot.is_subset_of(&a));
        assert!(a.is_subset_of(&top));
        assert!(!top.is_subset_of(&a));
        assert!(a.meet(&b).is_subset_of(&a));
        assert!(a.is_subset_of(&a.join_capped(&b, cap)));
    }

    #[test]
    fn order_independent_join_across_permutations() {
        let vals = [int_hint(1), int_hint(2), int_hint(3), int_hint(4)];
        let forward = vals
            .iter()
            .fold(ValueHints::empty(), |acc, v| acc.join_capped(v, 4));
        let reverse = vals
            .iter()
            .rev()
            .fold(ValueHints::empty(), |acc, v| acc.join_capped(v, 4));
        assert_eq!(forward, reverse);
        assert_eq!(forward.as_finite().len(), 4);

        // Overflow order-independence
        let fwd_top = vals
            .iter()
            .fold(ValueHints::empty(), |acc, v| acc.join_capped(v, 3));
        let rev_top = vals
            .iter()
            .rev()
            .fold(ValueHints::empty(), |acc, v| acc.join_capped(v, 3));
        assert_eq!(fwd_top, ValueHints::Top);
        assert_eq!(fwd_top, rev_top);
    }

    #[test]
    fn project_filters_hints_coherently_against_type() {
        let hints = str_hint("left")
            .join(&str_hint("right"))
            .join(&int_hint(42));

        let str_ty = Ty::Builtin(BuiltinTy::Type(Type::of::<typst::foundations::Str>()));
        let projected_str = hints.project(&str_ty);
        assert_eq!(projected_str.len(), 2);

        let int_ty = Ty::Builtin(BuiltinTy::Type(Type::of::<i64>()));
        let projected_int = hints.project(&int_ty);
        assert_eq!(projected_int.len(), 1);
        assert_eq!(projected_int[0].val, Value::Int(42));

        let closed_left = Ty::Value(InsTy::new(Value::Str("left".into())));
        let projected_left = hints.project(&closed_left);
        assert_eq!(projected_left.len(), 1);
        assert_eq!(projected_left[0].val, Value::Str("left".into()));

        // Top projects to empty (no completion spam).
        assert!(ValueHints::top().project(&str_ty).is_empty());
    }
}
