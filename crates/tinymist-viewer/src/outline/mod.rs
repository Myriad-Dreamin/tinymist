//! Window-local navigation for the native paged preview.

mod divider;
mod list;

use std::sync::Arc;

use masonry::layout::{Length, UnitPoint};
use masonry::properties::{Gap, Padding};
use reflexo::debug_loc::DocumentPosition;
use tinymist_preview::protocol::{Bookmark, OutlineSnapshot};
use tinymist_viewer::incr::RenderedPage;
use tinymist_viewer::zoom_portal::scroll_portal;
use vello::kurbo::Size;
use vello::peniko::Color;
use xilem::core::Edit;
use xilem::style::Style as _;
use xilem::view::{
    CrossAxisAlignment, FlexExt as _, ZStackExt as _, flex_col, flex_row, label, resize_observer,
    sized_box, transformed, zstack,
};
use xilem::{FontWeight, WidgetView};

use super::{DEFAULT_VIEWER_INNER_WIDTH, PreviewEvent, PreviewState};
use divider::{Divider, Split};
use list::List;

const BACKGROUND: Color = Color::from_rgb8(0x22, 0x23, 0x25);
const TEXT: Color = Color::from_rgb8(0xed, 0xed, 0xed);
const MUTED: Color = Color::from_rgb8(0xc9, 0xcb, 0xcf);
const FOCUS: Color = Color::from_rgb8(0x85, 0xc5, 0xff);

#[derive(Default)]
pub(super) struct Outline {
    split: Split,
    tree: Option<Arc<Tree>>,
    loading: bool,
    jump: Option<DocumentPosition>,
}

/// One compiled tree, flattened in the same preorder as the server's source
/// table. Interaction state lives in the list widget, separate from the data.
#[derive(Debug)]
struct Tree {
    snapshot: Arc<OutlineSnapshot>,
    rows: Vec<Row>,
}

#[derive(Debug)]
struct Row {
    title: String,
    depth: usize,
    target: Option<DocumentPosition>,
}

impl Tree {
    fn new(snapshot: Arc<OutlineSnapshot>, pages: &[RenderedPage]) -> Self {
        fn collect(rows: &mut Vec<Row>, items: &[Bookmark], depth: usize, pages: &[RenderedPage]) {
            for item in items {
                let target = item.position.filter(|pos| {
                    pos.page_no
                        .checked_sub(1)
                        .and_then(|i| pages.get(i))
                        .is_some_and(|page| {
                            let size = page.size;
                            size.width > 0.
                                && size.height > 0.
                                && (0.0..=size.width).contains(&f64::from(pos.x))
                                && (0.0..=size.height).contains(&f64::from(pos.y))
                        })
                });
                let title = item.title.trim();
                rows.push(Row {
                    title: if title.is_empty() { "Untitled" } else { title }.into(),
                    depth,
                    target,
                });
                collect(rows, &item.children, depth + 1, pages);
            }
        }

        let mut rows = vec![];
        collect(&mut rows, &snapshot.items, 0, pages);
        Self { snapshot, rows }
    }
}

impl Outline {
    fn activate(&mut self, tree: &Arc<Tree>, index: usize, source: bool) -> Option<PreviewEvent> {
        if !Arc::ptr_eq(self.tree.as_ref()?, tree) {
            return None;
        }
        self.jump = Some(tree.rows.get(index)?.target?);
        source.then(|| PreviewEvent::OutlineSource(tree.snapshot.clone(), index))
    }

    pub(super) fn replace(
        &mut self,
        snapshot: Option<Arc<OutlineSnapshot>>,
        pages: &[RenderedPage],
    ) {
        self.loading = false;
        if let (Some(tree), Some(new)) = (&self.tree, &snapshot)
            && Arc::ptr_eq(&tree.snapshot, new)
        {
            return;
        }
        self.jump = None;
        self.tree = snapshot.map(|snapshot| Arc::new(Tree::new(snapshot, pages)));
        self.split
            .initial_visibility(self.tree.as_ref().is_some_and(|tree| !tree.rows.is_empty()));
    }

    pub(super) fn clear(&mut self, loading: bool) {
        self.tree = None;
        self.jump = None;
        self.loading = loading;
    }

    pub(super) fn take_jump(&mut self) -> Option<DocumentPosition> {
        self.jump.take()
    }

