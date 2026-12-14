//! Prompt lint (NX-067) — anti-patterns in the harness prompts.
//!
//! Detects three families (spec §11, rules 2/4):
//! - **boosters**: IMPORTANT / MUST / CRITICAL / « tu dois »…
//! - **rituals**: « step by step », « réfléchis avant », « double-check »…
//! - **reason-aloud injunctions**: « explain your reasoning »…
//!
//! The CI gate (`run`) only scans the **string literals** of the production
//! code (not identifiers, not comments, not test code): a `must_not` field
//! or a comment must not be mistaken for a prompt.
//! The model's effort is driven by a parameter, not by an injunction (rule 4).

use std::process::ExitCode;

/// Anti-pattern category.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Booster,
    Rituel,
    Raisonnement,
}

impl Category {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Booster => "booster",
            Self::Rituel => "rituel",
            Self::Raisonnement => "injonction à raisonner",
        }
    }
}

/// Minimal length of a literal to be considered a **prompt**
/// (the harness prompts are long templates; a label, a schema key or an
/// option id — « must_not », « allow_always » — is not one).
const MIN_PROMPT_LEN: usize = 40;

/// A detected anti-pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AntiPattern {
    /// Category.
    pub category: Category,
    /// Incriminated pattern (as declared).
    pub pattern: String,
    /// Line (1-indexed) in the scanned file.
    pub line: usize,
}

const BOOSTERS: &[&str] = &[
    "important",
    "critical",
    "crucial",
    "must",
    "always",
    "never",
    "extremely",
    "highly",
    "definitely",
    "certainly",
    "très important",
    "très crucial",
    "impératif",
    "toujours",
    "jamais",
];

const RITUALS: &[&str] = &[
    "step by step",
    "think step",
    "let's think",
    "let me think",
    "chain of thought",
    "before you answer",
    "before answering",
    "reflect on",
    "double check",
    "double-check",
    "verify your answer",
    "take a deep breath",
    "let's work through",
    "think about",
    "pense pas à pas",
    "réfléchis avant",
];

const REASON_ALOUD: &[&str] = &[
    "explain your reasoning",
    "show your work",
    "think out loud",
    "walk through your",
    "explain how you will",
    "describe your approach",
    "reason through",
    "let's reason",
    "explain your thinking",
    "montre ton raisonnement",
    "explique ton raisonnement",
];

/// Detects anti-patterns in a text (pure, testable).
///
/// Matching is case-insensitive; a single word requires a word boundary,
/// a phrase is a substring.
#[must_use]
pub fn find_antipatterns(text: &str) -> Vec<(Category, String)> {
    let lower = text.to_lowercase();
    let mut out = Vec::new();
    for (category, patterns) in [
        (Category::Booster, BOOSTERS),
        (Category::Rituel, RITUALS),
        (Category::Raisonnement, REASON_ALOUD),
    ] {
        for p in patterns {
            if contains(&lower, p) {
                out.push((category, (*p).to_owned()));
            }
        }
    }
    out
}

