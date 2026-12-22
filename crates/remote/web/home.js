// The sidebar's projects and workspaces, for thumbs.

import { app, gear } from "./app.js";
import { seen } from "./inbox.js";
import { back, go, path, pullable } from "./nav.js";
import { act, badge, checkIcon, copy, counts, empty, h, icon, longPress, menu, pic, plural, prIcon, skeleton, toast, visible } from "./ui.js";
import * as create from "./create.js";
import * as move from "./move.js";

const FOLDS = "recur.folds";
const VIEW = "recur.view";
const SEARCH = 52;

const stored = (key) => {
  try {
    return JSON.parse(localStorage.getItem(key)) || {};
  } catch {
    return {};
  }
};
const folds = stored(FOLDS);
const folded = (key, otherwise = false) => folds[key] ?? otherwise;
/** This phone's own `{status, hidden}`: grouped by status, hidden projects shown. */
const view = stored(VIEW);

export function open(frame) {
  const { body } = frame;
  let query = "";
  const field = h("input", {
    type: "search", "aria-label": "Search projects and workspaces", placeholder: "Search",
    autocapitalize: "off", autocomplete: "off", spellcheck: "false",
    oninput: () => {
      query = field.value.trim().toLowerCase();
      draw();
    },
  });
  const search = h("div.search", null, icon("search"), field);
  const list = h("div.tree");
  const toggle = (key, value) => {
    folds[key] = value;
    localStorage.setItem(FOLDS, JSON.stringify(folds));
    draw();
  };
  const set = (key, value) => {
    view[key] = value;
    localStorage.setItem(VIEW, JSON.stringify(view));
    draw();
  };
  const options = () => {
    const hidden = app.home?.projects.filter((p) => p.hidden).length || 0;
    menu("View", [
      view.status
        ? ["folder", "Group by project", () => set("status", false)]
        : ["circle-fading-check", "Group by status", () => set("status", true)],
      view.hidden
        ? ["eye", "Hide hidden projects", () => set("hidden", false)]
        : hidden > 0 && ["eye-off", `Show ${plural(hidden, "hidden project")}`, () => set("hidden", true)],
    ]);
  };
  const draw = () => {
    if (holding) return void (held = draw);
    frame.title(h("h1", null, "Workspaces"), h("span.connecting-note", null, `Connecting to ${app.name()}…`), h("span.grow"),
      h("button.ib", { "aria-label": "View options", onclick: options }, icon("sliders-horizontal")), gear());
    list.replaceChildren(...tree(query, toggle));
  };
  body.append(search, list);
  pullable(frame, () => app.refresh(true));
  draw();
  // The search field is a pull away.
  const rest = () => (query ? 0 : SEARCH);
  requestAnimationFrame(() => { if (!body.scrollTop) body.scrollTop = SEARCH; });
  return { lists: draw, rest };
}

function tree(query, toggle) {
  if (!app.home) return skeleton(9);
  const { workspaces, groups = [] } = app.home;
  if (!app.home.projects.length) return [empty("box", "No projects yet", "Add a project in Recur on the host, and it shows up here.")];
  const projects = app.home.projects.filter((p) => view.hidden || !p.hidden);
  if (!projects.length) return [empty("eye-off", "Every project is hidden", "Show hidden projects from the view options.")];
  const by = new Map(projects.map((p) => [p.id, []]));
  for (const w of workspaces) by.get(w.project)?.push(w);
  const hit = (text) => text.toLowerCase().includes(query);
  const known = new Set(groups.map((g) => g.id));
  if (view.status) {
    // In the order the projects are drawn by project.
    const order = [...groups.flatMap((g) => projects.filter((p) => p.group === g.id)), ...projects.filter((p) => !known.has(p.group))];
    const out = statuses(order, by, query && ((w, p) => hit(w.title) || hit(w.branch) || hit(p.name)), toggle);
    return out.length ? out : [empty("search", "Nothing matches")];
  }
  const section = (p) => {
    let list = by.get(p.id);
    if (query && !hit(p.name)) {
      list = list.filter((w) => hit(w.title) || hit(w.branch));
      if (!list.length) return null;
    }
    return project(p, list, Boolean(query), toggle);
  };
  const out = [];
  for (const g of groups) {
    const members = projects.filter((p) => p.group === g.id).map(section).filter(Boolean);
    if (!members.length) continue;
    const key = `g:${g.id}`;
    const shut = !query && folded(key);
    out.push(h("section.group-of", null,
      h("button.group-head", { "aria-expanded": String(!shut), onclick: () => toggle(key, !shut) }, icon("chevron-down"), g.name),
      !shut && members));
  }
  out.push(...projects.filter((p) => !known.has(p.group)).map(section).filter(Boolean));
  if (out.length) return out;
  return [empty("search", "Nothing matches")];
}

