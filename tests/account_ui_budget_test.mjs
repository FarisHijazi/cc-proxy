// Real-DOM check of the per-account "Max budget" control: spent / budget from mocked state, then a real save,
// reload and clear through the real dashboard server on a TEMP accounts file (no logins, no network, no inference).
// Run: node tests/account_ui_budget_test.mjs
// Env: PLAYWRIGHT_DIR (default ~/Projects/gittok), CHROMIUM.
import assert from "node:assert/strict";
import { once } from "node:events";
import { createInterface } from "node:readline";
import { spawn } from "node:child_process";
import { createRequire } from "node:module";
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const { chromium } = createRequire(join(process.env.PLAYWRIGHT_DIR || join(homedir(), "Projects/gittok"), "x.js"))("playwright");
const html = readFileSync(join(here, "../scripts/account_ui.html"), "utf8");
const OVER_REFILL = Date.now() / 1000 - 7200, UNDER_REFILL = Date.now() / 1000 - 3 * 86400;
const ACCOUNTS = [
  { alias: "over@example.com", email: "over@example.com", slot: 1, usage: {}, spend_usd: 50, spend_since: OVER_REFILL },
  { alias: "under@example.com", email: "under@example.com", slot: 2, usage: {}, spend_usd: 12.5, spend_since: UNDER_REFILL },
  { alias: "unknown@example.com", email: "unknown@example.com", slot: 3, usage: {}, spend_usd: null },
  { alias: "loading@example.com", email: "loading@example.com", slot: 4, usage: {}, spend_usd: null, loading: true },
  { alias: "none@example.com", email: "none@example.com", slot: 5, usage: {}, spend_usd: null },
  { alias: "legacy@example.com", email: "legacy@example.com", slot: 6, usage: {}, spend_usd: 5 },
  { alias: "stale@example.com", email: "stale@example.com", slot: 7, usage: {}, spend_usd: 50, spend_since: OVER_REFILL },
];
const card = (page, alias) => page.locator("#accounts .card", { hasText: alias });
const text = async (page, alias) => (await card(page, alias).locator(".budget").innerText()).replace(/\s+/g, " ");

