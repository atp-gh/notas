//! Rebuildable SQLite search index: FTS5 with the trigram tokenizer (CJK and substring
//! friendly) and a LIKE fallback for queries shorter than one trigram.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use thiserror::Error;

use crate::vault::{self, VaultError};

const SCHEMA_VERSION: i64 = 2;
const DEFAULT_SEARCH_LIMIT: usize = 50;

#[derive(Debug, Error)]
pub enum IndexError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Vault(#[from] VaultError),
    #[error("i/o error at {path}: {source}")]
    Io {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
}

pub type Result<T, E = IndexError> = std::result::Result<T, E>;

/// A full-text search result with enough context to jump to the matching source line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub path: String,
    pub title: String,
    pub snippet: String,
    /// One-based line number of the first match in the source.
    pub line: usize,
    /// UTF-8 byte offset of the first match in the source (0 when only the title matched).
    pub byte_offset: usize,
}

/// A file name / title match for quick open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickOpenHit {
    pub path: String,
    pub title: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexSyncReport {
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
    pub unchanged: usize,
    pub skipped_non_utf8: usize,
    /// Relative paths of notes that could not be indexed because they are not UTF-8.
    pub non_utf8_paths: Vec<String>,
}

/// SQLite-backed note index. The owning thread owns the connection.
pub struct Index {
    conn: Connection,
}

