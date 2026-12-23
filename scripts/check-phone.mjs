// Browser-checks the phone page against a real listener over fake services
// (crates/remote/examples/phone.rs). Uses src-web's Playwright. Task: mise run test:phone.
// SHOTS=<dir> also writes 390x844 screenshots of every screen, light and dark. BROWSER=webkit runs
// it on WebKit, without what needs a push service.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdirSync, mkdtempSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";

const root = new URL("..", import.meta.url).pathname;
const require = createRequire(new URL("../src-web/package.json", import.meta.url));
const playwright = require("@playwright/test");
const { expect } = playwright;
const engine = process.env.BROWSER || "chromium";

const tmp = mkdtempSync(join(tmpdir(), "recur-phone-"));
const host = spawn("cargo", ["run", "-q", "-p", "recur-remote", "--example", "phone"], {
  cwd: root,
  env: { ...process.env, RECUR_DATA_DIR: join(tmp, "data"), RECUR_WORKTREES_DIR: join(tmp, "worktrees") },
  stdio: ["pipe", "pipe", "inherit"],
});
const answers = [];
const readers = [];
createInterface({ input: host.stdout }).on("line", (line) => {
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
async function cmd(name, args = {}) {
  host.stdin.write(`${JSON.stringify({ cmd: name, ...args })}\n`);
  const v = await read();
  assert.ok(!v.error, `${name}: ${v.error}`);
  return v.ok;
}

const { ready: url } = await read();
const shots = process.env.SHOTS;
if (shots) mkdirSync(shots, { recursive: true });

const browser = await playwright[engine].launch({
  headless: true,
  executablePath: process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH,
});
const context = await browser.newContext({
  viewport: { width: 390, height: 844 },
  deviceScaleFactor: 2,
  isMobile: true,
  hasTouch: true,
  reducedMotion: "reduce",
});
await context.addInitScript(() => {
  globalThis.ran = [];
  for (const f of ["alert", "confirm", "prompt", "open"]) globalThis[f] = (...a) => globalThis.ran.push([f, ...a]);
});
// Headless Chromium has no push service: this stands in for one.
await context.addInitScript(() => {
  if (!globalThis.PushManager) return;
  const b64 = (a) => btoa(String.fromCharCode(...a)).replace(/\+/g, "-").replace(/\//g, "_").replace(/=/g, "");
  let sub = null;
  PushManager.prototype.getSubscription = async () => sub;
  PushManager.prototype.subscribe = async (options) => {
    const pair = await crypto.subtle.generateKey({ name: "ECDH", namedCurve: "P-256" }, true, ["deriveBits"]);
    const point = new Uint8Array(await crypto.subtle.exportKey("raw", pair.publicKey));
    sub = {
      options,
      toJSON: () => ({ endpoint: "http://127.0.0.1:9/push/secret", keys: { p256dh: b64(point), auth: b64(new Uint8Array(16)) } }),
      unsubscribe: async () => {
        sub = null;
      },
    };
    return sub;
  };
  globalThis.Notification.requestPermission = async () => "granted";
  Object.defineProperty(globalThis.Notification, "permission", { get: () => (sub ? "granted" : "default") });
});
const page = await context.newPage();
const errors = [];
const requests = [];
const sockets = [];
page.on("pageerror", (e) => errors.push(e.message));
page.on("console", (m) => {
  // WebKit's screenshots inject a style, which the policy refuses.
  if (m.type() === "error" && !/ERR_CONNECTION_REFUSED|ERR_INTERNET_DISCONNECTED|ERR_FAILED|Could not connect|Refused to apply a stylesheet/.test(m.text())) errors.push(m.text());
});
page.on("request", (r) => requests.push(r.url()));
const frames = [];
page.on("websocket", (w) => {
  sockets.push(w.url());
  w.on("framesent", (f) => frames.push(f.payload));
});

async function shot(name) {
  if (!shots) return;
  await page.evaluate(() => document.fonts.ready);
  for (const scheme of ["light", "dark"]) {
    await page.emulateMedia({ colorScheme: scheme });
    await page.waitForTimeout(80);
    await page.screenshot({ path: join(shots, `${name}-${scheme}.png`) });
  }
}

const at = (selector) => page.locator(`.screen:not(.off) ${selector}`);
const icons = new Set();
const go = async (hash) => {
  for (const id of await page.evaluate(() => [...document.querySelectorAll("use")].map((u) => u.getAttribute("href")))) icons.add(id);
  await page.evaluate((h) => { location.hash = h; }, hash);
  await page.waitForTimeout(150);
};
const tab = (name) => page.locator(`#tabs [data-tab="${name}"]`).click();
const back = () => at(".back").click();
const sheet = page.locator(".layer:not([inert]) .sheet").last();
const chip = (scope, label) => scope.locator(`.pick[aria-label^="${label}:"]`);
/** Opens a picker chip and taps the choice with this value. */
const choose = async (pick, value) => {
  await pick.click();
  await sheet.locator(`.menu button[value="${value}"]`).click();
  await expect(pick).toHaveAttribute("value", value);
};
/** Opens a picker chip, checks its sheet, and closes it again. */
const peek = async (pick, check) => {
  await pick.click();
  await check(sheet);
  await page.keyboard.press("Escape");
};
const message = at(".composer textarea");
const calls = (name) => cmd("calls", { name });
const overflow = () => page.evaluate(() => [...document.querySelectorAll("html, #app, #stage, #tabs, .screen:not(.off) .bar, .screen:not(.off) .body, .screen:not(.off) .foot, .sheet, .sheet-body")]
  .filter((el) => el.scrollWidth > el.clientWidth + 1 && !el.matches('[data-screen="diff"] .body'))
  .map((el) => el.className || el.tagName));

try {
  // ---- pairing ----
  await page.goto(url);
  await expect(page.getByRole("heading", { name: "Pair with this host" })).toBeVisible();
  const code = await cmd("pair");
  const field = page.getByLabel("Code");
  await field.pressSequentially("aaaa aaaa");
  await expect(field).toHaveValue("AAAA-AAAA");
  await page.getByRole("button", { name: "Pair this device" }).click();
  await expect(page.getByRole("alert")).toContainText("code is wrong or expired");
  await shot("01-pair");
  errors.length = 0; // The 403 above.
  await page.goto(`${url}/?again#pair=${code}`);
  await expect(page.getByRole("heading", { name: "Inbox" })).toBeVisible();
  assert.equal(new URL(page.url()).hash, "#/inbox");
  assert.ok(!requests.some((r) => r.includes(code)), "the code never reaches a URL the host sees");
  const token = await page.evaluate(() => localStorage.getItem("recur.token"));
  assert.match(token, /^[0-9a-f]{64}$/);

  // ---- inbox ----
  const groups = at("h2.group");
  await expect(groups).toHaveText(["Needs you 2", "Working 2", "Pick up 1", "Elsewhere 2"]);
  await expect(page.locator("#tabs .badge")).toHaveText("2");
  await shot("02-inbox");
  // What paints first next time has names and counts, and nothing anyone said or ran.
  const kept = () => page.evaluate(() => localStorage.getItem("recur.lists"));
  await expect.poll(kept).toContain("Add Apple");
  assert.ok(!/paused on a decision|now"|permissions|questions|escalat.*question/.test(await kept()), await kept());

  // ---- Ask Recur ----
  await tab("recur");
  await expect(page.getByRole("heading", { name: "Ask Recur" })).toBeVisible();
  await expect(at(".transcript .empty")).toContainText("start a workspace");
  await shot("02a-ask-recur");
  // Ask Recur is always Ask: a model and effort, no mode or Simplify.
  await at(".pick.choices").click();
  await expect(sheet.locator("h2")).toHaveText("Select model");
  await expect(sheet.locator(".pick.model")).toBeVisible();
  await expect(sheet.locator(".pick.mode, .pick.simplify")).toHaveCount(0);
  await shot("02b-ask-recur-model");
  await page.keyboard.press("Escape");
  await expect(sheet).toHaveCount(0);
  // Another of its chats opens in the same tab.
  await at(".bar button[aria-label='New chat']").click();
  const switcher = at(".bar button.heading");
  await expect(switcher).toContainText("New chat");
  await expect(at(".chat-tabs")).toHaveCount(0);
  await expect(page.locator("#tabs [data-tab=recur][aria-current]")).toHaveCount(1);
  await shot("02c-ask-recur-title");
  await switcher.click();
  await expect(sheet.locator("h2")).toHaveText("Chats");
  await expect(sheet.locator(".chats [aria-current]")).toHaveText("New chat");
  await expect(sheet.locator(".chats .close")).toHaveCount(2);
  await shot("02d-ask-recur-chats");
  await sheet.getByRole("button", { name: "Ask Recur", exact: true }).click();
  await expect(switcher).toHaveText("Ask Recur");
  await switcher.click();
  await sheet.getByRole("button", { name: "New chat", exact: true }).click();
  await expect(switcher).toContainText("New chat");
  // Its events carry no workspace, and still stream.
  await expect(async () => {
    await cmd("emit", { name: "session.delta", data: { code: "AP2", text: "Streaming answer", replace: true } });
    await expect(at(".md.live")).toContainText("Streaming answer", { timeout: 500 });
  }).toPass({ timeout: 5000 });
  await switcher.click();
  await sheet.getByRole("button", { name: "Close New chat" }).click();
  await expect(switcher).toHaveCount(0);
  await expect(at(".md.live")).toHaveCount(0);
  await at(".bar button[aria-label='New chat']").click();
  await expect(switcher).toContainText("New chat");
  await switcher.click();
  await sheet.getByRole("button", { name: "Ask Recur", exact: true }).click();
  await expect(switcher).toHaveText("Ask Recur");
  await switcher.click();
  await sheet.getByRole("button", { name: "Close New chat" }).click();
  await expect(switcher).toHaveCount(0);

  // ---- workspaces ----
  await tab("workspaces");
  const ws = (title) => at(".ws", { hasText: title });
  await expect(at(".project-head .name")).toHaveText(["storefront", "payments-api", "marketing-site"]);
  await expect(at(".ws.nested")).toHaveCount(3);
  await expect(at(".ws.nested.last")).toHaveCount(1);
  await cmd("finish", { ws: "LOOP-2224", code: "PA" });
  await expect(at(".ws").filter({ hasText: "Fix flaky E2E tests" }).locator(".badge")).toHaveText("1");
  await shot("03-workspaces");
  await at(".sched").click();
  await expect(at(".ws")).toHaveCount(17);
  await at(".project-head").nth(1).click();
  await expect(at(".ws")).toHaveCount(11);
  await page.reload();
  await expect(at(".ws")).toHaveCount(11);
  await at(".project-head").nth(1).click();
  await page.getByRole("searchbox").fill("dark");
  await expect(at(".ws")).toHaveCount(1);
  await page.getByRole("searchbox").fill("");
  // The desktop's view options, kept by this phone.
  const view = async (name) => {
    await page.getByRole("button", { name: "View options" }).click();
    await sheet.getByRole("button", { name }).click();
  };
  await view("Group by status");
  const statuses = ["In progress7", "In review2", "Done2", "Working copies3"];
  await expect(at(".group-head")).toHaveText(statuses);
  await expect(at(".ws")).toHaveCount(9);
  await shot("03-workspaces-by-status");
  // A merge moves its row to Done, and news of a PR brings its chip.
  const href = await at(".group-of").first().locator(".ws").first().getAttribute("href");
  await cmd("emit", { name: "workspace.updated", data: { workspaceId: decodeURIComponent(href.split("/")[2]), state: "merged" } });
  await expect(at(".group-head")).toHaveText(["In progress6", "In review2", "Done3", "Working copies3"]);
  const homes = () => frames.filter((f) => f.includes('"phone.home"')).length;
  const asked = homes();
  await cmd("emit", { name: "pr.updated", data: { prId: "7" } });
  await expect.poll(homes).toBeGreaterThan(asked);
  await page.reload();
  await expect(at(".group-head")).toHaveText(statuses);
  await view("Group by project");
  await view("Show 1 hidden project");
  await expect(at(".project-head .name")).toHaveText(["storefront", "payments-api", "marketing-site", "old-docs"]);
  // A new workspace asked for in a hidden project stays in that project.
  await page.evaluate(async () => (await import(new URL("create.js", document.querySelector("script[type=module]").src))).open("old-docs"));
  await expect(chip(sheet, "Project")).toHaveAttribute("aria-label", /old-docs/);
  await page.keyboard.press("Escape");
  await expect(sheet).toHaveCount(0);
  await view("Hide hidden projects");
  await expect(at(".project-head .name")).toHaveCount(3);
  // A long press, or a second button, opens what may be done.
  await at(".ws").filter({ hasText: "Add Apple" }).click({ button: "right" });
  await expect(sheet.getByRole("heading")).toHaveText("Add Apple & Google sign-in");
  await shot("04-workspace-actions");
  await sheet.getByRole("button", { name: "Stop" }).click();
  await expect(sheet.getByRole("heading")).toHaveText("Stop Add Apple & Google sign-in?");
  assert.deepEqual(await calls("stop_workspace"), []);
  await sheet.getByRole("button", { name: "Stop the agents and the workflow" }).click();
  await expect.poll(() => calls("stop_workspace")).toEqual([{ ws: "LOOP-2231" }]);
  await at(".ws").filter({ hasText: "Migrate analytics" }).click({ button: "right" });
  await sheet.getByRole("button", { name: "Mark as read" }).click();
  await expect(sheet).toHaveCount(0);
  // Back closes a sheet before it leaves the screen.
  await at(".ws").filter({ hasText: "Dark mode" }).click({ button: "right" });
  await expect(sheet).toBeVisible();
  await page.goBack();
  await expect(sheet).toHaveCount(0);
  await expect(at(".bar h1")).toHaveText("Workspaces");

  // ---- chat ----
  await cmd("unseen", { ws: "LOOP-2231", code: "PA2" });
  await at(".ws").filter({ hasText: "Add Apple" }).click();
  await expect(at(".md strong").first()).toHaveText("eight-second timeout");
  await expect.poll(() => cmd("focus")).toEqual(["LOOP-2231", "PA"]);
  const workspaceActions = at(".bar button[aria-label='Workspace actions']");
  await expect(at(".chat-tabs")).toHaveCount(0);
  await expect(switcher).toContainText("Session refresh");
  await expect(switcher.locator(".new")).toBeVisible();
  await expect(at(".turn-end").first()).toContainText("completed in 42s");
  await expect(at(".findings").first()).toContainText("session.go:37–41");
  await expect(at(".card .file")).toHaveCount(3);
  await expect(at(".steps-head").first()).toHaveText("7 tool calls · 1 thought · 2 files · compaction");
  await shot("05-chat");
  await switcher.click();
  await expect(sheet.locator(".chat button:first-child")).toHaveText(["Workflow", "Session refresh", "Review", "Plan the rollout to every region"]);
  await expect(sheet.locator(".chats [aria-current]")).toHaveText("Session refresh");
  await expect(sheet.locator(".chat:has(.new)")).toHaveText("Review");
  await expect(sheet.locator(".facts")).toHaveCount(0);
  await shot("05a-workspace-chats");
  await page.keyboard.press("Escape");
  await expect(sheet).toHaveCount(0);
  await at(".turn-end").first().getByRole("button", { name: "Fork" }).click();
  await expect(sheet.locator(".menu button")).toHaveText(["Fork chat", "Fork to new workspace"]);
  await page.keyboard.press("Escape");
  await at(".turn-end").first().getByRole("button", { name: "Reset to here" }).click();
  await expect(sheet).toContainText("Reset to this point?");
  await sheet.getByRole("button", { name: "Reset" }).click();
  await expect.poll(async () => (await calls("reset_workspace_chat")).map((c) => [c.ws, c.code])).toEqual([["LOOP-2231", "PA"]]);
  await at(".turn-end").first().getByRole("button", { name: "Fork" }).click();
  await sheet.getByRole("button", { name: "Fork chat" }).click();
  await expect.poll(async () => (await calls("fork_workspace_chat")).map((c) => [c.ws, c.code])).toEqual([["LOOP-2231", "PA"]]);
  await expect(switcher).toContainText("New chat");
  await switcher.click();
  await expect(sheet.locator(".chat")).toHaveCount(5);
  await expect(sheet.locator(".chats [aria-current]")).toHaveText("New chat");
  await sheet.getByRole("button", { name: "Session refresh", exact: true }).click();
  await expect(at(".md strong").first()).toHaveText("eight-second timeout");
  await at(".steps-head").first().click();
  const compacted = at(".step").filter({ hasText: "Context compacted" });
  await expect(compacted).toContainText("was 182");
  await compacted.scrollIntoViewIfNeeded();
  await shot("05b-steps-open");
  await at(".step").filter({ hasText: "Edited main.go" }).click();
  await expect(sheet.locator(".dl.add").first()).toContainText("context.WithTimeout");
  await expect(sheet.locator(".loc")).toHaveText("src/main.go");
  await shot("06-step-edit");
  await sheet.getByRole("button", { name: "Close" }).click();
  await at(".step[data-state=err]").click();
  await expect(sheet).toContainText("deadline not set");
  assert.ok(!(await sheet.textContent()).includes("{"), "no raw input");
  await page.keyboard.press("Escape");
  await expect(sheet).toHaveCount(0);
  await workspaceActions.click();
  await expect(sheet).toContainText("recur/oauth-checkout");
  await expect(sheet.locator(".chats")).toHaveCount(0);
  await expect(sheet.locator(".plan li")).toHaveCount(3);
  await shot("07-workspace-sheet");
  await page.goBack();
  // Hold the reply until the viewer is visible. Only the sandbox can run the artifact.
  await page.evaluate(async () => {
    const src = document.querySelector('script[type="module"]').src;
    const { app } = await import(src);
    const nav = await import(new URL("nav.js", src));
    nav.top().info.artifacts = [{ id: "demo", kind: "html", title: "Demo report" }];
    const call = app.call;
    app.call = (method, args) => {
      if (method !== "phone.artifact") return call(method, args);
      app.call = call;
      return new Promise((resolve) => { window.finishArtifact = resolve; });
    };
  });
  await workspaceActions.click();
  await sheet.getByRole("button", { name: "Demo report" }).click();
  await expect(sheet.getByRole("status")).toContainText("Loading");
  await page.evaluate(() => window.finishArtifact({
    text: `<style>h1 { color: red }</style><h1>Report</h1>
      <script>try { parent.document.title = "escaped" } catch { document.querySelector("h1").append(" ready") }</script>`,
  }));
  const report = page.frameLocator("#sheets iframe").getByRole("heading");
  await expect(report).toHaveText("Report ready");
  await expect(report).toHaveCSS("color", "rgb(255, 0, 0)");
  await expect(sheet.getByRole("status")).toHaveCount(0);
  await page.goBack();
  await expect(sheet).toHaveCount(0);
  // What an idle chat waits on, a subagent as the desktop words it, and a process's output.
  await expect(at(".working")).toContainText("Running in background: preview · Waiting for 1 subagent… · Checking back in");
  await expect(at(".working")).toContainText("check the preview build");
  await at(".steps-head").nth(1).click();
  await expect(at(".step").filter({ hasText: "Ran a subagent" })).toContainText("Explore · haiku");
  await expect(at(".step").filter({ hasText: "Check back in 1 h · check the preview build" })).toHaveCount(1);
  if (shots) await at(".working").scrollIntoViewIfNeeded();
  await shot("07a-waits");
  await at(".working .proc").click();
  await expect(sheet).toContainText("http://localhost:5173/");
  await expect(sheet.locator(".loc")).toHaveText("Running");
  await shot("07a-background-output");
  await page.keyboard.press("Escape");
  await expect(sheet).toHaveCount(0);

  // The last turn's context fill, as the desktop's composer ring.
  await at(".meter").click();
  await expect(sheet).toContainText("143k/200k");
  await shot("07b-context-sheet");
  await page.goBack();

  // Mode, model and effort for the next message, from the host's catalog, behind one chip.
  await at(".pick.choices").click();
  await shot("07a-choices-sheet");
  // Autopilot picks the workflow and policy it runs instead of a model and effort.
  await choose(sheet.locator(".pick.mode"), "loop");
  await expect(chip(sheet, "Workflow")).toBeVisible();
  await expect(chip(sheet, "Policy")).toBeVisible();
  await expect(sheet.locator(".pick.effort")).toHaveCount(0);
  await shot("08a-autopilot-picks");
  await choose(sheet.locator(".pick.mode"), "ask");
  await peek(sheet.locator(".pick.model"), async (s) => {
    await shot("08a-model-sheet");
    await s.getByRole("searchbox").fill("haiku");
    await expect(s.locator(".menu button")).toHaveText(["Haiku 4.5"]);
  });
  // Every flag of the model is a chip, not only its effort.
  await expect(chip(sheet, "Context")).toHaveCount(0);
  await choose(sheet.locator(".pick.model"), "claude-code/claude-opus-4-6");
  await choose(chip(sheet, "Context"), "1m");
  await expect(chip(sheet, "Effort")).toHaveAttribute("value", "high");
  await shot("08b-model-flags");
  const simplify = sheet.getByRole("button", { name: "Simplify" });
  await expect(simplify).toHaveAttribute("aria-pressed", "true");
  await simplify.click();
  await expect(sheet.getByRole("button", { name: "Simplify" })).toHaveAttribute("aria-pressed", "false");
  await page.keyboard.press("Escape");
  await expect(at(".pick.choices")).toHaveAttribute("aria-label", /^Ask, Opus 4\.6, High · 1M$/);
  await expect(at(".pick.choices .effort")).toHaveText("High · 1M");
  await shot("08b-flag-chip");
  await expect(at(".pick.choices .simplify")).toHaveCount(0);
  // Steering while a turn streams, queueing one for after it, and stopping.
  await cmd("hold", { on: true });
  await message.fill("Is the tree clean?");
  await at(".composer").getByRole("button", { name: "Send" }).click();
  await expect(at(".user").last()).toHaveText("Is the tree clean?");
  await expect(at(".live")).toContainText("The");
  await message.fill("Also run the linter");
  const steer = at(".composer").getByRole("button", { name: "Steer" });
  await steer.click({ button: "right" });
  await expect(at(".queued")).toContainText("Also run the linter");
  await message.fill("Only the session package");
  await steer.click();
  await expect(at(".user:not(.sending)").last()).toHaveText("Only the session package");
  await shot("08-chat-running");
  await cmd("hold", { on: false });
  await expect(at(".md strong").last()).toHaveText("clean");
  await expect(at(".user").filter({ hasText: "Also run the linter" })).toHaveCount(1);
  await expect(at(".queued")).toHaveCount(0);
  await expect(at(".user.sending")).toHaveCount(0);
  const sent = await calls("send_workspace_message");
  assert.deepEqual(sent.map((c) => c.text), ["Is the tree clean?", "Only the session package", "Also run the linter"]);
  assert.equal(sent[0].mode, "ask");
  assert.deepEqual(sent[0].flags, { effort: "high", context: "1m" });
  assert.notEqual(sent[0].model, sent[1].model);
  assert.deepEqual([sent[1].mode, sent[1].flags], ["", { effort: "high" }]);
  assert.deepEqual(await calls("remember_workspace_chat_selection"), [{ ws: "LOOP-2231", code: "PA", mode: "ask", on: false }]);

  // An image goes with a message, and comes back in the transcript.
  const png = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==", "base64");
  await at(".composer input[type=file]").setInputFiles({ name: "dot.png", mimeType: "image/png", buffer: png });
  await expect(at(".attached img")).toHaveCount(1);
  const whole = page.locator(".sheet img.whole");
  await at(".attached").getByRole("button", { name: "Open dot.png" }).click();
  await expect(whole).toHaveAttribute("src", /^data:image\/png;base64,/);
  // A pinch can bring the edges of the image sheet into view.
  await expect(page.locator(".layer .scrim")).toHaveCSS("background-color", /^rgb\(/);
  await expect(sheet.locator(".sheet-body")).toHaveCSS("overscroll-behavior-x", "auto");
  await page.locator(".sheet").getByRole("button", { name: "Close" }).click();
  await expect(whole).toHaveCount(0);
  await at(".composer").getByRole("button", { name: "Send" }).click();
  await expect(at(".attached img")).toHaveCount(0);
  await expect(at(".user:not(.sending) .pics img").last()).toHaveAttribute("src", /^data:image\/png;base64,/);
  await at(".user:not(.sending) .pics button").last().click();
  await expect(whole).toHaveAttribute("src", /^data:image\/png;base64,/);
  await page.locator(".sheet").getByRole("button", { name: "Close" }).click();
  await expect(whole).toHaveCount(0);
  assert.deepEqual((await calls("send_workspace_message")).at(-1).attachments, 1);
  await expect(at(".composer .go")).toHaveAttribute("aria-label", "Send");

  await cmd("busy", { ws: "LOOP-2231", code: "PA", on: true });
  await at(".composer").getByRole("button", { name: "Stop", exact: true }).click();
  await expect.poll(() => calls("cancel_workspace_message")).toEqual([{ ws: "LOOP-2231", code: "PA" }]);
  await expect(at(".composer").getByRole("button", { name: "Stop", exact: true })).toHaveCount(0);

  // A draft survives a reload.
  await message.fill("Half a thought");
  await page.reload();
  await expect(message).toHaveValue("Half a thought");
  // Typing keeps the send button rather than redrawing it on every character.
  await at(".composer .go").evaluate((b) => (b.dataset.kept = "1"));
  await message.pressSequentially(" more");
  await expect(at(".composer .go")).toHaveAttribute("data-kept", "1");
  await message.fill("");

  // The `/` menu: prompt actions lead the message, skills go anywhere; an action runs where the host routes it.
  await message.fill("Use /design");
  await expect(at(".slash button")).toHaveText(["/design-auditAudit UI polish"]);
  // As in the desktop's composer, the commands in a message show as chips.
  await message.fill("/fix-checks lint and /design-audit then /nope, /design-audit,");
  await expect(at(".ink mark")).toHaveText(["/fix-checks", "/design-audit"]);
  await expect(at(".ink mark.k-prompt")).toHaveCount(1);
  await shot("08d-composer-chips");
  await message.fill("/commit now");
  await expect(at(".ink mark")).toHaveCount(0);
  // An action's args come from its complete script, on the host.
  await message.fill("/fix-c");
  await expect(at(".slash button").first().locator(".slot")).toHaveText(["check"]);
  await at(".slash button").first().click();
  await expect(message).toHaveValue("/fix-checks ");
  await expect(at(".slash button")).toHaveCount(2);
  await message.pressSequentially("li");
  await expect(at(".slash button")).toHaveText(["lintCheck · fail"]);
  await shot("08c-slash-args");
  // As on the desktop, picking what fills an action's args runs it.
  const fixes = (await calls("send_workspace_message")).length;
  await at(".slash button").click();
  await expect.poll(async () => (await calls("send_workspace_message")).slice(fixes).map((c) => c.text)).toEqual(["/fix-checks lint"]);
  await expect(page).toHaveURL(/#\/ws\/LOOP-2231\/PA\d+$/);
  await page.evaluate(() => location.replace("#/ws/LOOP-2231/PA"));
  await expect(message).toHaveValue("");
  // As on the desktop, each command says what it is: a workflow, a prompt or a skill.
  await message.fill("/re");
  await expect(at(".slash .k-workflow").first()).toBeVisible();
  await expect(at(".slash .k-prompt").first()).toBeVisible();
  await expect(at(".slash button").filter({ hasText: "/review-and-fix" }).locator(".tag")).toHaveText("Workflow");
  await shot("08b-slash-menu");
  await message.fill("/comm");
  await expect(at(".slash button").first()).toContainText("/commit");
  await expect(at(".slash button").first().locator(".tag")).toHaveText("Prompt");
  // An action that takes no args runs as it is picked. It may run in another chat, so it shows
  // as running, not as a message here, and the phone follows it there once its turn begins.
  await cmd("hold", { on: true });
  const sends = (await calls("send_workspace_message")).length;
  await at(".slash button").first().click();
  await expect(at(".user.sending")).toHaveCount(0);
  await expect.poll(async () => (await calls("send_workspace_message")).slice(sends).map((c) => [c.text, c.mode])).toEqual([["/commit", "agent"]]);
  // PA has been used, so the ops action gets a chat of its own.
  await expect(page).toHaveURL(/#\/ws\/LOOP-2231\/PA\d+$/);
  await expect(at(".user").last()).toHaveText("/commit");
  await expect(at(".composer").getByRole("button", { name: "Stop", exact: true })).toHaveCount(1);
  await cmd("hold", { on: false });
  await expect(at(".composer").getByRole("button", { name: "Stop", exact: true })).toHaveCount(0);
  await page.evaluate(() => location.replace("#/ws/LOOP-2231/PA"));

  // Hidden, the phone looks at nothing; shown, it does again.
  const visibility = (state) => page.evaluate((s) => {
    Object.defineProperty(document, "visibilityState", { value: s, configurable: true });
    document.dispatchEvent(new Event("visibilitychange"));
  }, state);
  await expect.poll(() => cmd("focus")).toEqual(["LOOP-2231", "PA"]);
  await visibility("hidden");
  await expect.poll(() => cmd("focus")).toEqual(["", ""]);
  await visibility("visible");
  await expect.poll(() => cmd("focus")).toEqual(["LOOP-2231", "PA"]);

  // ---- changes ----
  await at(".bar .changes").click();
  await expect.poll(() => cmd("focus")).toEqual(["", ""]);
  await expect(at(".file")).toHaveCount(5);
  await expect(at(".vs")).toHaveText("5 files vs main");
  await expect(at(".git i")).toHaveCount(1);
  await shot("09-changes");
  await at(".file").filter({ hasText: "main.go" }).click();
  await expect(at(".dl.hunk").first()).toHaveText("Lines 8–21 · func refreshSession");
  await expect(at(".dl.del")).toHaveCount(1);
  await shot("10-diff");
  await page.getByRole("button", { name: "Next file" }).click();
  await expect(at(".bar h1")).toHaveText("stalled_provider_integration.rs");
  await expect.poll(() => at(".dl").count()).toBe(400);
  await expect.poll(async () => {
    await at(".body").evaluate((el) => { el.scrollTop = el.scrollHeight; });
    return at(".dl").count();
  }).toBe(801);
  await page.getByRole("button", { name: "Wrap lines" }).click();
  assert.ok(await at(".body").evaluate((el) => el.scrollWidth > el.clientWidth), "unwrapped lines scroll");
  await page.getByRole("button", { name: "Wrap lines" }).click();
  await page.getByRole("button", { name: "Next file" }).click();
  await page.getByRole("button", { name: "Next file" }).click();
  await expect(at(".empty h2")).toHaveText("Binary file");
  await back();
  await expect(at(".bar h1")).toHaveText("Changes");
  await back();
  await expect.poll(() => cmd("focus")).toEqual(["LOOP-2231", "PA"]);
  await page.goBack();
  await expect(at(".bar h1")).toHaveText("Inbox");
  await expect.poll(() => cmd("focus")).toEqual(["", ""]);

  // A long transcript arrives in pages and stays where the reader is.
  await go("#/ws/LOOP-2229/PA");
  await expect(at(".user").last()).toHaveText("Question 299");
  assert.ok((await at(".user").count()) < 30, "only a page");
  const scroller = at(".body");
  assert.ok(await scroller.evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight < 5), "opens at the end");
  const first = await at(".user").first().textContent();
  await scroller.evaluate((el) => { el.scrollTop = 300; });
  await expect.poll(() => at(".user").count()).toBeGreaterThan(30);
  const held = at(".user").filter({ hasText: new RegExp(`^${first}$`) });
  const y = (await held.boundingBox()).y;
  assert.ok(y > -700 && y < 900, `the reader stays where they were, not ${y}`);
  await expect(at(".latest")).toBeVisible();
  // What streams below does not move what is read.
  const before = await scroller.evaluate((el) => el.scrollTop);
  await cmd("emit", { name: "session.delta", data: { workspaceId: "LOOP-2229", code: "PA", text: "word ".repeat(400), seq: 9, replace: true } });
  await page.waitForTimeout(400);
  assert.equal(await scroller.evaluate((el) => el.scrollTop), before);
  await at(".latest").click();
  await expect(at(".latest")).toBeHidden();
  // A long running turn folds to a line: what came before loads with nothing to scroll, and the clock counts.
  await cmd("items", { ws: "LOOP-2231", code: "PA2", items: [
    { role: "user", kind: "text", text: "Before", ts: 1 },
    { role: "assistant", kind: "text", text: "Done before." },
    { role: "user", kind: "text", text: "Work for long", ts: Date.now() - 3_600_000 },
    ...Array.from({ length: 250 }, (_, n) => ({ role: "assistant", kind: "tool", tool: "Read", toolId: `l${n}`, input: JSON.stringify({ file_path: `src/${n}.rs` }) })),
  ] });
  await cmd("busy", { ws: "LOOP-2231", code: "PA2", on: true });
  await go("#/ws/LOOP-2231/PA2");
  await expect(at(".user")).toHaveText(["Before", "Work for long"]);
  await expect(at(".steps-head")).toContainText("249");
  await expect(at(".clock")).toContainText("1h");
  await cmd("busy", { ws: "LOOP-2231", code: "PA2", on: false });
  await go("#/workspaces");
  // An unseen chat opens where its last turn starts.
  await cmd("unseen", { ws: "LOOP-2231", code: "PA2" });
  await cmd("items", { ws: "LOOP-2231", code: "PA2", items: [
    ...Array.from({ length: 8 }, (_, n) => ({ role: "user", kind: "text", text: `Earlier ${n}` })),
    { role: "user", kind: "text", text: "The unseen one" },
    { role: "assistant", kind: "text", text: "A long answer.\n\n".repeat(60) },
    { role: "assistant", kind: "turn", messageId: "u", durationMs: 1000 },
  ] });
  await go("#/ws/LOOP-2231/PA2");
  await expect(switcher).toContainText("Review");
  await expect(at(".user").last()).toBeInViewport();
  const gap = await at(".user").last().evaluate((el) => el.getBoundingClientRect().top - el.closest(".body").getBoundingClientRect().top);
  assert.ok(Math.abs(gap - 12) < 2, `the unseen turn lands at the top, not ${gap}px down`);

  // As on the desktop, a chat's children are a card, not their create_workspace calls.
  await cmd("items", { ws: "LOOP-2231", code: "PA2", items: [
    { role: "user", kind: "text", text: "Split the work", ts: 1 },
    { role: "assistant", kind: "tool", tool: "mcp__recur__create_workspace", toolId: "c1", input: "{}", result: "Created subagent LOOP-2229", ts: 2 },
    { role: "assistant", kind: "text", text: "Two children are on it.", ts: 6 },
    { role: "assistant", kind: "turn", messageId: "s", durationMs: 1000, ts: 7 },
  ] });
  await cmd("facts", { ws: "LOOP-2231", facts: [{
    id: "fanout-LOOP-2231-c1-PA2", chatCode: "PA2", card: "fanout", ts: 5, text: "Subagents: 2 child workspace(s)",
    data: JSON.stringify({ wave: 1, title: "Subagents", children: [
      { id: "LOOP-2229", title: "Migrate analytics", mode: "agent" },
      { id: "gone-1", title: "Old cleanup", state: "merged" },
    ] }),
  }] });
  await go("#/workspaces");
  await go("#/ws/LOOP-2231/PA2");
  await expect(at(".fanout-row")).toHaveCount(2);
  await expect(at(".fanout-head")).toContainText("1 of 2 merged");
  await expect(at(".fanout-row").first()).toHaveAttribute("href", "#/ws/LOOP-2229");
  await expect(at(".fanout-row").last()).toHaveAttribute("data-state", "merged");
  await expect(at(".step")).toHaveCount(0);
  await shot("ws-children");

  // A workflow's specialists are rows that open into what each did.
  await cmd("items", { ws: "LOOP-2231", code: "MA", items: [
    { role: "user", kind: "text", text: "Review & fix", ts: 10 },
    { role: "assistant", kind: "text", text: "All done.", ts: 50 },
  ] });
  await cmd("sessions", { ws: "LOOP-2231", sessions: [
    { code: "RV", items: [
      { role: "user", kind: "text", text: "review", ts: 20 },
      { role: "assistant", kind: "tool", tool: "Read", toolId: "r1", input: JSON.stringify({ file_path: "src/a.rs" }), ts: 21 },
      { role: "assistant", kind: "text", text: "Found one.", ts: 22 },
    ] },
    { code: "CO", items: [{ role: "user", kind: "text", text: "fix", ts: 30 }, { role: "assistant", kind: "text", text: "Fixed it.", ts: 31 }] },
  ] });
  await go("#/ws/LOOP-2231/MA");
  await expect(at(".agents")).toHaveCount(1);
  const reviewer = at(".agent-head").first();
  await expect(reviewer).toContainText("Reviewer");
  await expect(reviewer.locator(".meta")).toHaveText("Found one.");
  await expect(reviewer.locator(".mode-review")).toHaveCount(1);
  await reviewer.click();
  await expect(at(".agent-body .step")).toContainText("a.rs");
  await expect(at(".agent-body .md")).toHaveText("Found one.");
  await shot("ws-workflow");
  await cmd("facts", { ws: "LOOP-2231", facts: [] });
  await cmd("sessions", { ws: "LOOP-2231", sessions: [] });

  // ---- what waits ----
  const request = {
    id: "p1", workspaceId: "LOOP-2231", agentCode: "PA", surface: "chat", tool: "Bash",
    input: JSON.stringify({
      command: `rm -rf build && \\\n  make release ${"x".repeat(300)} END`,
      description: `Clean${String.fromCodePoint(0x202e)} build${String.fromCodePoint(0x200b)}`,
    }),
    summary: "rm -rf build",
  };
  await go("#/inbox");
  await cmd("ask", { permission: request });
  await cmd("question", { question: {
    id: "q1", workspaceId: "LOOP-2224", agentCode: "PA", question: "Which **runner** should the flaky test use?",
    options: [{ text: "macos-14", tag: "recommended", desc: "Matches the release build." }, { text: "ubuntu-24.04", tag: "", desc: "" }],
  } });
  await expect(groups.first()).toHaveText("Needs you 4");
  await at(".brief").filter({ hasText: "Add Apple" }).click();
  await expect(at(".bar h1")).toHaveText("Permission needed");
  await expect(at(".left")).toHaveText("4 left");
  await expect(at(".ask")).toContainText("END");
  await expect(at(".ask")).toContainText("[U+202E]");
  await expect(at(".ask")).toContainText("[U+200B]");
  await shot("11-permission");

  // One tap, or a double tap, approves nothing.
  const allow = at(".foot").getByRole("button", { name: "Allow", exact: true });
  const spot = await allow.boundingBox();
  await allow.dblclick();
  await page.waitForTimeout(200);
  assert.deepEqual(await calls("answer_permission"), []);
  const cancel = at(".foot").getByRole("button", { name: "Cancel" });
  if (!(await cancel.count())) await allow.click();
  const under = await cancel.boundingBox();
  assert.ok(under.x < spot.x + spot.width / 2 && under.x + under.width > spot.x + spot.width / 2, "Cancel is where Allow was tapped");
  await shot("12-permission-confirm");
  await page.waitForTimeout(400);
  await at(".foot").getByRole("button", { name: "Allow once" }).click();
  // The next one slides in.
  await expect(at(".bar h1")).not.toHaveText("Permission needed");
  assert.deepEqual(await calls("answer_permission"), [{ id: "p1", allow: true, reason: "", remember: false }]);
  await expect(at(".left")).toHaveText("3 left");

  // A long input: Allow waits until its end was on screen.
  await cmd("ask", { permission: { ...request, id: "p-long", input: JSON.stringify({ command: "line of a script\n".repeat(120) }) } });
  await go("#/ask/permission/p-long");
  await expect(allow).toBeDisabled();
  await expect(at(".more-below")).toBeVisible();
  await shot("13-permission-long");
  await at(".body").evaluate((el) => { el.scrollTop = el.scrollHeight; });
  await expect(allow).toBeEnabled();
  await expect(at(".more-below")).toBeHidden();
  await at(".foot").getByRole("button", { name: "Deny" }).click();
  await expect.poll(async () => (await calls("answer_permission")).length).toBe(2);

  // Answered elsewhere: the host's error shows and the next thing follows.
  await cmd("ask", { permission: { ...request, id: "p2" } });
  await go("#/ask/permission/p2");
  await expect(at(".ask")).toBeVisible();
  await page.waitForTimeout(2500); // Past the reload that the request caused.
  await cmd("resolve");
  await at(".foot").getByRole("button", { name: "Deny" }).click();
  await expect(page.locator(".toast.bad")).toContainText("no longer waiting");
  await expect(at(".bar h1")).not.toHaveText("Permission needed");

  await go("#/ask/question/q1");
  await expect(at(".question")).toContainText("Which runner");
  await expect(at(".foot").getByRole("button", { name: "Answer" })).toBeDisabled();
  await at(".option").filter({ hasText: "ubuntu" }).click();
  await shot("14-question");
  await at(".foot").getByRole("button", { name: "Answer" }).click();
  await expect.poll(() => calls("answer_question")).toEqual([{ id: "q1", choice: "ubuntu-24.04", free: "" }]);

  await expect(at(".bar h1")).toHaveText("Escalated");
  await at(".option").filter({ hasText: "Token bucket" }).click();
  await shot("15-escalation");
  await at(".foot").getByRole("button", { name: "Answer" }).click();
  await expect(at(".bar h1")).toHaveText("Plan ready for approval");
  await shot("16-plan");
  await at(".foot").getByRole("button", { name: "Approve plan" }).click();
  await page.waitForTimeout(400);
  await at(".foot").getByRole("button", { name: "Approve", exact: true }).click();
  await expect.poll(async () => (await calls("approve_plan")).length).toBe(1);
  await expect(page.locator(".toast").last()).toHaveText("Plan approved");
  await go("#/inbox");
  await expect(page.locator("#tabs .badge")).toHaveCount(0);

  // A permission also docks over its chat's composer, and opens the same screen.
  await cmd("ask", { permission: { ...request, id: "p3" } });
  await go("#/ws/LOOP-2231/PA");
  await expect(at(".docked")).toContainText("rm -rf build");
  await shot("17-chat-docked");
  await at(".docked").click();
  await expect(at(".bar h1")).toHaveText("Permission needed");
  await at(".foot").getByRole("button", { name: "Deny" }).click();
  await expect(at(".composer")).toBeVisible();
  await expect(at(".docked")).toHaveCount(0);

  // ---- new workspace ----
  await go("#/inbox");
  await tab("new");
  const prompt = page.getByLabel("Prompt");
  await expect(prompt).toBeFocused();
  await prompt.fill("Add a retry to the webhook sender");
  await page.keyboard.press("Escape");
  await expect(sheet).toHaveCount(0);
  await tab("new");
  await expect(prompt).toHaveValue("Add a retry to the webhook sender");
  await sheet.locator(".pick.choices").click();
  await choose(chip(sheet, "Mode"), "plan");
  await page.keyboard.press("Escape");
  await chip(sheet, "Project").click();
  await shot("18a-project");
  // The project's letter stays a square beside its name, not stretched across the row.
  const projectPic = await sheet.locator(".menu .pic").first().boundingBox();
  assert.ok(Math.abs(projectPic.width - 22) < 1, `project picture is ${projectPic.width}px wide`);
  await sheet.getByRole("button", { name: "payments-api" }).click();
  await choose(chip(sheet, "Base branch"), "develop");
  await sheet.locator(".pick.choices").click();
  const newSimplify = () => sheet.getByRole("button", { name: "Simplify" });
  await expect(newSimplify()).toHaveAttribute("aria-pressed", "true");
  await newSimplify().click();
  await expect(newSimplify()).toHaveAttribute("aria-pressed", "false");
  await page.keyboard.press("Escape");
  await sheet.locator("input[type=file]").setInputFiles({ name: "dot.png", mimeType: "image/png", buffer: png });
  await expect(sheet.locator(".attached img")).toHaveCount(1);
  await shot("18-new");
  await sheet.getByRole("button", { name: "Create workspace" }).click();
  await expect(at(".sending")).toContainText("Sends when the worktree is ready");
  await expect(at(".working")).toContainText("Setting up the worktree…");
  const count0 = (await calls("send_workspace_message")).length;
  await cmd("ready", { ws: "WS-NEW" });
  await expect(at(".sending")).toHaveCount(0);
  await expect(at(".user").last()).toHaveText("Add a retry to the webhook sender");
  assert.deepEqual(await calls("create_workspace"), [{ project: "payments", name: "", base: "develop", mode: "plan", prompt: "" }]);
  const opening = (await calls("send_workspace_message"))[count0];
  assert.deepEqual([opening.ws, opening.mode, opening.display, opening.attachments], ["WS-NEW", "plan", "", 1]);
  await expect(at(".turn")).toHaveCount(1);
  await back();

  // ---- pull requests ----
  await tab("prs");
  await expect(groups).toHaveText(["Needs your attention 2", "Merged 1"]);
  await shot("19-prs");
  await at(".row.pr").filter({ hasText: "Add OAuth" }).click();
  await expect(at(".pill")).toHaveText("In review");
  await expect(at(".people")).toContainText("Review requested");
  await expect(at(".bar").getByRole("link", { name: "Open in GitHub" })).toHaveAttribute("href", "https://github.com/acme/app/pull/482");
  await expect(at(".where")).toHaveAttribute("href", "#/ws/LOOP-2231");
  await shot("20-pr");
  await at('[role="tab"]').filter({ hasText: "Files" }).click();
  await at(".file").filter({ hasText: "config.go" }).click();
  await expect(at(".dl.add")).toHaveCount(6);
  await back();
  await at('[role="tab"]').filter({ hasText: "Checks" }).click();
  await expect(at(".check-sum")).toContainText("All checks passed");
  // A comment, an approval and the merge are decided here; the last two ask once more.
  await at(".foot").getByRole("button", { name: "Comment" }).click();
  await sheet.locator("textarea").fill("Ship it once the queue is green");
  await shot("20a-pr-comment");
  await sheet.getByRole("button", { name: "Comment" }).click();
  await expect(sheet).toHaveCount(0);
  await at('[role="tab"]').filter({ hasText: "Conversation" }).click();
  await expect(at(".cmt").last()).toContainText("Ship it once the queue is green");
  await at(".foot").getByRole("button", { name: "Approve" }).click();
  await page.waitForTimeout(400);
  await at(".foot").getByRole("button", { name: "Approve #482" }).click();
  await expect(page.locator(".toast")).toHaveText("Approved");
  await back();
  await at(".row.pr").filter({ hasText: "Stabilize flaky" }).click();
  await at(".foot").getByRole("button", { name: "Merge" }).click();
  await shot("20b-pr-merge");
  await page.waitForTimeout(400);
  assert.deepEqual(await calls("merge_pr"), []);
  await at(".foot").getByRole("button", { name: "Merge into main" }).click();
  await expect.poll(() => calls("merge_pr")).toEqual([{ id: "479", method: "" }]);
  await expect(at(".pill")).toHaveText("Merged");
  await expect(at(".foot button")).toHaveCount(0);
  await back();

  // ---- more to do with a workspace ----
  // A workflow that stopped on a limit goes on from the phone.
  await go("#/workspaces");
  const keys = at(".ws").filter({ hasText: "Idempotency keys" });
  const keysId = decodeURIComponent((await keys.getAttribute("href")).split("/")[2]);
  await cmd("fail", { ws: keysId });
  await tab("inbox");
  await expect(at(".row.brief").filter({ hasText: "rate limit" })).toContainText("Idempotency keys");
  await tab("workspaces");
  await keys.click({ button: "right" });
  await sheet.getByRole("button", { name: "Retry" }).click();
  await expect.poll(() => calls("retry_loop")).toEqual([{ ws: keysId }]);
  await keys.click();
  await switcher.click();
  await expect(sheet.locator(".chat")).toHaveCount(1);
  await expect(sheet.locator(".chats .close")).toHaveCount(0);
  const newChat = sheet.locator(".sheet-foot").getByRole("button", { name: "New chat" });
  await newChat.click();
  await expect(switcher).toContainText("New chat");
  await switcher.click();
  await expect(sheet.locator(".chat")).toHaveCount(2);
  const firstChat = page.url();
  await shot("20c-new-chat");
  await newChat.click();
  await expect.poll(() => page.url()).not.toBe(firstChat);
  await switcher.click();
  await expect(sheet.locator(".chat")).toHaveCount(3);
  const shownChat = decodeURIComponent(page.url().split("/").pop());
  await sheet.locator(".chat:has([aria-current]) .close").click();
  await expect.poll(() => calls("close_workspace_chat")).toEqual([{ ws: keysId, code: shownChat }]);
  await expect.poll(() => page.url()).toBe(firstChat);
  await switcher.click();
  await expect(sheet.locator(".chat")).toHaveCount(2);
  await expect(sheet.locator(".chats [aria-current]")).toHaveCount(1);
  await page.keyboard.press("Escape");
  await expect(sheet).toHaveCount(0);
  // The target branch changes from the sheet, as the desktop's picker does.
  await workspaceActions.click();
  await expect(chip(sheet, "Target branch")).toHaveAttribute("value", "main");
  await choose(chip(sheet, "Target branch"), "develop");
  await expect(page.locator(".toast").last()).toHaveText("Target branch is now develop");
  await expect(chip(sheet, "Target branch")).toBeEnabled();
  await page.keyboard.press("Escape");
  await workspaceActions.click();
  await expect(chip(sheet, "Target branch")).toHaveAttribute("value", "develop");
  await page.keyboard.press("Escape");
  await back();
  // Swiping a row left shows Remove, which asks the same.
  const swiped = at(".ws").filter({ hasText: "Investigate why" });
  const swipeRow = at(".swipe").filter({ hasText: "Investigate why" });
  await expect(swipeRow).toHaveCSS("background-color", "rgba(0, 0, 0, 0)");
  const rect = await swiped.boundingBox();
  await page.mouse.move(rect.x + rect.width - 20, rect.y + rect.height / 2);
  await page.mouse.down();
  await page.mouse.move(rect.x + rect.width - 140, rect.y + rect.height / 2, { steps: 8 });
  await page.mouse.up();
  await expect(sheet).toHaveCount(0);
  await shot("20c-swipe");
  await expect(swipeRow).not.toHaveCSS("background-color", "rgba(0, 0, 0, 0)");
  await swipeRow.locator(".swipe-act").click();
  await expect(sheet.getByRole("heading")).toContainText("Remove Investigate why");
  await page.keyboard.press("Escape");
  await expect(sheet).toHaveCount(0);
  if (engine === "chromium") {
    // A touch drag ends with no click, and the tap after it still closes the row.
    const cdp = await page.context().newCDPSession(page);
    const y = rect.y + rect.height / 2;
    const touch = (type, x) => cdp.send("Input.dispatchTouchEvent", { type, touchPoints: x === undefined ? [] : [{ x, y }] });
    const here = page.url();
    // Twice: a redraw held through the first drag can replace the row before the tap.
    for (let round = 0; round < 2; round++) {
      await touch("touchStart", rect.x + rect.width - 20);
      for (let i = 1; i <= 8; i++) await touch("touchMove", rect.x + rect.width - 20 - i * 15);
      await touch("touchEnd");
      await expect(swiped).toHaveCSS("transform", "matrix(1, 0, 0, 1, -88, 0)");
      await page.touchscreen.tap(rect.x + 40, y);
      await expect(swiped).toHaveCSS("transform", "none");
      await expect(swipeRow).toHaveCSS("background-color", "rgba(0, 0, 0, 0)");
      assert.equal(page.url(), here);
    }
  }
  // Removing asks once more, and says what would be lost when the host knows of something.
  const rows = await at(".ws").count();
  await at(".ws").filter({ hasText: "Investigate why" }).click({ button: "right" });
  await sheet.getByRole("button", { name: "Remove…" }).click();
  await expect(sheet.getByRole("heading")).toContainText("Remove Investigate why");
  await shot("20d-remove");
  await sheet.getByRole("button", { name: "Remove", exact: true }).click();
  await expect(at(".ws")).toHaveCount(rows - 1);

  // ---- settings ----
  await tab("inbox");
  await at(".bar").getByRole("link", { name: "Settings" }).click();
  const bg = () => page.evaluate(() => getComputedStyle(document.body).getPropertyValue("--bg").trim());
  await choose(chip(page, "Theme"), "nord");
  assert.equal(await bg(), "#181c24");
  await page.reload();
  await expect(chip(page, "Theme")).toHaveAttribute("value", "nord");
  await choose(chip(page, "Theme"), "");
  if (engine === "chromium") {
    await page.getByRole("switch", { name: "Notifications" }).click();
    await expect(page.getByRole("switch", { name: "Notifications" })).toHaveAttribute("aria-checked", "true");
    const stored = JSON.parse(await cmd("file", { name: "push.json" }));
    assert.equal(stored.subscriptions[0].endpoint, "http://127.0.0.1:9/push/secret");
  }
  await expect(page.locator(".provider").first()).toContainText("5-hour");
  await shot("21-settings");
  await page.goBack();

  // ---- other machines ----
  // Without any, nothing says where a workspace runs.
  await go("#/workspaces");
  await expect(at(".place")).toHaveCount(0);
  await tab("new");
  await expect(chip(sheet, "Runs on")).toHaveCount(0);
  await page.keyboard.press("Escape");
  const box = await cmd("machine", { name: "big box" });
  const far = at(".ws").filter({ hasText: "Close the books" });
  await expect(far).toHaveCount(1);
  await expect(far.locator(".place")).toHaveAttribute("aria-label", "On big box");
  await expect(at(".ws:has(.place)")).toHaveCount(1);
  await far.scrollIntoViewIfNeeded();
  await shot("26-place-rows");
  await far.click();
  await expect(at(".bar .place")).toHaveAttribute("aria-label", "On big box");
  await at(".pick.choices").click();
  await peek(sheet.locator(".pick.model"), async (s) => {
    const group = (name) => s.locator(".tiered nav button").filter({ hasText: name }).click();
    await expect(s).toHaveClass(/\bfull\b/);
    const height = (await s.boundingBox()).height;
    await group("Big box only");
    await expect(s.locator(".tiered .menu button")).toHaveText(["Big model"]);
    if ((await s.boundingBox()).height !== height) throw new Error("model sheet resized on a group switch");
    await group("Codex");
    await expect(s.locator(".tiered .menu button")).toHaveText(["GPT big"]);
    await shot("26a-model-groups");
  });
  await page.keyboard.press("Escape");
  await workspaceActions.click();
  await expect(sheet).toContainText("big box");
  await page.keyboard.press("Escape");
  await expect(sheet).toHaveCount(0);

  // Runs on: the host, or a machine the project is set up on first.
  await cmd("items", { ws: "WS-NEW", code: "PA", items: [] });
  await go("#/workspaces");
  await tab("new");
  await choose(chip(sheet, "Project"), "payments");
  await expect(sheet.locator(".setup")).toBeHidden();
  await choose(chip(sheet, "Runs on"), box);
  await expect(sheet.locator(".setup")).toHaveText("payments-api is not on big box yet. Recur sets it up there for you.");
  await sheet.locator(".pick.choices").click();
  await peek(sheet.locator(".pick.model"), (s) => expect(s).toContainText("Big model"));
  await page.keyboard.press("Escape");
  await sheet.getByLabel("Prompt").fill("Run it over there");
  await shot("27-runs-on");
  const made = (await calls("create_workspace")).length;
  await sheet.getByRole("button", { name: "Create workspace" }).click();
  await expect(at(".user").last()).toContainText("Run it over there");
  assert.deepEqual(await calls("ensure_project"), [{ project: "payments" }]);
  assert.equal((await calls("create_workspace")).length, made + 1);
  // It is remembered, and there now.
  await go("#/workspaces");
  await tab("new");
  await expect(chip(sheet, "Runs on")).toHaveAttribute("value", box);
  await page.keyboard.press("Escape");

  // Move: where to, then what is left to decide; a line and Cancel while it is under way.
  await go("#/ws/LOOP-2231/PA");
  await workspaceActions.click();
  await sheet.getByRole("button", { name: "Move to…" }).click();
  await expect(sheet).toContainText("big box");
  await shot("31-move-to");
  await sheet.getByRole("button", { name: /big box/ }).click();
  await expect(sheet).toContainText("An agent is at work.");
  await shot("32-move-ask");
  await sheet.getByRole("button", { name: "Move when this turn ends" }).click();
  await expect(sheet).toHaveCount(0);
  await expect.poll(() => calls("move_workspace")).toEqual([{ workspace: "LOOP-2231", machine: box, stop: false }]);
  const moving = { workspaceId: "LOOP-2231", to: box, toName: "big box", now: "Sending it, 40%", canCancel: true };
  await cmd("moves", { moves: [{ ...moving, step: "preparing" }] });
  await expect(at(".away-note")).toContainText("Moving to big box. Sending it, 40%.");
  await shot("33-moving");
  await at(".away-note").getByRole("button", { name: "Cancel" }).click();
  await expect.poll(() => calls("cancel_move")).toEqual([{ workspace: "LOOP-2231" }]);
  await cmd("moves", { moves: [{ ...moving, step: "handover", canCancel: false }] });
  await message.fill("Not now");
  await expect(at(".composer").getByRole("button", { name: /Send|Queue|Steer/ })).toBeDisabled();
  await message.fill("");
  await cmd("moves", { moves: [] });
  await expect(at(".away-note")).toBeHidden();
  await go("#/workspaces");

  // Its machine goes: the row dims, the chat is its last save and takes nothing.
  await cmd("machine-state", { key: box, online: false });
  await expect(far).toHaveClass(/away/);
  await expect(far.locator(".place")).toHaveAttribute("aria-label", "On big box, offline");
  await far.scrollIntoViewIfNeeded();
  await shot("28-place-offline");
  await far.click();
  await expect(at(".away-note")).toContainText("big box is offline. Last backup 5m ago.");
  await message.fill("Not now");
  await expect(at(".composer").getByRole("button", { name: "Send" })).toBeDisabled();
  await shot("29-saved-chat");
  await message.fill("");
  // It goes on from its save, once a person knows what that leaves behind.
  await workspaceActions.click();
  await sheet.getByRole("button", { name: "Continue elsewhere…" }).click();
  await sheet.getByRole("button", { name: "mini" }).click();
  await expect(sheet).toContainText("What was done on big box after that is only there.");
  await shot("34-recover-ask");
  await sheet.getByRole("button", { name: "Continue there" }).click();
  await expect(sheet).toHaveCount(0);
  assert.equal((await calls("recover_workspace")).length, 1);
  await go("#/settings");
  await expect(page.locator(".screen:not(.off)")).toContainText("big box");
  await shot("30-settings-machines");
  await go("#/workspaces");
  await tab("new");
  await expect(chip(sheet, "Runs on")).not.toHaveAttribute("value", box);
  await peek(chip(sheet, "Runs on"), (s) => expect(s.locator(".menu button").nth(1)).toBeDisabled());
  await page.keyboard.press("Escape");
  await cmd("machine-state", { key: box, online: true });
  await expect(at(".ws.away")).toHaveCount(0);

  // ---- sandboxes ----
  const asleep = {
    workspaceId: "LOOP-2231", machine: "box-1", profile: "small", profileName: "Small sandbox", providerName: "Docker", state: "finished", ran: 60000,
  };
  const choices = [
    { provider: "docker", providerName: "Docker", profile: "small", name: "Small sandbox" },
    { provider: "docker", providerName: "Docker", profile: "big", name: "Big sandbox", whyNot: "This month's run time is used up" },
  ];
  const boxes = (b) => cmd("sandboxes", { sandboxes: { choices, boxes: b } });
  await boxes([asleep]);
  await go("#/workspaces");
  const boxed = at(".ws:has([data-sandbox])");
  await expect(boxed).toHaveCount(1);
  await expect(boxed).not.toHaveClass(/away/);
  await expect(boxed.locator(".place")).toHaveAttribute("aria-label", "Small sandbox on Docker: Finished and asleep. Send a message or open a terminal to wake it.");
  await boxed.scrollIntoViewIfNeeded();
  await shot("35-sandbox-row");
  await go("#/ws/LOOP-2231/PA");
  await expect(at(".away-note")).toContainText("Finished and asleep.");
  await workspaceActions.click();
  await expect(sheet.locator(".facts dd").last()).toHaveText("Small sandbox on Docker");
  await page.keyboard.press("Escape");
  await expect(sheet).toHaveCount(0);
  // It may be written to: what is sent wakes it.
  await message.fill("Go on");
  await expect(at(".composer").getByRole("button", { name: /Send|Queue|Steer/ })).toBeEnabled();
  await message.fill("");
  await shot("36-sandbox-asleep");
  await at(".away-note").getByRole("button", { name: "Wake" }).click();
  await expect.poll(() => calls("sandbox_action")).toEqual([{ workspace: "LOOP-2231", action: "wake" }]);
  await boxes([{ ...asleep, state: "starting" }]);
  await expect(at(".away-note")).toContainText("Waking.");
  await boxes([{ ...asleep, state: "running", since: Date.now() - 60000, ends: Date.now() + 3600000 }]);
  await expect(at(".away-note")).toBeHidden();
  await workspaceActions.click();
  await shot("37-sandbox-sheet");
  await sheet.getByRole("button", { name: "Sleep now" }).click();
  await expect.poll(async () => (await calls("sandbox_action")).length).toBe(2);
  // What did not come up says why; nothing can be sent to it.
  await boxes([{ ...asleep, state: "failed", ran: 0, why: "Docker did not answer. Start it and try again." }]);
  await expect(at(".away-note")).toContainText("Docker did not answer.");
  await message.fill("Not now");
  await expect(at(".composer").getByRole("button", { name: /Send|Queue|Steer/ })).toBeDisabled();
  await message.fill("");
  await expect(message).toHaveAttribute("placeholder", "Sandbox failed to start");
  await expect(at(".dots")).toHaveCount(0);
  await shot("38-sandbox-failed");
  await at(".away-note").getByRole("button", { name: "Try again" }).click();
  await expect.poll(async () => (await calls("sandbox_action")).at(-1).action).toBe("retry");
  // Lost: it goes on from its save, where there is one.
  await boxes([{ ...asleep, state: "lost", why: "Docker no longer has this sandbox." }]);
  await expect(at(".away-note")).toContainText("No backup.");
  await expect(at(".away-note").getByRole("button")).toHaveCount(0);
  await expect(message).toHaveAttribute("placeholder", "Sandbox lost");
  await boxes([{ ...asleep, state: "lost", saved: true, why: "Docker no longer has this sandbox." }]);
  await at(".away-note").getByRole("button", { name: "Continue in a new sandbox" }).click();
  await expect.poll(async () => (await calls("sandbox_action")).length).toBe(4);
  await shot("40-sandbox-lost");
  // A phone may start one, on a profile it may not change, and not past a limit.
  await go("#/workspaces");
  await tab("new");
  await choose(chip(sheet, "Project"), "payments");
  await choose(chip(sheet, "Runs on"), "sandbox:docker/small");
  await expect(sheet.locator(".setup")).toHaveText("Commands run without approval.");
  await peek(chip(sheet, "Runs on"), (s) => expect(s.locator(".menu button[value='sandbox:docker/big']")).toBeDisabled());
  await sheet.getByLabel("Prompt").fill("Run it in a sandbox");
  // The branch is readable; the names of the project and the profile give way.
  const branchFace = sheet.locator(".branch-pick .face span").last();
  await expect(branchFace).toHaveText(/\S/);
  assert.ok(await branchFace.evaluate((el) => el.scrollWidth <= el.clientWidth + 1), "the branch is cut");
  await shot("39-new-sandbox");
  await cmd("items", { ws: "WS-NEW", code: "PA", items: [] });
  await sheet.getByRole("button", { name: "Create workspace" }).click();
  await expect.poll(async () => (await calls("start_sandbox")).map(({ profile, project, text }) => ({ profile, project, text })))
    .toEqual([{ profile: "small", project: "payments", text: "Run it in a sandbox" }]);
  await expect(sheet).toHaveCount(0);
  // A first turn longer than a page, read on coming back, leaves the first message above it: it is not still sending.
  await expect(at(".sending")).toHaveCount(1);
  await cmd("items", { ws: "WS-NEW", code: "PA", items: [
    { role: "user", kind: "text", text: "Run it in a sandbox", ts: 1 },
    ...Array.from({ length: 70 }, (_, n) => ({ role: "assistant", kind: "text", text: `Step ${n}`, ts: n + 2 })),
  ] });
  await at("a.changes").click();
  await expect(at(".bar h1")).toHaveText("Changes");
  await back();
  await expect(at(".transcript").getByText("Step 69")).toBeVisible();
  await expect(at(".sending")).toHaveCount(0);
  await boxes([]);
  await go("#/workspaces");
  await expect(at("[data-sandbox]")).toHaveCount(0);

  // ---- offline and back ----
  await go("#/ws/LOOP-2231/PA");
  await expect(at(".md").first()).toBeVisible();
  await cmd("stop");
  await expect(at(".status")).toContainText("mini is offline. This is what it last sent.", { timeout: 10000 });
  // Messages wait on the phone, survive a reload, and go in order once the host is back.
  const queue = at(".composer").getByRole("button", { name: "Queue" });
  for (const text of ["First while away", "Second while away", "Never mind"]) {
    await message.fill(text);
    await queue.click();
  }
  await expect(at(".queued")).toHaveCount(3);
  await expect(at(".queued").first()).toContainText("Waiting to send");
  await at(".queued").filter({ hasText: "Never mind" }).getByRole("button", { name: "Remove from queue" }).click();
  await expect(message).toHaveValue("Never mind");
  await shot("22-offline");
  const count = (await calls("send_workspace_message")).length;
  await cmd("items", { ws: "LOOP-2231", code: "PA", items: [{ role: "user", kind: "text", text: "Written while away" }] });
  // The lists paint from what the device kept.
  await go("#/inbox");
  if (engine === "chromium") {
    await page.reload();
    await expect(at(".brief").first()).toBeVisible();
    await expect(page.locator("body")).toHaveClass(/connecting/);
  }
  await go("#/ws/LOOP-2231/PA");
  await expect(at(".queued")).toHaveCount(2);
  await cmd("hold", { on: true });
  await cmd("serve");
  await expect(at(".user").filter({ hasText: "Written while away" })).toHaveCount(1, { timeout: 20000 });
  await expect(page.locator("body")).not.toHaveClass(/connecting/);
  await expect.poll(async () => (await calls("send_workspace_message")).slice(count).map((c) => c.text)).toEqual(["First while away"]);
  await expect(at(".queued")).toHaveCount(1);
  // A reload while the first runs asks for it again by its id, as the same client: it does not run twice.
  const client = () => page.evaluate(async () => (await import(document.querySelector('script[type="module"]').src)).app.host.client);
  const was = await client();
  await page.reload();
  await expect(at(".queued")).toHaveCount(1);
  await expect(page.locator("body")).not.toHaveClass(/connecting/, { timeout: 20000 });
  assert.equal(await client(), was);
  await page.waitForTimeout(500);
  await cmd("hold", { on: false });
  await expect(at(".user").filter({ hasText: "Second while away" })).toHaveCount(1, { timeout: 20000 });
  await expect(at(".queued")).toHaveCount(0);
  assert.deepEqual((await calls("send_workspace_message")).slice(count).map((c) => c.text), ["First while away", "Second while away"]);
  await expect(at(".user").filter({ hasText: "First while away" })).toHaveCount(1);
  await expect(page.locator(".toast, .sending").filter({ hasText: "may or may not" })).toHaveCount(0);
  await expect(message).toHaveValue("Never mind");
  await expect(at(".composer").getByRole("button", { name: "Stop", exact: true })).toHaveCount(0, { timeout: 20000 });

  await expect.poll(() => cmd("focus")).toEqual(["LOOP-2231", "PA"]);
  // A dropped connection resumes: the call in flight is asked again by id, not run again.
  await cmd("hold", { on: true });
  await message.fill("Survive this");
  await at(".composer").getByRole("button", { name: "Send" }).click();
  await expect(at(".live")).toBeVisible();
  await page.evaluate(async () => {
    const { app } = await import(document.querySelector('script[type="module"]').src);
    app.host.socket.close();
  });
  await page.waitForTimeout(300);
  await cmd("hold", { on: false });
  await expect(at(".md strong").last()).toHaveText("clean", { timeout: 20000 });
  await expect(at(".user").filter({ hasText: "Survive this" })).toHaveCount(1);
  assert.equal((await calls("send_workspace_message")).length, count + 3);
  await expect(at(".composer").getByRole("button", { name: "Stop", exact: true })).toHaveCount(0);

  // A restarted host forgot the call: the page says so and does not send it again.
  await expect.poll(() => cmd("focus")).toEqual(["LOOP-2231", "PA"]);
  await cmd("hold", { on: true });
  await message.fill("Lost with the host");
  await at(".composer").getByRole("button", { name: "Send" }).click();
  await expect(at(".live")).toBeVisible();
  await cmd("stop");
  await expect(at(".status")).toBeVisible({ timeout: 10000 });
  await cmd("serve");
  await expect(page.locator(".toast, .sending, .note").filter({ hasText: "may or may not" }).or(
    at(".user").filter({ hasText: "Lost with the host" })).first()).toBeVisible({ timeout: 20000 });
  await cmd("hold", { on: false });
  assert.equal((await calls("send_workspace_message")).length, count + 4);

  // ---- every size ----
  const screens = ["#/inbox", "#/workspaces", "#/prs", "#/pr/482", "#/settings", "#/ws/LOOP-2231/PA", "#/changes/LOOP-2231", "#/diff/w/LOOP-2231/src%2Fmain.go"];
  for (const [width, height, size] of [[360, 740, "16px"], [430, 932, "16px"], [390, 844, "24px"], [360, 740, "20.8px"], [844, 390, "16px"]]) {
    await page.setViewportSize({ width, height });
    await page.evaluate((s) => { document.documentElement.style.fontSize = s; }, size);
    for (const hash of screens) {
      await go(hash);
      assert.deepEqual(await overflow(), [], `${hash} scrolls sideways at ${width}x${height}, ${size}`);
    }
    await go("#/inbox");
    await tab("new");
    assert.deepEqual(await overflow(), [], `New scrolls sideways at ${width}x${height}, ${size}`);
    await page.keyboard.press("Escape");
    await expect(sheet).toHaveCount(0);
  }
  await page.setViewportSize({ width: 390, height: 844 });
  await page.evaluate(() => { document.documentElement.style.fontSize = ""; });

  // Nothing to tap is under 40px in its smaller direction, the last of which is Copy's halo.
  for (const hash of ["#/inbox", "#/workspaces", "#/ws/LOOP-2231/PA", "#/changes/LOOP-2231", "#/pr/482"]) {
    await go(hash);
    const small = await page.evaluate(() => [...document.querySelectorAll(".screen:not(.off) :is(button, a[href]), #tabs button")]
      .filter((el) => el.offsetParent && !el.closest(".md") && !el.matches(".act, .pick, .steps-head"))
      .map((el) => [el.className || el.textContent, el.getBoundingClientRect().height])
      .filter(([, height]) => height < 40));
    assert.deepEqual(small, [], hash);
  }

  // ---- links to localhost ----
  await cmd("items", { ws: "LOOP-2231", code: "PA", items: [
    { role: "assistant", kind: "text", text: "Open [the app](http://localhost:5173/x), [the dot](http://localhost.:5173/x) or [the docs](https://localhost.example/x)." },
  ] });
  await go("#/ws/LOOP-2231/PA");
  const shown = page.url();
  await page.getByText("the app", { exact: true }).click();
  await expect(page.locator(".toast.bad").last()).toContainText("a phone cannot open it");
  assert.equal(page.url(), shown);
  assert.equal(context.pages().length, 1);
  const dotted = await page.getByText("the dot", { exact: true }).evaluate((a) =>
    a.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true })));
  assert.equal(dotted, false);

  // ---- hostile content ----
  errors.length = 0;
  const X = `<img src=x onerror="globalThis.ran.push('xss')"><script>globalThis.ran.push('xss')</script>`;
  const Y = `[a](javascript:globalThis.ran.push('xss')) ![x](https://tracker.test/x.png) <svg onload=globalThis.ran.push(1)>`;
  const R = String.fromCodePoint(0x202e);
  await cmd("retitle", { ws: "LOOP-2231", title: X });
  await cmd("rebranch", { ws: "LOOP-2231", branch: `${X}${R}` });
  const line = (type, text) => ({ old: "1", new: "1", type, codeHtml: text.replaceAll("&", "&amp;").replaceAll("<", "&lt;") });
  const name = `src/${X}${R}.go`;
  await cmd("files", { files: [
    { path: name, status: "m", diff: { add: 1, del: 1 }, lines: [line("hunk", X), line("add", X + R), line("del", Y), { ...line("ctx", ""), codeHtml: X }] },
    { path: `../${X}`, oldPath: X, status: "r", diff: { add: 0, del: 0 }, lines: null },
  ] });
  await cmd("items", { ws: "LOOP-2231", code: "PA", items: [
    { role: "user", kind: "text", text: X + Y },
    { role: "assistant", kind: "text", text: X + Y },
    { role: "assistant", kind: "text", text: `\`\`\`html\n${X}\n\`\`\`\n\n| ${X} |\n|--|\n| ${Y} |\n\n# ${X}` },
    { role: "assistant", kind: "thinking", text: X },
    { role: "assistant", kind: "tool", tool: X, toolId: X, description: X, input: JSON.stringify({ [X]: X }), result: X, resultError: true },
    { role: "assistant", kind: "tool", tool: "Edit", toolId: "e", input: JSON.stringify({ file_path: X, old_string: X, new_string: Y }), result: X },
    { role: "assistant", kind: "tool", tool: "mcp__recur__report_finding", toolId: "f", input: JSON.stringify({ severity: X, file: X, line: 1, message: X }), result: "{}" },
    { role: "assistant", kind: "fallback", text: X, description: X },
    { role: "assistant", kind: "turn", messageId: X, durationMs: 1, checkpoint: true },
  ] });
  await cmd("ask", { permission: { ...request, id: X, tool: X, input: JSON.stringify({ [X]: X }), summary: X } });
  await cmd("question", { question: { id: "qx", workspaceId: "LOOP-2231", agentCode: "PA", question: X + Y, context: Y, options: [{ text: X, tag: X, desc: X }] } });
  await cmd("emit", { name: "session.delta", data: { workspaceId: "LOOP-2231", code: "PA", text: X + Y, replace: true } });
  const inert = async () => {
    await page.waitForTimeout(300);
    assert.deepEqual(await page.evaluate(() => globalThis.ran), []);
    const live = "#app :is(img, script, iframe, [onerror], [onload]), #sheets :is(img, script, iframe, [onerror], [onload])";
    assert.equal(await page.locator(live).count(), 0);
    assert.equal(await page.locator('a[href^="javascript"]').count(), 0);
  };
  for (const hash of ["#/inbox", "#/workspaces", `#/ask/permission/${encodeURIComponent(X)}`, "#/ask/question/qx", "#/ws/LOOP-2231/PA", "#/changes/LOOP-2231", `#/diff/w/LOOP-2231/${encodeURIComponent(name)}`]) {
    await go(hash);
    await expect(page.locator("#stage")).toContainText("globalThis.ran");
    await inert();
  }
  await expect(at(".dl.add")).toContainText("[U+202E]");
  await expect(at(".bar h1")).toContainText("[U+202E]");
  await shot("23-hostile-diff");
  await go("#/ws/LOOP-2231/PA");
  await at(".steps-head").click();
  for (const step of await at("button.step:not(.think)").all()) {
    await step.click();
    await expect(sheet).toContainText("onerror");
    await inert();
    await page.keyboard.press("Escape");
    await expect(sheet).toHaveCount(0);
  }
  await at(".finding").first().click();
  await inert();
  await page.keyboard.press("Escape");
  await workspaceActions.click();
  await expect(sheet).toContainText("onerror");
  await inert();
  await page.keyboard.press("Escape");
  for (const link of await at(".md a[href]").all()) {
    assert.equal(await link.getAttribute("rel"), "noopener noreferrer");
  }
  // Nothing on the page reached another origin, or put the token in a URL.
  for (const r of [...requests, ...sockets]) {
    assert.ok(r.startsWith(url) || r.startsWith(url.replace("http", "ws")) || r.startsWith("data:") || r.startsWith("blob:"), r);
    assert.ok(!r.includes(token), r);
  }
  // Were something to slip through, the policy stops it.
  if (engine === "chromium") {
    const blocked = await page.evaluate(() => {
      try {
        document.body.innerHTML = "<b>x</b>";
        return "ran";
      } catch {
        return "blocked";
      }
    });
    assert.equal(blocked, "blocked");
  }
  errors.length = 0; // The violation above.

  // Every icon drawn is in the sprite.
  const sprite = await (await fetch(new URL([...icons][0].split("#")[0], `${url}/`))).text();
  assert.ok(icons.size > 25, [...icons].join(" "));
  for (const id of icons) assert.ok(sprite.includes(`<symbol id="${id.split("#")[1]}"`), id);

  // ---- revoked ----
  await cmd("revoke");
  await expect(page.getByRole("heading", { name: "Pair again" })).toBeVisible();
  await expect.poll(async () => JSON.parse((await cmd("file", { name: "push.json" })) || '{"subscriptions":[]}').subscriptions).toEqual([]);
  assert.deepEqual(await page.evaluate(() => Object.keys(localStorage).filter((k) => !["recur.wrap", "recur.theme"].includes(k))), []);
  await shot("24-revoked");
  await page.getByLabel("Code").fill(await cmd("pair"));
  await page.getByRole("button", { name: "Pair this device" }).click();
  await expect(page.getByRole("heading", { name: "Inbox" })).toBeVisible();
  assert.notEqual(await page.evaluate(() => localStorage.getItem("recur.token")), token);

  // ---- iPhone Safari ----
  const phone = await browser.newContext({
    viewport: { width: 390, height: 844 }, deviceScaleFactor: 2, isMobile: true, hasTouch: true,
    userAgent: "Mozilla/5.0 (iPhone; CPU iPhone OS 26_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Mobile/15E148 Safari/604.1",
  });
  const safari = await phone.newPage();
  await safari.goto(`${url}/#pair=${await cmd("pair")}`);
  await expect(safari.getByText("install Recur first")).toBeVisible();
  if (shots) await safari.screenshot({ path: join(shots, "25-ios-pair-light.png") });
  await safari.getByRole("button", { name: "Pair this device" }).click();
  await expect(safari.getByRole("heading", { name: "Inbox" })).toBeVisible();
  await safari.evaluate(() => { location.hash = "#/settings"; });
  await expect(safari.getByText("only in the installed app")).toBeVisible();
  // The slide between screens, cut short by the next one.
  await safari.goBack();
  await safari.locator("#tabs [data-tab=workspaces]").click();
  await safari.locator(".screen:not(.off) .ws").first().click();
  await safari.goBack();
  await safari.goForward();
  await safari.goBack();
  await expect(safari.locator(".screen:not(.off)")).toHaveCount(1);
  await expect(safari.locator(".screen:not(.off) h1")).toHaveText("Workspaces");
} finally {
  await browser.close();
  host.kill();
}
assert.deepEqual(errors, []);
