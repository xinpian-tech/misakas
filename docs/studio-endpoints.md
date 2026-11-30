# Studio backend alignment

Baseline: Meka Studio `8f6381e` / Meka API 0.96.0. Two namespaces, not one: `/api` is the Studio host; `/meka/v1` is the agent service. This inventory covers the upstream contracts (including optional features), not a list of calls made on every launch. Unmarked operations are not implemented. Existing `/api/sessions`, `/api/messages`, `/api/events`, `/api/images` and `/api/generated-image` remain native Misakas contracts.

Order of work:

1. Startup: Studio reads `/api/auth/session`, reads/writes `/api/preferences`, then validates `/meka/v1/info`. Local identity is not authentication. Discovery currently reports the real adapter identity, so Studio refuses the unsupported protocol. Do not advertise a compatible version or session scopes until their operations work.
2. Sidebar/new chat: list/create sessions with Studio IDs, metadata, pagination, settings and profile discovery. Do not start Codex children just to list sessions.
3. Open/send/reload: session detail, paginated history, turn submission and reconciliation, plus session and server feeds. Misakas streams replacement snapshots; Studio consumes ordered events. Preserve request-ID deduplication. HTTP/1 clients also use the gateway feed multiplexer (`/api/feeds`). Test disconnect and reload before advertising write support.
4. Feature-specific settings, accounts, workspaces, and administration are separate contracts. A loopback Codex adapter should not imply support for them just to make the UI render.

The existing Host/Origin checks apply to all new routes. The stock Vite proxy is configured for upstream, not a verified Misakas development origin. Do not relax the loopback guard to make the proxy work.

## Studio gateway

| Path | Methods | Misakas support |
|---|---|---|
| `/api/account/devices` | GET | No authenticated devices (empty list) |
| `/api/account/devices/sign-out-others` | POST | — |
| `/api/account/devices/{id}` | DELETE, PATCH | — |
| `/api/account/log` | GET | No authentication history (empty list) |
| `/api/account/passkeys` | GET, POST | GET only: no registered passkeys |
| `/api/account/passkeys/challenge` | POST | — |
| `/api/account/passkeys/{id}` | DELETE, PATCH | — |
| `/api/account/password` | PUT | — |
| `/api/auth/confirm` | POST | — |
| `/api/auth/confirm/challenge` | POST | — |
| `/api/auth/passkey` | POST | — |
| `/api/auth/passkey/challenge` | POST | — |
| `/api/auth/password` | POST | — |
| `/api/auth/session` | GET | Local session view |
| `/api/auth/sign-out` | POST | — |
| `/api/desktop` | GET | — |
| `/api/desktop/enter` | GET | — |
| `/api/desktop/folders/{folder}/open` | POST | — |
| `/api/desktop/meka/restart` | POST | — |
| `/api/desktop/notifications/test` | POST | — |
| `/api/desktop/quit` | POST | — |
| `/api/desktop/settings` | PUT | — |
| `/api/desktop/window/full-screen` | POST | — |
| `/api/desktop/window/zoom` | POST | — |
| `/api/feeds` | GET | Multiplexer stream lifecycle only |
| `/api/feeds/{stream}/{key}` | PUT, DELETE | Subscribe/unsubscribe transport; no event sources yet |
| `/api/files/delete` | POST | — |
| `/api/files/folders` | POST | — |
| `/api/files/list` | GET | Read-only, workspace folders only |
| `/api/files/move` | POST | — |
| `/api/files/raw` | GET | — |
| `/api/files/roots` | GET | Single workspace |
| `/api/files/text` | GET, PUT | — |
| `/api/files/uploads` | POST | — |
| `/api/files/uploads/{id}` | GET, DELETE | — |
| `/api/files/uploads/{id}/finish` | POST | — |
| `/api/files/zip` | GET | — |
| `/api/files/zip/selection` | POST | — |
| `/api/git/commit` | GET, POST | — |
| `/api/git/diffstat` | GET | — |
| `/api/git/file` | GET | — |
| `/api/git/history` | GET | — |
| `/api/git/stage` | POST | — |
| `/api/git/status` | GET | Read-only status for workspace repository |
| `/api/git/unstage` | POST | — |
| `/api/preferences` | GET, PUT | Persistent local preferences |
| `/api/push` | GET | Disabled capability discovery |
| `/api/push/subscription` | PUT, DELETE | — |
| `/api/push/test` | POST | — |
| `/api/shell` | GET, PUT, DELETE | — |
| `/api/status` | GET | Local host diagnostics |
| `/api/terminals` | GET, POST | — |
| `/api/terminals/{id}` | DELETE | — |

