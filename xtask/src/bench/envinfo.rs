//! Métadonnées d'environnement de mesure (comparabilité des baselines).
//!
//! Une baseline n'est comparable qu'à un environnement identique :
//! la clé `{os}-{arch}-{profile}` est la condition minimale de
//! comparabilité (profil debug/release = mondes incomparables, OS =
//! coût d'appels système différent).

use std::process::Command;

use sysinfo::System;

#[derive(Debug, Clone)]
pub struct EnvInfo {
    pub os: String,
    pub arch: String,
    pub cpu: String,
    pub logical_cpus: usize,
    pub rustc: String,
    pub profile: &'static str,
}

impl EnvInfo {
    /// Détecte l'environnement courant (OS, arch, CPU, rustc, profil).
    #[must_use]
    pub fn detect() -> Self {
        let sys = System::new_all();
        let cpu = sys
            .cpus()
            .iter()
            .next()
            .map(|c| c.brand().trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_owned());
        let logical_cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        Self {
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            cpu,
            logical_cpus,
            rustc: rustc_version(),
            profile: if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            },
        }
    }

    /// Clé de comparabilité : `{os}-{arch}-{profile}`.
    #[must_use]
    pub fn key(&self) -> String {
        format!("{}-{}-{}", self.os, self.arch, self.profile)
    }

    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "os": self.os,
            "arch": self.arch,
            "cpu": self.cpu,
            "logical_cpus": self.logical_cpus,
            "rustc": self.rustc,
            "profile": self.profile,
        })
    }
}

/// Version rustc (`1.xx.y`) via `rustc --version`, `"unknown"` si indisponible.
fn rustc_version() -> String {
    Command::new("rustc")
        .arg("--version")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.split_whitespace().nth(1).map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}
