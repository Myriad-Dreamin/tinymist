use std::sync::OnceLock;

use ecow::EcoVec;
use regex::Regex;
use typst_html::{HtmlNode, HtmlTag};
use typst_syntax::Span;

use super::*;

pub fn snapshot_testing(name: &str, f: &impl Fn(LspWorld, PathBuf)) {
    tinymist_tests::snapshot_testing!(name, |verse, path| {
        f(verse.snapshot(), path);
    });
}

#[test]
fn convert() {
    snapshot_testing("integration", &|world, _path| {
        insta::assert_snapshot!(conv(world, ConvKind::Md { for_docs: false }));
    });
}

#[test]
fn convert_tex() {
    snapshot_testing("integration", &|world, _path| {
        insta::assert_snapshot!(conv(world, ConvKind::LaTeX));
    });
}

#[test]
fn convert_docs() {
    snapshot_testing("docs", &|world, _path| {
        insta::assert_snapshot!(conv(world, ConvKind::Md { for_docs: true }));
    });
}

#[test]
fn internal_links_footnotes_and_citations() {
    let cases = [
        (
            "footnote",
            "This has a footnote#footnote[This is the footnote content.]\\.\n",
            "This is the footnote content.",
        ),
        (
            "internal_link",
            "= Introduction\n\n#link(<conclusion>)[Jump to conclusion]\n\n= Conclusion <conclusion>\n\nThis is the conclusion.\n",
            "[Jump to conclusion](#conclusion)",
        ),
        (
            "citation",
            "/// path: refs.bib\n@article{example2025,\n  author = {Doe, Jane},\n  title = {Example Paper},\n  year = {2025}\n}\n-----\nThis includes a citation @example2025.\n\n#bibliography(\"refs.bib\", style: \"apa\")\n",
            "Example Paper",
        ),
        (
            "prose_citation",
            "/// path: refs.bib\n@article{example2025,\n  author = {Doe, Jane},\n  title = {Example Paper},\n  year = {2025}\n}\n-----\nAs #cite(<example2025>, form: \"prose\") demonstrated...\n\n#bibliography(\"refs.bib\", style: \"apa\")\n",
            "Example Paper",
        ),
    ];

    for (name, source, expected) in cases {
        tinymist_tests::run_with_sources(source, |verse, _path| {
            let world = Arc::new(verse.snapshot());
            let converter = Typlite::new(world);
            let doc = converter
                .convert_doc(Format::Md)
                .unwrap_or_else(|err| panic!("case {name} convert_doc failed: {err}"));
            let md = doc
                .to_md_string()
                .unwrap_or_else(|err| panic!("case {name} to_md_string failed: {err}"));
            assert!(
                md.contains(expected),
                "case {name} expected {expected:?} in markdown output:\n{md}"
            );
        });
    }
}

#[test]
#[cfg(feature = "docx")]
fn test_docx_generation() {
    snapshot_testing("integration", &|world, _path| {
        let converter = Typlite::new(Arc::new(world.clone()))
            .with_feature(TypliteFeat {
                ..Default::default()
            })
            .with_format(Format::Docx);

        let docx_data = match converter.to_docx() {
            Ok(data) => data,
            Err(err) => {
                panic!("Failed to generate DOCX: {err}");
            }
        };

        assert!(!docx_data.is_empty(), "DOCX data should not be empty");

        assert_eq!(
            &docx_data[0..2],
            &[0x50, 0x4B],
            "DOCX data should start with PK signature"
        );

        // insta::assert_binary_snapshot!("test_output.docx", docx_data);

        let hash = format!(
            "siphash128_13:{:016x}",
            tinymist_std::hash::hash128(&docx_data)
        );
        insta::assert_snapshot!("docx_generation_hash", hash);
        // insta::assert_binary_snapshot!(".docx", docx_data);
    });
}

enum ConvKind {
    Md { for_docs: bool },
    LaTeX,
}

impl ConvKind {
    fn for_docs(&self) -> bool {
        match self {
            ConvKind::Md { for_docs } => *for_docs,
            ConvKind::LaTeX => false,
        }
    }

    fn kind(&self) -> Format {
        match self {
            ConvKind::Md { .. } => Format::Md,
            ConvKind::LaTeX => Format::LaTeX,
        }
    }
}

fn conv(world: LspWorld, kind: ConvKind) -> String {
    let world = Arc::new(world);
    let converter = Typlite::new(world.clone()).with_feature(TypliteFeat {
        annotate_elem: kind.for_docs(),
        ..Default::default()
    });
    let doc = match converter.convert_doc(kind.kind()) {
        Ok(doc) => doc,
        Err(err) => return format!("failed to convert to markdown: {err}"),
    };

    let repr = typst_html::html(
        &redact(doc.base.clone()),
        &typst_html::HtmlOptions { pretty: true },
    )
    .unwrap();
    let res = match kind {
        ConvKind::Md { .. } => doc.to_md_string().unwrap(),
        ConvKind::LaTeX => doc.to_tex_string().unwrap(),
    };

    static REG: OnceLock<Regex> = OnceLock::new();
    let reg = REG.get_or_init(|| Regex::new(r#"data:image/svg\+xml;base64,([^"]+)"#).unwrap());
    let res = reg.replace_all(
        &res,
        |_captures: &regex::Captures| "data:image-hash/svg+xml;base64,redacted",
    );

    normalize_snapshot_output(&[repr.as_str(), res.as_ref()].join("\n=====\n"))
}

fn normalize_snapshot_output(output: &str) -> String {
    output
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
}

fn redact(doc: HtmlDocument) -> HtmlDocument {
    let mut doc = doc;
    for node in doc.root_mut().children.make_mut().iter_mut() {
        redact_node(node);
    }
    doc
}

fn redact_node(node: &mut HtmlNode) {
    match node {
        HtmlNode::Element(elem) => {
            if elem.tag == HtmlTag::constant("svg") {
                elem.children = EcoVec::new();
            } else {
                for child in elem.children.make_mut().iter_mut() {
                    redact_node(child);
                }
            }
        }
        HtmlNode::Frame(_) => {
            *node = HtmlNode::Text("redacted-frame".into(), Span::detached());
        }
        _ => {}
    }
}
