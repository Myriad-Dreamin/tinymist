use std::num::NonZeroUsize;

use reflexo_typst::debug_loc::DocumentPosition;
use serde::{Deserialize, Serialize};
use tinymist_std::typst::TypstDocument;
use typst::foundations::{NativeElement, Packed, StyleChain};
use typst::introspection::{Introspector, Location, PagedPosition, Tag};
use typst::layout::{Frame, FrameItem};
use typst::model::HeadingElem;
use typst::pdf::ArtifactElem;
use typst::syntax::Span;

use crate::debug_loc::SpanInternerImpl;
use crate::protocol::{Bookmark, OutlineSnapshot};
use crate::{CompileView, DocToSrcJumpInfo};

/// A heading in the outline panel.
#[derive(Debug, Clone)]
struct HeadingNode {
    title: String,
    target: HeadingTarget,
    position: Option<DocumentPosition>,
    level: NonZeroUsize,
    bookmarked: bool,
    children: Vec<HeadingNode>,
}

/// Construct the outline for the document.
fn get_outline(introspector: &dyn Introspector) -> Vec<HeadingNode> {
    let mut tree: Vec<HeadingNode> = vec![];
    // Stores the level of the topmost skipped ancestor of the next bookmarked
    // heading. A skipped heading is a heading with 'bookmarked: false', that
    // is, it is not added to the PDF outline, and so is not in the tree.
    // Therefore, its next descendant must be added at its level, which is
    // enforced in the manner shown below.
    let mut last_skipped_level = None;
    let elements = introspector.query(&HeadingElem::ELEM.select());
    for elem in elements.iter() {
        let heading = elem.to_packed::<HeadingElem>().unwrap();
        let leaf = HeadingNode::leaf(introspector, heading);

        if leaf.bookmarked {
            let mut children = &mut tree;

            // Descend the tree through the latest bookmarked heading of each
            // level until either:
            // - you reach a node whose children would be brothers of this
            // heading (=> add the current heading as a child of this node);
            // - you reach a node with no children (=> this heading probably
            // skipped a few nesting levels in Typst, or one or more ancestors
            // of this heading weren't bookmarked, so add it as a child of this
            // node, which is its deepest bookmarked ancestor);
            // - or, if the latest heading(s) was(/were) skipped
            // ('bookmarked: false'), then stop if you reach a node whose
            // children would be brothers of the latest skipped heading
            // of lowest level (=> those skipped headings would be ancestors
            // of the current heading, so add it as a 'brother' of the least
            // deep skipped ancestor among them, as those ancestors weren't
            // added to the bookmark tree, and the current heading should not
            // be mistakenly added as a descendant of a brother of that
            // ancestor.)
            //
            // That is, if you had a bookmarked heading of level N, a skipped
            // heading of level N, a skipped heading of level N + 1, and then
            // a bookmarked heading of level N + 2, that last one is bookmarked
            // as a level N heading (taking the place of its topmost skipped
            // ancestor), so that it is not mistakenly added as a descendant of
            // the previous level N heading.
            //
            // In other words, a heading can be added to the bookmark tree
            // at most as deep as its topmost skipped direct ancestor (if it
            // exists), or at most as deep as its actual nesting level in Typst
            // (not exceeding whichever is the most restrictive depth limit
            // of those two).
            while children.last().is_some_and(|last| {
                last_skipped_level.is_none_or(|l| last.level < l) && last.level < leaf.level
            }) {
                children = &mut children.last_mut().unwrap().children;
            }

            // Since this heading was bookmarked, the next heading, if it is a
            // child of this one, won't have a skipped direct ancestor (indeed,
            // this heading would be its most direct ancestor, and wasn't
            // skipped). Therefore, it can be added as a child of this one, if
            // needed, following the usual rules listed above.
            last_skipped_level = None;
            children.push(leaf);
        } else if last_skipped_level.is_none_or(|l| leaf.level < l) {
            // Only the topmost / lowest-level skipped heading matters when you
            // have consecutive skipped headings (since none of them are being
            // added to the bookmark tree), hence the condition above.
            // This ensures the next bookmarked heading will be placed
            // at most as deep as its topmost skipped ancestors. Deeper
            // ancestors do not matter as the nesting structure they create
            // won't be visible in the PDF outline.
            last_skipped_level = Some(leaf.level);
        }
    }

    tree
}

