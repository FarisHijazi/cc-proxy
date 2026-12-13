// A vendor login (NVIDIA NIM, Kilo, ...) is one Accounts card whose models come from the tiers, not a card per model.
// Run: node tests/account_ui_vendor_test.mjs   Env: PLAYWRIGHT_DIR, CHROMIUM (as the other dashboard tests).
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { readFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const { chromium } = createRequire(join(process.env.PLAYWRIGHT_DIR || join(homedir(), "Projects/gittok"), "x.js"))("playwright");
const html = readFileSync(join(dirname(fileURLToPath(import.meta.url)), "../scripts/account_ui.html"), "utf8");
const tiers = [
  {name: "opus", match: ["opus"], models: {anthropic: "claude-opus-5-5", codex: "gpt-6.1-sol", nvidia: "nvidia/moonshotai/kimi-k3.1-pro"}},
  {name: "sonnet-luna", match: ["sonnet"], models: {anthropic: "claude-sonnet-5-5", codex: "gpt-6-luna", nvidia: "nvidia/minimaxai/minimax-m3.1-flash"}},
];
const models = {anthropic: ["claude-opus-5-5", "claude-sonnet-5-5"], codex: ["gpt-6.1-sol", "gpt-6-luna"],
  nvidia: ["nvidia/moonshotai/kimi-k3.1-pro", "nvidia/minimaxai/minimax-m3.1-flash"], kilo: ["kilo/meta/muse-ember-1.1:free"]};
const labels = {anthropic: "Claude", codex: "Codex", nvidia: "NVIDIA NIM", kilo: "Kilo"};
const catalog = Object.fromEntries(Object.entries(models).map(([p, ids]) => [p, {label: labels[p], family: p === "anthropic" ? "claude" : p, models: ids}]));
let snapshot = {
  accounts: [], balance: {strategy: "session"}, strategies: ["session"],
  fallback: {chains: {"*": ["accounts", "codex", "nvidia", "kilo"]}, tiers},
  fallback_defaults: {chains: {claude: ["accounts", "codex"], codex: ["codex", "accounts"]}, tiers},
  providers: {reachable: true, models, catalog}, provider_usage: null, provider_quota: {},
  proxy: {address: "x:1", up: true}, db: {path: null, bytes: 0, disk_free: 1},
};
const posts = [];
const browser = await chromium.launch({headless: true, executablePath: process.env.CHROMIUM || undefined});
try {
  const page = await browser.newPage({viewport: {width: 1280, height: 1800}});
  await page.route("http://dash.test/**", async route => {
    const url = new URL(route.request().url());
    const json = body => route.fulfill({contentType: "application/json", body: JSON.stringify(body)});
    if (url.pathname === "/") return route.fulfill({contentType: "text/html", body: html});
    if (url.pathname === "/api/state") return json(snapshot);
    if (url.pathname === "/api/config") {
      const change = route.request().postDataJSON(); posts.push(change); snapshot = {...snapshot, ...change}; return json(snapshot);
    }
    if (url.pathname === "/api/sessions") return json({days: 7, limit: 50, traffic_db: true, sessions: []});
    return json({rows: []});
  });
  await page.goto("http://dash.test/#accounts");
  const card = page.locator('#accounts [data-target="nvidia"]');
  await card.waitFor();
  assert.equal(await card.count(), 1, "one card for the NVIDIA login");
  assert.match(await card.locator(".name").innerText(), /^NVIDIA NIM$/);
  assert.match(await card.innerText(), /same tier/);
  assert.match(await card.innerText(), /opus → nvidia\/moonshotai\/kimi-k3\.1-pro · sonnet-luna → nvidia\/minimaxai\/minimax-m3\.1-flash/);
  assert.equal(await page.locator('#accounts [data-target^="nvidia/"]').count(), 0, "no card per vendor model");
  assert.match(await page.locator('#accounts [data-target="kilo"] .name').innerText(), /^Kilo$/);

  await page.goto("http://dash.test/#models");
  await page.locator('#models [data-m="kilo"]').first().waitFor();
  assert.equal(await page.locator('#models [data-m="nvidia"]').first().inputValue(), "nvidia/moonshotai/kimi-k3.1-pro");
  await page.locator('#models [data-m="kilo"]').first().fill("kilo/meta/muse-ember-1.1:free");
  await page.locator('#models [data-save]').click();
  await page.waitForFunction(() => state.fallback.tiers?.[0]?.models.kilo);
  assert.equal(posts.at(-1).fallback.tiers[0].models.kilo, "kilo/meta/muse-ember-1.1:free");
  assert.equal(posts.at(-1).fallback.tiers[0].models.nvidia, "nvidia/moonshotai/kimi-k3.1-pro");
  console.log("ok: vendor login is one card with its tier models, and the tier editor takes vendors");
} finally {
  await browser.close();
}
