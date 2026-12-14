//! Confinement filesystem (lot P0-F / NX-FU-04) : résolution sécurisée d'un
//! chemin dans le root set.
//!
//! Composant **unique** partagé par l'outil `fs` (deny `.nexum`) et par le
//! chemin d'artefacts internes (NX-FU-04, `deny_nexum = false`) — pas de
//! double implémentation. [`crate::fs_tool::resolve_in_roots`] délègue ici.
//!
//! Algorithme de [`Confine::confine`] :
//! 1. normalisation lexicale (absolu conservé tel quel, relatif joint au
//!    `cwd` ; `.` ignoré, `..` défait avec erreur au-dessus de la racine ;
//!    sous Windows, points et espaces **finaux** de chaque composant
//!    Normal strippés — Win32 les retire avant résolution, C3) ;
//! 2. deny `.nexum` lexical (si demandé) : tout composant Normal égal à
//!    `.nexum` est refusé **pendant** la normalisation — les formes
//!    normalisées équivalentes (`./.nexum/x`, `.//.nexum/x`,
//!    `sub/../.nexum/x`) le sont donc de la même façon ;
//! 3. canonicalisation du plus long préfixe existant : `canonicalize` sur
//!    l'ancêtre existant, ré-attache lexicale des composants restants
//!    (fichiers absents tolérés) ; chaque composant réattaché (cumul
//!    progressif du chemin, pas seulement le dernier) est contrôlé par
//!    `symlink_metadata` : un reparse point pendant — lien symbolique
//!    fichier ou jonction dont la cible n'existe pas — est refusé
//!    (fail-closed), car l'écriture suivrait ce lien hors root alors que
//!    la vérification n'a vu que la forme lexicale (C2) ; un chemin
//!    devenu invérifiable est refusé (fail-closed) ;
//! 4. deny `.nexum` canonique (si demandé) : un lien symbolique/jonction
//!    interne qui résout vers `.nexum` est refusé après résolution réelle ;
//! 5. vérification sous-root sur les chemins canonicalisés (les deux
//!    côtés), composant par composant — insensible à la casse sous Windows
//!    (`to_ascii_lowercase` par composant), sensible sur POSIX.
//!
//! # Préfixe verbatim Windows
//!
//! `std::fs::canonicalize` renvoie `\\?\C:\…` (ou `\\?\UNC\…`) sous
//! Windows ; le préfixe verbatim est retiré avant toute comparaison, sinon
//! elle échoue systématiquement (piège connu).
//!
//! # Limites Windows (C2/C3)
//!
//! - La création d'un symlink **fichier** exige le mode développeur (ou
//!   une élévation) : le cas pendant n'est pas reproductible dans les
//!   tests Windows CI ; il est couvert par
//!   `dangling_file_symlink_write_is_refused` (cfg unix).
//! - Une jonction pendant (`mklink /J` vers une cible absente) est un
//!   composant « répertoire » côté Win32, mais `symlink_metadata` la
//!   signale comme symlink (`is_symlink`) : elle est couverte par la même
//!   vérification C2.
//! - Win32 retire points et espaces finaux des composants (`foo.` ≡
//!   `foo`) : le strip C3 aligne la comparaison lexicale (deny `.nexum`,
//!   sous-root) sur la résolution réelle de l'OS ; sur POSIX `foo.` est un
//!   nom valide et n'est jamais strippé.
//!
//! # Limite TOCTOU (documentée, assumée)
//!
//! La vérification (canonicalisation + sous-root) et le syscall d'usage
//! (lecture, écriture) sont deux instants distincts : un lien peut être
//! substitué entre les deux. Le durcissement C2 (reparse points réattachés
//! refusés) réduit cette fenêtre mais ne l'élimine pas : un composant peut
//! toujours être substitué après la vérification. Le confinement est
//! best-effort — **pas une sandbox complète** ; la garantie forte suppose
//! un sandboxing OS (hors périmètre du lot P0-F).

use std::borrow::Cow;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use crate::registry::ToolError;

