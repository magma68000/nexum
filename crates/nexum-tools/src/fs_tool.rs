//! Tool `fs` : read, write, edit, list — borné au root set (backlog NX-029).
//!
//! Règle d'accès : tout chemin est résolu lexicalement puis vérifié comme
//! contenu dans le root set ; un chemin hors root → `OutsideRoot`
//! (le gate de permissions décide ensuite `deny`/`ask`, NX-032).
//!
//! `edit` = remplacement exact et unique : zéro ou plusieurs occurrences
//! → échec explicite (jamais de remplacement approximatif).

use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use super::ToolCtx;
use super::registry::ToolHandler;
use super::registry::{SideEffect, Tool, ToolError, ToolKind, ToolResult};

const MAX_READ_LINES: usize = 2_000;
const MAX_LIST_ENTRIES: usize = 500;

/// Outil `fs`.
pub struct FsTool;

fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

/// Résout `rel` dans `base` sans toucher le disque, en refusant toute
/// évasion hors du root set. Publique : la délégation client (NX-016)
/// applique la même frontière avant toute requête `fs/*`.
pub fn resolve_in_roots(roots: &[PathBuf], cwd: &Path, rel: &str) -> Result<PathBuf, ToolError> {
    let path = Path::new(rel);
    let base = if path.is_absolute() {
        // Un chemin absolu doit être donné tel quel (et rester dans un root).
        path.to_path_buf()
    } else {
        cwd.join(path)
    };

    // Normalisation lexicale (.., .) sans canonicalize (fichier absent OK).
    let mut out = PathBuf::new();
    for comp in base.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return Err(ToolError::InvalidArgs(format!(
                        "chemin au-dessus de la racine : {rel}"
                    )));
                }
            }
            Component::Normal(c) => out.push(c),
        }
    }

    let inside = roots.iter().any(|root| out.starts_with(root.as_path()));
    if !inside {
        return Err(ToolError::OutsideRoot {
            path: out.display().to_string(),
        });
    }
    Ok(out)
}

impl ToolHandler for FsTool {
    fn run(
        &self,
        args: &Value,
        ctx: &ToolCtx,
    ) -> super::registry::BoxFuture<'_, Result<ToolResult, ToolError>> {
        let op = arg_str(args, "op").unwrap_or("").to_owned();
        let path = arg_str(args, "path").unwrap_or("").to_owned();
        let content = args
            .get("content")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let old = args.get("old").and_then(Value::as_str).map(str::to_owned);
        let new = args.get("new").and_then(Value::as_str).map(str::to_owned);
        let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(1);
        let limit = args.get("limit").and_then(Value::as_u64);
        let roots = ctx.roots.clone();
        let cwd = ctx.cwd.clone();
        let cancel = ctx.cancel.clone();

        Box::pin(async move {
            let target = resolve_in_roots(&roots, &cwd, &path)?;
            // Frontière d'annulation (NX-006) : vérifiée avant chaque outil.
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            match op.as_str() {
                "read" => op_read(&target, offset, limit),
                "list" => op_list(&target),
                "write" => {
                    let Some(content) = content else {
                        return Err(ToolError::InvalidArgs(
                            "write : champ `content` manquant".to_owned(),
                        ));
                    };
                    op_write(&target, &content)
                }
                "edit" => {
                    let (Some(old), Some(new)) = (old, new) else {
                        return Err(ToolError::InvalidArgs(
                            "edit : champs `old` et `new` requis".to_owned(),
                        ));
                    };
                    op_edit(&target, &old, &new)
                }
                _ => Err(ToolError::InvalidArgs(format!(
                    "op inconnue : {op} (read|write|edit|list)"
                ))),
            }
        })
    }

    fn side_effect(&self, args: &Value) -> SideEffect {
        match arg_str(args, "op") {
            Some("write") | Some("edit") => SideEffect::File,
            _ => SideEffect::None,
        }
    }

    fn kind(&self, args: &Value) -> ToolKind {
        match arg_str(args, "op") {
            Some("write") | Some("edit") => ToolKind::Edit,
            _ => ToolKind::Read,
        }
    }

    fn mutates(&self, args: &Value) -> bool {
        matches!(arg_str(args, "op"), Some("write") | Some("edit"))
    }

    fn title(&self, args: &Value) -> String {
        let op = arg_str(args, "op").unwrap_or("fs");
        let path = arg_str(args, "path").unwrap_or("");
        format!("{op} {path}")
    }
}

