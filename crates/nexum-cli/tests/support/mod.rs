//! Harnais PTY partagé des binaires de test `tui.rs` et `e2e.rs` (extrait de
//! l'ancien `tui.rs`, correctif C23) : le binaire `nexum` tourne dans un
//! pseudo-terminal créé directement par portable-pty. La paire PTY est
//! conservée en vie par `Screen` — la drop fermerait le master et détruirait
//! la console du child sous ConPTY (piège historique de l'ancien harnais
//! testty : frames vides puis timeout).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use portable_pty::{Child, CommandBuilder, NativePtySystem, PtyPair, PtySize, PtySystem};

/// Délai maximal d'apparition d'un texte à l'écran.
pub const SCREEN_TIMEOUT: Duration = Duration::from_secs(30);

/// Garde-fou (C23) : un PTY vivant produit son premier rendu bien avant ce
/// délai. Si un `wait_for` démarre alors qu'aucun octet n'a été reçu et que
/// rien n'arrive dans ce délai, la console est considérée morte et le test
/// échoue immédiatement (avec dump du buffer brut) au lieu d'épuiser le
/// délai complet — un diagnostic « console morte » ne doit jamais passer
/// silencieusement. Marge relevée (C23 revisité) pour absorber les lenteurs
/// CI sans affaiblir le diagnostic, qui reste immédiat.
const NO_OUTPUT_TIMEOUT: Duration = Duration::from_secs(10);

/// Nom du fichier SQLite de session passé au binaire via `--store`.
pub const STORE_FILE: &str = "session.db";

/// Répertoire temporaire dédié à un test (préfixe `nexum-<suite>-…`), purgé
/// avant usage.
pub fn tmp(suite: &str, name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nexum-{suite}-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// La TUI en cours d'exécution dans un pseudo-terminal.
pub struct Screen {
    output: Arc<Mutex<Vec<u8>>>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
    /// Étiquette de diagnostic (nom du répertoire de session).
    tag: String,
    /// La paire PTY doit survivre au processus : elle porte la console.
    _pty: PtyPair,
}

/// Lance la TUI sur un script mock, dans un répertoire temporaire dédié ;
/// `allow` autorise les permissions automatiquement.
pub fn spawn(suite: &str, name: &str, script: &str, allow: bool) -> (Screen, PathBuf) {
    let dir = tmp(suite, name);
    std::fs::write(dir.join("script.json"), script).unwrap();
    let mut args = vec![
        String::from("--mock"),
        dir.join("script.json").display().to_string(),
    ];
    if allow {
        args.push(String::from("--allow"));
    }
    spawn_in(&dir, args)
}

/// Lance la TUI dans `dir` avec des arguments libres (mode réel, sans mock).
pub fn spawn_in(dir: &Path, args: Vec<String>) -> (Screen, PathBuf) {
    let pty = NativePtySystem::default()
        .openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_nexum"));
    for arg in &args {
        cmd.arg(arg);
    }
    cmd.arg("--cwd");
    cmd.arg(dir);
    cmd.arg("--store");
    cmd.arg(dir.join(STORE_FILE));
    cmd.cwd(dir);
    let child = pty.slave.spawn_command(cmd).unwrap();
    let writer = pty.master.take_writer().unwrap();
    let mut reader = pty.master.try_clone_reader().unwrap();
    let output = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&output);
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => sink.lock().unwrap().extend_from_slice(&chunk[..n]),
            }
        }
    });
    let tag = dir
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    (
        Screen {
            output,
            writer,
            child,
            tag,
            _pty: pty,
        },
        dir.to_path_buf(),
    )
}

/// Vue aplatie de la sortie du terminal : les séquences VT sont retirées et
/// les déplacements du curseur vers la droite redeviennent des espaces (le
/// pseudo-terminal de Windows compresse les blancs de cette façon). Un texte
/// y figure dès qu'il a été affiché, même effacé ensuite.
fn plain(output: &[u8]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < output.len() {
        if output[i] != 0x1b {
            let start = i;
            while i < output.len() && output[i] != 0x1b {
                i += 1;
            }
            out.push_str(&String::from_utf8_lossy(&output[start..i]));
        } else if output.get(i + 1) == Some(&b']') {
            // Titre de fenêtre : ignoré jusqu'à BEL ou ESC \.
            i += 2;
            while i < output.len() && output[i] != 0x07 {
                if output[i] == 0x1b && output.get(i + 1) == Some(&b'\\') {
                    break;
                }
                i += 1;
            }
            i += if output.get(i) == Some(&0x07) { 1 } else { 2 };
        } else if output.get(i + 1) == Some(&b'[') {
            let mut j = i + 2;
            let mut params = String::new();
            while j < output.len() && (output[j].is_ascii_digit() || output[j] == b';') {
                params.push(output[j] as char);
                j += 1;
            }
            if j < output.len() && output[j] == b'C' {
                let steps = params
                    .split(';')
                    .next()
                    .and_then(|p| p.parse::<usize>().ok())
                    .filter(|n| *n > 0)
                    .unwrap_or(1);
                out.extend(std::iter::repeat(' ').take(steps));
            }
            i = (j + 1).min(output.len());
        } else {
            i += 1;
        }
    }
    out
}

