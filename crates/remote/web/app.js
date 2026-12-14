// The shell: pairing, the connection, the lists every screen shares, and focus.

import * as chat from "./chat.js";
import * as create from "./create.js";
import * as diff from "./diff.js";
import * as home from "./home.js";
import * as inbox from "./inbox.js";
import * as ask from "./ask.js";
import * as nav from "./nav.js";
import { Host, pair } from "./net.js";
import * as prs from "./prs.js";
import * as settings from "./settings.js";
import { SERVICE_WORKER, badge, h, icon, plural, toast } from "./ui.js";

const TOKEN = "recur.token";
/** The host's NodeId and relay, when this is the page on Recur's website. */
const PEER = "recur.peer";
/** The other hosts the website's page is paired with: `{token, peer, name}`. */
const OTHERS = "recur.others";
/** Names, branches and counts, so the lists paint before the host answers. Never what was said,
 *  asked or run. */
const LISTS = "recur.lists";
/** What this device keeps about the host. */
const KEPT = [TOKEN, PEER, LISTS, "recur.drafts", "recur.queued", "recur.folds", "recur.view", "recur.new", "recur.host"];
/** Kept with each of the other hosts, so switching back finds them. */
const HELD = ["recur.drafts", "recur.queued"];
const REFRESH = 300;
const REFRESH_GAP = 1200;
/** A connection that comes back sooner is not worth a word. */
const PATIENCE = 1500;

export const app = {
  host: null,
  home: null,
  inbox: null,
  prs: null,
  models: new Map(),
  /** Machines whose models are being asked for. */
  asking: new Set(),
  call: (method, args) => app.host.call(method, args),
  online: () => app.host?.state === "online",
  name: () => app.host?.welcome?.name || localStorage.getItem("recur.host") || "The host",
  workspace: (id) => app.home?.workspaces.find((w) => w.id === id),
  project: (id) => app.home?.projects.find((p) => p.id === id),
  machine: (key) => app.home?.machines?.find((m) => m.key === key),
  /** Where a workspace may run besides the host: sandboxes are not one to choose. */
  machines: () => (app.home?.machines || []).filter((m) => !m.sandbox),
  sandbox: (id) => app.home?.sandboxes?.find((b) => b.id === id && !b.movingIn),
  move: (id) => app.home?.moves?.find((m) => m.id === id),
  /** What a move does now, or why it stopped. */
  moveLine: (m) => {
    const to = m.to ? app.machine(m.to)?.name || m.toName || "a sandbox" : app.name();
    if (m.over) return `${m.recover ? `It cannot go on on ${to}.` : `Not moved to ${to}: the workspace is where it was.`} ${m.error}`;
    const rest = m.waits ? `Waiting for ${m.waits}.`
      : m.step === "turn" ? "Goes when the turn ends. Messages wait until it is there."
        : m.now && `${m.now}.`;
    return [m.recover ? `Continuing on ${to}.` : `Moving to ${to}.`, rest].filter(Boolean).join(" ");
  },
  /** Why a workspace cannot be worked in now, when its machine is out of reach. One asleep is
   *  not: what is done there wakes it. */
  away: (w) => {
    const b = app.sandbox(w?.id);
    if (b) return b.state === "lost" ? { name: b.name, sandbox: true } : null;
    const m = w?.place && app.machine(w.place);
    return m && !m.online ? m : null;
  },
  /** Nothing that could run anything of it is connected, whatever its rows last said. */
  runsNothing: (w) => {
    const b = app.sandbox(w?.id);
    if (b) return !b.runs;
    const m = w?.place && app.machine(w.place);
    return Boolean(m && !m.online);
  },
  title: (id) => {
    const w = app.workspace(id);
    return w?.main ? "Working copy" : w?.title || "Workspace";
  },
  brief: (id) => app.inbox?.briefs.find((b) => b.workspaceId === id),
  running: (w) => !app.runsNothing(w) && (Boolean(app.brief(w.id)?.running)
    || ["queued", "planning", "coding", "reviewing", "verifying"].includes(w.state)),
  /** Unseen replies and what waits for an answer, as the desktop's count chips. */
  waiting: (w) => {
    const mine = (list) => list.filter((x) => x.workspaceId === w.id).length;
    const asked = app.inbox ? mine(app.inbox.permissions) + mine(app.inbox.questions) : 0;
    return (app.inbox?.unseen?.[w.id] || 0) + asked + (w.parked ? 1 : 0);
  },
  paired,
  unpair,
  others,
  switchTo,
  refresh,
  focusChat,
  loadPrs,
  loadModels,
};