/** Roots, each followed by its children. */
function nest(list) {
  const ids = new Set(list.map((w) => w.id));
  const child = (w) => w.parent && w.parent !== w.id && ids.has(w.parent);
  const kids = Map.groupBy ? Map.groupBy(list.filter(child), (w) => w.parent)
    : list.filter(child).reduce((m, w) => m.set(w.parent, [...(m.get(w.parent) || []), w]), new Map());
  return list.filter((w) => !child(w)).flatMap((w) => {
    const below = kids.get(w.id) || [];
    return [{ w, below: below.length > 0 }, ...below.map((c, i) => ({ w: c, nested: true, last: i === below.length - 1 }))];
  });
}

/** What schedules made, with their children, and the rest. */
function split(list) {
  const scheduled = new Set(list.filter((w) => w.scheduled).map((w) => w.id));
  for (let grew = true; grew;) {
    grew = false;
    for (const w of list) {
      if (!scheduled.has(w.id) && scheduled.has(w.parent)) {
        scheduled.add(w.id);
        grew = true;
      }
    }
  }
  return [list.filter((w) => !scheduled.has(w.id)), list.filter((w) => scheduled.has(w.id))];
}

/** A workspace's by-status section, from its PR. */
const statusOf = (w) => {
  const life = w.pr?.life;
  if (w.state === "merged" || life === "merged") return "done";
  if (!life || life === "draft") return "progress";
  return life === "closed" ? "closed" : "review";
};

const STATUSES = [
  ["progress", "In progress", () => icon("git-branch")],
  ["review", "In review", () => prIcon("open")],
  ["done", "Done", () => prIcon("merged")],
  ["closed", "Closed", () => prIcon("closed")],
  ["copies", "Working copies", () => icon("house")],
];

/** The desktop's by-status sections; Done, Closed and Working copies start folded. */
function statuses(projects, by, match, toggle) {
  const sections = { progress: [], review: [], done: [], closed: [], copies: [] };
  for (const p of projects) {
    const list = by.get(p.id);
    const [regular] = split(list.filter((w) => !w.main));
    for (const w of regular) if (!match || match(w, p)) sections[statusOf(w)].push({ w, p });
    const main = list.find((w) => w.main);
    if (main && (!match || match(main, p))) sections.copies.push({ w: main, p });
  }
  return STATUSES.filter(([id]) => sections[id].length).map(([id, label, glyph]) => {
    const rows = sections[id];
    const key = `st:${id}`;
    const shut = !match && folded(key, id !== "progress" && id !== "review");
    return h("section.group-of", null,
      h("button.group-head", { "aria-expanded": String(!shut), onclick: () => toggle(key, !shut) },
        icon("chevron-down"), glyph(), label, h("span.count", null, rows.length), shut && chip(sum(rows.map((r) => r.w)))),
      !shut && h("div.rows", null, rows.map(row)));
  });
}

const sum = (list) => list.reduce((n, w) => n + app.waiting(w), 0);
const chip = (n) => badge(n, n === 1 ? "Needs you" : `${n} waiting`);

function project(p, list, searching, toggle) {
  const key = `p:${p.id}`;
  const shut = !searching && folded(key);
  const main = list.find((w) => w.main);
  const [regular, scheduled] = split(list.filter((w) => !w.main));
  const schedKey = `s:${p.id}`;
  const schedShut = !searching && folded(schedKey, true);
  return h("section.project", null,
    h("button.project-head", { "aria-expanded": String(!shut), onclick: () => toggle(key, !shut) },
      pic(p), h("span.name", null, p.name), chip(sum(list)), icon("chevron-down")),
    !shut && h("div.rows", null,
      main && row({ w: main }),
      scheduled.length > 0 && h("button.sched", { "aria-expanded": String(!schedShut), onclick: () => toggle(schedKey, !schedShut) },
        icon("chevron-down"), "Scheduled", h("span.grow"), chip(sum(scheduled))),
      !schedShut && nest(scheduled).map((n) => row({ ...n, nested: true })),
      nest(regular).map(row),
      !regular.length && !scheduled.length && p.git && h("p.none", null, "no active workspaces")));
}

/** The state icon of a workspace's row. */
export function stateIcon(w) {
  if (app.running(w) && (app.online() || app.inbox?.live)) return h("span.dot", { role: "img", "aria-label": "Agent running" });
  if (w.main) return icon("house");
  if (w.pr) return prIcon(w.pr.life);
  return w.state === "merged" ? prIcon("merged") : icon("git-branch");
}

