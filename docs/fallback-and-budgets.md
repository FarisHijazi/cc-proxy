# Account pool, fallback, ceilings and budgets

## Model access

Model access differs across Claude accounts: `fallback.on.model_unavailable` defaults to true and
tries the same requested model on the next account after a 404. A model rejection never disables
that account or creates a cooldown; quota/auth errors take precedence over model-not-found errors.
`cursor-cli` is not registered: nothing lists it, and `/v1/models` lists every `AvailableModels` variant as
`cursor:<legacySlug>`. A saved `cursor-cli[-ask|-plan|-agent][:<id>]` pick routes to the `cursor` backend. Ask/plan return 400 because read-only tool enforcement cannot be preserved;
`-agent` needs `CCP_CURSOR_CLI_ALLOW_WRITE`, and bare/auto resolves to `default` without a warm catalogue. The legacy `cursor-agent`
id remains a Cursor API alias. History: `docs/devlog/claude_20261028-model-access-and-cursor-cli.md` (plain path).

## Quota fallback, ceilings and balance

Quota fallback: `account_inject` (the credential owner) attaches every usable login,
session alias first, as `x-claude-codex-account-pool` on `POST /v1/messages` and `/v1/messages/count_tokens`;
`src/fallback.rs` (the routing owner) strips it and walks the tier chain on 429,
plus Claude-account 401 with a bounded credential quarantine, and past a 400, 402 or 404 while a later target
remains: that is a refusal about the target (an account without access to the model such as a 400 "out of usage
credits", a backend that cannot run one of the request's hosted tools, an id a cold catalogue does not know yet),
logged as "fallback target cannot serve the request" and returned only when nothing else answered (2026-12-12).
An empty Claude pool
still reaches other vendors. The explicit primary-account marker prevents a filtered
pool from handing thread ownership to a backup; cooldowns belong to each Registry.
Rejected-account cooldowns are capped at 5 minutes (not the hours-away unified reset) so one request re-probes, and every cooldown is logged as "cooling down" in serve.log. A chain target that resolves to no backend (a misspelled model id) is skipped with a warn "fallback target not routable".
Completed fallback routes are keyed only by conversation identity (session plus optional agent),
not by the temporarily usable pool or its primary alias. A remembered account is tried only
if it remains in the current authorized pool and policy chain. A remembered target serving a
different model than requested (Kimi's Claude tier fallback, say) never jumps ahead of the requested
model: it only leads the fallbacks, so a recovered Kimi answers the next turn. Changing the requested model
clears the route; count, title, compaction and auto-review requests do not change it.
Claude model: accounts, then Codex. Codex model: Codex, then Claude accounts.
Cursor is never a default target; it requires an explicitly configured chain. The accounts file's
`fallback` section overrides these defaults (`chains` per family `claude`/`codex`/provider name,
or per model: an exact id or a `prefix*` glob, normalized like tiers, beats the family key; the owner's live
`"claude-fable*"`/`"fable": ["accounts"]` keeps Fable on the same Fable model across accounts and the Console key,
never another model, so an all-accounts 429 reaches the client;
`chains["*"]` = the global order the dashboard's flat Accounts list writes, inherited by every family
without its own chain, with the request's own provider (Claude: its first run of accounts) moved or
added to the front; a provider-name target is that tier's cell on the provider, skipped when the tier
has none. Built-in tier providers retain this meaning; other names that are also routable model ids
(such as `cursor-cli`) are used literally when no tier cell exists;
`accounts:N` = the next N pool accounts, so another backend can sit between
accounts; `accounts` = the rest; `on` = `rate_limit`/`auth`/`server_error`; `threshold` %;
`on_refusal` = ordered models (at most 8, absent = off) that rerun a request a Claude account or Console key
refused (200, `stop_reason: refusal`) before any content: `fallback::hold_for_refusal` holds only
`message_start`/`ping` (or the whole JSON reply) and replays the held bytes unchanged otherwise; no cooldown,
no route, the original refusal if all fail; the prompt is never modified).
`account_inject` attaches it as `x-claude-codex-fallback` beside the pool (stripped the same way) and alone
applies `threshold`, putting accounts whose last reply reported 5h/7d utilization at or over it last in
the pool (primary marker unchanged). See `docs/devlog/claude_20261027-failover-config-ui.md`.
Per subscription account, `failover_at` (`{alias: 1-100}`, the dashboard's "Fail over at" slider; absent = no ceiling)
is a routing ceiling on the provider-reported 7d utilization, the longest window (the 5h window never drops an
account: it only refuses for a few hours, and the router falls over on that refusal). `AccountInject.standing()`
drops an account this proxy process has seen at or over it from that process's pools and from `_start` (pinned,
preferred and sticky sessions included) until the 7d reset passes; a starting account over it hands `primary` to the first account
left. Readings are per proxy process (lost on restart, not shared between affinity workers) and merge per window;
a reply without a reset header is assumed to last the full window. Reply headers carry only 5h/7d (measured);
model-specific weekly windows are dashboard-only. "Unknown" (no reading, or a below-ceiling reading older than
`USAGE_FRESH_S` with no 7d reset since) demotes only accounts other than the session's own, never reads as 0%.
It is not an exact budget: the crossing reply and in-flight requests overshoot.
Per alias, subscription or Console key alike, `max_budget_usd` (`{alias: USD > 0}`, the dashboard's "Max budget";
absent = infinite) is a refill: it caps what THIS proxy spent through it since `budget_refilled_at[alias]`
(`spend_since`, API list prices, so a subscription's figure is a USD equivalent), and the dashboard counts the
amount left down. The dashboard writer stamps that time whenever an alias's amount changes (re-saving the same
amount keeps it) and fills a missing one (a budget saved before refills) with the 1st of the month, 00:00 UTC.
`AccountInject.standing()` combines it with `failover_at`: at/over either is "over" (dropped from pools and `_start`,
pinned and preferred too; a reading at/over the budget stays "over" until the next refill, since spend only grows;
a reading taken for an earlier refill time counts for nothing); otherwise spend unknown or stale is "unknown", which demotes a subscription
like an unknown ceiling and leaves a key out entirely (`key_member`). A pool member with a known budget carries
`budget_usd` left, so the router skips any request that might not fit (below). Each spend read is a month-long query
(about 2 minutes per alias on ftower's 25 GB DB while `flows_answered_account` is missing), so the dashboard reads
spend only for keys and budgeted accounts.
Never relay the pool header upstream, never retry after
output, and never send a thread delta to another account (refuse so Claude Code
resends history). Attempts with a fallback after them run inside
`retry::fail_fast`, including its explicit capture into the spawned HTTP SSE reader,
or Codex's own 429 backoff stalls the chain for minutes. No `cswap switch` is needed;
cswap remains the credential owner rather than the request selector. The accounts
file's `balance` (`session` | `prefer` + `prefer` alias | `round-robin` |
`least-sessions` | `fastest`) picks only a session's first account, keyed by
`x-claude-code-session-id`; never rotate individual requests (per-account caches).
`fastest` starts on the account with the best recent `balance.metric` (`tps` default, or `ttft`) over
`balance.window_minutes` (default 60, at most 1440) for the requested model, else that account's speed across all
models; unmeasured accounts go after measured ones in file order, hot/unusable ones last, and disabled or over-ceiling
ones are skipped. `account_insights.speeds()` is the ONLY speed computation (median output tokens / (finished -
first_token) and first_token - started, successful calls, per answering account and model); the dashboard's
per-account speed table and `account_inject`'s own `speeds` thread (every 60 s, stale after 300 s; not the spend
thread, whose month reads take minutes on the live DB without `flows_answered_account`) both call it. It reads only
the window through `flows_started` (measured 0.8 s cold on the 25 GB live DB), and `speed_options()` validates the options for both. The model is in the body,
so under `fastest` a model call is chosen in mitmproxy's `request` hook instead of `requestheaders`. Aliases are
emails (pattern shared by the three launcher scripts); the proxy file's `renamed` maps old aliases
that running sessions still send. A client's `main` sets the login claude.ai sees (artifacts,
Remote Control, `/usage`); `balance.prefer` only picks inference. Read
`docs/devlog/claude_20261024-quota-fallback.md` on demand (plain path).

