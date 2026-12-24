# Traffic database and Prometheus metrics

`"traffic_db"` in the `--serve` accounts file turns on `scripts/account_traffic.py` (every flow, sender
metadata, no credentials; read with `scripts/claude-traffic`; `"traffic_days"` prunes). See
`docs/devlog/claude_20261027-traffic-database.md` (plain path).
`"traffic_metadata_only": {"client_ips": [...], "client_hosts": [...], "accounts": [...], "days": 180}` lists senders
whose prompts, images, replies and websocket frames are never written: their rows keep time, model, status, tokens and
duration for `days`, everyone else's follow `traffic_days`. An `accounts` entry is the alias as the client sends it, before
`renamed`. Set it on every proxy those clients can reach, the standby included; owner's decision for apps whose users'
text passes through (2026-12-24). Rows written before the setting keep their text until `traffic_days`.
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
never an undercount or zero. Rows also keep `first_byte` (reply headers) and `first_token` (first streamed `content_block_delta`); open client connections and in-flight model calls stay in memory and the writer thread copies them into the one-row `live` table every 5 s. `scripts/account_metrics.py` serves Prometheus `/metrics` from the same read-only database on the dashboard's private listener (no extra service or dependency). Counters/histograms are process-local: bootstrap the last 15 minutes, then consume new `flows.rowid` values, never sliding-window counters. Restart the UI exporter after replacing/emptying/vacuuming its database; it cannot infer reused rowids. Labels are capped at 256 account/model pairs plus `other/other`, no session/address labels; use `histogram_quantile` for TTFT and output-speed p50/p95. A stale live snapshot omits live gauges and sets `cc_proxy_recorder_up` to 0. The Accounts view's numbers (subscription usage %, ceilings, budgets, month spend, vendor quota) are gauges read from the dashboard's own `state_part` cache (at most `METRICS_CACHE_S` old); a scrape never waits for or adds a second reader of them. Live load, speed, error/fallback/cache-hit rates and per-account/per-model breakdowns are read in Grafana from these metrics (the dashboard `cc-proxy`, uid `cc-proxy`, kept in the homelab repo as `grafana/cc-proxy.json`); the dashboard's own Overview and Insights views were removed for it. Grafana cannot show per-machine, per-session or per-API-key totals (no such labels, on purpose), so the Usage view stays. `scripts/account_insights.py` keeps only the shared pieces: `account_of`/`model_of`, `live_snapshot` and `speeds()`. Delivery rates are not verified backend generation speeds. No samples or a stale `live` row is unknown, never zero. The dashboard's Models view lists every id the router serves (from `/api/state` providers).
