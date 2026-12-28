//! Unified search scopes, fuzzy title matching, term highlighting, and palette rows.

use std::collections::BTreeSet;
use std::ops::Range;

use notas_core::index::SearchHit;
use notas_core::vault::{self, NoteEntry};

/// Which result collection the unified palette shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SearchScope {
    All,
    Titles,
    Content,
}

impl SearchScope {
    pub(crate) const ALL: [Self; 3] = [Self::All, Self::Titles, Self::Content];

    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::All => "search-scope-all",
            Self::Titles => "search-scope-titles",
            Self::Content => "search-scope-content",
        }
    }

    pub(crate) fn label_key(self) -> &'static str {
        match self {
            Self::All => "search.scope.all",
            Self::Titles => "search.scope.titles",
            Self::Content => "search.scope.content",
        }
    }

    pub(crate) fn tooltip_key(self) -> &'static str {
        match self {
            Self::All => "search.scope.all_tooltip",
            Self::Titles => "search.scope.titles_tooltip",
            Self::Content => "search.scope.content_tooltip",
        }
    }

    pub(crate) fn placeholder_key(self) -> &'static str {
        match self {
            Self::All => "search.placeholder_all",
            Self::Titles => "search.placeholder_titles",
            Self::Content => "search.placeholder_content",
        }
    }

    pub(crate) fn empty_key(self) -> &'static str {
        match self {
            Self::All => "search.empty_all",
            Self::Titles => "search.empty_titles",
            Self::Content => "search.empty_content",
        }
    }

    pub(crate) fn needs_titles(self) -> bool {
        matches!(self, Self::All | Self::Titles)
    }

    pub(crate) fn needs_content(self) -> bool {
        matches!(self, Self::All | Self::Content)
    }
}

/// Text with byte ranges that should be emphasized.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MarkedText {
    pub(crate) text: String,
    pub(crate) ranges: Vec<Range<usize>>,
}

