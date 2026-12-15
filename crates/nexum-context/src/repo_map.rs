//! Repo map (backlog NX-041) — lazy, without an external LSP server.
//!
//! Conservative implementation: scan of the top-level items of the `.rs`
//! files (fn, struct, enum, trait, impl, const, static, type, mod), without
//! indentation (items nested in a body are not listed). The symbols are
//! **stable between runs** (deterministic sort) and the construction is
//! fast (objective: < 5 k symbols in < 500 ms, bench).

use std::path::Path;

/// A symbol of the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoSymbol {
    /// Relative path of the file.
    pub file: String,
    /// Nature of the item (`fn`, `struct`, `enum`, `trait`, `impl`, ...).
    pub kind: String,
    /// Name of the symbol.
    pub name: String,
    /// Line (1-indexed).
    pub line: u32,
}

/// Map of the symbols of a repository.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoMap {
    /// Symbols, sorted by (file, line) — stable between runs.
    pub symbols: Vec<RepoSymbol>,
    /// Number of `.rs` files walked.
    pub file_count: usize,
}

/// Builds the repo map of the `.rs` files under `root`.
///
/// Ignores `target/` and undesignable files. Lazy: called on demand, not at
/// startup.
#[must_use]
pub fn build(root: &Path) -> RepoMap {
    let mut symbols: Vec<RepoSymbol> = Vec::new();
    let mut file_count = 0usize;
    walk(root, root, &mut symbols, &mut file_count);
    symbols.sort_by(|a, b| a.file.cmp(&b.file).then(a.line.cmp(&b.line)));
    RepoMap {
        symbols,
        file_count,
    }
}

fn walk(root: &Path, dir: &Path, symbols: &mut Vec<RepoSymbol>, file_count: &mut usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if path.is_dir() {
            if name == "target" || name == ".git" {
                continue;
            }
            walk(root, &path, symbols, file_count);
        } else if name.ends_with(".rs")
            && let Ok(text) = std::fs::read_to_string(&path)
        {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            let rel = rel.to_string_lossy().replace('\\', "/");
            scan_file(&rel, &text, symbols);
            *file_count += 1;
        }
    }
}

fn scan_file(rel: &str, text: &str, out: &mut Vec<RepoSymbol>) {
    for (idx, line) in text.lines().enumerate() {
        let line_no = (idx + 1) as u32;
        // Top-level items only (no indentation).
        if line.starts_with(char::is_whitespace) {
            continue;
        }
        let t = line.trim_end();
        if t.is_empty() || t.starts_with("//") || t.starts_with("#") {
            continue;
        }
        // Strips the leading qualifiers (pub, async, unsafe, const, extern).
        let mut s = t;
        loop {
            let next = strip_one_qualifier(s);
            if next == s {
                break;
            }
            s = next;
        }
        if let Some((kind, name)) = match_item(s) {
            out.push(RepoSymbol {
                file: rel.to_owned(),
                kind: kind.to_owned(),
                name,
                line: line_no,
            });
        }
    }
}

/// Removes a single leading qualifier if present.
///
/// `const` is only removed if followed by `fn` (`const fn`): a `const X`
/// is an item, not a qualifier.
fn strip_one_qualifier(s: &str) -> &str {
    let t = s.trim_start();
    if let Some(rest) = t.strip_prefix("pub") {
        if rest.starts_with('(') {
            // `pub(crate)` / `pub(super)`: skip the parenthesis.
            if let Some(end) = rest.find(')') {
                return &rest[end + 1..];
            }
        } else if rest.is_empty() || rest.starts_with(char::is_whitespace) {
            return rest.trim_start();
        }
        return s;
    }
    for q in ["async ", "unsafe ", "extern "] {
        if let Some(rest) = t.strip_prefix(q) {
            return rest.trim_start();
        }
    }
    if let Some(rest) = t.strip_prefix("const ")
        && rest.starts_with("fn")
    {
        return rest.trim_start();
    }
    s
}

