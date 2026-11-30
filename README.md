# Misakas

Misakas is a local Rust conversation server. **Studio (`studio/`) is its only browser UI.** The current harness is Codex app-server over stdio, not the Meka CLI. Studio assets are served, but its agent protocol is only partially implemented: the version gate stays closed and end-to-end Studio chat is not available yet. See the [endpoint inventory](docs/studio-endpoints.md).

## Run

From the repository root on Linux:

```sh
nix develop
(cd studio && npm ci && npm run build)
codex login status
cargo run --locked
```

Open <http://127.0.0.1:8787>. The server serves `studio/dist` at the same origin as its APIs. Rebuild it after frontend changes, or set `MISAKAS_STUDIO_DIST` to an existing build. `MISAKAS_LISTEN_ADDR` must be loopback. `MISAKAS_STATE_DIR` defaults to `.misakas`.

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

## Backend direction

Today `src/chat.rs` defines an in-process adapter, `src/codex.rs` launches Codex, and Studio history reads persisted Codex rollouts. The optional PostgreSQL journal above is **not** a conversation store or worker queue. See the [multi-harness proposal](docs/harness-design.md) before extending those APIs. The old backend submission and snapshot endpoints remain available during migration; they do not have a separate UI.

## Verify

```sh
nix develop -c cargo test --locked
# Inside nix develop after npm ci:
(cd studio && npm test)
```

## License

[AGPL-3.0-or-later](LICENSE). See [Studio provenance](studio/IMPORT.md) and [third-party notices](studio/THIRD-PARTY.md).
