//! Lint de prompts (NX-067) — anti-patterns dans les prompts du harness.
//!
//! Détecte trois familles (spec §11, règles 2/4) :
//! - **boosters** : IMPORTANT / MUST / CRITICAL / « tu dois »…
//! - **rituels** : « step by step », « réfléchis avant », « double-check »…
//! - **injonctions à raisonner à voix haute** : « explain your reasoning »…
//!
//! Le gate CI (`run`) ne scanne que les **littéraux de chaîne** du code prod
//! (pas les identifiants, pas les commentaires, pas le code de test) : un
//! champ `must_not` ou un commentaire ne doit pas être confondu avec un prompt.
//! L'effort du modèle se pilote par paramètre, pas par injonction (règle 4).

use std::process::ExitCode;

/// Catégorie d'anti-pattern.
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

/// Longueur minimale d'un littéral pour être considéré comme un **prompt**
/// (les prompts du harness sont de longs templates ; un libellé, une clé de
/// schéma ou un id d'option — « must_not », « allow_always » — n'en est pas un).
const MIN_PROMPT_LEN: usize = 40;

/// Un anti-pattern détecté.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AntiPattern {
    /// Catégorie.
    pub category: Category,
    /// Motif incriminé (tel que déclaré).
    pub pattern: String,
    /// Ligne (1-indexée) dans le fichier scanné.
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

/// Détecte les anti-patterns dans un texte (pur, testable).
///
/// La correspondance est insensible à la casse ; un mot seul exige une
/// frontière de mot, une phrase est un sous-ensemble.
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

/// Correspondance : sous-ensemble pour les phrases, frontière de mot pour un mot.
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

/// Extrait les littéraux de chaîne du code source (1-indexé) : paires
/// `(ligne, contenu)`. Ignore commentaires, char-literals, identifiants ; gère
/// les échappements, la continuation de ligne et les chaînes brutes `r#".."#`.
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
        // Saute les sauts de ligne hors chaîne.
        if c == '\n' {
            newline!();
            i += 1;
            continue;
        }
        // Commentaire de ligne.
        if c == '/' && i + 1 < n && bytes[i + 1] == '/' {
            while i < n && bytes[i] != '\n' {
                i += 1;
            }
            continue;
        }
        // Commentaire de bloc.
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
        // Chaîne brute r".." ou r#".."#.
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
            // Sinon : identifiant commençant par 'r' (ex. r# comme fragment) → saute.
            i += 1;
            continue;
        }
        // Chaîne normale.
        if c == '"' {
            let start_line = line;
            let mut content = String::new();
            i += 1;
            while i < n && bytes[i] != '"' {
                if bytes[i] == '\\' && i + 1 < n {
                    // Échappement (y compris continuation de ligne).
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
            i += 1; // fermante
            out.push((start_line, content));
            continue;
        }
        // Char-literal (ignoré, peut contenir des guillemets).
        if c == '\'' && i + 2 < n && (bytes[i + 1] == '\\' || bytes[i + 2] == '\'') {
            i += if bytes[i + 1] == '\\' { 4 } else { 3 };
            continue;
        }
        i += 1;
    }
    out
}

/// Lint d'un fichier : les anti-patterns présents dans ses littéraux de chaîne.
#[must_use]
pub fn lint_file(path: &std::path::Path) -> Vec<AntiPattern> {
    let Ok(source) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    // Le code de test (tests plantés, assertions) n'est pas du prompt prod :
    // on retire les modules `#[cfg(test)]`.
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

/// Retire les blocs `#[cfg(test)] mod … { … }` (appariement d'accolades).
fn strip_test_modules(source: &str) -> String {
    let lines: Vec<&str> = source.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed == "#[cfg(test)]" {
            // Sauter jusqu'au `mod … {` suivant, puis appairer les accolades.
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

/// Gate CI : scanne les sources prod des crates ; échoue si un anti-pattern
/// est trouvé dans un littéral de chaîne.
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

    /// Booster détecté (insensible à la casse, frontière de mot).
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

    /// « must » en frontière de mot, pas dans « must_not ».
    #[test]
    fn must_word_boundary() {
        assert!(
            find_antipatterns("you must stop")
                .iter()
                .any(|(_, p)| p == "must")
        );
        // « mustache » ne doit pas matcher.
        assert!(
            !find_antipatterns("a mustache")
                .iter()
                .any(|(_, p)| p == "must")
        );
    }

    /// Rituel détecté.
    #[test]
    fn detects_rituals() {
        let hits = find_antipatterns("Think step by step before you answer.");
        assert!(hits.iter().any(|(c, _)| *c == Category::Rituel));
    }

    /// Injonction à raisonner à voix haute détectée.
    #[test]
    fn detects_reason_aloud() {
        let hits = find_antipatterns("Please explain your reasoning.");
        assert!(hits.iter().any(|(c, _)| *c == Category::Raisonnement));
    }

    /// Un prompt neutre (style Nexum) ne déclenche rien.
    #[test]
    fn neutral_prompt_is_clean() {
        let prompt = "Tu vérifies la complétion d'une tâche à partir de la trace ci-dessous. \
                      Réponds avec un objet JSON. Une condition sans appel d'outil décisif \
                      n'est pas prouvée.";
        assert!(find_antipatterns(prompt).is_empty());
    }

    /// Le scanner extrait les littéraux et ignore les identifiants/commentaires.
    #[test]
    fn scanner_ignores_identifiers_and_comments() {
        let src = r#"
            // commentaire IMPORTANT ignoré
            let must_not = 1;
            let s = "un prompt propre";
        "#;
        let lits = extract_string_literals(src);
        // Seul le vrai littéral est extrait (pas le commentaire, pas must_not).
        let joined = lits
            .iter()
            .map(|(_, c)| c.as_str())
            .collect::<Vec<_>>()
            .join("|");
        assert!(joined.contains("un prompt propre"));
        assert!(!joined.to_lowercase().contains("commentaire"));
        // L'identifiant must_nott_n'est pas un anti-pattern ici (pas un littéral).
        let hits: Vec<_> = lits
            .iter()
            .flat_map(|(_, c)| find_antipatterns(c))
            .collect();
        assert!(hits.is_empty());
    }

    /// Un littéral contenant un booster est flagué, avec sa ligne.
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

    /// Seuil : un libellé court (clé/id) n'est pas un prompt ; un long template
    /// contenant un booster l'est.
    #[test]
    fn lint_file_min_prompt_length() {
        let dir = std::env::temp_dir().join(format!("lint-prompt-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("sample.rs");
        // « must_not » (court, clé de schéma) → ignoré ; long template « IMPORTANT » → flagué.
        std::fs::write(
            &file,
            "let k = \"must_not\";\nlet p = \"This template is IMPORTANT and quite long enough to be a prompt\";\n",
        )
        .unwrap();
        let hits = lint_file(&file);
        assert!(
            !hits.iter().any(|h| h.pattern == "must"),
            "une clé courte « must_not » n'est pas un prompt"
        );
        assert!(
            hits.iter()
                .any(|h| h.category == Category::Booster && h.pattern == "important"),
            "un long template avec booster est flagué"
        );
        let _ = std::fs::remove_file(&file);
    }
}