/// A heading's document location and source span. Generated headings can
/// share a span but have distinct locations.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HeadingTarget {
    pub location: Location,
    pub span: Span,
}

fn heading_span(heading: &Packed<HeadingElem>) -> Span {
    let span = heading.span();
    if span.is_detached() {
        heading.body.span()
    } else {
        span
    }
}

impl HeadingTarget {
    pub fn resolve(&self, view: &dyn CompileView) -> Option<DocToSrcJumpInfo> {
        let document = view.doc()?;
        // Include non-bookmarked headings. A shared span points to a generator
        // rather than a particular occurrence in the document.
        let shared = document
            .introspector()
            .query(&HeadingElem::ELEM.select())
            .iter()
            .any(|elem| {
                elem.location() != Some(self.location)
                    && elem
                        .to_packed::<HeadingElem>()
                        .is_some_and(|heading| heading_span(heading) == self.span)
            });
        if !shared && let Some(info) = source_point(view, self.span, 0) {
            return Some(info);
        }
        let TypstDocument::Paged(doc) = document else {
            return None;
        };
        let mut scan = SectionScan {
            view,
            location: self.location,
            after_heading: false,
            artifact: None,
        };
        for page in doc.pages() {
            if let std::ops::ControlFlow::Break(result) = scan.visit(&page.frame) {
                return result;
            }
        }
        None
    }
}

fn source_point(view: &dyn CompileView, span: Span, offset: usize) -> Option<DocToSrcJumpInfo> {
    if span.is_detached() {
        return None;
    }
    let mut info = view.resolve_span(span, Some(offset))?;
    info.end = Some(info.start?);
    Some(info)
}

/// State of a forward search for source text across frame groups and pages.
struct SectionScan<'a> {
    view: &'a dyn CompileView,
    location: Location,
    after_heading: bool,
    artifact: Option<Location>,
}

impl SectionScan<'_> {
    fn visit(&mut self, frame: &Frame) -> std::ops::ControlFlow<Option<DocToSrcJumpInfo>> {
        use std::ops::ControlFlow::{Break, Continue};
        for (_, item) in frame.items() {
            match item {
                FrameItem::Group(group) => self.visit(&group.frame)?,
                FrameItem::Tag(Tag::End(loc, ..)) => {
                    if self.artifact == Some(*loc) {
                        self.artifact = None;
                    } else if self.artifact.is_none() && *loc == self.location {
                        self.after_heading = true;
                    }
                }
                _ if self.artifact.is_some() => {}
                FrameItem::Tag(Tag::Start(elem, ..)) if elem.is::<ArtifactElem>() => {
                    self.artifact = elem.location();
                }
                FrameItem::Tag(Tag::Start(elem, ..))
                    if self.after_heading && elem.is::<HeadingElem>() =>
                {
                    return Break(None);
                }
                FrameItem::Text(text) if self.after_heading => {
                    for glyph in &text.glyphs {
                        if text
                            .text
                            .get(glyph.range())
                            .is_none_or(|s| s.trim().is_empty())
                        {
                            continue;
                        }
                        let (span, offset) = glyph.span;
                        if let Some(info) = source_point(self.view, span, offset as usize) {
                            return Break(Some(info));
                        }
                    }
                }
                _ => {}
            }
        }
        Continue(())
    }
}

