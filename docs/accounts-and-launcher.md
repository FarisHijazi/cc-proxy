# Logins, launcher, shared proxy and model menu

## Launcher and endpoints

For keeping a claude.ai login and Remote Control while inference uses this
router, use `scripts/claude-account-router`. Its isolated storage, access-only
credential snapshots, upstream mitmproxy addon and validation are documented in
`docs/devlog/claude_20261018-account-inference-router.md` (deliberately a plain
path, not an `@` include). `src/server.rs` remains the routing owner.

Account endpoints now fall through to the existing Anthropic provider's opaque
relay; inference routes remain model-selected. The endpoint and transport contract,
ToolSearch and message-thread compatibility fixes, and session-owned launcher mode are recorded in
`docs/devlog/claude_20261018-account-endpoint-relay.md` (plain path, read on demand).

The launcher also accepts account aliases and a selectable main login. Main owns
Remote Control, the native Chrome UI, and artifacts. The artifacts MCP adapter receives only
main's login; other accounts remain available for inference fallback. Credential snapshots remain access-only.
Read `docs/devlog/claude_20261018-multi-account-tools.md` for boundaries, upstream
reuse and live validation (deliberately a plain path, not an include).
Local shortcuts and saved account maps are runtime configuration outside this
repository; their setup and smoke checks are recorded in that devlog.

## Chrome and usage

Browsers use only the built-in `claude-in-chrome` tools; there is no custom Chrome MCP (the `account-chrome`
adapter was removed on 2026-11-02, see `docs/devlog/claude_20261102-native-chrome-only.md`). Direct and `--via`
clients differ: direct snapshots use main's native roster, while `--via` clients default to all
configured accounts (`+chromes`) through `account_chrome_bridge.py`. Own-login Chrome connections on the
shared proxy pool only after upstream accepts the login for a configured account's UUID; inference,
Remote Control and artifact ownership are unchanged. Partial discovery failures stay in flow metadata
and cannot abort a roster containing healthy browsers.
`--chrome-account` explicitly routes the native Chrome bridge to a selected login independently of main. The protocol
boundary and live evidence are in `docs/devlog/claude_20261018-native-chrome-account.md`
(plain path, read on demand).

Native `/usage` follows `--main-account`, just like Claude inference; `+rc=` changes
only Remote Control endpoints. A GPT model does not move Claude subagents to a
different Claude account. Select a main account with remaining quota and a separate
RC owner rather than rewriting usage percentages. Live TUI and regression evidence is in
`docs/devlog/claude_20261024-usage-account-routing.md` (plain path).

## Login ownership and renewal

