//! Filesystem confinement (lot P0-F / NX-FU-04): secure resolution of a
//! path within the root set.
//!
//! The **single** component shared by the `fs` tool (deny `.nexum`) and by
//! the internal artifacts path (NX-FU-04, `deny_nexum = false`) — no
//! double implementation. [`crate::fs_tool::resolve_in_roots`] delegates
//! here.
//!
//! Algorithm of [`Confine::confine`]:
//! 1. lexical normalization (absolute kept as-is, relative joined to
//!    `cwd`; `.` ignored, `..` unwound with an error above the root;
//!    on Windows, **trailing** dots and spaces of each component
//!    Normal stripped — Win32 removes them before resolution, C3);
//! 2. deny `.nexum` lexical (when requested): any Normal component equal
//!    to `.nexum` is refused **during** normalization — the equivalent
//!    normalized forms (`./.nexum/x`, `.//.nexum/x`,
//!    `sub/../.nexum/x`) are therefore refused the same way;
//! 3. canonicalization of the longest existing prefix: `canonicalize` on
//!    the existing ancestor, lexical re-attachment of the remaining
//!    components (missing files tolerated); each re-attached component
//!    (progressive accumulation of the path, not only the last one) is
//!    checked by `symlink_metadata`: a dangling reparse point — file
//!    symbolic link or junction whose target does not exist — is refused
//!    (fail-closed), because the write would follow that link outside the
//!    root while the check only saw the lexical form (C2); a path that
//!    becomes unverifiable is refused (fail-closed);
//! 4. deny `.nexum` canonical (when requested): an internal
//!    symbolic link/junction that resolves to `.nexum` is refused after
//!    real resolution;
//! 5. sub-root check on the canonicalized paths (both sides), component
//!    by component — case-insensitive on Windows (`to_ascii_lowercase`
//!    per component), case-sensitive on POSIX.
//!
//! # Windows verbatim prefix
//!
//! `std::fs::canonicalize` returns `\\?\C:\…` (or `\\?\UNC\…`) on
//! Windows; the verbatim prefix is stripped before any comparison,
//! otherwise it would fail systematically (known pitfall).
//!
//! # Windows limitations (C2/C3)
//!
//! - Creating a **file** symlink requires developer mode (or elevation):
//!   the dangling case is not reproducible in the Windows CI tests; it is
//!   covered by `dangling_file_symlink_write_is_refused` (cfg unix).
//! - A dangling junction (`mklink /J` to a missing target) is a "directory"
//!   component on the Win32 side, but `symlink_metadata` reports it as a
//!   symlink (`is_symlink`): it is covered by the same C2 check.
//! - Win32 strips trailing dots and spaces from components (`foo.` ≡
//!   `foo`): the C3 strip aligns the lexical comparisons (deny `.nexum`,
//!   sub-root) with the real OS resolution; on POSIX `foo.` is a valid
//!   name and is never stripped.
//!
//! # TOCTOU limit (documented, accepted)
//!
//! The check (canonicalization + sub-root) and the use syscall (read,
//! write) are two distinct instants: a link can be substituted between
//! the two. The C2 hardening (re-attached reparse points refused) narrows
//! this window but does not eliminate it: a component can still be
//! substituted after the check. Confinement is best-effort — **not a full
//! sandbox**; a strong guarantee requires OS sandboxing (outside the scope
//! of lot P0-F).

use std::borrow::Cow;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use crate::registry::ToolError;

/// Path confinement policy (P0-F / NX-FU-04): associated functions, no
/// stateful struct.
pub struct Confine;

