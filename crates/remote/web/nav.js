// Screens on a stack that follows the browser's history, and the sheets over them. The header's
// back, the browser's and the phone's are one thing: an entry of the history.

import { h, icon, reduced } from "./ui.js";

const stage = document.getElementById("stage");
const SLIDE = { duration: 240, easing: "cubic-bezier(.2, .8, .2, 1)" };

/** `{ open(frame, params, name) }` by the first part of the hash. */
let screens = {};
/** The screens the tab bar has. They stay built. */
let roots = [];
let changed = () => {};
const kept = new Map();
const stack = [];
const sheets = [];
/** Ends the slide that is on its way. */
let settle = () => {};

export const top = () => stack.at(-1)?.screen;
export const all = () => new Set([...stack, ...kept.values()].map((e) => e.screen));
export const depth = () => stack.length - 1;
export const current = () => stack.at(-1)?.name;

export function configure(options) {
  ({ screens, roots, changed } = options);
}

export function parse(hash) {
  const [name = "", ...params] = hash.replace(/^#\/?/, "").split("/").map((p) => {
    try {
      return decodeURIComponent(p);
    } catch {
      return "";
    }
  });
  return Object.hasOwn(screens, name) ? { name, params } : { name: roots[0], params: [] };
}

export const path = (...parts) => `#/${parts.map(encodeURIComponent).join("/")}`;

/** A screen: its bar, a status line, what scrolls, and what stays at the bottom. */
export class Frame {
  constructor(name) {
    this.bar = h("div.bar");
    this.status = h("p.status", { role: "status", hidden: true });
    this.body = h("div.body", { tabindex: "-1" });
    this.foot = h("div.foot");
    this.el = h("section.screen", { "data-screen": name },
      h("header", null, this.bar, this.status), this.body, this.foot);
  }

  /** A root's bar has a title; a pushed one has a back button. */
  title(...parts) {
    const root = this.el.dataset.root !== undefined;
    this.bar.replaceChildren(...[
      !root && h("button.ib.back", { "aria-label": "Back", onclick: back }, icon("chevron-left")),
      ...parts,
    ].flat().filter(Boolean));
  }
}

function build(hash) {
  const { name, params } = parse(hash);
  const root = roots.includes(name);
  if (root && kept.has(name)) return kept.get(name);
  const frame = new Frame(name);
  if (root) frame.el.dataset.root = "";
  stage.append(frame.el);
  const entry = { name, hash, root, frame, el: frame.el };
  entry.screen = screens[name].open(frame, params, name);
  entry.screen.entry = entry;
  if (root) kept.set(name, entry);
  return entry;
}

function drop(entry) {
  if (entry.root) return;
  entry.screen.leave?.();
  entry.el.remove();
}

/** Every screen and its history position go: pairing, or another host. */
export function reset() {
  settle();
  closeSheets();
  for (const e of new Set([...stack, ...kept.values()])) {
    e.screen.leave?.();
    e.el.remove();
  }
  stack.length = 0;
  kept.clear();
}

/** Shows the top of the stack. `way` is 1 forward, -1 back, 0 at once. */
function show(from, way) {
  settle();
  const to = stack.at(-1);
  if (from && from !== to) from.focus = from.el.contains(document.activeElement) ? document.activeElement : null;
  for (const e of new Set([...stack, ...kept.values()])) {
    const on = e === to;
    e.el.inert = !on;
    e.el.classList.toggle("off", !on);
  }
  if (from && from !== to) {
    from.screen.hide?.();
    // Not into a field: that would bring the keyboard up.
    const had = to.focus?.isConnected && !/TEXTAREA|INPUT/.test(to.focus.tagName) ? to.focus : to.frame.body;
    had.focus({ preventScroll: true });
  }
  to.screen.show?.();
  changed(to);
  const gone = from && from !== to && !stack.includes(from) ? from : null;
  if (gone) gone.el.inert = true;
  let moving = [];
  const end = () => {
    settle = () => {};
    for (const a of moving) a.cancel();
    if (from && from !== to) from.el.classList.remove("moving", "over");
    to.el.classList.remove("over");
    if (gone) drop(gone);
  };
  if (!way || !from || from === to || reduced()) return end();
  from.el.classList.add("moving");
  const [under, over] = way > 0 ? [from, to] : [to, from];
  over.el.classList.add("over");
  const slide = [{ transform: "translateX(100%)" }, { transform: "none" }];
  const shift = [{ transform: "translateX(-24%)" }, { transform: "none" }];
  const direction = way > 0 ? "normal" : "reverse";
  moving = [
    over.el.animate(slide, { ...SLIDE, direction }),
    under.el.animate(shift, { ...SLIDE, direction: way > 0 ? "reverse" : "normal" }),
  ];
  settle = end;
  moving[0].onfinish = end;
}

