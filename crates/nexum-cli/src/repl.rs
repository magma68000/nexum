//! Interactive mode: REPL + `/context` + Ctrl-C cancellation (backlog NX-079).
//!
//! A single session for the life of the REPL; every line that is not a
//! command becomes a turn. `/context` prints the current budgets
//! (ceilings + spend). Ctrl-C (or EOF on stdin) cleanly cancels the
//! in-flight turn: the PTY is killed, the final statuses are written, and
//! the REPL continues (EOF: then quits).

use std::collections::VecDeque;
use std::io::Write;
use std::sync::Arc;

use nexum_core::{
    Budgets, DEFAULT_PCT, EngineEvent, FsTool, LEASE_HEARTBEAT_MS, LeaseAcquisition,
    OrphanRecovery, PermissionDecision, PermissionGate, Registry, SYSTEM_PROMPT, ShellTool,
    StopReason, Store, TurnConfig, TurnEngine, lease_heartbeat, lease_ttl_ms, now_ms,
    process_owner,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::Opts;

/// Forwards each Ctrl-C on a channel (the `ctrl_c` future is not
/// re-armable in place inside a `select!`).
fn watch_ctrl_c(tx: mpsc::UnboundedSender<()>) {
    tokio::spawn(async move {
        loop {
            let _ = tokio::signal::ctrl_c().await;
            if tx.send(()).is_err() {
                break;
            }
        }
    });
}

/// Prints a turn's events as they stream in on stdout.
fn print_pump(mut rx: mpsc::UnboundedReceiver<EngineEvent>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            match ev {
                EngineEvent::TextDelta(t) => {
                    print!("{t}");
                    let _ = std::io::stdout().flush();
                }
                EngineEvent::ToolCallStarted { name, title, .. } => {
                    println!("\n[outil] {name} : {title}");
                }
                EngineEvent::ToolCallFinished { status, .. } => {
                    println!("[outil] {}", status.as_str());
                }
                _ => {}
            }
        }
    })
}

/// REPL loop; returns `true` when we should quit.
async fn repl_loop(
    store: Store,
    engine: TurnEngine,
    session: &str,
    model: &str,
    cwd: &std::path::Path,
    budgets: Budgets,
    lease_owner: &str,
) -> bool {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut pending: VecDeque<String> = VecDeque::new();
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<()>();
    watch_ctrl_c(ctrl_tx);

    loop {
        let line: String = if let Some(l) = pending.pop_front() {
            l
        } else {
            tokio::select! {
                l = lines.next_line() => match l {
                    Ok(Some(s)) => s,
                    Ok(None) => return true,
                    Err(e) => {
                        eprintln!("stdin : {e}");
                        return true;
                    }
                },
                // Ctrl-C at the prompt: do nothing, ask again.
                _ = ctrl_rx.recv() => continue,
            }
        };
        let line = line.trim().to_owned();
        if line.is_empty() {
            continue;
        }
        match line.as_str() {
            "/exit" | "/quit" => return true,
            "/context" => match store.load_budget(session).await {
                Ok(Some(row)) => println!(
                    "[context] plafonds : {} tours, {} tokens, {} s ; dépensé : {} tours, {} tokens",
                    row.max_turns,
                    row.max_tokens,
                    row.max_duration_ms / 1000,
                    row.spent_turns,
                    row.spent_tokens,
                ),
                Ok(None) => println!("[context] aucun tour commencé (aucun budget)"),
                Err(e) => eprintln!("[context] erreur : {e}"),
            },
            other => {
                let (tx, rx) = mpsc::unbounded_channel();
                let pump = print_pump(rx);
                let cancel = CancellationToken::new();
                let cfg = TurnConfig {
                    session_id: session.to_owned(),
                    turn_id: format!("t-{}", uuid::Uuid::new_v4().simple()),
                    system_prompt: SYSTEM_PROMPT.to_owned(),
                    model: model.to_owned(),
                    cwd: cwd.to_path_buf(),
                    budgets,
                    user_message: Some(other.to_owned()),
                    compact_pct: DEFAULT_PCT,
                    completion: None,
                    lease_owner: Some(lease_owner.to_owned()),
                };
                let mut turn = Box::pin(engine.run_turn(&cfg, &cancel, tx));
                let mut exit_after = false;
                let result = loop {
                    tokio::select! {
                        r = &mut turn => break r,
                        // Ctrl-C during the turn: clean cancellation, we continue.
                        _ = ctrl_rx.recv() => {
                            cancel.cancel();
                            break turn.as_mut().await;
                        }
                        // A line arrives during the turn: it waits its
                        // turn (FIFO). EOF cancels the turn then quits.
                        l = lines.next_line() => match l {
                            Ok(Some(s)) => pending.push_back(s),
                            Ok(None) | Err(_) => {
                                exit_after = true;
                                cancel.cancel();
                                break turn.as_mut().await;
                            }
                        }
                    }
                };
                let _ = pump.await;
                match result {
                    Ok(reason) => {
                        if reason != StopReason::EndTurn {
                            println!("\n[arrêt : {}]", reason.as_str());
                        }
                    }
                    Err(e) => eprintln!("\n[erreur moteur : {e}]"),
                }
                if exit_after {
                    return true;
                }
            }
        }
    }
}

