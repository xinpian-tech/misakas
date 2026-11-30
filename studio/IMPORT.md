# Studio frontend import

On 2026-11-24 Misakas copied the contents of `web/` from [Meka Studio 0.46.0, commit `8f6381e`](https://github.com/k4yt3x/meka-studio/tree/8f6381e07306e80acff6efc377403bfc72a49b3e/web) into this directory without functional changes. Copyright (c) 2026 K4YT3X. Licensed under [AGPL-3.0-or-later](../LICENSE); see [third-party notices](THIRD-PARTY.md). Paths in those notices refer to the upstream repository.

This is the only Misakas frontend. The Rust server serves its static build from `studio/dist`. To develop it, use Node 24, run `npm ci` in `studio/`, then `npm run dev` (or `npm run build` for a static build). The dev server still proxies `/api` and `/meka` to a **Meka Studio gateway** (`MEKA_STUDIO_GATEWAY`, default `http://127.0.0.1:4180`), not to the Misakas Rust server. The checked-in API types are included; regenerating them requires the upstream backend and API schema. Upstream formatting scripts also reference files outside this directory.

The local gateway modules in `src/studio_*.rs` also reference and adapt the Rust gateway from this same upstream revision (`crates/meka-studio/src`, copyright 2026 K4YT3X, AGPL-3.0-or-later), modified for the Misakas single-workspace backend on 2026-11-24.