export const sandboxIcon = (b) =>
  ({ lost: "server-off", failed: "triangle-alert" })[b.state] || (b.wakes ? "moon" : "box");

/** Wakes a sandbox, has it sleep, or tries again or gives up what did not start. */
export async function sandbox(w, action) {
  try {
    await app.call("phone.sandbox", { workspace_id: w.id, action });
    app.refresh(true);
  } catch (e) {
    toast(e.message, true);
  }
}

/** What a phone may do with one now: `[icon, label, action]`. */
export const sandboxActs = (b) => [
  b.wakes && ["play", b.deleted ? "Start a new sandbox" : "Wake", "wake"],
  b.runs && ["moon", "Sleep now", "sleep"],
  b.state === "failed" && ["refresh-cw", "Try again", "retry"],
  b.state === "lost" && b.saved && ["play", "Continue in a new sandbox", "retry"],
  (b.state === "failed" || (b.state === "starting" && !b.waking)) && ["x", "Give up", "cancel"],
].filter(Boolean);

/** Where a workspace runs, when that is not the host. */
export function placeIcon(w) {
  const moving = app.move(w.id);
  if (moving && !moving.over) {
    const label = app.moveLine(moving);
    return h("span.place", { role: "img", "aria-label": label, title: label }, icon("arrow-right-left"));
  }
  const b = app.sandbox(w.id);
  if (b) {
    const label = `${b.name}: ${b.line}`;
    return h("span.place", { role: "img", "aria-label": label, title: label, "data-sandbox": b.state }, icon(sandboxIcon(b)));
  }
  const m = w.place && app.machine(w.place);
  if (!m) return null;
  const label = m.online ? `On ${m.name}` : `On ${m.name}, offline`;
  return h("span.place", { role: "img", "aria-label": label, title: label }, icon(m.online ? "server" : "server-off"));
}

/** `p` names the project a row is in, where nothing around it does. */
function row({ w, nested, last, below, p }) {
  const n = app.waiting(w);
  const el = h("a.ws", {
    href: path("ws", w.id, ...(app.brief(w.id)?.chat ? [app.brief(w.id).chat] : [])),
    class: ["ws", nested && "nested", last && "last", below && "has-kids", (app.away(w) || w.gone) && "away"].filter(Boolean).join(" "),
    draggable: "false",
    onclick: () => app.brief(w.id) && seen(app.brief(w.id)),
  },
  h("span.state", null, p && !app.running(w) ? pic(p) : stateIcon(w)),
  h("span.title", null, w.main ? (p ? p.name : "Working copy") : w.title),
  placeIcon(w),
  w.main && w.branch && h("span.branch", null, visible(w.branch)),
  nested && w.steps?.length > 0 && h("span.step-of", null, w.steps.join(" ")),
  h("span.grow"),
  w.pr && checkIcon(w.pr.checks), counts(w.diff), chip(n));
  longPress(el, () => actions(w));
  return removable(w) ? swipeable(w, el) : el;
}

const removable = (w) => !w.main && !app.away(w) && !w.gone && !app.running(w);

// Its history stays; what is not committed or merged does not, and the host says so first.
async function remove(w, more) {
  const risk = await app.call("workspaces.workspace_discard_risk", { id: w.id }).catch(() => "");
  menu(`Remove ${w.title}?`, [["trash", "Remove", async () => {
    try {
      await app.call("workspaces.remove_workspace", { id: w.id });
      toast("Removed");
      // From its own chat, which is gone with it.
      if (more) back();
      app.refresh(true);
    } catch (e) {
      toast(e.message, true);
    }
  }]], h("div.about", null, h("p", null, risk || "It leaves the lists. Its chats are kept on the host."),
    app.sandbox(w.id) && h("p", null, "Its sandbox is deleted.")));
}

const REVEAL = 88;
/** The row swiped open, which a redraw keeps open: `{id, box, shut}`. */
let swiped = null;
/** A redraw would drop the drag under the finger, so it waits for the release. */
let holding = false;
let held = null;
addEventListener("pointerdown", (e) => {
  if (swiped && !swiped.box.contains(e.target)) swiped.shut();
}, true);