const at = () => history.state?.n ?? 0;

/** Opens a screen over this one. */
export async function go(hash) {
  await closeSheets();
  history.pushState({ n: stack.length }, "", hash);
  push(hash);
}

function push(hash) {
  const from = stack.at(-1);
  stack.push(build(hash));
  show(from, 1);
}

/** Opens a screen in this one's place; `way` 1 slides it in as the next. */
export async function replace(hash, way = 0) {
  await closeSheets();
  history.replaceState({ n: at() }, "", hash);
  const from = stack.pop();
  stack.push(build(hash));
  show(from, way);
}

/** Switches the tab bar's screen. The active one scrolls to its top. */
export function tab(name) {
  if (stack.length === 1 && stack[0].name === name) {
    stack[0].frame.body.scrollTo({ top: stack[0].screen.rest?.() || 0, behavior: reduced() ? "auto" : "smooth" });
    return;
  }
  replace(path(name));
}

export function back() {
  if (sheets.length) return sheets.at(-1).close();
  if (at() > 0) history.back();
}

/** The first screen. One opened from a link has the Inbox under it. */
export function start() {
  const hash = parse(location.hash).name === roots[0] ? path(roots[0]) : location.hash;
  const { name } = parse(hash);
  if (roots.includes(name)) {
    history.replaceState({ n: 0 }, "", hash);
    stack.push(build(hash));
  } else {
    history.replaceState({ n: 0 }, "", path(roots[0]));
    stack.push(build(path(roots[0])));
    history.pushState({ n: 1 }, "", hash);
    stack.push(build(hash));
  }
  show(null, 0);
}

addEventListener("popstate", (e) => {
  if (!stack.length) return;
  const state = e.state;
  if (!state) {
    // A link, a notification, or an address typed by hand.
    const { name } = parse(location.hash);
    const open = stack.length;
    if (roots.includes(name)) {
      history.replaceState({ n: open - 1 }, "", path(name));
      replace(path(name));
      return;
    }
    history.replaceState({ n: open }, "", location.hash);
    closeSheets(true);
    push(location.hash);
    return;
  }
  const want = state.sheet || 0;
  while (sheets.length > want) sheets.at(-1).hide();
  if (state.sheet > sheets.length) {
    // Forward into a sheet that is gone.
    history.back();
    return;
  }
  const n = state.n;
  const way = e.hasUAVisualTransition ? 0 : Math.sign(n - (stack.length - 1));
  if (n === stack.length - 1 && stack.at(-1).hash === location.hash) return;
  const from = stack.at(-1);
  if (n >= stack.length) {
    stack.push(build(location.hash));
    show(from, way);
    return;
  }
  const gone = stack.splice(n + 1);
  for (const entry of gone) if (entry !== from) drop(entry);
  if (!stack[n] || stack[n].hash !== location.hash) {
    const had = stack[n];
    if (had && had !== from) drop(had);
    stack[n] = build(location.hash);
  }
  show(from, way);
});

document.addEventListener("click", (e) => {
  const a = e.target.closest?.('a[href^="#/"]');
  if (!a || e.defaultPrevented || e.metaKey || e.ctrlKey) return;
  e.preventDefault();
  go(a.getAttribute("href"));
});

// ---- sheets ----

const layer = document.getElementById("sheets");
const app = document.getElementById("app");

/** Closes every open sheet, and resolves once the history is back at its screen. */
export function closeSheets(forget) {
  if (!sheets.length) return Promise.resolve();
  const n = sheets.length;
  for (const s of [...sheets].reverse()) s.hide();
  if (forget) return Promise.resolve();
  return wind(n);
}

function wind(n) {
  return new Promise((done) => {
    addEventListener("popstate", () => done(), { once: true });
    history.go(-n);
  });
}