impl MarkedText {
    pub(crate) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

/// A fuzzy title/folder match.
#[derive(Clone, Debug)]
pub(crate) struct TitleHit {
    pub(crate) path: String,
    pub(crate) title: String,
    pub(crate) folder: String,
    pub(crate) title_ranges: Vec<Range<usize>>,
    pub(crate) folder_ranges: Vec<Range<usize>>,
}

/// One row in the unified palette.
#[derive(Clone, Debug)]
pub(crate) struct SearchRow {
    pub(crate) path: String,
    pub(crate) offset: Option<usize>,
    pub(crate) content: bool,
    pub(crate) title: MarkedText,
    pub(crate) folder: MarkedText,
    pub(crate) line: Option<usize>,
    pub(crate) snippet: MarkedText,
}

/// Parent folder of a vault-relative path, or an empty string for vault-root notes.
pub(crate) fn parent_folder(rel_path: &str) -> &str {
    rel_path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// Fuzzy title/folder search over the in-memory note list. Every whitespace-separated
/// term must match the title or the parent folder. Title prefix, boundary, substring,
/// and subsequence matches rank before folder matches in that order.
pub(crate) fn fuzzy_title_hits(
    notes: &[NoteEntry],
    excluded: &BTreeSet<String>,
    query: &str,
    limit: usize,
) -> Vec<TitleHit> {
    struct Candidate {
        index: usize,
        score: u32,
    }

    let terms: Vec<String> = query
        .split_whitespace()
        .map(|term| {
            if term.is_ascii() {
                term.to_ascii_lowercase()
            } else {
                term.chars().flat_map(char::to_lowercase).collect()
            }
        })
        .collect();
    let mut candidates = Vec::new();
    for (index, note) in notes.iter().enumerate() {
        if excluded.contains(note.rel_path.as_str()) {
            continue;
        }
        let title = vault::note_title_ref(&note.rel_path);
        let folder = parent_folder(&note.rel_path);
        let mut score = 0u32;
        let mut matched_all = true;
        for term in &terms {
            if let Some(matched) = match_score(title, term) {
                score += matched;
            } else if let Some(matched) = match_score(folder, term) {
                score += matched + 4;
            } else {
                matched_all = false;
                break;
            }
        }
        if !matched_all || score == u32::MAX {
            continue;
        }
        candidates.push(Candidate { index, score });
    }
    candidates.sort_by(|left, right| {
        let left_note = &notes[left.index];
        let right_note = &notes[right.index];
        left.score
            .cmp(&right.score)
            .then_with(|| left_note.rel_path.len().cmp(&right_note.rel_path.len()))
            .then_with(|| left_note.rel_path.cmp(&right_note.rel_path))
    });
    candidates.truncate(limit);
    // Only the visible rows need highlight ranges; recomputing them after truncation avoids
    // allocating range vectors for every candidate note on each keystroke.
    candidates
        .into_iter()
        .map(|candidate| {
            let note = &notes[candidate.index];
            let title = vault::note_title_ref(&note.rel_path);
            let folder = parent_folder(&note.rel_path);
            let mut title_ranges = Vec::new();
            let mut folder_ranges = Vec::new();
            for term in &terms {
                if let Some(matched) = match_term(title, term) {
                    title_ranges.extend(matched.ranges);
                } else if let Some(matched) = match_term(folder, term) {
                    folder_ranges.extend(matched.ranges);
                }
            }
            TitleHit {
                path: note.rel_path.clone(),
                title: title.to_string(),
                folder: folder.to_string(),
                title_ranges: merge_ranges(title_ranges),
                folder_ranges: merge_ranges(folder_ranges),
            }
        })
        .collect()
}

/// Compose the rows for one scope. `All` puts title matches first and then full-text
/// hits for notes not already listed by title.
pub(crate) fn visible_rows(
    scope: SearchScope,
    title_hits: &[TitleHit],
    content_hits: &[SearchHit],
    query: &str,
) -> Vec<SearchRow> {
    let terms: Vec<&str> = query.split_whitespace().collect();
    match scope {
        SearchScope::Titles => title_hits.iter().map(title_row).collect(),
        SearchScope::Content => content_hits
            .iter()
            .map(|hit| content_row(hit, &terms))
            .collect(),
        SearchScope::All => {
            let mut rows: Vec<SearchRow> = title_hits.iter().map(title_row).collect();
            let seen: BTreeSet<&str> = title_hits.iter().map(|hit| hit.path.as_str()).collect();
            rows.extend(
                content_hits
                    .iter()
                    .filter(|hit| !seen.contains(hit.path.as_str()))
                    .map(|hit| content_row(hit, &terms)),
            );
            rows
        }
    }
}

fn title_row(hit: &TitleHit) -> SearchRow {
    SearchRow {
        path: hit.path.clone(),
        offset: None,
        content: false,
        title: MarkedText {
            text: hit.title.clone(),
            ranges: hit.title_ranges.clone(),
        },
        folder: MarkedText {
            text: hit.folder.clone(),
            ranges: hit.folder_ranges.clone(),
        },
        line: None,
        snippet: MarkedText::default(),
    }
}

fn content_row(hit: &SearchHit, terms: &[&str]) -> SearchRow {
    let folder = parent_folder(&hit.path);
    let has_content = !hit.snippet.is_empty();
    SearchRow {
        path: hit.path.clone(),
        offset: Some(hit.byte_offset),
        content: true,
        title: MarkedText {
            text: hit.title.clone(),
            ranges: highlight_ranges(&hit.title, terms),
        },
        folder: MarkedText {
            text: folder.to_string(),
            ranges: highlight_ranges(folder, terms),
        },
        line: has_content.then_some(hit.line),
        snippet: MarkedText {
            text: hit.snippet.clone(),
            ranges: highlight_ranges(&hit.snippet, terms),
        },
    }
}

/// Case-insensitive ranges of every query term in `text`, merged and sorted.
pub(crate) fn highlight_ranges(text: &str, terms: &[&str]) -> Vec<Range<usize>> {
    if text.is_empty() {
        return Vec::new();
    }
    let (lower, offsets) = lowercase_with_offsets(text);
    let mut ranges = Vec::new();
    for term in terms {
        let term_lower: String = term.chars().flat_map(char::to_lowercase).collect();
        if term_lower.is_empty() {
            continue;
        }
        let mut search_start = 0;
        while let Some(pos) = lower[search_start..].find(&term_lower) {
            let start = search_start + pos;
            let end = start + term_lower.len();
            ranges.push(offsets[start].start..offsets[end - 1].end);
            search_start = end.max(start + 1);
            while search_start < lower.len() && offsets[search_start] == offsets[search_start - 1] {
                search_start += 1;
            }
        }
    }
    merge_ranges(ranges)
}

struct TermMatch {
    score: u32,
    ranges: Vec<Range<usize>>,
}

/// Score-only variant of [`match_term`] for scanning candidates without allocating ranges.
fn match_score(haystack: &str, needle_lower: &str) -> Option<u32> {
    if haystack.is_empty() || needle_lower.is_empty() {
        return None;
    }
    if haystack.is_ascii() {
        if !needle_lower.is_ascii() {
            return None;
        }
        return match_ascii_score(haystack.as_bytes(), needle_lower.as_bytes());
    }
    match_term(haystack, needle_lower).map(|matched| matched.score)
}

fn match_ascii_score(haystack: &[u8], needle: &[u8]) -> Option<u32> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let last_start = haystack.len() - needle.len();
    let mut best = None;
    for start in 0..=last_start {
        if !haystack[start..start + needle.len()]
            .iter()
            .zip(needle)
            .all(|(left, right)| left.eq_ignore_ascii_case(right))
        {
            continue;
        }
        let score = if start == 0 {
            0
        } else if !haystack[start - 1].is_ascii_alphanumeric() {
            1
        } else {
            2
        };
        if score <= 1 {
            return Some(score);
        }
        if best.is_none() {
            best = Some(score);
        }
    }
    if let Some(score) = best {
        return Some(score);
    }
    let mut index = 0;
    for byte in haystack {
        if index < needle.len() && byte.eq_ignore_ascii_case(&needle[index]) {
            index += 1;
            if index == needle.len() {
                return Some(3);
            }
        }
    }
    None
}

/// Substring first, then greedy subsequence. Score 0 prefix, 1 word boundary,
/// 2 interior substring, 3 subsequence; folder matches add 4 at the call site.
fn match_term(haystack: &str, needle_lower: &str) -> Option<TermMatch> {
    if haystack.is_empty() || needle_lower.is_empty() {
        return None;
    }
    if haystack.is_ascii() {
        if !needle_lower.is_ascii() {
            return None;
        }
        return match_ascii(haystack.as_bytes(), needle_lower.as_bytes());
    }
    let (lower, offsets) = lowercase_with_offsets(haystack);
    let mut best: Option<(u32, Range<usize>)> = None;
    let mut search_start = 0;
    while let Some(pos) = lower[search_start..].find(needle_lower) {
        let start = search_start + pos;
        let end = start + needle_lower.len();
        let original_start = offsets[start].start;
        let original_end = offsets[end - 1].end;
        let score = boundary_score(haystack, original_start);
        let replace = match best.as_ref() {
            None => true,
            Some((best_score, best_range)) => {
                score < *best_score || (score == *best_score && original_start < best_range.start)
            }
        };
        if replace {
            best = Some((score, original_start..original_end));
        }
        if best.as_ref().is_some_and(|(score, _)| *score == 0) {
            break;
        }
        search_start = end.max(start + 1);
        while search_start < lower.len() && offsets[search_start] == offsets[search_start - 1] {
            search_start += 1;
        }
    }
    if let Some((score, range)) = best {
        return Some(TermMatch {
            score,
            ranges: vec![range],
        });
    }
    subsequence_match(haystack, needle_lower)
}

fn match_ascii(haystack: &[u8], needle: &[u8]) -> Option<TermMatch> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let last_start = haystack.len() - needle.len();
    let mut best: Option<(u32, Range<usize>)> = None;
    for start in 0..=last_start {
        if !haystack[start..start + needle.len()]
            .iter()
            .zip(needle)
            .all(|(left, right)| left.eq_ignore_ascii_case(right))
        {
            continue;
        }
        let score = if start == 0 {
            0
        } else if !haystack[start - 1].is_ascii_alphanumeric() {
            1
        } else {
            2
        };
        let range = start..start + needle.len();
        if score <= 1 {
            return Some(TermMatch {
                score,
                ranges: vec![range],
            });
        }
        if best.is_none() {
            best = Some((score, range));
        }
    }
    if let Some((score, range)) = best {
        return Some(TermMatch {
            score,
            ranges: vec![range],
        });
    }
    let mut ranges = Vec::new();
    let mut index = 0;
    for (offset, byte) in haystack.iter().enumerate() {
        if index < needle.len() && byte.eq_ignore_ascii_case(&needle[index]) {
            ranges.push(offset..offset + 1);
            index += 1;
            if index == needle.len() {
                break;
            }
        }
    }
    if index == needle.len() {
        Some(TermMatch {
            score: 3,
            ranges: merge_ranges(ranges),
        })
    } else {
        None
    }
}

