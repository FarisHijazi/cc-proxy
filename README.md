# cc-proxy

[![crates.io](https://img.shields.io/crates/v/claude-codex.svg)](https://crates.io/crates/claude-codex)
[![CI](https://github.com/FarisHijazi/cc-proxy/actions/workflows/ci.yml/badge.svg)](https://github.com/FarisHijazi/cc-proxy/actions/workflows/ci.yml)

Use Claude Code with your **Claude subscription and your ChatGPT (Codex)
subscription at the same time**, and switch between them mid-conversation.

<img src="https://github.com/fcakyon/claude-code-with-codex/releases/download/v0.3.0/claude-codex-demo.gif" alt="Claude Code running through the proxy" />

It runs as a tiny local proxy. Claude Code already speaks the Anthropic API, so
the proxy sits in front of it and sends each request to the right place based on
the model name:

- Ask for a **Claude** model and it uses your **Claude subscription** (the login
  Claude Code already has). Nothing is translated and no API key is needed.
- Ask for a **Codex model** such as **`gpt-6.1-sol`** and it uses your
  **ChatGPT subscription** through the Codex login.

So you can keep Opus on your Claude plan for hard work and run the fast slot on
your ChatGPT plan, in the same session, and flip between them whenever you want.

[Quickstart](#quickstart) · [Switching models](#switching-models) ·
[How it works](#how-it-works) · [Configuration](#configuration) ·
[Other backends](#other-backends) · [Limitations](#limitations)

## What you need

- **Claude Code** installed and signed in with a **Claude Pro or Max** plan.
- A **ChatGPT Plus, Pro, or Team** plan and the **Codex CLI** signed in.
- **Rust** only if you install from crates.io or source. The prebuilt binary needs nothing.

## Install the account proxy (`cc-proxy`)

One line, nothing to clone. You need [uv](https://docs.astral.sh/uv/):

```sh
uvx --from git+https://github.com/FarisHijazi/cc-proxy cc-proxy --help
```

To keep it as a command on your PATH instead:

```sh
uv tool install git+https://github.com/FarisHijazi/cc-proxy
```

This installs `cc-proxy` (the launcher) and `cc-proxy-traffic` (the traffic reader).
The first `--serve` run downloads the prebuilt `claude-codex` router for your platform
from this repo's release and checks its checksum. A `claude-codex` already on your PATH
is used instead.

### Run the server

Run it on the machine that holds the Claude logins. Add each login with `cswap add`
from [claude-swap](https://github.com/FarisHijazi/claude-swap), then list them in
`~/.config/claude-codex/accounts.json`:

```json
{
  "main": "user@example.com",
  "accounts": {"user@example.com": 1, "other@example.com": 2},
  "traffic_db": "~/.local/state/claude-codex/traffic.sqlite3",
  "traffic_days": 30
}
```

```sh
cc-proxy --serve --listen-host "$(tailscale ip -4)" --port 18790 \
  --accounts-file ~/.config/claude-codex/accounts.json
```

The proxy has no authentication of its own. Bind it only to a private address, such
as a tailnet IP. Clients need its CA certificate, which it writes to
`~/.local/state/claude-codex/account-router/accounts/<main>/ca/mitmproxy-ca-cert.pem`.

### Run the server as a service

Linux (systemd user service):

```sh
uv tool install git+https://github.com/FarisHijazi/cc-proxy
mkdir -p ~/.config/systemd/user
cat > ~/.config/systemd/user/cc-proxy.service <<UNIT
[Unit]
Description=cc-proxy account proxy
After=network-online.target

[Service]
ExecStart=%h/.local/bin/cc-proxy --serve --listen-host $(tailscale ip -4) --port 18790 --accounts-file %h/.config/claude-codex/accounts.json
Restart=always
RestartSec=5

[Install]
WantedBy=default.target
UNIT
systemctl --user daemon-reload
systemctl --user enable --now cc-proxy
loginctl enable-linger "$USER"     # keep it running after you log out
journalctl --user -u cc-proxy -f   # follow its log
```

macOS (launchd agent):

```sh
uv tool install git+https://github.com/FarisHijazi/cc-proxy
IP=$(tailscale ip -4 2>/dev/null || /Applications/Tailscale.app/Contents/MacOS/Tailscale ip -4)
cat > ~/Library/LaunchAgents/build.cc-proxy.plist <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>build.cc-proxy</string>
  <key>ProgramArguments</key>
  <array>
    <string>$HOME/.local/bin/cc-proxy</string>
    <string>--serve</string>
    <string>--listen-host</string><string>$IP</string>
    <string>--port</string><string>18790</string>
    <string>--accounts-file</string><string>$HOME/.config/claude-codex/accounts.json</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardErrorPath</key><string>$HOME/Library/Logs/cc-proxy.log</string>
</dict>
</plist>
PLIST
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/build.cc-proxy.plist
tail -f ~/Library/Logs/cc-proxy.log
# to stop and remove it: launchctl bootout "gui/$(id -u)/build.cc-proxy"
```

Docker (Linux host; mounts this machine's logins, see `compose.yaml`):

```sh
git clone https://github.com/FarisHijazi/cc-proxy && cd cc-proxy
CC_PROXY_BIND="$(tailscale ip -4)" docker compose up -d
docker compose logs -f
```

The CA is in the `cc-proxy-state` volume:
`docker compose exec cc-proxy cat /home/app/.local/state/claude-codex/account-router/accounts/<main>/ca/mitmproxy-ca-cert.pem`

### Dashboard

`cc-proxy-ui` serves a dashboard for a running server: each account's live 5-hour and
weekly usage, which account new sessions start on, the fallback order, switching an
account off, how long to keep traffic, and every recorded request with its machine,
user and folder. Run it on the server, next to the proxy:

```sh
cc-proxy-ui --listen-host "$(tailscale ip -4)" --port 18792 \
  --accounts-file ~/.config/claude-codex/accounts.json \
  --proxy "http://$(tailscale ip -4):18790" \
  --proxy-ca ~/.local/state/claude-codex/account-router/accounts/<main>/ca/mitmproxy-ca-cert.pem
```

Open `http://SERVER_TAILNET_IP:18792`. It changes settings by rewriting the accounts
file, keeping the previous one as `accounts.json.before-ui`, and the proxy picks the change
up on its next request. Usage comes through the proxy, so the dashboard never holds a
Claude token. Like the proxy it has no login and shows full conversations, so bind it to
a private address only. To keep it running, use the systemd or launchd snippet above with
this command in place of `cc-proxy --serve`.

### Existing fleet sessions in T3 Code

`scripts/cc-proxy-acp` connects T3 Code's existing **Local ACP command** provider to
the fleet. It lists the sessions already running on every configured HQ node,
offers the conversation text HQ holds, and sends new prompts to the same process.
Disconnecting the adapter detaches its observer and leaves the original process running.
No additional server or per-node deployment is needed.

The script uses the official Python ACP and MCP SDKs, with pinned dependencies
declared inline. Run it with `uv run --script`:

```sh
uv run --script /path/to/cc-proxy/scripts/cc-proxy-acp \
  --mcp-url https://proxy.example.com/mcp \
  --mcp-token-file /path/to/existing-mcp-token \
  --hq-url http://private-hq:8389 \
  --token-file /path/to/existing-hq-token
```

Use a stable installed copy of the script. Configure its **Local ACP command**
entry with executable `uv` and the arguments above, one per row. The maintained
build places the negotiated fleet entry under **Settings → Connections**.
Choose an existing local project for the fleet conversation views and
set the provider configuration's `autoImportProjectId` to its project ID through
T3's settings API. The patched server adds discovered sessions to that project's
sidebar automatically, with a 30-second delay between discovery passes, even with no browser open. It loads history when a
conversation is selected and preserves archived/deleted views. **List sessions**
and **Import** remain available for manual selection.

Fleet is a discovery and connection layer, not a model provider. Existing
conversations show Claude Code or Codex from the native owner, with the observed
model when available. Configure fleet under **Settings → Connections**; it is
excluded from new-session provider selection. Discovery enriches existing
bindings without changing their IDs or activity order; retained history absent
from discovery is enriched when opened. Unsupported controls stay unavailable.
Session connections uses the existing environment selector, including saved
remote servers when the desktop local backend is disabled.

Import binds the existing native session ID; the bridge does not start or resume
another Claude or Codex process. New blank threads cannot launch fleet agents.
Rows include the host, transport and exact tmux session name so sessions sharing a
project title remain distinguishable. Separate provenance paths are not guessed
to be identical.

The selected worker keeps its real workdir, account and tools on its own node.
T3's local project file browser and git controls still belong to the selected T3
project; they do not browse or modify that remote workdir. The bridge supplies
updates from the selected session's existing HQ history. Unidentified token
previews are excluded; large or older history remains bounded by the existing HQ
reader. A recent-history notice appears when the owner reports truncation.

Discovery uses the compact, authenticated MCP list. History and actions use only
the configured private HQ origin. An existing HQ token is sent when configured;
an empty token preserves an HQ that already relies on its private network boundary.
The public MCP always requires its bearer token. Do not make a private HQ public
to use this bridge.

Imported threads start in T3's supervised permission mode. Native tool approvals
and questions retain their original request IDs and revisions. Supported terminal
choices use a question form; complex terminal menus and computer-use dialogs must
be answered in HQ or the original terminal. Stale answers are rejected. A lost
action response reports uncertain delivery and is never retried automatically.
Explicit Stop targets the attached original session, including work started outside
T3. It waits for observed idle; disconnecting only detaches the observer. Native
controls require an explicit decision even when T3 uses a permissive local mode.

The maintained T3 build uses an official nightly with the versioned
external-session patches in [`patches/t3/`](patches/t3/README.md). Upstream supplies
initial history import; the patch adds passive observation, stable native message
identity, external Stop, and native requests already pending before attachment.
The bridge keeps standard ACPv1 synchronous prompt completion. These additions
require explicit client/provider opt-in; older T3 clients can continue a session
but do not provide the full external-session experience.

The eight-patch series' pinned base, build/update procedure and upgrade considerations
are in its README. Actual live evidence and remaining limits are kept separately in the
[fleet acceptance matrix](docs/testing/fleet-e2e-matrix.md). Text prompts are
supported; image/file input and provider/model changes are not fleet operations.

Previously discovered Codex sessions retain read-only native history after
unloading. Reading history never resumes the thread. Sending, interrupting
and approvals remain disabled until the native owner independently loads
that exact UUID; unavailable peers and mismatched identities remain errors.

### Self-hosted T3 sign-in

The maintained T3 build supports Authentik sign-in to the same fleet environment
from desktop browsers and iPhone Safari, including **Add to Home Screen**. Each
device renews its own session; users do not copy pairing codes, tokens, or QR links.
This path uses the existing T3 service and Authentik, without Clerk or T3 Connect.

The native desktop/mobile sign-in flow requires a matching custom app build.
Installing the server patch alone does not add it to the stock apps; Safari is
the iPhone path that needs no custom app. Configuration, ingress boundaries and
upgrade instructions are in [Self-hosted T3 authentication](docs/self-hosted-t3-auth.md).
Deployment acceptance remains recorded in the [fleet test matrix](docs/testing/fleet-e2e-matrix.md).

### Fleet MCP for Claude.ai

Add `--mcp-upstream http://127.0.0.1:8392` to the existing `cc-proxy-ui` command to
expose an existing authenticated HQ MCP through this same listener at `/mcp`.
It remains one MCP server. HQ owns node discovery, session identity, history and
guarded input; cc-proxy forwards the MCP transport and authentication challenge.
Sessions launched through `claude-accounts` remain discoverable by the configured
HQ fleet and native Remote Control integration. No per-node MCP process is needed.

Configure the HQ adapter's `CC_TMUX_MCP_PUBLIC_URL` as the cc-proxy public origin
(for example `https://proxy.example.com`). Reuse the existing Cloudflare Tunnel and
reverse proxy. Route exactly `/mcp`, `/mcp/`, `/.well-known/oauth-protected-resource`,
`/.well-known/oauth-protected-resource/mcp` and `/.well-known/oauth-authorization-server`
to the dashboard listener without
an interactive forward-auth redirect: the MCP upstream itself validates Authentik
OAuth JWTs and its owner allowlist. Preserve SSO on every dashboard/API path.
Keep the adapter's existing static bearer authentication for already configured
machine clients; anonymous calls must return 401 with `WWW-Authenticate` metadata.

In Claude.ai's custom connector settings, enter `https://proxy.example.com/mcp`,
choose your own OAuth client, and use the existing Authentik application's public
client ID. Sign in with an identity on that application's allowlist. The issuer must
permit Claude's `https://claude.ai/api/mcp/auth_callback` callback. Never put a bearer
token in a URL. A working connection should list sessions, read their messages and
send through the same HQ action path used by the dashboard. The existing HQ MCP URL
can stay routed through the same cc-proxy listener for machine-client compatibility.

The relay forwards caller bearer tokens without adding credentials, does not forward
dashboard cookies, and never retries actions. It streams SSE as it arrives. Omitting
`--mcp-upstream` leaves these routes disabled. Configure a fixed upstream origin;
caller-selected upstreams and redirects are not followed. Authorization discovery's
redirect is passed to the client so it can fetch the issuer's metadata directly.

The sidebar separates Overview, Accounts, Routing, Models, Sessions, and Requests.
It uses locally bundled Pico CSS, with no frontend build or CDN requirement. The mobile menu
keeps the same views available. Models edits the equivalent-model groups used by fallback
and session-provider selection. Unsaved edits survive refresh and rejected saves.

`fallback.tiers` stores an ordered list of groups with `name`, `match`, and `models`.
A key equal to the whole model ID takes precedence over a family key contained in its name.
The first matching group supplies destinations for `anthropic`, `codex`, and `cursor`.
Missing destinations skip that equivalent. Nonempty custom groups replace all built-ins;
Reset removes the override. The router publishes its defaults in `/v1/models`, rather than
the dashboard keeping another list. If defaults are unavailable, the editor says so.
Claude destinations need full upstream `claude-*` IDs without `[1m]`; Codex destinations
also accept aliases such as `sol`. These destination IDs do not change the client's context budget.
Defining a Cursor equivalent does not add Cursor to a fallback chain. Cursor is excluded
from the built-in defaults and remains available only through explicit selection or configuration.

The Sessions section lists recent Claude Code sessions observed in recorded
inference traffic, separately from requests. It shows their machine, folder,
requested model and last serving account/model; traffic is not proof that a
session's process is still running. Force model overrides that session's next
request at the proxy, without restarting it or changing the client's `/model`
setting. Clear restores the model the client requests. An exact-model input
accepts unlisted models too. The override applies to every request carrying that
session ID, including background calls; it does not change the client's context
window or compaction settings.

Accounts and providers are stacked vertically. Claude accounts have drag handles
and up/down buttons; cross-provider order stays in each model family's failover
chain. Provider cards show recorded calls and reported tokens over 24 hours.
Token totals decode at most the latest 2,000 replies, with a visible cap notice.
Cursor CLI quota is read from the same read-only DashboardService calls as its
`/usage` screen; included USD spend, named-model/API and Auto percentages remain
separate measures. Codex quota is read from ChatGPT's usage endpoint, the one the
Codex CLI's `/status` uses, with the dashboard host's Codex login; it shows each
plan window (for example 5-hour and weekly) as a percentage with its reset time.
Both readers use the CLI's own token read-only (Cursor's macOS Keychain entry or
its Linux auth file; `$CODEX_HOME/auth.json`) and never refresh or write it.
Other remaining quotas are labeled unknown when not reported. Recorded traffic
refreshes at most once a minute, vendor quota once every five minutes, with
source and snapshot time shown. A forced session older than the recent list
still shows its last activity.

Overrides live in the same accounts file under `session_models`. The dashboard's
`POST /api/config` treats this field as a per-session patch: a model sets an
override, and `null` clears that session only. Other sessions and settings remain
unchanged. A changed model on a thread delta negotiates a full-history resend
rather than sending incomplete context to a different model.

### Connect a client

On every machine that runs Claude Code, save the server's CA and list the server in
`~/.config/claude-codex/accounts.json`:

```json
{
  "main": "user@example.com",
  "accounts": {"user@example.com": 1, "other@example.com": 2},
  "via": [
    "http://SERVER_TAILNET_IP:18790",
    {"tunnel": "wss://proxy.example.com", "target": "SERVER_TAILNET_IP:18790",
     "headers_file": "~/.config/claude-codex/proxy-gate.headers"}
  ],
  "via_ca": "~/.config/claude-codex/server-ca.pem"
}
```

```sh
uvx --from git+https://github.com/FarisHijazi/cc-proxy claude-accounts -- --resume
```

Everything after `--` goes to `claude`. `claude-accounts` tries each `via` entry in order
with a short TCP connect. A `tunnel` entry starts a [wstunnel](https://github.com/erebe/wstunnel)
client for this session only, for when the tailnet is not reachable, and stops it when
Claude exits. Leave it out if you only use the tailnet. Account profiles are cached for a
day, so a launch takes well under a second. The client's `main` decides which login
claude.ai sees for artifacts and Remote Control.

### API keys for other apps

Any tool that speaks the Anthropic API can use the account pool, and its failover, with a key
that the proxy issues. Start `--serve` with `--api-port 18793`. That port is mitmproxy's own
reverse mode for `https://api.anthropic.com`, so no proxy setting or CA is needed. Create a key
in the dashboard's **API keys** view. The key is shown once, and the accounts file keeps only
its SHA-256. Then:

```sh
export ANTHROPIC_BASE_URL=http://SERVER_TAILNET_IP:18793
export ANTHROPIC_API_KEY=ccp-...
```

A `ccp-` key in `x-api-key` or `Authorization: Bearer` becomes the accounts file's `main`
account, then walks the same pool as a Claude Code session. An unknown or revoked key gets a
401 from the proxy, and nothing is sent upstream. Any other key, such as a real `sk-ant-` key,
passes through unchanged. Pass `--api-base http://SERVER_TAILNET_IP:18793` to `account_ui.py`
to print the two lines above next to a new key. The port has no TLS, so keep it on the tailnet,
like the proxy port.

## Quickstart

**1. Install `claude-codex`** using a prebuilt binary:

Prebuilt binary, no Rust needed (macOS and Linux):

```sh
curl -fsSL https://raw.githubusercontent.com/fcakyon/claude-code-with-codex/main/scripts/install.sh | bash
```

Or install from crates.io if you have Rust:

```sh
cargo install claude-codex --locked
```

**2. Check your Codex CLI login:**

```sh
claude-codex codex auth status
```

Run `codex login` first if no valid account is found.

**3. Point Claude Code at the router** in `~/.claude/settings.json`:

```json
{
  "env": {
    "ANTHROPIC_BASE_URL": "http://localhost:18765"
  }
}
```

**4. Start the router** and leave it running:

```sh
claude-codex serve
```

**5. Restart Claude Code.**

Claude Code now discovers the models exposed by the router. Switch directly:

```text
/model gpt-6.1-sol[1m]
/model claude-opus-5
```

The `[1m]` suffix enables Claude Code's larger-context mode. The router removes
the suffix before sending the model name to Codex.

## Switching models

- **Inside Claude Code.** Run `/model gpt-6.1-sol[1m]` for Codex or
  `/model claude-opus-5` for Claude.
- **For one new session.** Set `ANTHROPIC_MODEL` when launching Claude Code.
- **List what is available.** `claude-codex models`.

The Codex catalog includes `gpt-6.1-sol`, `gpt-6-astra`, `gpt-6-sol`, and
`gpt-6-luna`, plus the existing model IDs. Each has a `-fast` alias for Priority
service tier. Upstream account access still determines whether a request succeeds.

Sessions launched with `scripts/claude-account-router` default custom models to a
1,000,000-token context window, so `/model gpt-6.1-sol` needs no `[1m]` suffix.
This is a client setting, not a separate upstream model. Existing sessions keep
their launch environment; use `[1m]` there or start a new launcher process.
The launcher adds `astra[1m]`, `sol[1m]`, `luna[1m]`, `terra[1m]`, and native
Claude family rows to `modelPicker`, preserving your existing rows and settings.
At launch it also asks the router for `/v1/models` and adds every non-Claude id,
so a new backend model appears in `/model` at the next launch. cursor-agent's
per-effort `cursor-cli:*` variants are left out; the dashboard's Models page lists
every id, those included.
Its default custom option is `sol[1m]`. An explicit `--model` gets `[1m]` unless
it already has a context suffix. This is client budgeting only. It does not
increase or guarantee the upstream model's context window.

The short Codex aliases select the highest numeric version in their family
from the shared catalog. For example, `astra` selects `gpt-6-astra` until discovery
reports a newer available Astra version. Explicit versioned IDs stay pinned;
`astra-fast` selects the same latest model with Priority service tier.
`opus`, `sonnet`, `haiku`, and `fable` retain native Claude routing.

Family requests and model listings refresh Codex discovery on demand at most
once every 300 seconds. Discovery uses `GET /models?client_version=0.165.0` beside
the configured Codex Responses endpoint, with a three-second timeout and the
CLI's existing access token. It never refreshes or writes credentials.
If discovery fails, the catalog retains its last successful result and reads
`$CODEX_HOME/models_cache.json` or `~/.codex/models_cache.json` as a fallback.
CLI caches with an opaque provider/account identity are not assumed to match
this reader. Observed credential replacement invalidates the memory catalog and
prevents reuse of its old CLI fallback. The compatibility baseline remains
available. Hidden or non-API discovery rows are excluded. Existing explicit
baseline IDs need no discovery request. Async requests await a shared refresh
without blocking Tokio timers or health checks.

Switching providers keeps public answers and supported tool history. Private
reasoning is never injected as ordinary assistant text: another provider's
thinking is dropped. Native continuation is replayed only in its own backend's
reasoning channel when its proxy marker matches. Genuine signed/redacted Claude
thinking stays byte-exact on the Anthropic path. Unsupported document, audio,
video, unknown content, and unsupported images return explicit translation
errors rather than silently disappearing. Cursor CLI is text-only and owns its
own tools; it does not return Claude Code tool calls.

## Usage and account selection

Native `/usage` uses the same account as Claude inference, selected by
`--main-account` or the accounts file's `main`. It does not follow
`--remote-control-account`. To keep phone control on one account while using
another subscription for inference, configure the existing split explicitly:

```json
{
  "main": "inference",
  "remote_control": "controller",
  "accounts": { "inference": 1, "controller": 2 }
}
```

`/usage` shows the inference account's actual limits, not an average across
accounts or another provider's remaining quota.

### Automatic quota fallback (`--serve` / `--via`)

When a request gets a 429 for quota, or a Claude account rejects its credential
with 401, the shared proxy tries the next option before any output reaches Claude
Code. Running sessions keep working without a relaunch or `cswap switch`.
If an account answers 404 because its plan does not offer the requested Claude
model, the proxy tries that same model on the next account too. This is enabled
by default; `fallback.on.model_unavailable: false` or the dashboard toggle disables
it. A model rejection does not disable that account or start a cooldown, so newly
granted access works immediately. If another account is rate-limited or needs
fresh credentials, that failure takes precedence over a model-not-found response.
Credential storage and refresh still use `claude-swap`; request selection does not.
An empty Claude account pool does not block Codex or Cursor inference:

| Requested | Tries, in order |
| --- | --- |
| A Claude model | each Claude account in the accounts file, then the Codex model of the same tier |
| A Codex model | Codex, then the Claude model of the same tier on each account |

The accounts file can choose which account a session starts on. The proxy
reloads it on the next request:

```json
"balance": {"strategy": "prefer", "prefer": "personal"}
```

`session` (the default) starts on the session's own account. `prefer` starts every
session on one main account. `round-robin` and `least-sessions` spread new
sessions. Every strategy keeps a session on its account; individual requests
are never rotated, because prompt caches are per account.

To make one machine always start on its own main account, whatever the proxy
prefers, set `"pin_main": true` in that machine's accounts file. Its sessions
still fall back to the other accounts when the main one runs out.

Name accounts by their email, so it is obvious which login is which. Aliases may
use letters, digits, `.`, `@`, `_` and `-`. To rename an alias without breaking
sessions that are already running, map the old name in the proxy's accounts file;
those sessions keep sending it:

```json
"accounts": {"user@example.com": 1},
"renamed": {"personal": "user@example.com"}
```

| Tier | Claude | Codex | Cursor |
| --- | --- | --- | --- |
| Opus | `claude-opus-5-5` | `gpt-6.1-sol` | `cursor:claude-opus-5` |
| Fable | `claude-fable-5-1` | `gpt-6-astra` | `cursor:claude-fable-5` |
| Sonnet, Haiku | `claude-sonnet-5-5` | `gpt-6-luna` | `cursor:claude-sonnet-5` |

The session's own account is tried first, then the rest in accounts-file order.
An exhausted account is skipped until the reset time Anthropic reports. Adding an
alias to the accounts file takes effect on the next request. Cursor uses the
`cursor-agent` login on the proxy host.

Anthropic's safeguards sometimes decline a request with a 200 reply that stops on
`refusal` before any content. To rerun such a request on other models, list them
in order (absent or empty: the refusal reaches Claude Code unchanged):

```json
"fallback": {"on_refusal": ["glm-5.4", "kimi-k3.1-pro"]}
```

Only a refusal from a Claude account or Console key with no content yet is rerouted;
one after output passes through. The prompt is never changed and never resent to the
refusing model. The refusing account is not cooled down, `x-claude-codex-served-by`
names the model that answered, and if every listed model fails the original refusal
is returned. It is API-only (the dashboard keeps it across its own failover edits).

### Chaining proxies (`--serve --via`)

Server mode keeps its CA and Remote Control session map directly under
`--state-dir`, independent of the main account alias. Client mode keeps its
account-specific directories. When upgrading an existing server, preserve its
original trusted `ca/` directory and session map at the state root before
restarting; do not generate a new CA or redistribute trust to clients to fix
an account rename. See the [migration record](docs/devlog/claude_20261027-stable-server-ca-and-emudhra.md).

A `--serve` proxy can use another `--serve` proxy as its backend. It swaps in the
logins it holds itself, and passes every other alias on, still a placeholder, to
the next proxy, which swaps it there:

```sh
claude-account-router --serve --port 18790 --accounts-file accounts.json \
  --via http://next-proxy:18790 --via-ca next-proxy-ca.pem
```

All of this proxy's Anthropic traffic, including the Chrome bridge, goes through
the next proxy. Each hop runs its own quota fallback over the accounts it holds.
An alias that no hop holds gets a 401 from the last hop.

### Recording all traffic (`--serve`)

Set `"traffic_db": "/path/traffic.sqlite3"` in the `--serve` proxy's accounts file
and it records every request, reply and Chrome-bridge message in SQLite. It takes
effect on the next request, without a restart. Each row of `flows` says when, which
machine, OS user and folder (the launch folder and the session's working directory),
which session and account, the model, the account or backend that served it, and the
status. Model replies also record the structured `stop_reason` and, for a refusal,
`stop_details.category` as `refusal_category`; no reply text is inspected to detect
one. Requests marks an HTTP 200 safeguard refusal and its category. Sessions shows
the latest row's metadata and a refusal count only when every row in its window has
stop metadata: an old or partially migrated database stays unknown, never a false zero.
This visibility does not change routing or fallback. `--via` clients send their machine,
user and folder in headers that the proxy
strips. Clients launched before those headers existed are named by their tailnet IP.

Credential headers and fields are never written. The parts of a conversation that
repeat every turn are stored once, so a busy day is a few hundred MB.
`"traffic_days": 30` keeps 30 days: the recorder deletes older rows itself, at most
once an hour.

```sh
scripts/claude-traffic -n 20          # newest flows
scripts/claude-traffic show FLOW_ID   # one flow, request and reply in full
```

## How it works

Claude Code sends normal Anthropic API requests to the proxy. The proxy reads
the model name and routes:

- **Claude models** are relayed straight to `api.anthropic.com`, untouched,
  reusing the subscription token Claude Code already sends. The request body is
  forwarded as-is so Anthropic's prompt caching keeps working. The proxy stores
  no Claude credentials.
- **Codex models** are translated to the OpenAI Responses API and sent with the
  ChatGPT login from the Codex CLI's `~/.codex/auth.json`. The proxy refreshes
  that token when needed and writes it back so the Codex CLI keeps working.

An unknown model name returns a clear 400 that lists the ids you can use.

## Configuration

Only `ANTHROPIC_BASE_URL` is required in Claude Code's user settings. Restart
Claude Code after changing it so `/model` discovers the router's model list.

| Variable                                   | What it does                                                     |
| ------------------------------------------ | ---------------------------------------------------------------- |
| `ANTHROPIC_BASE_URL`                       | Point Claude Code at the proxy, e.g. `http://localhost:18765`.   |
| `ANTHROPIC_DEFAULT_OPUS_MODEL`             | Optionally remap the Opus alias.                                 |
| `ANTHROPIC_DEFAULT_SONNET_MODEL`           | Optionally remap the Sonnet alias.                               |
| `ANTHROPIC_MODEL`                          | Optionally force one model for the whole session.                |
| `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` | Leave unset for account features; `1` disables feature flags and Remote Control. |

### Pointing one session somewhere else

`~/.claude/settings.json` wins over the process environment, so
`ANTHROPIC_BASE_URL=... claude` silently does nothing once that file sets it —
the session goes to the configured router anyway. To try a second router
without disturbing sessions already running against the first, override the
settings for that one session:

```sh
claude --settings '{"env":{"ANTHROPIC_BASE_URL":"http://localhost:18766"}}'
```

### Keeping account features while routing inference

A custom `ANTHROPIC_BASE_URL` disables Remote Control in current Claude Code,
even with a claude.ai login. Use the optional
[account router launcher](scripts/claude-account-router) to keep the API origin
at Anthropic while forwarding only inference to this router:

```sh
uv tool install mitmproxy==12.2.3
scripts/claude-account-router -- --model gpt-5.6-sol --remote-control --chrome
```

Keep the existing `claude-codex serve` process running. The launcher starts a
separate loopback forward proxy, gives only its Claude process a private CA,
and snapshots the existing login into isolated storage outside `~/.claude`.
It does not edit `~/.claude`, install a system CA, or change system networking.
`/usage`, account requests and Remote Control stay on Anthropic; only exact
`POST /v1/messages` and `/v1/messages/count_tokens` use the model router.

Account features require a full `/login` credential with `user:profile` scope.
`claude setup-token` credentials cannot enable them. To read another profile,
pass `--login-from /path/to/profile`. If your Python environment has
`claude-swap` installed, `python scripts/claude-account-router --cswap-account 1
-- --model gpt-5.6-sol --remote-control --chrome` reads that saved account
without switching the active account.

Refresh tokens are never copied: relaunch after the access token expires to
read the source's current token. Hooks and plugins from the source profile are
not copied. The launcher supports interactive `--remote-control`; Claude's
`remote-control` server subcommand rejects its required CLI settings.
See [implementation and validation](docs/devlog/claude_20261018-account-inference-router.md)
for routing details, tested features and remaining limits.

### Relaying account endpoints through the router

The router now sends every unclaimed endpoint to `api.anthropic.com`, using the
caller's account credentials. This includes usage, OAuth/account APIs, session
events, files and artifact APIs, plus future account routes. Requests retain
their method, path, query and body; the relay supports streaming uploads,
downloads, SSE, HTTP trailers, and WebSocket upgrades. Redirects, errors,
compression and repeated response headers pass through unchanged. Proxy-only
credentials and hop-by-hop headers are removed. The upstream origin is fixed;
an incoming Host header cannot select another destination.

Model inference/counting and model discovery retain their existing routes.
Disabled local OpenAI-compatible endpoints remain disabled. Optional inbound
proxy authentication also protects account endpoints.

To send all Anthropic API traffic through a fresh router without restarting a
server already in use, run the launcher with `--start-router`:

```sh
python scripts/claude-account-router --start-router --cswap-account 1 -- \
  --model gpt-5.6-sol --remote-control --chrome
```

This requires `claude-codex` and `mitmdump` on PATH, and a Python environment
with `claude-swap` for the optional account selector. It starts a session-owned
model router on an unused loopback port, routes all `api.anthropic.com` traffic
through it, and stops both child proxies when Claude exits. To use an already
upgraded server, pass `--all-endpoints --router http://localhost:18765` instead.
The default inference-only mode remains compatible with older router versions.

Claude Code still refuses Remote Control for a custom `ANTHROPIC_BASE_URL`;
forwarding endpoints cannot change that client check. The launcher retains the
first-party origin with process-scoped proxy/certificate settings. Full account
login and organization permissions still apply; source refresh grants are never
copied. Codex translation preserves ToolSearch references so deferred native
Chrome and MCP tools remain discoverable. When Claude sends a server-side
message-thread delta to a stateless model backend, the router negotiates a
full-history resend; Anthropic-bound threads continue unchanged. See the
[account relay record](docs/devlog/claude_20261018-account-endpoint-relay.md).

### Multiple accounts, one main login

Choose one main login for Chrome, artifacts, Remote Control, and account features.
Other configured logins remain available to the inference fallback pool:

```sh
python scripts/claude-account-router --start-router \
  --account personal=1 --account work=2 --main-account work -- \
  --model gpt-5.6-sol --remote-control
```

This requires `uv`, plus the launcher dependencies above. Account sources may
also be absolute login directories. To save the selection outside `~/.claude`,
pass `--accounts-file /path/to/accounts.json` containing:

```json
{"main":"work","accounts":{"personal":1,"work":2}}
```

`--main-account personal` overrides that default for a new session. Each main
account gets separate session state. Remote Control belongs to that account;
selecting another browser does not change it. Browsers use only the built-in
Chrome tools. `--via` sessions merge every configured account's reachable browsers into the
native picker by default. A real `/login` on the shared proxy keeps that merged picker after
the upstream bridge accepts the login for a configured account; the login itself is unchanged.
An unavailable account cannot fail discovery when other browsers are reachable. Direct local
snapshots still use main's roster. To explicitly choose just one account for the native picker,
add `--chrome-account personal` before `--`:

```sh
python scripts/claude-account-router --start-router \
  --account personal=1 --account work=2 \
  --main-account work --chrome-account personal -- \
  --model gpt-5.6-sol --remote-control
```

This routes native Chrome's bridge to the selected login while Remote Control
stays on main. The native picker lists only the selected account's browsers.
Both accounts need unexpired full logins. Native CLI permissions and file-upload
preprocessing stay in place. File uploads were not exercised in the live routing test.
The `account-artifacts` MCP tools receive only main's login and list and read its
artifacts. They do not publish or share artifacts between accounts.

Expired secondary logins are reported explicitly. Renew the source login and
relaunch; the launcher never refreshes or switches source credentials.
[Implementation and tests](docs/devlog/claude_20261018-multi-account-tools.md).
[Native Chrome routing and validation](docs/devlog/claude_20261018-native-chrome-account.md).

To use a self-hosted HQ Remote Control backend, add these launcher arguments
before `--`:

```sh
--remote-control-backend http://127.0.0.1:8389 \
--remote-control-key-file /path/to/private/native-key
```

The matching HQ backend requires a separate private registration secret. New
native sessions are registered with HQ, while inference keeps using the model
router and other account features keep their existing routes. Anthropic OAuth
credentials are stripped before forwarding to HQ. These sessions are controlled
in HQ; Claude's hardcoded claude.ai session link is not a usable link to them.
The launcher enables `--remote-control` and keeps login storage isolated.
Plain HTTP is allowed only on loopback; use HTTPS or an SSH tunnel remotely.
With `--via`, `--private-remote-control` (or `TCC_PRIVATE=1`) tells HQ to keep the
session to itself and not mirror it to claude.ai. Without `--via` it is an error, and
`--no-private-remote-control` overrides the variable.
See [implementation and validation](docs/devlog/claude_20261018-hq-native-remote.md).

### Putting the router's models in the `/model` picker

Typing an exact id works without any setup, but the interactive picker only
lists models Claude Code knows about. A `modelPicker` lineup adds them, and
`behavesAs` is what stops the unrecognized-model warning below.

```json
{
  "modelPicker": {
    "replaceBuiltInOptions": false,
    "options": [
      { "model": "gemini-3-pro",   "label": "Gemini 3 Pro",     "description": "Google web session, no API key", "behavesAs": "claude-opus-4-8" },
      { "model": "gemini-3-flash", "label": "Gemini 3 Flash",   "description": "Fast Gemini, no API key",        "behavesAs": "claude-sonnet-5" },
      { "model": "cursor-cli-ask", "label": "Cursor CLI (ask)", "description": "cursor-agent, read-only",        "behavesAs": "claude-sonnet-5" },
      { "model": "composer-2.5",   "label": "Cursor Composer",  "description": "Cursor API via cursor-agent",    "behavesAs": "claude-sonnet-5" },
      { "model": "gpt-5.6-sol",    "label": "GPT-5.6 Sol",      "description": "ChatGPT subscription",           "behavesAs": "claude-opus-4-8" }
    ]
  }
}
```

`replaceBuiltInOptions: false` appends these rows and keeps the Claude ones;
`true` replaces the built-in lineup. `behavesAs` takes a **catalog model id**
(`claude-opus-4-8`, `claude-sonnet-5`), not a family alias — it tells Claude Code
which known model's capabilities and context window to assume.

`modelPicker` is documented as user-or-managed scope, so it belongs in
`~/.claude/settings.json`. Measured, `claude --settings '<file>'` also carries
it, which is how to try a lineup without editing a file every other running
session reads.

Claude Code can also discover models from a gateway's `/v1/models`
(`CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY=1`), and this router serves that
endpoint — but discovery keeps only ids containing `claude` or `anthropic`, so
it will never surface `gemini-*` or `gpt-*`, and of Cursor only the
`cursor-cli:claude-*` ids. For these backends the lineup above is the
mechanism, not discovery.

### Custom-model context budgeting

Claude Code may warn about a model outside its native catalog. The account launcher
adds stable `[1m]` picker rows and sets `CLAUDE_CODE_MAX_CONTEXT_TOKENS=1000000` for new
processes, including bare custom aliases. Explicit launch selections default to `[1m]`.
The launcher preserves existing custom picker rows and does not invent `behavesAs` metadata.

`[1m]` controls client budgeting, not the upstream model's actual capacity. It is stripped
before provider resolution. An already-running client can explicitly select `astra[1m]`.
A smaller upstream context limit remains smaller regardless of this client hint. The measured
CLI behavior and provider limits are recorded in `docs/devlog/claude_20261029-model-family-aliases.md`.

Added by this fork:

| Variable | What it does |
| --- | --- |
| `CCP_AUTH_TOKEN` | Require this token on inbound `/v1/*` requests. Unset = open (the default). |
| `CCP_AUTH_TOKEN_FILE` | Read that token from a file instead of the environment. |
| `CCP_GEMINI_BASE_URL` | gemini-web-api base URL. Default `http://localhost:8100/v1`. |
| `CCP_GEMINI_API_KEY` | Key for that server, if it is deployed behind its own auth. |
| `CCP_CURSOR_CLI_BINARY` | Path to `cursor-agent`. Default: found on `PATH`, then `~/.local/bin/cursor-agent`. |
| `CCP_CURSOR_CLI_ALLOW_WRITE` | `1` lets `cursor-cli-agent:` edit files. Default off. |
| `CCP_CURSOR_CLI_WORKSPACE` | Pin `cursor-agent` to one directory. Default: follow the caller's cwd. |
| `CCP_CURSOR_CLI_TIMEOUT_SECS` | Kill a run after this long. Default `900`. |
| `CCP_CURSOR_CLI_DEFAULT_MODEL` | Model for bare `cursor-cli`. Default `auto`. |
| `CCP_AGY_BINARY` | Path to `agy`. Default: found on `PATH`, then `~/.local/bin/agy`. |
| `CCP_AGY_ALLOW_WRITE` | `1` lets `agy-agent:` edit files and run commands. Default off. |
| `CCP_AGY_WORKSPACE` | Pin `agy` to one directory. Default: follow the caller's cwd. |
| `CCP_AGY_TIMEOUT_SECS` | Kill an `agy` run after this long. Default `900`. |
| `CCP_AGY_API_TOKEN_FILE` | Path to the `agy` CLI's stored login, read by `agy-api`. Default `~/.gemini/antigravity-cli/antigravity-oauth-token`. |
| `CCP_AGY_API_BASE_URL` | Antigravity Cloud Code endpoint for `agy-api`. Default `https://daily-cloudcode-pa.googleapis.com`. |
| `CCP_AGY_API_TOKEN_URL` | Token endpoint used to refresh that login. Default `https://oauth2.googleapis.com/token`. |
| `CCP_AGY_API_CLIENT_ID`, `CCP_AGY_API_CLIENT_SECRET` | The OAuth client `agy-api` refreshes the session with. Nothing is built in: take both values from your own Antigravity install. Until both are set, `agy-api` is unavailable. |
| `CCP_AGY_API_USER_AGENT` | `User-Agent` sent to Cloud Code. It must contain `antigravity`. |
| `CCP_AGY_API_LIST` | `1` lists the `agy-api` models. Off by default: Cloud Code refuses Claude Code's own system prompt unless `CCP_AGY_API_SYSTEM_AS_USER` is on. The ids still route when asked for by name. |
| `CCP_AGY_API_SYSTEM_AS_USER` | `1` sends the client's system prompt as the first part of the first user turn instead of `systemInstruction`, where Cloud Code refuses Claude Code's prompt with a 429. Off by default. It applies to every client of this backend; turning it on is your call against Antigravity's terms. |
| `CCP_CURSOR_MESSAGES_BASE_URL` | Optional loopback Anthropic Messages broker for exact `cursor:<catalog-id>` models. Unset keeps the legacy Cursor path. |
| `CCP_CURSOR_MESSAGES_API_KEY` | Local broker key sent only to that loopback broker. It is not a Cursor or paid vendor key. |

The same settings can live in `config.json` under `auth`, `gemini`,
`cursorCli`, and `agy` (`binary`, `allowWrite`, `workspace`, `timeoutSecs`),
and `agyApi` (`tokenFile`, `baseUrl`, `tokenUrl`, `clientId`, `clientSecret`,
`userAgent`, `list`, `systemAsUser`).

Do not set `ANTHROPIC_AUTH_TOKEN` or `ANTHROPIC_API_KEY`. Either one overrides
the Claude subscription login and the Claude route returns 401.

The proxy listens on `127.0.0.1:18765` by default. Change it with
`PORT=11435 claude-codex serve`, and match `ANTHROPIC_BASE_URL`.

Alias remapping is optional. For example,
`ANTHROPIC_DEFAULT_SONNET_MODEL=gpt-5.6-terra` makes `/model sonnet` use Codex.

## Only what you can actually use is listed

Every backend is probed before its models are offered, so `/model` and the
unknown-model error show what this machine can serve rather than everything the
binary knows how to serve. The probe is cheap and local — a credential file, a
binary on `PATH`, a socket that accepts a connection — and runs only when models
are listed, never on the request path.

| backend | offered when |
| --- | --- |
| `anthropic` | always — Claude Code forwards its own subscription credentials |
| `codex` | the Codex CLI has written `~/.codex/auth.json` |
| `cursor` | signed in through this proxy, **or** `cursor-agent` is signed in |
| `cursor-cli` | the `cursor-agent` binary is on `PATH` or at `~/.local/bin/cursor-agent` |
| `agy` | the `agy` binary is on `PATH` or at `~/.local/bin/agy` |
| `agy-api` | `CCP_AGY_API_LIST=1` and the `agy` CLI's stored login file exists (`CCP_AGY_API_TOKEN_FILE`) |
| `gemini` | something is listening at `gemini.baseUrl` |
| `kimi`, `grok` | signed in through this proxy |
| `zai`, `minimax` | an API key is in `<config dir>/zai/api_key` or `<config dir>/minimax/api_key` |

Routing stays permissive: an id that is hidden still routes if you ask for it by
name, so signing into a backend takes effect without restarting the proxy. The
unknown-model error names what is missing and how to get it, rather than letting
a signed-out backend look like one that was never built.

`CCP_SHOW_ALL_MODELS=1` lists everything regardless — useful for seeing what
exists before signing in.

### Cursor without a second login

The `cursor` backend prefers its own `claude-codex cursor login`, and otherwise
borrows the access token `cursor-agent` is already holding (macOS Keychain,
service `cursor-access-token`). Borrowed, never copied: the CLI refreshes that
token on its own schedule, so reading it fresh each time keeps the two in step,
and `cursor-agent logout` takes this backend with it.

That means one `cursor-agent login` lights up **both** Cursor backends — the API
one (`composer-2.5`, `cursor-agent`, …) and the CLI one (`cursor-cli`).

## Subagents on a router model

A subagent runs on whatever its definition names, and Claude Code passes that id
through to the router untouched — so any model the router serves can back one.
Put the id in the frontmatter of a `.claude/agents/*.md` file:

```md
---
name: gemini-reviewer
description: Second-opinion reviewer. Use for reviewing a diff.
model: gemini-3-pro
tools: Read, Grep, Bash
---

Review the diff and report only what is wrong.
```

Claude Code names the subagent in its own telemetry (`agent:custom:gemini-reviewer`
alongside `model: gemini-3-pro`), which is the quickest way to confirm a run went
where you meant. A `gemini-3-pro` subagent drives Claude Code's tools normally —
measured at two tool calls for a read-a-file-and-report task.

The `model:` field takes a full id, not just `sonnet`/`opus`/`haiku`/`inherit`.
The `Agent` tool's own `model` override is a fixed enum and cannot reach these
ids, so an ad-hoc *"spawn a gemini subagent"* with no definition file falls back
to a Claude model — the definition file is what makes it stick.

`scripts/claude-model-picker` generates one general-purpose agent per served
model on a handback-capable backend, Claude models included, in `agents/` beside
the resolved settings file. It updates and prunes only files marked
`via cc-proxy` and preserves and reports hand-written same-name agents.
Cursor, cursor-cli, and agy are excluded: live runs on 2026-11-29 returned no
`SubagentHandback` report from four Cursor API variants or agy, matching the
cursor-cli limitation below. Their models remain available for normal sessions.

**`cursor-cli` does not work as a subagent.** It routes — Claude Code reports
`agent:custom:<name>` against `cursor-cli-ask`, and `cursor-agent --mode ask`
processes do spawn — but no run has ever handed a result back. Three attempts,
two agent shapes (one with `tools: Bash`, one with `tools: []`): each looped
through repeated `cursor-agent` invocations for 8+ minutes and had to be stopped.

The cause is structural, not a routing bug. `cursor-cli` never returns a
`tool_use` block — given a request carrying a `Bash` tool it ignored the tool,
ran the command with its own shell, and replied in prose. A subagent on it can
neither use the tool list it was handed nor be held to the parent's permission
mode, so the parent's agent loop has nothing to drive and never terminates.

Use `cursor-cli` as a model you select for a turn and delegate the whole task
to. Not as a subagent.

## Other backends

The same proxy can also route to **Kimi**, **Grok**, and **Cursor** models, each
with its own login. Run `claude-codex models` to see every id, and
`claude-codex <backend> auth status` to check a login. These backends keep
the behavior of the upstream project this is based on.

This fork adds two more, plus an optional lock on the proxy itself. Both new
backends keep the project's premise: **no API key**. Each one runs on a login
you already have — `cursor-agent login` for one, a signed-in Google account for
the other — the same way the Claude and Codex routes run on your subscriptions.

### Gemini (`gemini-web-api`)

Routes to [gemini-web-api], which exposes the `gemini.google.com` web app as an
OpenAI-compatible API using your logged-in Google account. No API key, no
billing. Chat only — image and video generation are out of scope here.

```sh
# 1. start the gemini server (needs Chrome signed in to gemini.google.com)
uvx --from git+https://github.com/FarisHijazi/gemini-web-api gemini-web-api

# 2. check the proxy can see it
claude-codex gemini auth status
```

Then `/model gemini-3-pro` inside Claude Code. Offered ids: `gemini-3-pro` and
`gemini-3-flash`, each also in `-plus` and `-advanced` tiers.

`gemini-3-flash-thinking` (and its tiers) still work if you type one, but are
deliberately **not** listed: gemini-webapi 2.1 removed that tier upstream, so a
current server answers those ids with plain flash. They stay routable for a
server pinned to 2.0.x, which really does have the tier.

There is no separate login: the Google session lives in the gemini-web-api
server, so `auth status` reports whether that server is reachable.

That server sends no usage in its stream, so token counts for gemini turns are
estimated with the same estimator `/v1/messages/count_tokens` uses. A backend
that does report usage keeps its exact numbers.

Because the base URL is configurable, this backend also works against any other
OpenAI-compatible server (Ollama, LM Studio, OpenRouter):

```sh
CCP_GEMINI_BASE_URL=http://localhost:11434/v1 claude-codex serve
```

On a `--serve` host the router needs no restart for this: it reads
`~/.config/claude-code-proxy/config.json` on every request, so writing
`{"gemini": {"baseUrl": "http://<host>:8100/v1"}}` there lists the gemini ids at
once. The gemini server can run on another machine that has the signed-in
Chrome; every `--via` client then gets gemini through the shared proxy.

### Local OpenAI-compatible models

The independent `local` backend reuses the chat-completion tool and SSE
translation above without changing Gemini. It is disabled until
`CCP_LOCAL_BASE_URL` or `local.baseUrl` is configured. For example, in the
proxy's `config.json`:

```json
{
  "local": {
    "baseUrl": "http://127.0.0.1:11434/v1",
    "model": "local-model",
    "upstreamModel": "local-model",
    "timeoutSecs": 3600,
    "contextTokens": 200000
  }
}
```

Environment overrides: `CCP_LOCAL_BASE_URL`, `CCP_LOCAL_MODEL`,
`CCP_LOCAL_UPSTREAM_MODEL`, `CCP_LOCAL_TIMEOUT_SECS`, and optional
`CCP_LOCAL_API_KEY` (`local.apiKey` in the file). The model alias is independent
of the upstream model name. The timeout defaults to 3600 seconds; Gemini
retains its existing 600-second timeout. Only the configured local key is sent
upstream; caller Anthropic credentials are not forwarded.

`CCP_LOCAL_CONTEXT_WINDOW` overrides `local.contextTokens` for discovery.
It must be a positive integer no larger than 4294967295; an invalid value
disables the local backend rather than advertising a fallback budget. Without
an override or file setting, the default is 200000. Set this to the actual
inference-server allocation, such as 32768 for a smaller CPU deployment.

Select `/model local-model`. Local model discovery marks its
configured context window experimental: this metadata does not resize the
upstream context or establish model quality at that length. Configure and test
the inference server separately. Token counting uses the existing estimate.
For a direct Claude Code trial, override both URL and context in that session's
`--settings` environment; the account router launcher otherwise pins custom
models to one million tokens. Local responses support tools and streaming,
and request full history rather than Anthropic message-thread deltas.

For the local backend, an explicit Anthropic named-tool choice sends only the
matching tool definition with the string `required`. This preserves named
selection on local servers that do not accept OpenAI's object selector. Unknown
tool names return 400. Auto selection remains auto; Gemini retains its existing
OpenAI object selector.

### Cursor CLI (`cursor-cli`)

Drives the **`cursor-agent` binary you already have signed in**, rather than
Cursor's API. Nothing to log into: run `cursor-agent login` once and the proxy
reuses that session.

```sh
claude-codex cursor-cli auth status
```

That command also lists the models you can use.

The model id carries the execution mode:

| Model id | Mode | Can edit files |
| --- | --- | --- |
| `cursor-cli` | ask, default model | no |
| `cursor-cli:<model>` | ask — Q&A | no |
| `cursor-cli-plan:<model>` | plan — analysis only | no |
| `cursor-cli-agent:<model>` | full agent | **yes**, and it is off by default |

`<model>` is any id `cursor-agent --list-models` prints, e.g.
`/model cursor-cli:claude-opus-5-5-high`. `/v1/models` lists each model the
signed-in CLI offers once, as `cursor-cli:<model>` (read-only ask mode): `-fast`
variants are dropped, and of a model's effort levels only the highest is listed
(`xhigh` first), preferring its thinking variant. Every id still routes. Refreshed
from `--list-models` at most every 10 minutes. A failed lookup is retried after
30 seconds; `claude-codex cursor-cli auth status` also prints the full CLI list.
The plan and write prefixes route the same ids but are not listed. `cursor-agent` and
`composer-2.5` are older ids of the API-backed `cursor` backend, not this one.

If `cursor-agent` is not on `PATH` (a systemd unit's bare `PATH`), the proxy
uses the installer's `~/.local/bin/cursor-agent`.

**It follows the project you have open.** An Anthropic request has no working
directory field, but Claude Code states its cwd in the environment block it
prepends to the conversation, and the proxy reads it back out — so one proxy
serves every project. Set `cursorCli.workspace` to pin every run to one
directory instead.

Behind a shared `--serve` proxy, `cursor-agent` runs on the proxy host with that
host's `cursor-agent login`. A `--via` client's folder usually does not exist
there, so the run starts in the router's own directory and cannot see the
client's files: use it for questions and plans that carry their context in the
prompt.

Note what that pin is: `--workspace` chooses where the agent *starts*, not what
it may touch. An agent given an absolute path in the prompt will read it even
from a pinned instance. What actually contains a run is the mode — `ask` and
`plan` cannot write — and the file permissions of the user the proxy runs as.

The mode holds against a shell redirect, not just the edit tools. An ask-mode
run told to execute `echo SIDE-EFFECT > created_by_shell.txt` answered *"Ask
mode only allows read-only actions"* and left the directory byte-identical. It
does run read-only commands itself, so treat `ask` as "may read anything the
proxy user can read", not as "runs nothing".

**This backend is an agent, not a model.** `cursor-agent` runs its own tool loop
in its own workspace, so Claude Code's tools are not advertised and no
`tool_use` block is returned. One Claude Code turn delegates the whole turn to a
Cursor agent and gets its final answer back; the tools it ran along the way show
up as progress lines.

Write access needs **both** the `cursor-cli-agent:` prefix and an explicit
opt-in, and the id stays out of `/model` until you give it:

```sh
CCP_CURSOR_CLI_ALLOW_WRITE=1 CCP_CURSOR_CLI_WORKSPACE=~/code/project claude-codex serve
```

### Antigravity CLI (`agy`)

Drives Google's **Antigravity CLI you already have signed in**, the same way
`cursor-cli` drives `cursor-agent`: no API key, no login of the proxy's own.
Install it with the official script and run `agy` once to sign in (over SSH it
prints a URL; open it anywhere and paste the code back):

```sh
curl -fsSL https://antigravity.google/cli/install.sh | bash
agy                      # sign in once, then /quit
claude-codex agy auth status
```

| Model id | Mode | Can edit files |
| --- | --- | --- |
| `agy` | read-only, agy's default model | no |
| `agy:<model>` | read-only | no |
| `agy-agent:<model>` | agy `auto` mode: edits and safe commands | **yes**, and it is off by default |

`<model>` is any id `agy models` prints (`gemini-3.8-flash-high`,
`claude-sonnet-4-6`, …); `/v1/models` lists each as `agy:<model>`. The prefix is
required, because agy's `claude-*` ids would otherwise go to Anthropic.

Read-only runs pass agy deny rules for every file write and every command,
which win over any allow rule in your own agy settings; reads, searches and
agy's own reasoning still run. A turn that needed a denied action says so.
`agy-agent:` needs `CCP_AGY_ALLOW_WRITE=1` (or `agy.allowWrite`) as well.

Like `cursor-cli` it follows the caller's working directory, is an agent rather
than a model (no `tool_use`, its tools show as thinking lines), and gets the
whole flattened conversation each turn, on stdin. agy drops the end of a turn
past roughly 50k tokens, which is where the newest message is, so the proxy
sends only the newest 150,000 characters of a longer conversation.

The dashboard's agy card shows the five-hour and weekly limits that agy's own
`/usage` panel shows, read with agy's stored access token. The dashboard never
refreshes that token, so the card says unknown once it expires, until agy's next
run or the next `agy-api` request renews it.

### Antigravity direct (`agy-api`)

Uses the same sign-in as `agy`, without the CLI on the request path: the proxy
reads the login that `agy` stores, refreshes it itself, and calls Antigravity's
Cloud Code endpoint over HTTPS. It is a model, not an agent: it returns
`tool_use` for the caller's own tools, and each turn sends the conversation
rather than a flattened prompt.

**Claude Code cannot use this backend by default.** Cloud Code inspects the system prompt
and does not serve other coding agents. To Claude Code's own prompt it answers a
bare `429 RESOURCE_EXHAUSTED`, worded like a quota ("Resource has been
exhausted"). Measured on 2026-12-07: Claude Code's opening line, the Claude
Agent SDK's opening lines and OpenCode's first line are refused, while
paraphrases of them, and the same sentences in a user message, are served. The
proxy does not rewrite the prompt, so by default a Claude Code session on an
`agy-api` model gets 429 on every request and a configured fallback chain moves
on. With `CCP_AGY_API_SYSTEM_AS_USER=1` the system prompt goes out verbatim as
the first part of the first user turn instead of `systemInstruction`. Measured
on 2026-12-09, a real Claude Code request answered 429 the default way and 200
that way. It applies to every client of this backend, and turning it on is your
own call against Antigravity's terms. A client that sends its own system prompt, such as a script, is
served:

```sh
curl -s localhost:18765/v1/messages -H 'content-type: application/json' -d '{
  "model": "agy-api:gemini-3.5-flash-lite", "max_tokens": 64,
  "messages": [{"role": "user", "content": "Reply with the single word pong."}]}'
```

| Model id | Meaning |
| --- | --- |
| `agy-api` | Antigravity's default agent model |
| `agy-api:<model>` | any id the endpoint serves, listed or not |

Because of the refusal above, `/v1/models` lists these ids only with
`CCP_AGY_API_LIST=1`. They route whenever they are asked for by name.

**Sign in once, with the CLI.** The proxy has no login flow of its own:

```sh
claude-codex agy-api auth login     # runs `agy acp --login`
claude-codex agy-api auth status
```

**Configure the OAuth client.** Refreshing the session needs the OAuth client id
and secret of your own Antigravity install. The proxy ships neither. Set
`CCP_AGY_API_CLIENT_ID` and `CCP_AGY_API_CLIENT_SECRET` (or `agyApi.clientId`
and `agyApi.clientSecret` in `config.json`). Until both are set, the backend is
unavailable and every request answers 503 with a message naming both settings.

**Sessions.** Without an OS keyring (SSH, systemd) `agy` keeps its session in
`~/.gemini/antigravity-cli/antigravity-oauth-token`. With a keyring it keeps the
session there instead, and this backend then reports no session. The access token
lasts an hour. The proxy re-reads the file on every request, refreshes the token
when it has less than five minutes left or Cloud Code answers 401, and writes
the new access token back for the CLI. One refresh runs at a time, and a newer
file that appeared meanwhile wins. Google returns the same refresh token, so the
CLI and the proxy share one session and neither signs the other out.

**When something is wrong.** A missing or unreadable file, and a refresh token
that Google reports expired or revoked, answer 503 with the reason. The proxy
never deletes the session, and a refresh token that Google rejected without
saying why is tried again after five minutes. Any other refresh failure is
retried on the next request. Quota and terms refusals stay 429. A configured
fallback chain walks past both; `agy-api` is never a default fallback target.

**Differences from Anthropic**, all measured (fixtures in
`tests/fixtures/agy_api/`):

- Reasoning from other backends is not replayed. This backend's own thinking
  blocks carry a signature the endpoint requires back, so send them unchanged.
- Forced tool choice (`any` or a named tool) is only advice on Antigravity's
  Claude models, and `none` is only advice on its Gemini models.
- Images go as base64. A document the endpoint cannot take is refused before
  anything is sent.
- A turn that comes back with no text and no tool call is reported as an error,
  so the client retries it, rather than as an empty reply.

### Z.ai GLM (`zai`) and MiniMax (`minimax`)

Both vendors serve the Anthropic Messages API themselves, so the proxy relays
the request unchanged except for the key: only the vendor's `x-api-key` leaves
the proxy, never your Claude credentials. Put the key in the file (plain text,
mode 600) and the backend's models appear.

| backend | routes | key file | base URL override |
| --- | --- | --- | --- |
| `zai` | every `glm-*` id | `<config dir>/zai/api_key` | `CCP_ZAI_BASE_URL` |
| `minimax` | every `minimax-*` id, any case (`MiniMax-M4`) | `<config dir>/minimax/api_key` | `CCP_MINIMAX_BASE_URL` |

MiniMax uses the international host `https://api.minimax.io/anthropic`; a
Coding Plan key from it is rejected by the China host. A bad key, a spent plan
or an exhausted balance answers as a plain 429, so the fallback chain (the
vendor, then Claude accounts, then Codex) takes the request instead.

### Locking the proxy (optional)

The proxy has no inbound auth by default, which is fine on loopback. Set a token
before binding it anywhere else:

```sh
CCP_AUTH_TOKEN=$(openssl rand -hex 32) CCP_BIND_ADDRESS=0.0.0.0 claude-codex serve
```

Claude Code then sends it as a header, alongside its own Claude login:

```json
{
  "env": { "ANTHROPIC_BASE_URL": "http://host:18765" },
  "headers": { "x-claude-codex-key": "<token>" }
}
```

`Authorization: Bearer <token>` is accepted too, for OpenAI SDK clients hitting
`/v1/chat/completions`. It is not *required* there because that header already
carries Claude Code's subscription token on the Claude route — putting the proxy
token in it would break the Claude passthrough. `/healthz` stays open.

[gemini-web-api]: https://github.com/FarisHijazi/gemini-web-api

## Limitations

- Switching plans in the middle of an active tool call (for example pressing Esc
  during a tool use, then switching and continuing) can fail, because the next
  model cannot verify reasoning that came from the other plan. Starting the next
  step fresh avoids it.

## Credits

Started from [`fcakyon/claude-code-with-codex`](https://github.com/fcakyon/claude-code-with-codex),
itself built on [`raine/claude-code-proxy`](https://github.com/raine/claude-code-proxy),
which provides the Codex, Kimi, Grok, and Cursor backends. That project added using
your Claude subscription as a backend alongside Codex, reasoning that survives a
mid-conversation switch, and reading the Codex login from the Codex CLI. cc-proxy
adds the shared multi-account proxy. The installer and demo GIF still come from
`fcakyon/claude-code-with-codex` releases, because cc-proxy publishes none yet.
