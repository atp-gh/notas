//! Mermaid diagrams in the Markdown preview: block plugin, per-note diagram state and element.

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::Button;
use gpui_kit::component::text::{
    MarkdownNode, MarkdownParseContext, MarkdownPlugin, RenderedText, TextViewState,
    markdown_ast as mdast,
};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, AvailableSpace, Bounds, Context, Corners, DevicePixels,
    Element, ElementId, Entity, GlobalElementId, InspectorElementId, InteractiveElement as _,
    IntoElement, LayoutId, MouseButton, ParentElement as _, ParsedSvg, Pixels, RenderImage,
    SharedString, Size, Style, Styled as _, SvgRenderer, SvgSize, Task, WeakEntity, Window, div,
    prelude::FluentBuilder as _, px, size,
};
use merman::OperationControl;

use crate::i18n::t;
use crate::mermaid_engine::{Appearance, DiagramError, DiagramErrorKind, guard_panics, render_svg};

const NODE_NAME: &str = "mermaid";
const SLOW_RENDER: Duration = Duration::from_millis(200);
pub(crate) const RESIZE_SETTLE: Duration = Duration::from_millis(150);
const MAX_IMAGE_PIXELS: f32 = 16_000_000.;
const MAX_IMAGE_EDGE: f32 = 8192.;
const MAX_NOTE_IMAGE_BYTES: usize = 64 * 1024 * 1024;
const CHINESE_FONTS: [&str; 4] = [
    "Noto Sans CJK SC",
    "Source Han Sans SC",
    "Noto Sans SC",
    "WenQuanYi Micro Hei",
];

/// A laid-out diagram that can be rasterized at any size.
pub(crate) struct DiagramDocument {
    parsed: ParsedSvg,
    pub(crate) width: f32,
    pub(crate) height: f32,
}

impl DiagramDocument {
    pub(crate) fn rasterize(
        &self,
        renderer: &SvgRenderer,
        size: Size<DevicePixels>,
    ) -> Option<Arc<RenderImage>> {
        guard_panics(|| {
            renderer
                .render_parsed(&self.parsed, SvgSize::ExactSize(size))
                .map_err(|error| DiagramError::new(DiagramErrorKind::Internal, error.to_string()))
        })
        .ok()
    }
}

/// Device-pixel size for drawing at `width` logical pixels, within the image limits.
pub(crate) fn raster_size(
    document: &DiagramDocument,
    width: f32,
    scale: f32,
) -> Size<DevicePixels> {
    let mut w = (width * scale).max(1.);
    let mut h = (w * document.height / document.width).max(1.);
    let limit = (MAX_IMAGE_PIXELS / (w * h))
        .sqrt()
        .min(MAX_IMAGE_EDGE / w)
        .min(MAX_IMAGE_EDGE / h)
        .min(1.);
    w *= limit;
    h *= limit;
    size(
        DevicePixels((w.round() as i32).max(1)),
        DevicePixels((h.round() as i32).max(1)),
    )
}

fn image_bytes(image: &RenderImage) -> usize {
    image.as_bytes(0).map_or(0, <[u8]>::len)
}

fn chinese_font(cx: &App) -> Option<&'static str> {
    static FONT: OnceLock<Option<&'static str>> = OnceLock::new();
    *FONT.get_or_init(|| {
        let installed = cx.text_system().all_font_names();
        CHINESE_FONTS
            .into_iter()
            .find(|name| installed.iter().any(|installed| installed == name))
    })
}

/// Whether `note` still has a fenced block holding exactly `diagram`, ignoring indentation,
/// quote markers and blank lines.
fn note_contains_diagram(note: &str, diagram: &str) -> bool {
    const MARGIN: [char; 3] = [' ', '\t', '>'];
    fn lines(text: &str) -> impl Iterator<Item = &str> {
        text.lines()
            .map(|line| line.trim_start_matches(MARGIN).trim_end())
            .filter(|line| !line.is_empty())
    }
    let Some(first) = lines(diagram).next() else {
        return false;
    };
    note.match_indices(first).any(|(at, _)| {
        let line_start = note[..at].rfind('\n').map_or(0, |newline| newline + 1);
        if !note[line_start..at].trim_start_matches(MARGIN).is_empty() {
            return false;
        }
        let mut found = lines(&note[at..]);
        lines(diagram).all(|wanted| found.next() == Some(wanted))
            && found
                .next()
                .is_none_or(|line| line.starts_with("```") || line.starts_with("~~~"))
    })
}

