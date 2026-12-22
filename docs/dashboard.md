# Dashboard and quota readers

## State, streaming and views

Dashboard: `scripts/account_ui.py` + `account_ui.html` (stdlib server, no build). It writes only `order`, `balance`,
`disabled`, `traffic_days`, `fallback`, `failover_at`, `max_budget_usd`, `session_models`, `api_keys`, and existing `api_key_accounts` members' `preferred` boolean in the accounts file (privately: it may hold a Console key); usage comes through the proxy with placeholders. The Accounts view's Console API key priority selector changes ordering only; it never edits keys or budgets or implies upstream credit is available. `disabled` accounts are
skipped by `AccountInject.pool()`/`start()`. See `docs/devlog/claude_20261027-dashboard.md` (plain path).
The browser reads `/api/state?progressive=1&stream=1` (server-sent events, one whole progressive state per
event): config and controls arrive first with every card as a placeholder; account usage, key spend, model
catalog and vendor quota settle independently through the existing dashboard cache with one in-flight refresh
per part (8 workers), and each settled part sends a new event, so a card fills the moment its part is ready.
The stream closes once nothing is pending, or after `STREAM_S`. Never put a monthly traffic scan back on the initial state response, nor on
`POST /api/config`: it returns the progressive state and the browser streams its `pending` parts (a blocking
state there made every save take 86-95 s). Alias reads seek each answering identity
(`answered_identities`), never an alias-prefix `LIKE` range, which cannot bound `started` (126 s on 51 GB).
Hidden views do not poll; identical in-flight GETs are coalesced. The recorder owns the partial
`flows_answered_account` index used by monthly spend and last-reply reads. Its existing writer retries
index maintenance only when idle, with no lock wait, a three-second work budget and five-minute backoff.
The dashboard has hash-routed sidebar views (Accounts, the default, Routing, Models, Usage, API keys, Sessions, Requests) and locally vendored Pico conditional CSS (no build step).
`src/fallback.rs::defaults()` owns the only default chains and equivalence groups, exposed through
`/v1/models` as `fallback_defaults`. The dashboard forwards that metadata without guessing when unavailable.
`fallback.tiers` is an ordered full replacement list of `{name, match, models}`; missing or empty uses
built-ins. Exact matches precede family substring matches. `account_ui.py` remains the only config writer
and validates bounds, duplicate keys, and full upstream `claude-*` destination IDs. Codex aliases remain
valid destinations and async fallback dispatch prepares their catalog before routing. Claude Code
expands native Claude aliases; `[1m]` sets a client budget. Neither is a raw Anthropic destination ID.
See `docs/devlog/claude_20261029-sidebar-equivalent-models.md` for tests and deployment status (plain path).
`GET /api/sessions` lists recent inference sessions from the traffic DB, not proof of running processes.
`session_models` maps session IDs to forced model IDs; dashboard updates patch only named sessions and `null`
clears one. `account_inject` strips client-supplied `x-claude-codex-session-model` and attaches the configured
model for inference/counts; `server.rs` strips it and rewrites only an actual model change before routing.
A changed-model thread delta must negotiate full-history resend. The client's `/model` state is unchanged.

## Quota readers and cards

