use lsp_types::Command;

use crate::{SemanticRequest, prelude::*};

/// The [`textDocument/codeLens`] request is sent from the client to the server
/// to compute code lenses for a given text document.
///
/// [`textDocument/codeLens`]: https://microsoft.github.io/language-server-protocol/specification#textDocument_codeLens
#[derive(Debug, Clone)]
pub struct CodeLensRequest {
    /// The path of the document to request for.
    pub path: PathBuf,
}

impl SemanticRequest for CodeLensRequest {
    type Response = Vec<CodeLens>;

    fn request(self, ctx: &mut LocalContext) -> Option<Self::Response> {
        let source = ctx.source_by_path(&self.path).ok()?;

        let mut res = vec![];

        let doc_start = ctx.to_lsp_range(0..0, &source);
        let mut doc_lens = |title: &str, args: Vec<JsonValue>| {
            if !ctx.analysis.support_client_codelens {
                return;
            }
            res.push(CodeLens {
                range: doc_start,
                command: Some(Command {
                    title: title.to_string(),
                    command: "tinymist.runCodeLens".to_string(),
                    arguments: Some(args),
                }),
                data: None,
            })
        };

        doc_lens(
            &tinymist_l10n::t!("tinymist-query.code-action.profile", "Profile"),
            vec!["profile".into()],
        );
        doc_lens(
            &tinymist_l10n::t!("tinymist-query.code-action.preview", "Preview"),
            vec!["preview".into()],
        );

        let is_html = ctx
            .world()
            .library
            .features
            .is_enabled(typst::Feature::Html);

        doc_lens(
            &tinymist_l10n::t!("tinymist-query.code-action.export", "Export"),
            vec!["export".into()],
        );
        if is_html {
            doc_lens("HTML", vec!["export-html".into()]);
        } else {
            doc_lens("PDF", vec!["export-pdf".into()]);
        }

        doc_lens(
            &tinymist_l10n::t!("tinymist-query.code-action.more", "More .."),
            vec!["more".into()],
        );

        // Both export commands deserialize their first argument as a PathBuf.
        if !ctx.analysis.support_client_codelens
            && let Ok(path) = serde_json::to_value(self.path)
        {
            res.push(CodeLens {
                range: doc_start,
                command: Some(Command {
                    title: if is_html {
                        tinymist_l10n::t!("tinymist-query.code-action.exportHtml", "Export HTML")
                    } else {
                        tinymist_l10n::t!("tinymist-query.code-action.exportPdf", "Export PDF")
                    }
                    .to_string(),
                    command: if is_html {
                        "tinymist.exportHtml"
                    } else {
                        "tinymist.exportPdf"
                    }
                    .to_string(),
                    arguments: Some(vec![path]),
                }),
                data: None,
            })
        }

        Some(res)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{run_with_ctx, run_with_sources};

    #[test]
    fn fallback_export_lens_passes_the_document_path() {
        for (html, expected) in [(false, "tinymist.exportPdf"), (true, "tinymist.exportHtml")] {
            run_with_sources("// path: résumé #1.typ\n= Test", |verse, path| {
                if html {
                    verse.features = typst::Features::from_iter([typst::Feature::Html]);
                }
                run_with_ctx(verse, path, &|ctx, path| {
                    let request = CodeLensRequest { path: path.clone() };
                    let lenses = request.request(ctx).unwrap();
                    assert_eq!(lenses.len(), 1);
                    let command = lenses[0].command.as_ref().unwrap();
                    assert_eq!(command.command, expected);
                    assert_eq!(command.arguments, Some(vec![path.to_str().unwrap().into()]));
                });
            });
        }
    }
}