/// Whether a `mermaid` fence opens at `offset`.
fn fence_opens_at(note: &str, offset: usize) -> bool {
    let Some(text) = note.get(offset..) else {
        return false;
    };
    let line = text.lines().next().unwrap_or_default().trim_start();
    let info = line.trim_start_matches(['`', '~']);
    line.len() - info.len() >= 3
        && info
            .split_whitespace()
            .next()
            .is_some_and(|language| language.eq_ignore_ascii_case(NODE_NAME))
}

#[derive(Default)]
struct Entry {
    document: Option<Arc<DiagramDocument>>,
    error: Option<DiagramError>,
    rendered_for: Option<Appearance>,
    /// Source of the last good diagram shown while this source has none.
    fallback: Option<SharedString>,
    slow: bool,
    _slow_timer: Option<Task<()>>,
    image: Option<Arc<RenderImage>>,
    /// Document and size the image was drawn from.
    image_key: Option<(usize, Size<DevicePixels>)>,
    wanted_key: Option<(usize, Size<DevicePixels>)>,
    raster_task: Option<Task<()>>,
    last_frame: u64,
}

struct Running {
    source: SharedString,
    control: OperationControl,
    _task: Task<()>,
}

struct BlockView {
    /// Source key and document of the diagram to draw.
    diagram: Option<(SharedString, Arc<DiagramDocument>)>,
    error: Option<DiagramError>,
    slow: bool,
}

/// Diagrams, pending work and rasterized images of one open note.
pub(crate) struct MermaidState {
    preview: WeakEntity<TextViewState>,
    svg_renderer: SvgRenderer,
    font_family: Option<&'static str>,
    appearance: Appearance,
    note: Option<RenderedText>,
    entries: HashMap<SharedString, Entry>,
    /// Last good source by the start offset of the block that showed it.
    last_good: HashMap<usize, SharedString>,
    /// Source ranges of the diagram blocks in the displayed document.
    blocks: HashMap<usize, Range<usize>>,
    present: HashMap<SharedString, bool>,
    queue: VecDeque<SharedString>,
    running: Option<Running>,
    frame: u64,
}

impl Drop for MermaidState {
    fn drop(&mut self) {
        if let Some(running) = &self.running {
            running.control.cancel();
        }
    }
}

impl MermaidState {
    pub(crate) fn new(preview: &Entity<TextViewState>, cx: &mut Context<Self>) -> Self {
        cx.on_release(|this, cx| {
            for (_, entry) in this.entries.drain() {
                if let Some(image) = entry.image {
                    cx.drop_image(image, None);
                }
            }
        })
        .detach();
        Self {
            preview: preview.downgrade(),
            svg_renderer: cx.svg_renderer(),
            font_family: chinese_font(cx),
            appearance: Appearance::Light,
            note: None,
            entries: HashMap::new(),
            last_good: HashMap::new(),
            blocks: HashMap::new(),
            present: HashMap::new(),
            queue: VecDeque::new(),
            running: None,
            frame: 0,
        }
    }

    /// Follows the displayed document and appearance. Called once per preview render.
    pub(crate) fn begin_frame(
        &mut self,
        note: RenderedText,
        appearance: Appearance,
        cx: &mut Context<Self>,
    ) {
        self.frame += 1;
        if self.appearance != appearance {
            self.appearance = appearance;
            self.queue.clear();
            if let Some(running) = &self.running {
                running.control.cancel();
            }
        }
        if self.note.as_ref() != Some(&note) {
            self.note = Some(note);
            self.prune(cx);
        }
    }