impl Confine {
    /// Resolves and confines a path within the root set.
    ///
    /// - `deny_nexum = true` (`fs` tool): any `.nexum` component is
    ///   refused, before lexical normalization AND after canonicalization
    ///   (case-insensitive comparison on Windows only);
    /// - `deny_nexum = false` (privileged internal artifacts, NX-FU-04):
    ///   the `.nexum/artifacts/…` path is admitted but goes through the
    ///   same canonicalization + sub-root checks (a `.nexum` redirected
    ///   outside the workspace by a link is still refused).
    ///
    /// TOCTOU limit: see the module docs — best-effort, not a full
    /// sandbox.
    pub fn confine(
        roots: &[PathBuf],
        cwd: &Path,
        path: &Path,
        deny_nexum: bool,
    ) -> Result<PathBuf, ToolError> {
        // 1. Lexical: absolute given as-is (and staying in a root),
        //    relative joined to cwd, then normalization without touching
        //    the disk (missing file OK). Unchanged behavior apart from the
        //    C3 strip (non-regression).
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
                    // C3 (Windows): align with Win32 resolution — the
                    // stripped component is the one the OS will actually
                    // resolve at the syscall (`.nexum.` ≡ `.nexum`), so
                    // deny and sub-root compare this form.
                    let stripped = strip_component_suffix(c)?;
                    let c: &OsStr = &stripped;
                    // 2. Deny `.nexum` lexical: before any resolution.
                    if deny_nexum && is_nexum_component(c) {
                        return Err(ToolError::OutsideRoot {
                            path: out.join(c).display().to_string(),
                        });
                    }
                    out.push(c);
                }
            }
        }

        // 3. Canonicalization of the longest existing prefix.
        let canonical = canonicalize_longest_prefix(&out)?;

        // 4. Deny `.nexum` canonical: bypass via an internal
        //    symlink/junction resolving to `.nexum`.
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

        // 5. Sub-root: component-by-component comparison on both
        //    canonicalized paths.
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

