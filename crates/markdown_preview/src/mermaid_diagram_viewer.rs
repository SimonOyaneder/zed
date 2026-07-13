use std::sync::Arc;
use std::time::Duration;

use gpui::{
    Action, AnyElement, App, Bounds, Context, DismissEvent, DispatchPhase, Element, ElementId,
    Entity, EventEmitter, FocusHandle, Focusable, GlobalElementId, ImageSource, InspectorElementId,
    InteractiveElement, IntoElement, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, PinchEvent, Pixels, Point, Render, RenderImage,
    SMOOTH_SVG_SCALE_FACTOR, ScrollWheelEvent, Size, Style, Styled, Task, Window, div, img, point,
    px, size,
};
use markdown::MermaidDiagramImage;
use ui::{IconButton, Tooltip, prelude::*};
use util::ResultExt as _;

use crate::{Close, FitToView, ResetZoom, ZoomIn, ZoomOut};

const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 20.0;
const ZOOM_STEP: f32 = 1.1;
const SCROLL_LINE_MULTIPLIER: f32 = 20.0;
const SHARPEN_DEBOUNCE: Duration = Duration::from_millis(150);
/// Cap on the largest dimension of re-rasterized diagrams, in device pixels,
/// to bound texture memory. Beyond this the bitmap is scaled instead.
const MAX_SHARPENED_DIMENSION: f32 = 4096.0;
/// A press-and-release that moves less than this is treated as a click
/// (dismissing the viewer when outside the diagram) rather than a pan.
const CLICK_MAX_DRAG_DISTANCE: f64 = 4.0;

/// An active mouse press on the viewer, tracked from press to release.
struct DragState {
    button: MouseButton,
    down_position: Point<Pixels>,
    last_position: Point<Pixels>,
    /// Whether the press landed on the diagram itself, as opposed to the
    /// backdrop. Captured at press time because the diagram moves as it pans.
    started_on_diagram: bool,
    /// Whether the press has moved beyond the click threshold, which
    /// disqualifies it from being treated as a click on release.
    moved: bool,
}

/// A zoomable, pannable viewer for a rendered mermaid diagram, shown as an
/// overlay on top of the markdown preview.
///
/// The diagram arrives rasterized at its base scale. To keep it sharp while
/// zooming in, the viewer re-rasterizes the diagram's SVG at the current zoom
/// level in the background, debounced so rapid zooming doesn't pile up work.
pub struct MermaidDiagramViewer {
    diagram: MermaidDiagramImage,
    natural_size: Size<Pixels>,
    sharpened_image: Option<Arc<RenderImage>>,
    sharpened_scale: f32,
    sharpen_task: Option<Task<()>>,
    focus_handle: FocusHandle,
    zoom_level: f32,
    pan_offset: Point<Pixels>,
    drag: Option<DragState>,
    container_bounds: Option<Bounds<Pixels>>,
}

impl MermaidDiagramViewer {
    pub fn new(diagram: MermaidDiagramImage, cx: &mut Context<Self>) -> Self {
        let natural_size = diagram.image.render_size(0);

        cx.on_release(|this, cx| {
            if let Some(image) = this.sharpened_image.take() {
                cx.drop_image(image, None);
            }
        })
        .detach();

        Self {
            natural_size,
            sharpened_image: None,
            sharpened_scale: diagram.scale,
            sharpen_task: None,
            diagram,
            focus_handle: cx.focus_handle(),
            zoom_level: 1.0,
            pan_offset: Point::default(),
            drag: None,
            container_bounds: None,
        }
    }

    fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    fn is_panning(&self) -> bool {
        self.drag
            .as_ref()
            .is_some_and(|drag| drag.started_on_diagram || drag.moved)
    }

    fn display_image(&self) -> Arc<RenderImage> {
        self.sharpened_image
            .clone()
            .unwrap_or_else(|| self.diagram.image.clone())
    }

    fn exceeds_click_threshold(from: Point<Pixels>, to: Point<Pixels>) -> bool {
        (to - from).magnitude() > CLICK_MAX_DRAG_DISTANCE
    }

    fn zoom_in(&mut self, _: &ZoomIn, _window: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(self.zoom_level * ZOOM_STEP, None, cx);
    }

    fn zoom_out(&mut self, _: &ZoomOut, _window: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(self.zoom_level / ZOOM_STEP, None, cx);
    }