    /// The diagram block containing `offset` of the displayed document.
    pub(crate) fn block_at(&self, offset: usize) -> Option<Range<usize>> {
        self.blocks
            .values()
            .find(|range| range.contains(&offset))
            .cloned()
    }

    /// The diagram block containing `offset`, or the next one when only blank lines separate them.
    pub(crate) fn block_at_or_below(&self, offset: usize) -> Option<Range<usize>> {
        self.block_at(offset).or_else(|| {
            let source = self.note.as_ref()?.source();
            self.blocks
                .values()
                .filter(|range| range.start > offset)
                .min_by_key(|range| range.start)
                .filter(|range| {
                    source
                        .get(offset..range.start)
                        .is_some_and(|gap| gap.trim().is_empty())
                })
                .cloned()
        })
    }

    fn is_present(&mut self, source: &SharedString) -> bool {
        if let Some(present) = self.present.get(source) {
            return *present;
        }
        let present = self
            .note
            .as_ref()
            .is_some_and(|note| note_contains_diagram(note.source(), source));
        self.present.insert(source.clone(), present);
        present
    }

    /// Drops everything the current document can no longer show.
    fn prune(&mut self, cx: &mut Context<Self>) {
        self.present.clear();
        self.blocks.clear();
        if let Some(note) = &self.note {
            self.last_good
                .retain(|offset, _| fence_opens_at(note.source(), *offset));
        }
        let mut kept = self.last_good.values().cloned().collect::<Vec<_>>();
        for source in self.entries.keys().cloned().collect::<Vec<_>>() {
            if self.is_present(&source) {
                kept.extend(self.entries[&source].fallback.clone());
                kept.push(source);
            }
        }
        let stale = self
            .entries
            .extract_if(|source, _| !kept.contains(source))
            .collect::<Vec<_>>();
        for (_, entry) in stale {
            if let Some(image) = entry.image {
                cx.drop_image(image, None);
            }
        }
        self.queue.retain(|source| kept.contains(source));
        if let Some(running) = &self.running
            && !kept.contains(&running.source)
        {
            running.control.cancel();
        }
    }

    fn view(
        &mut self,
        source: &SharedString,
        range: Range<usize>,
        cx: &mut Context<Self>,
    ) -> BlockView {
        let start = range.start;
        self.blocks.insert(start, range);
        if source.trim().is_empty() {
            return BlockView {
                diagram: None,
                error: None,
                slow: false,
            };
        }
        self.request(source, cx);
        let entry = &self.entries[source];
        let (error, slow) = (entry.error.clone(), entry.slow);
        if let Some(document) = entry.document.clone() {
            self.record_good(start, source.clone());
            return BlockView {
                diagram: Some((source.clone(), document)),
                error,
                slow: false,
            };
        }
        let fallback = entry
            .fallback
            .clone()
            .or_else(|| self.last_good.get(&start).cloned())
            .filter(|fallback| fallback != source && !self.is_present(fallback));
        let diagram = fallback.and_then(|fallback| {
            let document = self.entries.get(&fallback)?.document.clone()?;
            Some((fallback, document))
        });
        if let Some((fallback, _)) = &diagram {
            self.request(fallback, cx);
            self.record_good(start, fallback.clone());
        }
        if let Some(entry) = self.entries.get_mut(source) {
            entry.fallback = diagram.as_ref().map(|(fallback, _)| fallback.clone());
        }
        BlockView {
            diagram,
            error,
            slow,
        }
    }

    fn record_good(&mut self, start: usize, source: SharedString) {
        if self.last_good.get(&start) != Some(&source) {
            self.last_good.retain(|_, recorded| *recorded != source);
            self.last_good.insert(start, source);
        }
    }