/** A sheet from the bottom edge: drag it down, tap the scrim or go back to close it. */
export function sheet({ title, body, foot, full, onclose }) {
  const id = `sheet-${Math.random().toString(36).slice(2)}`;
  const opener = document.activeElement;
  const handle = h("div.grip", null,
    h("i", { "aria-hidden": "true" }),
    h("h2", { id, tabindex: "-1" }, title),
    h("button.ib", { "aria-label": "Close", onclick: () => me.close() }, icon("x")));
  const content = h("div.sheet-body", null, [body].flat().filter(Boolean));
  const panel = h(full ? "div.sheet.full" : "div.sheet", { role: "dialog", "aria-modal": "true", "aria-labelledby": id },
    handle, content, foot && h("div.sheet-foot", null, foot));
  const scrim = h("div.scrim", { onclick: () => me.close() });
  const box = h("div.layer", null, scrim, panel);
  let open = true;
  const me = {
    panel,
    body: content,
    hide() {
      if (!open) return;
      open = false;
      sheets.splice(sheets.indexOf(me), 1);
      const under = sheets.at(-1);
      if (under) under.panel.inert = false;
      else app.inert = false;
      onclose?.();
      const gone = () => box.remove();
      if (reduced()) gone();
      else {
        scrim.animate([{ opacity: 1 }, { opacity: 0 }], { ...SLIDE, fill: "forwards" });
        panel.animate([{ transform: panel.style.transform || "none" }, { transform: "translateY(100%)" }],
          { ...SLIDE, duration: 200, fill: "forwards" }).onfinish = gone;
      }
      box.inert = true;
      if (opener?.isConnected) opener.focus({ preventScroll: true });
    },
    close() {
      if (!open) return Promise.resolve();
      me.hide();
      return wind(1);
    },
  };
  const under = sheets.at(-1);
  if (under) under.panel.inert = true;
  sheets.push(me);
  history.pushState({ n: at(), sheet: sheets.length }, "", location.hash);
  layer.append(box);
  app.inert = true;
  handle.querySelector("h2").focus({ preventScroll: true });
  if (!reduced()) {
    scrim.animate([{ opacity: 0 }, { opacity: 1 }], SLIDE);
    panel.animate([{ transform: "translateY(100%)" }, { transform: "none" }], SLIDE);
  }
  drag(handle, panel, () => me.close());
  return me;
}

function drag(handle, panel, close) {
  let from = null;
  let y = 0;
  let began = 0;
  handle.addEventListener("pointerdown", (e) => {
    if (e.target.closest("button")) return;
    from = e.clientY;
    y = 0;
    began = e.timeStamp;
    handle.setPointerCapture(e.pointerId);
  });
  handle.addEventListener("pointermove", (e) => {
    if (from === null) return;
    y = Math.max(0, e.clientY - from);
    panel.style.transform = `translateY(${y}px)`;
  });
  const end = (e) => {
    if (from === null) return;
    from = null;
    const quick = y > 24 && y / Math.max(1, e.timeStamp - began) > 0.5;
    if (y > 120 || quick) return close();
    if (!reduced()) panel.animate([{ transform: panel.style.transform }, { transform: "none" }], SLIDE);
    panel.style.transform = "";
  };
  handle.addEventListener("pointerup", end);
  handle.addEventListener("pointercancel", end);
}

addEventListener("keydown", (e) => {
  if (e.key === "Escape" && sheets.length) sheets.at(-1).close();
});

/** Pulling a list down past its top runs `run`. */
export function pullable(frame, run) {
  const { body } = frame;
  const hint = h("div.pull", { "aria-hidden": "true" }, icon("loader"));
  frame.el.querySelector("header").append(hint);
  let from = null;
  let far = 0;
  const show = (px) => {
    hint.style.transform = `translate(-50%, ${px}px)`;
    hint.style.opacity = Math.min(1, px / 56);
  };
  body.addEventListener("touchstart", (e) => {
    from = body.scrollTop <= 0 && e.touches.length === 1 ? e.touches[0].clientY : null;
    far = 0;
  }, { passive: true });
  body.addEventListener("touchmove", (e) => {
    if (from === null) return;
    if (body.scrollTop > 0) {
      from = null;
      return show(0);
    }
    far = Math.max(0, (e.touches[0].clientY - from) / 2);
    show(Math.min(far, 72));
  }, { passive: true });
  const end = async () => {
    if (from === null) return;
    from = null;
    if (far < 56) return show(0);
    hint.classList.add("spin");
    show(56);
    await Promise.resolve(run()).catch(() => {});
    hint.classList.remove("spin");
    show(0);
  };
  body.addEventListener("touchend", end);
  body.addEventListener("touchcancel", end);
}
