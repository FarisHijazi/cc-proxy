// Real-DOM check of the dashboard's provider cards in an isolated headless Chromium, with /api mocked.
// Run: node tests/account_ui_providers_test.mjs
// Env: PLAYWRIGHT_DIR (dir containing node_modules/playwright; default ~/Projects/gittok),
//      CHROMIUM (browser binary; default: Playwright's own).
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { readFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = process.env.PLAYWRIGHT_DIR || join(homedir(), "Projects/gittok");
const { chromium } = createRequire(join(root, "x.js"))("playwright");
const html = readFileSync(join(dirname(fileURLToPath(import.meta.url)), "../scripts/account_ui.html"), "utf8");

const NOW = Date.now() / 1000;
const empty = { requests: 0, errors: 0, last_at: null, last_model: null, last_status: null,
                tokens: { input: 0, cache_read: 0, output: 0 }, tokens_reported: 0 };
const USAGE = {
  source: "traffic database", hours: 24, since: NOW - 86400, at: NOW, tokens_capped: false,
  providers: {
    codex: { ...empty, requests: 407, errors: 9, last_at: NOW - 300, last_model: "gpt-6.1-sol", last_status: 200,
             tokens: { input: 2_494_465, cache_read: 90_654_848, output: 174_326 }, tokens_reported: 398 },
    "cursor-cli": empty, agy: empty, "agy-api": empty, cursor: empty, gemini: empty, kimi: empty, grok: empty,
  },
};

async function open(browser, { reachable = true, usage = USAGE, stall = false, quota, hash = "accounts", onConfig, usageBreakdown } = {}) {
  const ctx = await browser.newContext({ viewport: { width: 1280, height: 2400 } });
  const page = await ctx.newPage();
  const models = reachable ? { anthropic: ["claude-opus-5"], codex: ["gpt-6.1-sol"], gemini: ["gemini-3-pro"],
                               cursor: [], "cursor-cli": [], agy: [], "agy-api": [], kimi: [], grok: [], zai: [], minimax: [], local: [] } : {};
  const labels = { anthropic: "Claude", codex: "Codex", gemini: "Gemini", cursor: "Cursor API", "cursor-cli": "cursor-agent CLI", agy: "Antigravity agy CLI", "agy-api": "Antigravity direct", kimi: "Kimi", grok: "Grok", zai: "Z.ai GLM", minimax: "MiniMax", local: "Local" };
  const catalog = Object.fromEntries(Object.keys(models).map((p) => [p, { label: labels[p], family: p === "anthropic" ? "claude" : p, models: models[p] }]));
  if (catalog["cursor-cli"]) catalog["cursor-cli"].models = ["cursor-cli"];
  const state = {
    accounts: [{ alias: "a@example.com", email: "a@example.com", slot: 1, usage: {} }],
    balance: { strategy: "session" }, strategies: ["session"], traffic_days: null,
    fallback: { chains: { gemini: ["gemini", "codex", "cursor-cli"] } },
    fallback_defaults: { chains: { claude: ["accounts", "codex", "cursor"], codex: ["codex", "accounts", "cursor"] }, tiers: [] },
    providers: { reachable, models, catalog },
    provider_usage: usage, provider_quota: quota, proxy: { address: "x:1", up: true }, db: { path: usage ? "/x" : null, bytes: 0, disk_free: 1 },
  };
  await page.route("http://dash.test/**", async (route) => {
    const url = new URL(route.request().url());
    const json = (body) => route.fulfill({ contentType: "application/json", body: JSON.stringify(body) });
    if (url.pathname === "/") return route.fulfill({ contentType: "text/html", body: html });
    if (url.pathname === "/api/state") return stall ? undefined : json(state);
    if (url.pathname === "/api/config" && onConfig) return json(onConfig(state, route.request().postDataJSON()));
    if (url.pathname === "/api/sessions") return json({ days: 7, limit: 50, traffic_db: false, sessions: [] });
    if (url.pathname === "/api/usage" && usageBreakdown) return stall ? undefined : json(usageBreakdown);
    return json({ rows: [] });
  });
  await page.goto(`http://dash.test/#${hash}`);
  return { page, close: () => ctx.close() };
}

const card = (page, name) => page.locator(`[data-provider="${name}"]`);

const browser = await chromium.launch({ headless: true, executablePath: process.env.CHROMIUM || undefined });
try {
  {
    const { page, close } = await open(browser);
    await card(page, "codex").waitFor();
    assert.equal(await page.locator("#provider-cards").count(), 0, "no separate provider section");
    assert.doesNotMatch(await page.locator("main").innerText(), /Other backends/);
    const listed = await page.locator("#accounts .card").evaluateAll((els) => els.map((e) => e.dataset.target || e.querySelector(".name").textContent));
    assert.deepEqual(listed, ["a@example.com", "codex", "cursor", "gemini", "cursor-cli", "agy", "agy-api", "kimi", "grok", "zai", "minimax", "local"],
      "one flat list: the saved order, then every other catalog provider, switched off");
    const boxes = await page.locator("#accounts .card").evaluateAll(els => els.map(el => {
      const r = el.getBoundingClientRect();
      return { x: r.x, y: r.y, width: r.width, bottom: r.bottom };
    }));
    assert(boxes.every(b => Math.abs(b.x - boxes[0].x) < 1 && Math.abs(b.width - boxes[0].width) < 1), "cards are one vertical column");
    assert(boxes.slice(1).every((b, i) => b.y >= boxes[i].bottom), "cards stack without overlap");
    assert.equal(await page.locator("#accounts .card .switch:not(.ceiling .switch):not(.budget .switch)").count(), 12, "every account and provider has an on/off switch");

    const codex = await card(page, "codex").innerText();
    assert.match(codex, /signed in · 1 model/);
    assert.match(codex, /#2 of 3/); assert.doesNotMatch(codex, /for Codex/, "inherited chains are the list itself");
    assert.match(codex, /Routing overrides: #2 of 3 for Gemini models/);
    assert.match(codex, /407/); assert.match(codex, /2\.5M \/ 90\.7M \/ 174\.3k/);
    assert.match(codex, /last answered 5m ago · gpt-6\.1-sol · HTTP 200/);
    assert.match(codex, /Recorded by the traffic database, last 24 h, as of/);
    assert.match(codex, /Quota: unknown/);
    assert.doesNotMatch(codex, /%/, "no invented quota percentage");

    const kimi = await card(page, "kimi").innerText();
    assert.match(kimi, /unavailable on the proxy host/);
    assert.match(kimi, /off: never used as a fallback for other models/);
    assert.match(kimi, /only its own models \(no equivalent mapping\)/);
    assert.match(kimi, /no model calls answered in the last 24 h/);
    assert.match(await card(page, "gemini").innerText(), /router's estimate/);
    assert.match(await page.locator("#accounts").innerText(), /a@example\.com/, "Claude account cards still render");
    assert.equal(await card(page, "cursor-cli").locator(".badge").innerText(), "exact model");
    await page.goto("http://dash.test/#routing");
    const geminiChain = await page.locator('[data-family="gemini"]').innerText();
    assert.match(geminiChain, /cursor-cli/);
    assert.equal(await page.locator('[data-family="gemini"] .chip[data-i="2"] > span').innerText(), "cursor-cli");
    await close();
    console.log("ok recorded usage");
  }
  {
    const { page, close } = await open(browser, { reachable: false, usage: null });
    await card(page, "codex").waitFor();
    const codex = await card(page, "codex").innerText();
    assert.match(codex, /availability unknown/);
    assert.match(codex, /usage unknown/);
    assert.doesNotMatch(codex, /Answered|no model calls/, "no DB is unknown, not zero");
    await close();
    console.log("ok unknown");
  }
  {
    const quota = { "cursor-cli": { source: "cursor DashboardService (cursor-agent login)", at: NOW,
      note: "Pro plan, one budget shared by every client of this Cursor login. Auto 1% · named models 35%", windows: [
      { label: "Included", used: 18.25, limit: 20, unit: "USD", resets_at: new Date((NOW + 3 * 86400) * 1000).toISOString() },
      { label: "API", used: 35.42, limit: 100, unit: "%", resets_at: null },
      { label: "On-demand", used: 2.5, limit: null, unit: "USD", resets_at: null }] },
      codex: { source: "ChatGPT usage API (Codex CLI login)", at: NOW, note: "prolite plan; one budget shared by Codex CLI and the router",
        windows: [{ label: "Weekly", used: 6, limit: 100, unit: "%", resets_at: new Date((NOW + 6 * 86400) * 1000).toISOString() }] },
      agy: { source: "Antigravity Cloud Code quota (agy login)", at: NOW, note: "one quota per agy login",
        windows: [{ label: "Claude and GPT models · 5-hour", used: 8.4, limit: 100, unit: "%", resets_at: new Date((NOW + 4 * 3600) * 1000).toISOString() }] },
      zai: { source: "Z.ai usage API (router's Z.ai key)", at: NOW, note: "max plan", windows: [
        { label: "Tokens 5h", used: 8, limit: 100, unit: "%", resets_at: new Date((NOW + 5400) * 1000).toISOString() },
        { label: "MCP tools 1 month", used: 11, limit: 4000, unit: "calls", resets_at: new Date((NOW + 13 * 86400) * 1000).toISOString() }] },
      minimax: { source: "MiniMax token plan API (router's MiniMax key)", at: NOW, note: "percent left as MiniMax reports it",
        windows: [{ label: "5h", used: 100, limit: 100, unit: "%", resets_at: new Date((NOW + 3600) * 1000).toISOString() }] },
      kimi: { state: "available", source: "Kimi Coding usages API (Kimi login) and Moonshot balance API", at: NOW, currency: "credits",
        balances: { available: 3 }, note: "Coding plan windows",
        windows: [{ label: "Monthly", used: 100, limit: 100, unit: "%", resets_at: new Date((NOW + 13 * 86400) * 1000).toISOString() }] } };
    const { page, close } = await open(browser, { quota });
    await card(page, "cursor-cli").waitFor();
    const cli = await card(page, "cursor-cli").innerText();
    assert.match(cli, /Included\s+91%/); assert.match(cli, /18\.25 of 20 USD used/); assert.match(cli, /resets in 2d 23h|resets in 3d/);
    assert.match(cli, /2\.5 USD used, limit not reported/); assert.match(cli, /API\s+35%/); assert.doesNotMatch(cli, /of 100 %/);
    assert.match(cli, /Quota from cursor DashboardService \(cursor-agent login\), as of/); assert.doesNotMatch(cli, /Quota: unknown/);
    const codex = await card(page, "codex").innerText();
    assert.match(codex, /Weekly\s+6%/); assert.match(codex, /Quota from ChatGPT usage API \(Codex CLI login\)/);
    assert.doesNotMatch(codex, /Quota: unknown|of 100 %/);
    assert.match(await card(page, "cursor").innerText(), /Quota: unknown.*no Cursor login readable/s, "no reading for the API backend's login is unknown");
    assert.match(await card(page, "local").innerText(), /Quota: unknown.*self-hosted model server/s, "every catalog backend gets a truthful reason");
    assert.match(cli, /18\.25 of 20 USD used · 1\.75 USD left/); assert.match(cli, /65% left/);
    assert.match(cli, /remaining unknown/, "a window without a limit never claims a remaining amount");
    assert.match(codex, /94% left · resets in 5d|94% left · resets in 6d/);
    const zai = await card(page, "zai").innerText();
    assert.match(zai, /Tokens 5h\s+8%/); assert.match(zai, /92% left · resets in 1h/); assert.match(zai, /11 of 4000 calls used · 3989 calls left/);
    const minimax = await card(page, "minimax").innerText();
    assert.match(minimax, /5h\s+100%/); assert.match(minimax, /0% left · resets in/, "a spent window is 0% left, from the vendor");
    const kimiQ = await card(page, "kimi").innerText();
    assert.match(kimiQ, /Monthly\s+100%/); assert.match(kimiQ, /Available credit 3 credits/); assert.doesNotMatch(kimiQ, /Quota: unknown/);
    const agy = await card(page, "agy").innerText();
    assert.match(agy, /Claude and GPT models · 5-hour\s+8%/); assert.match(agy, /Quota from Antigravity Cloud Code quota \(agy login\)/);
    assert.doesNotMatch(agy, /Quota: unknown|of 100 %/);
    assert.match(await card(page, "agy-api").innerText(), /Antigravity direct/);
    assert.match(await card(page, "agy-api").innerText(), /Quota: unknown.*no readable agy login/s, "agy-api has no quota snapshot of its own here: unknown, not zero");
    await close();
    console.log("ok vendor quota");
  }
  {
    // An Antigravity account snapshot: who is signed in, on what plan, and a window this reader cannot see is named.
    const R = (hours) => new Date((NOW + hours * 3600) * 1000).toISOString();
    const acct = (extra) => ({ email: "user@example.com", plan: "free-tier", plan_name: "Antigravity", paid_tier: "g1-pro-tier", workspace: false, signed_in: true, ...extra });
    const quota = {
      agy: { source: "Antigravity CLI (`agy usage`)", at: NOW, note: "one quota per agy login, shared by every client of it; read by the CLI's own `agy usage`",
        windows: [
          { label: "Gemini Models · weekly", used: 10, limit: 100, unit: "%", resets_at: R(15) },
          { label: "Claude and GPT models · 5-hour", used: 35, limit: 100, unit: "%", resets_at: null }],
        account: acct() },
      "agy-api": { source: "Antigravity Cloud Code quota (agy login)", at: NOW, windows: [], account: acct({ plan: "g1-pro-tier", plan_name: "Google AI Pro", paid_tier: "g1-ultra-tier", workspace: true }) },
      kimi: { error: "agy quota unknown (agy usage: not signed in, says the CLI)", at: NOW,
        account: { email: "old@example.com", plan: null, plan_name: null, paid_tier: null, workspace: null, signed_in: false } },
      grok: { error: "x", at: NOW, account: { email: null, plan: "standard-tier", plan_name: "Standard", paid_tier: null, workspace: null, signed_in: null } },
      zai: { error: "x", at: NOW, account: { email: "z@example.com", plan: null, plan_name: null, paid_tier: null, workspace: null, signed_in: null, error: "loadCodeAssist HTTP 503" } },
      local: { error: "x", at: NOW, account: { email: null, plan: null, plan_name: null, paid_tier: null, workspace: null, signed_in: null, error: "loadCodeAssist HTTP 503" } },
      minimax: { source: "x", at: NOW, account: { email: null, plan: null, plan_name: null, paid_tier: null, workspace: null, signed_in: null },
        windows: [{ label: "MCP tools 1 month", used: 11, limit: 4000, unit: "calls", resets_at: 42 }] } };
    const { page, close } = await open(browser, { quota });
    await card(page, "agy").waitFor();
    const agy = await card(page, "agy").innerText();
    assert.match(agy, /Antigravity account user@example\.com · free-tier \(Antigravity\) · paid tier: g1-pro-tier/, "the card names the signed-in account and its plan");
    assert.doesNotMatch(agy, /upgrade/i, "`paidTier` is named as what the vendor put there, never promised as a next tier");
    assert.match(agy, /Gemini Models · weekly\s+10%/); assert.match(agy, /90% left · resets in/);
    assert.doesNotMatch(agy, /workspace/i);
    // A window name longer than the meter's short label column takes its own full-width row instead of wrapping.
    const long = await card(page, "agy").locator(".meter.long").count();
    assert.equal(long, 2, "both of these vendor window names are long ones");
    const top = await card(page, "agy").locator(".meter.long").first().evaluate((m) => {
      const [name, track, pct] = m.children;
      const mid = (el) => { const r = el.getBoundingClientRect(); return r.top + r.height / 2; };
      return { nameMid: mid(name), trackMid: mid(track), pctMid: mid(pct), trackWidth: track.getBoundingClientRect().width, pctWidth: pct.getBoundingClientRect().width };
    });
    assert.ok(top.nameMid < top.trackMid, "the name has its own row above");
    assert.ok(Math.abs(top.trackMid - top.pctMid) < 1, "the track and its percentage share a row (centres aligned: the bar is 7px tall, the text taller)");
    assert.ok(top.trackWidth > top.pctWidth * 10, "the track takes the full width beside a narrow percentage column");
    const direct = await card(page, "agy-api").innerText();
    assert.match(direct, /user@example\.com · g1-pro-tier \(Google AI Pro\) · paid tier: g1-ultra-tier/);
    assert.match(direct, /Google Workspace account/, "each card shows its own session's account, not a copy of the other's");
    assert.match(direct, /Quota: unknown/, "no windows on this snapshot: unknown, not zero");
    // The CLI saying so is the only thing that marks an account signed out; the quota is unknown, the account is not.
    const old = await card(page, "kimi").innerText();
    assert.match(old, /old@example\.com/); assert.match(old, /not signed in, says the CLI/); assert.match(old, /signed out/); assert.match(old, /plan unknown/);
    // A plan is shown even when the email is missing; a failed plan read says why; a bad reset time never prints NaN.
    const noEmail = await card(page, "grok").innerText();
    assert.match(noEmail, /Antigravity account standard-tier \(Standard\)/, "the plan does not depend on an email");
    assert.match(await card(page, "zai").innerText(), /z@example\.com · plan unknown \(loadCodeAssist HTTP 503\)/, "a failed plan read says why");
    // With neither an email nor a plan there is no account to name: no account line, never a bare "plan unknown".
    assert.doesNotMatch(await card(page, "local").innerText(), /Antigravity account|plan unknown/);
    const bad = await card(page, "minimax").innerText();
    assert.doesNotMatch(bad, /NaN/); assert.match(bad, /11 of 4000 calls used/);
    await close();
    // Every field comes from a vendor reply or a credential file, so all of it is escaped.
    const hostile = { account: { email: "<img src=x onerror=alert(1)>@example.com", plan: "<b>free-tier</b>", plan_name: "<script>x</script>",
                                 paid_tier: "<i>Ultra</i>", workspace: true, error: "<u>503</u>", signed_in: false } };
    const hostilePage = await open(browser, { quota: { agy: { source: "x", at: NOW, windows: [], account: hostile.account } } });
    await card(hostilePage.page, "agy").waitFor();
    const html = await card(hostilePage.page, "agy").innerHTML();
    assert.doesNotMatch(html, /<img src=x|<script>|<b>free-tier|<i>Ultra|<u>503/, "vendor text never becomes markup");
    assert.equal(await hostilePage.page.locator("#accounts img[src=x]").count(), 0);
    await hostilePage.close();
    console.log("ok antigravity account");
  }
  {
    const { page, close } = await open(browser, { stall: true });
    await page.waitForTimeout(300);
    assert.equal(await page.locator("#accounts .card").count(), 0, "nothing rendered while state is in flight");
    assert.match(await page.locator("#accounts").innerText(), /Loading/);
    await close();
    console.log("ok loading");
  }
  {
    const { page, close } = await open(browser, { hash: "models" });
    const catalog = page.locator("#catalog");
    await catalog.locator("[data-model]").first().waitFor();
    const all = await catalog.locator("[data-model]").evaluateAll((els) => els.map((e) => e.dataset.model));
    assert.deepEqual(all.sort(), ["claude-opus-5", "gemini-3-pro", "gpt-6.1-sol"], "every model of every signed-in backend is listed");
    assert.match(await catalog.innerText(), /Kimi[\s\S]*not signed in/i, "a backend with no models says why");
    assert.match(await page.locator("#catalog-count").innerText(), /3 models/);
    await page.fill("#catalog-filter", "sol");
    assert.deepEqual(await catalog.locator("[data-model]:visible").evaluateAll((els) => els.map((e) => e.dataset.model)), ["gpt-6.1-sol"]);
    await close();
    console.log("ok model catalog");
  }
  {
    const { page, close } = await open(browser, { stall: true, hash: "models" });
    await page.waitForTimeout(300);
    assert.equal(await page.locator("#catalog [data-model]").count(), 0, "no catalog while state is in flight");
    assert.match(await page.locator("#catalog").innerText(), /Loading/);
    await close();
    console.log("ok catalog loading");
  }
  {
    const posted = [];
    const onConfig = (state, change) => {
      posted.push(change);
      if (change.api_keys.create) return { ...state, api_base: "http://proxy.test:9", created_key: "ccp-full-secret",
        api_keys: [{ id: "abc123", name: change.api_keys.create, prefix: "ccp-full", created: "2026-11-04T00:00:00+00:00" }] };
      return { ...state, api_keys: [] };
    };
    const { page, close } = await open(browser, { hash: "keys", onConfig });
    await page.locator("#keys").getByText("No API keys yet").waitFor();
    await page.fill("#key-name", "laptop");
    await page.click("#key-form button");
    await page.locator("#key-created").getByText("ccp-full-secret").first().waitFor();
    assert.match(await page.locator("#key-created").innerText(), /ANTHROPIC_BASE_URL=http:\/\/proxy\.test:9\s+ANTHROPIC_API_KEY=ccp-full-secret/);
    assert.doesNotMatch(await page.locator("#keys").innerText(), /ccp-full-secret/, "the list shows only the prefix");
    await page.click("[data-revoke]");
    await page.locator("#keys").getByText("No API keys yet").waitFor();
    assert.deepEqual(posted, [{ api_keys: { create: "laptop" } }, { api_keys: { revoke: "abc123" } }]);
    await close();
    console.log("ok api keys");
  }
  {
    const bucket = { ...empty, requests: 2, tokens_reported: 1, tokens: { input: 10, cache_read: 20, output: 5 } };
    const usageBreakdown = { traffic_db: true, tokens_recorded: true,
      total: { ...bucket, sessions: 1, hosts: 1 }, by_host: [], by_account: [], by_session: [],
      by_key: [{ ...bucket, api_key: "laptop <script>" }, { ...empty, requests: 1, api_key: "Unknown / pre-key" }] };
    const { page, close } = await open(browser, { hash: "usage", usageBreakdown });
    await page.locator("#usage-keys tbody tr").first().waitFor();
    assert.match(await page.locator("#usage-keys").innerText(), /laptop <script>/);
    assert.match(await page.locator("#usage-keys").innerText(), /Unknown \/ pre-key/);
    assert.equal(await page.locator("#usage-keys script").count(), 0);
    assert.match(await page.locator("#usage-keys tbody tr").last().innerText(), /unknown/i);
    await close();
    const pending = await open(browser, { hash: "usage", usageBreakdown, stall: true });
    assert.match(await pending.page.locator("#usage-keys").innerText(), /Loading/);
    assert.equal(await pending.page.locator("#usage-keys tbody tr").count(), 0);
    await pending.close();
    console.log("ok API-key usage and loading");
  }
} finally {
  await browser.close();
}
