// Browser-checks the phone page as Recur's website serves it (mise run site:phone) against two
// hosts over fake services that phones reach through n0's relays: pairing from the link,
// a call, a second host and back, revocation, the iPhone's scanned link and a pasted one. Needs the network.
// Task: mise run test:phone:site. SITE=<dir> checks another build; BROWSER=chromium|webkit one engine.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdtempSync, readFileSync } from "node:fs";
import { createServer } from "node:http";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { extname, join, normalize } from "node:path";
import { createInterface } from "node:readline";

const root = new URL("..", import.meta.url).pathname;
const require = createRequire(new URL("../src-web/package.json", import.meta.url));
const playwright = require("@playwright/test");
const { expect } = playwright;
const site = process.env.SITE || join(root, "src-web/dist/pair");
const engines = process.env.BROWSER ? [process.env.BROWSER] : ["webkit", "chromium"];

function host() {
  const tmp = mkdtempSync(join(tmpdir(), "recur-phone-site-"));
  const child = spawn(join(root, "target/debug/examples/phone"), [], {
    env: { ...process.env, RECUR_RELAY: "n0", RECUR_DATA_DIR: join(tmp, "data"), RECUR_WORKTREES_DIR: join(tmp, "worktrees") },
    stdio: ["pipe", "pipe", "inherit"],
  });
  const answers = [];
  const readers = [];
  createInterface({ input: child.stdout }).on("line", (line) => {
    let v;
    try {
      v = JSON.parse(line);
    } catch {
      return;
    }
    const r = readers.shift();
    if (r) r(v);
    else answers.push(v);
  });
  const read = () => answers.length ? Promise.resolve(answers.shift()) : new Promise((r) => readers.push(r));
  return {
    child,
    ready: read(),
    async cmd(name, args = {}) {
      child.stdin.write(`${JSON.stringify({ cmd: name, ...args })}\n`);
      const v = await read();
      assert.ok(!v.error, `${name}: ${v.error}`);
      return v.ok;
    },
  };
}

const TYPES = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".wasm": "application/wasm", ".svg": "image/svg+xml", ".png": "image/png", ".ttf": "font/ttf", ".webmanifest": "application/manifest+json" };
const requests = [];
const web = createServer((req, res) => {
  requests.push(req.url);
  const path = decodeURIComponent(new URL(req.url, "http://x").pathname);
  if (!path.startsWith("/pair/")) return res.writeHead(404).end();
  const file = normalize(join(site, path.slice("/pair/".length) || "index.html"));
  try {
    const body = readFileSync(file.endsWith("/") ? join(file, "index.html") : file);
    res.writeHead(200, { "content-type": TYPES[extname(file)] || "text/html" }).end(body);
  } catch {
    res.writeHead(404).end();
  }
});
await new Promise((r) => web.listen(0, "127.0.0.1", r));
const page0 = `http://localhost:${web.address().port}/pair/`;

const [a, b] = [host(), host()];
const [{ node: nodeA }, { node: nodeB }] = await Promise.all([a.ready, b.ready]);
assert.match(nodeA, /^[0-9a-f]{64}$/);
const link = async (h, node) => `${page0}#pair=${await h.cmd("pair")}&host=${node}`;
/** As a scanned code does: a new load, not a change of fragment. */
const open = async (page, url) => {
  await page.goto("about:blank");
  await page.goto(url);
};

