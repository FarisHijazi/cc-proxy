# cc-proxy

`scripts/cc-proxy-acp` is the ACP client adapter for T3's existing local-command
provider. HQ remains the only session/action owner; MCP supplies compact discovery,
and selected-session detail/actions use the private HQ origin. Never spawn/resume a
replacement Claude process, map remote workdirs onto the local T3 workspace, retry
an uncertain write, or guess native/tmux equivalence. T3's explicit external-session capability gates passive attachment and native controls.
T3's `autoImportProjectId` opts an observable provider into the existing server's
discovery loop (30-second delay between passes). Discovery creates only sidebar records; the history
owner loads on selection. Preserve archived/deleted views and native workers.
The necessary patches against a pinned official nightly are maintained in `patches/t3/`
and installed through the existing service updater; never create a second T3 deployment.
Read README "Existing fleet sessions in T3 Code", `patches/t3/README.md`, and
`docs/testing/fleet-e2e-matrix.md` on demand.

Fleet is a discovery connection. `t3.codes/externalSessionIdentity` v1 carries
the owner-supplied Claude Code/Codex engine, connection, optional observed model
and effective capabilities. Keep the existing opaque ACP bindings; never swap
an imported thread to a native driver that launches another worker. Metadata-only
events must survive serialization and preserve activity timestamps. New drafts
exclude discovery connections; existing lazy bindings retain them while loading.
The management/list handshake must advertise the same versioned capability as
selected observation; otherwise the bridge intentionally omits catalog identity.
Session connections uses ProviderSettingsPanel's existing environment selection;
never gate it on a primary/local backend or add a second selection owner.

Only exact Codex owner rows with the complete ended/read-only contract may
load archived native history. Preserve native UUID and route binding, cancel
pending controls on that transition, and keep all actions disabled. Never
resume a thread for a read or treat an ordinary offline row as empty history.

The eight-patch T3 series includes self-hosted Authentik sign-in through the existing
EnvironmentAuth/SessionStore, AuthSessionRepository and ServerSecretStore owners.
Keep `T3CODE_OIDC_REQUIRED=true` with the private config-file path in the existing
`service.env`; do not trust forwarded identity headers or make legacy pairing a
remote fallback. Browser refresh secrets remain HttpOnly; native credentials use
the existing secure stores. Sign-in/renewal wakes the existing primary connection
supervisor after an auth rejection; preserve that recovery without another socket
owner. Lost refresh responses reuse a grant/session-bound 60-second receipt in the
existing private ServerSecretStore; that server store is not encrypted. Desktop
credentials use Electron safeStorage encryption. Root shell selection follows
committed route matches while an OIDC callback is pending, preserving Settings'
sidebar context. Safari/Home Screen needs only the served web build; stock native clients
need matching app changes for renewable OIDC sign-in.
Read `docs/self-hosted-t3-auth.md` on demand. Maintain the patch series when updating
T3; an official binary does not implement these OIDC flags. Do not add a second
service, relay, credential writer, or automatic update policy.

`cc-proxy-ui --mcp-upstream` exposes the existing authenticated HQ MCP on the same
dashboard listener. `scripts/account_mcp_relay.py` owns transport forwarding only;
HQ remains the fleet, action and OAuth token verifier. Preserve dashboard SSO and
never add credentials or retry writes in the relay. Read README "Fleet MCP for
Claude.ai" and `docs/devlog/claude_20261115-fleet-mcp.md` on demand (plain paths).

