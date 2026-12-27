//! Zoomable viewer for one Mermaid diagram.

use std::sync::Arc;

use gpui_kit::component::button::Button;
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::{ActiveTheme as _, WindowExt as _};
use gpui_kit::{
    App, AppContext as _, Bounds, Context, Corners, DevicePixels, Entity, InteractiveElement as _,
    IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement as _, Pixels, Point,
    Render, RenderImage, ScrollEvent, Size, Styled as _, Task, TestSupportExt as _, Window, canvas,
    div, point, px, size,
};

use crate::i18n::t;
use crate::mermaid::{DiagramDocument, RESIZE_SETTLE, raster_size};

const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 8.;

/// Scale and top-left corner of the diagram, relative to the viewer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct View {
    pub(crate) zoom: f32,
    pub(crate) origin: Point<Pixels>,
}

impl View {
    /// Centers the diagram, shrinking it when it does not fit.
    fn fit(natural: Size<Pixels>, viewport: Size<Pixels>) -> Self {
        let zoom = (viewport.width / natural.width)
            .min(viewport.height / natural.height)
            .clamp(MIN_ZOOM, 1.);
        Self {
            zoom,
            origin: point(
                (viewport.width - natural.width * zoom) / 2.,
                (viewport.height - natural.height * zoom) / 2.,
            ),
        }
    }

    /// Zooms while keeping the diagram point under `anchor` in place.
    fn zoomed(self, factor: f32, anchor: Point<Pixels>) -> Self {
        let zoom = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        let ratio = zoom / self.zoom;
        Self {
            zoom,
            origin: point(
                anchor.x - (anchor.x - self.origin.x) * ratio,
                anchor.y - (anchor.y - self.origin.y) * ratio,
            ),
        }
    }
}

pub(crate) struct MermaidViewer {
    document: Arc<DiagramDocument>,
    /// `None` follows the fitted view, including across window resizes.
    view: Option<View>,
    bounds: Bounds<Pixels>,
    /// Pointer position and diagram origin when the drag started.
    drag: Option<(Point<Pixels>, Point<Pixels>)>,
    image: Option<(Size<DevicePixels>, Arc<RenderImage>)>,
    wanted: Option<Size<DevicePixels>>,
    raster_task: Option<Task<()>>,
}

