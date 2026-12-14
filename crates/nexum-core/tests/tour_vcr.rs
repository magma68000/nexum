//! Tour complet sur provider réel rejoué (VCR) — backlog NX-021, jalon M1.
//!
//! Un serveur TCP local rejoue des flux SSE `chat/completions` enregistrés ;
//! le `TurnEngine` y opère comme avec un vrai provider : un tour
//! `fs read` → texte de fin, et un abort mid-stream qui libère la boucle.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use nexum_core::{
    Budgets, EngineEvent, FsTool, OpenAiProvider, PermissionAsk, PermissionDecision,
    PermissionGate, Registry, ShellTool, StopReason, Store, ToolCall, ToolStatus, TurnConfig,
    TurnEngine,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct AllowAllAsk;

impl PermissionAsk for AllowAllAsk {
    fn ask<'s>(
        &'s self,
        _call: &'s ToolCall,
        _scope: &'s str,
        _target: &'s str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PermissionDecision> + Send + 's>> {
        Box::pin(async move { PermissionDecision::AllowOnce })
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Lit la requête HTTP (en-têtes + corps `Content-Length`) avant de répondre.
async fn read_request(sock: &mut tokio::net::TcpStream) -> io::Result<()> {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        let n = sock.read(&mut tmp).await?;
        if n == 0 {
            return Err(io::Error::other("fin de connexion avant les en-têtes"));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
    let content_length = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body_have = buf.len() - header_end;
    while body_have < content_length {
        let n = sock.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        body_have += n;
    }
    Ok(())
}

fn response_head() -> &'static str {
    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n"
}

/// Répond `200` avec `data` (flux SSE) puis ferme (EOF) — une connexion par
/// requête, les cassettes se consomment dans l'ordre.
async fn serve_cassettes(cassettes: Vec<Vec<u8>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut next = 0usize;
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                break;
            };
            let data = cassettes.get(next).cloned().unwrap_or_default();
            next += 1;
            tokio::spawn(async move {
                let mut sock = sock;
                if read_request(&mut sock).await.is_err() {
                    return;
                }
                if sock.write_all(response_head().as_bytes()).await.is_err() {
                    return;
                }
                if sock.write_all(&data).await.is_err() {
                    return;
                }
                let _ = sock.flush().await;
            });
        }
    });
    format!("http://{}", addr)
}

/// Répond `200` avec `data` puis **garde la connexion ouverte** (flux qui
/// s'éternise) — cas de l'abort mid-stream.
async fn serve_then_hang(data: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                break;
            };
            let data = data.clone();
            tokio::spawn(async move {
                let mut sock = sock;
                if read_request(&mut sock).await.is_err() {
                    return;
                }
                if sock.write_all(response_head().as_bytes()).await.is_err() {
                    return;
                }
                if sock.write_all(&data).await.is_err() {
                    return;
                }
                let _ = sock.flush().await;
                // Flux en suspens : aucun EOF avant l'annulation.
                tokio::time::sleep(Duration::from_secs(60)).await;
            });
        }
    });
    format!("http://{}", addr)
}

fn cfg(tmp: &std::path::Path) -> TurnConfig {
    TurnConfig {
        session_id: "s1".into(),
        turn_id: "t1".into(),
        system_prompt: "tu es utile".into(),
        model: "gpt-vcr".into(),
        cwd: tmp.to_path_buf(),
        budgets: Budgets::default(),
        user_message: Some("lis a.txt".into()),
        compact_pct: 0.85,
        completion: None,
        lease_owner: None,
    }
}

