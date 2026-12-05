//! Completion for field access on nodes.

use typst::syntax::ast::MathTextKind;

use crate::analysis::completion::typst_specific::ValueCompletionInfo;

use super::*;
impl CompletionPair<'_, '_, '_> {
    /// Add completions for all dot targets on a node.
    ///
    /// Runs Layer 1 + Layer 2 Concrete Witness + `IntrospectorFacts` static
    /// completions first (`< 10 ms`, 0 sync `typst::trace`), then applies
    /// cost-aware & trigger-aware dynamic union-merge when needed:
    /// - `syntaxOnly`: never invokes synchronous `typst::trace`.
    /// - Heavy docs (`compile_ema_ms >= 15 ms`) during active typing
    ///   (`trigger_character.is_some()` or non-invoked): 0 sync `typst::trace`.
    /// - Light docs (`compile_ema_ms < 15 ms`) or explicit `Ctrl+Space` when
    ///   the static type is still open/bare-dict: union-merges dynamic
    ///   completions deduplicated by label without shadowing static results.
    pub fn doc_access_completions(&mut self, target: &LinkedNode) -> Option<()> {
        let before_len = self.worker.completions.len();
        let is_syntax_only = typst_shim::is_syntax_only();
        let is_heavy = self.worker.ctx.analysis.is_heavy_document();
        let is_active_typing =
            self.worker.trigger_character.is_some() || !self.worker.invoked_explicitly;

        if is_syntax_only || is_heavy {
            // Heavy docs & syntaxOnly: static-first (Layer 1 + Layer 2 Concrete
            // Witness + IntrospectorFacts) in < 10 ms with 0 sync typst::trace
            // during active typing.
            let static_ty = self.type_dot_access_completions_with_ty(target);
            let static_end = self.worker.completions.len();
            let had_static = static_ty.is_some() || static_end > before_len;

            let is_open_static = match &static_ty {
                None | Some(Ty::Any | Ty::Select(_)) => true,
                Some(Ty::Builtin(BuiltinTy::Type(t)))
                    if *t == typst::foundations::Type::of::<typst::foundations::Dict>() =>
                {
                    true
                }
                _ => static_end == before_len,
            };

            let mut had_dynamic = false;
            if !is_syntax_only && !is_active_typing && is_open_static {
                let mut existing_labels: HashSet<EcoString> = self.worker.completions
                    [before_len..static_end]
                    .iter()
                    .map(|item| item.label.clone())
                    .collect();
                if self.value_dot_access_completions(target).is_some() {
                    had_dynamic = true;
                    dedup_appended_completions(
                        &mut self.worker.completions,
                        static_end,
                        &mut existing_labels,
                    );
                }
            }

            return (had_static || had_dynamic).then_some(());
        }

        // Light documents (`compile_ema_ms < 15 ms`): run runtime value
        // completions first (preserving Styles, element scopes, and symbol
        // variants), then union-merge static Layer 1 + Layer 2 + Introspector
        // completions without duplicating labels (never mutually excluding).
        let had_dynamic = self.value_dot_access_completions(target).is_some();
        let dyn_end = self.worker.completions.len();

        let had_static = if !had_dynamic {
            self.type_dot_access_completions_with_ty(target).is_some()
                || self.worker.completions.len() > dyn_end
        } else if !matches!(self.dot_access_mode(target), InterpretMode::Math) {
            // Union-merge any extra static-only fields/witnesses (e.g. unreached
            // branches or Layer 2 concrete witnesses) when the runtime value did
            // not already resolve a closed non-dict builtin/module/symbol.
            let mut existing_labels: HashSet<EcoString> = self.worker.completions
                [before_len..dyn_end]
                .iter()
                .map(|item| item.label.clone())
                .collect();
            let static_ty = self.type_dot_access_completions_with_ty(target);
            dedup_appended_completions(
                &mut self.worker.completions,
                dyn_end,
                &mut existing_labels,
            );
            static_ty.is_some() || self.worker.completions.len() > dyn_end
        } else {
            false
        };

        (had_dynamic || had_static).then_some(())
    }

    /// Dot-access can sit inside a math equation while still targeting a code
    /// interpolation like `$ #calc. $`. In that case, the accessed expression's
    /// mode is the one that matters for completion behavior.
    fn dot_access_mode(&self, target: &LinkedNode) -> InterpretMode {
        let mode = self.cursor.leaf_mode();
        let target_mode = interpret_mode_at(Some(target));

        if matches!(mode, InterpretMode::Math) && matches!(target_mode, InterpretMode::Code) {
            return target_mode;
        }

        mode
    }

    /// Add completions for all fields on a type, returning the resolved static
    /// type (if non-`Any`) so the caller can decide whether dynamic union-merge
    /// is needed.
    fn type_dot_access_completions_with_ty(&mut self, target: &LinkedNode) -> Option<Ty> {
        let mode = self.dot_access_mode(target);
        let valid_field_access_syntax =
            !matches!(mode, InterpretMode::Math) || is_valid_math_field_access(target);
        let valid_postfix_target =
            !matches!(mode, InterpretMode::Math) || is_valid_math_postfix(target);

        if !valid_field_access_syntax && !valid_postfix_target {
            return None;
        }

        self.type_field_access_completions(target, valid_field_access_syntax, valid_postfix_target)
    }

    /// Add completions for all fields on a type.
    fn type_field_access_completions(
        &mut self,
        target: &LinkedNode,
        valid_field_access_syntax: bool,
        valid_postfix_target: bool,
    ) -> Option<Ty> {
        let ty = self
            .worker
            .ctx
            .post_type_of_node(target.clone())
            .filter(|ty| !matches!(ty, Ty::Any))?;
        crate::log_debug_ct!("type_field_access_completions_on: {target:?} -> {ty:?}");

        if valid_field_access_syntax {
            let mut defines = Defines {
                types: self
                    .worker
                    .ctx
                    .shared_()
                    .type_check_scope_at(&self.cursor.source, target.span()),
                defines: Default::default(),
                docs: Default::default(),
            };
            ty.iface_surface(
                true,
                &mut CompletionScopeChecker {
                    check_kind: ScopeCheckKind::FieldAccess,
                    defines: &mut defines,
                    ctx: self.worker.ctx,
                },
            );
            self.def_completions(defines, true);

            if let Ty::Value(ins_ty) = &ty
                && let Value::Symbol(symbol) = &ins_ty.val
            {
                self.symbol_var_completions(symbol, None);
            }
        }

        if valid_postfix_target {
            self.postfix_completions(target, ty.clone());
        }

        Some(ty)
    }

    /// Add completions for all fields on a value.
    fn value_dot_access_completions(&mut self, target: &LinkedNode) -> Option<()> {
        let (value, styles) = self.worker.ctx.analyze_expr(target).into_iter().next()?;

        let mode = self.dot_access_mode(target);
        let valid_field_access_syntax =
            !matches!(mode, InterpretMode::Math) || is_valid_math_field_access(target);
        let valid_postfix_target =
            !matches!(mode, InterpretMode::Math) || is_valid_math_postfix(target);

        if !valid_field_access_syntax && !valid_postfix_target {
            return None;
        }

        if valid_field_access_syntax {
            self.value_field_access_completions(&value, mode);
        }
        if valid_postfix_target {
            self.postfix_completions(target, Ty::Value(InsTy::new(value.clone())));
        }

        match value {
            Value::Symbol(symbol) => {
                self.symbol_var_completions(&symbol, None);

                if valid_postfix_target {
                    self.ufcs_completions(target);
                }
            }
            Value::Content(content) => {
                if valid_field_access_syntax {
                    for (name, value) in content.fields() {
                        self.value_completion(Some(name.into()), &value, false, None);
                    }
                }
                if valid_postfix_target {
                    self.ufcs_completions(target);
                }
            }
            Value::Dict(dict) if valid_field_access_syntax => {
                const MAX_RUNTIME_DICT_COMPLETION_KEYS: usize = 256;
                if dict.len() <= MAX_RUNTIME_DICT_COMPLETION_KEYS {
                    for (name, value) in dict.iter() {
                        self.value_completion(Some(name.clone().into()), value, false, None);
                    }
                } else {
                    let mut entries: Vec<_> = dict.iter().collect();
                    entries.sort_unstable_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
                    for (name, value) in entries.into_iter().take(MAX_RUNTIME_DICT_COMPLETION_KEYS)
                    {
                        self.value_completion(Some(name.clone().into()), value, false, None);
                    }
                }
            }
            Value::Func(func) if valid_field_access_syntax => {
                // Autocomplete get rules.
                if let Some((elem, styles)) = func.to_element().zip(styles.as_ref()) {
                    for param in elem.params().iter().filter(|param| !param.required) {
                        if let Some(value) = elem
                            .field_id(param.name)
                            .map(|id| elem.field_from_styles(id, StyleChain::new(styles)))
                        {
                            self.value_completion(
                                Some(param.name.into()),
                                &value.unwrap(),
                                false,
                                None,
                            );
                        }
                    }
                }
            }
            _ => {}
        }

        Some(())
    }

    fn value_field_access_completions(&mut self, value: &Value, mode: InterpretMode) {
        let elem_parens = !matches!(mode, InterpretMode::Math);
        for (name, bind) in value.ty().scope().iter() {
            if matches!(mode, InterpretMode::Math) && is_func(bind.read()) {
                continue;
            }

            self.value_completion_(
                bind.read(),
                ValueCompletionInfo {
                    label: Some(name.clone()),
                    parens: elem_parens,
                    docs: None,
                    label_details: None,
                    bound_self: true,
                },
            );
        }

        if let Some(scope) = value.scope() {
            for (name, bind) in scope.iter() {
                if matches!(mode, InterpretMode::Math) && is_func(bind.read()) {
                    continue;
                }

                self.value_completion_(
                    bind.read(),
                    ValueCompletionInfo {
                        label: Some(name.clone()),
                        parens: elem_parens,
                        docs: None,
                        label_details: None,
                        bound_self: false,
                    },
                );
            }
        }

        for &field in fields_on(value.ty()) {
            // Complete the field name along with its value. Notes:
            // 1. No parentheses since function fields cannot currently be called
            // with method syntax;
            // 2. We can unwrap the field's value since it's a field belonging to
            // this value's type, so accessing it should not fail.
            self.value_completion_(
                &value.field(field, ()).unwrap(),
                ValueCompletionInfo {
                    label: Some(field.into()),
                    parens: false,
                    docs: None,
                    label_details: None,
                    bound_self: true,
                },
            );
        }
    }
}