/// Recognizes an item at the start of line and extracts its name.
fn match_item(s: &str) -> Option<(&'static str, String)> {
    for kw in [
        "fn", "struct", "enum", "trait", "impl", "const", "static", "type", "mod",
    ] {
        if let Some(rest) = s.strip_prefix(kw)
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            // `static mut X`: skip the `mut` for the real name.
            let rest = rest.trim_start();
            let rest = if kw == "static" {
                rest.strip_prefix("mut ")
                    .map(str::trim_start)
                    .unwrap_or(rest)
            } else {
                rest
            };
            let name = first_ident(rest)?;
            return Some((kw, name));
        }
    }
    None
}

/// First identifier of a string (or `None` if there is none).
fn first_ident(s: &str) -> Option<String> {
    let s = s.trim_start();
    let mut chars = s.char_indices();
    let (start, first) = chars.next()?;
    if !first.is_ascii_alphabetic() && first != '_' {
        return None;
    }
    let end = chars
        .find(|&(_, c)| !c.is_alphanumeric() && c != '_')
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    Some(s[start..end].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// NX-041: the symbols are extracted and stable between runs.
    #[test]
    fn symbols_are_extracted_and_stable() {
        let root = std::env::temp_dir().join(format!("nexum-repomap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src").join("lib.rs"),
            "pub struct Widget {\n    x: u32,\n}\n\npub fn make() -> Widget { Widget { x: 1 } }\n\nenum Kind { A, B }\n\ntrait Draw { fn draw(&self); }\n\nimpl Draw for Widget { fn draw(&self) {} }\n\nconst MAGIC: u32 = 7;\n\nmod inner;\n",
        )
        .unwrap();

        let m1 = build(&root);
        let m2 = build(&root);
        assert_eq!(m1, m2, "la repo map doit être stable entre runs");
        assert_eq!(m1.file_count, 1);

        let names: Vec<(String, String)> = m1
            .symbols
            .iter()
            .map(|s| (s.kind.clone(), s.name.clone()))
            .collect();
        for expected in [
            ("struct", "Widget"),
            ("fn", "make"),
            ("enum", "Kind"),
            ("trait", "Draw"),
            ("impl", "Draw"),
            ("const", "MAGIC"),
            ("mod", "inner"),
        ] {
            assert!(
                names
                    .iter()
                    .any(|(k, n)| (k.as_str(), n.as_str()) == expected),
                "symbole manquant : {expected:?} dans {names:?}"
            );
        }
        // Nested items (indented) are not listed.
        assert!(
            !names.iter().any(|(_, n)| n == "draw"),
            "les méthodes de corps ne doivent pas apparaître"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// No `.rs` file: empty map.
    #[test]
    fn no_rust_files_is_empty() {
        let root = std::env::temp_dir().join(format!("nexum-repomap-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let m = build(&root);
        assert!(m.symbols.is_empty());
        assert_eq!(m.file_count, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// NX-041 (bench): < 5 k symbols in < 500 ms. `#[ignore]`: it is a
    /// bench (run via `--ignored -- bench`), not a gate test.
    #[test]
    #[ignore = "bench NX-041 (perf)"]
    fn bench_5k_symbols_under_500ms() {
        use std::time::Instant;
        let root = std::env::temp_dir().join(format!("nexum-repomap-bench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();

        // 50 files × 100 `pub fn` = 5 000 symbols.
        for f in 0..50 {
            let mut body = String::new();
            for i in 0..100 {
                body.push_str(&format!("pub fn f{f}_{i}() -> u32 {{ {i} }}\n"));
            }
            std::fs::write(root.join("src").join(format!("m{f}.rs")), body).unwrap();
        }

        let started = Instant::now();
        let m = build(&root);
        let elapsed = started.elapsed();
        assert!(
            (4_000..=6_000).contains(&m.symbols.len()),
            "attendu ~5 000 symboles, obtenu {}",
            m.symbols.len()
        );
        assert!(elapsed.as_millis() < 500, "repo map > 500 ms : {elapsed:?}");
        eprintln!(
            "bench repo map : {} symboles en {elapsed:?}",
            m.symbols.len()
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