    pub(super) fn split<V: WidgetView<Edit<PreviewState>>>(
        &self,
        preview: V,
    ) -> impl WidgetView<Edit<PreviewState>> + use<V> {
        let width = self.split.width();
        let pane = (width > 0.).then(|| {
            let header = label("Outline")
                .weight(FontWeight::SEMI_BOLD)
                .text_size(13.)
                .color(TEXT)
                .padding(Padding {
                    top: 15.,
                    ..Padding::left(18.)
                });
            let populated = self.tree.as_ref().filter(|tree| !tree.rows.is_empty());
            let status = populated.is_none().then(|| {
                let message = match (&self.tree, self.loading) {
                    (Some(_), _) => "No bookmarks",
                    (None, true) => "Loading outline…",
                    (None, false) => "Outline unavailable",
                };
                label(message)
                    .text_size(13.)
                    .color(MUTED)
                    .padding(Padding::left(18.))
            });
            // Keep the scrollbar clear of the divider's wider hit area.
            let list_width = (width - 6.).max(0.);
            let rows = populated.map(|tree| {
                sized_box(scroll_portal(List {
                    tree: tree.clone(),
                    width: list_width,
                }))
                .fixed_width(Length::px(list_width))
                .flex(1.)
            });
            sized_box(
                flex_col((
                    sized_box(header).fixed_height(Length::px(46.)),
                    status,
                    rows,
                ))
                .cross_axis_alignment(CrossAxisAlignment::Start)
                .gap(Gap::ZERO),
            )
            .fixed_width(Length::px(width))
            .background_color(BACKGROUND)
        });

        // Keep the same document subtree and divider mounted even while
        // dragging across the collapse threshold.
        let divider = Divider::new(width, self.split.maximum());
        let left = divider.left();
        resize_observer(
            |state: &mut PreviewState, size: Size| state.outline.split.available = size.width,
            zstack((
                flex_row((pane, preview.flex(1.)))
                    .cross_axis_alignment(CrossAxisAlignment::Stretch)
                    .gap(Gap::ZERO),
                transformed(divider)
                    .translate((left, 0.))
                    .alignment(UnitPoint::TOP_LEFT),
            )),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> Arc<OutlineSnapshot> {
        fn bookmark(name: &str, page_no: usize, x: f32) -> Bookmark {
            Bookmark {
                title: name.into(),
                position: Some(DocumentPosition { page_no, x, y: 38. }),
                children: vec![],
            }
        }

        let mut root = bookmark(" ", 0, 0.);
        root.children = vec![
            bookmark("Definition", 1, 12.),
            bookmark("Definition", 2, 18.),
        ];
        Arc::new(OutlineSnapshot {
            revision: 1,
            items: vec![
                root,
                bookmark("Beyond", 3, 0.),
                bookmark("Negative", 1, -1.),
                bookmark("Off page", 1, 501.),
                bookmark("NaN", 1, f32::NAN),
            ],
        })
    }

    fn pages() -> [RenderedPage; 2] {
        [400., 500.].map(|width| RenderedPage {
            scene: Arc::default(),
            size: Size::new(width, 600.),
            accessibility: Default::default(),
        })
    }

    #[test]
    fn invalid_targets_do_not_disable_valid_children_or_shift_indices() {
        let pages = pages();
        let tree = Tree::new(snapshot(), &pages);
        assert_eq!(tree.rows[0].title, "Untitled");
        assert_eq!(tree.rows[1].depth, 1);
        assert_eq!(tree.rows[1].title, tree.rows[2].title);
        assert_eq!(
            tree.rows
                .iter()
                .filter_map(|row| row.target.map(|p| p.page_no))
                .collect::<Vec<_>>(),
            [1, 2]
        );
    }

    #[test]
    fn jumps_are_local_one_shots_and_stale_actions_are_ignored() {
        let mut outline = Outline::default();
        let pages = pages();
        outline.replace(Some(snapshot()), &pages);
        assert_eq!(outline.split.width(), 240.);
        let first = outline.tree.clone().unwrap();
        for _ in 0..2 {
            assert!(outline.activate(&first, 2, false).is_none());
            assert_eq!(outline.take_jump().unwrap().page_no, 2);
            assert!(outline.take_jump().is_none());
        }
        assert!(matches!(
            outline.activate(&first, 1, true),
            Some(PreviewEvent::OutlineSource(_, 1))
        ));
        assert_eq!(outline.take_jump().unwrap().page_no, 1);
        assert!(outline.activate(&first, 0, true).is_none());
        assert!(outline.take_jump().is_none());
        outline.replace(Some(snapshot()), &pages);
        assert!(outline.activate(&first, 1, true).is_none());
        assert!(outline.take_jump().is_none());
        let current = outline.tree.clone().unwrap();
        outline.activate(&current, 2, false);
        outline.clear(true);
        assert!(outline.take_jump().is_none());
        assert!(outline.activate(&current, 2, true).is_none());
        assert_eq!(outline.split.width(), 240.);
    }

    #[test]
    fn empty_and_page_only_servers_start_at_full_width() {
        let mut outline = Outline::default();
        let pages = pages();
        outline.replace(None, &pages);
        assert_eq!(outline.split.width(), 0.);
        assert!(outline.tree.is_none());
        let empty = Arc::new(OutlineSnapshot {
            revision: 2,
            items: vec![],
        });
        let mut outline = Outline::default();
        outline.replace(Some(empty), &pages);
        assert_eq!(outline.split.width(), 0.);
        assert!(outline.tree.unwrap().rows.is_empty());
    }
}