/// Politique de confinement d'un chemin (P0-F / NX-FU-04) : fonctions
/// associées, pas de struct d'état.
pub struct Confine;

impl Confine {
    /// Résout et confine un chemin dans le root set.
    ///
    /// - `deny_nexum = true` (outil `fs`) : tout composant `.nexum` est
    ///   refusé, avant normalisation lexicale ET après canonicalisation
    ///   (comparaison insensible à la casse sous Windows uniquement) ;
    /// - `deny_nexum = false` (artefacts internes privilégiés, NX-FU-04) :
    ///   le chemin `.nexum/artifacts/…` est admis mais passe par les mêmes
    ///   vérifications canonicalisation + sous-root (un `.nexum` redirigé
    ///   hors workspace par un lien reste refusé).
    ///
    /// Limite TOCTOU : voir la doc de module — best-effort, pas une
    /// sandbox complète.
    pub fn confine(
        roots: &[PathBuf],
        cwd: &Path,
        path: &Path,
        deny_nexum: bool,
    ) -> Result<PathBuf, ToolError> {
        // 1. Lexical : absolu donné tel quel (et restant dans un root),
        //    relatif joint au cwd, puis normalisation sans toucher le disque
        //    (fichier absent OK). Comportement inchangé hors strip C3
        //    (non-régression).
        let base = if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        };
        let mut out = PathBuf::new();
        for comp in base.components() {
            match comp {
                Component::Prefix(p) => out.push(p.as_os_str()),
                Component::RootDir => out.push("/"),
                Component::CurDir => {}
                Component::ParentDir => {
                    if !out.pop() {
                        return Err(ToolError::InvalidArgs(format!(
                            "chemin au-dessus de la racine : {}",
                            path.display()
                        )));
                    }
                }
                Component::Normal(c) => {
                    // C3 (Windows) : aligner sur la résolution Win32 — le
                    // composant strippé est celui que l'OS résoudra réellement
                    // au syscall (`.nexum.` ≡ `.nexum`), deny comme sous-root
                    // comparent donc cette forme.
                    let stripped = strip_component_suffix(c)?;
                    let c: &OsStr = &stripped;
                    // 2. Deny `.nexum` lexical : avant toute résolution.
                    if deny_nexum && is_nexum_component(c) {
                        return Err(ToolError::OutsideRoot {
                            path: out.join(c).display().to_string(),
                        });
                    }
                    out.push(c);
                }
            }
        }

        // 3. Canonicalisation du plus long préfixe existant.
        let canonical = canonicalize_longest_prefix(&out)?;

        // 4. Deny `.nexum` canonique : contournement par symlink/jonction
        //    interne résolvant vers `.nexum`.
        if deny_nexum {
            for comp in canonical.components() {
                if let Component::Normal(c) = comp
                    && is_nexum_component(c)
                {
                    return Err(ToolError::OutsideRoot {
                        path: canonical.display().to_string(),
                    });
                }
            }
        }

        // 5. Sous-root : comparaison composant par composant sur les deux
        //    chemins canonicalisés.
        for root in roots {
            let root_canon = strip_verbatim(&std::fs::canonicalize(root).map_err(|e| {
                ToolError::Io(format!(
                    "root invérifiable (canonicalisation impossible) : {} : {e}",
                    root.display()
                ))
            })?);
            if path_within(&canonical, &root_canon) {
                return Ok(canonical);
            }
        }
        Err(ToolError::OutsideRoot {
            path: canonical.display().to_string(),
        })
    }
}