## Console API keys and budgets

Console API keys: the `--serve` accounts file's `api_key_accounts` (`{alias: {"key", "preferred"}}`, never in the
repo or a client; a leftover `monthly_budget_usd` is refused: it moved to `max_budget_usd`) adds pool members of kind `api_key`. A `preferred` key leads
every unpinned pool and owns the thread (`primary`); `balance` still orders the subscriptions after it; other keys
go after them. `account_inject` never puts a key on the request itself, only in the pool; `PoolAccount::sign` sends
it as `x-api-key` without `Authorization`, with `accept-encoding: identity` (Claude Code's OAuth betas and body
fields were measured to work with a key). A key refuses interactive Claude Code as "credit balance is too low"
yet serves the same request marked as the SDK (measured 2026-12-11), so `fallback::as_sdk_entrypoint` rewrites the
system billing line's `cc_entrypoint` to `sdk-cli` on key attempts only. **Budget:** `scripts/account_key_spend.py` prices each answered reply
(traffic DB `*_tokens` columns, incl. `cache_write_tokens`/`cache_write_1h_tokens`) with `scripts/anthropic_prices.json`,
the only price table (the router `include_str!`s it). `account_inject` re-reads every budgeted alias's month spend
every 10 s off the event loop (one thread, started when the file first has a budget); older than a minute is unknown.
A budgeted key is left out while its spend is unknown or at the budget; otherwise the pool
member carries `budget_usd` left, and `key_budget::estimate_usd` (whole prompt at the 1-hour cache-write price plus
up to 8,192 output tokens) skips any request that might not fit. Spend is only what the proxy sent: other users of
the key are invisible (Anthropic's cost report needs an Admin key). A key's `billing_error`, a 400 saying its credit
is too low or its API usage limit is reached, or an unreadable 400/402, falls back under `on.rate_limit`; the first
two also cool that key for every model for 5 minutes (`MAX_REJECTED_COOLDOWN`, in memory only), then the next request re-probes it; each such cooldown is a warn "api key out of credit" in serve.log (alias, refusal kind, until; never the key). Incident and
measurements: `docs/devlog/claude_20261123-console-api-key-pool.md` (plain path).
