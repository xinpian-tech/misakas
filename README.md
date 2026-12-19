# Misakas

Misakas is a Rust and SQLite agent federation server and harness framework implementing
[docs/server-spec.md](docs/server-spec.md) (v2.0) and [docs/worker-spec.md](docs/worker-spec.md) (v2.0).
Each site owns its SQLite database ([sql/002_federation_harness.sql](sql/002_federation_harness.sql),
[sql/003_studio_backend.sql](sql/003_studio_backend.sql)) and Apache OpenDAL content-addressed blob store
(`fs`, `s3`, or `memory`). Peers exchange ML-DSA-44-signed Envelope v2 messages over SPIFFE X.509-SVID mTLS,
humans enforce stop control via Mail Gate holds, and pooled worker processes (`1 worker process : 1 harness`)
claim turns over [the federation HTTP API](src/federation/http.rs) with `bubblewrap` isolation.

**Studio (`studio/`)** is the React/TypeScript web UI. When `studio/dist/index.html` (or `MISAKAS_STUDIO_DIST` /
`site.studio_dist`) is present, `misakas` serves it on the local listener alongside `/fed/v1/*`.

## Specifications

- [docs/server-spec.md](docs/server-spec.md) — Site Server Specification v2.0 (identities, deployment modes,
  cryptography, federation peering, Envelope v2, worker fencing, blob storage, Studio contracts, HTTP API).
- [docs/worker-spec.md](docs/worker-spec.md) — Worker Specification v2.0 (HTTP wire protocol, turn execution,
  lease fencing, permission tiers, `bubblewrap` sandbox, warm session pooling, adapter contract).

## Binaries and workers

Rust binaries ([Cargo.toml](Cargo.toml)):

- [`misakas`](src/main.rs) — site server (`serve`, default), config wizard (`configure`), SPIFFE peer
  pairing (`peer`), and same-site resource sharing (`share`). Splits the local loopback
  HTTP listener (default `127.0.0.1:8787`) from the optional peer SPIFFE mTLS listener, serves Studio static
  assets, runs outbox/recovery loops, and optionally supervises local workers.
- [`misaka-directory`](src/bin/misaka-directory.rs) — shared federation directory server (`SharedDirectoryService`).
- [`misaka-bao-mcp`](src/bin/misaka-bao-mcp.rs) — standalone SPIFFE + OpenBao Streamable HTTP MCP daemon
  (`bao_list`, `bao_exec`).
- [`misaka-bao-gate`](src/bin/misaka-bao-gate.rs) — standalone OpenBao `control_group` ↔ human IM approval bridge.

Python stdlib worker adapters (`workers/`, packaged separately as `packages.<system>.misakas-workers` by [pkgs/workers/package.nix](pkgs/workers/package.nix), sharing
[`workers/misaka_worker.py`](workers/misaka_worker.py)):

- [`misaka-worker-codex`](workers/misaka-worker-codex) — drives `codex app-server --listen stdio://`.
- [`misaka-worker-meka`](workers/misaka-worker-meka) — drives an external Meka HTTP server (`/v1/sessions`).
- [`misaka-worker-agy`](workers/misaka-worker-agy) — drives Antigravity CLI (`agy`).
- [`misaka-worker-claude`](workers/misaka-worker-claude) — runs interactive Claude Code with a private PTY and bundled Mod. See [setup and testing](workers/claude-mod/README.md).

## Configuration

Misakas enforces one unified authentication model across all deployments (no separate `local` vs.
`federation` mode):

- **Proxy Unix socket (`site.http.proxy_socket` / `MISAKAS_PROXY_SOCKET`, default `<state_dir>/proxy/http.sock`):**
  Exclusively serves Studio and human API routes, trusting `x-auth-issuer` and `x-auth-subject` injected
  by the same-host reverse auth proxy.
- **Worker/agent TCP listener (`site.http.listen_addr`, default `127.0.0.1:8787`):**
  Exclusively serves `/fed/v1/health`, `/fed/v1/site`, `/fed/v1/worker/*` (requiring non-empty
  `MISAKAS_WORKER_TOKEN`), and the 3 read-only per-turn `agent_token` routes (`/discover`,
  `GET /threads/{id}`, `GET /blobs/{sha256}`). It never accepts `x-auth-*` headers.
- **Peer SPIFFE mTLS listener (`site.http.peer_listen_addr`):** Optional, enabled independently when
  `spiffe.socket` or `spiffe.tls` is configured for cross-site peering.

