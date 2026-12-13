// Real-DOM check that account cards render at once as placeholders and fill one by one as the state stream
// (GET /api/state?progressive=1&stream=1, server-sent events) delivers each part. A local HTTP server plays the
// dashboard, so events arrive exactly when the test releases them. No logins, no network.
// Run: node tests/account_ui_stream_test.mjs
// Env: PLAYWRIGHT_DIR (default ~/Projects/gittok), CHROMIUM.
import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer } from "node:http";
import { createRequire } from "node:module";
import { readFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const { chromium } = createRequire(join(process.env.PLAYWRIGHT_DIR || join(homedir(), "Projects/gittok"), "x.js"))("playwright");
const html = readFileSync(join(dirname(fileURLToPath(import.meta.url)), "../scripts/account_ui.html"), "utf8");

const loading = (alias, slot) => ({ alias, slot, usage: {}, spend_usd: null, loading: true });
const loaded = (alias, slot, pct) => ({ alias, slot, email: alias, plan: "max", usage: { five_hour: { utilization: pct } },
  spend_usd: null, loading: false });
const state = (accounts, pending) => ({
  accounts, pending, main: null, balance: { strategy: "session" }, strategies: ["session"], traffic_days: null,
  fallback: {}, failover_at: {}, max_budget_usd: {}, budget_refilled_at: {}, session_models: {}, api_keys: [],
  providers: { reachable: true, models: {}, catalog: {}, fallback_defaults: { chains: { claude: ["accounts"] }, tiers: [] } },
  fallback_defaults: { chains: { claude: ["accounts"] }, tiers: [] }, provider_usage: null, provider_quota: {},
  proxy: { address: "x:1", up: true }, db: { path: null, bytes: 0, disk_free: 1 },
});
const PENDING = ["('account', 'slow@example.com')", "('account', 'fast@example.com')"];

let stream, streams = 0, opened;
const firstStream = new Promise((resolve) => { opened = resolve; });
const server = createServer((req, res) => {
  const url = new URL(req.url, "http://x");
  if (url.pathname === "/") return res.writeHead(200, { "content-type": "text/html" }).end(html);
  if (url.pathname === "/api/state" && url.searchParams.get("stream") === "1") {
    streams++;
    res.writeHead(200, { "content-type": "text/event-stream" });
    stream = res;
    return opened();
  }
  if (url.pathname === "/api/sessions") return res.writeHead(200).end(JSON.stringify({ days: 7, limit: 50, traffic_db: false, sessions: [] }));
  res.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify({ rows: [], total: 0, errors: 0, series: {}, by_account: {}, by_host: {}, by_model: {} }));
});
server.listen(0, "127.0.0.1");
await once(server, "listening");
const send = (s) => stream.write(`data: ${JSON.stringify(s)}\n\n`);

const browser = await chromium.launch({ headless: true, executablePath: process.env.CHROMIUM || undefined });
try {
  const page = await (await browser.newContext({ viewport: { width: 1280, height: 2000 } })).newPage();
  const card = (alias) => page.locator("#accounts .card", { hasText: alias });
  const body = (alias) => card(alias).evaluate((c) => c.querySelector(".card-head").nextElementSibling.outerHTML);
  await page.goto(`http://127.0.0.1:${server.address().port}/#accounts`);
  await Promise.race([firstStream, new Promise((_, no) => setTimeout(() => no(new Error("no state stream")), 5000))]);

  send(state([loading("slow@example.com", 1), loading("fast@example.com", 2)], PENDING));
  await card("fast@example.com").waitFor();
  for (const alias of ["slow@example.com", "fast@example.com"]) {
    assert.match(await body(alias), /class="loading-rows"[^>]*aria-busy="true"/, `${alias} is a placeholder`);
    assert.equal(await card(alias).locator(".meter").count(), 0, "no empty meter before usage arrives");
    assert.doesNotMatch(await card(alias).locator(".loading-rows").innerText(), /\d|%|—|-/, "a placeholder shows no numbers");
    assert.doesNotMatch(await card(alias).innerText(), /no usage reported|usage unavailable|\d+%/, "never rendered as empty");
  }

  send(state([loading("slow@example.com", 1), loaded("fast@example.com", 2, 40)], PENDING.slice(0, 1)));
  await card("fast@example.com").locator(".meter").waitFor();
  assert.match(await card("fast@example.com").innerText(), /40%/, "the fast card fills when its part arrives");
  assert.equal(await card("fast@example.com").locator(".loading-rows").count(), 0);
  assert.equal(await card("slow@example.com").locator(".loading-rows").count(), 1, "the slow card keeps waiting alone");
  assert.equal(await card("slow@example.com").locator(".meter").count(), 0);
  assert.equal(streams, 1, "parts arrive on the open stream, not by polling");

  send(state([loaded("slow@example.com", 1, 90), loaded("fast@example.com", 2, 40)], []));
  stream.end();
  await card("slow@example.com").locator(".meter").waitFor();
  assert.match(await card("slow@example.com").innerText(), /90%/);
  assert.equal(await page.locator("#accounts .loading-rows").count(), 0, "everything settled");
  await new Promise((r) => setTimeout(r, 1500));
  assert.equal(streams, 1, "a settled stream is not reopened");
  console.log("ok accounts render as placeholders and fill one by one");
} finally {
  await browser.close();
  server.close();
  server.closeAllConnections();
}
