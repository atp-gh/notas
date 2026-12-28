//! Rebuildable SQLite search index: FTS5 with the trigram tokenizer (CJK and substring
//! friendly) and a LIKE fallback for queries shorter than one trigram.

use std::path::Path;

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use thiserror::Error;

use crate::vault::{self, VaultError};

const SCHEMA_VERSION: i64 = 3;
const DEFAULT_SEARCH_LIMIT: usize = 50;
/// Populate the FTS index in one pass when creating a fresh index of at least this size.
const BULK_FRESH_THRESHOLD: usize = 64;
const INSERT_NOTE_SQL: &str =
    "INSERT INTO notes (path, title, path_lower, title_lower, size, mtime_ns, hash, content)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(path) DO UPDATE SET
                 title = excluded.title,
                 path_lower = excluded.path_lower,
                 title_lower = excluded.title_lower,
                 size = excluded.size,
                 mtime_ns = excluded.mtime_ns,
                 hash = excluded.hash,
                 content = excluded.content";
const UPDATE_METADATA_SQL: &str = "UPDATE notes SET size = ?2, mtime_ns = ?3 WHERE path = ?1";
const SELECT_HASH_SQL: &str = "SELECT hash FROM notes WHERE path = ?1";
const DELETE_NOTE_SQL: &str = "DELETE FROM notes WHERE path = ?1";
const DROP_TRIGGERS_SQL: &str = "DROP TRIGGER IF EXISTS notes_ai; DROP TRIGGER IF EXISTS notes_ad; DROP TRIGGER IF EXISTS notes_au;";
const DROP_TABLES_SQL: &str = "DROP TABLE IF EXISTS notes_fts;
                 DROP TABLE IF EXISTS notes;
                 DROP TABLE IF EXISTS meta;";