/// `repl` mode (NX-079): single session, streaming on stdout.
pub async fn run(opts: &Opts) -> std::process::ExitCode {
    let path = crate::store_path(opts);
    let Ok(store) = Store::open(&path).await else {
        eprintln!("ouverture de la base store impossible");
        return std::process::ExitCode::from(1);
    };
    // NX-FU-01: startup resume; the process holds the session under a
    // lease (heartbeat during the REPL, release on exit).
    let owner = process_owner();
    let report = match store.recover_orphans(&owner, now_ms()).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("reprise : {e}");
            OrphanRecovery::default()
        }
    };
    if report != OrphanRecovery::default() {
        eprintln!(
            "reprise : {} tour(s) fermé(s), {} tool call(s) marqué(s)",
            report.turns_closed, report.tool_calls_failed
        );
    }
    let (provider, model) = match crate::provider(opts) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("provider : {e}");
            return std::process::ExitCode::from(1);
        }
    };
    let session = format!("s-{}", uuid::Uuid::new_v4().simple());
    if let Err(e) = store
        .create_session(&session, opts.cwd.to_str().unwrap_or("."), &model)
        .await
    {
        eprintln!("création de session : {e}");
        return std::process::ExitCode::from(1);
    }
    let ttl = lease_ttl_ms();
    match store.acquire_lease(&session, &owner, ttl, now_ms()).await {
        Ok(LeaseAcquisition::Acquired) => {}
        Ok(LeaseAcquisition::HeldByOther) => {
            eprintln!("session détenue par un autre processus actif");
            return std::process::ExitCode::from(1);
        }
        Err(e) => {
            eprintln!("acquisition du lease : {e}");
            return std::process::ExitCode::from(1);
        }
    }
    let hb = {
        let hb_session = session.clone();
        let collect = Arc::new(move || vec![hb_session.clone()]);
        let interval = std::cmp::min(LEASE_HEARTBEAT_MS, ttl / 3);
        lease_heartbeat(
            store.clone(),
            owner.clone(),
            collect,
            interval,
            ttl,
            Arc::new(now_ms as fn() -> i64),
        )
        .await
    };
    let store_release = store.clone();
    let registry = Arc::new(
        Registry::new()
            .register(FsTool::tool())
            .register(ShellTool::tool()),
    );
    let ask = if opts.allow {
        Arc::new(crate::StaticAsk(PermissionDecision::AllowOnce))
    } else {
        Arc::new(crate::StaticAsk(PermissionDecision::Deny))
    };
    let engine = TurnEngine::new(
        provider,
        registry,
        Arc::new(PermissionGate::new(store.clone())),
        store.clone(),
        ask,
    );
    let _ = repl_loop(
        store,
        engine,
        &session,
        &model,
        &opts.cwd,
        Budgets::default(),
        &owner,
    )
    .await;
    // NX-FU-01: exit (whatever the reason) → stop the heartbeat +
    // release the lease.
    hb.abort();
    let _ = store_release.release_lease(&session, &owner).await;
    std::process::ExitCode::SUCCESS
}