Source-labeled non-Claude usage cards use `scripts/account_providers.py` (24-hour traffic window,
newest 2,000 replies for token totals). `scripts/account_cursor_quota.py` reads Cursor's own quota RPCs,
`scripts/account_codex_quota.py` reads ChatGPT's `wham/usage` (Codex CLI `/status`) and
`scripts/account_agy_quota.py` reads agy's `/usage` limits, each with its
CLI's access token, never refreshing or writing it. Vendor failures are sanitized and isolated;
other providers' unknown remaining quota must not become zero. `scripts/account_agy_quota.py` also shows the
account behind a session: the email beside the token (`id_token_email`) and the plan (`loadCodeAssist`
`currentTier`; `paidTier` is shown as "paid tier", only named: on a free account it reads like an offer and what it
means on a paid one is not known), on the card as "Antigravity account <email> · <plan>" (the plan even without an
email) and as the `cc_proxy_provider_plan{provider,plan}` and `cc_proxy_provider_signed_in{provider}` gauges (a
plan is a label only when it is one of the reader's `TIERS`; the email is never a label; `signed_in` is 1 only on
the reader's explicit confirmation, never because an email is stored). **Read once per session file**: when `agy`
and `agy-api` resolve to the same file, both use the full CLI snapshot. Otherwise the only visible card can lose
its Gemini windows to the CLI rate limit. A separate `agy-api` login (`CCP_AGY_API_TOKEN_FILE`, `agyApi.tokenFile`)
gets its own read. `_router_setting` follows the router (trimmed, blank falls through to config.json, no XDG on macOS).
The quota comes from the CLI's own `agy usage --json` (agy 1.5.22+), **and only for the CLI's own session file**:
`agy usage` reads and renews that one file and cannot be pointed at another, so a card for any other session never
runs it and goes straight to the RPCs with its own token (to run it there showed the CLI account's quota under the
other account's name, depending on which thread won the gate). The CLI is found in the router's order
(`CCP_AGY_BINARY`, `agy.binary`, PATH, `~/.local/bin/agy`): it is the only source that carries every bucket with
the window the CLI names, the weekly Gemini limit included. It runs from an empty private directory with a clean
environment (no proxy variables, no secrets of this process: the CLI reaches Google its own way), at most once per
5 minutes per process and one at a time; a reader with a lapsed token refused by the gate waits for the run in
flight, then reads the file again, so on a `--serve` host neither card ends in an error. Token, expiry and email are
always taken from ONE read of the file (also after a CLI run and after a wait), so a card never pairs one account's
email with another's plan. The CLI renews the token under its own lock; this reader never holds the refresh grant
(it keeps only the access token, expiry and email) and never writes the file. Where the CLI is absent, held back,
or the card is for another session, `retrieveUserQuotaSummary` answers with the token in the file; that reply has
no Gemini group on a free account (measured 2026-12-20) and its note says so. A token known to be lapsed is sent
nowhere (Google would only 401), so a lapsed token can never read as "signed out". The per-model reply
(`retrieveUserQuota`) makes no meters: which window its rows describe depends on the account (five hours on a free
one, about a week on a Starter one), so no label for it can be true. A bucket with a window and a reset time but no
fraction is SPENT (Google omits the fraction when it is 0) and is shown as 100% used; one with neither, or whose
window is not a known string, is left out. A label that appears twice keeps the MORE USED bucket, so a spent one is
never hidden by a full one that shares its name. Diagnostics are this reader's own fixed sentences: no vendor text
is forwarded, and a window's name is kept only as a plain short name. `signed_in` is False only when something
positively said so (the CLI's "not signed in", or a 401 from Google for a token that was NOT known to be lapsed).
CLIProxyAPI's Antigravity quotas (`FetchAICodeQuotaStatus`, `aicode.googleapis.com`) are not used: they 401 without
a token minted from the refresh grant, which would make this a second owner of the login.
`scripts/account_kimi_quota.py` reads
Moonshot monetary credit using the existing Kimi access credential and the router's safe endpoint metadata,
plus the Coding plan windows (`api.kimi.com/coding/v1/usages`) with the Kimi login. Credit is not token quota.
`scripts/account_keyed_quota.py` reads Z.ai (`api.z.ai/api/monitor/usage/quota/limit`) and MiniMax
(`api.minimax.io/v1/token_plan/remains`) plan windows with the router's vendor key. The `cursor` card reads the login
its backend uses (`account_cursor_quota.backend_token`); borrowed from cursor-agent, it shares that card's snapshot.
`scripts/account_grok_quota.py` reads the Grok Build CLI's plan (`grok usage`): grok 2.0.15 signs in with a Cursor
session (`$GROK_HOME/auth.json`, `cursor::session.key`) and reads the same DashboardService RPCs, so it reuses
`account_cursor_quota` and shows `totalPercentUsed` as "Monthly" (mitmproxy-measured 2026-12-11). That is the CLI's
login, not the proxy's own `grok` login (auth.x.ai), which has no measured usage endpoint.
Every meter shows what is left; a window without a limit shows remaining as unknown. gemini-web-api and local
expose no quota: their cards say why. `/v1/models` exposes `provider_catalog`; the dashboard consumes its identities.
`src/fallback.rs` owns Kimi equivalence policy in both directions. Provider ordering stays in fallback chains.
`scripts/account_remote_links.py` links each session to HQ (cchq) and its claude.ai mirror (`--hq`/`--hq-public-url`
on `account_ui.py`). Remote Control traffic never carries the Claude session id, and folder/time matching was
measured wrong live; the exact key is the reply `msg_…` id that a worker event relays and the inference response
recorded.