impl Index {
    /// Open (or create) the index database at `path`.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| IndexError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let conn = Connection::open(path)?;
        Self::from_connection(conn)
    }

    /// Open an in-memory index (used by tests and benchmarks).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn)
    }

    fn from_connection(conn: Connection) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let _mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version != SCHEMA_VERSION {
            // The index is always rebuildable, so a schema change resets it.
            conn.execute_batch(
                "DROP TRIGGER IF EXISTS notes_ai;
                 DROP TRIGGER IF EXISTS notes_ad;
                 DROP TRIGGER IF EXISTS notes_au;
                 DROP TABLE IF EXISTS notes_fts;
                 DROP TABLE IF EXISTS notes;
                 DROP TABLE IF EXISTS meta;",
            )?;
            conn.execute_batch(SCHEMA)?;
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        Ok(Self { conn })
    }

    /// Number of indexed notes.
    pub fn note_count(&self) -> Result<usize> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM notes", [], |row| row.get(0))?;
        Ok(count as usize)
    }

    /// Index or refresh one note from source text.
    pub fn upsert_source(
        &mut self,
        rel_path: &str,
        content: &str,
        size: u64,
        mtime_ns: u64,
    ) -> Result<bool> {
        let title = vault::note_title(rel_path);
        let hash = blake3::hash(content.as_bytes()).to_hex().to_string();
        let existing: Option<String> = self
            .conn
            .query_row(
                "SELECT hash FROM notes WHERE path = ?1",
                params![rel_path],
                |row| row.get(0),
            )
            .optional()?;
        if existing.as_deref() == Some(hash.as_str()) {
            self.conn.execute(
                "UPDATE notes SET size = ?2, mtime_ns = ?3 WHERE path = ?1",
                params![rel_path, size as i64, mtime_ns as i64],
            )?;
            return Ok(false);
        }
        self.conn.execute(
            "INSERT INTO notes (path, title, size, mtime_ns, hash, content)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(path) DO UPDATE SET
                 title = excluded.title,
                 size = excluded.size,
                 mtime_ns = excluded.mtime_ns,
                 hash = excluded.hash,
                 content = excluded.content",
            params![rel_path, title, size as i64, mtime_ns as i64, hash, content],
        )?;
        Ok(true)
    }

    /// Remove a note from the index.
    pub fn remove(&mut self, rel_path: &str) -> Result<bool> {
        let changed = self
            .conn
            .execute("DELETE FROM notes WHERE path = ?1", params![rel_path])?;
        Ok(changed > 0)
    }

    /// Reconcile the index with the vault on disk. Unchanged files (same size and mtime) are not
    /// read again unless `force` is set.
    pub fn sync_with_vault(&mut self, vault_root: &Path, force: bool) -> Result<IndexSyncReport> {
        let snapshot = vault::scan_vault(vault_root)?;
        let existing: HashMap<String, (u64, u64)> = {
            let mut stmt = self
                .conn
                .prepare("SELECT path, size, mtime_ns FROM notes")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)? as u64,
                    row.get::<_, i64>(2)? as u64,
                ))
            })?;
            let mut map = HashMap::new();
            for row in rows {
                let (path, size, mtime) = row?;
                map.insert(path, (size, mtime));
            }
            map
        };

        let mut report = IndexSyncReport::default();
        let mut seen = std::collections::HashSet::new();
        let scanned_paths: std::collections::HashSet<String> = snapshot
            .notes
            .iter()
            .map(|note| note.rel_path.clone())
            .collect();

        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<()> {
            for note in &snapshot.notes {
                seen.insert(note.rel_path.clone());
                let unchanged = !force
                    && existing
                        .get(&note.rel_path)
                        .is_some_and(|&(size, mtime)| size == note.size && mtime == note.mtime_ns);
                if unchanged {
                    report.unchanged += 1;
                    continue;
                }
                match vault::read_note(vault_root, &note.rel_path) {
                    Ok(content) => {
                        let is_new = !existing.contains_key(&note.rel_path);
                        let changed =
                            self.upsert_source(&note.rel_path, &content, note.size, note.mtime_ns)?;
                        if is_new {
                            report.added += 1;
                        } else if changed {
                            report.updated += 1;
                        } else {
                            report.unchanged += 1;
                        }
                    }
                    Err(VaultError::NotUtf8(_)) => {
                        report.skipped_non_utf8 += 1;
                        report.non_utf8_paths.push(note.rel_path.clone());
                        if self.remove(&note.rel_path)? {
                            report.removed += 1;
                        }
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            for path in existing.keys() {
                if !scanned_paths.contains(path) {
                    self.remove(path)?;
                    report.removed += 1;
                }
            }
            Ok(())
        })();

        match result {
            Ok(()) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(report)
            }
            Err(error) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    /// Full-text search. Uses FTS5 trigram matching when every term has at least three
    /// characters; otherwise falls back to a LIKE scan (bounded by `limit`). Title matches
    /// rank before path matches, and path matches before content-only matches.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        let limit = if limit == 0 {
            DEFAULT_SEARCH_LIMIT
        } else {
            limit
        };
        let terms: Vec<&str> = query.split_whitespace().collect();
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let use_fts = terms.iter().all(|term| term.chars().count() >= 3);
        let rows: Vec<(String, String, String)> = if use_fts {
            let expression = terms
                .iter()
                .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" AND ");
            let mut stmt = self.conn.prepare(
                "SELECT n.path, n.title, n.content
                 FROM notes_fts JOIN notes n ON n.id = notes_fts.rowid
                 WHERE notes_fts MATCH ?1
                 ORDER BY
                     (instr(highlight(notes_fts, 0, char(1), char(1)), char(1)) > 0) DESC,
                     (instr(highlight(notes_fts, 1, char(1), char(1)), char(1)) > 0) DESC,
                     bm25(notes_fts, 8.0, 2.0, 1.0)
                 LIMIT ?2",
            )?;
            let mapped = stmt.query_map(params![expression, limit as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            let mut sql = String::from("SELECT path, title, content FROM notes WHERE 1 = 1");
            let mut values: Vec<Value> = Vec::with_capacity(terms.len() + 1);
            for (index, term) in terms.iter().enumerate() {
                sql.push_str(&format!(
                    " AND (title LIKE ?{n} ESCAPE '\\' OR path LIKE ?{n} ESCAPE '\\' OR content LIKE ?{n} ESCAPE '\\')",
                    n = index + 1
                ));
                values.push(Value::Text(format!("%{}%", escape_like(term))));
            }
            let title_any = (1..=terms.len())
                .map(|n| format!("title LIKE ?{n} ESCAPE '\\'"))
                .collect::<Vec<_>>()
                .join(" OR ");
            let path_any = (1..=terms.len())
                .map(|n| format!("path LIKE ?{n} ESCAPE '\\'"))
                .collect::<Vec<_>>()
                .join(" OR ");
            sql.push_str(&format!(
                " ORDER BY CASE WHEN ({title_any}) THEN 0 WHEN ({path_any}) THEN 1 ELSE 2 END, length(path) LIMIT ?{}",
                terms.len() + 1
            ));
            values.push(Value::Integer(limit as i64));
            let mut stmt = self.conn.prepare(&sql)?;
            let mapped = stmt.query_map(params_from_iter(values.iter()), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        };

        Ok(rows
            .into_iter()
            .map(|(path, title, content)| build_hit(path, title, content, &terms))
            .collect())
    }

    /// Quick open by file name / title / path substring.
    pub fn quick_open(&self, query: &str, limit: usize) -> Result<Vec<QuickOpenHit>> {
        let limit = if limit == 0 {
            DEFAULT_SEARCH_LIMIT
        } else {
            limit
        };
        let trimmed = query.trim();
        let hits = if trimmed.is_empty() {
            let mut stmt = self
                .conn
                .prepare("SELECT path, title FROM notes ORDER BY path LIMIT ?1")?;
            let mapped = stmt.query_map(params![limit as i64], |row| {
                Ok(QuickOpenHit {
                    path: row.get(0)?,
                    title: row.get(1)?,
                })
            })?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            let pattern = format!("%{}%", escape_like(trimmed));
            let prefix = format!("{}%", escape_like(trimmed));
            let mut stmt = self.conn.prepare(
                "SELECT path, title FROM notes
                 WHERE path LIKE ?1 ESCAPE '\\' OR title LIKE ?1 ESCAPE '\\'
                 ORDER BY CASE WHEN title LIKE ?2 ESCAPE '\\' THEN 0 ELSE 1 END, length(path)
                 LIMIT ?3",
            )?;
            let mapped = stmt.query_map(params![pattern, prefix, limit as i64], |row| {
                Ok(QuickOpenHit {
                    path: row.get(0)?,
                    title: row.get(1)?,
                })
            })?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        };
        Ok(hits)
    }
}

fn build_hit(path: String, title: String, content: String, terms: &[&str]) -> SearchHit {
    let mut found: Option<usize> = None;
    for term in terms {
        if let Some(offset) = find_case_insensitive(&content, term) {
            found = Some(found.map_or(offset, |current| current.min(offset)));
        }
    }
    let (byte_offset, line) = match found {
        Some(offset) => {
            let line = 1 + content.as_bytes()[..offset]
                .iter()
                .filter(|&&byte| byte == b'\n')
                .count();
            (offset, line)
        }
        None => (0, 1),
    };
    // A title/path-only match has no source excerpt to jump to.
    let snippet = found
        .and_then(|offset| make_snippet(&content, offset))
        .unwrap_or_default();
    SearchHit {
        path,
        title,
        snippet,
        line,
        byte_offset,
    }
}

/// Case-insensitive search that returns the byte offset in the original string.
fn find_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    if let Some(offset) = haystack.find(needle) {
        return Some(offset);
    }
    let haystack_ascii = haystack.to_ascii_lowercase();
    let needle_ascii = needle.to_ascii_lowercase();
    if let Some(offset) = haystack_ascii.find(&needle_ascii) {
        return Some(offset);
    }
    let (lower, offsets) = lowercase_with_offsets(haystack);
    let needle_lower: String = needle.chars().flat_map(char::to_lowercase).collect();
    if needle_lower.is_empty() {
        return None;
    }
    lower.find(&needle_lower).map(|pos| offsets[pos].start)
}