Local Rust proxy that speaks the Anthropic Messages API and routes each request
to a backend based on the model name. Repo: `FarisHijazi/cc-proxy`. It started as a
GitHub fork of [fcakyon/claude-code-with-codex](https://github.com/fcakyon/claude-code-with-codex)
and was republished on 2026-10-27 as a standalone repo.
Local checkouts keep the directory name `claude-code-with-codex`, because launchers reference
that path. The ftower deployment runs from a git checkout at `~/src/cc-proxy`, detached at the
deployed `main` commit, which the `claude-account-proxy` unit's ExecStart points at. Upstream conventions live in
[AGENTS.md](AGENTS.md) and still apply.

Interactive session programmability reuses HQ's existing native command owner.
`python/cc_proxy/session_client.py` owns the shared HTTP client; ACP delegates to
it. Closing a client only detaches, and uncertain commands must never be retried.
`scripts/session-mod` publishes passive typed observations into the same HQ
registry, using exact conversation UUIDs and deduplicated event batches. The
launcher's saved `session_mod: true` uses the existing forward proxy; HQ's key
stays on the proxy owner. Direct HQ configuration remains optional. The opt-in applies only to new interactive sessions;
do not reload or stop existing sessions to enable it. SDK/API and configuration
contracts: `docs/session-sdk.md` and `scripts/session-mod/README.md` (plain links).
The same Mod owns the Actual Serving AbovePrompt band; saved `model_metadata: true`
loads only its UI when event publishing is disabled. It uses authoritative response
`x-claude-codex-served-by`, else the main step's completed native `usage.model`
(account unknown); never inferred from the requested model or model text.
Native HTTP hooks lack turn IDs: tool-less/ambiguous calls, pending requests, errors
and model switches hide the band; aliases of the requested model never warn.
The band also shows the main loop's output tok/s and mean TTFT over the last 10 s
(`hooks/speed.ts`: live: visible chunks at 4 chars/token; finished: the stop's `output_tokens` spread over first chunk to stop, so hidden thinking does not spike it; TTFT = step start to
first non-engine chunk; tool time between steps is excluded; subagents ignored).
Do not consume the inference stream, change prompts/transcripts, or add another
metadata listener/registry/poller. Read the Mod README for correlation boundaries.

## Glue router (`glue/`, strangler replacement for the Rust router)

`glue/` is a Go drop-in for `claude-codex serve` (same `serve --no-monitor --port N`, pool/policy/session-model
headers, `x-claude-codex-served-by`, `/healthz`). It starts the Rust router (`CCP_GLUE_RUST_BIN`, default
`claude-codex-fork`) on a loopback port, supervises it, and forwards every request it does not serve itself, byte
for byte. `CCP_GLUE_NATIVE` (comma list, default empty = pure forwarder) names the backends it serves: `anthropic`
(byte-exact passthrough), `codex` and the OpenAI vendor rows (through an unmodified CLIProxyAPI, pinned in
`glue/go.mod`, on its own loopback port), `zai`/`minimax`/`deepseek` (own small relay keeping the `ccp:<vendor>:v1:`
markers). The glue walks every pooled request's chain itself (`run` in `glue/glue.go`, a port of
`fallback::dispatch`) and decides per target: a native target is served by the glue, any other is forwarded to Rust
alone (`forward`): the pool header holds only that target's account, the policy only a one-target chain under the
requested model's key, plus a `glue-sentinel` pool member Rust skips without a call when more targets follow, so Rust
fails fast as it does mid-chain. Rust keeps what only it does for that target (Console keys and budgets,
`on_refusal`, Codex ids CLIProxyAPI does not list, Cursor/Kimi/Gemini/Grok/agy). Cooldowns: the glue records every
cooldown of the targets it walks and checks them before any attempt or forward; Rust's copy of a forwarded target's
cooldown expires no later than the glue's, and a target Rust skips (its own cooldown, a spent key, unroutable)
comes back as Rust's exhaustion 429 without `x-claude-codex-served-by`, which the glue counts as a skip, never as a
cooldown. Only native documents, session-model overrides and models `familyOf` cannot place go to Rust whole, as
does everything when inbound auth or auto-review is configured. Every target logs `target <who>/<model>
backend=<b> via=native|rust(<reason>)`; `GET /glue/stats` counts them per backend and reason, so a cutover is
verified from the log. Rollback of one backend = drop it from `CCP_GLUE_NATIVE`. The three CLIProxyAPI internals it relies on are listed at the top of `glue/cpa.go`;
startup fails if they break. CLIProxyAPI still makes two version lookups at start (antigravity, Grok CLI on npm).
OpenAI-vendor errors from CLIProxyAPI are mapped like Rust's `vendor_error` (401/402/403/429 = 429 with retry-after);
its masked `api_key=` in upstream-failure warnings is replaced by a logrus hook.
Build and test: `cd glue && go vet ./... && go test ./...` (CI job `glue`). Delete Rust code only after a backend's cutover.