fn is_func(read: &Value) -> bool {
    matches!(read, Value::Func(func) if func.to_element().is_none())
}

fn is_valid_math_field_access(target: &SyntaxNode) -> bool {
    if let Some(field_access) = target.cast::<ast::FieldAccess>() {
        return is_valid_math_field_access(field_access.target().to_untyped());
    }
    if let Some(field_access) = target.cast::<ast::MathFieldAccess>() {
        return is_valid_math_field_access(field_access.target().to_untyped());
    }
    if matches!(target.kind(), SyntaxKind::Ident | SyntaxKind::MathIdent) {
        return true;
    }

    false
}

fn is_valid_math_postfix(target: &SyntaxNode) -> bool {
    fn bad_punc_text(punc: char) -> bool {
        punc.is_ascii_punctuation() || punc.is_ascii_whitespace()
    }

    if let Some(target) = target.cast::<ast::MathText>() {
        return match target.get() {
            MathTextKind::Grapheme(ch) => !ch.chars().any(bad_punc_text),
            MathTextKind::Number(..) => true,
        };
    }

    if let Some(target) = target.cast::<ast::Text>() {
        let target = target.get();
        return !target.is_empty() && target.chars().all(|ch| !bad_punc_text(ch));
    }

    true
}

fn dedup_appended_completions(
    completions: &mut Vec<LspCompletion>,
    start: usize,
    existing_labels: &mut HashSet<EcoString>,
) {
    let mut idx = start;
    while idx < completions.len() {
        if !existing_labels.insert(completions[idx].label.clone()) {
            completions.remove(idx);
        } else {
            idx += 1;
        }
    }
}