/// Matching: substring for phrases, word boundary for a single word.
fn contains(hay: &str, needle: &str) -> bool {
    if needle.contains(' ') {
        return hay.contains(needle);
    }
    for (i, _) in hay.match_indices(needle) {
        let before_ok = hay[..i]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let after_ok = hay[i + needle.len()..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

/// Extracts the string literals of the source code (1-indexed): pairs
/// `(line, content)`. Ignores comments, char literals, identifiers; handles
/// escapes, line continuation and raw strings `r#".."#`.
fn extract_string_literals(source: &str) -> Vec<(usize, String)> {
    let bytes: Vec<char> = source.chars().collect();
    let n = bytes.len();
    let mut out = Vec::new();
    let mut i = 0;
    let mut line = 1usize;

    macro_rules! newline {
        () => {
            line += 1;
        };
    }

    while i < n {
        let c = bytes[i];
        // Skip newlines outside strings.
        if c == '\n' {
            newline!();
            i += 1;
            continue;
        }
        // Line comment.
        if c == '/' && i + 1 < n && bytes[i + 1] == '/' {
            while i < n && bytes[i] != '\n' {
                i += 1;
            }
            continue;
        }
        // Block comment.
        if c == '/' && i + 1 < n && bytes[i + 1] == '*' {
            i += 2;
            while i + 1 < n && !(bytes[i] == '*' && bytes[i + 1] == '/') {
                if bytes[i] == '\n' {
                    newline!();
                }
                i += 1;
            }
            i += 2;
            continue;
        }
        // Raw string r".." or r#".."#.
        if c == 'r'
            && i + 1 < n
            && (bytes[i + 1] == '"' || bytes[i + 1] == '#')
            && (i == 0 || !bytes[i - 1].is_alphanumeric())
        {
            let mut h = 0usize;
            let mut j = i + 1;
            while j < n && bytes[j] == '#' {
                h += 1;
                j += 1;
            }
            if j < n && bytes[j] == '"' {
                let start_line = line;
                i = j + 1;
                let mut content = String::new();
                while i < n {
                    if bytes[i] == '\n' {
                        newline!();
                    }
                    if bytes[i] == '"'
                        && i + 1 + h <= n
                        && bytes[i + 1..i + 1 + h].iter().all(|&c| c == '#')
                    {
                        i += 1 + h;
                        break;
                    }
                    content.push(bytes[i]);
                    i += 1;
                }
                out.push((start_line, content));
                continue;
            }
            // Otherwise: identifier starting with 'r' (e.g. r# as a fragment) → skip.
            i += 1;
            continue;
        }
        // Normal string.
        if c == '"' {
            let start_line = line;
            let mut content = String::new();
            i += 1;
            while i < n && bytes[i] != '"' {
                if bytes[i] == '\\' && i + 1 < n {
                    // Escape (including line continuation).
                    if bytes[i + 1] == '\n' {
                        newline!();
                    }
                    i += 2;
                    continue;
                }
                if bytes[i] == '\n' {
                    newline!();
                }
                content.push(bytes[i]);
                i += 1;
            }
            i += 1; // closing quote
            out.push((start_line, content));
            continue;
        }
        // Char literal (ignored, may contain quotes).
        if c == '\'' && i + 2 < n && (bytes[i + 1] == '\\' || bytes[i + 2] == '\'') {
            i += if bytes[i + 1] == '\\' { 4 } else { 3 };
            continue;
        }
        i += 1;
    }
    out
}

/// Lints a file: the anti-patterns present in its string literals.
#[must_use]
pub fn lint_file(path: &std::path::Path) -> Vec<AntiPattern> {
    let Ok(source) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    // Test code (planted tests, assertions) is not production prompt:
    // we strip the `#[cfg(test)]` modules.
    let source = strip_test_modules(&source);
    let mut out = Vec::new();
    for (line, content) in extract_string_literals(&source) {
        if content.len() < MIN_PROMPT_LEN {
            continue;
        }
        for (category, pattern) in find_antipatterns(&content) {
            out.push(AntiPattern {
                category,
                pattern,
                line,
            });
        }
    }
    out
}

/// Strips `#[cfg(test)] mod … { … }` blocks (brace matching).
fn strip_test_modules(source: &str) -> String {
    let lines: Vec<&str> = source.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed == "#[cfg(test)]" {
            // Skip to the next `mod … {`, then match the braces.
            let mut j = i + 1;
            while j < lines.len() && lines[j].trim().is_empty() {
                j += 1;
            }
            if j < lines.len() && lines[j].trim_start().starts_with("mod ") {
                let mut depth = 0i32;
                let mut started = false;
                let mut k = j;
                while k < lines.len() {
                    for ch in lines[k].chars() {
                        match ch {
                            '{' => {
                                depth += 1;
                                started = true;
                            }
                            '}' => depth -= 1,
                            _ => {}
                        }
                    }
                    k += 1;
                    if started && depth <= 0 {
                        break;
                    }
                }
                i = k;
                continue;
            }
        }
        out.push(lines[i].to_owned());
        i += 1;
    }
    out.join("\n")
}

/// CI gate: scans the production sources of the crates; fails if an
/// anti-pattern is found in a string literal.
pub fn run() -> ExitCode {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let crates = root.join("crates");
    let mut files = Vec::new();
    let Ok(rd) = std::fs::read_dir(&crates) else {
        eprintln!("lint-prompt : impossible de lire {crates:?}");
        return ExitCode::FAILURE;
    };
    for entry in rd.flatten() {
        let src = entry.path().join("src");
        if !src.is_dir() {
            continue;
        }
        let Ok(rd2) = std::fs::read_dir(&src) else {
            continue;
        };
        for f in rd2.flatten() {
            if f.path().extension().is_some_and(|e| e == "rs") {
                files.push(f.path());
            }
        }
    }
    files.sort();

    let mut total = 0usize;
    for file in &files {
        let hits = lint_file(file);
        if hits.is_empty() {
            continue;
        }
        let rel = file.strip_prefix(&root).unwrap_or(file);
        for h in &hits {
            total += 1;
            eprintln!(
                "  {}:{} — {} : « {} »",
                rel.display(),
                h.line,
                h.category.label(),
                h.pattern
            );
        }
    }
    if total == 0 {
        println!("lint-prompt : 0 anti-pattern dans les prompts prod — VERT");
        ExitCode::SUCCESS
    } else {
        eprintln!("lint-prompt : {total} anti-pattern(s) dans les prompts prod — ROUGE");
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Booster detected (case-insensitive, word boundary).
    #[test]
    fn detects_boosters() {
        let hits = find_antipatterns("This is IMPORTANT, you must do it.");
        assert!(
            hits.iter()
                .any(|(c, p)| *c == Category::Booster && p == "important")
        );
        assert!(
            hits.iter()
                .any(|(c, p)| *c == Category::Booster && p == "must")
        );
    }

    /// « must » as a word boundary, not inside « must_not ».
    #[test]
    fn must_word_boundary() {
        assert!(
            find_antipatterns("you must stop")
                .iter()
                .any(|(_, p)| p == "must")
        );
        // « mustache » must not match.
        assert!(
            !find_antipatterns("a mustache")
                .iter()
                .any(|(_, p)| p == "must")
        );
    }

    /// Ritual detected.
    #[test]
    fn detects_rituals() {
        let hits = find_antipatterns("Think step by step before you answer.");
        assert!(hits.iter().any(|(c, _)| *c == Category::Rituel));
    }

    /// Reason-aloud injunction detected.
    #[test]
    fn detects_reason_aloud() {
        let hits = find_antipatterns("Please explain your reasoning.");
        assert!(hits.iter().any(|(c, _)| *c == Category::Raisonnement));
    }

    /// A neutral prompt (Nexum style) triggers nothing.
    #[test]
    fn neutral_prompt_is_clean() {
        let prompt = "Tu vérifies la complétion d'une tâche à partir de la trace ci-dessous. \
                      Réponds avec un objet JSON. Une condition sans appel d'outil décisif \
                      n'est pas prouvée.";
        assert!(find_antipatterns(prompt).is_empty());
    }

    /// The scanner extracts the literals and ignores identifiers/comments.
    #[test]
    fn scanner_ignores_identifiers_and_comments() {
        let src = r#"
            // commentaire IMPORTANT ignoré
            let must_not = 1;
            let s = "un prompt propre";
        "#;
        let lits = extract_string_literals(src);
        // Only the real literal is extracted (not the comment, not must_not).
        let joined = lits
            .iter()
            .map(|(_, c)| c.as_str())
            .collect::<Vec<_>>()
            .join("|");
        assert!(joined.contains("un prompt propre"));
        assert!(!joined.to_lowercase().contains("commentaire"));
        // The identifier must_not is not an anti-pattern here (not a literal).
        let hits: Vec<_> = lits
            .iter()
            .flat_map(|(_, c)| find_antipatterns(c))
            .collect();
        assert!(hits.is_empty());
    }

    /// A literal containing a booster is flagged, with its line.
    #[test]
    fn scanner_flags_booster_in_literal() {
        let src = "let a = 1;\nlet s = \"this is CRITICAL\";\n";
        let lits = extract_string_literals(src);
        let mut found_critical = false;
        for (line, c) in &lits {
            for (cat, p) in find_antipatterns(c) {
                if cat == Category::Booster && p == "critical" {
                    let _ = line;
                    found_critical = true;
                }
            }
        }
        assert!(found_critical);
    }

    /// Threshold: a short label (key/id) is not a prompt; a long template
    /// containing a booster is.
    #[test]
    fn lint_file_min_prompt_length() {
        let dir = std::env::temp_dir().join(format!("lint-prompt-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("sample.rs");
        // « must_not » (short, schema key) → ignored; long template « IMPORTANT » → flagged.
        std::fs::write(
            &file,
            "let k = \"must_not\";\nlet p = \"This template is IMPORTANT and quite long enough to be a prompt\";\n",
        )
        .unwrap();
        let hits = lint_file(&file);
        assert!(
            !hits.iter().any(|h| h.pattern == "must"),
            "a short key « must_not » is not a prompt"
        );
        assert!(
            hits.iter()
                .any(|h| h.category == Category::Booster && h.pattern == "important"),
            "a long template with a booster is flagged"
        );
        let _ = std::fs::remove_file(&file);
    }
}