## The constraint that drives everything

**No paid API keys.** Every backend runs on a login that already exists: the
Claude Code subscription, the Codex CLI login, `cursor-agent login`, a
signed-in Google account. Before adding a backend, check it can work without a
per-token-billed key — if it cannot, it does not belong here. The owner explicitly authorized
Moonshot Open Platform API-key use for Kimi on 2026-11-19, a Z.ai API key for GLM (`zai`) on 2026-11-24, and a
MiniMax Coding Plan key (`minimax`) on 2026-12-08, a DeepSeek API key (`deepseek`) and a second Z.ai key on 2026-12-10;
these are the only vendor-key exceptions. On 2026-12-11 the owner authorized the free-tier API keys of the providers in the OpenAI vendor table (`src/providers/openai_vendors/`, trap 19): he asked to sign up with every provider that still has a free API. Paid keys stay out.
On 2026-11-23 the owner also authorized one Anthropic Console API key as a pool member tried before
the subscriptions; the proxy's own monthly budget stops it before Anthropic does (quota fallback paragraph).

**Never spawn a vendor CLI per request (owner's rule, 2026-12-10).** A backend reuses the CLI's
stored login and calls the vendor's API itself, the way `codex` reads `~/.codex/auth.json`. Cursor
goes through the `cursor` backend, which borrows `cursor-agent`'s token
(`~/.config/cursor/auth.json`, or the macOS Keychain), else the Grok Build CLI's Cursor session
(`~/.grok/auth.json`, read-only), and speaks Cursor's API. It never goes
through `cursor-cli`, which starts a `cursor-agent` process for every request. Do not route,
list, tier or chain a Cursor model to `cursor-cli`, and do not add a new backend that shells out
to a CLI. The only exception is `agy`: Google's terms forbid replaying the Antigravity login
(`agy-api`, root trap 18), so the headless `agy` CLI is the permitted last fallback.

## Architecture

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
   configured chain. `agy-api` is in no default chain or tier.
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

## Working on it

```sh
cargo build && cargo test
cargo fmt --check && cargo clippy --all-targets
```

A server instance may already be running on `:18765` and be in active use —
check `lsof -nP -iTCP:18765` before starting one, and use a different port
(`PORT=18999 cargo run -- serve`) rather than stopping it.

Unit tests did not catch any of the traps above; all four came out of running
the binary against the real CLI. Exercise both new backends end to end before
calling a change to them done. The gemini path can be driven deterministically
by pointing `CCP_GEMINI_BASE_URL` at any OpenAI-compatible mock.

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

Model access differs across Claude accounts: `fallback.on.model_unavailable` defaults to true and
tries the same requested model on the next account after a 404. A model rejection never disables
that account or creates a cooldown; quota/auth errors take precedence over model-not-found errors.
`cursor-cli` is not registered: nothing lists it, and `/v1/models` lists every `AvailableModels` variant as
`cursor:<legacySlug>`. A saved `cursor-cli[-ask|-plan|-agent][:<id>]` pick routes to the `cursor` backend. Ask/plan return 400 because read-only tool enforcement cannot be preserved;
`-agent` needs `CCP_CURSOR_CLI_ALLOW_WRITE`, and bare/auto resolves to `default` without a warm catalogue. The legacy `cursor-agent`
id remains a Cursor API alias. History: `docs/devlog/claude_20261028-model-access-and-cursor-cli.md` (plain path).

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

The main client profile links every `~/.claude` entry except `NEVER_SHARED` (`share_user_config`, the same
items cswap's share-all linked; no claude-swap import; profile history merges only while no session runs
in it, a duplicate transcript is set aside, and a sharing error is printed, never fatal) and mirrors `~/.claude.json` preferences, `mcpServers`
included (`update_account_metadata`; account caches stay per profile); hooks run.
See `docs/devlog/claude_20261019-launcher-shares-user-config.md` (plain path).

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
`"traffic_db"` in the `--serve` accounts file turns on `scripts/account_traffic.py` (every flow, sender
metadata, no credentials; read with `scripts/claude-traffic`; `"traffic_days"` prunes). See
`docs/devlog/claude_20261027-traffic-database.md` (plain path).
⚠️ **Nothing in a mitmproxy hook may touch the disk, a subprocess or the network**: every hook of every addon
runs on ONE event loop shared by every connection of every account. `account_traffic.py` hooks only copy
plain data into a bounded queue; its writer thread owns SQLite and drops rows when behind. Retention advances
one 256-row rowid batch per flow or idle tick, with fixed sweep cutoff/upper bounds and autocommit
between batches; never scan whole retention tables before recording the first flow. Writing inline
stalled Remote Control for every machine once the DB reached 18 GB
(`docs/devlog/claude_20261112-traffic-writer-off-event-loop.md`, plain path). Each writer job is ONE
transaction on a `synchronous=NORMAL` connection: autocommit with the default FULL fsynced every blob upsert
(~76 per flow), and on ftower's VM disk the writer fell to 0.17 flows/s and dropped most flows (2026-12-15).
`/metrics` exposes `cc_proxy_recorder_newest_flow_timestamp_seconds`, `_queued`, `_dropped_total` and
`cc_proxy_traffic_wal_bytes`; `cc_proxy_recorder_up` stays 1 while the recorder drops.
The alerts on them (lagging, dropping, WAL and database size) live outside this repo, in the owner's homelab repo:
`sites/ruh1/pve3/prometheus-rules/cc-proxy-alerts.rules.yml`. Renaming a metric breaks them.
Each model-call row also stores `input_tokens` (cache writes included)/`cache_read_tokens`/`output_tokens`/`cache_write_tokens`/`cache_write_1h_tokens` from the reply (parser:
`account_providers.reply_tokens`; NULL = the reply reported none, never zero). `claude-traffic backfill-tokens`
fills older rows. `account_providers.reply_stop` records only structured `stop_reason` and, for refusals, `stop_details.category`;
the dashboard surfaces HTTP 200 safeguards without changing routing. Legacy or mixed-history refusal totals are NULL (unknown),
never an undercount or zero. Rows also keep `first_byte` (reply headers) and `first_token` (first streamed `content_block_delta`); open client connections and in-flight model calls stay in memory and the writer thread copies them into the one-row `live` table every 5 s. `scripts/account_metrics.py` serves Prometheus `/metrics` from the same read-only database on the dashboard's private listener (no extra service or dependency). Counters/histograms are process-local: bootstrap the last 15 minutes, then consume new `flows.rowid` values, never sliding-window counters. Restart the UI exporter after replacing/emptying/vacuuming its database; it cannot infer reused rowids. Labels are capped at 256 account/model pairs plus `other/other`, no session/address labels; use `histogram_quantile` for TTFT and output-speed p50/p95. A stale live snapshot omits live gauges and sets `cc_proxy_recorder_up` to 0. The Accounts view's numbers (subscription usage %, ceilings, budgets, month spend, vendor quota) are gauges read from the dashboard's own `state_part` cache (at most `METRICS_CACHE_S` old); a scrape never waits for or adds a second reader of them. Live load, speed, error/fallback/cache-hit rates and per-account/per-model breakdowns are read in Grafana from these metrics (the dashboard `cc-proxy`, uid `cc-proxy`, kept in the homelab repo as `grafana/cc-proxy.json`); the dashboard's own Overview and Insights views were removed for it. Grafana cannot show per-machine, per-session or per-API-key totals (no such labels, on purpose), so the Usage view stays. `scripts/account_insights.py` keeps only the shared pieces: `account_of`/`model_of`, `live_snapshot` and `speeds()`. Delivery rates are not verified backend generation speeds. No samples or a stale `live` row is unknown, never zero. The dashboard's Models view lists every id the router serves (from `/api/state` providers). The launcher's
`served_models()` adds the same non-Claude ids to the `/model` picker at launch (rows from `served_rows()`).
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
`serve()` turns SIGTERM into its cleanup, so stopping the launcher stops the router and mitmdump.
Packaging: `pyproject.toml` ships `scripts/` inside the `cc-proxy` wheel; `python/cc_proxy/cli.py` downloads the
router from the release matching the package version, so bump `pyproject.toml` and `Cargo.toml` together.
`Dockerfile` and `compose.yaml` run `--serve`. See `docs/devlog/claude_20261027-cc-proxy-packaging.md` (plain path).
Run tests as CI does with an empty `HOME`: tests that read the machine's Codex login pass locally and fail in CI.
The cold-catalog fallback test runs in an isolated subprocess because its temporary Codex environment must not redirect catalog requests from concurrent integration tests.
The Nix-pinned compiler still needs atomic `fetch_update`; keep its deprecation allowance scoped to `next_monotonic_nonzero` so both Nix and current stable CI compile.
Clients: `scripts/claude-accounts` reads `via` (tried in order by `reach()`, wstunnel `tunnel` entries) and `via_ca`
from the accounts file; profiles are cached a day in `<state>/profiles.json`. Run Python tests with `uv run --no-project`.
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
the reader's explicit confirmation, never because an email is stored). **The `agy` and `agy-api` cards are not one
card copied**: `agy-api` can be pointed at another session (`CCP_AGY_API_TOKEN_FILE`, `agyApi.tokenFile`), so each
is read for its own backend's file (`agy_token_path()`, `agy_api_token_path()`), resolved as the router resolves
it (`_router_setting`: trimmed, a blank value falls through to config.json, no XDG on macOS).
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
cswap slots may hold `claude setup-token`s (no `expiresAt`, no refresh, inference scope only): `slot_token()` uses them
as-is for both the active login and backup slots (in grants mode they live in the table instead); they cannot answer usage/profile, so the dashboard reads their usage
from recorded reply headers. Active/backup parity and the overnight fallback diagnosis are recorded in
`docs/devlog/claude_20261029-overnight-fallback-forensics.md` (plain path).

Self-hosted native Remote Control is an optional launcher route to HQ. `--serve` takes
`--remote-control-backend` too, so every `--via` client's native session reaches the hub; the
routed-session map persists in the proxy state dir. The launcher sets
`ANTHROPIC_CUSTOM_MODEL_OPTION` (default `sol[1m]`) because a proxied session counts as
first-party and Remote Control `set_model` otherwise rejects non-catalog ids. The launcher sets
`CLAUDE_CODE_MAX_CONTEXT_TOKENS=1000000` so bare custom model names also use 1M in new processes.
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
API keys: `account_ui.py` issues `ccp-` keys (`api_keys` holds name, id, prefix and SHA-256, never the key).
`account_inject.api_key()` swaps a matching key for the accounts file's `main` placeholder, so it uses the normal
pool; an unknown `ccp-` key is refused locally. `--serve --api-port` adds mitmproxy's built-in reverse mode for
plain `ANTHROPIC_BASE_URL` clients. See `docs/devlog/claude_20261104-api-keys.md` (plain path).