const browser = await chromium.launch({ headless: true, executablePath: process.env.CHROMIUM || undefined });
let server;
try {
  const page = await (await browser.newContext({ viewport: { width: 1280, height: 3000 } })).newPage();
  const budgets = { "over@example.com": 50, "under@example.com": 100, "unknown@example.com": 20, "loading@example.com": 20,
    "legacy@example.com": 10, "stale@example.com": 60 };
  const refilled = { "over@example.com": OVER_REFILL, "under@example.com": UNDER_REFILL, "stale@example.com": Date.now() / 1000 };
  let saved = false, readsAfterSave = 0;
  await page.route("http://dash.test/**", async (route) => {
    const url = new URL(route.request().url());
    const json = (body) => route.fulfill({ contentType: "application/json", body: JSON.stringify(body) });
    if (url.pathname === "/") return route.fulfill({ contentType: "text/html", body: html });
    if (url.pathname === "/api/config") saved = true;
    else if (url.pathname === "/api/state" && saved) readsAfterSave++;
    if (url.pathname === "/api/state" || url.pathname === "/api/config") return json({
      pending: saved && readsAfterSave === 0 ? ["('account', 'loading@example.com')"] : [], accounts: ACCOUNTS, balance: { strategy: "session" }, strategies: ["session"], fallback: {}, max_budget_usd: budgets, budget_refilled_at: refilled,
      fallback_defaults: { chains: { claude: ["accounts"] }, tiers: [] }, providers: { reachable: true, models: {}, catalog: {} },
      proxy: { address: "x:1", up: true }, db: { path: null, bytes: 0, disk_free: 1 }, traffic_days: null });
    if (url.pathname === "/api/sessions") return json({ days: 7, limit: 50, traffic_db: false, sessions: [] });
    return json({ rows: [], total: 0, errors: 0, series: {}, by_account: {}, by_host: {}, by_model: {} });
  });
  await page.goto("http://dash.test/#accounts");
  await card(page, "none@example.com").waitFor();
  assert.match(await text(page, "over@example.com"), /Max budget \$0\.00 left of \$50\.00.*0%.*\$50\.00 of \$50\.00 spent through the proxy since it was set 2h ago.*budget used up.*until you set a new amount/, "equal is used up");
  assert.match(await text(page, "under@example.com"), /\$87\.50 left of \$100\.00.*88%.*\$12\.50 of \$100\.00 spent .* since it was set 3d ago/, "counts down from the refill");
  assert.doesNotMatch(await text(page, "under@example.com"), /used up/);
  assert.match(await text(page, "legacy@example.com"), /\$5\.00 left of \$10\.00.*since it was set \(the 1st, UTC\)/, "a budget from before refills");
  for (const alias of ["over@example.com", "under@example.com", "legacy@example.com"]) assert.doesNotMatch(await text(page, alias), /month/);
  assert.match(await text(page, "unknown@example.com"), /Spend unknown.*Tried after accounts known to be under their budget/);
  assert.doesNotMatch(await text(page, "unknown@example.com"), /\$0\.00|(^|[^0-9])0%/, "unknown is never shown as zero");
  assert.match(await text(page, "loading@example.com"), /Loading spend/);
  assert.doesNotMatch(await text(page, "loading@example.com"), /unknown|of \$20|left/, "no amount left before spend loads");
  assert.match(await text(page, "stale@example.com"), /Loading spend/, "spend read before the refill is not shown");
  assert.doesNotMatch(await text(page, "stale@example.com"), /left|used up|\$50\.00 of/, "no countdown from the old refill");
  assert.match(await text(page, "none@example.com"), /Max budget off.*Off: no budget, never fails over on spend\./);
  assert(await card(page, "none@example.com").locator("[data-budget]").isDisabled(), "field is inert while off");
  const polled = page.waitForRequest((r) => saved && new URL(r.url()).pathname === "/api/state", { timeout: 5000 });
  await card(page, "under@example.com").locator("[data-budget]").fill("90");
  await card(page, "under@example.com").locator("[data-budget]").press("Enter");
  await polled; // a save returns before slow parts settle, so its pending parts must be polled
  await page.unrouteAll();

  const dir = mkdtempSync(join(tmpdir(), "ui-budget-")), file = join(dir, "accounts.json");
  writeFileSync(file, JSON.stringify({ main: "a@example.com", accounts: { "a@example.com": "1", "b@example.com": "2" },
    api_key_accounts: { console: { key: "fake-not-a-key", preferred: false } }, renamed: { old: "a@example.com" } }));
  server = spawn("python3", ["-I", join(here, "account_ui_serve_fixture.py"), file, "0"], { stdio: ["ignore", "pipe", "inherit"] });
  const lines = createInterface({ input: server.stdout });
  const [ready] = await once(lines, "line", { signal: AbortSignal.timeout(10000) });
  lines.close();
  await page.goto(`http://127.0.0.1:${Number(ready)}/#accounts`);
  const a = page.locator("#accounts .card", { hasText: "Claude slot 1" }), key = card(page, "console");
  await a.locator(".budget").waitFor();
  assert.equal(await page.locator("#accounts [data-budget]").count(), 3, "every subscription and the Console key get a budget");
  const onDisk = () => JSON.parse(readFileSync(file, "utf8"));

  await a.locator(".budget .switch span").click();
  assert.equal("max_budget_usd" in onDisk(), false, "switching on alone saves nothing");
  await a.locator("[data-budget]").fill("25.5");
  await a.locator("[data-budget]").press("Enter");
  await page.waitForFunction(() => /Max budget \$25\.50/.test(document.querySelector("#accounts .card[data-i] .budget").innerText));
  await key.locator(".budget .switch span").click();
  await key.locator("[data-budget]").fill("180");
  await key.locator("[data-budget]").press("Tab");
  await key.locator(".budget", { hasText: "Max budget $180.00" }).waitFor();
  assert.deepEqual(onDisk().max_budget_usd, { "a@example.com": 25.5, console: 180 });
  const firstRefill = onDisk().budget_refilled_at;
  assert(Math.abs(firstRefill["a@example.com"] - Date.now() / 1000) < 60, "entering an amount refills it now");
  assert.deepEqual(onDisk().api_key_accounts, { console: { key: "fake-not-a-key", preferred: false } }, "the key is untouched");
  assert.deepEqual(onDisk().renamed, { old: "a@example.com" }, "unrelated config untouched");

  await page.reload();
  await a.locator(".budget").waitFor();
  assert.equal(await a.locator("[data-budget]").inputValue(), "25.5", "reload shows the saved budget");
  await a.locator("[data-budget]").fill("30");
  await a.locator("[data-budget]").press("Enter");
  await page.waitForFunction(() => /Max budget \$30\.00/.test(document.querySelector("#accounts .card[data-i] .budget").innerText));
  assert(onDisk().budget_refilled_at["a@example.com"] > firstRefill["a@example.com"], "a new amount is a refill");
  assert.equal(onDisk().budget_refilled_at.console, firstRefill.console, "another alias's refill is untouched");
  assert.match(await key.locator(".budget").innerText(), /Not used until it is known/, "offline fixture: a key with unknown spend is out");
  await a.locator(".budget .switch span").click();
  await page.waitForFunction(() => document.querySelector("#accounts .card[data-i] [data-budget]").disabled);
  await key.locator(".budget .switch span").click();
  await key.locator(".budget", { hasText: "Max budget off" }).waitFor();
  assert.equal("max_budget_usd" in onDisk(), false, "switching every budget off removes the key");
  await page.setViewportSize({ width: 390, height: 844 });
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, "control fits mobile");
  if (process.env.BUDGET_SCREENSHOT) await page.screenshot({ path: process.env.BUDGET_SCREENSHOT, fullPage: true });
  console.log("ok budget status, save, reload, clear");
} finally {
  await browser.close();
  server?.kill();
}
