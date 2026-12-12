//! Disk workspace synchronization ported from `backend/workspace.py`.
//!
//! Every path taken from a request is resolved inside the opened workspace
//! root: absolute paths, `..` components and symlinks escaping the root are
//! rejected before any read or write.

use std::path::{Component, Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const WORKSPACE_EXTS: &[&str] =
    &[".vhd", ".vhdl", ".v", ".sv", ".qsf", ".qpf", ".sdc", ".mif", ".hex"];
pub const IGNORED_DIRS: &[&str] = &[
    "db", "incremental_db", "output_files", "simulation", "greybox_tmp", ".git",
    "node_modules", "__pycache__", ".venv", "venv", "target",
];
pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

pub(crate) fn resolve_root(dir: &str) -> Result<PathBuf, String> {
    let raw = dir.trim();
    if raw.is_empty() {
        return Err("Workspace directory path is required".into());
    }
    let root = PathBuf::from(raw);
    let root = root.canonicalize().map_err(|_| format!("Workspace directory does not exist: {raw}"))?;
    if !root.is_dir() {
        return Err(format!("Workspace directory does not exist: {raw}"));
    }
    Ok(root)
}

/// Resolve `rel` inside `root`, rejecting absolute paths, `..` and symlink
/// escapes (the target may not exist yet, so the nearest existing ancestor is
/// canonicalized).
pub fn safe_rel_path(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let cleaned = rel.replace('\\', "/");
    let cleaned = cleaned.trim().trim_start_matches('/');
    if cleaned.is_empty() {
        return Err("Empty relative file path".into());
    }
    let rel_path = Path::new(cleaned);
    if rel_path.is_absolute()
        || rel_path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
    {
        return Err(format!("Invalid relative path: {rel:?}"));
    }
    let root_resolved = root
        .canonicalize()
        .map_err(|e| format!("Cannot resolve workspace root: {e}"))?;
    let target = root_resolved.join(rel_path);
    let mut existing = target.as_path();
    while !existing.exists() {
        existing = existing
            .parent()
            .ok_or_else(|| format!("Path escapes workspace root: {rel:?}"))?;
    }
    let canonical = existing
        .canonicalize()
        .map_err(|e| format!("Cannot resolve path: {e}"))?;
    if !canonical.starts_with(&root_resolved) {
        return Err(format!("Path escapes workspace root: {rel:?}"));
    }
    Ok(target)
}

pub(crate) fn collect_sources(root: &Path, max_depth: usize) -> Vec<(String, PathBuf)> {
    fn walk(root: &Path, current: &Path, depth: usize, max_depth: usize, found: &mut Vec<(String, PathBuf)>) {
        if depth > max_depth {
            return;
        }
        let Ok(entries) = std::fs::read_dir(current) else { return };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else { continue };
            if file_type.is_dir() {
                if IGNORED_DIRS.iter().any(|d| d.eq_ignore_ascii_case(&name)) || name.starts_with('.') {
                    continue;
                }
                walk(root, &path, depth + 1, max_depth, found);
            } else if file_type.is_file() {
                let ext = path
                    .extension()
                    .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
                    .unwrap_or_default();
                if !WORKSPACE_EXTS.contains(&ext.as_str()) {
                    continue;
                }
                if let Ok(rel) = path.strip_prefix(root) {
                    found.push((rel.to_string_lossy().replace('\\', "/"), path.clone()));
                }
            }
        }
    }
    let mut found = Vec::new();
    walk(root, root, 0, max_depth, &mut found);
    found.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()).then(a.0.cmp(&b.0)));
    found
}