    fn request(&mut self, source: &SharedString, cx: &mut Context<Self>) {
        let is_new = !self.entries.contains_key(source);
        let entry = self.entries.entry(source.clone()).or_default();
        if entry.rendered_for == Some(self.appearance) {
            return;
        }
        if is_new {
            let source = source.clone();
            entry._slow_timer = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(SLOW_RENDER).await;
                let _ = this.update(cx, |this, cx| {
                    if let Some(entry) = this.entries.get_mut(&source)
                        && entry.rendered_for.is_none()
                    {
                        entry.slow = true;
                        this.layout_changed(cx);
                    }
                });
            }));
        }
        let running = self
            .running
            .as_ref()
            .is_some_and(|running| running.source == *source && !running.control.is_cancelled());
        if !running && !self.queue.contains(source) {
            self.queue.push_back(source.clone());
        }
        self.pump(cx);
    }

    fn pump(&mut self, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        let Some(source) = self.queue.pop_front() else {
            return;
        };
        let control = OperationControl::new();
        let appearance = self.appearance;
        let work = cx.background_spawn({
            let (source, control) = (source.clone(), control.clone());
            let (renderer, font) = (self.svg_renderer.clone(), self.font_family);
            async move {
                let svg = render_svg(&source, appearance, font, control)?;
                guard_panics(|| {
                    let parsed = renderer.parse_svg(svg.svg.as_bytes()).map_err(|error| {
                        DiagramError::new(DiagramErrorKind::Internal, error.to_string())
                    })?;
                    Ok(Arc::new(DiagramDocument {
                        parsed,
                        width: svg.width,
                        height: svg.height,
                    }))
                })
            }
        });
        let task = cx.spawn({
            let source = source.clone();
            async move |this, cx| {
                let result = work.await;
                let _ = this.update(cx, |this, cx| this.finish(source, appearance, result, cx));
            }
        });
        self.running = Some(Running {
            source,
            control,
            _task: task,
        });
    }

    fn finish(
        &mut self,
        source: SharedString,
        appearance: Appearance,
        result: Result<Arc<DiagramDocument>, DiagramError>,
        cx: &mut Context<Self>,
    ) {
        self.running = None;
        if let Some(entry) = self.entries.get_mut(&source)
            && appearance == self.appearance
        {
            match result {
                Ok(document) => {
                    entry.document = Some(document);
                    entry.error = None;
                    entry.fallback = None;
                    entry.rendered_for = Some(appearance);
                }
                Err(error) if error.kind == DiagramErrorKind::Cancelled => {}
                Err(error) => {
                    entry.error = Some(error);
                    entry.rendered_for = Some(appearance);
                }
            }
            entry.slow = false;
        }
        self.pump(cx);
        self.layout_changed(cx);
    }

    fn layout_changed(&self, cx: &mut Context<Self>) {
        // Remeasuring keeps the scroll anchor, so text below a finished diagram does not jump.
        let _ = self
            .preview
            .update(cx, |preview, cx| preview.invalidate_inline_layout(cx));
    }

    /// Returns the image to paint now and schedules one for the painted size when needed.
    fn image_for(
        &mut self,
        source: &SharedString,
        width: Pixels,
        scale: f32,
        cx: &mut Context<Self>,
    ) -> Option<Arc<RenderImage>> {
        let frame = self.frame;
        let entry = self.entries.get_mut(source)?;
        entry.last_frame = frame;
        let document = entry.document.clone()?;
        let key = (
            Arc::as_ptr(&document) as usize,
            raster_size(&document, f32::from(width), scale),
        );
        if entry.image_key != Some(key) && entry.wanted_key != Some(key) {
            // Resizing the same drawing waits for the width to settle; new content does not.
            let settle = entry.image_key.is_some_and(|(drawn, _)| drawn == key.0);
            entry.wanted_key = Some(key);
            let renderer = self.svg_renderer.clone();
            let source = source.clone();
            entry.raster_task = Some(cx.spawn(async move |this, cx| {
                if settle {
                    cx.background_executor().timer(RESIZE_SETTLE).await;
                }
                let image = cx
                    .background_spawn(async move { document.rasterize(&renderer, key.1) })
                    .await;
                let _ = this.update(cx, |this, cx| this.finish_image(source, key, image, cx));
            }));
        }
        entry.image.clone()
    }

    fn finish_image(
        &mut self,
        source: SharedString,
        key: (usize, Size<DevicePixels>),
        image: Option<Arc<RenderImage>>,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.entries.get_mut(&source) else {
            return;
        };
        if entry.wanted_key != Some(key) {
            return;
        }
        let Some(image) = image else {
            entry.error = Some(DiagramError::new(DiagramErrorKind::Internal, ""));
            self.layout_changed(cx);
            return;
        };
        entry.wanted_key = None;
        entry.image_key = Some(key);
        if let Some(old) = entry.image.replace(image) {
            cx.drop_image(old, None);
        }
        self.evict_images(cx);
        let _ = self.preview.update(cx, |_, cx| cx.notify());
    }

    fn evict_images(&mut self, cx: &mut Context<Self>) {
        let mut total = self
            .entries
            .values()
            .filter_map(|entry| entry.image.as_deref())
            .map(image_bytes)
            .sum::<usize>();
        while total > MAX_NOTE_IMAGE_BYTES {
            let Some(entry) = self
                .entries
                .values_mut()
                .filter(|entry| entry.image.is_some() && entry.last_frame < self.frame)
                .min_by_key(|entry| entry.last_frame)
            else {
                return;
            };
            entry.image_key = None;
            if let Some(image) = entry.image.take() {
                total -= image_bytes(&image);
                cx.drop_image(image, None);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn shown(&self, source: &str) -> (bool, bool, Option<DiagramErrorKind>) {
        self.entries
            .get(source)
            .map_or((false, false, None), |entry| {
                (
                    entry.document.is_some(),
                    entry.image.is_some(),
                    entry.error.as_ref().map(|error| error.kind),
                )
            })
    }

    #[cfg(test)]
    pub(crate) fn document(&self, source: &str) -> Option<Arc<DiagramDocument>> {
        self.entries.get(source)?.document.clone()
    }

    #[cfg(test)]
    pub(crate) fn image_id(&self, source: &str) -> Option<gpui_kit::ImageId> {
        self.entries
            .get(source)?
            .image
            .as_ref()
            .map(|image| image.id)
    }

    #[cfg(test)]
    pub(crate) fn fallback_of(&self, source: &str) -> Option<SharedString> {
        self.entries.get(source)?.fallback.clone()
    }
}

pub(crate) struct MermaidPlugin {
    state: Entity<MermaidState>,
}

impl MermaidPlugin {
    pub(crate) fn new(state: Entity<MermaidState>) -> Self {
        Self { state }
    }
}

impl MarkdownPlugin for MermaidPlugin {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        NODE_NAME
    }

    fn parse(&self, node: &mdast::Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let mdast::Node::Code(code) = node else {
            return None;
        };
        if !code.lang.as_deref()?.eq_ignore_ascii_case(NODE_NAME) {
            return None;
        }
        let source = SharedString::from(code.value.clone());
        Some(
            MarkdownNode::new(NODE_NAME, source.clone())
                .text(source)
                .markdown(cx.node_source(node).unwrap_or_default().to_string()),
        )
    }

    fn render(&self, node: &MarkdownNode, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let source = node.data::<SharedString>().cloned().unwrap_or_default();
        let range = node.source_range().unwrap_or_default();
        let start = range.start;
        let view = self
            .state
            .update(cx, |state, cx| state.view(&source, range, cx));
        let muted = cx.theme().muted_foreground;
        let content = match view.diagram {
            Some((key, document)) => self.render_diagram(start, key, document, window, cx),
            None => div()
                .w_full()
                .p_3()
                .rounded(cx.theme().radius)
                .bg(cx.theme().muted)
                .font_family(cx.theme().mono_font_family.clone())
                .text_size(cx.theme().mono_font_size)
                .child(source)
                .into_any_element(),
        };
        v_flex()
            .w_full()
            .items_start()
            .gap_1()
            .child(content)
            .when(view.slow, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(t("mermaid.rendering")),
                )
            })
            .when_some(view.error, |this, error| {
                this.child(render_error(start, &error, cx))
            })
    }
}

