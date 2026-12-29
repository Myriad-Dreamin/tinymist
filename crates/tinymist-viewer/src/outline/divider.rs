//! The separator stays mounted and owns pointer capture across collapse.

use masonry::accesskit::{Action, ActionData, Node, Orientation, Role};
use masonry::core::keyboard::{Key, NamedKey};
use masonry::core::{
    AccessCtx, AccessEvent, ChildrenIds, CursorIcon, EventCtx, LayoutCtx, MeasureCtx, PaintCtx,
    PointerButton, PointerEvent, PropertiesMut, PropertiesRef, QueryCtx, RegisterCtx, TextEvent,
    Update, UpdateCtx, Widget, WidgetRef, find_widget_under_pointer,
};
use masonry::layout::LenReq;
use vello::Scene;
use vello::kurbo::{Affine, Axis, BezPath, Line, Point, Rect, Size, Stroke};
use vello::peniko::{Color, Fill};
use xilem::core::{Edit, MessageCtx, MessageResult, Mut, View, ViewMarker};
use xilem::{Pod, ViewCtx};

use super::{DEFAULT_VIEWER_INNER_WIDTH, FOCUS, PreviewState, TEXT};

const MIN_WIDTH: f64 = 160.;
const KEY_STEP: f64 = 16.;
const HANDLE: Rect = Rect::new(0., 10., 24., 40.);

pub(super) struct Split {
    pub available: f64,
    preferred: f64,
    visible: Option<bool>,
    dragging: Option<f64>,
}

impl Default for Split {
    fn default() -> Self {
        Self {
            available: DEFAULT_VIEWER_INNER_WIDTH.into(),
            preferred: 240.,
            visible: None,
            dragging: None,
        }
    }
}

impl Split {
    pub fn initial_visibility(&mut self, has_bookmarks: bool) {
        self.visible.get_or_insert(has_bookmarks);
    }

    pub fn maximum(&self) -> f64 {
        (self.available * 0.4).floor()
    }

    pub fn width(&self) -> f64 {
        match self.dragging {
            Some(width) => self.drag_width(width),
            None if self.visible == Some(true) => self.preferred.min(self.maximum()),
            None => 0.,
        }
    }

    fn drag_width(&self, width: f64) -> f64 {
        let max = self.maximum();
        let min = MIN_WIDTH.min(max);
        if width < min * 0.5 {
            0.
        } else {
            width.clamp(min, max)
        }
    }

    fn apply(&mut self, action: Resize) {
        self.dragging = None;
        match action {
            Resize::Preview(width) => self.dragging = Some(width),
            Resize::Cancel => {}
            Resize::Toggle => self.visible = Some(self.visible != Some(true)),
            Resize::Set(width) => {
                let width = self.drag_width(width);
                self.visible = Some(width > 0.);
                if width > 0. {
                    self.preferred = width.max(MIN_WIDTH);
                }
            }
        }
    }
}

#[derive(Debug)]
pub(super) enum Resize {
    Preview(f64),
    Cancel,
    Toggle,
    Set(f64),
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Divider {
    width: f64,
    maximum: f64,
}

impl Divider {
    pub fn new(width: f64, maximum: f64) -> Self {
        Self { width, maximum }
    }

    pub fn left(self) -> f64 {
        (self.width - HANDLE.width() / 2.).max(0.)
    }

    fn step(self, delta: f64) -> Resize {
        if self.width == 0. && delta < 0. {
            Resize::Cancel
        } else {
            Resize::Set((self.width + delta).max(MIN_WIDTH))
        }
    }
}

impl ViewMarker for Divider {}

impl View<Edit<PreviewState>, (), ViewCtx> for Divider {
    type Element = Pod<Separator>;
    type ViewState = ();

    fn build(&self, ctx: &mut ViewCtx, _: &mut PreviewState) -> (Self::Element, ()) {
        (
            ctx.with_action_widget(|ctx| {
                ctx.create_pod(Separator {
                    divider: *self,
                    drag: None,
                })
            }),
            (),
        )
    }