fn boundary_score(haystack: &str, start: usize) -> u32 {
    if start == 0 {
        0
    } else if haystack[..start]
        .chars()
        .next_back()
        .is_some_and(|ch| !ch.is_alphanumeric())
    {
        1
    } else {
        2
    }
}

fn subsequence_match(haystack: &str, needle_lower: &str) -> Option<TermMatch> {
    let needle_chars: Vec<char> = needle_lower.chars().collect();
    if needle_chars.is_empty() {
        return None;
    }
    let mut ranges = Vec::new();
    let mut index = 0;
    for (start, ch) in haystack.char_indices() {
        for lower_ch in ch.to_lowercase() {
            if index < needle_chars.len() && lower_ch == needle_chars[index] {
                ranges.push(start..start + ch.len_utf8());
                index += 1;
                if index == needle_chars.len() {
                    break;
                }
            }
        }
        if index == needle_chars.len() {
            break;
        }
    }
    if index == needle_chars.len() {
        Some(TermMatch {
            score: 3,
            ranges: merge_ranges(ranges),
        })
    } else {
        None
    }
}

/// Lowercased text plus the original byte range behind every byte of the lowercase form.
fn lowercase_with_offsets(text: &str) -> (String, Vec<Range<usize>>) {
    let lower = text.to_lowercase();
    let mut offsets = Vec::with_capacity(lower.len());
    for (start, ch) in text.char_indices() {
        let range = start..start + ch.len_utf8();
        for lower_ch in ch.to_lowercase() {
            for _ in 0..lower_ch.len_utf8() {
                offsets.push(range.clone());
            }
        }
    }
    debug_assert_eq!(offsets.len(), lower.len());
    (lower, offsets)
}