impl MermaidPlugin {
    fn render_diagram(
        &self,
        start: usize,
        source: SharedString,
        document: Arc<DiagramDocument>,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let group = SharedString::from(format!("mermaid-{start}"));
        let focus = window
            .use_keyed_state(
                SharedString::from(format!("mermaid-focus-{start}")),
                cx,
                |_, cx| cx.focus_handle(),
            )
            .read(cx)
            .clone();
        let focused = focus.is_focused(window);
        div()
            .group(group.clone())
            .relative()
            .max_w_full()
            .child(DiagramElement {
                state: self.state.clone(),
                source,
                width: document.width,
                height: document.height,
            })
            .child(
                h_flex()
                    .absolute()
                    .top_1()
                    .right_1()
                    .when(!focused, |this| {
                        this.opacity(0.)
                            .group_hover(group, |style| style.opacity(1.))
                    })
                    // The preview treats a mouse-up as a click on the diagram's source.
                    .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        Button::new(SharedString::from(format!("mermaid-open-{start}")))
                            .outline()
                            .xsmall()
                            .icon(IconName::Maximize)
                            .tooltip(t("mermaid.open_viewer"))
                            .accessibility_label(t("mermaid.open_viewer"))
                            .track_focus(&focus)
                            .on_click(move |_, window, cx| {
                                crate::mermaid_viewer::open(document.clone(), window, cx);
                            }),
                    ),
            )
            .into_any_element()
    }
}

