// The sidebar's projects and workspaces, for thumbs.

import { app, gear } from "./app.js";
import { seen } from "./inbox.js";
import { back, go, path, pullable } from "./nav.js";
import { act, badge, checkIcon, copy, counts, empty, h, icon, longPress, menu, pic, plural, prIcon, skeleton, toast, visible } from "./ui.js";
import * as create from "./create.js";
import * as move from "./move.js";

const FOLDS = "recur.folds";
const SEARCH = 52;

let folds = {};
try {
  folds = JSON.parse(localStorage.getItem(FOLDS)) || {};
} catch {
  // As if nothing was folded.
}
const folded = (key, otherwise = false) => folds[key] ?? otherwise;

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
  const draw = () => {
    frame.title(h("h1", null, "Workspaces"), h("span.connecting-note", null, `Connecting to ${app.name()}…`), h("span.grow"), gear());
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
  const { projects, workspaces, groups = [] } = app.home;
  if (!projects.length) return [empty("box", "No projects yet", "Add a project in Recur on the host, and it shows up here.")];
  const by = new Map(projects.map((p) => [p.id, []]));
  for (const w of workspaces) by.get(w.project)?.push(w);
  const hit = (text) => text.toLowerCase().includes(query);
  const section = (p) => {
    let list = by.get(p.id);
    if (query && !hit(p.name)) {
      list = list.filter((w) => hit(w.title) || hit(w.branch));
      if (!list.length) return null;
    }
    return project(p, list, Boolean(query), toggle);
  };
  const known = new Set(groups.map((g) => g.id));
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

function row({ w, nested, last, below }) {
  const n = app.waiting(w);
  const el = h("a.ws", {
    href: path("ws", w.id, ...(app.brief(w.id)?.chat ? [app.brief(w.id).chat] : [])),
    class: ["ws", nested && "nested", last && "last", below && "has-kids", (app.away(w) || w.gone) && "away"].filter(Boolean).join(" "),
    draggable: "false",
    onclick: () => app.brief(w.id) && seen(app.brief(w.id)),
  },
  h("span.state", null, stateIcon(w)),
  h("span.title", null, w.main ? "Working copy" : w.title),
  placeIcon(w),
  w.main && w.branch && h("span.branch", null, visible(w.branch)),
  nested && w.steps?.length > 0 && h("span.step-of", null, w.steps.join(" ")),
  h("span.grow"),
  w.pr && checkIcon(w.pr.checks), counts(w.diff), chip(n));
  return longPress(el, () => actions(w));
}

function moveItem(w) {
  const m = app.move(w.id);
  if (m && !m.over && !m.stuck) return m.cancel && ["x", "Cancel the move", () => move.cancel(w)];
  return ["arrow-right-left", app.away(w) || m?.stuck ? "Continue elsewhere…" : "Move to…", () => move.open(w)];
}

/** What a phone may do with a workspace. */
export function actions(w, head, more) {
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
  // Its history stays; what is not committed or merged does not, and the host says so first.
  const remove = async () => {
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
      box && h("p", null, "Its sandbox is deleted.")));
  };
  return menu(w.main ? "Working copy" : w.title, [
    !more && ["message-code", "Open workspace", () => go(path("ws", w.id))],
    ["file-diff", "Changes", () => go(path("changes", w.id)), counts(w.diff)],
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
    !w.main && !away && !app.running(w) && ["trash", "Remove…", remove],
  ], head, more);
}
