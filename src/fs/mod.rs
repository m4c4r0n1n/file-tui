pub mod mounts;
pub mod watcher;

use std::{
    path::PathBuf,
    time::SystemTime,
};

use crate::app::{SortField, SortState};

#[derive(Debug, Clone)]
pub struct DirEntry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    pub created: Option<SystemTime>,
    pub accessed: Option<SystemTime>,
    pub mime_type: Option<String>,
    pub is_symlink: bool,
    /// Nesting level in the Details tree (0 = the folder being viewed).
    pub depth: u16,
}

#[derive(Debug, Clone, Default)]
pub struct DirListing {
    pub entries: Vec<DirEntry>,
}

pub fn read_dir(path: &PathBuf, show_hidden: bool, folders_first: bool, sort: &SortState) -> anyhow::Result<DirListing> {
    if !path.is_dir() && (crate::vfs::in_archive(path) || crate::phone::is_phone(path)) {
        let mut entries = crate::vfs::read_dir(path, show_hidden)?;
        sort_entries(&mut entries, folders_first, sort);
        return Ok(DirListing { entries });
    }
    let mut entries = Vec::new();

    for result in std::fs::read_dir(path)? {
        let entry = match result {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = entry.file_name().to_string_lossy().to_string();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        // Follow symlinks (a link to a folder is a folder), but remember them
        let is_symlink = entry.file_type().is_ok_and(|t| t.is_symlink());
        let meta = if is_symlink { std::fs::metadata(entry.path()).ok() } else { entry.metadata().ok() };
        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = meta.as_ref().and_then(|m| if m.is_file() { Some(m.len()) } else { None });
        let modified = meta.as_ref().and_then(|m| m.modified().ok());
        let created = meta.as_ref().and_then(|m| m.created().ok());
        let accessed = meta.as_ref().and_then(|m| m.accessed().ok());

        entries.push(DirEntry {
            path: entry.path(),
            name,
            is_dir,
            size,
            modified,
            created,
            accessed,
            mime_type: None,
            is_symlink,
            depth: 0,
        });
    }

    sort_entries(&mut entries, folders_first, sort);
    Ok(DirListing { entries })
}

/// A name as its sort key: letters without case, and numbers by value, so
/// file2 comes before file10 (each run of digits is led by its length).
fn name_key(name: &str) -> String {
    let lower = name.to_lowercase();
    let mut key = String::with_capacity(lower.len() + 4);
    let mut rest = lower.as_str();
    while let Some(start) = rest.find(|c: char| c.is_ascii_digit()) {
        key.push_str(&rest[..start]);
        rest = &rest[start..];
        let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        let digits = rest[..end].trim_start_matches('0');
        key.push(char::from(b'0' + digits.len().min(40) as u8));
        key.push_str(digits);
        rest = &rest[end..];
    }
    key.push_str(rest);
    key
}

/// Sort a listing: by name (keys made once per entry, not per comparison),
/// then by the field asked for, so equal sizes, dates or types stay in
/// name order.
pub fn sort_entries(entries: &mut [DirEntry], folders_first: bool, sort: &SortState) {
    entries.sort_by_cached_key(|e| name_key(&e.name));
    match sort.field {
        SortField::Name => {}
        SortField::Size => entries.sort_by_key(|e| e.size.unwrap_or(0)),
        SortField::Modified => entries.sort_by_key(|e| e.modified),
        SortField::Created => entries.sort_by_key(|e| e.created),
        SortField::Accessed => entries.sort_by_key(|e| e.accessed),
        SortField::Type => entries.sort_by_cached_key(|e| {
            e.path.extension().and_then(|x| x.to_str()).unwrap_or("").to_lowercase()
        }),
    }
    if !sort.ascending {
        entries.reverse();
    }
    if folders_first {
        entries.sort_by_key(|e| !e.is_dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_sort_naturally() {
        let entry = |name: &str, size: u64| DirEntry {
            path: name.into(), name: name.into(), is_dir: name.starts_with("dir"), size: Some(size), modified: None,
            created: None, accessed: None, mime_type: None, is_symlink: false, depth: 0,
        };
        let mut e = vec![entry("file10.txt", 1), entry("File2.txt", 1), entry("file1.txt", 5), entry("dir9", 0), entry("dir10", 0), entry("a007", 1), entry("a7b", 1)];
        let names = |e: &[DirEntry]| e.iter().map(|e| e.name.clone()).collect::<Vec<_>>().join(" ");
        sort_entries(&mut e, true, &SortState { field: SortField::Name, ascending: true });
        assert_eq!(names(&e), "dir9 dir10 a007 a7b file1.txt File2.txt file10.txt");
        sort_entries(&mut e, false, &SortState { field: SortField::Size, ascending: false });
        assert_eq!(names(&e), "file1.txt file10.txt File2.txt a7b a007 dir10 dir9");
    }
}
