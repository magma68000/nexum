//! Registre et dispatch des outils (backlog NX-025).
//!
//! Un appel inconnu produit une erreur structurée (jamais un panique) ;
//! chaque outil renvoie un résultat structuré (contenu, `truncated`,
//! `side_effect`, code de sortie).

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ToolCtx;

/// Famille d'outil (piste pour l'interface client, spec §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    /// Lecture (fs read/list, search).
    Read,
    /// Modification de fichiers (fs write/edit).
    Edit,
    /// Exécution (shell).
    Execute,
    /// Requête (sql).
    Query,
    /// Autre.
    Other,
}

impl ToolKind {
    /// Nom court pour la colonne `kind` du store.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Edit => "edit",
            Self::Execute => "execute",
            Self::Query => "query",
            Self::Other => "other",
        }
    }
}

/// Effet de bord déclaré par un outil (colonne `side_effect`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideEffect {
    /// Aucun effet observable.
    None,
    /// Fichiers du workspace modifiés.
    File,
    /// Commande exécutée.
    Command,
}

impl SideEffect {
    /// Nom court pour le store — vocabulaire canonique spec §9, aligné sur
    /// les constantes `nexum_swarm::side_effect`.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::File => "fs",
            Self::Command => "shell",
        }
    }
}

/// Appel d'outil à exécuter (le `id` est stable, NX-010).
#[derive(Debug, Clone)]
pub struct ToolCall {
    /// Identifiant stable de l'appel.
    pub id: String,
    /// Nom de l'outil (clé du registre).
    pub name: String,
    /// Arguments JSON validés par le schéma.
    pub arguments: Value,
    /// Famille (choisie par l'outil au dispatch).
    pub kind: ToolKind,
    /// Modifie-t-il l'environnement ? (série par session, NX-008).
    pub mutates: bool,
    /// Titre lisible pour l'interface client.
    pub title: String,
}

/// Résultat structuré d'un outil.
#[derive(Debug, Clone)]
pub struct ToolResult {
    /// Sortie (déjà tronquée et redactée par le moteur).
    pub output: String,
    /// L'appel a-t-il échoué ?
    pub is_error: bool,
    /// Code de sortie (outils de type `execute`).
    pub exit_code: Option<i32>,
    /// La sortie a-t-elle été tronquée ?
    pub truncated: bool,
    /// Effet de bord déclaré.
    pub side_effect: SideEffect,
}

impl ToolResult {
    /// Résultat texte simple.
    #[must_use]
    pub fn text(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: false,
            exit_code: None,
            truncated: false,
            side_effect: SideEffect::None,
        }
    }

    /// Résultat d'erreur (renvoyé au modèle comme échec).
    #[must_use]
    pub fn error(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: true,
            exit_code: None,
            truncated: false,
            side_effect: SideEffect::None,
        }
    }
}

/// Spécification d'outil exposée au modèle (le moteur la convertit vers
/// `nexum_model::ToolSpec` ; `tools` ne dépend pas de `model`, graphe §5.2).
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    /// Nom de l'outil.
    pub name: String,
    /// Description pour le modèle.
    pub description: String,
    /// Schéma JSON des arguments.
    pub input_schema: Value,
}

/// Erreur structurée d'un outil (jamais un panique, NX-025).
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    /// Outil inconnu du registre.
    #[error("outil inconnu : {0}")]
    UnknownTool(String),
    /// Arguments invalides (schéma manquant ou incohérents).
    #[error("arguments invalides : {0}")]
    InvalidArgs(String),
    /// Chemin hors du root set.
    #[error("chemin hors du root set : {path}")]
    OutsideRoot {
        /// Chemin refusé.
        path: String,
    },
    /// Erreur d'E/S.
    #[error("erreur d'E/S : {0}")]
    Io(String),
    /// L'opération a été annulée (annulation du tour).
    #[error("opération annulée")]
    Cancelled,
    /// Délai dépassé (outils `execute`).
    #[error("délai dépassé après {0} s")]
    Timeout(u64),
}

pub(crate) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Corps d'exécution d'un outil.
pub trait ToolHandler: Send + Sync {
    /// Exécute l'outil avec les arguments validés.
    fn run(&self, args: &Value, ctx: &ToolCtx) -> BoxFuture<'_, Result<ToolResult, ToolError>>;

    /// Effet de bord de l'opération (déclaratif, pour le store).
    fn side_effect(&self, args: &Value) -> SideEffect {
        let _ = args;
        SideEffect::None
    }

    /// Famille de l'opération (déclarative, pour le store et ACP).
    fn kind(&self, args: &Value) -> ToolKind {
        let _ = args;
        ToolKind::Other
    }

    /// L'opération modifie-t-elle l'environnement ?
    fn mutates(&self, args: &Value) -> bool {
        let _ = args;
        false
    }

    /// Titre court pour l'interface client (ex. `read src/lib.rs`).
    fn title(&self, args: &Value) -> String {
        let _ = args;
        String::new()
    }
}

/// Outil enregistré.
#[derive(Clone)]
pub struct Tool {
    /// Nom (clé du registre).
    pub name: &'static str,
    /// Corps d'exécution.
    handler: Arc<dyn ToolHandler>,
    /// Spécification pour le modèle.
    pub spec: ToolSpec,
}