For production WebAuthn (iPhone Face ID / YubiKey) with Kanidm + `oauth2-proxy` + Caddy on NixOS, see
[docs/auth-kanidm.md](docs/auth-kanidm.md). For local development without TLS, run `just dev` (or
`scripts/dev-auth-proxy.py`).

Rust binaries load TOML or JSON config once at startup from `--config`, `MISAKAS_CONFIG_FILE`, or
`${XDG_CONFIG_HOME:-~/.config}/misakas/config.{toml,json}`; Python workers read JSON from `MISAKAS_CONFIG_FILE`
(under `worker` and `sandbox`). Environment variables override file fields, and omitted fields use defaults:

```json
{
  "site": {
    "id": "workstation",
    "http": {
      "listen_addr": "127.0.0.1:8787",
      "proxy_socket": ".misakas/proxy/http.sock"
    },
    "state_dir": ".misakas"
  },
  "worker": {
    "server_url": "http://127.0.0.1:8787",
    "mcp": { "servers": [{ "name": "tools", "url": "http://127.0.0.1:8792/mcp" }] }
  },
  "logging": { "filter": "info,misakas::federation=debug" }
}
```

Top-level config sections are `site`, `federation`, `directory`, `worker`, `openbao`, `sandbox`, `spiffe`,
`logging`, and `agents` (see [src/config/schema.rs](src/config/schema.rs)). By default, SQLite lives at
`<state_dir>/site.db` (`site.database_url` / `MISAKAS_DATABASE_URL`), blobs at `<state_dir>/blobs`
(`site.storage`), and workspaces at `<state_dir>/workspaces` (`site.workers.workspaces_dir` /
`MISAKAS_WORKSPACES_DIR`). The HTTP body limit defaults to 16 MiB (`MISAKAS_MAX_BODY_BYTES`), and logs go to
stderr (`RUST_LOG` overrides `logging.filter`, default `info`). Inject secrets via environment variables or
systemd credentials rather than world-readable config files.

## Run locally

Inside `nix develop` (provides Rust, SQLite, Node 24, Python 3, `codex`, and `bubblewrap`):

```sh
# Optional static Studio build (or set MISAKAS_STUDIO_DIST)
(cd studio && npm ci && npm run build)

# Generate a config file or start the site server + dev auth proxy
cargo run --locked --bin misakas -- configure --site-id workstation
MISAKAS_WORKER_TOKEN="$(openssl rand -hex 32)" cargo run --locked --bin misakas -- serve --site-id workstation
python3 scripts/dev-auth-proxy.py
```

Pass `--no-workers` to `serve` when running external workers or a standalone directory separately:

```sh
cargo run --locked --bin misaka-directory
PYTHONPATH=workers MISAKAS_HARNESS_NAME=codex workers/misaka-worker-codex
```

## NixOS

The flake exports `overlays.default`, `nixosModules.misakas` (`nixosModules.default`), `nixosModules.stack`, and `nixosModules.bao`:

```nix
# In your NixOS flake configuration (inputs.misakas.url = "github:xinpian-tech/misakas"):
nixpkgs.overlays = [ inputs.misakas.overlays.default ];
imports = [
  inputs.misakas.nixosModules.default
  inputs.misakas.nixosModules.bao # optional: standalone OpenBao MCP & IM approval gate
];

services.misaka-directory.enable = true;

services.misakas = {
  enable = true;
  siteId = "workstation";
  directoryUrl = "http://127.0.0.1:8700";
  workerTokenFile = "/run/secrets/misakas-worker-token"; # or environmentFile / spiffe.enable

  # Dedicated Codex accounts (each gets its own harnessName and isolated CODEX_HOME):
  codexWorkers.work = { };
};
```

See [nix/modules/misakas.nix](nix/modules/misakas.nix), [nix/modules/stack.nix](nix/modules/stack.nix), and [nix/modules/bao.nix](nix/modules/bao.nix) for `agyWorkers`, `mekaWorker`,
external `mcpServers`, `spiffe`, `studioDist`, and `autoCompact.{maxTurns,maxChars}`.

## Verify

```sh
nix develop -c cargo test --locked
python3 -m unittest discover -s workers -v
# Inside nix develop after `(cd studio && npm ci)`:
(cd studio && npm test)

# NixOS VM tests:
nix build --no-link -L .#checks.x86_64-linux.local-deployment
nix build --no-link -L .#checks.x86_64-linux.federation-demo
nix build --no-link -L .#checks.x86_64-linux.spiffe-openbao
nix run .#federation-demo-interactive
```

## License

[AGPL-3.0-or-later](LICENSE). `studio/` is licensed under `Apache-2.0` (see [studio/package.json](studio/package.json)).
