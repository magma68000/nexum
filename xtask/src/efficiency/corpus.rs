//! Corpus loading, path resolution and content hashing.

use std::path::{Path, PathBuf};

use super::hash::sha256_hex;
use super::schema::CorpusManifest;

/// Workspace root (parent of the `xtask` crate).
pub fn workspace_root() -> Result<PathBuf, String> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "workspace root not found".to_owned())
}

/// Root of the performance corpus.
pub fn corpus_root() -> Result<PathBuf, String> {
    Ok(workspace_root()?.join("perf").join("corpus"))
}

/// Loads `perf/corpus/corpus.json`.
pub fn load_manifest() -> Result<(PathBuf, CorpusManifest), String> {
    let root = corpus_root()?;
    let path = root.join("corpus.json");
    let raw =
        std::fs::read_to_string(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let manifest: CorpusManifest =
        serde_json::from_str(&raw).map_err(|e| format!("parsing {}: {e}", path.display()))?;
    if manifest.schema_version != 1 {
        return Err(format!(
            "unsupported corpus schema_version {} (expected 1)",
            manifest.schema_version
        ));
    }
    Ok((root, manifest))
}

/// Writes the manifest back with pretty formatting and trailing newline.
pub fn save_manifest(root: &Path, manifest: &CorpusManifest) -> Result<(), String> {
    let path = root.join("corpus.json");
    let mut json =
        serde_json::to_string_pretty(manifest).map_err(|e| format!("serialize manifest: {e}"))?;
    json.push('\n');
    std::fs::write(&path, json).map_err(|e| format!("writing {}: {e}", path.display()))
}

/// Resolves a corpus-relative path.
pub fn resolve(root: &Path, relative: &str) -> PathBuf {
    root.join(relative)
}

/// Stable hash of a directory's files (relative path + bytes, sorted paths).
pub fn hash_dir(dir: &Path) -> Result<String, String> {
    let mut entries = Vec::new();
    collect_files(dir, dir, &mut entries)?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut bytes = Vec::new();
    for (rel, path) in entries {
        let content = std::fs::read(&path)
            .map_err(|e| format!("reading {} for hash: {e}", path.display()))?;
        bytes.extend_from_slice(rel.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(&content);
        bytes.push(0);
    }
    Ok(sha256_hex(&bytes))
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<(), String> {
    for entry in std::fs::read_dir(dir).map_err(|e| format!("reading {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("reading {}: {e}", dir.display()))?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("metadata {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("symlink not allowed in corpus: {}", path.display()));
        }
        if meta.is_dir() {
            collect_files(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|_| format!("path outside root: {}", path.display()))?
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, path));
        }
    }
    Ok(())
}