/** Swiping a row left shows Remove under it. */
function swipeable(w, el) {
  const box = h("div.swipe", null, h("button.swipe-act", { tabindex: "-1", "aria-hidden": "true", onclick: () => {
    shut();
    remove(w);
  } }, icon("trash"), "Remove"), el);
  const isOpen = () => swiped?.id === w.id;
  const slide = (px, ease) => {
    box.classList.toggle("revealed", px !== 0);
    el.style.transition = ease ? "" : "none";
    el.style.transform = px ? `translateX(${px}px)` : "";
  };
  const open = () => {
    if (!isOpen()) swiped?.shut();
    swiped = { id: w.id, box, shut };
    slide(-REVEAL, true);
  };
  function shut() {
    if (isOpen()) swiped = null;
    slide(0, true);
  }
  if (isOpen()) {
    swiped = { id: w.id, box, shut };
    slide(-REVEAL);
  }
  let at = null;
  let x = 0;
  let sliding = false;
  let slid = false;
  el.addEventListener("pointerdown", (e) => {
    at = [e.clientX, e.clientY];
    sliding = false;
    slid = false;
  });
  el.addEventListener("pointermove", (e) => {
    if (!at) return;
    const dx = e.clientX - at[0];
    if (!sliding) {
      if (Math.abs(dx) < 10) return;
      if (Math.abs(dx) < Math.abs(e.clientY - at[1])) return void (at = null);
      sliding = true;
      holding = true;
      el.setPointerCapture(e.pointerId);
    }
    x = Math.min(0, Math.max(-REVEAL * 1.5, (isOpen() ? -REVEAL : 0) + dx));
    slide(x);
  });
  const end = () => {
    if (!at) return;
    at = null;
    if (!sliding) return;
    slid = true;
    if (x < -REVEAL / 2) open();
    else shut();
    holding = false;
    // After the click that ends a mouse drag, which the old row cancels.
    if (held) setTimeout(held);
    held = null;
  };
  el.addEventListener("pointerup", end);
  el.addEventListener("pointercancel", end);
  // The tap that ends a swipe, or lands on an open row, only closes it.
  el.addEventListener("click", (e) => {
    if (!slid && !isOpen()) return;
    if (!slid) shut();
    slid = false;
    e.preventDefault();
    e.stopImmediatePropagation();
  }, true);
  return box;
}

function moveItem(w) {
  const m = app.move(w.id);
  if (m && !m.over && !m.stuck) return m.cancel && ["x", "Cancel the move", () => move.cancel(w)];
  return ["arrow-right-left", app.away(w) || m?.stuck ? "Continue elsewhere…" : "Move to…", () => move.open(w)];
}

/** What a phone may do with a workspace. */
export function actions(w, head, more, git = []) {
  const brief = app.brief(w.id);
  // Read from its last save: nothing there can be changed now.
  const away = Boolean(app.away(w) || w.gone);
  const unread = brief?.changed || app.inbox?.items.some((i) => i.unread && i.workspaceId === w.id);
  const walking = ["queued", "planning", "coding", "reviewing", "verifying"].includes(w.state);
  const run = (method, args, said) => async () => {
    try {
      await app.call(method, args);
      toast(said);
      app.refresh(true);
    } catch (e) {
      toast(e.message, true);
    }
  };
  const box = app.sandbox(w.id);
  return menu(w.main ? "Working copy" : w.title, [
    !more && ["message-code", "Open workspace", () => go(path("ws", w.id))],
    ["file-diff", "Changes", () => go(path("changes", w.id)), counts(w.diff)],
    ...git,
    w.pr && [prIcon(w.pr.life), `View PR #${w.pr.number}`, () => go(path("pr", w.pr.id)), checkIcon(w.pr.checks)],
    brief && (unread
      ? ["check", "Mark as read", async () => {
        seen(brief);
        app.refresh();
      }]
      : ["circle-dot", "Mark as unread", run("briefing.mark_workspace_unread", { workspace_id: w.id }, "Marked unread")]),
    !away && walking && ["pause", "Pause workflow", run("workspaces.pause_loop", { id: w.id }, "Paused")],
    !away && w.state === "paused" && ["play", "Resume workflow", run("workspaces.resume_loop", { id: w.id }, "Resumed")],
    !away && brief?.reasons?.includes("retryable_failure") && ["refresh-cw", "Retry", run("workspaces.retry_loop", { id: w.id }, "Retrying")],
    !away && (app.running(w) || w.state === "paused") && ["octagon-x", "Stop", () => menu(`Stop ${w.main ? "the working copy" : w.title}?`, [
      ["octagon-x", walking || w.state === "paused" ? "Stop the agents and the workflow" : "Stop the agents", run("briefing.stop_workspace", { workspace_id: w.id }, "Stopped")],
    ])],
    ...(box ? sandboxActs(box).map(([glyph, label, action]) => [glyph, label, () => sandbox(w, action)]) : []),
    !w.main && (app.machines().length > 0 || box || app.home.profiles?.length > 0) && !w.gone && moveItem(w),
    w.branch && ["copy", "Copy branch", () => copy(w.branch), h("span.branch", null, visible(w.branch))],
    w.main && ["plus", "New workspace", () => create.open(w.project)],
    removable(w) && ["trash", "Remove…", () => remove(w, more)],
  ], head, more);
}