    fn rebuild(
        &self,
        prev: &Self,
        _: &mut (),
        _: &mut ViewCtx,
        mut element: Mut<'_, Self::Element>,
        _: &mut PreviewState,
    ) {
        if self != prev {
            element.widget.divider = *self;
            element.ctx.request_layout();
            element.ctx.request_render();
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
        let Some(resize) = message.take_message::<Resize>() else {
            return MessageResult::Stale;
        };
        state.outline.split.apply(*resize);
        MessageResult::Action(())
    }
}

struct Drag {
    start: f64,
    width: f64,
    handle: bool,
    moved: bool,
}

pub(super) struct Separator {
    divider: Divider,
    drag: Option<Drag>,
}

impl Widget for Separator {
    type Action = Resize;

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
                let pos = ctx.local_position(event.state.position);
                self.drag = Some(Drag {
                    start: pos.x + self.divider.left(),
                    width: self.divider.width,
                    handle: HANDLE.contains(pos),
                    moved: false,
                });
                ctx.request_focus();
                ctx.capture_pointer();
            }
            PointerEvent::Move(event) => {
                let Some(drag) = &mut self.drag else { return };
                let pos = ctx.local_position(event.current.position);
                let delta = pos.x + self.divider.left() - drag.start;
                drag.moved |= delta.abs() > 3.;
                if drag.moved {
                    ctx.submit_action::<Self::Action>(Resize::Preview(drag.width + delta));
                }
            }
            PointerEvent::Up(event) => {
                let Some(drag) = self.drag.take() else { return };
                ctx.release_pointer();
                let pos = ctx.local_position(event.state.position);
                let delta = pos.x + self.divider.left() - drag.start;
                if drag.moved || delta.abs() > 3. {
                    ctx.submit_action::<Self::Action>(Resize::Set(drag.width + delta));
                } else if drag.handle && HANDLE.contains(pos) {
                    ctx.submit_action::<Self::Action>(Resize::Toggle);
                }
            }
            PointerEvent::Cancel(_) if self.drag.take().is_some() => {
                ctx.submit_action::<Self::Action>(Resize::Cancel);
            }
            _ => return,
        }
        ctx.request_paint_only();
        ctx.set_handled();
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
            let resize = match key.key {
                Key::Named(NamedKey::ArrowLeft) => self.divider.step(-KEY_STEP),
                Key::Named(NamedKey::ArrowRight) => self.divider.step(KEY_STEP),
                Key::Named(NamedKey::Enter) if !key.repeat => Resize::Toggle,
                _ => return,
            };
            ctx.submit_action::<Self::Action>(resize);
            ctx.set_handled();
        }
    }

    fn on_access_event(
        &mut self,
        ctx: &mut EventCtx<'_>,
        _: &mut PropertiesMut<'_>,
        event: &AccessEvent,
    ) {
        let resize = match (&event.action, &event.data) {
            (Action::Click, _) => Resize::Toggle,
            (Action::Increment, _) => self.divider.step(KEY_STEP),
            (Action::Decrement, _) => self.divider.step(-KEY_STEP),
            (Action::SetValue, Some(ActionData::NumericValue(n))) if n.is_finite() => {
                Resize::Set(*n)
            }
            _ => return,
        };
        ctx.submit_action::<Self::Action>(resize);
        ctx.set_handled();
    }

    fn update(&mut self, ctx: &mut UpdateCtx<'_>, _: &mut PropertiesMut<'_>, event: &Update) {
        if matches!(event, Update::HoveredChanged(_) | Update::FocusChanged(_)) {
            ctx.request_paint_only();
        }
    }

    fn accepts_focus(&self) -> bool {
        true
    }

    fn find_widget_under_pointer<'c>(
        &'c self,
        ctx: QueryCtx<'c>,
        pos: Point,
    ) -> Option<WidgetRef<'c, dyn Widget>> {
        let local = ctx.to_local(pos);
        if HANDLE.contains(local) || (self.divider.width > 0. && (local.x - 12.).abs() <= 6.) {
            find_widget_under_pointer(self, ctx, pos)
        } else {
            None
        }
    }

    fn get_cursor(&self, ctx: &QueryCtx<'_>, pos: Point) -> CursorIcon {
        if HANDLE.contains(ctx.to_local(pos)) && self.drag.is_none() {
            CursorIcon::Pointer
        } else {
            CursorIcon::ColResize
        }
    }

    fn measure(
        &mut self,
        _: &mut MeasureCtx<'_>,
        _: &PropertiesRef<'_>,
        axis: Axis,
        req: LenReq,
        _: Option<f64>,
    ) -> f64 {
        match (axis, req) {
            (Axis::Horizontal, _) => HANDLE.width(),
            (Axis::Vertical, LenReq::FitContent(space)) if self.divider.width > 0. => space,
            _ => HANDLE.y1,
        }
    }

    fn layout(&mut self, _: &mut LayoutCtx<'_>, _: &PropertiesRef<'_>, _: Size) {}

    fn paint(&mut self, ctx: &mut PaintCtx<'_>, _: &PropertiesRef<'_>, scene: &mut Scene) {
        let height = ctx.content_box_size().height;
        let active = ctx.is_hovered() || ctx.is_focus_target() || self.drag.is_some();
        let rule = if active {
            FOCUS
        } else {
            Color::from_rgb8(0x53, 0x55, 0x5a)
        };
        let expanded = self.divider.width > 0.;
        if expanded {
            scene.stroke(
                &Stroke::new(if active { 2. } else { 1. }),
                Affine::IDENTITY,
                rule,
                None,
                &Line::new((12.5, 0.), (12.5, height)),
            );
            let middle = height * 0.5;
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                Color::from_rgb8(0x83, 0x87, 0x8d),
                None,
                &Rect::new(10., middle - 19., 14., middle + 19.).to_rounded_rect(2.),
            );
        }
        let bg = if active {
            Color::from_rgb8(0x3c, 0x4c, 0x61)
        } else {
            Color::from_rgb8(0x30, 0x32, 0x36)
        };
        let handle = HANDLE.inset(-0.5).to_rounded_rect(if expanded {
            (7., 7., 7., 7.)
        } else {
            (0., 7., 7., 0.)
        });
        scene.fill(Fill::NonZero, Affine::IDENTITY, bg, None, &handle);
        scene.stroke(&Stroke::new(1.), Affine::IDENTITY, rule, None, &handle);
        let sign = if expanded { 1. } else { -1. };
        let mut arrow = BezPath::new();
        arrow.move_to((12. + 2. * sign, 20.5));
        arrow.line_to((12. - 2.5 * sign, 25.));
        arrow.line_to((12. + 2. * sign, 29.5));
        scene.stroke(&Stroke::new(1.8), Affine::IDENTITY, TEXT, None, &arrow);
    }

    fn accessibility_role(&self) -> Role {
        Role::Splitter
    }

    fn accessibility(&mut self, _: &mut AccessCtx<'_>, _: &PropertiesRef<'_>, node: &mut Node) {
        node.set_label("Outline width");
        node.set_orientation(Orientation::Vertical);
        node.set_numeric_value(self.divider.width);
        node.set_min_numeric_value(0.);
        node.set_max_numeric_value(self.divider.maximum);
        node.set_numeric_value_step(KEY_STEP);
        node.set_expanded(self.divider.width > 0.);
        for action in [
            Action::Click,
            Action::Increment,
            Action::Decrement,
            Action::SetValue,
        ] {
            node.add_action(action);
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
    use masonry::core::Widget;
    use masonry::theme::default_property_set;
    use masonry_testing::TestHarness;

    #[test]
    fn collapse_and_window_clamping_preserve_the_preferred_width() {
        let mut split = Split::default();
        split.initial_visibility(true);
        split.apply(Resize::Set(301.));
        split.apply(Resize::Preview(115.));
        assert_eq!(split.width(), MIN_WIDTH);
        split.apply(Resize::Preview(70.));
        assert_eq!(split.width(), 0.);
        split.apply(Resize::Cancel);
        assert_eq!(split.width(), 301.);
        split.apply(Resize::Set(5.));
        split.initial_visibility(true);
        assert_eq!(split.width(), 0.);
        split.available = 600.;
        split.apply(Resize::Toggle);
        assert_eq!(split.width(), 240.);
        split.available = 1200.;
        assert_eq!(split.width(), 301.);
        split.apply(Resize::Set(900.));
        assert_eq!(split.width(), 480.);
    }

    #[test]
    fn edge_handle_is_focusable_and_exposes_the_separator() {
        let widget = Separator {
            divider: Divider::new(0., 320.),
            drag: None,
        };
        let mut harness = TestHarness::create(default_property_set(), widget.with_auto_id());
        let id = harness.root_id();
        harness.press_tab_key(false);
        assert_eq!(harness.focused_widget_id(), Some(id));
        let node = harness.access_node(id).unwrap();
        assert_eq!(node.data().role(), Role::Splitter);
        assert_eq!(node.data().orientation(), Some(Orientation::Vertical));
        assert_eq!(node.data().numeric_value(), Some(0.));
        assert_eq!(node.data().max_numeric_value(), Some(320.));
        harness.process_access_event(masonry::accesskit::ActionRequest {
            action: Action::Click,
            target: id.into(),
            data: None,
        });
        assert!(matches!(
            harness.pop_action::<Resize>(),
            Some((Resize::Toggle, _))
        ));
    }
}
