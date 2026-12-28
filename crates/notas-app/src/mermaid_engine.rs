//! Mermaid source to checked, self-contained SVG. No GPUI state and no file or network access.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

use merman::svg::SvgPipeline;
use merman::{CancelReason, MermaidConfig, OperationControl, RenderError, RenderRequest, Renderer};

pub(crate) const MAX_SOURCE_BYTES: usize = 64 * 1024;
pub(crate) const RENDER_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Appearance {
    Light,
    Dark,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DiagramSvg {
    pub(crate) svg: String,
    pub(crate) width: f32,
    pub(crate) height: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DiagramErrorKind {
    Syntax,
    UnknownType,
    TooLarge,
    TimedOut,
    Internal,
    /// The caller stopped the work; never shown.
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiagramError {
    pub(crate) kind: DiagramErrorKind,
    /// English detail from the engine, or empty.
    pub(crate) detail: String,
}

impl DiagramError {
    pub(crate) fn new(kind: DiagramErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }
}

pub(crate) fn render_svg(
    source: &str,
    appearance: Appearance,
    font_family: Option<&str>,
    control: OperationControl,
) -> Result<DiagramSvg, DiagramError> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err(DiagramError::new(DiagramErrorKind::TooLarge, ""));
    }
    guard_panics(|| {
        let mut config = serde_json::json!({
            "theme": match appearance {
                Appearance::Light => "default",
                Appearance::Dark => "dark",
            },
        });
        if let Some(family) = font_family {
            config["fontFamily"] = format!("{family}, sans-serif").into();
        }
        let renderer = Renderer::builder()
            .with_site_config(MermaidConfig::from_value(config))
            .with_svg_pipeline(SvgPipeline::resvg_safe())
            .build()
            .map_err(|error| DiagramError::new(DiagramErrorKind::Internal, error.to_string()))?;
        // The SVG-only entry point skips output metadata and the multi-target result dispatch.
        let request = RenderRequest::svg(
            source,
            control.with_deadline(RENDER_TIMEOUT),
            renderer.default_svg_request().clone(),
        );
        let svg = renderer
            .render_svg_data(request)
            .map_err(classify)?
            .ok_or_else(|| DiagramError::new(DiagramErrorKind::UnknownType, ""))?;
        check_svg(&svg)
    })
}

pub(crate) fn guard_panics<T>(
    run: impl FnOnce() -> Result<T, DiagramError>,
) -> Result<T, DiagramError> {
    catch_unwind(AssertUnwindSafe(run))
        .unwrap_or_else(|_| Err(DiagramError::new(DiagramErrorKind::Internal, "")))
}

fn classify(error: RenderError) -> DiagramError {
    let kind = match &error {
        RenderError::NoDiagram => DiagramErrorKind::UnknownType,
        RenderError::Parse(diagnostic)
            if diagnostic.terminal_diagnostic_details().code
                == "merman.parse.no_diagram_detected" =>
        {
            DiagramErrorKind::UnknownType
        }
        RenderError::Parse(_) => DiagramErrorKind::Syntax,
        RenderError::ResourceLimitExceeded(_) => DiagramErrorKind::TooLarge,
        RenderError::Cancelled(cancelled) => match cancelled.reason {
            CancelReason::DeadlineExceeded => DiagramErrorKind::TimedOut,
            CancelReason::Requested => DiagramErrorKind::Cancelled,
        },
        _ => DiagramErrorKind::Internal,
    };
    let detail = match kind {
        // The localized message already says everything.
        DiagramErrorKind::UnknownType => String::new(),
        _ => error.to_string(),
    };
    DiagramError::new(kind, detail)
}

/// Reads the natural size and rejects any reference that could reach a file or the network.
fn check_svg(svg: &str) -> Result<DiagramSvg, DiagramError> {
    let internal = |detail: String| DiagramError::new(DiagramErrorKind::Internal, detail);
    let document = roxmltree::Document::parse(svg).map_err(|error| internal(error.to_string()))?;
    for node in document.descendants() {
        if !matches!(node.tag_name().name(), "image" | "feImage" | "use") {
            continue;
        }
        for attribute in node.attributes().filter(|a| a.name() == "href") {
            let href = attribute.value().trim();
            if !(href.is_empty() || href.starts_with('#') || href.starts_with("data:image/")) {
                return Err(internal("external reference".into()));
            }
        }
    }
    let root = document.root_element();
    let length = |name: &str| {
        root.attribute(name)
            .and_then(|value| value.trim().trim_end_matches("px").parse::<f32>().ok())
    };
    let view_box = root.attribute("viewBox").and_then(|value| {
        let numbers = value
            .split([' ', ','])
            .filter(|part| !part.is_empty())
            .map(|part| part.parse::<f32>().ok())
            .collect::<Option<Vec<_>>>()?;
        (numbers.len() == 4).then(|| (numbers[2], numbers[3]))
    });
    let (width, height) = view_box
        .or_else(|| length("width").zip(length("height")))
        .filter(|(w, h)| w.is_finite() && h.is_finite() && *w > 0. && *h > 0.)
        .ok_or_else(|| internal("missing size".into()))?;
    Ok(DiagramSvg {
        svg: svg.to_owned(),
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(source: &str, appearance: Appearance) -> Result<DiagramSvg, DiagramError> {
        render_svg(source, appearance, None, OperationControl::new())
    }

    fn kind(source: &str) -> DiagramErrorKind {
        render(source, Appearance::Light).unwrap_err().kind
    }

    #[test]
    fn common_families_render_in_both_appearances() {
        for source in [
            "flowchart LR\n A[开始] -->|通过| B{充足?}",
            "sequenceDiagram\n 用户->>服务器: 登录",
            "classDiagram\n Animal <|-- Duck",
            "stateDiagram-v2\n [*] --> 待处理",
            "gantt\n dateFormat YYYY-MM-DD\n section 设计\n 分析 :a1, 2026-01-01, 10d",
            "pie title 占比\n \"甲\" : 40\n \"乙\" : 60",
            "erDiagram\n USER ||--o{ ORDER : places",
            "mindmap\n root((笔记))\n  编辑",
        ] {
            for appearance in [Appearance::Light, Appearance::Dark] {
                let diagram = render(source, appearance)
                    .unwrap_or_else(|error| panic!("{source} {appearance:?}: {error:?}"));
                assert!(diagram.width > 0. && diagram.height > 0.);
            }
        }
    }

    #[test]
    fn note_settings_override_host_theme_and_font() {
        let plain = "flowchart LR\n A-->B";
        assert_ne!(
            render(plain, Appearance::Light).unwrap().svg,
            render(plain, Appearance::Dark).unwrap().svg
        );
        let forest = render(
            "%%{init: {\"theme\": \"forest\"}}%%\nflowchart LR\n A-->B",
            Appearance::Dark,
        )
        .unwrap();
        assert!(forest.svg.contains("#cde498"));

        let font = |source: &str| {
            render_svg(
                source,
                Appearance::Light,
                Some("Noto Sans CJK SC"),
                OperationControl::new(),
            )
            .unwrap()
            .svg
        };
        assert!(font(plain).contains("Noto Sans CJK SC"));
        assert!(font("sequenceDiagram\n A->>B: 你好").contains("Noto Sans CJK SC"));
        let custom = font("%%{init: {\"fontFamily\": \"Courier\"}}%%\nflowchart LR\n A-->B");
        assert!(custom.contains("Courier"));
        assert!(!custom.contains("Noto Sans CJK SC"));
    }

    #[test]
    fn failures_are_classified() {
        assert_eq!(
            kind("flowchart LR\n A[未闭合 --> B"),
            DiagramErrorKind::Syntax
        );
        assert_eq!(kind("hello world"), DiagramErrorKind::UnknownType);
        assert_eq!(kind(""), DiagramErrorKind::UnknownType);
        assert_eq!(
            kind(&"a".repeat(MAX_SOURCE_BYTES + 1)),
            DiagramErrorKind::TooLarge
        );

        let cancelled = OperationControl::new();
        cancelled.cancel();
        let error = render_svg("flowchart LR\n A-->B", Appearance::Light, None, cancelled);
        assert_eq!(error.unwrap_err().kind, DiagramErrorKind::Cancelled);
        let late = OperationControl::new().with_deadline(Duration::ZERO);
        let error = render_svg("flowchart LR\n A-->B", Appearance::Light, None, late);
        assert_eq!(error.unwrap_err().kind, DiagramErrorKind::TimedOut);
        let panicked = guard_panics::<()>(|| panic!("test panic"));
        assert_eq!(panicked.unwrap_err().kind, DiagramErrorKind::Internal);
    }

    #[test]
    fn external_references_are_rejected() {
        let svg = |href: &str| {
            format!(
                "<svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink' \
                 viewBox='0 0 9 9'><image xlink:href='{href}'/></svg>"
            )
        };
        for href in [
            "/etc/passwd",
            "a.png",
            "../a.png",
            "file:///a.png",
            "https://example.com/a.png",
        ] {
            assert!(check_svg(&svg(href)).is_err(), "{href}");
        }
        for href in ["", "#node", "data:image/png;base64,AA=="] {
            assert!(check_svg(&svg(href)).is_ok(), "{href}");
        }
        for target in [
            "/tmp/a.svg",
            "file:///tmp/a.svg",
            "https://example.com/a.png",
        ] {
            let source = format!("flowchart LR\n A@{{ img: \"{target}\", w: 60, h: 60 }} --> B");
            let svg = render(&source, Appearance::Light).unwrap().svg;
            assert!(!svg.contains(target), "{target}");
        }
    }
}