fn mtime_ns(meta: &std::fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Scan a workspace directory for HDL/Quartus sources and return a
/// content-hash version (the shape the frontend/file watcher expects).
pub fn scan_workspace(dir: &str, max_depth: usize) -> Result<Value, String> {
    let root = resolve_root(dir)?;
    let mut files = Vec::new();
    let mut version = Sha256::new();
    for (rel, path) in collect_sources(&root, max_depth) {
        let Ok(meta) = path.metadata() else { continue };
        if meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let digest: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
        version.update(rel.as_bytes());
        version.update([0u8]);
        version.update(digest.as_bytes());
        version.update(b"\n");
        files.push(json!({
            "name": rel,
            "content": String::from_utf8_lossy(&bytes),
            "sha256": digest,
            "mtimeNs": mtime_ns(&meta) as u64,
            "size": bytes.len(),
        }));
    }
    Ok(json!({
        "ok": true,
        "dir": root.to_string_lossy(),
        "version": version.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>(),
        "files": files,
    }))
}

/// Write editor files (atomically, skipping unchanged content) then return the
/// refreshed snapshot.
pub fn write_workspace_files(dir: &str, files: &[Value]) -> Result<Value, String> {
    let raw = dir.trim();
    if raw.is_empty() {
        return Err("Workspace directory path is required".into());
    }
    let root = PathBuf::from(raw)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(raw));
    std::fs::create_dir_all(&root).map_err(|e| format!("Failed writing workspace files: {e}"))?;
    for item in files {
        let name = item.get("name").and_then(Value::as_str).unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        let content = item.get("content").and_then(Value::as_str).unwrap_or("");
        let target = safe_rel_path(&root, name)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("Failed writing workspace files: {e}"))?;
        }
        let bytes = content.as_bytes();
        if target.is_file() && std::fs::read(&target).map(|old| old == bytes).unwrap_or(false) {
            continue;
        }
        let tmp = target.with_extension(format!("tmp{}", std::process::id()));
        std::fs::write(&tmp, bytes).map_err(|e| format!("Failed writing workspace files: {e}"))?;
        std::fs::rename(&tmp, &target).map_err(|e| format!("Failed writing workspace files: {e}"))?;
    }
    scan_workspace(&root.to_string_lossy(), 3)
}

/// Delete one file inside the workspace root, then return the snapshot.
pub fn delete_workspace_file(dir: &str, name: &str) -> Result<Value, String> {
    let root = resolve_root(dir)?;
    let target = safe_rel_path(&root, name)?;
    if target.is_file() {
        std::fs::remove_file(&target)
            .map_err(|e| format!("Failed deleting workspace file: {e}"))?;
    }
    scan_workspace(&root.to_string_lossy(), 3)
}

/// Open an explicit list of files, scanning their common parent and marking
/// the requested relative names in `selectedFiles`.
pub fn open_files(paths: &[String]) -> Result<Value, String> {
    if paths.is_empty() {
        return Err("At least one file path is required".into());
    }
    let mut resolved = Vec::new();
    for raw in paths {
        let path = PathBuf::from(raw);
        let path = path
            .canonicalize()
            .map_err(|_| format!("File does not exist: {raw}"))?;
        if !path.is_file() {
            return Err(format!("File does not exist: {raw}"));
        }
        resolved.push(path);
    }
    let mut common = resolved[0]
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    for path in &resolved {
        while !path.starts_with(&common) {
            let Some(parent) = common.parent() else { break };
            common = parent.to_path_buf();
        }
    }
    if !common.is_dir() {
        common = resolved[0].parent().unwrap_or(Path::new(".")).to_path_buf();
    }
    let mut snapshot = scan_workspace(&common.to_string_lossy(), 0)?;
    let mut files = snapshot.get_mut("files").and_then(Value::as_array_mut);
    let mut present: Vec<String> = files
        .as_ref()
        .map(|items| {
            items
                .iter()
                .filter_map(|f| f.get("name").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let mut selected = Vec::new();
    for path in &resolved {
        let rel = path
            .strip_prefix(&common)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        selected.push(rel.clone());
        if !present.iter().any(|p| p == &rel) {
            if let (Some(items), Ok(bytes)) = (files.as_mut(), std::fs::read(path)) {
                items.push(json!({
                    "name": rel.clone(),
                    "content": String::from_utf8_lossy(&bytes),
                    "size": bytes.len(),
                }));
                present.push(rel);
            }
        }
    }
    snapshot["selectedFiles"] = json!(selected);
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cyclone_ws_{}_{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn traversal_and_absolute_paths_are_rejected() {
        let root = scratch("traversal");
        assert!(safe_rel_path(&root, "../escape.vhd").is_err());
        assert!(safe_rel_path(&root, "sub/../../escape.vhd").is_err());
        assert!(safe_rel_path(&root, "C:/Windows/win.ini").is_err());
        assert!(safe_rel_path(&root, "ok/sub.vhd").is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_scan_delete_roundtrip() {
        let root = scratch("roundtrip");
        let dir = root.to_string_lossy().to_string();
        let written = write_workspace_files(
            &dir,
            &[json!({"name": "top.vhd", "content": "entity top is end;"})],
        )
        .unwrap();
        assert_eq!(written["files"].as_array().unwrap().len(), 1);
        assert!(written["version"].as_str().unwrap().len() == 64);
        let deleted = delete_workspace_file(&dir, "top.vhd").unwrap();
        assert!(deleted["files"].as_array().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