const tabs = document.getElementById("tabs");
/** What a pairing link carries: the code, and on the website the host's NodeId, relay and the
 *  relay's login. */
let link = { code: "", peer: null };

/** A pairing link's fragment, from the address or pasted. */
export function parseLink(text) {
  const at = text.indexOf("pair=");
  if (at < 0) return null;
  const p = new URLSearchParams(text.slice(at));
  const node = (p.get("host") || "").slice(0, 128);
  const peer = node && { node, relay: p.get("relay") || "", token: p.get("token") || "" };
  return { code: (p.get("pair") || "").slice(0, 32), peer: peer || null };
}

// A pairing link is read once and leaves the address, the history and the screen's own hash.
function takeCode() {
  if (!/^#\/?pair=/.test(location.hash)) return false;
  link = parseLink(location.hash);
  history.replaceState(null, "", location.pathname);
  return true;
}
takeCode();

function forget() {
  for (const key of KEPT) localStorage.removeItem(key);
  app.home = app.inbox = app.prs = null;
  app.models = new Map();
  chat.forget();
}

const same = (a, b) => a?.node === b?.node;

function others() {
  try {
    return JSON.parse(localStorage.getItem(OTHERS)) || [];
  } catch {
    return [];
  }
}

function current() {
  const token = localStorage.getItem(TOKEN);
  const peer = JSON.parse(localStorage.getItem(PEER) || "null");
  return token && peer && { token, peer, name: localStorage.getItem("recur.host") || "" };
}

/** Makes `next` the host this page shows; the one it showed stays paired, among the others, with
 *  its drafts and queued messages. */
function become(next, keepCurrent) {
  const was = keepCurrent && current();
  if (was) for (const key of HELD) was[key] = localStorage.getItem(key);
  const rest = others().filter((o) => !same(o.peer, next.peer) && !same(o.peer, was?.peer));
  if (was && !same(was.peer, next.peer)) rest.unshift(was);
  if (rest.length) localStorage.setItem(OTHERS, JSON.stringify(rest));
  else localStorage.removeItem(OTHERS);
  app.host?.close();
  app.host = null;
  forget();
  localStorage.setItem(TOKEN, next.token);
  if (next.peer) localStorage.setItem(PEER, JSON.stringify(next.peer));
  if (next.name) localStorage.setItem("recur.host", next.name);
  for (const key of HELD) if (next[key]) localStorage.setItem(key, next[key]);
  history.replaceState(null, "", location.pathname);
}

function paired(token, peer) {
  become({ token, peer }, true);
  link = { code: "", peer: null };
  start();
}

// simplify: the website's page shows one host at a time and drops the lists of the one it leaves;
// a Manager shows every machine in one list. A load reads the drafts and queue of the next one.
function switchTo(other) {
  become(other, true);
  location.reload();
}

function unpair() {
  const [next] = others();
  if (next) {
    become(next, false);
    return location.reload();
  }
  app.host?.close();
  app.host = null;
  forget();
  history.replaceState(null, "", location.pathname);
  pairing();
}

function pairing() {
  nav.reset();
  document.body.dataset.screen = "pair";
  nav.configure({ screens: { pair: { open: (frame) => settings.pairing(frame, link, app.host) } }, roots: ["pair"], changed: () => {} });
  history.replaceState({ n: 0 }, "", location.pathname);
  nav.start();
}

/** `mise run dev:phone` hands out a code; other hosts answer 404. */
async function devPair() {
  try {
    const res = await fetch("/dev/pair");
    if (!res.ok) return;
    const { token } = await pair((await res.json()).code, "Dev browser");
    paired(token, null);
  } catch {
    // The pairing screen stays.
  }
}

function start() {
  const token = localStorage.getItem(TOKEN);
  if (!token) return pairing();
  restore();
  const host = new Host(token, JSON.parse(localStorage.getItem(PEER) || "null"));
  app.host = host;
  host.addEventListener("state", () => {
    if (app.host !== host) return;
    if (host.state === "refused") {
      // Revoked, unless only the versions differ.
      if (!/do not match/.test(host.message)) forget();
      return pairing();
    }
    drawStatus();
    for (const s of nav.all()) s.state?.();
  });
  host.addEventListener("online", () => {
    localStorage.setItem("recur.host", host.welcome.name);
    chat.online();
    reportFocus();
    refresh(true).then(() => chat.settled());
    registerWorker();
    settings.resubscribe();
    for (const s of nav.all()) s.online?.();
  });
  host.addEventListener("host:*", (e) => {
    const { name, data } = e.detail;
    for (const s of nav.all()) s.event?.(name, data || {});
    chat.event(name, data || {});
    if (name.startsWith("workspace.")) patch(name, data || {});
    if (name === "machines.changed") {
      if (data?.moves) return loadMoves();
      whole = true;
      app.models.clear();
    }
    if (name.startsWith("pr.")) {
      // A row's PR chip and status come with the workspace list.
      if (name !== "pr.comment" && !data?.pendingOnly) whole = true;
      loadPrs();
    }
    if (!name.startsWith("session.")) refresh();
  });
  nav.reset();
  nav.configure({
    screens: {
      inbox, workspaces: home, prs, recur: chat, ask, ws: chat, changes: diff, diff, turn: diff, pr: prs, settings,
    },
    roots: ["inbox", "workspaces", "recur", "prs"],
    changed: (entry) => {
      document.body.dataset.screen = entry.name;
      document.body.classList.toggle("pushed", !entry.root);
      tabs.inert = !entry.root;
      drawTabs();
      drawStatus();
    },
  });
  nav.start();
}

// ---- shared lists ----

let refreshing = null;
let again = false;
let whole = true;
let refreshed = 0;

/** Reloads what moves, and the lists too when `lists`. A burst of events is one reload. */
function refresh(lists = false) {
  whole ||= lists;
  if (refreshing) {
    again = true;
    return refreshing;
  }
  again = false;
  const wait = app.inbox?.live ? Math.max(REFRESH, refreshed + REFRESH_GAP - Date.now()) : 0;
  refreshing = new Promise((done) => setTimeout(done, wait))
    .then(async () => {
      if (document.visibilityState !== "visible") return;
      refreshed = Date.now();
      const both = whole;
      const [moves, list] = await Promise.all([app.call("phone.inbox"), both && app.call("phone.home")]);
      app.inbox = { ...moves, live: true };
      if (list) {
        app.home = list;
        whole = false;
      }
      keep();
      drawTabs();
      for (const s of nav.all()) s.lists?.();
    })
    .catch((e) => {
      if (e.code !== "offline") toast(e.message, true);
    })
    .finally(() => {
      refreshing = null;
      if (again && app.online()) refresh();
    });
  return refreshing;
}

/** Keeps the workspace list current without asking for it again. */
function patch(name, d) {
  const w = app.workspace(d.workspaceId);
  if (name !== "workspace.updated" || !w || d.archived) {
    whole = true;
    return;
  }
  if (d.short) w.title = d.short;
  if (d.branch) w.branch = d.branch;
  if (d.diff) w.diff = d.diff;
  if (d.state) w.state = d.state;
}

async function loadPrs() {
  app.prs = await app.call("phone.prs");
  keep();
  drawTabs();
  for (const s of nav.all()) s.lists?.();
}

async function loadMoves() {
  if (!app.home) return;
  const before = app.home.moves || [];
  app.home.moves = await app.call("phone.moves");
  // One that is done is somewhere else now.
  const done = before.filter((m) => !app.move(m.id) || app.move(m.id).over);
  if (done.length) {
    await refresh(true);
    // Whoever has it now counts it as seen.
    reportFocus();
    for (const m of done) chat.settled(m.id);
  }
  for (const s of nav.all()) s.lists?.();
}

/** What a machine offers, "" being the host: `{groups, defaults}`. */
async function loadModels(machine = "") {
  if (!app.models.has(machine)) {
    app.asking.add(machine);
    try {
      app.models.set(machine, await app.call("phone.models", { machine }));
    } finally {
      app.asking.delete(machine);
    }
  }
  return app.models.get(machine);
}

function keep() {
  try {
    const { briefs = [], unseen } = app.inbox || {};
    localStorage.setItem(LISTS, JSON.stringify({
      home: app.home,
      prs: app.prs,
      inbox: { unseen, briefs: briefs.map(({ now, ...b }) => b) },
    }));
  } catch {
    // No room, or storage is off: the lists come from the host.
  }
}

function restore() {
  try {
    const had = JSON.parse(localStorage.getItem(LISTS));
    if (!had?.home?.workspaces) return;
    app.home = had.home;
    app.prs = had.prs;
    app.inbox = { permissions: [], questions: [], escalations: [], plans: [], items: [], ...had.inbox };
  } catch {
    localStorage.removeItem(LISTS);
  }
}

// ---- focus ----

const focused = { ws: "", code: "" };

function focusChat(ws, at) {
  focused.ws = ws;
  focused.code = at;
  reportFocus();
}

function reportFocus() {
  if (!app.online()) return;
  const shown = document.visibilityState === "visible";
  const quiet = () => {};
  app.call("client.set_app_focused", { focused: shown }).catch(quiet);
  const [ws, code] = shown ? [focused.ws, focused.code] : ["", ""];
  // A chat of no workspace is an Ask Recur tab.
  if (!ws && code) app.call("briefing.set_app_chat_focus", { visible: true, code }).catch(quiet);
  else app.call("workspaces.set_workspace_chat_focus", { workspace_id: ws, code }).catch(quiet);
}

document.addEventListener("visibilitychange", () => {
  reportFocus();
  if (document.visibilityState === "visible") {
    app.host?.wake();
    if (app.online()) {
      refresh(true);
      nav.top()?.online?.();
    }
  }
});
addEventListener("pagehide", () => {
  if (app.online()) {
    app.call("client.set_app_focused", { focused: false }).catch(() => {});
    app.call("workspaces.set_workspace_chat_focus", { workspace_id: "", code: "" }).catch(() => {});
  }
});
addEventListener("online", () => app.host?.wake());

// iOS draws :active only where something listens for touches.
document.addEventListener("touchstart", () => {}, { passive: true });

// The on-screen keyboard shrinks the visual viewport only. An iOS home screen app can report one
// short by the status bar, which lifts the tabs off the bottom: full screen, the screen is the page.
const full = () => document.documentElement.clientHeight;
const screenHeight = () => {
  if (!navigator.standalone) return 0;
  if (innerWidth === screen.width) return screen.height;
  return innerWidth === screen.height ? screen.width : 0;
};
const fit = () => {
  const { height, scale } = visualViewport;
  const typing = scale === 1 && height < full() - 120;
  document.documentElement.style.setProperty("--vh", `${typing ? height : Math.max(height, screenHeight())}px`);
  document.body.classList.toggle("typing", typing);
};
visualViewport?.addEventListener("resize", fit);
visualViewport?.addEventListener("scroll", () => scrollTo(0, 0));
if (globalThis.visualViewport) fit();

// ---- the frame ----

let patience = 0;

/** What the top bar says about the connection, in the desktop's words. */
function drawStatus() {
  const { host } = app;
  if (!host || host.state === "refused") return;
  const frames = [...document.querySelectorAll(".screen .status")];
  const say = (text) => {
    for (const el of frames) {
      el.hidden = !text;
      el.replaceChildren(...(text ? [icon("triangle-alert"), h("span", null, text)] : []));
    }
  };
  document.body.classList.toggle("connecting", host.state !== "online" && !host.welcome);
  if (host.state === "online") {
    clearTimeout(patience);
    patience = 0;
    return say("");
  }
  const away = () => {
    if (app.host === host && host.state === "offline") {
      say(`${app.name()} is offline. ${host.message || "This is what it last sent."}`);
    }
  };
  if (frames.some((el) => !el.hidden)) return away();
  patience ||= setTimeout(away, PATIENCE);
}

const TABS = [
  ["inbox", "inbox", "Inbox"],
  ["workspaces", "layout-list", "Workspaces"],
  ["new", "plus", "New"],
  ["recur", "message", "Ask Recur"],
  ["prs", "git-pull-request", "Pull requests"],
];

function drawTabs() {
  const at = nav.current();
  const needs = app.inbox ? app.inbox.briefs.filter((b) => b.bucket === "needs").length : 0;
  const counts = { inbox: needs, recur: app.inbox?.askUnseen };
  tabs.replaceChildren(...TABS.map(([key, glyph, label]) => h("button.tab", {
    "data-tab": key,
    "aria-current": key === at ? "page" : undefined,
    onclick: () => (key === "new" ? create.open() : nav.tab(key)),
  },
  h("span.glyph", null, icon(glyph), badge(counts[key], key === "recur" ? plural(counts[key] || 0, "unseen reply", "unseen replies")
    : plural(counts[key] || 0, "workspace needs you", "workspaces need you"))),
  h("span", null, label))));
}

/** The gear of the two main lists. */
export const gear = () => h("a.ib", { href: "#/settings", "aria-label": "Settings" }, icon("settings"));

addEventListener("hashchange", () => {
  if (takeCode()) pairing();
});

/** Once paired: an unpaired page has nothing to keep or to show. */
function registerWorker() {
  navigator.serviceWorker?.register(SERVICE_WORKER).catch(() => {});
}

navigator.serviceWorker?.addEventListener("message", (e) => {
  if (typeof e.data?.open === "string" && e.data.open.startsWith("#/")) nav.go(e.data.open);
});

// A link to another host pairs it too; the host's own page has one host.
if (link.peer) pairing();
else if (!localStorage.getItem(TOKEN) && !("site" in document.documentElement.dataset)) {
  pairing();
  devPair();
} else start();
