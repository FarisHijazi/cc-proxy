// Real-DOM check of the "fastest" strategy and each account's recent speed table, through the real dashboard server
// on a TEMP accounts file and a TEMP traffic database (no logins, no network, no inference).
// Run: node tests/account_ui_speed_test.mjs
// Env: PLAYWRIGHT_DIR (default ~/Projects/gittok), CHROMIUM.
import assert from "node:assert/strict";
import { once } from "node:events";
import { createInterface } from "node:readline";
import { execFileSync, spawn } from "node:child_process";
import { createRequire } from "node:module";
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const { chromium } = createRequire(join(process.env.PLAYWRIGHT_DIR || join(homedir(), "Projects/gittok"), "x.js"))("playwright");
const dir = mkdtempSync(join(tmpdir(), "ui-speed-")), file = join(dir, "accounts.json"), db = join(dir, "traffic.sqlite3");
// a@example.com answered opus at 50 tok/s after 2 s, ten minutes ago; b@example.com answered nothing.
execFileSync("python3", ["-I", "-c", `
import ast, re, sqlite3, sys, time
schema = ast.literal_eval(re.search(r'^SCHEMA = ("""[\\s\\S]*?""")', open(sys.argv[1]).read(), re.M)[1])
db = sqlite3.connect(sys.argv[2]); db.executescript(schema); now = time.time()
db.execute("INSERT INTO flows (id, started, finished, first_token, model, served_by, status, url, output_tokens) "
           "VALUES ('1', ?, ?, ?, 'claude-opus-5-5', 'a@example.com/claude-opus-5-5', 200, '/v1/messages', 400)",
           (now - 600, now - 590, now - 598))
db.commit()`, join(here, "../scripts/account_traffic.py"), db]);
writeFileSync(file, JSON.stringify({ main: "a@example.com", accounts: { "a@example.com": "1", "b@example.com": "2" },
  traffic_db: db, balance: { strategy: "session" }, renamed: { old: "a@example.com" } }));

const browser = await chromium.launch({ headless: true, executablePath: process.env.CHROMIUM || undefined });
let server;
try {
  server = spawn("python3", ["-I", join(here, "account_ui_serve_fixture.py"), file, "0"], { stdio: ["ignore", "pipe", "inherit"] });
  const lines = createInterface({ input: server.stdout });
  const [ready] = await once(lines, "line", { signal: AbortSignal.timeout(10000) });
  lines.close();
  const page = await (await browser.newContext({ viewport: { width: 1280, height: 3000 } })).newPage();
  const base = `http://127.0.0.1:${Number(ready)}`;
  const balance = () => JSON.parse(readFileSync(file, "utf8")).balance;

  await page.goto(`${base}/#accounts`);
  const a = page.locator("#accounts .card", { hasText: "Claude slot 1" }), b = page.locator("#accounts .card", { hasText: "Claude slot 2" });
  await a.locator("table.speed").waitFor();
  const rows = await a.locator("table.speed tbody tr").allInnerTexts();
  assert.deepEqual(rows.map((r) => r.split("\t").map((c) => c.trim())), [["claude-opus-5-5", "50", "2.00 s", "1"]]);
  assert.equal(await b.locator("table.speed").count(), 0, "no samples: no table, never zeros");

  await page.goto(`${base}/#routing`);
  await page.locator('#routing [data-s="fastest"]').click();
  await page.locator("#routing #metric").waitFor();
  assert.deepEqual(balance(), { strategy: "fastest" });
  assert.equal(await page.locator("#routing #metric").inputValue(), "tps", "tokens/s is the default");
  assert.equal(await page.locator("#routing #window").inputValue(), "60");
  await page.locator("#routing #metric").selectOption("ttft");
  await page.waitForFunction(() => document.querySelector("#routing #metric")?.value === "ttft");
  for (const end = Date.now() + 5000; balance().metric !== "ttft" && Date.now() < end;) await new Promise((r) => setTimeout(r, 50));
  await page.locator("#routing #window").fill("15");
  await page.locator("#routing #window").dispatchEvent("change");
  for (const end = Date.now() + 5000; balance().window_minutes !== 15 && Date.now() < end;) await new Promise((r) => setTimeout(r, 50));
  assert.deepEqual(balance(), { strategy: "fastest", metric: "ttft", window_minutes: 15 });
  await page.locator('#routing [data-s="round-robin"]').click();
  for (const end = Date.now() + 5000; balance().strategy !== "round-robin" && Date.now() < end;) await new Promise((r) => setTimeout(r, 50));
  assert.deepEqual(balance(), { strategy: "round-robin", metric: "ttft", window_minutes: 15 }, "options kept across a switch");
  assert.equal(await page.locator("#routing #metric").count(), 0, "options show only for fastest");
  await page.locator('#routing [data-s="fastest"]').click();
  await page.locator("#routing #metric").waitFor();
  await page.reload();
  await page.locator("#routing #metric").waitFor();
  assert.equal(await page.locator("#routing #metric").inputValue(), "ttft", "reload shows the saved metric");
  assert.equal(await page.locator("#routing #window").inputValue(), "15");
  assert.deepEqual(JSON.parse(readFileSync(file, "utf8")).renamed, { old: "a@example.com" }, "unrelated config untouched");

  await page.goto(`${base}/#accounts`);
  await a.locator("table.speed th", { hasText: "last 15 min" }).waitFor();
  assert.equal(await a.locator("table.speed tbody tr").count(), 1, "the call ten minutes ago is inside 15 minutes");
  if (process.env.SPEED_SCREENSHOT) await page.screenshot({ path: process.env.SPEED_SCREENSHOT, fullPage: true });
  console.log("ok speed table, fastest options save, reload");
} finally {
  await browser.close();
  server?.kill();
}
