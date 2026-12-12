# Rapport TCK — Nexum ACP (NX-018)

> Généré automatiquement par `cargo run -p xtask -- tck` — ne pas éditer à la main.
> Version : 1797075874 · ACP v1 (`agent-client-protocol` 5.8.0) · nexum 0.1.0

**Gate** : 22 pass / 0 fail / 1 écarts connus → **VERT**

| Scénario | Propriété | Statut | Détail |
|---|---|---|---|
| `init-last-supported-version` | initialize répond la version demandée si supportée (§7.1) | pass | - |
| `init-unknown-version-never-errors` | version non supportée → dernière version supportée, jamais une erreur (§7.1) | pass | - |
| `init-advertises-agent-capabilities` | agentCapabilities : loadSession + promptCapabilities.embeddedContext (§7.1) | pass | - |
| `session-new-returns-id` | session/new crée une session et renvoie son identifiant | pass | - |
| `prompt-unknown-session-32002` | session/prompt inconnue → -32002 avec data.sessionId (§7.5) | pass | - |
| `unknown-method-32601` | méthode inconnue → -32601 (§7.5) | pass | - |
| `full-turn-streams-tool-calls-and-usage` | un tour : tool_call → tool_call_update, chunks, usage, end_turn ; trace store (§7.1, NX-010) | pass | - |
| `cancel-mid-turn-is-clean` | session/cancel → stopReason cancelled, sans erreur, statuts finaux (§7.5) | pass | - |
| `cancelled-tool-failed-explicit-content` | tool annulé → failed à la volée + contenu explicite, avant la réponse (§7.5) | pass | - |
| `jsonrpc-cancel-pending-32800` | annulation JSON-RPC d'une demande en attente → -32800 (§7.5) | pass | - |
| `budget-exhausted-32901` | budget de tours épuisé → -32901 (§7.5) | pass | - |
| `permission-allow-once-runs-tool` | request_permission : options, vote allow_once → l'outil court (NX-015/NX-032) | pass | - |
| `permission-reject-fails-tool-explicit` | vote reject_once → tool failed + contenu explicite de refus (§7.5) | pass | - |
| `permission-timeout-denies-with-notice` | request_permission sans vote avant le délai → deny + notice (NX-015) | pass | - |
| `permission-cancelled-outcome-no-error` | vote cancelled → deny, sans erreur -32xxx (NX-015) | pass | - |
| `permission-double-vote-resolved-once` | double vote → le premier vote gagne, l'outil court une fois (NX-015) | pass | - |
| `client-fs-read-delegated` | capacité fs.readTextFile → fs/read_text_file au client (NX-016) | pass | - |
| `client-fs-write-delegated` | capacité fs.writeTextFile → fs/write_text_file au client, pas de disque local (NX-016) | pass | - |
| `client-terminal-delegated` | capacité terminal → terminal/create,wait_for_exit,output,release (NX-016) | pass | - |
| `local-backend-without-caps` | aucune capacité → backend local, aucune requête client (NX-016) | pass | - |
| `load-replays-seq-order` | session/load rejoue 20 messages dans l'ordre seq (NX-012) | pass | - |
| `custom-codes-outside-reserved-ranges` | codes custom -32901..-32904 hors des plages réservées (§7.5) | pass | - |
| `plan-updates` | chaque changement d'état d'un artifact plan/request émet une mise à jour plan (le producteur d'artifacts plan/request arrive avec NX-071, M5) | écart | NX-017 |

## Écarts connus (TCK expérimental)

- `plan-updates` : chaque changement d'état d'un artifact plan/request émet une mise à jour plan (le producteur d'artifacts plan/request arrive avec NX-071, M5) (NX-017)