fn render_error(start: usize, error: &DiagramError, cx: &App) -> impl IntoElement {
    let message = t(match error.kind {
        DiagramErrorKind::Syntax => "mermaid.error_syntax",
        DiagramErrorKind::UnknownType => "mermaid.error_unknown_type",
        DiagramErrorKind::TooLarge => "mermaid.error_too_large",
        DiagramErrorKind::TimedOut => "mermaid.error_timed_out",
        DiagramErrorKind::Internal | DiagramErrorKind::Cancelled => "mermaid.error_internal",
    });
    v_flex()
        .id(SharedString::from(format!("mermaid-error-{start}")))
        .w_full()
        .text_xs()
        .text_color(cx.theme().danger)
        .child(message)
        .when(!error.detail.is_empty(), |this| {
            this.child(div().line_clamp(2).child(error.detail.clone()))
        })
}

/// Draws a diagram at natural size, or shrunk to the available width.
struct DiagramElement {
    state: Entity<MermaidState>,
    source: SharedString,
    width: f32,
    height: f32,
}

impl Element for DiagramElement {
    type RequestLayoutState = ();
    type PrepaintState = Option<Arc<RenderImage>>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        _: &mut App,
    ) -> (LayoutId, ()) {
        let (natural, ratio) = (px(self.width), self.height / self.width);
        let layout =
            window.request_measured_layout(Style::default(), move |known, available, _, _| {
                let limit = known.width.unwrap_or(match available.width {
                    AvailableSpace::Definite(width) => width,
                    AvailableSpace::MinContent | AvailableSpace::MaxContent => natural,
                });
                let width = natural.min(limit);
                size(width, width * ratio)
            });
        (layout, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let visible = bounds.intersect(&window.content_mask().bounds);
        if visible.size.width <= px(0.) || visible.size.height <= px(0.) {
            return None;
        }
        let scale = window.scale_factor();
        self.state.update(cx, |state, cx| {
            state.image_for(&self.source, bounds.size.width, scale, cx)
        })
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        image: &mut Self::PrepaintState,
        window: &mut Window,
        _: &mut App,
    ) {
        if let Some(image) = image.take() {
            let _ = window.paint_image(bounds, bounds, Corners::default(), image, 0, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_diagram_is_present_only_as_a_whole_block() {
        let diagram = "flowchart LR\n A-->B";
        for note in [
            "```mermaid\nflowchart LR\n A-->B\n```\n",
            "- item\n\n  ```mermaid\n  flowchart LR\n   A-->B\n  ```\n",
            "> ```mermaid\n> flowchart LR\n>  A-->B\n> ```\n",
            "```mermaid\nflowchart LR\n A-->B",
        ] {
            assert!(note_contains_diagram(note, diagram), "{note}");
        }
        for note in [
            "",
            "```mermaid\nflowchart LR\n A-->B\n B-->\n```\n",
            "```mermaid\nflowchart LR\n A-->\n```\n",
        ] {
            assert!(!note_contains_diagram(note, diagram), "{note}");
        }
        assert!(!note_contains_diagram("text", " \n"));
    }

    #[test]
    fn raster_size_keeps_the_ratio_within_the_limits() {
        let document = |width: u32, height: u32| {
            let svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='{width}' height='{height}'/>"
            );
            DiagramDocument {
                parsed: SvgRenderer::new(Arc::new(()))
                    .parse_svg(svg.as_bytes())
                    .unwrap(),
                width: width as f32,
                height: height as f32,
            }
        };
        let pixels = |document: &DiagramDocument, width, scale| {
            let size = raster_size(document, width, scale);
            (size.width.0, size.height.0)
        };
        assert_eq!(pixels(&document(200, 100), 100., 2.), (200, 100));
        let (width, height) = pixels(&document(1000, 1000), 8000., 2.);
        assert_eq!((width, height), (4000, 4000));
        assert_eq!(pixels(&document(10_000, 10), 10_000., 2.), (8192, 8));
    }

    #[test]
    fn mermaid_fences_are_recognized_at_their_offset() {
        assert!(fence_opens_at("a\n```mermaid\n", 2));
        assert!(fence_opens_at("~~~~ Mermaid title\n", 0));
        for (note, offset) in [
            ("``mermaid\n", 0),
            ("```rust\n", 0),
            ("```mermaid\n", 1),
            ("```mermaid\n", 99),
            ("中文", 1),
        ] {
            assert!(!fence_opens_at(note, offset), "{note} {offset}");
        }
    }

    fn state(cx: &mut gpui_kit::TestAppContext) -> Entity<MermaidState> {
        cx.update(|cx| {
            gpui_kit::init(cx);
            let preview = cx.new(|cx| TextViewState::markdown("", cx));
            cx.new(|cx| MermaidState::new(&preview, cx))
        })
    }

    #[gpui_kit::test]
    fn a_slow_first_render_is_announced(cx: &mut gpui_kit::TestAppContext) {
        let state = state(cx);
        let source = SharedString::from("flowchart LR\n A-->B");
        let slow = |cx: &mut gpui_kit::TestAppContext| {
            state.update(cx, |state, cx| state.view(&source, 0..1, cx).slow)
        };
        assert!(!slow(cx));
        // Hold the queue so that this diagram stays pending.
        state.update(cx, |state, _| {
            state.queue.clear();
            state.running = Some(Running {
                source: source.clone(),
                control: OperationControl::new(),
                _task: Task::ready(()),
            });
        });
        cx.executor().advance_clock(SLOW_RENDER);
        cx.run_until_parked();
        assert!(slow(cx));
    }

    #[gpui_kit::test]
    fn the_least_recently_shown_images_are_evicted_first(cx: &mut gpui_kit::TestAppContext) {
        let state = state(cx);
        // 4000 x 2000 pixels at 4 bytes: two fit in the limit, three do not.
        let image = || {
            let frame = ::image::Frame::new(::image::RgbaImage::new(4000, 2000));
            Some(Arc::new(RenderImage::new(vec![frame])))
        };
        state.update(cx, |state, cx| {
            for (name, last_frame) in [("old", 1), ("older", 0), ("visible", 2)] {
                let entry = state.entries.entry(name.into()).or_default();
                entry.image = image();
                entry.last_frame = last_frame;
            }
            state.frame = 2;
            state.evict_images(cx);
            let kept = |name: &str| state.entries[name].image.is_some();
            assert!(!kept("older") && kept("old") && kept("visible"));
        });
    }
}