/// Canonicalise le plus long préfixe existant de `p` (remonter vers
/// l'ancêtre existant, `canonicalize` sur celui-ci, ré-attache lexicale des
/// composants restants). Aucun préfixe canonisable → chemin invérifiable →
/// fail-closed (`InvalidArgs`).
fn canonicalize_longest_prefix(p: &Path) -> Result<PathBuf, ToolError> {
    let comps: Vec<Component> = p.components().collect();
    for take in (1..=comps.len()).rev() {
        let prefix: PathBuf = comps[..take].iter().collect();
        if let Ok(canon) = std::fs::canonicalize(&prefix) {
            let mut out = strip_verbatim(&canon);
            for comp in &comps[take..] {
                out.push(comp.as_os_str());
                // C2 : un composant réattaché lexicalement doit être un vrai
                // nom, pas un reparse point pendant (symlink fichier ou
                // jonction dont la cible n'existe pas — `canonicalize` a
                // échoué dessus, l'écriture suivrait ce lien hors root alors
                // que la vérification sous-root n'a vu que la forme
                // lexicale). `symlink_metadata` ne suit pas le lien ;
                // cumul progressif (`out`) pour contrôler chaque composant
                // réattaché, pas seulement le dernier. Erreur (composant
                // absent — cas nominal d'un fichier à créer — ou non
                // accessible) → pas de refus : rien à suivre sur disque.
                if let Ok(md) = std::fs::symlink_metadata(&out)
                    && md.file_type().is_symlink()
                {
                    return Err(ToolError::OutsideRoot {
                        path: format!(
                            "{} (composant réattaché « {} » : reparse point pendant, refusé)",
                            out.display(),
                            comp.as_os_str().to_string_lossy()
                        ),
                    });
                }
            }
            return Ok(out);
        }
    }
    Err(ToolError::InvalidArgs(format!(
        "chemin invérifiable (canonicalisation impossible à tout préfixe) : {}",
        p.display()
    )))
}

/// Retire le préfixe verbatim Windows produit par `canonicalize`
/// (`\\?\C:\…` → `C:\…`, `\\?\UNC\serveur\partage\…` →
/// `\\serveur\partage\…`). Sans ce retrait, la comparaison avec un root non
/// verbatim échoue systématiquement (piège connu). No-op ailleurs (un
/// chemin canonicalisé POSIX commence toujours par `/`).
fn strip_verbatim(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    p.to_path_buf()
}

/// C3 (Windows uniquement) : Win32 retire les points et espaces **finaux**
/// de chaque composant avant résolution — `foo.`, `foo  `, `foo. .` sont
/// tous résolus comme `foo` au syscall. Les comparaisons lexicales (deny
/// `.nexum`, sous-root) portent donc sur la forme strippée, alignée sur ce
/// que l'OS résoudra réellement (sinon `deny .nexum` laisse passer
/// `.nexum.` tant que `.nexum` n'existe pas encore). Composant réduit à
/// vide par le strip (ex. `...`) : nom impossible à créer sous NTFS →
/// `InvalidArgs` (fail-closed). Le composant inchangé est renvoyé tel quel
/// (emprunt, aucune allocation, aucune altération d'un nom non-UTF-8).
#[cfg(windows)]
fn strip_component_suffix(c: &OsStr) -> Result<Cow<'_, OsStr>, ToolError> {
    use std::ffi::OsString;
    let s = c.to_string_lossy();
    let trimmed = s.trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return Err(ToolError::InvalidArgs(format!(
            "composant invalide sous Windows (points/espaces finaux uniquement) : {s:?}"
        )));
    }
    if trimmed.len() == s.len() {
        Ok(Cow::Borrowed(c))
    } else {
        Ok(Cow::Owned(OsString::from(trimmed)))
    }
}

/// No-op POSIX : `foo.` y est un nom valide et distinct, jamais strippé.
#[cfg(not(windows))]
fn strip_component_suffix(c: &OsStr) -> Result<Cow<'_, OsStr>, ToolError> {
    Ok(Cow::Borrowed(c))
}

/// Le composant est-il `.nexum` ? Insensible à la casse sous Windows
/// uniquement (NTFS ne distingue pas) ; POSIX est sensible.
fn is_nexum_component(c: &OsStr) -> bool {
    let s = c.to_string_lossy();
    if cfg!(windows) {
        s.eq_ignore_ascii_case(".nexum")
    } else {
        s.as_ref() == ".nexum"
    }
}