    fn reset_zoom(&mut self, _: &ResetZoom, _window: &mut Window, cx: &mut Context<Self>) {
        self.pan_offset = Point::default();
        self.set_zoom(1.0, None, cx);
        cx.notify();
    }

    fn fit_to_view(&mut self, _: &FitToView, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(bounds) = self.container_bounds {
            self.pan_offset = Point::default();
            self.set_zoom(
                Self::compute_fit_to_view_zoom(bounds, self.natural_size),
                None,
                cx,
            );
            cx.notify();
        }
    }

    fn close(&mut self, _: &Close, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn compute_fit_to_view_zoom(
        container_bounds: Bounds<Pixels>,
        natural_size: Size<Pixels>,
    ) -> f32 {
        let container_width: f32 = container_bounds.size.width.into();
        let container_height: f32 = container_bounds.size.height.into();
        let natural_width: f32 = natural_size.width.into();
        let natural_height: f32 = natural_size.height.into();
        if natural_width <= 0.0 || natural_height <= 0.0 {
            return 1.0;
        }
        let scale_x = container_width / natural_width;
        let scale_y = container_height / natural_height;
        scale_x.min(scale_y).min(1.0)
    }

    /// The bounds of the diagram as currently displayed, in window coordinates.
    fn diagram_bounds(&self) -> Option<Bounds<Pixels>> {
        let bounds = self.container_bounds?;
        let scaled_width = px(f32::from(self.natural_size.width) * self.zoom_level);
        let scaled_height = px(f32::from(self.natural_size.height) * self.zoom_level);
        let left =
            bounds.origin.x + bounds.size.width / 2.0 - scaled_width / 2.0 + self.pan_offset.x;
        let top =
            bounds.origin.y + bounds.size.height / 2.0 - scaled_height / 2.0 + self.pan_offset.y;
        Some(Bounds::new(
            point(left, top),
            size(scaled_width, scaled_height),
        ))
    }

    fn set_zoom(
        &mut self,
        new_zoom: f32,
        zoom_center: Option<Point<Pixels>>,
        cx: &mut Context<Self>,
    ) {
        let old_zoom = self.zoom_level;
        self.zoom_level = new_zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        if self.zoom_level == old_zoom {
            return;
        }

        if let Some((center, bounds)) = zoom_center.zip(self.container_bounds) {
            let relative_center = point(
                center.x - bounds.origin.x - bounds.size.width / 2.0,
                center.y - bounds.origin.y - bounds.size.height / 2.0,
            );

            let mouse_offset_from_image = relative_center - self.pan_offset;

            let zoom_ratio = self.zoom_level / old_zoom;

            self.pan_offset += mouse_offset_from_image * (1.0 - zoom_ratio);
        }

        self.schedule_sharpen(cx);
        cx.notify();
    }

    /// Re-rasterize the diagram's SVG at the current zoom level so it stays
    /// sharp, once zooming settles.
    fn schedule_sharpen(&mut self, cx: &mut Context<Self>) {
        let natural_width: f32 = self.natural_size.width.into();
        let natural_height: f32 = self.natural_size.height.into();
        let max_natural_dimension = natural_width.max(natural_height);
        if max_natural_dimension <= 0.0 {
            return;
        }

        // The SVG renderer rasterizes at a multiple of the requested scale for
        // smoothing, so account for that when capping the texture size.
        let max_scale = MAX_SHARPENED_DIMENSION * self.diagram.scale
            / (SMOOTH_SVG_SCALE_FACTOR * max_natural_dimension);
        let target_scale = (self.zoom_level * self.diagram.scale).min(max_scale);
        if target_scale <= self.sharpened_scale {
            self.sharpen_task = None;
            return;
        }

        let svg = self.diagram.svg.clone();
        let svg_renderer = cx.svg_renderer();
        self.sharpen_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SHARPEN_DEBOUNCE).await;
            let Some(image) = cx
                .background_spawn(async move {
                    svg_renderer
                        .render_single_frame(svg.as_bytes(), target_scale)
                        .map_err(|error| anyhow::anyhow!("{error}"))
                })
                .await
                .log_err()
            else {
                return;
            };
            this.update(cx, |this, cx| {
                if let Some(old_image) = this.sharpened_image.replace(image) {
                    cx.drop_image(old_image, None);
                }
                this.sharpened_scale = target_scale;
                cx.notify();
            })
            .ok();
        }));
    }

    fn handle_scroll_wheel(
        &mut self,
        event: &ScrollWheelEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta = event.delta.pixel_delta(px(SCROLL_LINE_MULTIPLIER));
        if event.modifiers.control || event.modifiers.platform {
            let delta: f32 = delta.y.into();
            let zoom_factor = if delta > 0.0 {
                1.0 + delta.abs() * 0.01
            } else {
                1.0 / (1.0 + delta.abs() * 0.01)
            };
            self.set_zoom(self.zoom_level * zoom_factor, Some(event.position), cx);
        } else {
            self.pan_offset += delta;
            cx.notify();
        }
    }

    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button == MouseButton::Left || event.button == MouseButton::Middle {
            self.drag = Some(DragState {
                button: event.button,
                down_position: event.position,
                last_position: event.position,
                started_on_diagram: self
                    .diagram_bounds()
                    .is_some_and(|bounds| bounds.contains(&event.position)),
                moved: false,
            });
            cx.notify();
        }
    }

    /// Ends the active drag on mouse release, wherever the release happens.
    /// A release that never moved and started on the backdrop dismisses the
    /// viewer, like clicking outside a modal.
    fn finish_drag(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        let Some(drag) = self.drag.take() else {
            return;
        };

        if drag.button == MouseButton::Left
            && !drag.moved
            && !Self::exceeds_click_threshold(drag.down_position, event.position)
            && !drag.started_on_diagram
        {
            cx.emit(DismissEvent);
            return;
        }

        cx.notify();
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = &mut self.drag else {
            return;
        };
        self.pan_offset += event.position - drag.last_position;
        drag.last_position = event.position;
        if !drag.moved && Self::exceeds_click_threshold(drag.down_position, event.position) {
            drag.moved = true;
        }
        cx.notify();
    }

    fn handle_pinch(&mut self, event: &PinchEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let zoom_factor = 1.0 + event.delta;
        self.set_zoom(self.zoom_level * zoom_factor, Some(event.position), cx);
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let zoom_percentage = format!("{:.0}%", self.zoom_level * 100.0);
        let focus_handle = self.focus_handle.clone();

        div()
            .absolute()
            .bottom_4()
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(
                h_flex()
                    .gap_0p5()
                    .px_1()
                    .py_0p5()
                    .rounded_lg()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .bg(cx.theme().colors().elevated_surface_background)
                    .shadow_md()
                    .occlude()
                    .child(toolbar_button(
                        "diagram-zoom-out",
                        IconName::Dash,
                        "Zoom Out",
                        ZoomOut,
                        focus_handle.clone(),
                    ))
                    .child(
                        Button::new("diagram-zoom-level", zoom_percentage)
                            .label_size(LabelSize::Small)
                            .tooltip(|_window, cx| {
                                Tooltip::for_action("Reset Zoom", &ResetZoom, cx)
                            })
                            .on_click({
                                let focus_handle = focus_handle.clone();
                                move |_event, window, cx| {
                                    focus_handle.dispatch_action(&ResetZoom, window, cx);
                                }
                            }),
                    )
                    .child(toolbar_button(
                        "diagram-zoom-in",
                        IconName::Plus,
                        "Zoom In",
                        ZoomIn,
                        focus_handle.clone(),
                    ))
                    .child(toolbar_button(
                        "diagram-fit-to-view",
                        IconName::Maximize,
                        "Fit to View",
                        FitToView,
                        focus_handle.clone(),
                    ))
                    .child(toolbar_button(
                        "diagram-viewer-close",
                        IconName::Close,
                        "Close",
                        Close,
                        focus_handle,
                    )),
            )
    }
}

