//! Vault scanning and file operations. The vault directory is the source of truth:
//! plain UTF-8 Markdown files and attachments, with hidden paths and symlinks ignored.

use std::fs::{self, File, OpenOptions};
use std::io::{Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use thiserror::Error;
use uuid::Uuid;

/// A Markdown note discovered in the vault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteEntry {
    /// Vault-relative path using `/` separators.
    pub rel_path: String,
    pub abs_path: PathBuf,
    pub size: u64,
    /// Modification time in nanoseconds since the Unix epoch, saturating at `u64::MAX`.
    pub mtime_ns: u64,
}

/// Any regular file discovered in the vault (used by sync and indexing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub rel_path: String,
    pub abs_path: PathBuf,
    pub size: u64,
    pub mtime_ns: u64,
}

/// Result of scanning a vault directory.
#[derive(Debug, Clone, Default)]
pub struct VaultSnapshot {
    /// Markdown notes, sorted by relative path.
    pub notes: Vec<NoteEntry>,
    /// Visible directories (including empty ones), sorted by relative path.
    pub dirs: Vec<String>,
}

#[derive(Debug, Error)]
pub enum VaultError {
    #[error("invalid vault path: {0}")]
    InvalidPath(String),
    #[error("path is not a Markdown note: {0}")]
    NotANote(String),
    #[error("invalid file name: {0}")]
    InvalidFilename(String),
    #[error("note already exists: {0}")]
    AlreadyExists(String),
    #[error("folder already exists: {0}")]
    FolderAlreadyExists(String),
    #[error("note is not valid UTF-8: {0}")]
    NotUtf8(String),
    #[error("failed to move note to trash: {0}")]
    Trash(String),
    #[error("i/o error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

pub type Result<T, E = VaultError> = std::result::Result<T, E>;

fn io_error(path: impl Into<PathBuf>, source: std::io::Error) -> VaultError {
    VaultError::Io {
        path: path.into(),
        source,
    }
}

/// Reserved top-level directory for managed attachments and images. The leading underscore
/// marks it as internal, and it is excluded from the file tree and index.
pub const ASSETS_DIR: &str = "_assets";

/// Hidden files and directories (dot-prefixed) are never shown, indexed, or synced.
pub fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.')
}

/// Whether a vault-relative path is inside the reserved [`ASSETS_DIR`] subtree.
pub fn is_assets_path(rel: &str) -> bool {
    rel.split('/').next() == Some(ASSETS_DIR)
}

/// Whether the file name has the Markdown extension (ASCII case-insensitive).
pub fn is_markdown_filename(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
}

/// Whether a vault-relative path is valid without allocating a platform path.
///
/// Rejects empty paths, absolute paths, `.`/`..` components, backslashes, NUL bytes,
/// and hidden components.
pub fn is_valid_rel_path(rel: &str) -> bool {
    let bytes = rel.as_bytes();
    if bytes.is_empty() || bytes[0] == b'/' {
        return false;
    }
    let mut component_start = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' | 0 => return false,
            b'/' => {
                if index == component_start || bytes[component_start] == b'.' {
                    return false;
                }
                component_start = index + 1;
            }
            _ => {}
        }
        index += 1;
    }
    // Rejects a trailing slash and dot-only or hidden last components.
    component_start < bytes.len() && bytes[component_start] != b'.'
}

/// Validate a vault-relative path and convert it to a platform path.
///
/// Rejects empty paths, absolute paths, `.`/`..` components, backslashes, NUL bytes,
/// and hidden components.
pub fn validate_rel_path(rel: &str) -> Result<PathBuf> {
    if !is_valid_rel_path(rel) {
        return Err(VaultError::InvalidPath(rel.to_string()));
    }
    let mut path = PathBuf::new();
    for part in rel.split('/') {
        path.push(part);
    }
    Ok(path)
}

/// Join a validated relative path to the vault root.
pub fn resolve_rel(root: &Path, rel: &str) -> Result<PathBuf> {
    Ok(root.join(validate_rel_path(rel)?))
}