const POPULATE_FTS_SQL: &str = "INSERT INTO notes_fts(rowid, title, path, content) SELECT id, title, path, content FROM notes;";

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
        // A larger page cache cuts pager churn while bulk-building the FTS index and running
        // full-vault reconciliation scans.
        conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA cache_size=-16384;")?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version != SCHEMA_VERSION {
            // The index is always rebuildable, so a schema change resets it.
            conn.execute_batch(DROP_TRIGGERS_SQL)?;
            conn.execute_batch(DROP_TABLES_SQL)?;
            let schema = format!("{SCHEMA_SQL}{TRIGGERS_SQL}");
            conn.execute_batch(&schema)?;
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
        let existing = read_stored_hash(&self.conn, rel_path)?;
        if existing.as_deref() == Some(hash.as_str()) {
            self.update_metadata(rel_path, size, mtime_ns)?;
            return Ok(false);
        }
        write_note_row(&self.conn, rel_path, &title, &hash, content, size, mtime_ns)?;
        Ok(true)
    }

    fn update_metadata(&self, rel_path: &str, size: u64, mtime_ns: u64) -> Result<()> {
        self.conn
            .prepare_cached(UPDATE_METADATA_SQL)?
            .execute(params![rel_path, size as i64, mtime_ns as i64])?;
        Ok(())
    }

    /// Remove a note from the index.
    pub fn remove(&mut self, rel_path: &str) -> Result<bool> {
        let changed = self
            .conn
            .prepare_cached(DELETE_NOTE_SQL)?
            .execute(params![rel_path])?;
        Ok(changed > 0)
    }

    /// Reconcile the index with the vault on disk. Unchanged files (same size and mtime) are not
    /// read again unless `force` is set.
    pub fn sync_with_vault(&mut self, vault_root: &Path, force: bool) -> Result<IndexSyncReport> {
        let snapshot = vault::scan_vault(vault_root)?;
        let mut existing: Vec<(String, ExistingNote)> = {
            let mut stmt = self
                .conn
                .prepare("SELECT path, size, mtime_ns FROM notes")?;
            let mapped = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    ExistingNote {
                        size: row.get::<_, i64>(1)? as u64,
                        mtime_ns: row.get::<_, i64>(2)? as u64,
                    },
                ))
            })?;
            let mut rows = Vec::new();
            for row in mapped {
                rows.push(row?);
            }
            rows
        };
        existing.sort_unstable_by(|left, right| left.0.cmp(&right.0));

        let mut report = IndexSyncReport::default();
        if existing.is_empty() && snapshot.notes.len() >= BULK_FRESH_THRESHOLD {
            return self.bulk_build_fresh(&snapshot.notes, report);
        }

        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<()> {
            let mut existing_iter = existing.into_iter().peekable();
            for note in &snapshot.notes {
                while existing_iter
                    .peek()
                    .is_some_and(|(path, _)| path.as_str() < note.rel_path.as_str())
                {
                    if let Some((path, _)) = existing_iter.next() {
                        self.remove(&path)?;
                        report.removed += 1;
                    }
                }
                let previous = match existing_iter.peek() {
                    Some((path, _)) if path == &note.rel_path => {
                        existing_iter.next().map(|(_, existing)| existing)
                    }
                    _ => None,
                };
                let unchanged = !force
                    && previous.as_ref().is_some_and(|note_existing| {
                        note_existing.size == note.size && note_existing.mtime_ns == note.mtime_ns
                    });
                if unchanged {
                    report.unchanged += 1;
                    continue;
                }
                match read_snapshot_note(note)? {
                    Some(content) => {
                        let title = vault::note_title(&note.rel_path);
                        let hash = blake3::hash(content.as_bytes()).to_hex().to_string();
                        if previous.is_some() {
                            let stored = read_stored_hash(&self.conn, &note.rel_path)?;
                            if stored.as_deref() == Some(hash.as_str()) {
                                self.update_metadata(&note.rel_path, note.size, note.mtime_ns)?;
                                report.unchanged += 1;
                            } else {
                                write_note_row(
                                    &self.conn,
                                    &note.rel_path,
                                    &title,
                                    &hash,
                                    &content,
                                    note.size,
                                    note.mtime_ns,
                                )?;
                                report.updated += 1;
                            }
                        } else {
                            write_note_row(
                                &self.conn,
                                &note.rel_path,
                                &title,
                                &hash,
                                &content,
                                note.size,
                                note.mtime_ns,
                            )?;
                            report.added += 1;
                        }
                    }
                    None => {
                        report.skipped_non_utf8 += 1;
                        report.non_utf8_paths.push(note.rel_path.clone());
                        if self.remove(&note.rel_path)? {
                            report.removed += 1;
                        }
                    }
                }
            }
            for (path, _) in existing_iter {
                self.remove(&path)?;
                report.removed += 1;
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

    /// Insert a fresh batch with FTS triggers disabled, then populate the FTS index in one pass.
    fn bulk_build_fresh(
        &mut self,
        notes: &[vault::NoteEntry],
        mut report: IndexSyncReport,
    ) -> Result<IndexSyncReport> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        self.conn.execute_batch(DROP_TRIGGERS_SQL)?;
        let result = (|| -> Result<()> {
            {
                let mut insert = self.conn.prepare_cached(INSERT_NOTE_SQL)?;
                for note in notes {
                    let Some(content) = read_snapshot_note(note)? else {
                        report.skipped_non_utf8 += 1;
                        report.non_utf8_paths.push(note.rel_path.clone());
                        continue;
                    };
                    let title = vault::note_title(&note.rel_path);
                    let path_lower = search_lowercase(&note.rel_path);
                    let title_lower = search_lowercase(&title);
                    let hash = blake3::hash(content.as_bytes()).to_hex().to_string();
                    insert.execute(params![
                        note.rel_path,
                        title,
                        path_lower,
                        title_lower,
                        note.size as i64,
                        note.mtime_ns as i64,
                        hash,
                        content
                    ])?;
                    report.added += 1;
                }
            }
            self.conn.execute_batch(POPULATE_FTS_SQL)?;
            self.conn.execute_batch(TRIGGERS_SQL)?;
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
            // Ranking checks the pre-lowercased title/path columns with `instr` instead of
            // `highlight()`, which has to tokenize and copy both columns for every match.
            let title_any = terms
                .iter()
                .enumerate()
                .map(|(index, _)| format!("instr(n.title_lower, ?{}) > 0", index + 2))
                .collect::<Vec<_>>()
                .join(" OR ");
            let path_any = terms
                .iter()
                .enumerate()
                .map(|(index, _)| format!("instr(n.path_lower, ?{}) > 0", index + 2))
                .collect::<Vec<_>>()
                .join(" OR ");
            let sql = format!(
                "SELECT n.path, n.title, n.content
                 FROM notes_fts JOIN notes n ON n.id = notes_fts.rowid
                 WHERE notes_fts MATCH ?1
                 ORDER BY CASE
                     WHEN {title_any} THEN 0
                     WHEN {path_any} THEN 1
                     ELSE 2
                 END, bm25(notes_fts, 8.0, 2.0, 1.0)
                 LIMIT ?{limit_param}",
                limit_param = terms.len() + 2
            );
            let mut values = Vec::with_capacity(terms.len() + 2);
            values.push(Value::Text(expression));
            for term in &terms {
                values.push(Value::Text(search_lowercase(term)));
            }
            values.push(Value::Integer(limit as i64));
            let mut stmt = self.conn.prepare_cached(&sql)?;
            let mapped = stmt.query_map(params_from_iter(values.iter()), |row| {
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
            let lowered = search_lowercase(trimmed);
            let mut stmt = self.conn.prepare_cached(
                "SELECT path, title FROM notes
                 WHERE instr(path_lower, ?1) > 0 OR instr(title_lower, ?1) > 0
                 ORDER BY CASE WHEN instr(title_lower, ?1) = 1 THEN 0 ELSE 1 END, length(path)
                 LIMIT ?2",
            )?;
            let mapped = stmt.query_map(params![lowered, limit as i64], |row| {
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
    if needle.is_ascii() {
        if let Some(offset) = find_ascii_case_insensitive(haystack.as_bytes(), needle.as_bytes()) {
            return Some(offset);
        }
        if haystack.is_ascii() {
            return None;
        }
    }
    let needle_lower: String = needle.chars().flat_map(char::to_lowercase).collect();
    find_lowercase_match(haystack, &needle_lower)
}

fn find_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let last_start = haystack.len() - needle.len();
    let first = needle[0];
    for start in 0..=last_start {
        if haystack[start].eq_ignore_ascii_case(&first)
            && haystack[start..start + needle.len()]
                .iter()
                .zip(needle)
                .all(|(left, right)| left.eq_ignore_ascii_case(right))
        {
            return Some(start);
        }
    }
    None
}

/// KMP match of a lowercased needle against the lowercase stream of `haystack`, mapping the
/// match back to the original byte offset without building a per-byte offset table.
fn find_lowercase_match(haystack: &str, needle_lower: &str) -> Option<usize> {
    let needle = needle_lower.as_bytes();
    let needle_len = needle.len();
    if needle_len == 0 {
        return None;
    }
    let mut failure = vec![0usize; needle_len];
    let mut matched = 0;
    for index in 1..needle_len {
        while matched > 0 && needle[index] != needle[matched] {
            matched = failure[matched - 1];
        }
        if needle[index] == needle[matched] {
            matched += 1;
        }
        failure[index] = matched;
    }

    let mut matched = 0;
    let mut stream_len = 0usize;
    let mut starts = vec![0usize; needle_len];
    for (start, ch) in haystack.char_indices() {
        let mut buf = [0u8; 4];
        for lower_ch in ch.to_lowercase() {
            for &byte in lower_ch.encode_utf8(&mut buf).as_bytes() {
                starts[stream_len % needle_len] = start;
                stream_len += 1;
                while matched > 0 && needle[matched] != byte {
                    matched = failure[matched - 1];
                }
                if needle[matched] == byte {
                    matched += 1;
                    if matched == needle_len {
                        return Some(starts[(stream_len - needle_len) % needle_len]);
                    }
                }
            }
        }
    }
    None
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

/// Case-fold display text for the index's `title_lower` / `path_lower` ranking columns.
fn search_lowercase(text: &str) -> String {
    if text.is_ascii() {
        text.to_ascii_lowercase()
    } else {
        text.chars().flat_map(char::to_lowercase).collect()
    }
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

struct ExistingNote {
    size: u64,
    mtime_ns: u64,
}

fn read_stored_hash(conn: &Connection, rel_path: &str) -> Result<Option<String>> {
    let mut stmt = conn.prepare_cached(SELECT_HASH_SQL)?;
    Ok(stmt
        .query_row(params![rel_path], |row| row.get::<_, String>(0))
        .optional()?)
}

fn read_snapshot_note(note: &vault::NoteEntry) -> Result<Option<String>> {
    let bytes = std::fs::read(&note.abs_path).map_err(|source| {
        IndexError::Vault(VaultError::Io {
            path: note.abs_path.clone(),
            source,
        })
    })?;
    Ok(String::from_utf8(bytes).ok())
}

fn write_note_row(
    conn: &Connection,
    rel_path: &str,
    title: &str,
    hash: &str,
    content: &str,
    size: u64,
    mtime_ns: u64,
) -> Result<()> {
    let path_lower = search_lowercase(rel_path);
    let title_lower = search_lowercase(title);
    conn.prepare_cached(INSERT_NOTE_SQL)?.execute(params![
        rel_path,
        title,
        path_lower,
        title_lower,
        size as i64,
        mtime_ns as i64,
        hash,
        content
    ])?;
    Ok(())
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE notes (
    id INTEGER PRIMARY KEY,
    path TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL,
    path_lower TEXT NOT NULL,
    title_lower TEXT NOT NULL,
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
"#;

const TRIGGERS_SQL: &str = r#"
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
    fn fresh_large_bulk_build_rebuilds_fts_and_keeps_triggers() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..BULK_FRESH_THRESHOLD {
            write(
                dir.path(),
                &format!("notes/note-{index:03}.md"),
                &format!("# Note {index}\n\nbulk marker content {index}\n"),
            );
        }
        fs::write(dir.path().join("bad.md"), [0xff, 0xfe, 0x00]).unwrap();

        let mut index = Index::open_in_memory().unwrap();
        let report = index.sync_with_vault(dir.path(), false).unwrap();
        assert_eq!(report.added, BULK_FRESH_THRESHOLD);
        assert_eq!(report.skipped_non_utf8, 1);
        assert_eq!(index.note_count().unwrap(), BULK_FRESH_THRESHOLD);
        assert_eq!(index.search("bulk marker", 5).unwrap().len(), 5);

        write(
            dir.path(),
            "notes/note-000.md",
            "# Note 0\n\nupdated trigger token\n",
        );
        fs::remove_file(dir.path().join("notes/note-001.md")).unwrap();
        write(dir.path(), "extra.md", "# Extra\n\nnewnote trigger token\n");

        let report = index.sync_with_vault(dir.path(), false).unwrap();
        assert_eq!(report.added, 1);
        assert_eq!(report.updated, 1);
        assert_eq!(report.removed, 1);
        assert_eq!(
            index.search("updated", 5).unwrap()[0].path,
            "notes/note-000.md"
        );
        assert_eq!(index.search("newnote", 5).unwrap()[0].path, "extra.md");
        assert_eq!(
            index.search("bulk marker", 100).unwrap().len(),
            BULK_FRESH_THRESHOLD - 2
        );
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