Saved accounts are claude-swap slots: cswap owns every refresh grant, and the launcher
spends an expired non-live slot's grant only through cswap's `consume_backup_grant`.
`AccountInject.renew` (one background thread, at most once a minute per account) renews a login in two cases.
The first is a 401 on a token `account_inject` injected (non-pool requests), which also drops the token from the cache.
The second is a token within `MARGIN_MS` of expiry or already expired, noticed in `token()`. A backup slot is renewed
through cswap's `consume_backup_grant`, and only when it still holds the rejected token. The live login is renewed
by `renew_live_login`, which runs headless `claude -p` with the proxy env stripped, so Claude Code refreshes it under
its own locks. Nothing else on the proxy host renews it. cswap's `_fetch_active_usage` defers an expired live login
whose lineage the stale slot backup cannot vouch for, and Claude Code refreshes only within 5 minutes of expiry, so
renewing 30 minutes early is impossible. Outages: `docs/devlog/claude_20261109-renew-rejected-login.md` and
`docs/devlog/claude_20261110-renew-expiring-live-login.md` (plain paths).
With `CCP_GRANTS_DSN` set (opt-in, for primary + standby proxies), PostgreSQL owns every Claude login instead
of cswap, setup-tokens included, and nothing on the request path imports claude-swap (its own refresh POST is
`account_grants.default_refresh`; the Chrome identity is the login's `accountUuid`, else `~/.claude.json` or cswap's `sequence.json`): a committed lease on generation G before any refresh POST, an encrypted local journal of G+1, and
adoption of the host's live login into the table (`adopt_live_login`, run off the event loop on reloads).
`CCP_AFFINITY_DSN` (separate opt-in) shares session-to-account affinity across proxies; see
`docs/postgres-affinity.md` (plain path). In every mode a login fetch runs on `FETCHER`, never on the event
loop: a still-valid token keeps serving while it refreshes, only a request with no valid token waits
`FETCH_WAIT_S`, and a login still being fetched (`StillFetching`) is skipped for that one pool, never marked
unusable. `CCP_GRANTS_CODEX_ACCOUNT` + `CCP_CODEX_AUTH_FILE` put the
Codex login in the same table (row `codex:<name>`): `account_inject` refreshes it and writes an access-only file,
and `--serve` starts the router with `CCP_CODEX_EXTERNAL_REFRESH=1`, which never refreshes. See
`docs/postgres-grants.md` (plain path).
Live computer-use and real two-account Chrome checks, the `computer-use` flag gate
(appears only from a config dir's second launch) and the fact that 2.1.302 keeps
computer-use approvals terminal-only are in
`docs/devlog/claude_20261018-personal-full-login-live-checks.md` (plain path).

## Setup tokens

cswap slots may hold `claude setup-token`s (no `expiresAt`, no refresh, inference scope only): `slot_token()` uses them
as-is for both the active login and backup slots (in grants mode they live in the table instead); they cannot answer usage/profile, so the dashboard reads their usage
from recorded reply headers. Active/backup parity and the overnight fallback diagnosis are recorded in
`docs/devlog/claude_20261029-overnight-fallback-forensics.md` (plain path).

## Shared user config

The main client profile links every `~/.claude` entry except `NEVER_SHARED` (`share_user_config`, the same
items cswap's share-all linked; no claude-swap import; profile history merges only while no session runs
in it, a duplicate transcript is set aside, and a sharing error is printed, never fatal) and mirrors `~/.claude.json` preferences, `mcpServers`
included (`update_account_metadata`; account caches stay per profile); hooks run.
See `docs/devlog/claude_20261019-launcher-shares-user-config.md` (plain path).

## Shared proxy: --serve and --via

`--serve` runs the proxy for other machines with logins injected from that box's cswap
(`scripts/account_inject.py`); `--via` clients hold placeholder logins only, built from the
proxy's profile endpoint. Chrome pools configured accounts; artifacts stay on main, while inference pooling happens on the server.
No proxy auth: bind `--serve` to a tailnet IP.
Live on ftower; see `docs/devlog/claude_20261019-shared-account-proxy-serve-via.md` and
`docs/devlog/claude_20261019-tailnet-only-proxy-and-chrome-for-both.md` (plain paths).
`--serve --via` chains proxies: `account_inject.cascades()` leaves aliases this hop
does not hold as placeholders, the router reaches Anthropic through `CCP_ANTHROPIC_PROXY`
(trusting `CCP_ANTHROPIC_PROXY_CA`), and the Chrome bridge gets `server_conn.via`. See
`docs/devlog/claude_20261026-cascading-proxies.md` (plain path).
A client's `"pin_main": true` adds `+pin`, so its sessions start on their own alias, ignoring `balance.prefer`.

## Model menu and agents

The launcher's `served_models()` adds the same non-Claude ids to the `/model` picker at launch (rows from `served_rows()`).
`scripts/model_order.py` orders the generated rows (hand-written rows stay first).
**The `/model` menu is per host**: `modelPicker.options` in that host's `~/.claude/settings.json`, which the proxy cannot
change; the launcher also snapshots it into `--settings` at launch, so start a new session to see changes. After adding or removing a backend or model, run
`scripts/claude-model-picker` (`--dry-run` first) on every client host: it reads `via`/`via_ca` from the accounts file
(the `--serve` host passes `--via http://<tailnet-ip>:<port> --via-ca <state>/ca/mitmproxy-ca-cert.pem`), replaces its own
rows (description `<provider> via cc-proxy`), keeps every other row and key, writes through the settings symlink with a
`.bak-model-picker-<time>` backup, and exits 1 leaving the file untouched when the proxy lists nothing. It also maintains marked
general-purpose user agents for handback-capable served models (Claude included) in `agents/` beside the resolved settings
file, preserving hand-written same-name files and pruning only its own stale agents. Cursor, cursor-cli and agy are excluded:
live subagents on those backends returned no SubagentHandback report. `agy-api` returns `tool_use` and is not
excluded, but it is unlisted by default because Cloud Code refuses Claude Code's own system prompt unless
`CCP_AGY_API_SYSTEM_AS_USER` is on (trap 18). The router's
Claude ids come from Anthropic's own `/v1/models`. A `/v1/models` call that
carries a login refreshes them at most every 10 minutes (`providers::anthropic::live_models`). `account_inject.py` lends
the first enabled account's login to a token-less one, such as a call from the dashboard or launcher. `ANTHROPIC_STYLE_ALIASES` is only the
fallback list and the alias-routing set. Do not grow it to list models.
The `local` backend is `GeminiProvider::local()`. It uses the same OpenAI chat translation and is configured by `CCP_LOCAL_*` or
`local.*` (README, "Local OpenAI-compatible models"). The proxy host's router binary must be built from this repo,
never from a scratch copy, or the next build silently drops a backend. The dashboard's Usage view (`/api/usage?hours=`) totals calls and tokens per machine, session and
answering account. See `docs/devlog/claude_20261102-usage-by-machine-and-session.md` (plain path).

## Remote Control

Self-hosted native Remote Control is an optional launcher route to HQ. `--serve` takes
`--remote-control-backend` too, so every `--via` client's native session reaches the hub; the
routed-session map persists in the proxy state dir. The launcher sets
`ANTHROPIC_CUSTOM_MODEL_OPTION` (default `sol[1m]`) because a proxied session counts as
first-party and Remote Control `set_model` otherwise rejects non-catalog ids. The launcher sets
`CLAUDE_CODE_MAX_CONTEXT_TOKENS=1000000` so bare custom model names also use 1M in new processes.
Folder trust
accepted in any account profile carries to every sibling profile. Record: HQ repo
`docs/devlog/claude_20261023-native-ui-and-rc-protocol.md`. The account
proxy owns endpoint selection and credential isolation; HQ owns its native protocol.
Read `docs/devlog/claude_20261018-hq-native-remote.md` on demand (plain path).

The placeholder bearer is `proxy-account-<alias>[+rc=<owner>][+private]`, parsed only by
`account_inject.parse`. `+rc=` puts Remote Control on another login so one claude.ai sees every
account; `+private` (`--private-remote-control` / `TCC_PRIVATE=1`) makes the route addon mark the
HQ registration `x-hq-private: 1` so HQ never mirrors it to claude.ai. It fails closed: the
launcher refuses it without `--via`, and `account_inject` never puts a token on a private
`/v1/code/sessions*` request, so with no route addon Anthropic refuses it. HQ's own mirror sends
`x-hq-mirror: 1`; the route addon strips it and lets the request reach Anthropic (else it loops
into HQ). A caller's `--settings` merges under the launcher's. Read
`docs/devlog/claude_20261023-rc-owner-private-mirror.md` on demand (plain path).

## Proxy API keys

API keys: `account_ui.py` issues `ccp-` keys (`api_keys` holds name, id, prefix and SHA-256, never the key).
`account_inject.api_key()` swaps a matching key for the accounts file's `main` placeholder, so it uses the normal
pool; an unknown `ccp-` key is refused locally. `--serve --api-port` adds mitmproxy's built-in reverse mode for
plain `ANTHROPIC_BASE_URL` clients. See `docs/devlog/claude_20261104-api-keys.md` (plain path).

## Packaging, tests and clients

`serve()` turns SIGTERM into its cleanup, so stopping the launcher stops the router and mitmdump.
Packaging: `pyproject.toml` ships `scripts/` inside the `cc-proxy` wheel; `python/cc_proxy/cli.py` downloads the
router from the release matching the package version, so bump `pyproject.toml` and `Cargo.toml` together.
`Dockerfile` and `compose.yaml` run `--serve`. See `docs/devlog/claude_20261027-cc-proxy-packaging.md` (plain path).
Run tests as CI does with an empty `HOME`: tests that read the machine's Codex login pass locally and fail in CI.
The cold-catalog fallback test runs in an isolated subprocess because its temporary Codex environment must not redirect catalog requests from concurrent integration tests.
The Nix-pinned compiler still needs atomic `fetch_update`; keep its deprecation allowance scoped to `next_monotonic_nonzero` so both Nix and current stable CI compile.
Clients: `scripts/claude-accounts` reads `via` (tried in order by `reach()`, wstunnel `tunnel` entries) and `via_ca`
from the accounts file; profiles are cached a day in `<state>/profiles.json`. Run Python tests with `uv run --no-project`.