/// Convert an absolute path inside the vault to a `/`-separated relative path.
pub fn relative_path(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(name) => parts.push(name.to_str()?.to_string()),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn mtime_ns(metadata: &fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn scan_internal(root: &Path, notes_only: bool) -> Result<(Vec<FileEntry>, Vec<String>)> {
    let metadata = fs::metadata(root).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            VaultError::InvalidPath(format!(
                "vault directory does not exist: {}",
                root.display()
            ))
        } else {
            io_error(root, error)
        }
    })?;
    if !metadata.is_dir() {
        return Err(VaultError::InvalidPath(format!(
            "vault path is not a directory: {}",
            root.display()
        )));
    }

    let mut files = Vec::new();
    let mut dirs = Vec::new();
    let mut pending: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), String::new())];

    while let Some((dir_abs, dir_rel)) = pending.pop() {
        let entries = fs::read_dir(&dir_abs).map_err(|error| io_error(&dir_abs, error))?;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(io_error(&dir_abs, error)),
            };
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if is_hidden_name(name_str) {
                continue;
            }
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(io_error(entry.path(), error)),
            };
            if file_type.is_symlink() {
                continue;
            }
            let rel = if dir_rel.is_empty() {
                name_str.to_string()
            } else {
                let mut rel = String::with_capacity(dir_rel.len() + 1 + name_str.len());
                rel.push_str(&dir_rel);
                rel.push('/');
                rel.push_str(name_str);
                rel
            };
            let abs = entry.path();
            if file_type.is_dir() {
                if notes_only && is_assets_path(&rel) {
                    continue;
                }
                dirs.push(rel.clone());
                pending.push((abs, rel));
            } else if file_type.is_file() {
                let metadata = match entry.metadata() {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(io_error(&abs, error)),
                };
                if notes_only && !is_markdown_filename(name_str) {
                    continue;
                }
                files.push(FileEntry {
                    rel_path: rel,
                    abs_path: abs,
                    size: metadata.len(),
                    mtime_ns: mtime_ns(&metadata),
                });
            }
        }
    }

    // Relative paths are unique within a vault, so an unstable sort avoids the auxiliary
    // buffer and bookkeeping of the stable sort.
    files.sort_unstable_by(|a, b| a.rel_path.cmp(&b.rel_path));
    dirs.sort_unstable();
    Ok((files, dirs))
}

/// Scan every visible regular file in the vault (used for syncing).
pub fn scan_files(root: &Path) -> Result<Vec<FileEntry>> {
    Ok(scan_internal(root, false)?.0)
}

/// Scan Markdown notes and visible directories in the vault. The reserved `_assets/` subtree is
/// excluded from the file tree and index even though it is still synced as ordinary files.
pub fn scan_vault(root: &Path) -> Result<VaultSnapshot> {
    let (files, dirs) = scan_internal(root, true)?;
    let notes = files
        .into_iter()
        .map(|file| NoteEntry {
            rel_path: file.rel_path,
            abs_path: file.abs_path,
            size: file.size,
            mtime_ns: file.mtime_ns,
        })
        .collect();
    Ok(VaultSnapshot { notes, dirs })
}

/// Read a note as UTF-8.
pub fn read_note(root: &Path, rel: &str) -> Result<String> {
    let rel_path = validate_rel_path(rel)?;
    if !is_markdown_filename(rel.rsplit('/').next().unwrap_or(rel)) {
        return Err(VaultError::NotANote(rel.to_string()));
    }
    let abs = root.join(rel_path);
    let bytes = fs::read(&abs).map_err(|error| io_error(&abs, error))?;
    String::from_utf8(bytes).map_err(|_| VaultError::NotUtf8(rel.to_string()))
}

/// Read a note's raw bytes without requiring UTF-8.
pub fn read_note_bytes(root: &Path, rel: &str) -> Result<Vec<u8>> {
    let abs = root.join(validate_rel_path(rel)?);
    fs::read(&abs).map_err(|error| io_error(&abs, error))
}