fn toolbar_button(
    id: &'static str,
    icon: IconName,
    label: &'static str,
    action: impl Action,
    focus_handle: FocusHandle,
) -> impl IntoElement {
    let tooltip_action = action.boxed_clone();
    IconButton::new(id, icon)
        .icon_size(IconSize::Small)
        .tooltip(move |_window, cx| Tooltip::for_action(label, tooltip_action.as_ref(), cx))
        .on_click(move |_event, window, cx| {
            focus_handle.dispatch_action(&action, window, cx);
        })
}

impl EventEmitter<DismissEvent> for MermaidDiagramViewer {}

impl Focusable for MermaidDiagramViewer {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for MermaidDiagramViewer {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .track_focus(&self.focus_handle(cx))
            .key_context("MermaidDiagramViewer")
            .on_action(cx.listener(Self::zoom_in))
            .on_action(cx.listener(Self::zoom_out))
            .on_action(cx.listener(Self::reset_zoom))
            .on_action(cx.listener(Self::fit_to_view))
            .on_action(cx.listener(Self::close))
            .size_full()
            .relative()
            .bg(cx.theme().colors().surface_background)
            .child(
                div()
                    .id("mermaid-diagram-viewer-content")
                    .size_full()
                    .overflow_hidden()
                    .when(self.is_panning(), |this| {
                        this.cursor(gpui::CursorStyle::ClosedHand)
                    })
                    .on_scroll_wheel(cx.listener(Self::handle_scroll_wheel))
                    .on_pinch(cx.listener(Self::handle_pinch))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::handle_mouse_down))
                    .on_mouse_down(MouseButton::Middle, cx.listener(Self::handle_mouse_down))
                    .on_mouse_move(cx.listener(Self::handle_mouse_move))
                    .child(MermaidDiagramContentElement::new(cx.entity())),
            )
            .child(self.render_toolbar(cx))
    }
}