fn merge_ranges(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_unstable_by_key(|range| (range.start, range.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if range.is_empty() {
            continue;
        }
        match merged.last_mut() {
            Some(last) if range.start <= last.end => {
                last.end = last.end.max(range.end);
            }
            _ => merged.push(range),
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn note(rel_path: &str) -> NoteEntry {
        NoteEntry {
            rel_path: rel_path.to_string(),
            abs_path: PathBuf::new(),
            size: 0,
            mtime_ns: 0,
        }
    }

    #[test]
    fn fuzzy_title_matches_subsequences_with_highlight_ranges() {
        let notes = vec![note("Projects/Project Plan.md"), note("Welcome.md")];
        let hits = fuzzy_title_hits(&notes, &BTreeSet::new(), "pp", 10);
        assert_eq!(hits.len(), 1);
        let hit = &hits[0];
        assert_eq!(hit.path, "Projects/Project Plan.md");
        assert_eq!(hit.folder, "Projects");
        assert_eq!(hit.title_ranges, vec![0..1, 8..9]);
        assert!(hit.folder_ranges.is_empty());
    }

    #[test]
    fn fuzzy_title_ranks_prefix_then_boundary_then_interior() {
        let notes = vec![
            note("Projects/Project Plan.md"),
            note("My Project.md"),
            note("Reproject.md"),
            note("Other.md"),
        ];
        let hits = fuzzy_title_hits(&notes, &BTreeSet::new(), "proj", 10);
        assert_eq!(
            hits.iter().map(|hit| hit.path.as_str()).collect::<Vec<_>>(),
            vec!["Projects/Project Plan.md", "My Project.md", "Reproject.md"]
        );
    }

    #[test]
    fn fuzzy_title_matches_folder_and_requires_all_terms() {
        let notes = vec![
            note("Archive/Plan.md"),
            note("Projects/Plan.md"),
            note("Archive/Other.md"),
        ];
        let hits = fuzzy_title_hits(&notes, &BTreeSet::new(), "arch plan", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "Archive/Plan.md");
        assert!(!hits[0].folder_ranges.is_empty());
        assert!(!hits[0].title_ranges.is_empty());
    }

    #[test]
    fn fuzzy_title_excludes_non_utf8_and_lists_all_notes_for_an_empty_query() {
        let notes = vec![note("Alpha.md"), note("Bad.md")];
        let excluded = BTreeSet::from(["Bad.md".to_string()]);
        let hits = fuzzy_title_hits(&notes, &excluded, "", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "Alpha.md");
        assert!(hits[0].title_ranges.is_empty());
        assert!(fuzzy_title_hits(&notes, &excluded, "bad", 10).is_empty());
    }

    #[test]
    fn fuzzy_title_matches_unicode_case_folding() {
        let notes = vec![note("Überblick.md")];
        let hits = fuzzy_title_hits(&notes, &BTreeSet::new(), "über", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title_ranges, vec![0..5]);
    }

    #[test]
    fn highlight_ranges_finds_terms_across_case_and_scripts() {
        let text = "The QUICK brown 本地优先 fox";
        let ranges = highlight_ranges(text, &["quick", "本地优先"]);
        assert_eq!(ranges.len(), 2);
        assert_eq!(&text[ranges[0].clone()], "QUICK");
        assert_eq!(&text[ranges[1].clone()], "本地优先");

        let ranges = highlight_ranges("quick quick", &["qui", "quick"]);
        assert_eq!(ranges, vec![0..5, 6..11]);
    }

    #[test]
    fn visible_rows_merges_title_and_content_without_duplicates() {
        let title_hits = fuzzy_title_hits(&[note("Alpha.md")], &BTreeSet::new(), "alpha", 10);
        let alpha_hit = SearchHit {
            path: "Alpha.md".into(),
            title: "Alpha".into(),
            snippet: "a quick fox".into(),
            line: 3,
            byte_offset: 2,
        };
        let title_only_hit = SearchHit {
            path: "Beta.md".into(),
            title: "Beta".into(),
            snippet: String::new(),
            line: 1,
            byte_offset: 0,
        };
        let rows = visible_rows(
            SearchScope::All,
            &title_hits,
            &[alpha_hit.clone(), title_only_hit],
            "quick alpha",
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].path, "Alpha.md");
        assert!(!rows[0].content);
        assert_eq!(rows[1].path, "Beta.md");
        assert!(rows[1].content);
        assert_eq!(rows[1].line, None);

        let rows = visible_rows(SearchScope::Content, &[], &[alpha_hit], "quick");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].line, Some(3));
        assert_eq!(rows[0].offset, Some(2));
        assert!(!rows[0].snippet.ranges.is_empty());
    }
}