/// Check that no existing component of `rel` is a symlink.
fn ensure_no_symlinks(root: &Path, rel: &str) -> Result<()> {
    let mut current = root.to_path_buf();
    for part in rel.split('/') {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(VaultError::InvalidPath(rel.to_string()));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(&current, error)),
        }
    }
    Ok(())
}

/// Check that no existing component of `rel` is a symlink, and that the target
/// is not a directory.
fn ensure_regular_target(root: &Path, rel: &str, path: &Path) -> Result<()> {
    ensure_no_symlinks(root, rel)?;
    if let Ok(metadata) = fs::metadata(path)
        && metadata.is_dir()
    {
        return Err(VaultError::InvalidPath(rel.to_string()));
    }
    Ok(())
}

/// Atomically write bytes to a vault-relative path (temp file + fsync + rename).
pub fn atomic_write_bytes(root: &Path, rel: &str, bytes: &[u8]) -> Result<()> {
    let rel_path = validate_rel_path(rel)?;
    let target = root.join(&rel_path);
    ensure_regular_target(root, rel, &target)?;
    let parent = target
        .parent()
        .ok_or_else(|| VaultError::InvalidPath(rel.to_string()))?
        .to_path_buf();
    fs::create_dir_all(&parent).map_err(|error| io_error(&parent, error))?;

    // Permissions of an existing note are preserved across rewrites. On Windows the only file
    // permission is the read-only attribute; copying it onto the temporary file would both make
    // the replacement fail and leave the temporary file undeletable.
    #[cfg(not(windows))]
    let existing_permissions = fs::metadata(&target).ok().map(|meta| meta.permissions());

    let temp = parent.join(format!(".notas-tmp-{}", Uuid::now_v7()));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)
            .map_err(|error| io_error(&temp, error))?;
        file.write_all(bytes)
            .map_err(|error| io_error(&temp, error))?;
        file.sync_all().map_err(|error| io_error(&temp, error))?;
        #[cfg(not(windows))]
        if let Some(permissions) = existing_permissions {
            fs::set_permissions(&temp, permissions).map_err(|error| io_error(&temp, error))?;
        }
        crate::fsutil::replace_file(&temp, &target).map_err(|error| io_error(&target, error))?;
        if let Ok(dir) = File::open(&parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Atomically write a UTF-8 note.
pub fn atomic_write_note(root: &Path, rel: &str, contents: &str) -> Result<()> {
    validate_rel_path(rel)?;
    if !is_markdown_filename(rel.rsplit('/').next().unwrap_or(rel)) {
        return Err(VaultError::NotANote(rel.to_string()));
    }
    atomic_write_bytes(root, rel, contents.as_bytes())
}

/// Write a new asset below `_assets/`, linking the completed temporary file into place without
/// replacing an existing destination. The writer rewinds its source before each collision retry.
fn write_new_asset(
    root: &Path,
    preferred_name: &str,
    mut write_contents: impl FnMut(&mut File) -> Result<()>,
) -> Result<String> {
    let name = validate_filename(preferred_name)?;
    let assets = root.join(ASSETS_DIR);
    ensure_no_symlinks(root, ASSETS_DIR)?;
    fs::create_dir_all(&assets).map_err(|error| io_error(&assets, error))?;
    ensure_no_symlinks(root, ASSETS_DIR)?;

    let name_path = Path::new(name);
    let stem = name_path
        .file_stem()
        .and_then(|part| part.to_str())
        .unwrap_or("image");
    let extension = name_path.extension().and_then(|part| part.to_str());

    for index in 0..10_000 {
        let candidate_name = if index == 0 {
            name.to_string()
        } else if let Some(extension) = extension {
            format!("{stem}-{index}.{extension}")
        } else {
            format!("{stem}-{index}")
        };
        let rel = format!("{ASSETS_DIR}/{candidate_name}");
        let target = root.join(validate_rel_path(&rel)?);
        match fs::symlink_metadata(&target) {
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(&target, error)),
        }

        let temp = assets.join(format!(".notas-tmp-{}", Uuid::now_v7()));
        let attempt = (|| -> Result<()> {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temp)
                .map_err(|error| io_error(&temp, error))?;
            write_contents(&mut file)?;
            file.sync_all().map_err(|error| io_error(&temp, error))?;
            fs::hard_link(&temp, &target).map_err(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    VaultError::AlreadyExists(rel.clone())
                } else {
                    io_error(&target, error)
                }
            })?;
            Ok(())
        })();
        let _ = fs::remove_file(&temp);

        match attempt {
            Ok(()) => {
                if let Ok(dir) = File::open(&assets) {
                    let _ = dir.sync_all();
                }
                return Ok(rel);
            }
            Err(VaultError::AlreadyExists(_)) => continue,
            Err(error) => return Err(error),
        }
    }

    Err(VaultError::AlreadyExists(format!(
        "no free asset name for {name}"
    )))
}