struct MermaidDiagramContentElement {
    viewer: Entity<MermaidDiagramViewer>,
}

impl MermaidDiagramContentElement {
    fn new(viewer: Entity<MermaidDiagramViewer>) -> Self {
        Self { viewer }
    }
}

impl IntoElement for MermaidDiagramContentElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for MermaidDiagramContentElement {
    type RequestLayoutState = ();
    type PrepaintState = Option<(AnyElement, bool)>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (
            window.request_layout(
                Style {
                    size: Size::full(),
                    ..Default::default()
                },
                [],
                cx,
            ),
            (),
        )
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let viewer = self.viewer.read(cx);
        let image = viewer.display_image();
        let natural_size = viewer.natural_size;

        let first_layout = viewer.container_bounds.is_none();
        let initial_zoom_level = first_layout
            .then(|| MermaidDiagramViewer::compute_fit_to_view_zoom(bounds, natural_size));

        let is_dragging = viewer.is_dragging();
        let is_panning = viewer.is_panning();
        let border_color = cx.theme().colors().border_variant;

        let diagram_bounds = self.viewer.update(cx, |viewer, _| {
            viewer.container_bounds = Some(bounds);
            if let Some(initial_zoom_level) = initial_zoom_level {
                viewer.zoom_level = initial_zoom_level;
            }
            viewer.diagram_bounds()
        })?;
        let local_origin = diagram_bounds.origin - bounds.origin;

        let mut diagram_content = div()
            .relative()
            .size_full()
            .child(
                div()
                    .absolute()
                    .left(local_origin.x)
                    .top(local_origin.y)
                    .w(diagram_bounds.size.width)
                    .h(diagram_bounds.size.height)
                    .border_1()
                    .border_color(border_color)
                    .cursor(if is_panning {
                        gpui::CursorStyle::ClosedHand
                    } else {
                        gpui::CursorStyle::OpenHand
                    })
                    .child(img(ImageSource::Render(image)).size_full()),
            )
            .into_any_element();

        diagram_content.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
        Some((diagram_content, is_dragging))
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some((mut element, is_dragging)) = prepaint.take() else {
            return;
        };

