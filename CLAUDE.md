# cc-proxy

Local Rust proxy that speaks the Anthropic Messages API and routes each request to a backend by model name.
Repo `FarisHijazi/cc-proxy`; checkouts keep the directory name `claude-code-with-codex` because launchers use that
path. ftower runs `~/src/cc-proxy`, detached at the deployed `main` commit (unit `claude-account-proxy`).

This file is loaded every session: keep it to rules and the index. Details go in the topic doc.

## Rules

- **No paid API keys.** Backends use existing logins. The authorized exceptions are listed in `docs/backends.md`.
- **Never spawn a vendor CLI per request**; call the vendor's API with the CLI's stored login. Only `agy` is exempt.
  Never route, list or chain a Cursor model to `cursor-cli`.
- **agy (`agy-api:`) is switched off** (`agyApi.enabled`, default false): Google restricted the account on 2026-12-25 for using its
  login here. Never switch it on or move it to another account without the owner. Gemini never goes to `cursor:gemini-*` (429).
- **Nothing in a mitmproxy hook may touch the disk, a subprocess or the network**: one event loop serves everyone.
- The Anthropic passthrough stays byte-exact. Never turn private reasoning into visible text; reject unsupported
  content explicitly.
- Never retry after output has started, retry an uncertain write, or send a thread delta to another account.
- Never relay the account pool header upstream or put a credential in the repo, a log or a client.
- Unknown quota, spend or tokens is unknown, never zero.
- One owner per session: T3 Code owns the threads it starts or imports (trial, owner's decision 2026-12-24), HQ owns the
  rest, never both. Never spawn or resume a replacement Claude process, and never create a second T3 deployment.
- Do not rename the remaining `claude-code-proxy` strings: they are compatibility contracts.

## One owner per job: extend it, do not clone it

| Job | Owner |
|---|---|
| Routes / model to backend / fallback chains and tiers | `src/server.rs` / `src/registry.rs` / `src/fallback.rs` |
| Shared translation helpers | `src/providers/translate_shared.rs` |
| Codex model ids | `src/providers/codex/translate/model_allowlist.rs` |
| Logins, account pool, ceilings | `scripts/account_inject.py` |
| Login refresh | claude-swap, or PostgreSQL when `CCP_GRANTS_DSN` is set |
| Traffic DB writes | the writer thread in `scripts/account_traffic.py` |
| Accounts-file writes from the UI | `scripts/account_ui.py` |
| Prices / speeds | `scripts/anthropic_prices.json` / `account_insights.speeds()` |
| Order of model lists (menu and dashboard) | `scripts/model_order.py` |
| agy-api system-prompt sanitization (Google blocks competitor names) | `scripts/account_cpa.py` `forward()` |
| agy-api cursor-router sandboxed HOME symlinks (**never remove**) | `~/.local/share/cc-cursor-router/home/SYMLINKS.md` |

## Read before changing (deliberately plain paths, not `@` includes)

| Topic | Doc |
|---|---|
| Any backend, translation, numbered traps, Codex transport, glue router | `docs/backends.md` |
| Account pool, fallback, failover ceilings, budgets, Console keys | `docs/fallback-and-budgets.md` |
| Launcher, logins, `--serve`/`--via`, Chrome, Remote Control, `/model` menu, packaging | `docs/accounts-and-launcher.md` |
| Dashboard and vendor quota readers | `docs/dashboard.md` |
| Traffic database, `/metrics` | `docs/traffic-and-metrics.md` |
| T3 fleet, HQ MCP relay, session SDK and Mod | `docs/t3-and-session-mod.md` |
| PostgreSQL logins / session affinity | `docs/postgres-grants.md` / `docs/postgres-affinity.md` |
| T3 sign-in | `docs/self-hosted-t3-auth.md` |
| Fork, launcher and release practices | `AGENTS.md` |
| Incidents and measurements | `docs/devlog/` |

## Build and test

- Rust: `cargo build && cargo test -- --test-threads=1` (some tests change process-wide env vars), then
  `cargo fmt --check && cargo clippy --all-targets`. Go: `cd glue && go vet ./... && go test ./...`.
- Python: `uv run --no-project --with pytest --with mitmproxy pytest tests/<name>_test.py`. Dashboard:
  `node tests/account_ui_<name>_test.mjs`. CI runs with an empty `HOME`.
- `:18765` may be a live server: check first, and use another `PORT` instead of stopping it.
- Exercise a changed backend end to end against the real service; unit tests missed most of the traps.
- After adding or removing a model, run `scripts/claude-model-picker` (`--dry-run` first) on every client host.
- `reqwest` is built without gzip/brotli (bodies are never auto-decompressed) and with rustls. Match nearby code.
