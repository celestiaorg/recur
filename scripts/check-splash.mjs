// Uses src-web's Playwright dependency. Start the src-web dev or
// preview server, then run: node scripts/check-splash.mjs http://localhost:5174
// With no URL, serves the production build itself. Task: mise run test:splash.
import assert from "node:assert/strict";
import { createRequire } from "node:module";

const require = createRequire(
  new URL("../src-web/package.json", import.meta.url),
);
const { chromium, expect } = require("@playwright/test");
const server = process.argv[2]
  ? null
  : await (
      await import(require.resolve("vite"))
    ).preview({
      configFile: false,
      root: new URL("../src-web", import.meta.url).pathname,
      preview: { host: "127.0.0.1", port: 5183, strictPort: true },
    });

let browser;
try {
  browser = await chromium.launch({
    headless: true,
    executablePath: process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH,
  });
  const page = await browser.newPage({
    viewport: { width: 1440, height: 1000 },
    reducedMotion: "reduce",
  });
  const errors = [];
  page.on("pageerror", (error) => errors.push(error.message));
  const url = new URL(process.argv[2] ?? "http://127.0.0.1:5183");
  await page.goto(url.href);

  assert.match(await page.locator("h1").innerText(), /Coding agents,\s+in parallel\./);
  assert.equal(
    await page
      .locator(".bn-nav img")
      .evaluate((el) => el.naturalWidth),
    720,
  );

  // The docs link to recur.build/#download.
  await expect(page.locator("#download .bn-button").first()).toHaveAttribute(
    "href",
    /Recur-/,
  );

  for (const [block, id] of [
    [".bn-hero", "bn-hero-downloads"],
    [".bn-close", "bn-close-downloads"],
  ]) {
    await page
      .locator(block)
      .getByRole("button", { name: /Other downloads/ })
      .click();
    const downloads = page.locator(`#${id}`);
    await expect(downloads).toBeVisible();
    await expect(downloads.getByRole("link", { name: ".rpm" })).toHaveCount(2);
    await page.keyboard.press("Escape");
    await expect(downloads).toBeHidden();
  }

  for (const provider of [
    "Claude Code",
    "Cursor",
    "Codex",
    "Antigravity",
    "OpenCode",
  ]) {
    const icon = page
      .locator(".bn-logos li")
      .filter({ hasText: new RegExp(`^${provider}$`) })
      .locator("svg");
    await expect(icon).toBeVisible();
    await expect(icon).toHaveAttribute("aria-hidden", "true");
    await expect(icon.locator("path").first()).toHaveAttribute("fill", "currentColor");
  }

  const loaded = (image) =>
    expect
      .poll(() => image.evaluate((el) => el.complete && el.naturalWidth > 0))
      .toBe(true);
  const viewer = page.getByRole("dialog");

  // The hero is the app in captures: its sidebar and in-window controls navigate.
  const demo = page.locator(".frame");
  const at = (screen) =>
    expect(demo.locator(".layer img").last()).toHaveAttribute(
      "src",
      `/screenshots/${screen}.png`,
    );
  const go = (name) =>
    demo.getByRole("button", { name, exact: true }).click();
  await at("inbox");
  for (const [name, screen] of [
    ["Issues", "issues"],
    ["Inbox", "inbox"],
    ["Pull requests", "pull-requests"],
    ["Open #486", "pull-request"],
    ["Back to pull requests", "pull-requests"],
    ["Open #482", "workspace-pr"],
    ["Editor", "workspace"],
    ["Schedules", "schedules"],
    ["Insights", "insights"],
    ["Passkey sign-in", "loop"],
    ["Idempotency keys", "uncommitted"],
    ["Webhook retries", "background"],
    ["Session refresh", "workspace"],
    ["Review", "changes"],
    ["Pull request", "workspace-pr"],
    ["Back to Inbox", "inbox"],
    ["Answer 48 hours", "inbox-answered"],
    ["Inbox", "inbox"],
    ["Select Checkout tests", "inbox-checkout"],
    ["Select Session refresh", "inbox-session"],
    ["Review changes", "changes"],
    ["Back to Inbox", "inbox"],
    ["Select Passkey sign-in", "inbox-passkey"],
    ["Open workspace", "loop"],
  ]) {
    await go(name);
    await at(screen);
    await loaded(demo.locator(".layer img").last());
  }
  assert.equal(
    await page.evaluate(() => document.querySelector(".frame").contains(document.activeElement)),
    true,
    "Focus stays in the demo when its control goes away",
  );

  await expect(page.locator("main iframe")).toHaveCount(0);
  await page.setViewportSize({ width: 390, height: 844 });
  for (const [name, screen] of [["Inbox", "inbox"], ["Diff", "changes"]]) {
    await page.locator(".pills").getByRole("button", { name }).click();
    await at(screen);
    const trigger = demo.locator(".capture-trigger");
    await loaded(trigger.locator("img"));
    await trigger.click();
    await expect(viewer).toBeVisible();
    await loaded(viewer.locator("img"));
    assert.ok(
      (await viewer.locator("img").boundingBox()).width > (await trigger.boundingBox()).width,
      "Opening a screenshot enlarges it",
    );
    await viewer.getByRole("button", { name: "Close screenshot" }).click();
    await expect(viewer).toHaveCount(0);
  }

  const brief = page.getByRole("group", { name: "Change brief views" });
  for (const [label, image] of [
    ["Proof", "proof-running"],
    ["Structure", "structure"],
    ["Risk", "risk-note"],
    ["Needs you", "default"],
  ]) {
    const button = brief.getByRole("button", { name: new RegExp(label) });
    await button.click();
    await expect(button).toHaveAttribute("aria-pressed", "true");
    const src = `/images/brief-${image}.webp`;
    await expect(page.locator(".brief")).toHaveAttribute("href", src);
    await expect(page.locator(".brief img")).toHaveAttribute("src", src);
    await loaded(page.locator(".brief img"));
  }
  await page.locator("summary").click();
  await expect(page.locator("pre")).toContainText("mise run check");

  for (const width of [1440, 1024, 768, 390, 320]) {
    await page.setViewportSize({ width, height: 1000 });
    assert.ok(
      await page.evaluate(
        () => document.documentElement.scrollWidth <= innerWidth,
      ),
      `Overflow at ${width}px`,
    );
    const steady = async (
      selector,
      group,
      names,
      what,
      attribute = "aria-pressed",
      value = "true",
    ) => {
      let first;
      for (const name of names) {
        const button = page
          .locator(group)
          .getByRole("button", { name: new RegExp(`^${name}`) });
        await button.click();
        await expect(button).toHaveAttribute(attribute, value);
        const box = await page.locator(selector).boundingBox();
        const size = { width: box.width, height: box.height };
        if (first)
          assert.deepEqual(size, first, `${what} must not shift at ${width}px`);
        else first = size;
      }
    };
    if (width >= 900)
      await steady(
        ".bn-stage",
        ".spots",
        ["Issues", "Insights", "Passkey sign-in"],
        "Demo",
        "aria-current",
        "page",
      );
    await steady(
      ".bn-stage",
      ".pills",
      ["Inbox", "Workspace", "Autopilot", "Diff", "Pull request", "Schedules"],
      "Demo",
    );
    await steady(
      ".run",
      ".steps",
      ["Plan", "Build", "Review", "Fix", "Open PR"],
      "Workflow",
    );
    const tree = page.locator(".tree");
    const offset = await tree.evaluate((el) => {
      const wire = el.querySelector("path.signal").getBoundingClientRect();
      const card = el.querySelector(".branch").getBoundingClientRect();
      return Math.abs(wire.top - (card.top + card.height / 2));
    });
    assert.ok(offset < 2, `Branch wire is off by ${offset}px at ${width}px`);
  }

  const workflow = page.getByRole("group", { name: "Example workflow" });
  const stage = (name) => workflow.getByRole("button", { name, exact: true });
  await expect(workflow.locator(".play")).toHaveCount(0);
  await stage("Review").click();
  await expect(workflow.getByText("1 finding")).toBeVisible();
  await expect(workflow.getByText(/sixth request/)).toBeVisible();
  await stage("Fix").click();
  await expect(workflow.getByText("Merged")).toHaveCount(2);
  await expect(workflow.getByText("Fixing")).toBeVisible();
  await expect(workflow.locator(".flowing").first()).toHaveCSS("animation-name", "none");

  const remote = page.locator("#remote");
  for (const path of ["machines", "sandboxes", "phone"]) {
    await expect(remote.locator(`a[href="/docs/concepts/${path}"]`)).toBeVisible();
  }
  const cranes = remote.locator(".flight");
  const crane = cranes.first();
  await expect(crane).toHaveCSS("animation-name", "none");
  const messages = remote.locator(".message");
  await expect(cranes).toHaveCount(3);
  await expect(messages).toHaveCount(3);
  await expect(crane).toHaveCSS("offset-distance", "100%");
  await expect(messages.last()).toHaveCSS("opacity", "1");
  await expect(remote.getByRole("button")).toBeHidden();

  await page.setViewportSize({ width: 1440, height: 1000 });
  await page.emulateMedia({ reducedMotion: "no-preference" });
  await page.reload();
  await stage("Pause").scrollIntoViewIfNeeded();
  await expect(stage("Build")).toHaveAttribute("aria-pressed", "true", { timeout: 7000 });
  await stage("Pause").click();
  await page.waitForTimeout(4200);
  await expect(stage("Build")).toHaveAttribute("aria-pressed", "true");
  await stage("Review").click();
  await stage("Play").click();
  await expect(stage("Fix")).toHaveAttribute("aria-pressed", "true", { timeout: 7000 });
  await remote.getByRole("button", { name: "Pause crane animation" }).click();
  await expect(crane).toHaveCSS("animation-play-state", "paused");
  await remote.getByRole("button", { name: "Play crane animation" }).click();
  await expect(crane).toHaveCSS("animation-play-state", "running");
  await remote.getByRole("button", { name: "Replay crane animation" }).waitFor({ timeout: 7500 });
  for (const bird of await cranes.all()) {
    await expect(bird).toHaveCSS("offset-distance", "100%");
    await expect(bird).toHaveCSS("opacity", "1");
  }
  for (const row of await messages.all()) {
    await expect(row).toHaveCSS("opacity", "1");
  }
  await remote.getByRole("button", { name: "Replay crane animation" }).click();
  await expect(messages.first()).toHaveCSS("opacity", "0");
  await expect(crane).not.toHaveCSS("offset-distance", "100%");
  assert.deepEqual(errors, []);

  console.log(
    "Splash checks passed: downloads, captured screenshots, full-size views, responsive layout, workflow and crane animations, and the hero demo.",
  );
} finally {
  await browser?.close();
  server?.httpServer.closeAllConnections();
  if (server) await new Promise((resolve) => server.httpServer.close(resolve));
}