impl HeadingNode {
    fn leaf(introspector: &dyn Introspector, element: &Packed<HeadingElem>) -> Self {
        let location = element.location().expect("queried headings have locations");
        let position = introspector
            .position(location)
            .and_then(|pos| pos.as_paged())
            .map(Into::into);

        HeadingNode {
            level: element.resolve_level(StyleChain::default()),
            position,
            // 'bookmarked' set to 'auto' falls back to the value of 'outlined'.
            bookmarked: element
                .bookmarked
                .get(StyleChain::default())
                .unwrap_or_else(|| element.outlined.get(StyleChain::default())),
            title: element.body.plain_text().trim().to_owned(),
            target: HeadingTarget {
                location,
                span: heading_span(element),
            },
            children: Vec::new(),
        }
    }

    fn into_bookmark(self, targets: &mut Vec<HeadingTarget>) -> Bookmark {
        targets.push(self.target);
        Bookmark {
            title: self.title,
            position: self.position,
            children: self
                .children
                .into_iter()
                .map(|child| child.into_bookmark(targets))
                .collect(),
        }
    }

    fn into_editor_item(self, interner: &mut SpanInternerImpl) -> OutlineItem {
        // Preserve the editor's postorder interning and origin fallback.
        let children = self
            .children
            .into_iter()
            .map(|child| child.into_editor_item(interner))
            .collect();
        OutlineItem {
            title: self.title,
            span: Some(interner.intern(self.target.span).to_hex()),
            position: self.position.or_else(|| Some(PagedPosition::ORIGIN.into())),
            children,
        }
    }
}