pub(crate) fn open(
    document: Arc<DiagramDocument>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<MermaidViewer> {
    let viewer = cx.new(|cx| MermaidViewer::new(document, cx));
    let content = viewer.clone();
    window.open_dialog(cx, move |dialog, window, _| {
        let viewport = window.viewport_size();
        let fit = content.clone();
        dialog
            .title(t("mermaid.viewer_title"))
            .w(viewport.width * 0.9)
            .margin_top(viewport.height * 0.05)
            .child(div().h(viewport.height * 0.7).child(content.clone()))
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("mermaid-viewer-fit")
                            .label(t("mermaid.fit"))
                            .on_click(move |_, _, cx| {
                                fit.update(cx, |viewer, cx| {
                                    viewer.view = None;
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Button::new("mermaid-viewer-close")
                            .label(t("common.close"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
    });
    viewer
}

impl MermaidViewer {
    fn new(document: Arc<DiagramDocument>, cx: &mut Context<Self>) -> Self {
        cx.on_release(|this, cx| {
            if let Some((_, image)) = this.image.take() {
                cx.drop_image(image, None);
            }
        })
        .detach();
        Self {
            document,
            view: None,
            bounds: Bounds::default(),
            drag: None,
            image: None,
            wanted: None,
            raster_task: None,
        }
    }

    fn natural(&self) -> Size<Pixels> {
        size(px(self.document.width), px(self.document.height))
    }

    pub(crate) fn current_view(&self) -> View {
        self.view
            .unwrap_or_else(|| View::fit(self.natural(), self.bounds.size))
    }

    fn on_scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let delta = f32::from(event.delta.pixel_delta(window.line_height()).y);
        let anchor = event.position - self.bounds.origin;
        self.view = Some(self.current_view().zoomed((delta * 0.0025).exp(), anchor));
        cx.stop_propagation();
        cx.notify();
    }

    fn on_mouse_down(&mut self, event: &MouseDownEvent, _: &mut Window, _: &mut Context<Self>) {
        self.drag = Some((event.position, self.current_view().origin));
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some((start, origin)) = self.drag else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.drag = None;
            return;
        }
        self.view = Some(View {
            zoom: self.current_view().zoom,
            origin: origin + (event.position - start),
        });
        cx.notify();
    }

    /// Records the laid-out bounds, schedules a sharp image and returns what to paint.
    fn prepare(
        &mut self,
        bounds: Bounds<Pixels>,
        scale: f32,
        cx: &mut Context<Self>,
    ) -> Option<(Bounds<Pixels>, Arc<RenderImage>)> {
        self.bounds = bounds;
        let view = self.current_view();
        let target = raster_size(&self.document, self.document.width * view.zoom, scale);
        let drawn = self.image.as_ref().map(|(size, _)| *size);
        if drawn != Some(target) && self.wanted != Some(target) {
            self.wanted = Some(target);
            let (document, renderer) = (self.document.clone(), cx.svg_renderer());
            self.raster_task = Some(cx.spawn(async move |this, cx| {
                if drawn.is_some() {
                    cx.background_executor().timer(RESIZE_SETTLE).await;
                }
                let image = cx
                    .background_spawn(async move { document.rasterize(&renderer, target) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if let Some(image) = image {
                        if let Some((_, old)) = this.image.replace((target, image)) {
                            cx.drop_image(old, None);
                        }
                        this.wanted = None;
                        cx.notify();
                    }
                });
            }));
        }
        let image = self.image.as_ref()?.1.clone();
        let natural = self.natural();
        Some((
            Bounds::new(
                bounds.origin + view.origin,
                size(natural.width * view.zoom, natural.height * view.zoom),
            ),
            image,
        ))
    }
}

impl Render for MermaidViewer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewer: Entity<Self> = cx.entity();
        div()
            .id("mermaid-viewer")
            .test_support()
            .size_full()
            .overflow_hidden()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(cx.theme().border)
            .cursor_grab()
            .on_scroll(cx.listener(Self::on_scroll))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.drag = None),
            )
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let scale = window.scale_factor();
                        viewer.update(cx, |viewer, cx| viewer.prepare(bounds, scale, cx))
                    },
                    |bounds, prepared, window, _| {
                        if let Some((target, image)) = prepared {
                            window.with_content_mask(
                                Some(gpui_kit::ContentMask { bounds }),
                                |window| {
                                    let _ = window.paint_image(
                                        target,
                                        target,
                                        Corners::default(),
                                        image,
                                        0,
                                        false,
                                    );
                                },
                            );
                        }
                    },
                )
                .size_full(),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fitting_centers_and_never_enlarges() {
        let viewport = size(px(400.), px(300.));
        let small = View::fit(size(px(100.), px(100.)), viewport);
        assert_eq!(small.zoom, 1.);
        assert_eq!(small.origin, point(px(150.), px(100.)));
        let wide = View::fit(size(px(800.), px(100.)), viewport);
        assert_eq!(wide.zoom, 0.5);
        assert_eq!(wide.origin, point(px(0.), px(125.)));
    }

    #[test]
    fn zooming_keeps_the_anchor_and_respects_limits() {
        let view = View {
            zoom: 1.,
            origin: point(px(10.), px(20.)),
        };
        let anchor = point(px(110.), px(70.));
        let zoomed = view.zoomed(2., anchor);
        assert_eq!(zoomed.zoom, 2.);
        assert_eq!(zoomed.origin, point(px(-90.), px(-30.)));
        assert_eq!(view.zoomed(100., anchor).zoom, MAX_ZOOM);
        assert_eq!(view.zoomed(0.001, anchor).zoom, MIN_ZOOM);
    }
}
