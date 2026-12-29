//! A single tab stop with independently scrollable, wrapped bookmark rows.

use std::sync::Arc;

use masonry::accesskit::{self, Action, Node, NodeId, Role};
use masonry::core::keyboard::{Key, NamedKey};
use masonry::core::{
    AccessCtx, AccessEvent, BrushIndex, ChildrenIds, CursorIcon, EventCtx, LayoutCtx, MeasureCtx,
    Modifiers, PaintCtx, PointerButton, PointerEvent, PropertiesMut, PropertiesRef, QueryCtx,
    RegisterCtx, StyleProperty, TextEvent, Update, UpdateCtx, Widget, render_text,
};
use masonry::layout::LenReq;
use masonry::parley::style::OverflowWrap;
use masonry::parley::{GenericFamily, Layout};
use vello::Scene;
use vello::kurbo::{Affine, Axis, Point, Rect, Size, Stroke};
use vello::peniko::{Color, Fill};
use xilem::core::{Edit, MessageCtx, MessageResult, Mut, View, ViewMarker};
use xilem::{Pod, ViewCtx};

use super::{FOCUS, MUTED, PreviewState, TEXT, Tree};

pub(super) struct List {
    pub tree: Arc<Tree>,
    pub width: f64,
}

#[derive(Debug)]
pub(super) struct Activate {
    tree: Arc<Tree>,
    index: usize,
    source: bool,
}

fn source_modifier(modifiers: Modifiers) -> bool {
    if cfg!(target_os = "macos") {
        modifiers.meta()
    } else {
        modifiers.ctrl()
    }
}

impl ViewMarker for List {}

impl View<Edit<PreviewState>, (), ViewCtx> for List {
    type Element = Pod<Rows>;
    type ViewState = ();

    fn build(&self, ctx: &mut ViewCtx, _: &mut PreviewState) -> (Self::Element, ()) {
        let rows = Rows::new(self.tree.clone(), self.width);
        (ctx.with_action_widget(|ctx| ctx.create_pod(rows)), ())
    }

    fn rebuild(
        &self,
        prev: &Self,
        _: &mut (),
        _: &mut ViewCtx,
        mut element: Mut<'_, Self::Element>,
        _: &mut PreviewState,
    ) {
        let rows = &mut element.widget;
        if !Arc::ptr_eq(&self.tree, &prev.tree) {
            let same_labels = rows.tree.rows.iter().map(|r| (&r.title, r.depth)).eq(self
                .tree
                .rows
                .iter()
                .map(|r| (&r.title, r.depth)));
            rows.tree = self.tree.clone();
            rows.focus = rows.focus.min(rows.tree.rows.len().saturating_sub(1));
            rows.pressed = None;
            rows.hover = None;
            if !same_labels {
                rows.labels.clear();
                element.ctx.request_layout();
            }
            element.ctx.request_render();
        }
        if self.width != prev.width {
            rows.width = self.width;
            element.ctx.request_layout();
        }
    }

    fn teardown(&self, _: &mut (), ctx: &mut ViewCtx, element: Mut<'_, Self::Element>) {
        ctx.teardown_action_source(element);
    }

    fn message(
        &self,
        _: &mut (),
        message: &mut MessageCtx,
        _: Mut<'_, Self::Element>,
        state: &mut PreviewState,
    ) -> MessageResult<()> {
        let Some(action) = message.take_message::<Activate>() else {
            return MessageResult::Stale;
        };
        if let Some(event) = state
            .outline
            .activate(&action.tree, action.index, action.source)
        {
            let _ = state.tx.send(event);
        }
        MessageResult::Action(())
    }
}

struct Label {
    id: NodeId,
    text: Layout<BrushIndex>,
    origin: Point,
    bounds: Rect,
}

pub(super) struct Rows {
    tree: Arc<Tree>,
    width: f64,
    height: f64,
    labels: Vec<Label>,
    focus: usize,
    pressed: Option<usize>,
    hover: Option<usize>,
    keyboard: bool,
}

impl Rows {
    fn new(tree: Arc<Tree>, width: f64) -> Self {
        Self {
            tree,
            width,
            height: 0.,
            labels: vec![],
            focus: 0,
            pressed: None,
            hover: None,
            keyboard: false,
        }
    }

    fn hit(&self, pos: Point) -> Option<usize> {
        let index = self.labels.partition_point(|row| row.bounds.y1 <= pos.y);
        let label = self.labels.get(index)?;
        (label.bounds.contains(pos) && self.tree.rows[index].target.is_some()).then_some(index)
    }

    fn activate(&self, ctx: &mut EventCtx<'_>, source: bool) {
        if self
            .tree
            .rows
            .get(self.focus)
            .is_some_and(|row| row.target.is_some())
        {
            ctx.submit_action::<Activate>(Activate {
                tree: self.tree.clone(),
                index: self.focus,
                source,
            });
        }
    }