/// Canonicalizes the longest existing prefix of `p` (walk up to the
/// existing ancestor, `canonicalize` it, lexical re-attachment of the
/// remaining components). No canonicalizable prefix → unverifiable path →
/// fail-closed (`InvalidArgs`).
fn canonicalize_longest_prefix(p: &Path) -> Result<PathBuf, ToolError> {
    let comps: Vec<Component> = p.components().collect();
    for take in (1..=comps.len()).rev() {
        let prefix: PathBuf = comps[..take].iter().collect();
        if let Ok(canon) = std::fs::canonicalize(&prefix) {
            let mut out = strip_verbatim(&canon);
            for comp in &comps[take..] {
                out.push(comp.as_os_str());
                // C2: a component re-attached lexically must be a real
                // name, not a dangling reparse point (file symlink or
                // junction whose target does not exist — `canonicalize`
                // failed on it, the write would follow this link outside
                // the root while the sub-root check only saw the lexical
                // form). `symlink_metadata` does not follow the link;
                // progressive accumulation (`out`) to check each
                // re-attached component, not only the last one. Error
                // (component missing — nominal case of a file to create —
                // or not accessible) → no refusal: nothing to follow on
                // disk.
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

/// Strips the Windows verbatim prefix produced by `canonicalize`
/// (`\\?\C:\…` → `C:\…`, `\\?\UNC\serveur\partage\…` →
/// `\\serveur\partage\…`). Without this strip, the comparison with a
/// non-verbatim root fails systematically (known pitfall). No-op elsewhere
/// (a canonicalized POSIX path always starts with `/`).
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

/// C3 (Windows only): Win32 strips **trailing** dots and spaces from each
/// component before resolution — `foo.`, `foo  `, `foo. .` are all
/// resolved as `foo` at the syscall. The lexical comparisons (deny
/// `.nexum`, sub-root) therefore run on the stripped form, aligned with
/// what the OS will actually resolve (otherwise `deny .nexum` would let
/// `.nexum.` through as long as `.nexum` does not exist yet). A component
/// reduced to empty by the strip (e.g. `...`): a name impossible to create
/// on NTFS → `InvalidArgs` (fail-closed). An unchanged component is
/// returned as-is (borrow, no allocation, no alteration of a non-UTF-8
/// name).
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

/// No-op on POSIX: `foo.` there is a valid and distinct name, never
/// stripped.
#[cfg(not(windows))]
fn strip_component_suffix(c: &OsStr) -> Result<Cow<'_, OsStr>, ToolError> {
    Ok(Cow::Borrowed(c))
}

/// Is the component `.nexum`? Case-insensitive on Windows only (NTFS does
/// not distinguish); POSIX is case-sensitive.
fn is_nexum_component(c: &OsStr) -> bool {
    let s = c.to_string_lossy();
    if cfg!(windows) {
        s.eq_ignore_ascii_case(".nexum")
    } else {
        s.as_ref() == ".nexum"
    }
}

/// Is `child` under `root`? Component-by-component comparison,
/// case-insensitive on Windows (`to_ascii_lowercase` per component),
/// case-sensitive on POSIX.
fn path_within(child: &Path, root: &Path) -> bool {
    let mut ci = child.components().map(component_key);
    let mut ri = root.components().map(component_key);
    loop {
        match (ri.next(), ci.next()) {
            // Root entirely covered by `child` (equal or deeper).
            (None, _) => return true,
            // `child` shorter than the root → outside.
            (Some(_), None) => return false,
            (Some(r), Some(c)) => {
                if r != c {
                    return false;
                }
            }
        }
    }
}

/// Comparison key of a component (case folding on Windows only).
fn component_key(c: Component<'_>) -> String {
    let s = c.as_os_str().to_string_lossy().into_owned();
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s
    }
}

/// Sanitizes a filename fragment (NX-FU-04, R2 reservation of lot
/// P0-A): keeps only `[A-Za-z0-9._-]`, the rest → `_`; truncates to 80
/// characters; empty string or all-underscore → `unnamed` (a string
/// reduced to dots, e.g. `..`, also becomes `unnamed`: a component must
/// never be able to denote a parent directory).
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

    /// Dedicated temporary root (never a real user path).
    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nexum-confine-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn canonical_test_path(p: &Path) -> PathBuf {
        canonicalize_longest_prefix(p).unwrap_or_else(|_| strip_verbatim(p))
    }

    fn assert_under_root(ok: &Path, root: &Path) {
        let root = canonical_test_path(root);
        assert!(
            path_within(ok, &root),
            "{ok:?} is not under canonical root {root:?}"
        );
    }

    /// Creates a Windows junction pointing to `target`. The std API
    /// `std::os::windows::fs::junction` is still nightly-only (feature
    /// `junction`), so creation via `cmd /c mklink /J` (requires no
    /// elevation, cmd.exe always present) with a deterministic result:
    /// `Ok(())` only if the command succeeds AND the link actually exists
    /// afterwards.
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
        // Double check: the junction must actually exist (without
        // following the link) — a success reported by cmd is not enough.
        if link.symlink_metadata().is_err() {
            return Err(std::io::Error::other(format!(
                "mklink /J rapporte un succès mais {link:?} n'existe pas"
            )));
        }
        Ok(())
    }

    /// Directory link policy (C13 fix — no more false green): Windows
    /// junction (no bare `cmd /c mklink`: see `create_junction`, verified
    /// and deterministic result) or POSIX symlink.
    ///
    /// - `true`: the link exists, the scenario must run;
    /// - `false`: explicit skip requested via `NEXUM_SKIP_JUNCTION_TESTS=1`
    ///   (only escape hatch, always announced by a `SKIP …`);
    /// - otherwise PANIC: a creation failure on a platform where the
    ///   scenario is required fails the test — never a PASS without testing
    ///   anything.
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
        assert_under_root(&ok, &root);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Link to the outside → `OutsideRoot`, including with
    /// `deny_nexum = false` (the sub-root check also applies to internal
    /// artifacts).
    #[test]
    fn link_to_outside_is_refused() {
        let root = temp_root("link-out");
        let outside = root.with_extension("ext");
        std::fs::create_dir_all(&outside).unwrap();
        // C13 policy: link creation failure = failing test (helper),
        // never a silent PASS; only `NEXUM_SKIP_JUNCTION_TESTS=1`
        // produces an explicit skip.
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

    /// Internal link resolving to `.nexum` → refused by the canonical deny.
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

    /// `.nexum` as a link to the outside, `deny_nexum = false` (artifacts):
    /// still refused by the sub-root check (core of NX-FU-04).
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
        // The canonicalized path carries the real case of the directory.
        assert_under_root(&ok, &root);
        assert!(ok.ends_with(Path::new("Dir").join("file.txt")), "{:?}", ok);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Non-regression: absolute path under the root is admitted (behavior
    /// captured from the existing fs_tool tests).
    #[test]
    fn absolute_under_root_is_allowed() {
        let root = temp_root("abs");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let abs = root.join("sub").join("a.txt");
        let ok = Confine::confine(&[root.clone()], &root, &abs, true).unwrap();
        assert_eq!(ok, canonical_test_path(&abs));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Non-regression: UNC outside the root is refused (Windows only —
    /// on POSIX it is not a UNC prefix).
    #[cfg(windows)]
    #[test]
    fn unc_path_is_refused() {
        let root = temp_root("unc");
        let unc = Path::new(r"\\nx-serveur-inexistant\partage\fichier.txt");
        assert!(Confine::confine(&[root.clone()], &root, unc, true).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Non-regression: `..` escaping the root set → `OutsideRoot`
    /// (behavior captured from the `write_outside_root_set_is_denied` test).
    #[test]
    fn parent_escape_from_root_set_is_refused() {
        let root = temp_root("parent");
        let err =
            Confine::confine(&[root.clone()], &root, Path::new("../escape.txt"), true).unwrap_err();
        assert!(matches!(err, ToolError::OutsideRoot { .. }));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `..` above the filesystem root → `InvalidArgs`.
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

    /// Nonexistent file under the root is admitted (existing prefix = root).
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
        assert_under_root(&ok, &root);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The root itself a symlink (POSIX): no false refusal.
    #[cfg(unix)]
    #[test]
    fn root_symlink_no_false_refusal() {
        let base = temp_root("rootlink");
        let real = base.join("real");
        let link = base.join("link");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let ok = Confine::confine(&[link.clone()], &link, Path::new("sub/file.txt"), true).unwrap();
        assert_under_root(&ok, &real);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Internal artifacts (NX-FU-04): `.nexum/artifacts/…` under the root
    /// is admitted with `deny_nexum = false`.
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
        assert_under_root(&ok, &root);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// C2: dangling **file** symlink under the root — `canonicalize` of
    /// the full path fails, the fallback re-attaches `link.txt` lexically
    /// and the write would follow the link outside the root → refused,
    /// including with `deny_nexum = false` (sub-root on the real target).
    /// The read goes through the same resolve (`fs_tool::resolve_in_roots`
    /// delegates to `confine`): identical refusal, before any operation.
    /// cfg unix: creating a file symlink requires developer mode on
    /// Windows.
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
            // The message cites the offending component.
            assert!(err.to_string().contains("link.txt"), "deny={deny} : {err}");
        }
        // Write and read path: same resolve, same refusal.
        let err = crate::fs_tool::resolve_in_roots(&[root.clone()], &root, "link.txt").unwrap_err();
        assert!(matches!(err, ToolError::OutsideRoot { .. }), "{err:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// C3: `.nexum.` (and `.nexum ` with a trailing space) is resolved as
    /// the real `.nexum` by Win32 → refused by the lexical deny like it,
    /// even when `.nexum` does not exist on disk yet.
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

    /// C3: no false refusal — `dir.` (a name impossible to create on NTFS)
    /// is compared as `dir` (existing) and is therefore admitted; normal
    /// components without trailing dots/spaces always pass.
    #[cfg(windows)]
    #[test]
    fn windows_trailing_dot_no_false_refusal() {
        let root = temp_root("trail-ok");
        std::fs::create_dir_all(root.join("dir")).unwrap();
        let ok =
            Confine::confine(&[root.clone()], &root, Path::new("dir./file.txt"), true).unwrap();
        assert_under_root(&ok, &root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let ok = Confine::confine(&[root.clone()], &root, Path::new("sub/file.txt"), true).unwrap();
        assert_under_root(&ok, &root);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// D1: absolute path outside the root set → `OutsideRoot`
    /// (multi-platform), including with `deny_nexum = false`.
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
        // Separators → `_`: no traversal component possible.
        assert_eq!(sanitize_filename(r"..\..\evil"), ".._.._evil");
        assert_eq!(sanitize_filename("../../evil"), ".._.._evil");
        // `..` alone → `unnamed` (never a parent directory).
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