async fn engine_for(tmp: &std::path::Path, base_url: &str) -> TurnEngine {
    let store_path = tmp.join(format!("vcr-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&store_path);
    let store = Store::open(&store_path).await.unwrap();
    store
        .create_session("s1", tmp.to_str().unwrap(), "gpt-vcr")
        .await
        .unwrap();
    let provider = Arc::new(OpenAiProvider::new(base_url, "test-key", "gpt-vcr"));
    let registry = Arc::new(
        Registry::new()
            .register(FsTool::tool())
            .register(ShellTool::tool()),
    );
    let gate = Arc::new(PermissionGate::new(store.clone()));
    TurnEngine::new(provider, registry, gate, store, Arc::new(AllowAllAsk))
}

/// NX-021 : un tour complet (fs read) sur stream enregistré, puis texte de
/// fin — `end_turn`, outil terminé `completed`, texte reconstitué.
#[tokio::test]
async fn vcr_tour_fs_read_end_turn() {
    let tmp = std::env::temp_dir().join(format!("nexum-vcr-tour-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp);
    std::fs::write(tmp.join("a.txt"), "contenu vcr").unwrap();

    let cassette_1: Vec<u8> = r#"data: {"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_vcr1","type":"function","function":{"name":"fs","arguments":""}}]}}]}

data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"op\":\"read\",\"path\":\"a.txt\"}"}}]}}]}

data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}

data: [DONE]

"#
    .as_bytes()
    .to_vec();
    let cassette_2: Vec<u8> = r#"data: {"choices":[{"index":0,"delta":{"role":"assistant","content":"C'est "}}]}

data: {"choices":[{"index":0,"delta":{"content":"lu."}}]}

data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"},"usage":{"prompt_tokens":5,"completion_tokens":3}}

data: [DONE]

"#
    .as_bytes()
    .to_vec();
    let base_url = serve_cassettes(vec![cassette_1, cassette_2]).await;

    let engine = engine_for(&tmp, &base_url).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let reason = tokio::time::timeout(
        Duration::from_secs(30),
        engine.run_turn(&cfg(&tmp), &cancel, tx),
    )
    .await
    .expect("le tour VCR doit se terminer")
    .expect("le tour VCR doit réussir");
    assert_eq!(reason, StopReason::EndTurn);

    let mut saw_tool_completed = false;
    let mut saw_text = String::new();
    while let Some(ev) = rx.recv().await {
        match ev {
            EngineEvent::TextDelta(t) => saw_text.push_str(&t),
            EngineEvent::ToolCallFinished { status, output, .. } => {
                assert_eq!(status, ToolStatus::Completed);
                assert!(output.contains("contenu vcr"), "sortie : {output}");
                saw_tool_completed = true;
            }
            _ => {}
        }
    }
    assert!(saw_tool_completed, "l'appel d'outil doit être terminé");
    assert_eq!(saw_text, "C'est lu.");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// NX-021 : un abort mid-stream libère la boucle sans fuite (borné dans le
/// temps), le tour se termine `cancelled`.
#[tokio::test]
async fn abort_mid_stream_releases_turn() {
    let tmp = std::env::temp_dir().join(format!("nexum-vcr-abort-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp);
    std::fs::write(tmp.join("a.txt"), "contenu").unwrap();

    let partial: Vec<u8> =
        r#"data: {"choices":[{"index":0,"delta":{"role":"assistant","content":"début "}}]}

data: {"choices":[{"index":0,"delta":{"content":"..."}}]}

"#
        .as_bytes()
        .to_vec();
    let base_url = serve_then_hang(partial).await;

    let engine = engine_for(&tmp, &base_url).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    // Le premier delta prouve que le flux est en cours ; on annule ensuite.
    let cancel_task = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                if matches!(ev, EngineEvent::TextDelta(_)) {
                    break;
                }
            }
            cancel.cancel();
        })
    };
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        engine.run_turn(&cfg(&tmp), &cancel, tx),
    )
    .await;
    assert!(result.is_ok(), "la boucle doit être libérée (pas de fuite)");
    let reason = result
        .expect("borné dans le temps")
        .expect("le tour annulé ne doit pas être une erreur");
    assert_eq!(reason, StopReason::Cancelled);
    let _ = cancel_task.await;
    let _ = std::fs::remove_dir_all(&tmp);
}
