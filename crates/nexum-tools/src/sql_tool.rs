//! Tool `sql` : requêtes de **lecture** sur la base de session (spec §8, §10.2).
//!
//! Le board, les messages, les locks et les membres sont interrogés en
//! `SELECT` / `WITH`. Les écritures des tables d'état passent par l'API
//! interne (jamais par ce tool) — toute autre instruction est refusée.
//! Le handler capture le `Store` de la session à la construction.

use std::sync::Arc;

use nexum_store::Store;
use serde_json::{Value, json};

use super::ToolCtx;
use super::registry::ToolHandler;
use super::registry::{SideEffect, Tool, ToolError, ToolKind, ToolResult};

/// Corps du tool `sql` : exécute la requête sur le store capturé.
struct SqlHandler {
    store: Arc<Store>,
}

impl ToolHandler for SqlHandler {
    fn run(
        &self,
        args: &Value,
        _ctx: &ToolCtx,
    ) -> super::registry::BoxFuture<'_, Result<ToolResult, ToolError>> {
        let sql = match args.get("sql").and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => s.to_owned(),
            _ => {
                return Box::pin(async {
                    Err(ToolError::InvalidArgs("argument 'sql' requis".to_owned()))
                });
            }
        };
        let store = Arc::clone(&self.store);
        Box::pin(async move {
            match store.query(&sql).await {
                Ok(rows) => Ok(ToolResult::text(rows.to_string())),
                Err(e) => Ok(ToolResult::error(format!("requête sql : {e}"))),
            }
        })
    }

    /// NX-FU-02 (post P0-D) : `SideEffect::None` est le contrat **réel** —
    /// `Store::query` n'exécute que des requêtes readonly garanties
    /// (`stmt.readonly()` vérifié côté store, lot P0-D) ; l'outil `sql` ne
    /// mute rien, les écritures d'état passent par l'API interne.
    fn side_effect(&self, _args: &Value) -> SideEffect {
        SideEffect::None
    }

    fn kind(&self, _args: &Value) -> ToolKind {
        ToolKind::Query
    }

    fn mutates(&self, _args: &Value) -> bool {
        false
    }

    fn title(&self, args: &Value) -> String {
        let sql = args.get("sql").and_then(Value::as_str).unwrap_or("");
        let first = sql.lines().next().unwrap_or("").trim();
        let short = first.chars().take(40).collect::<String>();
        format!("sql {short}")
    }
}

/// Outil `sql`.
pub struct SqlTool;

impl SqlTool {
    /// Outil prêt à l'enregistrement, lié au store de session.
    #[must_use]
    pub fn tool(store: Arc<Store>) -> Tool {
        let schema = json!({
            "type": "object",
            "properties": {
                "sql": {
                    "type": "string",
                    "description": "Requête de lecture (SELECT / WITH) sur la base de session. \
                                    Tables : sessions, turns, messages, tool_calls, members, \
                                    board_posts, file_locks, worktrees, memories, compactions."
                }
            },
            "required": ["sql"]
        });
        Tool::new(
            "sql",
            "Requête de lecture (SELECT / WITH) sur la base de session : board, messages, \
             membres, locks, worktrees, tours. Lecture seule — les écritures d'état \
             passent par l'API interne. Pensez à filtrer par `session_id`.",
            schema,
            Arc::new(SqlHandler { store }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn temp_store() -> (Arc<Store>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("nexum-sql-{}", uuid::Uuid::new_v4()));
        let store = Arc::new(Store::open(dir.join("t.db")).await.unwrap());
        (store, dir)
    }

    /// Le board est interrogeable via le tool `sql` (NX-052/054).
    #[tokio::test]
    async fn sql_tool_queries_board() {
        let (store, dir) = temp_store().await;
        let sid = "root";
        store.create_session(sid, "/tmp", "mock").await.unwrap();
        store
            .post_board(sid, "p1", "bob", "@alice", "brief", "fais A")
            .await
            .unwrap();
        store
            .post_board(sid, "p2", "bob", "@all", "msg", "info générale")
            .await
            .unwrap();

        let tool = SqlTool::tool(store);
        let ctx = ToolCtx::for_test(dir);
        let args = json!({
            "sql": format!("SELECT author, target, kind, body FROM board_posts \
                            WHERE session_id = '{sid}' ORDER BY id")
        });
        let res = tool.run(&args, &ctx).await.unwrap();
        assert!(!res.is_error, "erreur inattendue : {}", res.output);

        let v: Value = serde_json::from_str(&res.output).unwrap();
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert!(
            arr.iter()
                .any(|r| r.get("body").and_then(Value::as_str) == Some("fais A"))
        );
        assert!(
            arr.iter()
                .any(|r| r.get("target").and_then(Value::as_str) == Some("@all"))
        );
    }

    /// Le tool `sql` refuse toute écriture (lecture seule, spec §10.2).
    #[tokio::test]
    async fn sql_tool_rejects_writes() {
        let (store, dir) = temp_store().await;
        store.create_session("root", "/tmp", "mock").await.unwrap();

        let tool = SqlTool::tool(store);
        let ctx = ToolCtx::for_test(dir);
        let args = json!({ "sql": "DELETE FROM board_posts" });
        let res = tool.run(&args, &ctx).await.unwrap();
        assert!(res.is_error);
        assert!(res.output.contains("lecture"));
    }

    /// P0-D : un DML derrière un CTE (`WITH`) est refusé par le tool `sql`
    /// (lecture seule, spec §10.2) — le board reste inchangé.
    #[tokio::test]
    async fn sql_tool_rejects_cte_write() {
        let (store, dir) = temp_store().await;
        let sid = "root";
        store.create_session(sid, "/tmp", "mock").await.unwrap();
        store
            .post_board(sid, "p1", "bob", "@all", "msg", "seed")
            .await
            .unwrap();

        let v = store
            .query("SELECT COUNT(*) AS n FROM board_posts")
            .await
            .unwrap();
        let avant: i64 = v.as_array().unwrap()[0]
            .get("n")
            .and_then(|n| n.as_i64())
            .unwrap();
        assert_eq!(avant, 1);

        let tool = SqlTool::tool(Arc::clone(&store));
        let ctx = ToolCtx::for_test(dir);
        let args = json!({ "sql": "WITH d AS (SELECT 1) DELETE FROM board_posts" });
        let res = tool.run(&args, &ctx).await.unwrap();
        assert!(res.is_error, "erreur attendue : {}", res.output);
        assert!(res.output.contains("lecture"));

        let v = store
            .query("SELECT COUNT(*) AS n FROM board_posts")
            .await
            .unwrap();
        let apres: i64 = v.as_array().unwrap()[0]
            .get("n")
            .and_then(|n| n.as_i64())
            .unwrap();
        assert_eq!(apres, avant, "le DELETE derrière le CTE a exécuté");
    }
}