/// Import an external file into `_assets/`. Files already inside the vault are referenced in place.
pub fn import_asset_file(
    root: &Path,
    source: &Path,
    preferred_name: Option<&str>,
) -> Result<String> {
    let metadata = fs::metadata(source).map_err(|error| io_error(source, error))?;
    if !metadata.is_file() {
        return Err(VaultError::InvalidPath(source.display().to_string()));
    }

    let canonical_root = fs::canonicalize(root).map_err(|error| io_error(root, error))?;
    let canonical_source = fs::canonicalize(source).map_err(|error| io_error(source, error))?;
    if canonical_source.starts_with(&canonical_root) {
        let rel = relative_path(&canonical_root, &canonical_source)
            .ok_or_else(|| VaultError::InvalidPath(source.display().to_string()))?;
        validate_rel_path(&rel)?;
        return Ok(rel);
    }

    let name = match preferred_name {
        Some(name) => name,
        None => source
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| VaultError::InvalidFilename(source.display().to_string()))?,
    };
    let mut source_file = File::open(source).map_err(|error| io_error(source, error))?;
    write_new_asset(root, name, |temp| {
        source_file
            .rewind()
            .map_err(|error| io_error(source, error))?;
        std::io::copy(&mut source_file, temp).map_err(|error| io_error(source, error))?;
        Ok(())
    })
}

/// Import encoded attachment bytes into `_assets/` without overwriting an existing file.
pub fn import_asset_bytes(root: &Path, preferred_name: &str, bytes: &[u8]) -> Result<String> {
    write_new_asset(root, preferred_name, |temp| {
        temp.write_all(bytes)
            .map_err(|error| io_error(preferred_name, error))
    })
}

/// Build the relative path of a new note inside `dir_rel` (`None` or empty for the root).
pub fn unique_note_rel(root: &Path, dir_rel: Option<&str>, stem: &str) -> Result<String> {
    let prefix = match dir_rel {
        None => String::new(),
        Some("") => String::new(),
        Some(dir) => {
            validate_rel_path(dir)?;
            let dir_abs = root.join(validate_rel_path(dir)?);
            if !dir_abs.is_dir() {
                return Err(VaultError::InvalidPath(dir.to_string()));
            }
            format!("{dir}/")
        }
    };
    for index in 0..10_000 {
        let name = if index == 0 {
            format!("{stem}.md")
        } else {
            format!("{stem} {index}.md")
        };
        let rel = format!("{prefix}{name}");
        if !root.join(validate_rel_path(&rel)?).exists() {
            return Ok(rel);
        }
    }
    Err(VaultError::AlreadyExists(format!(
        "no free name for {stem}.md"
    )))
}

/// Create a new empty note (`Untitled.md`, `Untitled 1.md`, ...) and return its relative path.
pub fn create_note(root: &Path, dir_rel: Option<&str>) -> Result<String> {
    let rel = unique_note_rel(root, dir_rel, "Untitled")?;
    atomic_write_note(root, &rel, "")?;
    Ok(rel)
}