## Agent API

| Path | Methods | Misakas support |
|---|---|---|
| `/meka/v1/accounts` | GET, POST | — |
| `/meka/v1/accounts/{name}` | GET, DELETE, PATCH | — |
| `/meka/v1/accounts/{name}/login` | POST | — |
| `/meka/v1/accounts/{name}/login/{login_id}` | GET, POST | — |
| `/meka/v1/config` | GET | — |
| `/meka/v1/config/reload` | POST | — |
| `/meka/v1/feed` | GET | — |
| `/meka/v1/health/live` | GET | Liveness only |
| `/meka/v1/health/ready` | GET | — |
| `/meka/v1/info` | GET | Partial: non-Meka identity, no scopes; upstream version gate stays closed |
| `/meka/v1/instructions` | GET, PUT | — |
| `/meka/v1/mcp` | GET, POST | — |
| `/meka/v1/mcp/{name}` | GET, DELETE, PATCH | — |
| `/meka/v1/mcp/{name}/login` | POST | — |
| `/meka/v1/mcp/{name}/login/{login_id}` | GET, POST | — |
| `/meka/v1/mcp/{name}/logout` | POST | — |
| `/meka/v1/mcp/{name}/reconnect` | POST | — |
| `/meka/v1/mcp/{name}/tools` | GET | — |
| `/meka/v1/memories` | GET | — |
| `/meka/v1/memories/{name}` | GET, PUT, DELETE | — |
| `/meka/v1/profiles` | GET, POST | GET only: local Codex profile |
| `/meka/v1/profiles/{name}` | GET, DELETE, PATCH | — |
| `/meka/v1/projects` | GET, POST | — |
| `/meka/v1/projects/{name}` | DELETE, PATCH | — |
| `/meka/v1/schedules` | GET, POST | — |
| `/meka/v1/schedules/{schedule_id}` | DELETE | — |
| `/meka/v1/sessions` | GET, POST | Native list/search, pagination, and read-only-sandbox session creation |
| `/meka/v1/sessions/import` | POST | — |
| `/meka/v1/sessions/{id}` | GET, DELETE, PATCH | GET only: session metadata |
| `/meka/v1/sessions/{id}/blobs/{hash}` | GET | — |
| `/meka/v1/sessions/{id}/cancel` | POST | — |
| `/meka/v1/sessions/{id}/compact` | POST | — |
| `/meka/v1/sessions/{id}/context` | GET | — |
| `/meka/v1/sessions/{id}/context/messages` | GET | — |
| `/meka/v1/sessions/{id}/export` | GET | — |
| `/meka/v1/sessions/{id}/feed` | GET | — |
| `/meka/v1/sessions/{id}/fork` | POST | — |
| `/meka/v1/sessions/{id}/history` | GET | Paginated persisted Codex messages and tool records; no live deltas |
| `/meka/v1/sessions/{id}/inbox` | GET, POST | — |
| `/meka/v1/sessions/{id}/inbox/{item_id}` | DELETE | — |
| `/meka/v1/sessions/{id}/responses/{request_id}` | POST | — |
| `/meka/v1/sessions/{id}/rewind` | POST | — |
| `/meka/v1/sessions/{id}/tools` | GET | — |
| `/meka/v1/sessions/{id}/turns` | GET, POST | — |
| `/meka/v1/sessions/{id}/turns/{turn_id}` | GET | — |
| `/meka/v1/skills` | GET | — |
| `/meka/v1/skills/{name}` | GET, PUT, DELETE | — |
| `/meka/v1/tasks` | GET | — |
| `/meka/v1/tasks/{task_id}` | DELETE | — |
