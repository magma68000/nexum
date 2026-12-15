//! `sql` tool: **read** queries on the session database (spec §8, §10.2).
//!
//! The board, messages, locks and members are queried with `SELECT` /
//! `WITH`. Writes to the state tables go through the internal API (never
//! through this tool) — any other statement is refused. The handler
//! captures the session's `Store` at construction.

use std::sync::Arc;

use nexum_store::Store;
use serde_json::{Value, json};

use super::ToolCtx;
use super::registry::ToolHandler;
use super::registry::{SideEffect, Tool, ToolError, ToolKind, ToolResult};

/// Body of the `sql` tool: executes the query on the captured store.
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
                    Err(ToolError::InvalidArgs("argument 'sql' required".to_owned()))
                });
            }
        };
        let store = Arc::clone(&self.store);
        Box::pin(async move {
            match store.query(&sql).await {
                Ok(rows) => Ok(ToolResult::text(rows.to_string())),
                Err(e) => Ok(ToolResult::error(format!("sql query: {e}"))),
            }
        })
    }

    /// NX-FU-02 (post P0-D): `SideEffect::None` is the **real** contract —
    /// `Store::query` only executes guaranteed readonly queries
    /// (`stmt.readonly()` verified on the store side, lot P0-D); the `sql`
    /// tool mutates nothing, state writes go through the internal API.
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

/// `sql` tool.
pub struct SqlTool;

impl SqlTool {
    /// Tool ready for registration, bound to the session store.
    #[must_use]
    pub fn tool(store: Arc<Store>) -> Tool {
        let schema = json!({
            "type": "object",
            "properties": {
                "sql": {
                    "type": "string",
                    "description": "Read query (SELECT / WITH) on the session database. \
                                    Tables: sessions, turns, messages, tool_calls, members, \
                                    board_posts, file_locks, worktrees, memories, compactions."
                }
            },
            "required": ["sql"]
        });
        Tool::new(
            "sql",
            "Read query (SELECT / WITH) on the session database: board, messages, \
             members, locks, worktrees, turns. Read-only — state writes \
             go through the internal API. Remember to filter by `session_id`.",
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

    /// The board is queryable via the `sql` tool (NX-052/054).
    #[tokio::test]
    async fn sql_tool_queries_board() {
        let (store, dir) = temp_store().await;
        let sid = "root";
        store.create_session(sid, "/tmp", "mock").await.unwrap();
        store
            .post_board(sid, "p1", "bob", "@alice", "brief", "do A")
            .await
            .unwrap();
        store
            .post_board(sid, "p2", "bob", "@all", "msg", "general info")
            .await
            .unwrap();

        let tool = SqlTool::tool(store);
        let ctx = ToolCtx::for_test(dir);
        let args = json!({
            "sql": format!("SELECT author, target, kind, body FROM board_posts \
                            WHERE session_id = '{sid}' ORDER BY id")
        });
        let res = tool.run(&args, &ctx).await.unwrap();
        assert!(!res.is_error, "unexpected error: {}", res.output);

        let v: Value = serde_json::from_str(&res.output).unwrap();
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert!(
            arr.iter()
                .any(|r| r.get("body").and_then(Value::as_str) == Some("do A"))
        );
        assert!(
            arr.iter()
                .any(|r| r.get("target").and_then(Value::as_str) == Some("@all"))
        );
    }

    /// The `sql` tool refuses any write (read-only, spec §10.2).
    #[tokio::test]
    async fn sql_tool_rejects_writes() {
        let (store, dir) = temp_store().await;
        store.create_session("root", "/tmp", "mock").await.unwrap();

        let tool = SqlTool::tool(store);
        let ctx = ToolCtx::for_test(dir);
        let args = json!({ "sql": "DELETE FROM board_posts" });
        let res = tool.run(&args, &ctx).await.unwrap();
        assert!(res.is_error);
        assert!(res.output.contains("read-only") || res.output.contains("SELECT"));
    }

    /// P0-D: a DML behind a CTE (`WITH`) is refused by the `sql` tool
    /// (read-only, spec §10.2) — the board remains unchanged.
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
        let before: i64 = v.as_array().unwrap()[0]
            .get("n")
            .and_then(|n| n.as_i64())
            .unwrap();
        assert_eq!(before, 1);

        let tool = SqlTool::tool(Arc::clone(&store));
        let ctx = ToolCtx::for_test(dir);
        let args = json!({ "sql": "WITH d AS (SELECT 1) DELETE FROM board_posts" });
        let res = tool.run(&args, &ctx).await.unwrap();
        assert!(res.is_error, "expected error: {}", res.output);
        assert!(res.output.contains("read-only") || res.output.contains("SELECT"));

        let v = store
            .query("SELECT COUNT(*) AS n FROM board_posts")
            .await
            .unwrap();
        let after: i64 = v.as_array().unwrap()[0]
            .get("n")
            .and_then(|n| n.as_i64())
            .unwrap();
        assert_eq!(after, before, "the DELETE behind the CTE executed");
    }
}