/// `child` est-il sous `root` ? Comparaison composant par composant,
/// insensible à la casse sous Windows (`to_ascii_lowercase` par composant),
/// sensible sur POSIX.
fn path_within(child: &Path, root: &Path) -> bool {
    let mut ci = child.components().map(component_key);
    let mut ri = root.components().map(component_key);
    loop {
        match (ri.next(), ci.next()) {
            // Root entièrement couvert par `child` (égaux ou plus profond).
            (None, _) => return true,
            // `child` plus court que le root → dehors.
            (Some(_), None) => return false,
            (Some(r), Some(c)) => {
                if r != c {
                    return false;
                }
            }
        }
    }
}

/// Clé de comparaison d'un composant (pli de casse sous Windows uniquement).
fn component_key(c: Component<'_>) -> String {
    let s = c.as_os_str().to_string_lossy().into_owned();
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s
    }
}

/// Assainit un fragment de nom de fichier (NX-FU-04, réserve R2 du lot
/// P0-A) : ne conserve que `[A-Za-z0-9._-]`, le reste → `_` ; tronque à
/// 80 caractères ; chaîne vide ou tout-underscore → `unnamed` (une chaîne
/// réduite à des points, ex. `..`, devient aussi `unnamed` : un composant
/// ne doit jamais pouvoir dénoter un répertoire parent).
#[must_use]
pub fn sanitize_filename(s: &str) -> String {
    let filtered: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let out: String = filtered.chars().take(80).collect();
    if out.is_empty() || out.chars().all(|c| c == '_') || out.chars().all(|c| c == '.') {
        return "unnamed".to_owned();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Racine temporaire dédiée (jamais un vrai chemin utilisateur).
    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nexum-confine-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Crée une jonction Windows pointant vers `target`. L'API std
    /// `std::os::windows::fs::junction` est encore nightly-only (feature
    /// `junction`), donc création via `cmd /c mklink /J` (ne requiert pas
    /// d'élévation, cmd.exe toujours présent) avec résultat déterministe :
    /// `Ok(())` seulement si la commande réussit ET que le lien existe
    /// réellement ensuite.
    #[cfg(windows)]
    fn create_junction(link: &Path, target: &Path) -> std::io::Result<()> {
        let output = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .map_err(|e| std::io::Error::other(format!("mklink injoignable : {e}")))?;
        if !output.status.success() {
            return Err(std::io::Error::other(format!(
                "mklink /J a échoué ({}) : {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        // Double vérification : la jonction doit exister réellement (sans
        // suivre le lien) — un succès rapporté par cmd ne suffit pas.
        if link.symlink_metadata().is_err() {
            return Err(std::io::Error::other(format!(
                "mklink /J rapporte un succès mais {link:?} n'existe pas"
            )));
        }
        Ok(())
    }

    /// Politique de lien de répertoire (correctif C13 — plus de faux vert) :
    /// jonction Windows (sans `cmd /c mklink` nu : voir `create_junction`,
    /// résultat vérifié et déterministe) ou symlink POSIX.
    ///
    /// - `true` : le lien existe, le scénario doit s'exécuter ;
    /// - `false` : skip explicite demandé via `NEXUM_SKIP_JUNCTION_TESTS=1`
    ///   (seule échappatoire, toujours annoncée par un `SKIP …`) ;
    /// - sinon PANIQUE : un échec de création sur une plateforme où le
    ///   scénario est requis fait échouer le test — jamais de PASS sans rien
    ///   tester.
    fn require_dir_link(link: &Path, target: &Path) -> bool {
        #[cfg(windows)]
        {
            if std::env::var("NEXUM_SKIP_JUNCTION_TESTS").as_deref() == Ok("1") {
                eprintln!(
                    "SKIP jonction demandée via NEXUM_SKIP_JUNCTION_TESTS=1 : {link:?} → {target:?}"
                );
                return false;
            }
            if let Err(e) = create_junction(link, target) {
                panic!(
                    "environnement incapable de créer une jonction {link:?} → {target:?} : {e} — \
                     scénario non évaluable (échappatoire documentée : \
                     NEXUM_SKIP_JUNCTION_TESTS=1)"
                );
            }
            true
        }
        #[cfg(not(windows))]
        {
            if std::env::var("NEXUM_SKIP_JUNCTION_TESTS").as_deref() == Ok("1") {
                eprintln!(
                    "SKIP symlink demandé via NEXUM_SKIP_JUNCTION_TESTS=1 : {link:?} → {target:?}"
                );
                return false;
            }
            if let Err(e) = std::os::unix::fs::symlink(target, link) {
                panic!(
                    "environnement incapable de créer un symlink {link:?} → {target:?} : {e} — \
                     scénario non évaluable (échappatoire documentée : \
                     NEXUM_SKIP_JUNCTION_TESTS=1)"
                );
            }
            true
        }
    }

    #[test]
    fn nexum_dir_is_refused_in_all_lexical_forms() {
        let root = temp_root("lex");
        for rel in [
            ".nexum/nexum.db",
            ".nexum/skills/x/SKILL.md",
            "./.nexum/x",
            ".//.nexum/x",
            "sub/../.nexum/x",
        ] {
            let err = Confine::confine(&[root.clone()], &root, Path::new(rel), true).unwrap_err();
            assert!(
                matches!(err, ToolError::OutsideRoot { .. }),
                "{rel} : {err:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn nexum_case_insensitive_on_windows() {
        let root = temp_root("case-win");
        let err =
            Confine::confine(&[root.clone()], &root, Path::new(".NEXUM/x"), true).unwrap_err();
        assert!(matches!(err, ToolError::OutsideRoot { .. }));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(not(windows))]
    #[test]
    fn nexum_case_sensitive_on_posix() {
        let root = temp_root("case-posix");
        let ok = Confine::confine(&[root.clone()], &root, Path::new(".NEXUM/x"), true).unwrap();
        assert!(ok.starts_with(&root));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Lien vers l'extérieur → `OutsideRoot`, y compris avec
    /// `deny_nexum = false` (la vérification sous-root s'applique aussi aux
    /// artefacts internes).
    #[test]
    fn link_to_outside_is_refused() {
        let root = temp_root("link-out");
        let outside = root.with_extension("ext");
        std::fs::create_dir_all(&outside).unwrap();
        // Politique C13 : échec de création de lien = test en échec (helper),
        // jamais un PASS silencieux ; seul `NEXUM_SKIP_JUNCTION_TESTS=1`
        // produit un skip explicite.
        if !require_dir_link(&root.join("gate"), &outside) {
            let _ = std::fs::remove_dir_all(&root);
            let _ = std::fs::remove_dir_all(&outside);
            return;
        }
        for deny in [true, false] {
            let err = Confine::confine(&[root.clone()], &root, Path::new("gate/secret.txt"), deny)
                .unwrap_err();
            assert!(
                matches!(err, ToolError::OutsideRoot { .. }),
                "deny={deny} : {err:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// Lien interne résolvant vers `.nexum` → refus par le deny canonique.
    #[test]
    fn link_into_nexum_is_refused_by_canonical_deny() {
        let root = temp_root("link-nexum");
        std::fs::create_dir_all(root.join(".nexum")).unwrap();
        if !require_dir_link(&root.join("alias"), &root.join(".nexum")) {
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let err =
            Confine::confine(&[root.clone()], &root, Path::new("alias/x.txt"), true).unwrap_err();
        assert!(matches!(err, ToolError::OutsideRoot { .. }));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `.nexum` en lien vers l'extérieur, `deny_nexum = false` (artefacts) :
    /// refusé quand même par la vérification sous-root (cœur NX-FU-04).
    #[test]
    fn nexum_link_artifact_path_is_refused_even_when_deny_disabled() {
        let root = temp_root("link-fu04");
        let outside = root.with_extension("ext");
        std::fs::create_dir_all(&outside).unwrap();
        if !require_dir_link(&root.join(".nexum"), &outside) {
            let _ = std::fs::remove_dir_all(&root);
            let _ = std::fs::remove_dir_all(&outside);
            return;
        }
        let err = Confine::confine(
            &[root.clone()],
            &root,
            Path::new(".nexum/artifacts/s1/fs-1.txt"),
            false,
        )
        .unwrap_err();
        assert!(matches!(err, ToolError::OutsideRoot { .. }));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[cfg(windows)]
    #[test]
    fn windows_dir_case_no_false_refusal() {
        let root = temp_root("case-dir");
        std::fs::create_dir_all(root.join("Dir")).unwrap();
        let ok = Confine::confine(&[root.clone()], &root, Path::new("dir/file.txt"), true).unwrap();
        // Le chemin canonicalisé porte la casse réelle du répertoire.
        assert!(ok.starts_with(&root), "{:?}", ok);
        assert!(ok.ends_with(Path::new("Dir").join("file.txt")), "{:?}", ok);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Non-régression : chemin absolu sous root admis (comportement capturé
    /// des tests existants de fs_tool).
    #[test]
    fn absolute_under_root_is_allowed() {
        let root = temp_root("abs");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let abs = root.join("sub").join("a.txt");
        let ok = Confine::confine(&[root.clone()], &root, &abs, true).unwrap();
        assert_eq!(ok, abs);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Non-régression : UNC hors root refusé (sous Windows uniquement —
    /// sur POSIX ce n'est pas un préfixe UNC).
    #[cfg(windows)]
    #[test]
    fn unc_path_is_refused() {
        let root = temp_root("unc");
        let unc = Path::new(r"\\nx-serveur-inexistant\partage\fichier.txt");
        assert!(Confine::confine(&[root.clone()], &root, unc, true).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Non-régression : `..` sortant du root set → `OutsideRoot`
    /// (comportement capturé du test `write_outside_root_set_is_denied`).
    #[test]
    fn parent_escape_from_root_set_is_refused() {
        let root = temp_root("parent");
        let err =
            Confine::confine(&[root.clone()], &root, Path::new("../escape.txt"), true).unwrap_err();
        assert!(matches!(err, ToolError::OutsideRoot { .. }));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `..` au-dessus de la racine du système de fichiers → `InvalidArgs`.
    #[cfg(windows)]
    #[test]
    fn parent_above_fs_root_is_invalid() {
        let root = temp_root("parent-fs-win");
        let err = Confine::confine(&[root.clone()], &root, Path::new(r"C:\.."), true).unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(not(windows))]
    #[test]
    fn parent_above_fs_root_is_invalid() {
        let root = temp_root("parent-fs-unix");
        let err = Confine::confine(&[root.clone()], &root, Path::new("/.."), true).unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Fichier inexistant sous root admis (préfixe existant = root).
    #[test]
    fn nonexistent_under_root_is_allowed() {
        let root = temp_root("missing");
        let ok = Confine::confine(
            &[root.clone()],
            &root,
            Path::new("newdir/deep/file.txt"),
            true,
        )
        .unwrap();
        assert!(ok.starts_with(&root));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Le root lui-même symlink (POSIX) : pas de faux refus.
    #[cfg(unix)]
    #[test]
    fn root_symlink_no_false_refusal() {
        let base = temp_root("rootlink");
        let real = base.join("real");
        let link = base.join("link");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let ok = Confine::confine(&[link.clone()], &link, Path::new("sub/file.txt"), true).unwrap();
        assert!(ok.starts_with(&real));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Artefacts internes (NX-FU-04) : `.nexum/artifacts/…` sous root admis
    /// avec `deny_nexum = false`.
    #[test]
    fn artifacts_path_allowed_when_deny_disabled() {
        let root = temp_root("artifacts-ok");
        let ok = Confine::confine(
            &[root.clone()],
            &root,
            Path::new(".nexum/artifacts/s1/x.txt"),
            false,
        )
        .unwrap();
        assert!(ok.starts_with(&root));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// C2 : symlink **fichier** pendant sous le root — `canonicalize` du
    /// chemin complet échoue, le fallback réattache `link.txt` lexicalement
    /// et l'écriture suivrait le lien hors root → refus, y compris avec
    /// `deny_nexum = false` (sous-root sur la cible réelle). La lecture
    /// passe par le même resolve (`fs_tool::resolve_in_roots` délègue à
    /// `confine`) : refus identique, avant toute opération. cfg unix : la
    /// création d'un symlink fichier exige le mode développeur sous Windows.
    #[cfg(unix)]
    #[test]
    fn dangling_file_symlink_write_is_refused() {
        let root = temp_root("dangling");
        std::os::unix::fs::symlink("cible_inexistante", root.join("link.txt")).unwrap();
        for deny in [true, false] {
            let err =
                Confine::confine(&[root.clone()], &root, Path::new("link.txt"), deny).unwrap_err();
            assert!(
                matches!(err, ToolError::OutsideRoot { .. }),
                "deny={deny} : {err:?}"
            );
            // Le message cite le composant fautif.
            assert!(err.to_string().contains("link.txt"), "deny={deny} : {err}");
        }
        // Chemin d'écriture et de lecture : même resolve, même refus.
        let err = crate::fs_tool::resolve_in_roots(&[root.clone()], &root, "link.txt").unwrap_err();
        assert!(matches!(err, ToolError::OutsideRoot { .. }), "{err:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// C3 : `.nexum.` (et `.nexum ` avec espace final) est résolu comme le
    /// vrai `.nexum` par Win32 → refusé par le deny lexical comme lui, même
    /// quand `.nexum` n'existe pas encore sur disque.
    #[cfg(windows)]
    #[test]
    fn nexum_trailing_dot_is_refused() {
        let root = temp_root("trail-dot");
        for rel in [".nexum./x", ".nexum /x"] {
            let err = Confine::confine(&[root.clone()], &root, Path::new(rel), true).unwrap_err();
            assert!(
                matches!(err, ToolError::OutsideRoot { .. }),
                "{rel} : {err:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// C3 : pas de faux refus — `dir.` (nom impossible à créer sur NTFS)
    /// est comparé comme `dir` (existant) et est donc admis ; les composants
    /// normaux sans points/espaces finaux passent toujours.
    #[cfg(windows)]
    #[test]
    fn windows_trailing_dot_no_false_refusal() {
        let root = temp_root("trail-ok");
        std::fs::create_dir_all(root.join("dir")).unwrap();
        let ok =
            Confine::confine(&[root.clone()], &root, Path::new("dir./file.txt"), true).unwrap();
        assert!(ok.starts_with(&root), "{ok:?}");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let ok = Confine::confine(&[root.clone()], &root, Path::new("sub/file.txt"), true).unwrap();
        assert!(ok.starts_with(&root), "{ok:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// D1 : chemin absolu hors du root set → `OutsideRoot`
    /// (multi-plateforme), y compris avec `deny_nexum = false`.
    #[test]
    fn absolute_outside_root_is_refused() {
        let root = temp_root("abs-dehors");
        let outside = root.with_extension("dehors");
        std::fs::create_dir_all(&outside).unwrap();
        for deny in [true, false] {
            let err = Confine::confine(&[root.clone()], &root, &outside, deny).unwrap_err();
            assert!(
                matches!(err, ToolError::OutsideRoot { .. }),
                "deny={deny} : {err:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn sanitize_filename_blocks_traversal() {
        // Séparateurs → `_` : aucun composant de traversal possible.
        assert_eq!(sanitize_filename(r"..\..\evil"), ".._.._evil");
        assert_eq!(sanitize_filename("../../evil"), ".._.._evil");
        // `..` seul → `unnamed` (jamais un répertoire parent).
        assert_eq!(sanitize_filename(".."), "unnamed");
    }

    #[test]
    fn sanitize_filename_keeps_safe_names() {
        assert_eq!(sanitize_filename("call-mock-1"), "call-mock-1");
        assert_eq!(sanitize_filename("fs-tc_42.txt"), "fs-tc_42.txt");
    }

    #[test]
    fn sanitize_filename_edge_cases() {
        assert_eq!(sanitize_filename(""), "unnamed");
        assert_eq!(sanitize_filename("___"), "unnamed");
        let s = sanitize_filename(&"a".repeat(120));
        assert_eq!(s.len(), 80);
        assert_eq!(sanitize_filename("café→héllo"), "caf__h_llo");
    }
}
