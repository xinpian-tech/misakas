# Misakas

A local conversation harness with a Rust server, a TypeScript browser client, and a Codex adapter. Create and revisit independent chats in the workspace sidebar. Each chat displays one conversation turn at a time.

## Run

From the repository root on Linux with Nix flakes enabled:

```sh
nix develop
codex login status
cargo run --locked
```

If Codex needs authentication, run `codex login` in that shell. The default URL is <http://127.0.0.1:8787>. Set `MISAKAS_LISTEN_ADDR` to another loopback address and port, for example `127.0.0.1:8788`. The flake supplies Rust, TypeScript, and Codex. Cargo compiles the frontend and embeds its assets in the server binary.

Use **New chat** to start a session. The bottom input grows with the draft. Click the send arrow or press Ctrl+Enter to open a new turn. Enter inserts a newline. Agent messages stack in separate upper cards, joined by a solid line to one another and to the smaller prompt card below. Click the prompt to edit it in place. **Send revision** branches from just before that turn, and Escape cancels editing.

Click a neighboring page’s visible edge, choose a fading dot beneath the cards, or swipe the turn to browse. The strip below the composer contains the model picker, agent status, context usage, and account limits when reported. The **Turns** panel lists every turn and its tool calls, with the local start time when available. Click a turn divider to open that turn. Expand a call to inspect its input and output. Only the turn’s cards and their solid connectors move on the recessed sliding track. The horizontal history line meets the prompt at its midpoint. Navigation follows the system reduced-motion preference. **Settings** in the left sidebar adjusts response text size.

The server keeps active turns running when the page closes. On restart it reads the session directory under `.misakas` and resumes each Codex thread when opened. The original single-chat thread remains accessible as session 1. Set `MISAKAS_STATE_DIR` to use a different session directory.

## PostgreSQL prompt journal

Set `MISAKAS_DATABASE_URL` to enable database-first submission. The Rust server creates `misakas_prompt_submissions` at startup and commits the source session, request ID, trimmed prompt, model, revision target, instance name, and receipt time before contacting the adapter. Each browser retry with the same request ID and payload reuses the row. A conflicting payload returns HTTP 409. A journal write failure returns HTTP 503 before dispatch.

The journal starts with new submissions. A row records receipt of input. Codex still owns conversation history, local request receipts track acknowledgements, and the existing handler delivers prompts. If the process stops between insertion and dispatch, retry the original request ID to continue. Clients omitting the optional request ID create a separate row for each POST.

The Nix shell includes PostgreSQL 16. For an existing local database, set the connection string and start the harness:

```sh
export MISAKAS_DATABASE_URL='host=/run/postgresql dbname=misakas'
export MISAKAS_INSTANCE_ID=workstation
cargo run --locked
```

Use a stable, distinct instance name for each state directory sharing a database. The default name is `local`. The client supports Unix sockets and non-TLS TCP. Leave the connection variable unset for file-backed operation.

To create a private development database from the repository root inside `nix develop`, run the following once:

```sh
export PGDATA="$PWD/.misakas/postgres"
export PGHOST="$PWD/.misakas/pgsocket"
mkdir -p -m 700 "$PGHOST"
initdb -D "$PGDATA" --auth-local=peer --auth-host=reject
pg_ctl -D "$PGDATA" -l "$PGDATA/server.log" -o "-k '$PGHOST' -c listen_addresses=''" start
createdb misakas
export MISAKAS_DATABASE_URL="host='$PGHOST' dbname=misakas"
cargo run --locked
```

Stop the database with `pg_ctl -D "$PGDATA" stop`. On subsequent runs, set the variables and start the existing cluster with the same `pg_ctl ... start` command.

## Adapter boundary

The HTTP layer accepts `POST /api/messages` with JSON `text` and optional `model` and `edit_turn` fields and serves conversation snapshots via `GET /api/events` (SSE). The submission response includes the destination session in the `x-session-id` header. Both endpoints accept a numeric `session` query parameter, defaulting to 1. GET and POST on `/api/sessions` list and create conversations. Snapshots include messages and tool activities keyed by turn, model choices, and adapter status. User prompts and streaming assistant replies render as Markdown. External links open in a new tab. External Markdown images appear as links and are fetched only when opened. Image responses and inline generated image data have a 16 MiB limit. The Codex transport accepts JSON frames up to 64 MiB. Completed Codex image generations appear inline in live and reopened turns. Errors and tool output display as plain text. Slow or reconnecting clients can catch up from the latest snapshot.

`src/chat.rs` defines the Rust `ChatAdapter` contract. An adapter consumes prompts, acknowledges submission, and publishes a conversation view. It owns its transport, local credentials integration, provider-specific identifiers and resume behavior. `src/main.rs` selects the adapter at startup. Future OpenCode or Claude Code integrations can launch their own CLI and use the same browser API.

`src/codex.rs` launches a local Codex app-server child over stdio, using the current workspace and existing Codex login. It opens a read-only Codex sandbox, handles one turn at a time, and renders user and assistant text. The browser includes a request ID with each submission. If its acknowledgement is lost, **Check submission** looks up that request and its destination. Revisions become visible in the sidebar after confirmation. Idle chats without subscribers are released after roughly five to six minutes and resume from their saved thread. A fatal provider disconnect appears in the page. Restart the daemon to reconnect. This milestone uses Codex persistence directly and binds to IPv4 loopback for single-user use.

## Verify

```sh
nix develop -c cargo test --locked
```

For a live check, send a distinctive word, ask for it in a follow-up, then reload the page. Restart the server from the same directory to verify thread recovery.