/// Create one directory inside `dir_rel` (`None` or empty for the root).
pub fn create_folder(root: &Path, dir_rel: Option<&str>, name: &str) -> Result<String> {
    let name = validate_filename(name)?;
    let parent = match dir_rel {
        None | Some("") => root.to_path_buf(),
        Some(dir) => {
            let parent = root.join(validate_rel_path(dir)?);
            ensure_no_symlinks(root, dir)?;
            if !parent.is_dir() {
                return Err(VaultError::InvalidPath(dir.to_string()));
            }
            parent
        }
    };
    let rel = match dir_rel {
        Some(dir) if !dir.is_empty() => format!("{dir}/{name}"),
        _ => name.to_string(),
    };
    if rel == ASSETS_DIR {
        return Err(VaultError::InvalidFilename(name.to_string()));
    }
    let target = root.join(validate_rel_path(&rel)?);
    match fs::symlink_metadata(&target) {
        Ok(_) => return Err(VaultError::FolderAlreadyExists(rel)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(&target, error)),
    }
    fs::create_dir(&target).map_err(|error| io_error(&target, error))?;
    if let Ok(dir) = File::open(&parent) {
        let _ = dir.sync_all();
    }
    Ok(rel)
}

fn validate_filename(name: &str) -> Result<&str> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(VaultError::InvalidFilename("name is empty".into()));
    }
    if trimmed == "." || trimmed == ".." || is_hidden_name(trimmed) {
        return Err(VaultError::InvalidFilename(name.to_string()));
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed.chars().any(|ch| ch.is_control())
    {
        return Err(VaultError::InvalidFilename(name.to_string()));
    }
    Ok(trimmed)
}

/// Validate a user-entered note filename and return it with a `.md` extension.
pub fn validate_note_filename(name: &str) -> Result<String> {
    let trimmed = validate_filename(name)?;
    let filename = if trimmed.to_ascii_lowercase().ends_with(".md") {
        trimmed.to_string()
    } else {
        format!("{trimmed}.md")
    };
    let stem = filename
        .strip_suffix(".md")
        .or_else(|| filename.strip_suffix(".MD"))
        .unwrap_or("");
    if stem.is_empty() {
        return Err(VaultError::InvalidFilename(name.to_string()));
    }
    Ok(filename)
}

/// Rename a note inside its current directory. Refuses to overwrite an existing file.
pub fn rename_note(root: &Path, from_rel: &str, new_name: &str) -> Result<String> {
    validate_rel_path(from_rel)?;
    let filename = validate_note_filename(new_name)?;
    let parent = from_rel.rsplit_once('/').map(|(parent, _)| parent);
    let new_rel = match parent {
        Some(parent) => format!("{parent}/{filename}"),
        None => filename,
    };
    if new_rel == from_rel {
        return Ok(new_rel);
    }
    validate_rel_path(&new_rel)?;
    let from_abs = root.join(validate_rel_path(from_rel)?);
    let to_abs = root.join(validate_rel_path(&new_rel)?);
    if to_abs.exists() {
        return Err(VaultError::AlreadyExists(new_rel));
    }
    fs::rename(&from_abs, &to_abs).map_err(|error| io_error(&from_abs, error))?;
    if let Some(parent) = to_abs.parent()
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(new_rel)
}

/// Remove a note file from disk without using the trash (used when applying remote deletions).
pub fn remove_note(root: &Path, rel: &str) -> Result<()> {
    let abs = resolve_rel(root, rel)?;
    match fs::remove_file(&abs) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(&abs, error)),
    }
}

/// Move a note to the operating system trash.
pub fn trash_note(root: &Path, rel: &str) -> Result<()> {
    trash_note_with(root, rel, |path| {
        trash::delete(path).map_err(|error| VaultError::Trash(error.to_string()))
    })
}

/// Move a note to the trash with an injectable deleter (used by tests and custom platforms).
pub fn trash_note_with<F>(root: &Path, rel: &str, deleter: F) -> Result<()>
where
    F: FnOnce(&Path) -> Result<()>,
{
    validate_rel_path(rel)?;
    let abs = resolve_rel(root, rel)?;
    if !abs.is_file() {
        return Err(io_error(
            &abs,
            std::io::Error::new(std::io::ErrorKind::NotFound, "note does not exist"),
        ));
    }
    deleter(&abs)
}