/// Builds the viewer's bookmark tree and the server's list of source targets.
/// The targets follow the preorder traversal of the tree.
pub(crate) fn snapshot(
    document: &TypstDocument,
    revision: u64,
) -> (OutlineSnapshot, Vec<HeadingTarget>) {
    let mut targets = vec![];
    let items = get_outline(document.introspector())
        .into_iter()
        .map(|heading| heading.into_bookmark(&mut targets))
        .collect();
    (OutlineSnapshot { revision, items }, targets)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Outline {
    items: Vec<OutlineItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OutlineItem {
    /// Plain text title.
    title: String,
    /// Span id in hex-format.
    span: Option<String>,
    /// The resolved position in the document.
    position: Option<DocumentPosition>,
    /// The children of the outline item.
    children: Vec<OutlineItem>,
}

#[typst_macros::time]
pub fn outline(interner: &mut SpanInternerImpl, document: &TypstDocument) -> Outline {
    let items = get_outline(document.introspector())
        .into_iter()
        .map(|heading| heading.into_editor_item(interner))
        .collect();
    Outline { items }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::protocol::OUTLINE_PREFIX;
    use std::sync::Arc;
    use tinymist_std::typst::TypstPagedDocument;

    struct TestView<W> {
        document: TypstDocument,
        world: W,
    }

    impl<W: typst::World> CompileView for TestView<W> {
        fn doc(&self) -> Option<TypstDocument> {
            Some(self.document.clone())
        }
        fn status(&self) -> crate::CompileStatus {
            crate::CompileStatus::CompileSuccess
        }
        fn is_on_saved(&self) -> bool {
            true
        }
        fn is_by_entry_update(&self) -> bool {
            true
        }

        fn resolve_span(&self, span: Span, offset: Option<usize>) -> Option<DocToSrcJumpInfo> {
            let file = span.id()?;
            let source = self.world.source(file).ok()?;
            let start = source.find(span)?.range().start + offset.unwrap_or_default();
            Some(DocToSrcJumpInfo {
                filepath: format!("{file:?}"),
                start: Some((
                    source.lines().byte_to_line(start)?,
                    source.lines().byte_to_column(start)?,
                )),
                end: None,
            })
        }
    }

    pub(crate) fn compile_view(source: &str) -> Arc<dyn CompileView> {
        tinymist_tests::run_with_sources(source, |verse, _| {
            let world = verse.snapshot();
            let doc = typst::compile::<TypstPagedDocument>(&world).output.unwrap();
            Arc::new(TestView {
                document: TypstDocument::Paged(Arc::new(doc)),
                world,
            }) as _
        })
    }

    #[test]
    fn generated_headings_search_forward_only_inside_the_same_section() {
        let view = compile_view(
            r#"#set page(header: [Running head], footer: [Running foot])
= Start
#let section(t) = heading(level: 2, t)
#section[Generated A]
#pagebreak()
#block[Following paragraph.]
#section[Generated B]
#heading(level: 3, bookmarked: false)[Hidden boundary]
Do not jump here.
#section[Generated C]"#,
        );
        let (_, targets) = snapshot(&view.doc().unwrap(), 1);
        let resolve = |index: usize| {
            targets[index]
                .resolve(view.as_ref())
                .and_then(|info| info.start)
        };
        assert_eq!(resolve(0), Some((1, 0)));
        assert_eq!(resolve(1), Some((5, 7)));
        assert_eq!(resolve(2), None);
        assert_eq!(resolve(3), None);
    }

    #[test]
    fn generated_heading_in_columns_resolves_grouped_text() {
        let view = compile_view(
            r#"#set page(columns: 2)
#let section(t) = heading(level: 2, t)
#section[First]
#colbreak()
Across the column break
#section[Second]"#,
        );
        let (_, targets) = snapshot(&view.doc().unwrap(), 2);
        assert_eq!(
            targets[0].resolve(view.as_ref()).unwrap().start,
            Some((4, 0))
        );
        assert!(targets[1].resolve(view.as_ref()).is_none());
    }

    #[test]
    fn viewer_and_editor_share_compiled_bookmarks() {
        let view = compile_view(
            r#"// path: part.typ
            == Definition
            #heading(level: 2, bookmarked: false)[Hidden]
            #heading(level: 3, outlined: false, bookmarked: true)[Explicit]
            == Definition
            -----
            = Introduction
            #pagebreak()
            = Geometry
            #include "part.typ"
            #for i in range(2) { heading(level: 2, [Generated #i]) }
        "#,
        );
        let document = view.doc().unwrap();
        let editor = outline(&mut SpanInternerImpl::new(), &document);
        let (native, targets) = snapshot(&document, 7);
        let bytes = native.encode().unwrap();
        let data = bytes.strip_prefix(OUTLINE_PREFIX).unwrap();
        let native: OutlineSnapshot = serde_json::from_slice(data).unwrap();
        assert_eq!(native.revision, 7);
        let geometry = &native.items[1];
        assert_eq!(geometry.title, "Geometry");
        assert_eq!(geometry.position.unwrap().page_no, 2);
        assert_eq!(
            geometry
                .children
                .iter()
                .map(|child| child.title.as_str())
                .collect::<Vec<_>>(),
            [
                "Definition",
                "Explicit",
                "Definition",
                "Generated 0",
                "Generated 1"
            ]
        );
        assert_eq!(targets.len(), 7);
        assert_ne!(targets[2].location, targets[4].location);
        let source = targets[2].resolve(view.as_ref()).unwrap();
        assert!(source.filepath.contains("part.typ"));
        assert_eq!(source.start, Some((0, 0)));
        assert_eq!(targets[5].span, targets[6].span);
        assert_ne!(targets[5].location, targets[6].location);
        let mut editor = serde_json::to_value(editor).unwrap();
        fn strip_spans(items: &mut serde_json::Value) {
            for item in items.as_array_mut().unwrap() {
                assert!(
                    item.as_object_mut()
                        .unwrap()
                        .remove("span")
                        .unwrap()
                        .is_string()
                );
                strip_spans(&mut item["children"]);
            }
        }
        strip_spans(&mut editor["items"]);
        assert_eq!(editor["items"], serde_json::to_value(native.items).unwrap());
        let payload = std::str::from_utf8(data).unwrap();
        assert!(!payload.contains("part.typ") && !payload.contains("span"));
    }

    #[test]
    fn no_bookmarks_clears_previous_rows() {
        let document = compile_view("#heading(outlined: false)[Hidden]")
            .doc()
            .unwrap();
        let (tree, targets) = snapshot(&document, 1);
        assert!(tree.items.is_empty() && targets.is_empty());
        assert!(
            outline(&mut SpanInternerImpl::new(), &document)
                .items
                .is_empty()
        );
    }
}
