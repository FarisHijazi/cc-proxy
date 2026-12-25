# Backends and their traps

## Logins and owner authorizations

**No paid API keys.** Every backend runs on a login that already exists: the
Claude Code subscription, the Codex CLI login, `cursor-agent login`, a
signed-in Google account. Before adding a backend, check it can work without a
per-token-billed key — if it cannot, it does not belong here. The owner explicitly authorized
Moonshot Open Platform API-key use for Kimi on 2026-11-19, a Z.ai API key for GLM (`zai`) on 2026-11-24, and a
MiniMax Coding Plan key (`minimax`) on 2026-12-08, a DeepSeek API key (`deepseek`) and a second Z.ai key on 2026-12-10;
these are the only vendor-key exceptions. On 2026-12-11 the owner authorized the free-tier API keys of the providers in the OpenAI vendor table (`src/providers/openai_vendors/`, trap 19): he asked to sign up with every provider that still has a free API. Paid keys stay out.
On 2026-11-23 the owner also authorized one Anthropic Console API key as a pool member tried before
the subscriptions; the proxy's own monthly budget stops it before Anthropic does (`docs/fallback-and-budgets.md`).

**Never spawn a vendor CLI per request (owner's rule, 2026-12-10).** A backend reuses the CLI's
stored login and calls the vendor's API itself, the way `codex` reads `~/.codex/auth.json`. Cursor
goes through the `cursor` backend, which borrows `cursor-agent`'s token
(`~/.config/cursor/auth.json`, or the macOS Keychain), else the Grok Build CLI's Cursor session
(`~/.grok/auth.json`, read-only), and speaks Cursor's API. It never goes
through `cursor-cli`, which starts a `cursor-agent` process for every request. Do not route,
list, tier or chain a Cursor model to `cursor-cli`, and do not add a new backend that shells out
to a CLI. The only exception is `agy`: Google's terms forbid replaying the Antigravity login
(`agy-api`, trap 18), so the headless `agy` CLI is the permitted last fallback.

## Which model goes where

A small local proxy that lets Claude Code talk to more than one backend at once,
chosen per request by the model name. Claude Code already speaks the Anthropic
Messages API, so the proxy speaks it too and forwards or translates each request:

- `claude-*` models go to Anthropic as a transparent passthrough that reuses
  Claude Code's own subscription login. No API key, no translation. The
  exception is `registry::REROUTED_MODELS` (`claude-opus-4-8` runs as
  `kimi-k3.1-pro`, owner's rule): `route_model` rewrites the id at entry, so
  routing, fallback tier and chain, and `x-claude-codex-served-by` all see the
  kimi model.
- `gpt-5.6-*` (and the other codex ids) go to the Codex backend using the
  ChatGPT subscription that the Codex CLI already logged in.
- `kimi-*`, `grok-*`, and `cursor*` ids go to their own translators.
- `glm-*` ids go to Z.ai's Anthropic-compatible API with the proxy's Z.ai key
  (`zai` backend, no translation; trap 14).
- `minimax-*` ids (any case, e.g. `MiniMax-M4`) go the same way to MiniMax with
  the proxy's MiniMax key (`minimax` backend; trap 15).
- `<vendor>/<model>` ids (for example `nvidia/minimaxai/minimax-m3.1-flash`) go to that row of the OpenAI vendor
  table (`src/providers/openai_vendors/`; trap 19), hidden until its key file exists
  unless the row is keyless.
- `agy-api` and `agy-api:<model>` ids go to Antigravity's Cloud Code endpoint
  with the login the `agy` CLI stores (`agy-api` backend; trap 18).

The headline use is running the opus slot on a Claude subscription and the
sonnet slot on a ChatGPT/Codex subscription in the same session, switching
freely mid-conversation.

This is a fork of `raine/claude-code-proxy`. The dual Claude plus Codex routing,
the reasoning-across-switch handling, and the Codex-CLI credential model are the
changes made on top of it.

## Module map

- `src/registry.rs` picks a provider for each request. `claude-*` and the opus
  and sonnet aliases resolve to the Anthropic passthrough; other ids match a
  backend exactly; an unknown id returns a 400 that lists the supported ids.
- `src/providers/anthropic/mod.rs` is the passthrough. It relays the original
  body and headers to `api.anthropic.com` and streams the reply back. It holds
  no Anthropic credentials.
- `src/providers/codex/*` translates the Anthropic Messages API to the OpenAI
  Responses API and back.
- `src/providers/translate_shared.rs` holds types and helpers shared by the
  translators, including synthetic reasoning provenance and input validation.

## Backend table

One `Provider` trait (`src/provider.rs`) per backend; `src/registry.rs` maps a
model name to one. `src/server.rs` owns the routes. Translation helpers shared
by every backend live in `src/providers/translate_shared.rs` — prefer extending
that over duplicating per-backend logic.

| Backend | Talks to | Login |
| --- | --- | --- |
| `anthropic` | api.anthropic.com, byte-passthrough | Claude Code's own |
| `codex` | OpenAI Responses API | Codex CLI `~/.codex/auth.json` |
| `kimi`, `grok`, `cursor` | each vendor's API | own, per backend |
| `gemini` | gemini-web-api, OpenAI-compatible | none — lives in that server |
| `cursor-cli` | the `cursor-agent` binary | none — reuses the CLI's |
| `agy` | the Antigravity `agy` binary | none — reuses the CLI's |
| `agy-api` | Antigravity's Cloud Code endpoint over HTTPS | reads and refreshes the `agy` CLI's stored session; the OAuth client comes from `CCP_AGY_API_CLIENT_ID` / `_SECRET` |
| `zai`, `minimax`, `deepseek` | the vendor's Anthropic-compatible Messages API | API key file `<name>/api_key`, one key per line |
| `nvidia`, `token-harbor`, `zro`, `kilo`, `openrouter` (`src/providers/openai_vendors/`) | the vendor's OpenAI chat-completions API | API key file `<name>/api_key`; `kilo` needs none |

## What this fork adds

Design rationale, including the alternatives rejected and why, is in
`docs/devlog/claude_20260915-gemini-cursorcli-auth.md`. Read it before changing
any of the three.

1. **`gemini`** (`src/providers/gemini/`) — Anthropic ⇄ OpenAI chat-completions
   against a configurable base URL, so it also serves any other
   OpenAI-compatible server. Chat only, by design.
2. **`cursor-cli`** (`src/providers/cursor_cli/`) — spawns headless
   `cursor-agent` and maps its `stream-json` events to Anthropic SSE.
3. **Optional inbound auth** (`src/inbound_auth.rs`) — off unless a token is
   configured.
4. **`agy`** (`src/providers/agy/`) — spawns headless Antigravity `agy` and maps its
   `stream-json` steps to Anthropic SSE, sharing `cursor_cli`'s run loop
   (`AgentTranslator`), prompt rendering and workspace detection. No existing bridge
   reuses agy's own login: the HTTP ones (CLIProxyAPI, antigravity-claude-proxy) call
   Cloud Code with their own OAuth, agy-headless-bridge is MCP only.
5. **`agy-api`** (`src/providers/agy_api/`) — calls the same Cloud Code endpoint over
   HTTPS with the login `agy` already stores, refreshing it in place. Unlike `agy` it is
   a model, not an agent: the caller's tools go upstream and real `tool_use` comes back.
   Cloud Code refuses Claude Code's own system prompt in `systemInstruction`, so the backend
   is unlisted by default and `CCP_AGY_API_SYSTEM_AS_USER` is opt-in (trap 18).

## Invariants to preserve

- The Anthropic passthrough stays byte-exact for native traffic. It drops unsigned
  `thinking` and proxy-signed `thinking` (Codex, Kimi, Gemini/local, Cursor and Cursor CLI, agy, agy-api, Z.ai),
  removing an assistant turn left empty. Genuine Anthropic signed and redacted
  thinking stays untouched. Only a changed body is reserialized.
- Private reasoning is never converted to visible assistant text. Cross-provider
  history keeps answers and supported tool calls/results, not another provider's
  thinking. Codex replays its own encrypted continuation; Kimi and local replay
  only their proxy-marked reasoning in `reasoning_content`. Gemini/local share
  the historical `ccp:gemini:v1:` marker. Cursor and agy paths need no reasoning replay.
  agy-api replays only its own `ccp:agy-api:v1:`-marked thinking: the block carries the
  signature the endpoint requires back (trap 18).
  `translate_shared::ProxyReasoning` owns the unchanged persisted marker formats.
- Already-executed hosted web/X searches retain their complete public call/result
  records and text citations as deterministic text through `public_history_text`.
  They must not become client-executed function calls. Anthropic-native web search
  stays untouched; foreign X-search blocks are downgraded to public text there too.
  Anthropic's hosted `advisor_*` tool (Claude Code attaches it to Opus) consults a second
  Claude model server-side; `is_anthropic_advisor_tool` leaves it out of every non-Anthropic
  tool list (Anthropic accepts a conversation without it), and its call/result history is
  public text, minus an opaque `encrypted_content` reply.
- Unsupported documents, audio, video, unknown content, and unsupported images
  must fail explicitly at translation, before calling upstream. Codex tool-result
  documents use `translate_shared::document_to_text` only when lossless text is
  available. Otherwise `fallback::dispatch` tries only configured targets declaring
  `preserves_native_tool_documents`; the original document stays intact. A capability
  skip never cools a target. In a session with a native document in its history, a bare
  429 does not cool the account either (it was measured to be about the request); a 401,
  a `retry-after`, or an `anthropic-ratelimit-unified-status: rejected` reply still does. Exhausted capable
  targets return 429; synthetic exhaustion names the document capability constraint, not
  global provider exhaustion. Real upstream errors and retry headers remain unchanged.
  Gemini/local
  move tool-result images into the following user image parts, and so does the Cursor API
  (base64 image parts), while Cursor CLI and agy take text only. agy-api sends them
  as inline data after the function responses. Grok retains its
  explicitly configured image policy. Do not infer model-specific vision or tool
  support from a provider's request format. `tests/history_translation.rs` covers
  source histories across destination translators; it is not a live capability
  test of vendor models.
- Codex credentials come only from the Codex CLI's `~/.codex/auth.json`. The
  proxy has no Codex login of its own. Token refresh writes back to that file so
  the Codex CLI keeps working (OpenAI rotates the refresh token on use).
- No request spawns a vendor CLI (owner's rule, root `CLAUDE.md` "Never spawn a vendor CLI").
  Cursor models go to the `cursor` backend on `cursor-agent`'s stored token, never to `cursor-cli`.
- agy-api credentials come only from the `agy` CLI's token file (trap 13). Token refresh writes back to that file so the CLI keeps working. Google
  returns no rotated refresh token there, so the CLI and the proxy share one session.

## Traps

1. **`cursor-agent` emits the full reply twice**, and `timestamp_ms` does not
   tell you which is which — a multi-step run was observed sending the settled
   message *with* a timestamp. `events.rs` compares against `segment` (the
   message being built) instead: equal means settled, extending means a tail,
   anything else is a delta, and `segment` resets at each thinking/tool_call
   boundary. Do not "simplify" this to a timestamp check or a substring
   search; both were tried and both corrupt output. Four regression tests
   guard it.
2. **`--trust` belongs on every cursor-agent mode.** It answers the
   directory-trust prompt, which headless runs cannot answer, so without it
   even `ask` mode refuses to start. The write grant is `--force`, and that is
   what must never appear in a read-only mode.
3. **`cursor-cli` never returns `tool_use`.** The agent already ran its tools.
   Advertising Claude Code's tools or emitting `tool_use` would make Claude Code
   re-run work that is already done.
4. **Write access is gated twice** — the `cursor-cli-agent:` prefix *and*
   `allowWrite`. Read-only modes must never pass `--force`/`--trust`; there is a
   test asserting exactly that.
5. **Inbound auth must not use `Authorization` alone.** That header carries
   Claude Code's subscription token to the Anthropic passthrough. The proxy
   credential goes in `x-claude-codex-key`; `Authorization` is only *also*
   accepted, and a non-matching one is not an error.
6. **Kimi's translator is not shared.** It is coupled to kimi specifics; the
   gemini backend has its own. `kimi::count_tokens` *is* generic and is reused
   by both new backends, as is `anthropic::accumulate_response` (SSE -> one
   Messages JSON), which every streaming backend needs for its non-streaming
   path.
   `providers/kimi/translate/model_allowlist.rs` owns endpoint-aware Kimi model identities. Registry consumes
   `public_model_ids()` for listing and `all_public_model_ids()` for routing. Moonshot Open Platform uses
   `CCP_KIMI_BASE_URL=https://api.moonshot.ai/v1` and prefixed upstream IDs. A kimi.ai Coding account uses
   `CCP_KIMI_OAUTH_HOST=https://auth.kimi.ai` and `CCP_KIMI_BASE_URL=https://api.kimi.ai/coding/v1`.
   Kimi has two credentials, tried in order by `providers/kimi/client.rs` `lanes()`: the Kimi login
   (`kimi/auth.json`, OAuth, at `CCP_KIMI_BASE_URL`), then the Moonshot Open Platform API key
   (`kimi/api_key`, plain text, mode 600, at `CCP_KIMI_API_KEY_BASE_URL`, default `https://api.moonshot.ai/v1`).
   A 401/402/403/429 on one hands over to the next; a spent quota or balance is never retried; the last
   lane's 429 reaches the fallback chain. Never write an API key into `auth.json`: it replaces the login.
   Kimi streams incrementally. Unsupported model IDs and content fail explicitly.
   `tests/kimi_parity.rs` covers streaming, cancellation, errors, and fallback before output.
7. **`cursor-cli` follows the caller, and `--workspace` is not a sandbox.**
   An Anthropic request carries no working directory, so
   `cursor_cli::workspace` reads it out of the environment block Claude Code
   prepends (`- Primary working directory: <path>`, captured off real traffic).
   A configured `cursorCli.workspace` still wins. But a pinned instance was
   measured reading an absolute path handed to it in the prompt, outside the
   pin: `--workspace` sets where the agent *starts*, not what it may touch.
   Containment is the mode (`ask`/`plan` cannot write) and the proxy user's own
   file permissions.
8. **Listings are availability-gated; routing is not.** `Provider::availability()`
   decides whether a backend's models appear in `/v1/models`, the unknown-model
   error and `claude-codex models`; `provider_for_model` ignores it entirely, so
   a hidden id still routes and signing in needs no restart. Tests that assert a
   provider appears must set `CCP_SHOW_ALL_MODELS=1` — two upstream CLI tests and
   one of this fork's own had to be updated for exactly that reason.
9. **Any `gemini-*` id routes to gemini, listed or not.** `GEMINI_MODELS` is
   only what we LIST; `provider_for_model` falls back to gemini for any
   `gemini-` id after the exact-match pass, matching the backend, which already
   forwards unlisted `gemini-*` ids verbatim. So hiding a model is just deleting
   it from the list — the `-thinking` ids are unlisted (gemini-webapi 2.1 serves
   them as plain flash) yet still route for a 2.0.x server. An earlier design
   kept a second "advertised" set on the `Provider` trait for this; the fallback
   made it unnecessary. `registry::tests::everything_listed_can_actually_be_routed`
   pins that every listed id routes.
10. **An optional loopback Messages broker owns the Cursor tool protocol when configured.**
   `CCP_CURSOR_MESSAGES_BASE_URL` makes `src/providers/cursor/messages.rs` relay exact `cursor:<id>` requests
   through the existing Anthropic opaque relay. It rebuilds minimal headers and never falls back to the legacy
   provider. It does not install or manage a broker. The research and evaluation are in
   `docs/research/20261029-cursor-bridge-reuse.md` (plain path). Do not port broker protocol logic here.
11. **The `cursor` backend can borrow `cursor-agent`'s token** from the macOS
   Keychain (`cursor-access-token`/`cursor-user`) when the proxy has no login of
   its own. Read fresh every time, never written to the proxy's store — copying
   it would go stale the moment the CLI refreshed. Not to be confused with the
   `cursor-cli` backend, which spawns the CLI rather than reusing its token.
   Its ids are `cursor-agent --list-models` ids: `AiService/AvailableModels` maps each
   (`legacySlug`) to a model `name` plus parameter values, and `requested_model` carries
   both, as the CLI sends them (`gemini-4-carbon-high` = `gemini-4-carbon` with
   `context=300k`, `reasoning_effort=high`). The slug alone gets Connect `not_found`,
   mapped to 400, the answer only when no later target remains. The "Follow-ups:" tail is plain model text,
   cut in `response.rs`.
12. **`gemini` overlaps with `claude-code-router`**, which routes to any
   OpenAI-compatible endpoint from config. It is kept to avoid running a second
   gateway alongside the Claude/Codex subscription logic here — see the devlog
   before extending it. `cursor-cli` has no equivalent anywhere.
13. **agy traps** (all measured on agy 1.5.16, fixtures in `tests/fixtures/agy/`). The turn goes on stdin
   (`--input-format stream-json` + `-p=`): a bare `-p` swallows the next flag as its prompt. A turn past
   roughly 50k tokens loses its END, the newest message, so `agy::keep_newest` caps the prompt. Read-only is
   `--settings` deny rules (`write_file(*)`, `command(*)`), not `--mode plan`: plan mode still tries commands
   and, denied, answers nothing. `text_delta`s are pure deltas and `result.response` repeats them, so it is
   only a fallback. agy's ids include `claude-*`, so only `agy:`/`agy-agent:` route here. Without a keyring
   (SSH, systemd) agy keeps its token in `~/.gemini/antigravity-cli/antigravity-oauth-token`, which
   `scripts/account_agy_quota.py` reads (daily-cloudcode-pa `retrieveUserQuotaSummary` when the CLI is absent)
   and never writes or refreshes: a lapsed token is renewed only by the CLI's own `agy usage --json`
   (dashboard paragraph).
14. **`zai` routes every `glm-*` id and nothing else** (`src/providers/keyed/`, the `ZAI` spec). Z.ai speaks the Messages API, so
   the request is re-serialized from `MessagesRequest` (a fallback substitute's model wins) and sent with only
   `x-api-key`, `anthropic-version` and `anthropic-beta`: never the caller's `Authorization`. Every keyed vendor
   gets only the client's own tools (`type` absent or `custom`), and a hosted tool's call or result already in the
   history goes out as `public_history_text`: the vendors parse Anthropic's schema strictly (DeepSeek answered 422
   `unknown variant advisor_20260301` on 2026-12-11, which stopped the chain before MiniMax) and none can run
   Anthropic's hosted tools. The key is
   `<config dir>/zai/api_key` (plain text, mode 600; on ftower a symlink to `~/.config/claude-codex/zai/api_key`),
   base URL `CCP_ZAI_BASE_URL` (default `https://api.z.ai/api/anthropic`). `ZAI_MODELS` is only what is listed:
   the ids Z.ai's `/v1/models` lists and that answered on 2026-11-24. GLM's own thinking signatures are rewritten
   to `ccp:zai:v1:<sig>` (`ProxyReasoning::Zai`) on the way out and unwrapped on the way back, so the Anthropic
   passthrough drops them instead of 400ing. Z.ai reports a bad key as 401 and balance/plan trouble as 429 with
   codes 1113/1309/1311: all become a generic 429 (`retry-after: 300`; only the vendor status/code is logged), so the
   default chain `zai, accounts, codex` (GLM ids sit in the sonnet-luna tier) answers and a recovered GLM leads
   again. No default chain ever substitutes GLM for another model.
15. **`minimax` is the second instance of the same keyed relay** (`MINIMAX` in `src/providers/keyed/`): every id
   starting `minimax-` in any case (MiniMax spells them `MiniMax-M4`; lowercase answers too), key
   `<config dir>/minimax/api_key`, base URL `CCP_MINIMAX_BASE_URL` (default `https://api.minimax.io/anthropic`; the
   China host `api.minimaxi.com` rejects an international key). Listed ids are the ones that answered on 2026-12-08;
   `/v1/models` still lists M2 and M2.1, which answer 404 code 2069, so they are left out. Signatures become
   `ccp:minimax:v1:<sig>`. MiniMax puts its error code at the end of `error.message` (`... (1008)`), not in
   `error.code`; the key, balance, plan-window and plan-model codes listed in `MINIMAX.unusable_codes` and any 401-403 become the same generic 429, chain `minimax, accounts, codex`
   in the sonnet-luna tier. A new keyed vendor is one more `Vendor` static plus its `ProxyReasoning` variant.
   `deepseek` is the third (`DEEPSEEK`): every `deepseek-` id, base URL `CCP_DEEPSEEK_BASE_URL` (default
   `https://api.deepseek.com/anthropic`), chain `deepseek, accounts, codex`; listed ids answered on 2026-12-11.
   Any keyed vendor's `api_key` file may hold several keys, one per line: a key whose reply becomes the generic
   429 (bad key, spent plan or balance, rate limit) hands the same request to the next line, and the last key's
   429 reaches the chain. Before 2026-12-11 the whole file was one key, so an older router reads two lines as one
   broken key: deploy the router before adding a line.

16. **The `cursor` backend is a plain model on `aiserver.v1.InferenceService/RunInference`** (since 2026-12-11; the
   agent protocol `agent.v1.AgentService/Run` before it ran Cursor's own tools and needed a native-tool remap, in-stream
   read answers and kv blob replies). Field numbers come from the `aiserver.v1` descriptors in the Grok Build CLI's
   agent-host bundle; `tmp/grok-infer/replay.py` (git-excluded) is the reference client. One Connect stream sends
   `run_request` (conversation id, the catalog model and params as `requested_model`, literal `agent`), `invoke_model`
   (an `InferenceStreamRequest`: messages, Claude Code's tools verbatim with the schema as a Struct `{jsonSchema}`,
   `max_tokens`) and `finish_run`. Roles: 4 system, 1 user, 2 assistant (field 4 = calls), 3 tool (field 6 = result).
   Cursor's call ids hold a newline (`call-…\nfc_…`), which Anthropic refuses, so `request::client_call_id`
   base64url-wraps them behind `toolu_ccur_` and unwraps them on replay: no state between turns. Thinking is not
   replayed (measured fine without its signature) and goes to the client signed with the `cursor-cli` marker, so the
   passthrough drops it. Images go as base64 content parts; a tool result's images ride in the next user message,
   since inside the result they never reached the model (input tokens unchanged, 2026-12-11).
17. **A RunInference turn ends with an END frame.** The reply is read whole (no live streaming yet) until END; a
   stream that closes without it, or stays silent for 120 s, is a 502 (a broken transport). Only complete tool-call
   parts (`is_complete`) count: partial parts repeat the call. A turn with usage and no text, thinking or call is how
   Cursor refuses a model it will not serve (2026-12-10): a 429 with `retry-after: 60`, so the chain walks on, END or
   not; with no usage either it is a 502, never an empty turn. Errors keep their Connect code wherever they arrive
   (END frame, HTTP body, in-band `stream_error` / `invocation_end`): `resource_exhausted` (usage limit,
   `ERROR_RATE_LIMITED_CHANGEABLE`) is a 429 with `retry-after: 60`; `not_found` (unknown model, also a bare HTTP 404)
   and `invalid_argument` are a 400; the rest a 502. A 401/403, or a 429 of either kind, tries the next sign-in
   (cursor-agent's, then the Grok Build CLI's; they can be different Cursor accounts) before the client hears it.
   **The END frame arrives gzip-compressed whenever it carries an error** (2026-12-12), so it is decompressed before it
   is read: read raw, Cursor's usage limit looked like an empty turn (502), and neither the next sign-in nor the
   cooldown followed. Cursor's own words are `details[0].debug.details.title` and `.detail` (`message` is only
   "Error"): `ERROR_USAGE_PRICING_REQUIRED`, "Claude Opus 5 is not included in your weekly usage"
   (`unifiedSkuLimitKind: third_party_model`), is Cursor's weekly limit on third-party models, a 429. The dashboard's
   Cursor card does not read that meter (API showed 0% while every Cursor Claude id was refused; composer and grok
   still answered). **composer-2.5 is not a safe target for agentic work** (2026-12-12): asked only "Reply with the
   single word hi." it answered with other people's material in 14 of 30 tries (file dumps, chat logs, log lines dated
   months earlier, and `Read`/`WebSearch` calls for paths on another machine), each on the invocation id it was
   given; a 22k-token Claude Code request came back clean 6 of 6, and grok-4.7 on Cursor 24 of 24 and 6 of 6.
   `tmp/grok-infer/mixup_probe.py` (git-excluded) measures it. A streaming request holds its status for 20 s (`COMMIT_AFTER`), so an
   early refusal stays a 429; after that it answers 200 with SSE `: keep-alive` comments every 5 s until the whole
   message, or an `error` event, is ready. The server adds no prompt for composer (190 input
   tokens for a two-line request); grok-4.7 bills about 1.2k more. `x-cursor-client-version` must end in `-agent-host`
   (the default since 2026-12-11): a cursor-agent `cli-<date>-<hash>` gets `permission_denied`. Fixtures: `tests/fixtures/cursor/` (the
   `run_ready` frame, which carries the account's user rules, is stripped).

18. **`agy-api` traps** (all measured live on 2026-12-07 against the endpoint agy 1.5.24 uses;
   fixtures in `tests/fixtures/agy_api/`, the measurements in
   `docs/devlog/claude_20261207-agy-api-session.md`). Ids are `agy-api` (the endpoint's
   `defaultAgentModelId`) and `agy-api:<model>` (upstream verbatim, listed or not). The prefix is
   required because the endpoint's ids include `claude-*`.
   - **Fingerprinted system prompts.** Cloud Code inspects the system prompt and does not
   serve other coding agents: to Claude Code's own prompt it answers a bare `429
   RESOURCE_EXHAUSTED` ("Resource has been exhausted (e.g. check quota)") that is not a
   quota. Refused when measured: Claude Code's opening line ("You are an interactive agent
   that helps users with software engineering tasks."), the Claude Agent SDK's opening
   lines, and OpenCode's first line. Served: paraphrases of them, the same sentences in a
   user message, and Codex or Gemini identities. So Claude Code itself gets 429 on every
   `agy-api` request and a chain walks on, unless the switch below is on.
   - **`CCP_AGY_API_ENABLED`** (or `agyApi.enabled`), default off: Google's terms bar using the Antigravity
     login outside its own app, and it restricted the account on 2026-12-25. While off, the router, the dashboard's
     quota card and the stock CPA rows all leave the login alone. Do not switch it on with another account.
   - **`CCP_AGY_API_SYSTEM_AS_USER`** (or `agyApi.systemAsUser`), default off: the client's
   system text goes out verbatim as the first part of the first user turn, and no
   `systemInstruction` is sent; if the history opens with a model turn, a user turn holding
   only that text is put ahead of it. Measured 2026-12-09 with a real Claude Code 2.1.340
   request on `claude-sonnet-5-5-high`: in `systemInstruction` 429; relocated 200, also with
   Claude Code's own `max_tokens` of 128000; `systemInstruction` "You are Claude." with Claude
   Code's tools verbatim 200, so tools are not fingerprinted. It moves every client's system
   prompt for this backend, not only Claude Code's. Turning it on is the operator's own call
   against Antigravity's terms, whose point 6 (https://antigravity.google/terms) names both
   halves of that call as abuse: credentials used outside the official Antigravity runtime, and
   the harness repurposed as a raw model proxy for an external agent loop. The same point
   permits the `agy` backend: the unmodified CLI in headless mode, or called as a tool or
   subagent from another harness.
   - **Unlisted by default** for the same reason, behind `CCP_AGY_API_LIST` (or
   `agyApi.list`): while `CCP_AGY_API_SYSTEM_AS_USER` is off, an id in the `/model` picker
   that 429s is worse than a missing one. An id asked for by name still routes, and tests
   and `/v1/models` make no `agy-api` network call unless `CCP_AGY_API_LIST` is on.
   - **Session.** The CLI's token file (trap 13), re-read on every call. With an OS keyring the CLI
   keeps the session there and this backend reports no session. One refresh runs at a time,
   after a re-read, 5 minutes before expiry, and once more on a 401. The write-back is atomic and
   edits only `token.access_token`, `expiry` and `expires_in`, and only while the file still holds
   the refresh token that was refreshed: a newer login wins. The file is never deleted. Google
   returned no rotated refresh token, so the CLI and the proxy share one session; a rotation, if
   ever returned, is written back too.
   - **OAuth client.** Not in the code. The refresh form's id and secret come only from
   `CCP_AGY_API_CLIENT_ID` / `CCP_AGY_API_CLIENT_SECRET` (or `agyApi.clientId` / `clientSecret`),
   which a user takes from their own Antigravity install. Until both are set the backend reports
   unavailable and every request answers 503 naming both settings (`SessionError::NoClient`);
   no refresh is ever sent with an empty client.
   - **Failure classes.** Only `invalid_grant` (expired, revoked, or bare), `invalid_client`,
   `unauthorized_client`, `invalid_rapt` and `token_revoked` are terminal: signed out for 5
   minutes, then the token is tried again. Everything else, a 5xx or a dropped connection at the
   token endpoint included, is retried on the next request. A dead session, or a 401 that
   survives one refresh, answers 503; quota and terms refusals stay 429. Both walk an explicitly
   configured chain. By default only `agy-api`'s own requests
   use it (`agy-api, accounts, codex`); no other family falls back to it.
   - **Thought signatures.** A Gemini `functionCall` replayed without its own `thoughtSignature`
   is a 400, and so is that signature on a neighbouring part. The stream translator parks each
   one in the `thinking` block ahead of its part (`ProxyReasoning::AgyApi`,
   `ccp:agy-api:v1:call:<sig>` or `:text:<sig>`) and the request translator puts it back. The
   first unsigned call of a model turn gets Google's `skip_thought_signature_validator`, which is
   what lets foreign history, and Claude models (they send no signature), replay. Only this
   backend's own thinking replays.
   - **Requests.** Tool schemas go out verbatim as `parametersJsonSchema`: through `parameters`
   the endpoint rejects `$schema` and `exclusiveMinimum`; `anyOf` and `oneOf` pass. Antigravity's
   Claude models answer 400 to `toolConfig` `ANY` (`tool_choice: type "tool" and "any" are not
   supported for this model`), so a forced choice degrades to `AUTO` for `claude-*`. Gemini models
   ignore `NONE`. Some refusals arrive in Anthropic's error shape, not Google's.
   `usageMetadata.promptTokenCount` includes the cached prefix.
   - **Empty turns.** Cloud Code once ended a turn with nothing but a closing signature and zero
   output tokens. A reply with no text, thought or call is therefore an error (502, or an `error`
   event on a stream), never an empty message: the opening events are held until the model
   answers. A refusal or a cut-off reply is not empty.
   - **Models.** `fetchAvailableModels` over HTTP, cached 10 minutes, or 30 after a failure, per
   session file and endpoint. The fetch runs in the `/v1/models` handler when the backend is
   listed, and the synchronous listing only reads the cache. `sessionId` is a positive int64
   string, stable per conversation.
   - **Live streams** share gemini's keep-alive wrapper (`providers::gemini::stream_translated_response`
   and the `SseTranslator` trait); Cloud Code has no `[DONE]`, so a stream that ends after a frame
   is whole.

19. **OpenAI-compatible free vendors are one table** (`src/providers/openai_vendors/`, served by `GeminiProvider`'s
    vendor mode, trap 12's translator). Every model in it passed a real Claude Code task (read, edit, run) through
    the built router on 2026-12-12 (owner's rule: the most requests and tokens per minute for strong models, so a
    thin provider gets no row). A row is a name, a base URL (`CCP_<NAME>_BASE_URL`), the model ids and whether it is
    keyless. Ids are `<vendor>/<upstream id>` (for example `nvidia/minimaxai/minimax-m3.1-flash`,
    `token-harbor/deepseek-v4.1-flash:free`): the first segment names the row, the rest goes upstream unchanged. No
    reserved prefix is captured (`claude-`, `gemini-`, `glm-`, `minimax-`, `deepseek-`, `kimi`, `grok`, `cursor`, `agy`,
    `gpt`, `sol`, `luna`, `terra`, `astra`, `fable`, `opus`, `sonnet`, `haiku`). The key is the first line of
    `<config dir>/<name>/api_key`; a row is listed when that file has a key, or at once when it is keyless (`kilo`:
    200 requests an hour per address); asking for the id by name still routes. Requests carry a `cc-proxy/<version>`
    User-Agent: Cloudflare in front of Zro refuses a request with none (error 1010). An upstream 401, 402, 403 or 429
    becomes a plain 429 with `retry-after`; a 400 or 404 about the model is a 400; a 5xx or a dropped connection is a
    502. A row's default chain is the row, then `accounts`, then `codex`.
    In a chain a vendor is one target, its name (`nvidia`), like `kimi`: each tier's `models` cell for it holds
    the full `<vendor>/<model>` id it runs (the dashboard validates the prefix), so the Accounts view shows one
    card per vendor login, not one per model. An explicit `<vendor>/<model>` target still runs that model.
    Passed, with the task's duration: NVIDIA MiniMax M3.1 Flash (58 s), Nemotron 3 Ultra 550B (91 s), Step 5 Preview
    (57 s), Nemotron 3.5 Super VL 120B (43 s), Poolside Laguna XS (53 s), Inkling 2 Mini (96 s) and Kimi K3.1 Pro
    (297 s); Token Harbor `deepseek-v4.1-flash:free` (53 s), `deepseek-v4-flash:free` (60 s) and
    `mimo-v2.6-flash:free` (72 s); Zro `deepseek-v4.1-flash` (47 s) and `deepseek-v4-flash-0731` (51 s); Kilo
    `nvidia/nemotron-3.5-lightning:free` (77 s), `nvidia/nemotron-3.5-super-vl:free` (151 s) and
    `meta/muse-ember-1.1:free` (235 s).
    OpenRouter, gated on 2026-12-13: `nvidia/nemotron-3-ultra-550b-a55b:free` (66 s),
    `nvidia/nemotron-3.5-super-vl:free` (76 s), `meta/muse-ember-1.1:free` (92 s), and the paid
    `deepseek/deepseek-v4.1-flash-1017` (50 s), `minimax/minimax-m4` (49 s), `z-ai/glm-5.4` (52 s),
    `moonshotai/kimi-k3.1-pro` (43 s) and `qwen/qwen4-max` (41 s). Its `/api/v1/messages` also takes
    `x-api-key` and returns tool calls; it stays a chat-completions row because that is one table line.
    Left out after the same gate: NVIDIA GLM 5.3 Flash (170 s to its first byte) and Mistral Large 4 (400), Zro GLM
    5.3 Flash (no answer in 420 s), Requesty (200 requests a day; one model passed in 390 s, two never answered), OVH
    (every model answered "temporarily limiting requests" at once), OrcaRouter (its free models refuse until the
    workspace owner links a GitHub account registered for some time), Groq (8k tokens a minute), AIHubMix (a text
    refusal "to prevent abuse of free resources" until the account unlocks), Google AI Studio (403) and Hugging Face
    (402). Zro and Token Harbor also document a Messages endpoint, but their pages show `Authorization: Bearer`, not
    the `x-api-key` the keyed relay sends, so they go through chat completions.

## Codex models and transport

Codex model bases and derived fast variants come only from
`src/providers/codex/translate/model_allowlist.rs`; the registry consumes that catalog.
Its private `model_catalog.rs` discovers visible API family models on demand, cached for 300 seconds, using
the existing Codex access token without refresh or credential writes. Ownership-compatible legacy CLI cache data and the
compatibility baseline are fallbacks; opaque identity-bearing caches are skipped. `astra`, `sol`, `luna`, and `terra` select the highest numeric version;
explicit IDs stay pinned. Native Claude routing is unchanged. Launcher picker rows and explicit launch model
arguments default to `[1m]`, a client context hint rather than an upstream capacity guarantee. Details and
verification: `docs/devlog/claude_20261029-model-family-aliases.md` (plain path).
The new catalog and live context verification are in
`docs/devlog/claude_20261024-codex-6-models.md` (plain path).
Since the upstream v0.1.51 merge, `gpt-6*` ids run on upstream's Responses Lite lane (tools in a developer
`additional_tools` item, `originator`/`User-Agent` `codex_cli_rs`, `x-openai-internal-codex-responses-lite`);
`codex.fullLane` / `CCP_CODEX_FULL_LANE=1` puts them back on the full lane. The Codex transport defaults to
`auto` (WebSocket, then HTTP when the WebSocket fails before the request was sent), no longer WebSocket only; `codex.transport` /
`CCP_CODEX_TRANSPORT` pins one.

## Glue router (`glue/`, strangler replacement for the Rust router)

`glue/` is a Go drop-in for `claude-codex serve` (same `serve --no-monitor --port N`, pool/policy/session-model
headers, `x-claude-codex-served-by`, `/healthz`). It starts the Rust router (`CCP_GLUE_RUST_BIN`, default
`claude-codex-fork`) on a loopback port, supervises it, and forwards every request it does not serve itself, byte
for byte. `CCP_GLUE_NATIVE` (comma list, default empty = pure forwarder) names the backends it serves: `anthropic`
(byte-exact passthrough), `codex` and the OpenAI vendor rows (through an unmodified CLIProxyAPI, pinned in
`glue/go.mod`, on its own loopback port), `zai`/`minimax`/`deepseek` (own small relay keeping the `ccp:<vendor>:v1:`
markers). A request is native only when every target of its chain is native; anything else (Console keys and
budgets, `on_refusal`, thread deltas, documents, session-model overrides, Codex ids CLIProxyAPI does not list,
unknown chain targets, inbound auth or auto-review configured) goes to Rust whole. Rollback of one backend = drop
it from `CCP_GLUE_NATIVE`. The three CLIProxyAPI internals it relies on are listed at the top of `glue/cpa.go`;
startup fails if they break. CLIProxyAPI still makes two version lookups at start (antigravity, Grok CLI on npm).
Build and test: `cd glue && go vet ./... && go test ./...` (CI job `glue`). Delete Rust code only after a backend's cutover.

## Naming and distribution

The crate, the installed command, and the library target are all `claude-codex`
(`claude_codex` for the library, derived automatically from the package name).
The crates.io package is `claude-codex`. The GitHub repository is
`FarisHijazi/cc-proxy`; local checkout directories stay `claude-code-with-codex`.

Some strings deliberately keep the old `claude-code-proxy` name because they are
compatibility contracts, not the user-facing name. Do not rename them in a
future cleanup:

- The on-disk config and data directory and the macOS Keychain service, in
  `paths.rs`, `providers/kimi/auth`, and `providers/cursor/auth.rs`. Renaming
  these orphans any saved kimi, grok, or cursor login. `paths.rs` already has
  `legacy_config_dir` as the migration hook if this is ever changed on purpose.
- The Codex `ORIGINATOR` and `User-Agent` in `providers/codex`. These go to the
  ChatGPT backend, so keep them stable to avoid changing what the server sees.
  The Responses Lite lane (`gpt-6*` unless `codex.fullLane`) sends upstream's
  `RESPONSES_LITE_ORIGINATOR` (`codex_cli_rs`) instead, by upstream design.

Two install paths ship. crates.io via `cargo install claude-codex`, and prebuilt
binaries from the `v*`-tag release workflow in `.github/workflows/release.yml`.
That workflow uses the default `GITHUB_TOKEN` and needs no secrets or Homebrew
tap.

## Gotchas

- In the dual setup, `ANTHROPIC_AUTH_TOKEN` and `ANTHROPIC_API_KEY` must be
  unset. Claude Code forwards its subscription login for `claude-*` only when no
  explicit token is present. Setting either one sends that value instead and the
  Anthropic route returns 401.
- Claude Code's web search is a client-side `WebSearch` function tool. The
  hosted `web_search_20250305` tool only appears inside an isolated, history-free
  inner call that Claude Code makes to run the search, so its reconstructed
  `server_tool_use` and `web_search_tool_result` blocks never enter the outer
  transcript. The passthrough logs `hosted_web_search_in_history` if that ever
  changes, which would mean this assumption needs rechecking.

## Known limitation

Switching backends in the middle of an active tool call (for example pressing
Esc during a codex tool use, then switching to a Claude model and continuing)
can fail. Anthropic requires a leading signed `thinking` block in that position
and no valid signature can be produced for reasoning that came from another
backend. This is rare and not worked around.
