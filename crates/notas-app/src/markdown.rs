//! Pure Markdown formatting edits for the note editor.

use std::fmt::Write as _;
use std::ops::Range;

#[derive(Clone, Copy, Debug)]
pub(crate) enum MarkdownFormat {
    Bold,
    Italic,
    Strikethrough,
    InlineCode,
    CodeBlock,
    Link,
    Heading1,
    Heading2,
    Heading3,
    Quote,
    BulletList,
    OrderedList,
    TaskList,
}

pub(crate) struct MarkdownEdit {
    pub(crate) range: Range<usize>,
    pub(crate) text: String,
    pub(crate) selection: Range<usize>,
}

pub(crate) fn markdown_edit(
    source: &str,
    selection: Range<usize>,
    format: MarkdownFormat,
) -> MarkdownEdit {
    match format {
        MarkdownFormat::Bold => wrap_inline(source, selection, "**"),
        MarkdownFormat::Italic => wrap_inline(source, selection, "*"),
        MarkdownFormat::Strikethrough => wrap_inline(source, selection, "~~"),
        MarkdownFormat::InlineCode => wrap_inline(source, selection, "`"),
        MarkdownFormat::CodeBlock => wrap_code_block(source, selection),
        MarkdownFormat::Link => insert_link(source, selection),
        MarkdownFormat::Heading1 => prefix_lines(source, selection, LinePrefix::Static("# ")),
        MarkdownFormat::Heading2 => prefix_lines(source, selection, LinePrefix::Static("## ")),
        MarkdownFormat::Heading3 => prefix_lines(source, selection, LinePrefix::Static("### ")),
        MarkdownFormat::Quote => prefix_lines(source, selection, LinePrefix::Static("> ")),
        MarkdownFormat::BulletList => prefix_lines(source, selection, LinePrefix::Static("- ")),
        MarkdownFormat::OrderedList => prefix_lines(source, selection, LinePrefix::Ordered),
        MarkdownFormat::TaskList => prefix_lines(source, selection, LinePrefix::Static("- [ ] ")),
    }
}

fn wrap_inline(source: &str, selection: Range<usize>, delimiter: &str) -> MarkdownEdit {
    let selected = &source[selection.clone()];
    let content_len = selection.end - selection.start;
    let mut text = String::with_capacity(content_len + delimiter.len() * 2);
    text.push_str(delimiter);
    text.push_str(selected);
    text.push_str(delimiter);

    let content_start = selection.start + delimiter.len();
    MarkdownEdit {
        range: selection,
        text,
        selection: content_start..content_start + content_len,
    }
}

fn insert_link(source: &str, selection: Range<usize>) -> MarkdownEdit {
    let selected = &source[selection.clone()];
    let selected_len = selection.end - selection.start;
    let mut text = String::with_capacity(selected_len + 4);
    text.push('[');
    text.push_str(selected);
    text.push_str("]()");

    let caret = if selection.is_empty() {
        selection.start + 1
    } else {
        selection.start + selected_len + 3
    };
    MarkdownEdit {
        range: selection,
        text,
        selection: caret..caret,
    }
}