const errors = [];
try {
  for (const engine of engines) {
    const browser = await playwright[engine].launch({ headless: true });
    const context = await browser.newContext({ viewport: { width: 390, height: 844 }, isMobile: engine !== "webkit" });
    const page = await context.newPage();
    page.on("pageerror", (e) => errors.push(`${engine}: ${e.message}`));
    page.on("console", (m) => m.type() === "error" && !/relay|WebSocket|Failed to load resource/.test(m.text()) && errors.push(`${engine}: ${m.text()}`));
    const inbox = page.getByRole("heading", { name: "Inbox" });

    // ---- the website's page without a link ----
    await page.goto(page0);
    await expect(page.getByText("scan its QR code here, or paste its link")).toBeVisible();
    await expect(page.getByRole("button", { name: "Scan QR code" })).toBeVisible();

    // ---- pairing from the link, and a call ----
    const first = await link(a, nodeA);
    const code = new URLSearchParams(first.split("#")[1]).get("pair");
    await open(page, first);
    await expect(inbox).toBeVisible({ timeout: 30_000 });
    assert.ok(!requests.some((r) => r.includes(code) || r.includes(nodeA)), "the fragment never reaches the website");
    assert.equal(JSON.parse(await page.evaluate(() => localStorage.getItem("recur.peer"))).node, nodeA);
    await expect(page.locator(".screen:not(.off) h2.group").first()).toBeVisible();

    // ---- a second host, and back ----
    await open(page, await link(b, nodeB));
    await expect(inbox).toBeVisible({ timeout: 30_000 });
    assert.equal(JSON.parse(await page.evaluate(() => localStorage.getItem("recur.peer"))).node, nodeB);
    await page.evaluate(() => { location.hash = "#/settings"; });
    await expect(page.getByText("Other hosts")).toBeVisible();
    await page.getByRole("button", { name: "Open" }).click();
    await expect(inbox).toBeVisible({ timeout: 30_000 });
    assert.equal(JSON.parse(await page.evaluate(() => localStorage.getItem("recur.peer"))).node, nodeA);

    // ---- revoked: refused, and the other host is offered ----
    await a.cmd("revoke");
    await expect(page.getByRole("heading", { name: "Pair again" })).toBeVisible({ timeout: 30_000 });
    await expect(page.getByText("Or open a host this device is paired with")).toBeVisible();
    await page.getByRole("button", { name: "Open" }).click();
    await expect(inbox).toBeVisible({ timeout: 30_000 });

    // ---- iPhone Safari: copy the link, scan the QR code in the installed app ----
    if (engine === "webkit") {
      const phone = await browser.newContext({
        viewport: { width: 390, height: 844 },
        userAgent: "Mozilla/5.0 (iPhone; CPU iPhone OS 26_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Mobile/15E148 Safari/604.1",
      });
      const safari = await phone.newPage();
      await safari.addInitScript(() => {
        Object.defineProperty(navigator, "clipboard", { value: { writeText: async (t) => { globalThis.copied = t; } } });
      });
      const ios = await link(b, nodeB);
      await safari.goto(ios);
      await expect(safari.getByText("install Recur first")).toBeVisible();
      await safari.getByRole("button", { name: "Copy" }).click();
      const copied = await safari.evaluate(() => globalThis.copied);
      assert.equal(copied, ios);
      // The installed app opens without the fragment: the code alone cannot pair, its QR code can.
      const app = await (await browser.newContext({ viewport: { width: 390, height: 844 } })).newPage();
      // A camera that shows the host's QR code.
      await app.addInitScript((rows) => {
        Object.defineProperty(navigator, "mediaDevices", { value: { getUserMedia: async () => {
          const scale = 6, side = (rows.length + 8) * scale;
          const canvas = Object.assign(document.createElement("canvas"), { width: side, height: side });
          const g = canvas.getContext("2d");
          const draw = () => {
            g.fillStyle = "#fff";
            g.fillRect(0, 0, side, side);
            g.fillStyle = "#000";
            rows.forEach((row, y) => [...row].forEach((m, x) => m === "1" && g.fillRect((x + 4) * scale, (y + 4) * scale, scale, scale)));
          };
          draw();
          setInterval(draw, 100);
          return canvas.captureStream(10);
        } } });
      }, await b.cmd("qr", { text: copied }));
      await app.goto(page0);
      await app.getByLabel("Code").fill(new URLSearchParams(copied.split("#")[1]).get("pair"));
      await app.getByRole("button", { name: "Pair this device" }).click();
      await expect(app.getByText("The code alone does not name the host")).toBeVisible();
      await app.getByRole("button", { name: "Scan QR code" }).click();
      await expect(app.getByRole("heading", { name: "Inbox" })).toBeVisible({ timeout: 30_000 });
    }

    // ---- a link pasted into the code field ----
    const pasted = await (await browser.newContext({ viewport: { width: 390, height: 844 } })).newPage();
    await pasted.goto(page0);
    await pasted.getByLabel("Code").fill(await link(b, nodeB));
    await pasted.getByRole("button", { name: "Pair this device" }).click();
    await expect(pasted.getByRole("heading", { name: "Inbox" })).toBeVisible({ timeout: 30_000 });
    await browser.close();
    console.log(`${engine}: ok`);
  }
} finally {
  a.child.kill();
  b.child.kill();
  web.close();
}
assert.deepEqual(errors, []);