/// Lowercased text plus the original byte range behind every byte of the lowercase form.
fn lowercase_with_offsets(text: &str) -> (String, Vec<std::ops::Range<usize>>) {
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

fn make_snippet(content: &str, offset: usize) -> Option<String> {
    if content.trim().is_empty() {
        return None;
    }
    let offset = offset.min(content.len());
    let mut start = content[..offset]
        .char_indices()
        .rev()
        .nth(60)
        .map(|(ix, _)| ix)
        .unwrap_or(0);
    let mut end = offset;
    let mut count = 0;
    for (ix, ch) in content[offset..].char_indices() {
        end = offset + ix + ch.len_utf8();
        count += 1;
        if count >= 140 {
            break;
        }
    }
    if start > 0 {
        // Avoid starting in the middle of a word when possible.
        if let Some(space) = content[start..offset].find(' ') {
            start += space + 1;
        }
    }
    let slice = &content[start..end];
    let mut snippet = String::new();
    if start > 0 {
        snippet.push('…');
    }
    let mut last_space = false;
    for ch in slice.chars() {
        if ch.is_whitespace() {
            if !last_space {
                snippet.push(' ');
                last_space = true;
            }
        } else {
            snippet.push(ch);
            last_space = false;
        }
    }
    if end < content.len() {
        snippet.push('…');
    }
    Some(snippet.trim().to_string())
}

fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

const SCHEMA: &str = r#"
CREATE TABLE notes (
    id INTEGER PRIMARY KEY,
    path TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL,
    size INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    hash TEXT NOT NULL,
    content TEXT NOT NULL
);
CREATE VIRTUAL TABLE notes_fts USING fts5(
    title,
    path,
    content,
    content='notes',
    content_rowid='id',
    tokenize='trigram'
);
CREATE TRIGGER notes_ai AFTER INSERT ON notes BEGIN
    INSERT INTO notes_fts(rowid, title, path, content) VALUES (new.id, new.title, new.path, new.content);
END;
CREATE TRIGGER notes_ad AFTER DELETE ON notes BEGIN
    INSERT INTO notes_fts(notes_fts, rowid, title, path, content) VALUES('delete', old.id, old.title, old.path, old.content);
END;
CREATE TRIGGER notes_au AFTER UPDATE ON notes BEGIN
    INSERT INTO notes_fts(notes_fts, rowid, title, path, content) VALUES('delete', old.id, old.title, old.path, old.content);
    INSERT INTO notes_fts(rowid, title, path, content) VALUES (new.id, new.title, new.path, new.content);
END;
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(dir: &Path, rel: &str, content: &str) {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn indexes_and_searches_english_and_chinese() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "alpha.md",
            "# Alpha\n\nThe quick brown fox jumps over the lazy dog.\nSecond line with unique_token.\n",
        );
        write(
            dir.path(),
            "notes/中文.md",
            "# 中文笔记\n\n本地优先的笔记软件，支持 S3 同步与高性能编辑。\n",
        );
        fs::create_dir_all(dir.path().join(".hidden")).unwrap();
        fs::write(dir.path().join(".hidden/hidden.md"), "secret").unwrap();

        let mut index = Index::open_in_memory().unwrap();
        let report = index.sync_with_vault(dir.path(), false).unwrap();
        assert_eq!(report.added, 2);
        assert_eq!(index.note_count().unwrap(), 2);

        let hits = index.search("unique_token", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "alpha.md");
        assert_eq!(hits[0].line, 4);
        assert!(hits[0].byte_offset > 0);
        assert!(hits[0].snippet.contains("unique_token"));

        // Multi-term FTS query.
        let hits = index.search("brown fox", 10).unwrap();
        assert_eq!(hits.len(), 1);

        // Chinese trigram search.
        let hits = index.search("本地优先", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "notes/中文.md");
        assert_eq!(hits[0].line, 3);
        assert!(hits[0].snippet.contains("本地优先"));

        // Two-character query falls back to LIKE.
        let hits = index.search("中文", 10).unwrap();
        assert_eq!(hits.len(), 1);

        // Wildcards and FTS syntax characters are treated literally.
        assert!(index.search("%_", 10).unwrap().is_empty());
        assert!(index.search("\"", 10).unwrap().is_empty());
        assert!(index.search("NEAR(", 10).unwrap().is_empty());
        assert!(index.search("  ", 10).unwrap().is_empty());
    }

    #[test]
    fn sync_detects_adds_updates_and_removals() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.md", "first version content");
        let mut index = Index::open_in_memory().unwrap();
        index.sync_with_vault(dir.path(), false).unwrap();

        let report = index.sync_with_vault(dir.path(), false).unwrap();
        assert_eq!(report.unchanged, 1);
        assert_eq!(report.added, 0);

        write(dir.path(), "a.md", "second version with different text");
        let report = index.sync_with_vault(dir.path(), false).unwrap();
        assert_eq!(report.updated, 1);
        assert!(
            index.search("version", 10).unwrap()[0]
                .snippet
                .contains("second")
        );

        write(dir.path(), "b.md", "brand new note");
        let report = index.sync_with_vault(dir.path(), false).unwrap();
        assert_eq!(report.added, 1);

        fs::remove_file(dir.path().join("a.md")).unwrap();
        let report = index.sync_with_vault(dir.path(), false).unwrap();
        assert_eq!(report.removed, 1);
        assert_eq!(index.note_count().unwrap(), 1);

        // Force re-reads even when size/mtime look unchanged.
        let report = index.sync_with_vault(dir.path(), true).unwrap();
        assert!(report.unchanged >= 1);
        assert_eq!(index.note_count().unwrap(), 1);
    }

    #[test]
    fn non_utf8_notes_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("bad.md"), [0xff, 0xfe, 0x00]).unwrap();
        write(dir.path(), "good.md", "nothing to see");
        let mut index = Index::open_in_memory().unwrap();
        let report = index.sync_with_vault(dir.path(), false).unwrap();
        assert_eq!(report.skipped_non_utf8, 1);
        assert_eq!(report.non_utf8_paths, vec!["bad.md".to_string()]);
        assert_eq!(index.note_count().unwrap(), 1);
    }

    #[test]
    fn quick_open_matches_paths_and_prefixes() {
        let mut index = Index::open_in_memory().unwrap();
        index
            .upsert_source("folder/Project Plan.md", "plan", 4, 0)
            .unwrap();
        index
            .upsert_source("Other/my project.md", "notes", 5, 0)
            .unwrap();
        index.upsert_source("Zeta.md", "zeta", 4, 0).unwrap();
        let hits = index.quick_open("proj", 10).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].path, "folder/Project Plan.md");
        let all = index.quick_open("", 10).unwrap();
        assert_eq!(all.len(), 3);
        // LIKE wildcards are literal.
        assert!(index.quick_open("%", 10).unwrap().is_empty());
        assert!(index.quick_open("_", 10).unwrap().is_empty());
    }

    #[test]
    fn search_respects_limit_and_ranks() {
        let mut index = Index::open_in_memory().unwrap();
        for i in 0..10 {
            index
                .upsert_source(&format!("note{i}.md"), "repeated keyword content", 20, 0)
                .unwrap();
        }
        assert_eq!(index.search("keyword", 3).unwrap().len(), 3);
    }

    #[test]
    fn search_prioritizes_title_then_path_then_content() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "alpha.md", "# Alpha\n\nthe quick brown fox\n");
        write(dir.path(), "Quick.md", "# Note\n\nnothing relevant here\n");
        write(
            dir.path(),
            "folder/quick/Source.md",
            "# Source\n\nother text\n",
        );
        let mut index = Index::open_in_memory().unwrap();
        index.sync_with_vault(dir.path(), false).unwrap();

        let hits = index.search("quick", 10).unwrap();
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].path, "Quick.md");
        assert_eq!(hits[1].path, "folder/quick/Source.md");
        assert_eq!(hits[2].path, "alpha.md");
        // Title/path-only matches carry no source excerpt to jump to.
        assert!(hits[0].snippet.is_empty());
        assert!(hits[1].snippet.is_empty());
        assert_eq!(hits[0].line, 1);
        assert_eq!(hits[0].byte_offset, 0);
        assert!(hits[2].snippet.contains("quick"));
    }

    #[test]
    fn search_matches_paths_for_short_and_long_terms() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "projects/archive/Note.md",
            "# Note\n\nno query term here\n",
        );
        write(dir.path(), "Alpha.md", "# Alpha\n\nno query term here\n");
        let mut index = Index::open_in_memory().unwrap();
        index.sync_with_vault(dir.path(), false).unwrap();

        for query in ["projects", "archive", "ar"] {
            let hits = index.search(query, 10).unwrap();
            assert_eq!(hits.len(), 1, "query {query}");
            assert_eq!(hits[0].path, "projects/archive/Note.md", "query {query}");
        }
    }

    #[test]
    fn short_queries_rank_title_before_content() {
        let mut index = Index::open_in_memory().unwrap();
        index
            .upsert_source("other.md", "note with ab text", 17, 0)
            .unwrap();
        index.upsert_source("ab.md", "unrelated", 9, 0).unwrap();
        let hits = index.search("AB", 10).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].path, "ab.md");
    }

    #[test]
    fn unicode_case_insensitive_offsets() {
        let mut index = Index::open_in_memory().unwrap();
        index
            .upsert_source("unicode.md", "Intro\n\nÜber alles\n", 20, 0)
            .unwrap();
        let hits = index.search("über", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 3);
        assert_eq!(hits[0].byte_offset, 7);
        assert!(hits[0].snippet.contains("Über"));
    }
}