#[derive(Clone, Copy)]
enum LinePrefix {
    Static(&'static str),
    Ordered,
}

fn prefix_lines(source: &str, selection: Range<usize>, prefix: LinePrefix) -> MarkdownEdit {
    let block_range = selected_line_range(source, &selection);
    let block = &source[block_range.clone()];
    let line_count = block.split('\n').count();
    let mut text = String::with_capacity(block.len() + line_count * 6);
    for (line_ix, line) in block.split('\n').enumerate() {
        if line_ix > 0 {
            text.push('\n');
        }
        match prefix {
            LinePrefix::Static(value) => text.push_str(value),
            LinePrefix::Ordered => {
                write!(text, "{}. ", line_ix + 1).expect("writing to a String cannot fail");
            }
        }
        text.push_str(line);
    }

    let next_selection = if selection.is_empty() {
        let first_prefix_len = match prefix {
            LinePrefix::Static(value) => value.len(),
            LinePrefix::Ordered => 3,
        };
        let caret = selection.start + first_prefix_len;
        caret..caret
    } else {
        block_range.start..block_range.start + text.len()
    };
    MarkdownEdit {
        range: block_range,
        text,
        selection: next_selection,
    }
}

fn wrap_code_block(source: &str, selection: Range<usize>) -> MarkdownEdit {
    let block_range = selected_line_range(source, &selection);
    let block = &source[block_range.clone()];
    let mut text = String::with_capacity(block.len() + 8);
    text.push_str("```\n");
    text.push_str(block);
    text.push_str("\n```");

    let content_start = block_range.start + 4;
    let next_selection = if selection.is_empty() {
        let caret = selection.start + 4;
        caret..caret
    } else {
        content_start..content_start + block.len()
    };
    MarkdownEdit {
        range: block_range,
        text,
        selection: next_selection,
    }
}

fn selected_line_range(source: &str, selection: &Range<usize>) -> Range<usize> {
    let start = source[..selection.start]
        .rfind('\n')
        .map_or(0, |offset| offset + 1);
    let content_end = if !selection.is_empty()
        && selection.end > 0
        && source.as_bytes()[selection.end - 1] == b'\n'
    {
        selection.end - 1
    } else {
        selection.end
    };
    let end = source[content_end..]
        .find('\n')
        .map_or(source.len(), |offset| content_end + offset);
    start..end
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_edit(
        source: &str,
        selection: Range<usize>,
        format: MarkdownFormat,
        expected_range: Range<usize>,
        expected_text: &str,
        expected_selection: Range<usize>,
    ) {
        let edit = markdown_edit(source, selection, format);
        assert_eq!(edit.range, expected_range);
        assert_eq!(edit.text, expected_text);
        assert_eq!(edit.selection, expected_selection);
    }

    #[test]
    fn inline_formats_wrap_text_and_support_empty_carets() {
        for (format, wrapped, wrapped_selection, empty, empty_caret) in [
            (MarkdownFormat::Bold, "**text**", 2..6, "****", 2),
            (MarkdownFormat::Italic, "*text*", 1..5, "**", 1),
            (MarkdownFormat::Strikethrough, "~~text~~", 2..6, "~~~~", 2),
            (MarkdownFormat::InlineCode, "`text`", 1..5, "``", 1),
        ] {
            assert_edit("text", 0..4, format, 0..4, wrapped, wrapped_selection);
            assert_edit("", 0..0, format, 0..0, empty, empty_caret..empty_caret);
        }

        assert_edit("你好", 0..6, MarkdownFormat::Bold, 0..6, "**你好**", 2..8);
    }

    #[test]
    fn link_places_the_caret_for_text_or_url() {
        assert_edit("label", 0..5, MarkdownFormat::Link, 0..5, "[label]()", 8..8);
        assert_edit("", 0..0, MarkdownFormat::Link, 0..0, "[]()", 1..1);
    }

    #[test]
    fn line_formats_cover_selected_lines_without_an_extra_trailing_line() {
        for (format, expected) in [
            (MarkdownFormat::Heading1, "# alpha\n# beta"),
            (MarkdownFormat::Heading2, "## alpha\n## beta"),
            (MarkdownFormat::Heading3, "### alpha\n### beta"),
            (MarkdownFormat::Quote, "> alpha\n> beta"),
            (MarkdownFormat::BulletList, "- alpha\n- beta"),
            (MarkdownFormat::OrderedList, "1. alpha\n2. beta"),
            (MarkdownFormat::TaskList, "- [ ] alpha\n- [ ] beta"),
        ] {
            assert_edit(
                "alpha\nbeta\n",
                0..11,
                format,
                0..10,
                expected,
                0..expected.len(),
            );
        }

        assert_edit(
            "alpha\nbeta",
            2..2,
            MarkdownFormat::BulletList,
            0..5,
            "- alpha",
            4..4,
        );
        assert_edit("", 0..0, MarkdownFormat::TaskList, 0..0, "- [ ] ", 6..6);
        assert_edit("", 0..0, MarkdownFormat::Heading1, 0..0, "# ", 2..2);
        assert_edit("", 0..0, MarkdownFormat::Heading2, 0..0, "## ", 3..3);
        assert_edit("", 0..0, MarkdownFormat::Heading3, 0..0, "### ", 4..4);
    }

    #[test]
    fn code_block_wraps_full_lines_and_preserves_the_caret() {
        assert_edit(
            "alpha\nbeta\n",
            0..11,
            MarkdownFormat::CodeBlock,
            0..10,
            "```\nalpha\nbeta\n```",
            4..14,
        );
        assert_edit(
            "alpha",
            2..2,
            MarkdownFormat::CodeBlock,
            0..5,
            "```\nalpha\n```",
            6..6,
        );
        assert_edit(
            "",
            0..0,
            MarkdownFormat::CodeBlock,
            0..0,
            "```\n\n```",
            4..4,
        );
    }
}