impl FsTool {
    /// Outil prêt à l'enregistrement (schéma + description).
    #[must_use]
    pub fn tool() -> Tool {
        let schema = json!({
            "type": "object",
            "properties": {
                "op": {
                    "type": "string",
                    "enum": ["read", "write", "edit", "list"],
                    "description": "Opération sur le système de fichiers."
                },
                "path": {
                    "type": "string",
                    "description": "Chemin relatif au workspace (ou absolu, borné au root set)."
                },
                "content": {
                    "type": "string",
                    "description": "Contenu complet à écrire (op `write`)."
                },
                "old": {
                    "type": "string",
                    "description": "Fragment exact à remplacer, occurrence unique (op `edit`)."
                },
                "new": {
                    "type": "string",
                    "description": "Remplacement de `old` (op `edit`)."
                },
                "offset": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Ligne de départ (op `read`, 1-indexée)."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Nombre de lignes (op `read`, défaut 2000)."
                }
            },
            "required": ["op", "path"]
        });
        Tool::new(
            "fs",
            "Système de fichiers du workspace : read (avec offset/limit), write (création/écrasement), \
             edit (remplacement exact unique), list (contenu d'un dossier). \
             Les chemins sont bornés au root set de la session.",
            schema,
            Arc::new(FsTool),
        )
    }
}

fn op_read(target: &Path, offset: u64, limit: Option<u64>) -> Result<ToolResult, ToolError> {
    let content = std::fs::read_to_string(target).map_err(|e| ToolError::Io(e.to_string()))?;
    let limit = limit
        .map(|l| l as usize)
        .unwrap_or(MAX_READ_LINES)
        .min(MAX_READ_LINES);
    let lines: Vec<&str> = content.lines().collect();
    let start = (offset as usize).saturating_sub(1).min(lines.len());
    let end = (start + limit).min(lines.len());
    let mut out = lines[start..end].join("\n");
    if end < lines.len() {
        out.push_str(&format!(
            "\n… [lignes {}/{} non affichées]",
            end + 1,
            lines.len()
        ));
    }
    Ok(ToolResult::text(out))
}

fn op_list(target: &Path) -> Result<ToolResult, ToolError> {
    let mut entries = std::fs::read_dir(target)
        .map_err(|e| ToolError::Io(e.to_string()))?
        .filter_map(|e| e.ok())
        .map(|e| {
            (
                e.file_name().to_string_lossy().to_string(),
                e.path().is_dir(),
            )
        })
        .collect::<Vec<_>>();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let shown = entries.len().min(MAX_LIST_ENTRIES);
    let mut out = String::new();
    for (name, is_dir) in entries.iter().take(shown) {
        out.push_str(name);
        if *is_dir {
            out.push('/');
        }
        out.push('\n');
    }
    if entries.len() > shown {
        out.push_str(&format!("… [{} entrées masquées]", entries.len() - shown));
    }
    if out.is_empty() {
        out.push_str("(dossier vide)\n");
    }
    Ok(ToolResult::text(out))
}

fn op_write(target: &Path, content: &str) -> Result<ToolResult, ToolError> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| ToolError::Io(e.to_string()))?;
    }
    std::fs::write(target, content).map_err(|e| ToolError::Io(e.to_string()))?;
    let size = content.len();
    let display = target.display().to_string();
    Ok(ToolResult::text(format!(
        "écrit {size} octet(s) vers {display}"
    )))
}