    fn layout_labels(&mut self, ctx: &mut MeasureCtx<'_>) {
        if self.labels.is_empty() || ctx.fonts_changed() {
            let (fonts, layouts) = ctx.text_contexts();
            self.labels = self
                .tree
                .rows
                .iter()
                .map(|row| {
                    let mut builder = layouts.ranged_builder(fonts, &row.title, 1., true);
                    builder.push_default(StyleProperty::FontStack(GenericFamily::SystemUi.into()));
                    builder.push_default(StyleProperty::FontSize(if row.depth == 0 {
                        14.
                    } else {
                        13.
                    }));
                    builder.push_default(StyleProperty::OverflowWrap(OverflowWrap::Anywhere));
                    Label {
                        id: AccessCtx::next_node_id(),
                        text: builder.build(&row.title),
                        origin: Point::ORIGIN,
                        bounds: Rect::ZERO,
                    }
                })
                .collect();
        }

        let mut top = 0.;
        let mut previous_depth = 0;
        for (label, row) in self.labels.iter_mut().zip(&self.tree.rows) {
            let indent = (16. * row.depth as f64).min(self.width * 0.45);
            let x = 18. + indent;
            let inset = if row.depth == 0 { 7. } else { 5. };
            if row.depth == 0 && previous_depth > 0 {
                top += 7.;
            }
            let available = (self.width - x - 20.).max(1.);
            label.text.break_all_lines(Some(available as f32));
            let height = f64::from(label.text.height()).ceil() + inset * 2.;
            label.origin = Point::new(x, top + inset);
            label.bounds = Rect::new(8., top, (self.width - 12.).max(8.), top + height);
            top += height;
            previous_depth = row.depth;
        }
        self.height = top + 20.;
    }
}

impl Widget for Rows {
    type Action = Activate;

    fn on_pointer_event(
        &mut self,
        ctx: &mut EventCtx<'_>,
        _: &mut PropertiesMut<'_>,
        event: &PointerEvent,
    ) {
        match event {
            PointerEvent::Down(event)
                if matches!(event.button, None | Some(PointerButton::Primary)) =>
            {
                let Some(index) = self.hit(ctx.local_position(event.state.position)) else {
                    return;
                };
                self.focus = index;
                self.pressed = Some(index);
                self.keyboard = false;
                ctx.request_focus();
                ctx.capture_pointer();
            }
            PointerEvent::Move(event) => {
                let index = self.hit(ctx.local_position(event.current.position));
                if self.hover == index {
                    return;
                }
                self.hover = index;
            }
            PointerEvent::Up(event) => {
                let Some(index) = self.pressed.take() else {
                    return;
                };
                if self.hit(ctx.local_position(event.state.position)) == Some(index)
                    && self.focus == index
                {
                    self.activate(ctx, source_modifier(event.state.modifiers));
                }
            }
            PointerEvent::Cancel(_) => self.pressed = None,
            _ => return,
        }
        ctx.set_handled();
        ctx.request_render();
    }

    fn on_text_event(
        &mut self,
        ctx: &mut EventCtx<'_>,
        _: &mut PropertiesMut<'_>,
        event: &TextEvent,
    ) {
        if let TextEvent::Keyboard(key) = event
            && key.state.is_down()
        {
            let last = self.labels.len().saturating_sub(1);
            match key.key {
                Key::Named(NamedKey::ArrowDown) => self.focus = (self.focus + 1).min(last),
                Key::Named(NamedKey::ArrowUp) => self.focus = self.focus.saturating_sub(1),
                Key::Named(NamedKey::Home) => self.focus = 0,
                Key::Named(NamedKey::End) => self.focus = last,
                Key::Named(NamedKey::Enter) if !key.repeat => {
                    self.activate(ctx, source_modifier(key.modifiers))
                }
                _ => return,
            }
            self.keyboard = true;
            if let Some(label) = self.labels.get(self.focus) {
                ctx.request_scroll_to(label.bounds);
            }
            ctx.set_handled();
            ctx.request_render();
        }
    }

    fn on_access_event(
        &mut self,
        ctx: &mut EventCtx<'_>,
        _: &mut PropertiesMut<'_>,
        event: &AccessEvent,
    ) {
        if event.action == Action::Click {
            self.activate(ctx, false);
            ctx.set_handled();
        }
    }

    fn update(&mut self, ctx: &mut UpdateCtx<'_>, _: &mut PropertiesMut<'_>, event: &Update) {
        match event {
            Update::HoveredChanged(false) => self.hover = None,
            Update::FocusChanged(focus) => self.keyboard = *focus && self.pressed.is_none(),
            _ => return,
        }
        ctx.request_render();
    }

    fn get_cursor(&self, ctx: &QueryCtx<'_>, pos: Point) -> CursorIcon {
        if self.hit(ctx.to_local(pos)).is_some() {
            CursorIcon::Pointer
        } else {
            CursorIcon::Default
        }
    }

    fn accepts_focus(&self) -> bool {
        true
    }

    fn measure(
        &mut self,
        ctx: &mut MeasureCtx<'_>,
        _: &PropertiesRef<'_>,
        axis: Axis,
        _: LenReq,
        _: Option<f64>,
    ) -> f64 {
        match axis {
            Axis::Horizontal => self.width,
            Axis::Vertical => {
                self.layout_labels(ctx);
                self.height
            }
        }
    }