impl Tool {
    /// Construit un outil à partir de son nom, sa spec et son handler.
    #[must_use]
    pub fn new(
        name: &'static str,
        description: &str,
        input_schema: Value,
        handler: Arc<dyn ToolHandler>,
    ) -> Self {
        Self {
            name,
            handler,
            spec: ToolSpec {
                name: name.to_owned(),
                description: description.to_owned(),
                input_schema,
            },
        }
    }

    /// Exécute l'outil.
    pub fn run(&self, args: &Value, ctx: &ToolCtx) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        self.handler.run(args, ctx)
    }

    /// Le handler courant (pour l'envelopper, ex. délégation client NX-016).
    #[must_use]
    pub fn handler(&self) -> Arc<dyn ToolHandler> {
        Arc::clone(&self.handler)
    }

    /// Clone avec un autre handler (même nom et même spec) — ex. enveloppe
    /// de délégation vers le client ACP (NX-016).
    #[must_use]
    pub fn with_handler(&self, handler: Arc<dyn ToolHandler>) -> Tool {
        Tool::new(
            self.name,
            &self.spec.description,
            self.spec.input_schema.clone(),
            handler,
        )
    }
}

/// Registre des outils d'une session.
#[derive(Default)]
pub struct Registry {
    tools: BTreeMap<String, Arc<Tool>>,
}

impl Registry {
    /// Registre vide.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Ajoute un outil (remplace s'il existe déjà).
    #[must_use]
    pub fn register(mut self, tool: Tool) -> Self {
        self.tools.insert(tool.name.to_owned(), Arc::new(tool));
        self
    }

    /// Outil par nom.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<Tool>> {
        self.tools.get(name).cloned()
    }

    /// Itère les outils (nom, outil).
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Arc<Tool>)> + '_ {
        self.tools.iter().map(|(name, tool)| (name.as_str(), tool))
    }

    /// Spécifications pour le modèle.
    #[must_use]
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|t| t.spec.clone()).collect()
    }

    /// Déroule les métadonnées d'un appel (famille, mutation, titre, effet).
    pub fn describe(
        &self,
        name: &str,
        args: &Value,
    ) -> Option<(ToolKind, bool, String, SideEffect)> {
        let tool = self.tools.get(name)?;
        Some((
            tool.handler.kind(args),
            tool.handler.mutates(args),
            tool.handler.title(args),
            tool.handler.side_effect(args),
        ))
    }

    /// Dispatche un appel (NX-025 : inconnu → erreur structurée).
    pub async fn dispatch(&self, call: &ToolCall, ctx: &ToolCtx) -> Result<ToolResult, ToolError> {
        let Some(tool) = self.tools.get(&call.name) else {
            return Err(ToolError::UnknownTool(call.name.clone()));
        };
        tool.run(&call.arguments, ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::SideEffect;

    /// P0-C : le vocabulaire `side_effect` persisté est canonique (spec §9,
    /// aligné sur `nexum_swarm::side_effect`).
    #[test]
    fn side_effect_as_str_canonical_vocabulary() {
        assert_eq!(SideEffect::None.as_str(), "none");
        assert_eq!(SideEffect::File.as_str(), "fs");
        assert_eq!(SideEffect::Command.as_str(), "shell");
    }

    /// NX-FU-02 (partie réalisable, post P0-D) : les `side_effect` déclarés
    /// par outil/op sont exactement conformes au vocabulaire canonique —
    /// `fs` : read/list → `none`, write/edit → `fs` ; `shell` → `shell` ;
    /// `sql` → `none` (P0-D : `Store::query` n'exécute que des requêtes
    /// readonly garanties, `stmt.readonly()` — l'outil ne mute rien).
    #[tokio::test]
    async fn side_effect_per_tool_matches_contract() {
        let path = std::env::temp_dir().join(format!("nexum-tools-se-{}-0", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = std::sync::Arc::new(nexum_store::Store::open(&path).await.unwrap());
        let reg = super::Registry::new()
            .register(crate::FsTool::tool())
            .register(crate::ShellTool::tool())
            .register(crate::SqlTool::tool(store));
        let side_effect = |name: &str, args: serde_json::Value| {
            let (_, _, _, side) = reg.describe(name, &args).expect("outil enregistré");
            side.as_str().to_owned()
        };
        // fs : lecture/liste sans effet, écriture/édition = effet fichier.
        assert_eq!(
            side_effect("fs", serde_json::json!({"op": "read", "path": "a"})),
            "none"
        );
        assert_eq!(
            side_effect("fs", serde_json::json!({"op": "list", "path": "a"})),
            "none"
        );
        assert_eq!(
            side_effect("fs", serde_json::json!({"op": "write", "path": "a"})),
            "fs"
        );
        assert_eq!(
            side_effect("fs", serde_json::json!({"op": "edit", "path": "a"})),
            "fs"
        );
        // shell : exécution de commande.
        assert_eq!(
            side_effect("shell", serde_json::json!({"command": "echo x"})),
            "shell"
        );
        // sql : readonly garantie (P0-D).
        assert_eq!(
            side_effect("sql", serde_json::json!({"sql": "SELECT 1"})),
            "none"
        );
        let _ = std::fs::remove_file(&path);
    }
}