impl Screen {
    /// Envoie des touches (`\r` = Entrée).
    pub fn send(&mut self, keys: &str) {
        self.writer.write_all(keys.as_bytes()).unwrap();
        self.writer.flush().unwrap();
    }

    /// Envoie Échap. Un Échap isolé doit arriver seul : suivi d'un caractère,
    /// le terminal le lirait comme Alt + caractère.
    pub fn escape(&mut self) {
        self.send("\x1b");
        std::thread::sleep(Duration::from_millis(200));
    }

    /// Texte aplati de tout ce que la TUI a affiché depuis le lancement.
    pub fn text(&self) -> String {
        plain(&self.output.lock().unwrap())
    }

    /// Code de sortie si la TUI a déjà quitté.
    fn exited(&mut self) -> Option<i32> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(status.exit_code() as i32),
            _ => None,
        }
    }

    /// Attend qu'un texte apparaisse à l'écran ; s'arrête si la TUI quitte.
    pub fn wait_for(&mut self, needle: &str) -> bool {
        self.wait_for_with(needle, SCREEN_TIMEOUT)
    }

    /// Idem avec un délai maximal explicite (appels modèle réels). Garde-fou
    /// (C23) : tant que le PTY n'a produit AUCUN octet, un silence de
    /// [`NO_OUTPUT_TIMEOUT`] provoque un échec immédiat avec dump brut (cf.
    /// [`Self::fail_no_output`]) ; dès que du texte est arrivé, le délai
    /// normal reprend ses droits.
    pub fn wait_for_with(&mut self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut silence_limit = if self.output.lock().unwrap().is_empty() {
            Some(Instant::now() + NO_OUTPUT_TIMEOUT.min(timeout))
        } else {
            None
        };
        while Instant::now() < deadline {
            if self.text().contains(needle) {
                return true;
            }
            if self.output.lock().unwrap().is_empty() {
                if let Some(limit) = silence_limit {
                    if Instant::now() >= limit {
                        self.fail_no_output();
                    }
                }
            } else {
                silence_limit = None;
            }
            if self.exited().is_some() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    /// Attend la fin du processus et renvoie son code de sortie.
    pub fn exit_code(&mut self) -> Option<i32> {
        let deadline = Instant::now() + SCREEN_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(code) = self.exited() {
                return Some(code);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        None
    }

    /// Échec immédiat (C23) : aucun octet reçu du PTY dans le délai de
    /// garde. Écrit le buffer brut dans `%TEMP%` pour diagnostic puis
    /// panique — jamais de PASS silencieux sur une console morte.
    fn fail_no_output(&self) -> ! {
        let raw = self.output.lock().unwrap();
        let path = std::env::temp_dir().join(format!(
            "nexum-pty-silence-{}-{}.txt",
            std::process::id(),
            self.tag
        ));
        let _ = std::fs::write(&path, &*raw);
        panic!(
            "aucune sortie PTY après {:?} (console morte ? cf. piège ConPTY historique) : \
             buffer brut dans {}",
            NO_OUTPUT_TIMEOUT,
            path.display()
        );
    }

    /// Message d'échec : code de sortie éventuel et fin de l'écran aplati.
    pub fn report(&mut self) -> String {
        let text = self.text();
        let tail: String = text
            .chars()
            .rev()
            .take(400)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("sortie={:?} ecran={tail}", self.exited())
    }
}

/// D3 : un `Screen` qui meurt (assert en échec, panique) tue le child PTY —
/// sinon la TUI survivrait brièvement au test (surtout sous POSIX) en
/// détenant `session.db`, et le `remove_dir_all` final ou un test suivant
/// pourrait trébucher sur la base encore ouverte. Best-effort : après un
/// `/exit` réussi le child a déjà quitté et le kill échoue sans conséquence.
/// Exécuté AVANT la libération des champs (la paire PTY porte la console,
/// cf. piège ConPTY du module).
impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}