fn op_edit(target: &Path, old: &str, new: &str) -> Result<ToolResult, ToolError> {
    let content = std::fs::read_to_string(target).map_err(|e| ToolError::Io(e.to_string()))?;
    let count = content.matches(old).count();
    match count {
        0 => Err(ToolError::InvalidArgs(
            "edit : fragment `old` absent du fichier (contexte manquant)".to_owned(),
        )),
        1 => {
            std::fs::write(target, content.replacen(old, new, 1))
                .map_err(|e| ToolError::Io(e.to_string()))?;
            Ok(ToolResult::text(format!("modifié {}", target.display())))
        }
        n => Err(ToolError::InvalidArgs(format!(
            "edit : {n} occurrences de `old` — un fragment plus précis est requis"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolCall;
    use crate::registry::Registry;
    use serde_json::json;

    fn ctx(dir: &std::path::Path) -> ToolCtx {
        ToolCtx::for_test(dir.to_path_buf())
    }

    fn tool_call(name: &str, args: Value) -> crate::registry::ToolCall {
        ToolCall {
            id: "tc-test".to_owned(),
            name: name.to_owned(),
            arguments: args,
            kind: ToolKind::Read,
            mutates: false,
            title: String::new(),
        }
    }

    #[tokio::test]
    async fn read_write_roundtrip() {
        let dir = std::env::temp_dir().join(format!("nexum-fs-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let registry = Registry::new().register(FsTool::tool());
        let c = ctx(&dir);

        registry
            .dispatch(
                &tool_call(
                    "fs",
                    json!({"op": "write", "path": "a/b.txt", "content": "hello\nworld"}),
                ),
                &c,
            )
            .await
            .unwrap();
        let read = registry
            .dispatch(
                &tool_call("fs", json!({"op": "read", "path": "a/b.txt"})),
                &c,
            )
            .await
            .unwrap();
        assert_eq!(read.output, "hello\nworld");

        let list = registry
            .dispatch(&tool_call("fs", json!({"op": "list", "path": "a"})), &c)
            .await
            .unwrap();
        assert!(list.output.contains("b.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn write_outside_root_set_is_denied() {
        let dir = std::env::temp_dir().join(format!("nexum-fs-out-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let registry = Registry::new().register(FsTool::tool());
        let c = ctx(&dir);

        let err = registry
            .dispatch(
                &tool_call(
                    "fs",
                    json!({"op": "write", "path": "../escape.txt", "content": "x"}),
                ),
                &c,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::OutsideRoot { .. }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn edit_requires_unique_context() {
        let dir = std::env::temp_dir().join(format!("nexum-fs-edit-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let registry = Registry::new().register(FsTool::tool());
        let c = ctx(&dir);
        registry
            .dispatch(
                &tool_call(
                    "fs",
                    json!({"op": "write", "path": "f.txt", "content": "dup dup"}),
                ),
                &c,
            )
            .await
            .unwrap();

        let err = registry
            .dispatch(
                &tool_call(
                    "fs",
                    json!({"op": "edit", "path": "f.txt", "old": "dup", "new": "x"}),
                ),
                &c,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));

        let ok = registry
            .dispatch(
                &tool_call(
                    "fs",
                    json!({"op": "edit", "path": "f.txt", "old": "dup dup", "new": "unique"}),
                ),
                &c,
            )
            .await
            .unwrap();
        assert!(!ok.is_error);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unknown_tool_is_structured_error() {
        let dir = std::env::temp_dir().join(format!("nexum-fs-unk-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let registry = Registry::new().register(FsTool::tool());
        let c = ctx(&dir);
        let call = tool_call("inexistant", json!({}));
        let err = registry.dispatch(&call, &c).await.unwrap_err();
        assert!(matches!(err, ToolError::UnknownTool(ref n) if n == "inexistant"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