    fn layout(&mut self, ctx: &mut LayoutCtx<'_>, _: &PropertiesRef<'_>, size: Size) {
        ctx.set_clip_path(size.to_rect());
    }

    fn paint(&mut self, ctx: &mut PaintCtx<'_>, _: &PropertiesRef<'_>, scene: &mut Scene) {
        for (index, (label, row)) in self.labels.iter().zip(&self.tree.rows).enumerate() {
            let shape = label.bounds.to_rounded_rect(5.);
            if self.hover == Some(index) {
                scene.fill(
                    Fill::NonZero,
                    Affine::IDENTITY,
                    Color::from_rgba8(255, 255, 255, 20),
                    None,
                    &shape,
                );
            }
            if ctx.is_focus_target() && self.keyboard && self.focus == index {
                scene.stroke(&Stroke::new(1.5), Affine::IDENTITY, FOCUS, None, &shape);
            }
            let color = if row.target.is_none() {
                Color::from_rgb8(0x95, 0x98, 0x9e)
            } else if row.depth > 0 {
                MUTED
            } else {
                TEXT
            };
            render_text(
                scene,
                Affine::translate(label.origin.to_vec2()),
                &label.text,
                &[color.into()],
                true,
            );
        }
    }

    fn accessibility_role(&self) -> Role {
        Role::Tree
    }

    fn accessibility(&mut self, ctx: &mut AccessCtx<'_>, _: &PropertiesRef<'_>, node: &mut Node) {
        node.set_label("Outline");
        node.add_action(Action::Click);
        for (index, (label, row)) in self.labels.iter().zip(&self.tree.rows).enumerate() {
            let mut child = Node::new(Role::TreeItem);
            child.set_label(row.title.clone());
            child.set_level(row.depth + 1);
            if row.target.is_none() {
                child.set_disabled();
            }
            let Rect { x0, y0, x1, y1 } = label.bounds;
            child.set_bounds(accesskit::Rect { x0, y0, x1, y1 });
            if self.focus == index && ctx.is_focus_target() {
                node.set_active_descendant(label.id);
            }
            node.push_child(label.id);
            ctx.tree_update().nodes.push((label.id, child));
        }
    }

    fn register_children(&mut self, _: &mut RegisterCtx<'_>) {}
    fn children_ids(&self) -> ChildrenIds {
        ChildrenIds::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outline::Row;
    use masonry::core::KeyboardEvent;
    use masonry::core::keyboard::KeyState;
    use masonry::theme::default_property_set;
    use masonry_testing::TestHarness;
    use reflexo::debug_loc::DocumentPosition;
    use tinymist_preview::protocol::OutlineSnapshot;
    use tinymist_viewer::zoom_portal::ZoomPortalWidget;

    #[test]
    fn keyboard_focus_and_activation_are_separate() {
        let rows = [
            "Title",
            "A nested title with many words that must wrap on a narrow display",
        ]
        .into_iter()
        .enumerate()
        .map(|(index, title)| Row {
            title: title.into(),
            depth: index,
            target: Some(DocumentPosition {
                page_no: index + 1,
                x: 24.,
                y: 35.,
            }),
        })
        .collect();
        let tree = Arc::new(Tree {
            snapshot: Arc::new(OutlineSnapshot {
                revision: 1,
                items: vec![],
            }),
            rows,
        });
        let rows = Rows::new(tree.clone(), 155.);
        let portal = ZoomPortalWidget::new(rows.with_auto_id(), 1.);
        let mut harness = TestHarness::create_with_size(
            default_property_set(),
            portal.with_auto_id(),
            Size::new(155., 250.),
        );
        let list = harness.root_widget().children()[0]
            .downcast::<Rows>()
            .unwrap();
        let id = list.id();
        assert!(list.labels[1].origin.x > list.labels[0].origin.x);
        assert!(list.labels[1].bounds.height() > list.labels[0].bounds.height());
        assert_eq!(harness.access_node(id).unwrap().data().role(), Role::Tree);
        harness.focus_on(Some(id));
        let key = |named, modifiers| {
            TextEvent::Keyboard(KeyboardEvent {
                state: KeyState::Down,
                key: Key::Named(named),
                modifiers,
                ..Default::default()
            })
        };
        harness.process_text_event(key(NamedKey::ArrowDown, Modifiers::empty()));
        assert!(harness.pop_action_erased().is_none());
        let primary = if cfg!(target_os = "macos") {
            Modifiers::META
        } else {
            Modifiers::CONTROL
        };
        for modifiers in [Modifiers::empty(), primary] {
            harness.process_text_event(key(NamedKey::Enter, modifiers));
            let (activation, from) = harness.pop_action::<Activate>().unwrap();
            assert_eq!(from, id);
            assert!(Arc::ptr_eq(&activation.tree, &tree));
            assert_eq!(activation.index, 1);
            assert_eq!(activation.source, modifiers == primary);
            assert!(harness.pop_action_erased().is_none());
        }
    }
}