        if is_dragging {
            let viewer = self.viewer.downgrade();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
                if phase == DispatchPhase::Bubble
                    && let Some(entity) = viewer.upgrade()
                {
                    entity.update(cx, |this, cx| this.finish_drag(event, cx));
                }
            });
        }

        element.paint(window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Modifiers, MouseDownEvent, MouseUpEvent, TestAppContext};
    use std::cell::Cell;
    use std::rc::Rc;

    fn ensure_theme_initialized(cx: &mut TestAppContext) {
        cx.update(|cx| {
            if !cx.has_global::<settings::SettingsStore>() {
                settings::init(cx);
            }
            if !cx.has_global::<theme::GlobalTheme>() {
                theme_settings::init(theme::LoadThemes::JustBase, cx);
            }
        });
    }

    fn test_diagram(cx: &mut TestAppContext) -> MermaidDiagramImage {
        let image = cx.update(|cx| {
            cx.svg_renderer()
                .render_single_frame(
                    br#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="50"></svg>"#,
                    1.0,
                )
                .unwrap()
        });
        MermaidDiagramImage {
            image,
            svg: "".into(),
            scale: 1.0,
        }
    }

    fn build_viewer(
        cx: &mut TestAppContext,
    ) -> (
        Entity<MermaidDiagramViewer>,
        &mut gpui::VisualTestContext,
        Rc<Cell<bool>>,
    ) {
        ensure_theme_initialized(cx);
        let diagram = test_diagram(cx);
        let (viewer, cx) = cx.add_window_view(|_, cx| MermaidDiagramViewer::new(diagram, cx));
        cx.run_until_parked();

        let dismissed = Rc::new(Cell::new(false));
        viewer.update(cx, |_, cx| {
            let entity = cx.entity();
            cx.subscribe(&entity, {
                let dismissed = dismissed.clone();
                move |_, _, _: &DismissEvent, _| dismissed.set(true)
            })
            .detach();
        });

        // Fix the container bounds so the diagram's position is deterministic
        // regardless of the test window size. The 100x50 diagram is centered.
        viewer.update(cx, |viewer, _| {
            viewer.container_bounds =
                Some(Bounds::new(point(px(0.), px(0.)), size(px(800.), px(600.))));
        });

        (viewer, cx, dismissed)
    }

    fn mouse_down(position: Point<Pixels>) -> MouseDownEvent {
        MouseDownEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        }
    }

    fn mouse_up(position: Point<Pixels>) -> MouseUpEvent {
        MouseUpEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::default(),
            click_count: 1,
        }
    }

    #[gpui::test]
    fn test_click_on_backdrop_dismisses_viewer(cx: &mut TestAppContext) {
        let (viewer, cx, dismissed) = build_viewer(cx);

        let backdrop_position = point(px(10.), px(10.));
        viewer.update_in(cx, |viewer, window, cx| {
            viewer.handle_mouse_down(&mouse_down(backdrop_position), window, cx);
            viewer.finish_drag(&mouse_up(backdrop_position), cx);
        });
        cx.run_until_parked();

        assert!(dismissed.get());
    }

    #[gpui::test]
    fn test_click_on_diagram_does_not_dismiss_viewer(cx: &mut TestAppContext) {
        let (viewer, cx, dismissed) = build_viewer(cx);

        let diagram_center = point(px(400.), px(300.));
        viewer.update_in(cx, |viewer, window, cx| {
            assert!(
                viewer
                    .diagram_bounds()
                    .is_some_and(|bounds| bounds.contains(&diagram_center))
            );
            viewer.handle_mouse_down(&mouse_down(diagram_center), window, cx);
            viewer.finish_drag(&mouse_up(diagram_center), cx);
            assert!(viewer.drag.is_none());
        });
        cx.run_until_parked();

        assert!(!dismissed.get());
    }

    #[gpui::test]
    fn test_panning_from_backdrop_does_not_dismiss_viewer(cx: &mut TestAppContext) {
        let (viewer, cx, dismissed) = build_viewer(cx);

        let start = point(px(10.), px(10.));
        let end = point(px(60.), px(60.));
        viewer.update_in(cx, |viewer, window, cx| {
            viewer.handle_mouse_down(&mouse_down(start), window, cx);
            viewer.handle_mouse_move(
                &MouseMoveEvent {
                    position: end,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Modifiers::default(),
                },
                window,
                cx,
            );
            assert_eq!(viewer.pan_offset, point(px(50.), px(50.)));
            viewer.finish_drag(&mouse_up(end), cx);
        });
        cx.run_until_parked();

        assert!(!dismissed.get());
    }

    #[gpui::test]
    fn test_set_zoom_clamps_zoom_level(cx: &mut TestAppContext) {
        let (viewer, cx, _dismissed) = build_viewer(cx);

        viewer.update(cx, |viewer, cx| {
            viewer.set_zoom(1000.0, None, cx);
            assert_eq!(viewer.zoom_level, MAX_ZOOM);
            viewer.set_zoom(0.0001, None, cx);
            assert_eq!(viewer.zoom_level, MIN_ZOOM);
        });
    }

    #[test]
    fn test_fit_to_view_zoom_never_upscales() {
        let container = Bounds::new(point(px(0.), px(0.)), size(px(800.), px(600.)));
        let small_diagram = size(px(100.), px(50.));
        assert_eq!(
            MermaidDiagramViewer::compute_fit_to_view_zoom(container, small_diagram),
            1.0
        );

        let wide_diagram = size(px(1600.), px(600.));
        assert_eq!(
            MermaidDiagramViewer::compute_fit_to_view_zoom(container, wide_diagram),
            0.5
        );
    }
}