/// Extract a borrowed display title from a note's relative path.
pub fn note_title_ref(rel: &str) -> &str {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let bytes = name.as_bytes();
    if bytes.len() >= 3
        && bytes[bytes.len() - 3] == b'.'
        && bytes[bytes.len() - 2].eq_ignore_ascii_case(&b'm')
        && bytes[bytes.len() - 1].eq_ignore_ascii_case(&b'd')
    {
        &name[..name.len() - 3]
    } else {
        name
    }
}

/// Extract a display title from a note's relative path.
pub fn note_title(rel: &str) -> String {
    note_title_ref(rel).to_string()
}

/// Current modification time helper used by the file cache.
pub fn modified_time_ns(metadata: &fs::Metadata) -> u64 {
    mtime_ns(metadata)
}

/// Current Unix time in nanoseconds for cache bookkeeping.
pub fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("folder/sub")).unwrap();
        fs::write(dir.path().join("alpha.md"), "# Alpha\n").unwrap();
        fs::write(dir.path().join("folder/beta.md"), "Beta").unwrap();
        fs::write(dir.path().join("folder/image.png"), [1u8, 2, 3]).unwrap();
        fs::write(dir.path().join("notes.txt"), "not md").unwrap();
        fs::write(dir.path().join(".hidden.md"), "hidden").unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        fs::write(dir.path().join(".git/config"), "x").unwrap();
        dir
    }

    #[test]
    fn scan_finds_notes_and_dirs_and_skips_hidden() {
        let dir = setup();
        fs::create_dir_all(dir.path().join("_assets/nested")).unwrap();
        fs::write(dir.path().join("_assets/image.png"), [4u8, 5, 6]).unwrap();
        fs::write(dir.path().join("_assets/readme.md"), "# Asset note\n").unwrap();
        let snapshot = scan_vault(dir.path()).unwrap();
        let notes: Vec<_> = snapshot
            .notes
            .iter()
            .map(|note| note.rel_path.as_str())
            .collect();
        assert_eq!(notes, vec!["alpha.md", "folder/beta.md"]);
        assert_eq!(snapshot.dirs, vec!["folder", "folder/sub"]);
        let all = scan_files(dir.path()).unwrap();
        let all_paths: Vec<_> = all.iter().map(|file| file.rel_path.as_str()).collect();
        assert_eq!(
            all_paths,
            vec![
                "_assets/image.png",
                "_assets/readme.md",
                "alpha.md",
                "folder/beta.md",
                "folder/image.png",
                "notes.txt"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn scan_skips_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = setup();
        symlink(dir.path().join("alpha.md"), dir.path().join("link.md")).unwrap();
        symlink(dir.path().join("folder"), dir.path().join("linkdir")).unwrap();
        let snapshot = scan_vault(dir.path()).unwrap();
        let notes: Vec<_> = snapshot
            .notes
            .iter()
            .map(|note| note.rel_path.as_str())
            .collect();
        assert_eq!(notes, vec!["alpha.md", "folder/beta.md"]);
        assert!(!snapshot.dirs.iter().any(|dir| dir.starts_with("linkdir")));
    }

    #[test]
    fn rel_path_validation_rejects_escapes() {
        for bad in [
            "",
            "/abs.md",
            "../escape.md",
            "a/../b.md",
            "a/./b.md",
            "a//b.md",
            ".hidden.md",
            ".git/x.md",
            "a\\b.md",
            "a\0b.md",
        ] {
            assert!(
                validate_rel_path(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
        assert_eq!(
            validate_rel_path("a/b.md").unwrap(),
            PathBuf::from("a").join("b.md")
        );
    }

    #[test]
    fn create_note_uses_unique_names_and_validates_directory() {
        let dir = setup();
        let first = create_note(dir.path(), None).unwrap();
        assert_eq!(first, "Untitled.md");
        let second = create_note(dir.path(), None).unwrap();
        assert_eq!(second, "Untitled 1.md");
        let nested = create_note(dir.path(), Some("folder/sub")).unwrap();
        assert_eq!(nested, "folder/sub/Untitled.md");
        assert!(create_note(dir.path(), Some("missing")).is_err());
    }

    #[test]
    fn create_folder_creates_root_and_nested_directories() {
        let dir = setup();
        let root = create_folder(dir.path(), None, " Projects ").unwrap();
        assert_eq!(root, "Projects");
        assert!(dir.path().join("Projects").is_dir());
        let nested = create_folder(dir.path(), Some("Projects"), "Research").unwrap();
        assert_eq!(nested, "Projects/Research");
        assert!(dir.path().join("Projects/Research").is_dir());
    }

    #[test]
    fn create_folder_rejects_invalid_names_and_collisions() {
        let dir = setup();
        for bad in [
            "",
            "   ",
            ".",
            "..",
            ".hidden",
            "_assets",
            "a/b",
            "a\\b",
            "bad\nname",
        ] {
            assert!(
                create_folder(dir.path(), None, bad).is_err(),
                "expected invalid folder name {bad:?}"
            );
        }
        assert_eq!(
            create_folder(dir.path(), Some("folder"), "_assets").unwrap(),
            "folder/_assets"
        );
        assert!(create_folder(dir.path(), Some("missing"), "child").is_err());
        assert!(matches!(
            create_folder(dir.path(), None, "folder"),
            Err(VaultError::FolderAlreadyExists(_))
        ));
        assert!(matches!(
            create_folder(dir.path(), None, "alpha.md"),
            Err(VaultError::FolderAlreadyExists(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn create_folder_rejects_symlink_parent() {
        use std::os::unix::fs::symlink;

        let dir = setup();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), dir.path().join("linked")).unwrap();
        assert!(matches!(
            create_folder(dir.path(), Some("linked"), "escape"),
            Err(VaultError::InvalidPath(_))
        ));
        assert!(!outside.path().join("escape").exists());
    }

    #[test]
    fn atomic_write_and_read_preserve_utf8_and_permissions() {
        let dir = setup();
        let rel = "folder/beta.md";
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.path().join(rel), fs::Permissions::from_mode(0o640)).unwrap();
        }
        atomic_write_note(dir.path(), rel, "你好，Notas\n").unwrap();
        assert_eq!(read_note(dir.path(), rel).unwrap(), "你好，Notas\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.path().join(rel))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o640);
        }
        // No temp files are left behind.
        let leftovers: Vec<_> = fs::read_dir(dir.path().join("folder"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with(".notas-tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    /// Windows cannot replace a read-only file by renaming over it, and the temporary file must
    /// not inherit the attribute that would make it undeletable.
    #[cfg(windows)]
    #[test]
    fn atomic_write_of_a_read_only_note_fails_without_leaving_a_temp_file() {
        let dir = setup();
        let rel = "readonly.md";
        atomic_write_note(dir.path(), rel, "locked\n").unwrap();
        let mut permissions = fs::metadata(dir.path().join(rel)).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(dir.path().join(rel), permissions).unwrap();

        assert!(atomic_write_note(dir.path(), rel, "edited\n").is_err());

        assert_eq!(read_note(dir.path(), rel).unwrap(), "locked\n");
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with(".notas-tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn non_utf8_note_is_reported() {
        let dir = setup();
        fs::write(dir.path().join("bad.md"), [0xff, 0xfe, 0xfd]).unwrap();
        assert!(matches!(
            read_note(dir.path(), "bad.md"),
            Err(VaultError::NotUtf8(_))
        ));
    }

    #[test]
    fn rename_validates_names_and_refuses_overwrite() {
        let dir = setup();
        assert_eq!(
            validate_note_filename("  New Note  ").unwrap(),
            "New Note.md"
        );
        assert_eq!(validate_note_filename("Already.md").unwrap(), "Already.md");
        for bad in [
            "",
            "   ",
            ".",
            "..",
            ".hidden",
            "a/b",
            "a\\b",
            "bad\nname",
            "x.md/",
        ] {
            assert!(
                validate_note_filename(bad).is_err(),
                "expected invalid filename {bad:?}"
            );
        }
        let renamed = rename_note(dir.path(), "alpha.md", "Renamed").unwrap();
        assert_eq!(renamed, "Renamed.md");
        assert!(dir.path().join("Renamed.md").is_file());
        assert!(!dir.path().join("alpha.md").exists());
        assert!(matches!(
            rename_note(dir.path(), "Renamed.md", "folder/beta.md"),
            Err(VaultError::InvalidFilename(_))
        ));
        // Same directory collision.
        fs::write(dir.path().join("other.md"), "x").unwrap();
        assert!(matches!(
            rename_note(dir.path(), "Renamed.md", "other.md"),
            Err(VaultError::AlreadyExists(_))
        ));
        // Same name is a no-op.
        assert_eq!(
            rename_note(dir.path(), "Renamed.md", "Renamed.md").unwrap(),
            "Renamed.md"
        );
    }

    #[test]
    fn trash_note_uses_deleter_and_checks_file() {
        let dir = setup();
        let deleted = std::cell::RefCell::new(None);
        trash_note_with(dir.path(), "alpha.md", |path| {
            *deleted.borrow_mut() = Some(path.to_path_buf());
            fs::remove_file(path).map_err(|error| io_error(path, error))
        })
        .unwrap();
        assert_eq!(
            deleted.borrow().as_deref(),
            Some(dir.path().join("alpha.md").as_path())
        );
        assert!(!dir.path().join("alpha.md").exists());
        assert!(trash_note_with(dir.path(), "missing.md", |_| Ok(())).is_err());
    }

    #[test]
    fn asset_import_copies_external_files_without_overwriting() {
        let dir = setup();
        let outside = tempfile::tempdir().unwrap();
        let source = outside.path().join("diagram.png");
        fs::write(&source, b"first image").unwrap();

        let first = import_asset_file(dir.path(), &source, None).unwrap();
        assert_eq!(first, "_assets/diagram.png");
        assert_eq!(fs::read(dir.path().join(&first)).unwrap(), b"first image");

        fs::write(&source, b"second image").unwrap();
        let second = import_asset_file(dir.path(), &source, None).unwrap();
        assert_eq!(second, "_assets/diagram-1.png");
        assert_eq!(fs::read(dir.path().join(&first)).unwrap(), b"first image");
        assert_eq!(fs::read(dir.path().join(&second)).unwrap(), b"second image");
        assert_eq!(fs::read(&source).unwrap(), b"second image");
    }

    #[test]
    fn asset_import_reuses_vault_files_and_writes_clipboard_bytes() {
        let dir = setup();
        let existing = dir.path().join("folder/image.png");
        fs::write(&existing, b"existing").unwrap();
        assert_eq!(
            import_asset_file(dir.path(), &existing, None).unwrap(),
            "folder/image.png"
        );

        let imported = import_asset_bytes(dir.path(), "pasted-image.png", b"png bytes").unwrap();
        assert_eq!(imported, "_assets/pasted-image.png");
        assert_eq!(fs::read(dir.path().join(imported)).unwrap(), b"png bytes");
        assert!(
            fs::read_dir(dir.path().join("_assets"))
                .unwrap()
                .all(|entry| !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".notas-tmp-"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn asset_import_rejects_symlinked_assets_directory() {
        use std::os::unix::fs::symlink;

        let dir = setup();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), dir.path().join("_assets")).unwrap();
        assert!(matches!(
            import_asset_bytes(dir.path(), "image.png", b"bytes"),
            Err(VaultError::InvalidPath(_))
        ));
        assert!(!outside.path().join("image.png").exists());
    }

    #[test]
    fn titles_and_markdown_filenames() {
        assert_eq!(note_title("folder/My Note.md"), "My Note");
        assert_eq!(note_title("README.MD"), "README");
        assert!(is_markdown_filename("a.md"));
        assert!(is_markdown_filename("a.MD"));
        assert!(!is_markdown_filename("a.markdown"));
    }
}
