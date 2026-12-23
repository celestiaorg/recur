// One workspace's chats: the transcript in pages, the live turn, and the composer.

import { app } from "./app.js";
import { docked, forWorkspace, steps as planSteps } from "./ask.js";
import { diffLines, fileRows } from "./diff.js";
import { actions, placeIcon, sandbox, sandboxActs, sandboxIcon } from "./home.js";
import * as move from "./move.js";
import * as nav from "./nav.js";
import { HostError, randomId } from "./net.js";
import {
  MODES, OFFLINE, act, ago, base, copy, copyButton, dir, duration, findingTitle, h, html, icon, longPress, menu, modeIcon,
  modeLabel, pic, pick, place, plural, reduced, ring, severity, skeleton, toast, visible,
} from "./ui.js";

const PAGE = 60;
/** The most rows a running turn reloads, under the host's 200 a page so what arrives meanwhile fits. */
const TAIL = 150;
const TAIL_DELAY = 250;
const RENDER_GAP = 150;
/** Longer live text shows unrendered until its block is done. */
const MAX_LIVE = 24_000;
const NEAR_BOTTOM = 80;
/** How often an open sheet on a running step or process refreshes. */
const LIVE_POLL = 2000;
/** How long typing pauses before an action's args are completed. */
const COMPLETE_DELAY = 200;
const DRAFTS = "recur.drafts";
const QUEUED = "recur.queued";
const MAX_DRAFTS = 50;
/** What the host takes as a pasted image; anything else a phone picks is redrawn as JPEG. */
const IMAGE_TYPES = ["image/png", "image/jpeg", "image/gif", "image/webp"];
/** A larger photo is scaled down to this edge, or redrawn when its file is larger than that. */
const MAX_EDGE = 2048;
const MAX_IMAGE = 4 << 20;
/** A message's images as base64, well under the host's 16 MiB frame. */
const MAX_ATTACHED = 10 << 20;
const attachedSize = (images) => images.reduce((n, p) => n + p.data.length, 0);
const MAX_PICTURES = 32 << 20;
/** The titlebar's git actions: the agent does those that are prompt actions, the host the rest. */
const GIT = {
  commit: "git-commit", update: "arrow-up", push: "upload", merge: "git-merge", "open-pr": "git-pull-request",
  "pull-pr": "arrow-up", "push-pr": "upload", "force-push-pr": "upload",
};
const AGENT_GIT = ["commit", "open-pr"];
const CONFIRM_GIT = ["merge", "force-push-pr"];

// By `<workspace>/<code>`, so they survive a look at another screen and a reload. Queued messages
// (`{text, images, id, client}`) wait for the host and for the chat's turn to end, then go in order. Once
// sent, one keeps its call id until it has an answer, so asking again never runs it twice.
const drafts = new Map();
const queued = new Map();
try {
  for (const [k, v] of Object.entries(JSON.parse(localStorage.getItem(DRAFTS)) || {})) drafts.set(k, String(v));
  for (const [k, v] of Object.entries(JSON.parse(localStorage.getItem(QUEUED)) || {})) {
    queued.set(k, v.filter((m) => typeof m?.text === "string"));
  }
} catch {
  // No drafts.
}
/** Mode, model and flags chosen for the next message. */
const picks = new Map();
/** Images chosen for the next message (`{id, name, mime, data}`), while the page runs; `new` holds
 *  a new workspace's. */
export const attached = new Map();
/** Images of user messages as `{got, size}` of a `data:` URL, by `<workspace>/<file>`, oldest first. */
const pictures = new Map();
/** Message images not yet scrolled near, and what fetches each. */
const unseen = new WeakMap();
const seen = new IntersectionObserver((entries) => {
  for (const e of entries) {
    if (!e.isIntersecting) continue;
    seen.unobserve(e.target);
    unseen.get(e.target)?.();
  }
}, { rootMargin: "400px" });
/** First messages the host sends once their worktree is ready. */
const first = new Map();
const keyOf = (ws, code) => `${ws}/${code}`;
/** The `agent.updated` id of a chat; one with no workspace is an Ask Recur tab. */
const agentOf = (ws, code) => (ws ? `${ws}-${code}` : `app-${code}`);

function draft(key, text) {
  drafts.delete(key);
  if (text) drafts.set(key, text);
  while (drafts.size > MAX_DRAFTS) drafts.delete(drafts.keys().next().value);
  localStorage.setItem(DRAFTS, JSON.stringify(Object.fromEntries(drafts)));
}

function keepQueue() {
  const all = (images) => Object.fromEntries([...queued].filter(([, list]) => list.length)
    .map(([key, list]) => [key, list.map(({ text, id, client, ...m }) => ({ text, id, client, images: images ? m.images : undefined }))]));
  try {
    localStorage.setItem(QUEUED, JSON.stringify(all(true)));
  } catch {
    // simplify: images that do not fit in storage wait in memory only; a reload sends the text alone.
    localStorage.setItem(QUEUED, JSON.stringify(all(false)));
  }
}

function enqueue(key, { text, images }) {
  queued.set(key, [...(queued.get(key) || []), { text, images }]);
  keepQueue();
}

/** Images go back to the composer. */
function reattach(key, images = []) {
  const all = [...images, ...(attached.get(key) || [])];
  if (all.length) attached.set(key, all);
  else attached.delete(key);
}

/** A picked file as the host takes it: a large photo is scaled down, another type redrawn. */
async function prepare(file) {
  const bitmap = await createImageBitmap(file);
  const scale = Math.min(1, MAX_EDGE / Math.max(bitmap.width, bitmap.height));
  let blob = file;
  if (scale < 1 || file.size > MAX_IMAGE || !IMAGE_TYPES.includes(file.type)) {
    const canvas = h("canvas", { width: Math.round(bitmap.width * scale), height: Math.round(bitmap.height * scale) });
    canvas.getContext("2d").drawImage(bitmap, 0, 0, canvas.width, canvas.height);
    blob = await new Promise((r) => canvas.toBlob(r, "image/jpeg", 0.85));
  }
  bitmap.close();
  if (!blob) throw new Error("unreadable");
  const url = await new Promise((resolve, reject) => {
    const r = new FileReader();
    r.onload = () => resolve(r.result);
    r.onerror = () => reject(r.error);
    r.readAsDataURL(blob);
  });
  return { id: `phone-${randomId()}`, name: file.name, mime: blob.type, data: url.slice(url.indexOf(",") + 1) };
}

/** The images an input picked, after those `have()` gives, as many as fit in one message. */
export async function addImages(input, have) {
  const files = [...input.files];
  input.value = "";
  try {
    const got = await Promise.all(files.map(prepare));
    let room = MAX_ATTACHED - attachedSize(have());
    const fit = [];
    for (const p of got) {
      if (p.data.length > room) continue;
      fit.push(p);
      room -= p.data.length;
    }
    if (fit.length < got.length) toast("Images over 10 MB in all go in another message.", true);
    return [...have(), ...fit];
  } catch {
    toast(files.length > 1 ? "These images could not be read." : "This image could not be read.", true);
    return have();
  }
}

/** An image that opens whole on a tap. */
function openable(src, name) {
  const img = h("img", { src, alt: name || "Image" });
  const el = h("button", { "aria-label": `Open ${name || "image"}`,
    onclick: () => img.src && nav.sheet({ title: name || "Image", body: h("img.whole", { src: img.src, alt: name || "Image" }), full: true }) }, img);
  return { el, img };
}

/** A composer's images, each with a button that removes it. */
export const thumbs = (list, remove) => list.map((p) => h("span.thumb", null,
  openable(`data:${p.mime};base64,${p.data}`, p.name).el,
  h("button", { "aria-label": `Remove ${p.name || "image"}`, onclick: () => remove(p) }, icon("x"))));

/** A user message's image, fetched once. */
function fetchPicture(ws, file) {
  const key = `${ws}/${file}`;
  let p = pictures.get(key);
  if (!p) {
    p = { got: app.call("phone.image", { workspace_id: ws, file }), size: 0 };
    pictures.set(key, p);
    p.got.then((src) => {
      p.size = src.length;
      let total = 0;
      for (const x of pictures.values()) total += x.size;
      for (const [k, x] of pictures) {
        if (total <= MAX_PICTURES || x === p) break;
        total -= x.size;
        pictures.delete(k);
      }
    }, () => pictures.get(key) === p && pictures.delete(key));
  }
  return p.got;
}

function dequeue(key, entry) {
  const list = queued.get(key) || [];
  if (list.includes(entry)) list.splice(list.indexOf(entry), 1);
  keepQueue();
}

export function forget() {
  for (const m of [drafts, queued, picks, first, attached, pictures]) m.clear();
}

let view = null;

export function open(frame, [ws, code]) {
  return new Chat(frame, ws || "", code || "");
}

export function arriving(ws, code, text, images) {
  first.set(keyOf(ws, code), { text, images });
}

/** Events reach queued messages of chats that are not on screen too. */
export function event(name, data) {
  if (name !== "agent.updated" || data.status !== "idle") return;
  for (const [key, list] of queued) {
    const [ws, code] = key.split("/");
    // What waits goes along, and is sent where it is then.
    const moving = app.move(ws);
    if (moving && !moving.over && (moving.held || moving.step === "turn")) continue;
    if (data.agentId === agentOf(ws, code) && list.length) flush(ws, code);
  }
}

/** A workspace arrived, or stays, or the host is back (no `id`): its chats that do not run go
 *  on with what waits. */
export function settled(id) {
  for (const [key, list] of queued) {
    const [ws, code] = key.split("/");
    if (!(!id || ws === id) || !list.length) continue;
    // Ask Recur is no workspace: its tab says whether it runs.
    if (!ws) {
      app.call("phone.workspace", { workspace_id: "" })
        .then((info) => info.tabs.find((t) => t.code === code)?.running || flush(ws, code), () => {});
    } else if (!app.running(app.workspace(ws) || { id: ws })) flush(ws, code);
  }
}

/** The host is back. A message sent before this page reloaded is asked for again by its id if the
 *  host still knows this tab; otherwise nobody knows whether it ran, and it is not sent again. */
export function online() {
  const { client, welcome } = app.host;
  for (const [key, list] of queued) {
    const head = list[0];
    if (!head?.id || head.going) continue;
    const [ws, code] = key.split("/");
    if (head.client === client && welcome.resumed) {
      flush(ws, code);
      continue;
    }
    dequeue(key, head);
    failed(key, head, new HostError("outcomeUnknown", "The connection was lost: this may or may not have been sent. Check before trying again."));
  }
}

function shownChat(key) {
  return view?.key === key ? view : null;
}

function flush(ws, code) {
  const key = keyOf(ws, code);
  const next = queued.get(key)?.[0];
  if (!next || next.going || !app.online()) return;
  const shown = shownChat(key);
  if (shown) return shown.deliver(next);
  post(key, next, { workspace_id: ws, code, text: next.text, images: next.images }).catch((e) => waits(key, next) || failed(key, next, e));
}

/** Sends a message; one that waited leaves the queue once the host answered, and the next goes. */
async function post(key, entry, args) {
  const waited = waits(key, entry);
  if (waited) {
    entry.going = true;
    entry.id ??= app.host.nextId++;
    entry.client ??= app.host.client;
    keepQueue();
  }
  try {
    const note = await app.host.call("phone.send", args, entry.id);
    if (waited) {
      dequeue(key, entry);
      const [ws, code] = key.split("/");
      flush(ws, code);
    }
    return note;
  } catch (e) {
    if (waited && e.code !== "offline") dequeue(key, entry);
    throw e;
  } finally {
    entry.going = false;
    shownChat(key)?.drawQueue();
  }
}

/** Still queued: it did not go out, and goes when the host is back. */
const waits = (key, entry) => Boolean(queued.get(key)?.includes(entry));

/** It was not sent, or nobody knows: the person decides. */
function failed(key, message, e) {
  const shown = shownChat(key);
  if (shown) return shown.failed(message, e);
  draft(key, [message.text, drafts.get(key)].filter(Boolean).join("\n\n"));
  reattach(key, message.images);
  toast(e.message, true);
}

function unqueue(key) {
  const list = queued.get(key) || [];
  const back = list.filter((m) => !m.going);
  if (!back.length) return false;
  draft(key, [...back.map((m) => m.text), drafts.get(key)].filter(Boolean).join("\n\n"));
  reattach(key, back.flatMap((m) => m.images || []));
  queued.set(key, list.filter((m) => m.going));
  keepQueue();
  return true;
}

class Chat {
  constructor(frame, ws, code) {
    this.frame = frame;
    this.ws = ws;
    this.code = code;
    this.info = null;
    this.rows = [];
    this.start = 0;
    this.total = 0;
    this.loaded = false;
    this.running = false;
    this.background = [];
    this.wakeup = null;
    this.pick = null;
    this.notes = [];
    this.live = null;
    this.blocks = new Map();
    this.openGroups = new Map();
    this.unread = 0;
    this.sending = first.has(this.key) ? [{ ...first.get(this.key), after: 0 }] : [];

    this.older = h("div.older", { hidden: true }, h("span.spinner"));
    this.list = h("div.transcript");
    this.tail = h("div.transcript");
    this.scroller = frame.body;
    this.scroller.setAttribute("role", "log");
    this.scroller.setAttribute("aria-label", "Transcript");
    this.scroller.tabIndex = 0;
    this.scroller.append(this.older, this.list, this.tail);

    this.latest = h("button.latest", { hidden: true, "aria-label": "Jump to latest", onclick: () => this.toBottom(true) }, icon("chevron-down"), h("b"));
    this.away = h("p.away-note", { role: "status", hidden: true });
    this.cards = h("div.dock-cards");
    this.queue = h("div.queue");
    this.text = h("textarea", {
      rows: "1", "aria-label": "Message", enterkeyhint: "enter",
      oninput: () => {
        draft(this.key, this.text.value);
        this.grow();
        this.drawButtons();
        this.suggest();
      },
      onkeydown: (e) => {
        if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) this.send();
      },
    });
    // The message's commands drawn as chips behind the textarea, whose own text hides meanwhile.
    this.ink = h("div.ink", { "aria-hidden": "true" });
    this.text.addEventListener("scroll", () => (this.ink.scrollTop = this.text.scrollTop));
    this.write = h("div.write", null, this.ink, this.text);
    this.picks = h("div.picks");
    this.buttons = h("div.send");
    this.slash = h("div.menu.slash", { "aria-label": "Commands" });
    this.file = h("input", { type: "file", accept: "image/*", multiple: true, hidden: true, onchange: () => this.pickImages() });
    this.attach = h("button.ib", { "aria-label": "Add images", onclick: () => this.file.click() }, icon("image-plus"));
    this.meter = h("button.ib.meter", { hidden: true, onclick: () => this.contextSheet() });
    this.strip = h("div.attached");
    this.card = h("form.composer", { onsubmit: (e) => e.preventDefault() },
      this.strip, this.write, h("div.in-row", null, this.attach, this.picks, this.meter, this.buttons), this.file);
    frame.foot.append(this.latest, this.away, this.cards, this.queue, this.slash, this.card);

    this.scroller.addEventListener("scroll", () => {
      this.fill();
      if (this.nearBottom()) this.unread = 0;
      this.drawLatest();
    }, { passive: true });
    this.size = new ResizeObserver(() => this.stick && this.toBottom());
    this.size.observe(this.scroller);
    this.list.append(...skeleton(4, "div.skel.prose"));
    this.drawTop();
    this.drawComposer();
    this.drawAttached();
    this.reload();
  }

  get key() {
    return keyOf(this.ws, this.code);
  }

  /** Ask Recur: a chat of no workspace. */
  get app() {
    return !this.ws;
  }

  get listed() {
    return app.workspace(this.ws);
  }

  /** Its machine is out of reach, or it is another's now: this is read and not worked in. */
  get closed() {
    const moving = app.move(this.ws);
    if (moving?.held) return app.moveLine(moving);
    const box = app.sandbox(this.ws);
    // What is sent to one asleep wakes it; one that starts has the first message.
    if (box) return box.closed ? box.line : "";
    const away = app.away(this.listed);
    if (away) {
      const saved = ago(this.info?.savedAt);
      const when = saved === "just now" ? saved : `${saved} ago`;
      return `${away.name} is offline. ${saved ? `Last backup ${when}.` : "This is what it last sent."}`;
    }
    return this.listed?.gone ? `This workspace is on ${this.listed.gone} now. This copy is read-only.` : "";
  }

  get title() {
    if (this.app) return "Ask Recur";
    const w = this.info || app.workspace(this.ws);
    return w?.main ? "Working copy" : w?.title || "Workspace";
  }

  drawTop() {
    const tabs = this.info?.tabs || [];
    const tab = tabs.find((t) => t.code === this.code);
    const name = tab && this.tabLabel(tab);
    const unseen = tabs.some((t) => t.code !== this.code && t.unseen);
    const heading = h("div.heading", null, h("h1", null, this.title),
      name && name !== this.title && h("span.chat-title", null, name));
    const switchable = tabs.length > 1 || (tab && !this.app && !this.closed);
    this.frame.title(switchable ? h("button.heading.more-of", {
      "aria-haspopup": "dialog", "aria-label": `Switch chats, current chat: ${name}${unseen ? ", unread chats" : ""}`,
      onclick: () => this.chats(),
    }, heading, icon("chevron-down"), unseen && h("i.new")) : heading,
    this.app ? h("button.ib", { "aria-label": "New chat", onclick: () => this.newChat() }, icon("plus")) : [
      placeIcon(this.listed || {}),
      h("a.ib.changes", { href: nav.path("changes", this.ws), "aria-label": "Changes" }, icon("file-diff")),
      h("button.ib", { "aria-label": "Workspace actions", "aria-haspopup": "dialog", onclick: () => this.sheet() }, icon("ellipsis")),
    ]);
  }

  show() {
    this.shown = true;
    view = this;
    if (this.loaded) {
      app.focusChat(this.ws, this.code);
      this.reload();
    }
  }

  hide() {
    this.shown = false;
    if (view === this) view = null;
    app.focusChat("", "");
  }

  leave() {
    this.gone = true;
    this.size.disconnect();
    clearTimeout(this.tailTimer);
    clearInterval(this.clock);
    if (view === this) view = null;
  }

  async online() {
    if (!this.shown) return;
    await this.reload();
    if (!this.running && !this.gone) flush(this.ws, this.code);
  }

  state() {
    this.drawTail();
    this.drawComposer();
  }

  lists() {
    if (this.loaded) this.draw();
    this.drawCards();
    this.drawTop();
    if (this.shown) this.loadInfo();
  }

  // ---- loading ----

  async reload() {
    // A restarted host counts from the start again.
    this.seq = 0;
    await this.loadInfo();
    if (this.gone || !this.info) return;
    // Focus first: the host streams only the chat this phone shows.
    if (this.shown) app.focusChat(this.ws, this.code);
    await this.loadRows({ limit: PAGE }, true);
  }

  async loadInfo() {
    let info;
    try {
      info = await app.call("phone.workspace", { workspace_id: this.ws });
    } catch (e) {
      if (!this.info && e.code !== "offline") this.list.replaceChildren(h("p.empty", null, e.message));
      return;
    }
    if (this.gone) return;
    const codes = info.tabs.map((t) => t.code);
    if (!codes.includes(this.code)) this.code = codes[0] || "PA";
    if (!this.info) {
      this.unseen = info.tabs.find((t) => t.code === this.code)?.unseen;
      this.text.value = drafts.get(this.key) || "";
      this.grow();
      if (info.at) app.call("briefing.mark_workspace_viewed", { workspace_id: this.ws, seen_through_activity_at: info.at }).catch(() => {});
    }
    this.info = info;
    this.setRunning(info.tabs.find((t) => t.code === this.code)?.running || false);
    this.drawTop();
    this.drawCards();
    this.drawTail();
    this.drawComposer();
  }

  async loadRows(args, whole) {
    const ask = ++this.asked || (this.asked = 1);
    let page;
    try {
      page = await app.call("phone.chat", { workspace_id: this.ws, code: this.code, ...args });
    } catch (e) {
      if (!this.loaded && e.code !== "offline") this.list.replaceChildren(h("p.empty", null, e.message));
      return;
    }
    if (this.gone || ask !== this.asked) return;
    // The transcript was reset under us, or grew by more than one page.
    if (!whole && (page.total < args.from || page.start > args.from)) return this.loadRows({ limit: PAGE }, true);
    const fresh = !this.loaded;
    const stick = fresh || this.nearBottom();
    const had = this.rows.at(-1)?.i ?? -1;
    if (whole && this.loaded && page.start > this.start) {
      // Keep the older pages already read.
      this.rows = this.rows.filter((r) => r.i < page.start);
      if (!this.rows.length || this.total < page.start) {
        this.rows = [];
        this.start = page.start;
      }
    } else if (whole) {
      this.rows = [];
      this.start = page.start;
    }
    this.rows = [...this.rows.filter((r) => r.i < page.start), ...page.rows];
    this.total = page.total;
    this.since = page.since;
    this.loaded = true;
    const pick = JSON.stringify(page.pick);
    if (pick !== JSON.stringify(this.pick)) {
      this.pick = page.pick;
      this.drawComposer();
    }
    this.context = page.context;
    this.drawMeter();
    this.settle();
    this.background = page.background || [];
    this.wakeup = page.wakeup || null;
    this.setRunning(page.running);
    this.tick();
    if (this.live?.done || !page.running) this.live = null;
    this.draw();
    if (fresh) this.land();
    else if (stick) this.toBottom();
    else this.unread += this.rows.filter((r) => r.i > had && ["text", "user"].includes(r.k)).length;
    this.drawLatest();
    this.fill();
  }

  /** A chat with an unseen turn opens where that turn starts. */
  land() {
    this.toBottom();
    if (!this.unseen || this.running) return;
    const last = this.rows.findLast((r) => r.k === "user");
    const el = last && this.list.querySelector(`[data-i="${last.i}"]`);
    if (!el) return;
    const top = el.offsetTop - 12;
    if (top < this.scroller.scrollTop) this.scroller.scrollTop = top;
    this.stick = this.nearBottom();
  }

  /** Loads older rows near the top. A page of steps folds to a line, which leaves nothing to scroll. */
  fill() {
    if (this.scroller.scrollTop < 900) this.loadOlder();
  }

  async loadOlder() {
    if (!this.loaded || this.loadingOlder || this.start === 0 || !app.online()) return;
    const { start } = this;
    this.loadingOlder = true;
    this.older.hidden = false;
    try {
      const page = await app.call("phone.chat", {
        workspace_id: this.ws, code: this.code, before: start, limit: PAGE,
      });
      if (this.gone) return;
      // Another chat or a reset transcript may have taken its place.
      if (this.start === start) {
        const { scrollHeight, scrollTop } = this.scroller;
        this.rows = [...page.rows, ...this.rows];
        this.start = page.start;
        this.older.hidden = this.start === 0;
        this.draw();
        this.scroller.scrollTop = scrollTop + this.scroller.scrollHeight - scrollHeight;
      } else this.older.hidden = this.start === 0;
    } catch {
      // The next scroll or reload tries again.
      return;
    } finally {
      this.loadingOlder = false;
    }
    this.fill();
  }

  /** Reloads from the last user message or the first working specialist on: what came before is settled. */
  tailSoon() {
    if (this.tailTimer) return;
    this.tailTimer = setTimeout(() => {
      this.tailTimer = null;
      if (this.gone || !this.loaded) return;
      const last = this.rows.findLast((r) => r.k === "user");
      const working = this.rows.find((r) => r.k === "agent" && r.live);
      const from = Math.min(last ? last.i : this.start, working ? working.i : Infinity);
      this.loadRows({ from: Math.max(from, this.total - TAIL) });
    }, TAIL_DELAY);
  }

  // ---- events ----

  event(name, d) {
    if (name === "agent.updated") {
      // A workflow's specialists write into its chat.
      if (this.walks && d.agentId?.startsWith(`${this.ws}-`)) this.tailSoon();
      if (d.agentId !== agentOf(this.ws, this.code)) return;
      this.setRunning(d.status !== "idle");
      this.tailSoon();
      return;
    }
    // Ask Recur's events carry no workspace.
    if ((d.workspaceId || "") !== this.ws) return;
    if (name === "workspace.deleted" || name === "workspace.removed") {
      toast("This workspace was removed.");
      if (nav.top() === this) nav.back();
      return;
    }
    if (!name.startsWith("session.")) return;
    if (this.walks && d.ownerCode === this.code && d.code !== this.code) {
      if (name === "session.step" || name === "session.turn_end") this.tailSoon();
      return;
    }
    if (d.code !== this.code) return;
    if (name === "session.delta") this.delta(d);
    else this.tailSoon();
  }

  delta(d) {
    if (d.parentId) return;
    if (d.seq && d.seq <= (this.seq || 0)) return;
    if (d.seq) this.seq = d.seq;
    if (d.done) {
      if (this.live) this.live.done = true;
      this.tailSoon();
      return;
    }
    if (!this.live || this.live.done) this.live = { text: "", el: h("div.md.live") };
    this.live.text = d.replace ? d.text : this.live.text + d.text;
    this.setRunning(true);
    this.renderLive();
  }

  /** The host renders streaming text too; one request at a time. */
  async renderLive() {
    const { live } = this;
    if (!live || live.busy) return;
    const stick = this.nearBottom();
    if (!live.el.isConnected) {
      live.el.textContent = live.text;
      this.drawTail();
    }
    if (live.text.length > MAX_LIVE) {
      live.el.textContent = live.text;
    } else {
      live.busy = true;
      const text = live.text;
      const out = await app.call("phone.markdown", { text }).catch(() => null);
      if (out !== null) html(live.el, out);
      setTimeout(() => {
        live.busy = false;
        if (this.live === live && live.text !== text) this.renderLive();
      }, RENDER_GAP);
    }
    if (stick) this.toBottom();
  }

  setRunning(on) {
    if (this.running === on) return;
    this.running = on;
    this.tick();
    this.drawTail();
    this.drawButtons();
  }

  // ---- drawing ----

  nearBottom() {
    const { scrollHeight, scrollTop, clientHeight } = this.scroller;
    this.stick = scrollHeight - scrollTop - clientHeight < NEAR_BOTTOM;
    return this.stick;
  }

  toBottom(smooth) {
    this.stick = true;
    this.unread = 0;
    this.scroller.scrollTo({ top: this.scroller.scrollHeight, behavior: smooth && !reduced() ? "smooth" : "instant" });
    this.drawLatest();
  }

  drawLatest() {
    const { scrollHeight, scrollTop, clientHeight } = this.scroller;
    this.latest.hidden = !this.loaded || scrollHeight - scrollTop - clientHeight < 240;
    this.latest.lastChild.textContent = this.unread || "";
    this.latest.setAttribute("aria-label", this.unread ? `Jump to latest, ${this.unread} new` : "Jump to latest");
  }

  draw() {
    const kept = new Map();
    const blocks = group(this.rows);
    // A steer sent mid-tool lands below the step still running: that group stays the tail.
    const tail = blocks.findLastIndex((b) => b.steps || b.rows[0].k !== "user");
    const els = blocks.map((b, n, list) => {
      const last = n === list.length - 1;
      const live = n === tail && this.running;
      const id = `${b.steps ? "s" : b.agents ? "a" : "m"}${b.rows[0].i}`;
      const json = JSON.stringify(b.rows) + live + this.openGroups.get(id) + (b.rows[0].k === "turn" && [last, this.running, Boolean(this.closed), this.walks].join())
        + (b.agents ? [...this.openGroups].filter(([k]) => k.startsWith(`${id}.`)).join() : "")
        + (b.rows[0].k === "fanout" ? JSON.stringify(b.rows[0].wave?.children.map(childState)) : "");
      const had = this.blocks.get(id);
      const el = had?.json === json ? had.el : b.steps ? this.steps(b.rows, id, live) : b.agents ? this.agents(b.rows, id) : this.row(b.rows[0], last);
      el.dataset.i = b.rows[0].i;
      kept.set(id, { json, el });
      return el;
    });
    this.blocks = kept;
    // Only what changed moves, so a selection or an open detail survives.
    let at = this.list.firstChild;
    for (const el of els) {
      if (el === at) at = at.nextSibling;
      else this.list.insertBefore(el, at);
    }
    while (at) {
      const next = at.nextSibling;
      at.remove();
      at = next;
    }
    if (!els.length && this.loaded && !this.sending.length) {
      this.list.append(h("div.empty", null, h("p", null, this.app
        ? "Ask what needs you or how a task is going, start a workspace, or pass instructions to an agent."
        : this.code === "MA" ? "Ask where this workflow stands, or steer it."
        : "Ask the agent, or tell it what to change: the mode below decides whether it may edit.")));
    }
    this.drawTail();
  }

  row(r, last) {
    switch (r.k) {
      case "user": {
        const el = h("div.user", null, r.text, r.images?.length > 0 && h("div.pics", null, ...r.images.map((p) => this.picture(p))));
        return longPress(el, () => menu("Message", [["copy", "Copy", () => copy(r.text)]]));
      }
      case "text":
        return html(h("div.md"), r.html);
      case "turn":
        return this.turn(r, last);
      case "fanout":
        return fanout(r);
      case "agent":
        return h("p.caps", null, r.text);
      case "fact":
        return html(h("div.note.left"), r.html);
      case "stopped":
        return h("p.stopped", null, icon("octagon-x"), r.text || "Stopped by user");
      case "error":
        return h("div.card.chat-error", { role: "alert" }, h("p.title", null, icon("circle-alert"), r.title), r.text && h("p", null, r.text));
      default:
        return notice(r);
    }
  }

  /** Fetched once scrolled near, shown once it came; a tap opens it whole. */
  picture({ file, name }) {
    const { el, img } = openable(undefined, name);
    unseen.set(el, () => fetchPicture(this.ws, file).then((src) => {
      img.src = src;
    }, () => el.replaceChildren(h("span.faint", null, name || "Image"))));
    seen.observe(el);
    return el;
  }

  /** "completed in 42s", what it filed, and what it changed. */
  turn(r, last) {
    const reply = () => {
      const texts = this.rows.slice(0, this.rows.findIndex((x) => x.i === r.i));
      const text = texts.findLast((x) => x.k === "text");
      return text ? html(h("div"), text.html).textContent.trim() : "";
    };
    const ids = [this.ws, this.code, r.id];
    const found = r.findings || [];
    const box = h("div.turn", null, h("div.turn-end", null,
      h("span", null, r.ms ? `completed in ${duration(r.ms)}` : "completed"),
      found.length > 0 && h("span", null, "·"), found.length > 0 && h("span.cyan", null, plural(found.length, "finding")),
      copyButton("Copy reply", reply),
      r.files && h("a.act", { href: nav.path("turn", ...ids), "aria-label": "Changes this turn", title: "Changes this turn" }, icon("file-diff")),
      r.id && !this.closed && h("button.act", { "aria-label": "Fork", title: "Fork", onclick: () => this.fork(r.id) }, icon("split")),
      r.id && !this.closed && !last && !this.walks && !this.running &&
        h("button.act", { "aria-label": "Reset to here", title: "Reset to here", onclick: () => this.reset(r) }, icon("undo"))));
    if (found.length) box.append(findings(found));
    if (r.files && last && !this.running) {
      const card = h("div.card.changed", null, ...skeleton(1));
      box.append(card);
      app.call("phone.changes", { workspace_id: this.ws, code: this.code, message_id: r.id }).then((list) => {
        if (!list.files.length) return card.remove();
        const more = list.files.length > 4;
        card.replaceChildren(fileRows("t", ids, { files: more ? list.files.slice(0, 3) : list.files }),
          more ? h("a.more", { href: nav.path("turn", ...ids) }, `Show all ${list.total}`) : "");
        if (this.stick) this.toBottom();
      }, () => card.remove());
    }
    return box;
  }

  /** Branches the chat at a finished turn: a new chat here, or a new workspace. */
  fork(id) {
    const run = (method, open) => async () => {
      try {
        open(await app.call(method, { workspace_id: this.ws, code: this.code, message_id: id }));
      } catch (e) {
        toast(e.message, true);
      }
    };
    menu("Fork", [
      ["split", "Fork chat", run("workspaces.fork_workspace_chat", (tab) => {
        if (!tab.code) throw new Error("Could not fork this chat.");
        nav.replace(nav.path("ws", this.ws, tab.code));
      })],
      ["plus", "Fork to new workspace", run("workspaces.fork_workspace_chat_to_workspace", (w) => {
        if (!w.id) throw new Error("Could not fork to a new workspace.");
        app.refresh(true);
        nav.go(nav.path("ws", w.id));
      })],
    ]);
  }

  /** Drops every later message, and the files a later turn changed. */
  reset(r) {
    const files = this.rows.some((x) => x.i > r.i && x.k === "turn" && x.files);
    menu("Reset to this point?", [["undo", "Reset", async () => {
      try {
        await app.call("workspaces.reset_workspace_chat", { workspace_id: this.ws, code: this.code, message_id: r.id });
        await this.loadRows({ limit: PAGE }, true);
      } catch (e) {
        toast(e.message, true);
      }
    }]], h("div.about", null, h("p", null, files
      ? "Files in the worktree go back to how they were at the end of this turn, and every later message in this chat is removed. This cannot be undone."
      : "Every later message in this chat is removed. Files in the worktree are not changed. This cannot be undone.")));
  }

  /** A workflow's specialists, one row per dispatch; a live one starts open. */
  agents(rows, id) {
    return h("div.card.agents", null, rows.map((r) => {
      const key = `${id}.${r.i}`;
      const on = this.openGroups.get(key) ?? Boolean(r.live);
      const text = !on && !r.live && r.rows.findLast((x) => x.k === "text");
      return h("div.agent", null,
        h("button.agent-head", { "aria-expanded": String(on), onclick: () => {
          this.openGroups.set(key, !on);
          this.draw();
        } }, modeIcon(r.mode), h("span.name", null, r.name),
        text && h("span.meta", null, html(h("div"), text.html).textContent.trim()),
        h("span.state", null, r.live && h("span.dot"), r.live ? "working" : "finished")),
        on && h("div.agent-body", null, r.rows.length ? group(r.rows).map((b, n, list) => b.steps
          ? this.steps(b.rows, `${key}.${n}`, r.live && n === list.length - 1)
          : this.row(b.rows[0], false)) : h("p.note.left", null, "No output yet.")));
    }));
  }

  /** A run of steps folds to its summary; while it runs the newest one shows. */
  steps(rows, id, live) {
    if (rows.length === 1) return h("div.steps", null, this.step(rows[0]));
    const on = this.openGroups.get(id) || false;
    const tail = live && !on ? rows.at(-1) : null;
    const head = tail ? rows.slice(0, -1) : rows;
    return h("div.steps", null,
      h("button.steps-head", { "aria-expanded": String(on), onclick: () => {
        this.openGroups.set(id, !on);
        this.draw();
      } }, icon("chevron-right"), summary(head, rows)),
      (on ? rows : tail ? [tail] : []).map((r) => this.step(r)));
  }

  step(r) {
    if (r.k === "tool") {
      const el = h("button.step", { "data-state": r.err ? "err" : undefined, onclick: () => this.detail(r) },
        icon(r.icon), h("span.label", null, r.label), r.meta && r.meta !== r.label && h("span.meta", null, r.meta),
        r.err && h("span.ck.check-fail", { role: "img", "aria-label": "failed" }, icon("x")),
        r.pending && h("span.sr", null, " running"));
      return r.now ? h("div", null, el, h("p.step-now", null, r.now)) : el;
    }
    if (r.k === "think") {
      const el = h("button.step.think", { "aria-expanded": "false", onclick: () => {
        const on = el.getAttribute("aria-expanded") !== "true";
        el.setAttribute("aria-expanded", String(on));
      } }, icon("lightbulb"), h("span.label", null, "Thought"), h("span.meta", null, r.text || (r.tokens ? `~${r.tokens} tokens` : "")));
      return el;
    }
    if (r.k === "text") return html(h("div.md.narration"), r.html);
    if (r.k === "compact") return flat("minimize", r.label, r.meta);
    if (r.k === "fallback") return flat("replace", r.label, r.meta);
    return notice(r);
  }

  /** A step's sheet, refreshed while the step runs. */
  detail(r) {
    const body = h("div.detail", null, ...skeleton(3));
    live(body, r.label, async () => {
      const s = await app.call("phone.step", { workspace_id: this.ws, code: this.code, tool_id: r.id });
      body.replaceChildren(...detail(s, (c) => this.detail(c)));
      return s.pending;
    });
  }

  /** A background process's output, as its terminal tab on the desktop, until it exits. */
  output(p) {
    const body = h("div.detail", null, ...skeleton(3));
    live(body, p.title, async () => {
      const t = await app.call("phone.terminal", { workspace_id: this.ws, id: p.id });
      const box = body.parentElement;
      const stick = !box || box.scrollHeight - box.scrollTop - box.clientHeight < NEAR_BOTTOM;
      body.replaceChildren(
        h("p.loc", null, t.exited ? `Exited${t.code == null ? "" : ` (${t.code})`}` : "Running"),
        t.text.trim() ? pre(t.text, "Copy output") : h("p.note", null, "No output yet."));
      if (stick && box) box.scrollTop = box.scrollHeight;
      if (t.exited) this.drop(p);
      return !t.exited;
    });
  }

  /** A process that exited, or was stopped, leaves the status line. */
  drop(p) {
    this.background = this.background.filter((b) => b.id !== p.id);
    this.drawTail();
  }

  /** Ticks the turn's clock and the wakeup's countdown. */
  tick() {
    clearInterval(this.clock);
    if (this.running || this.wakeup) this.clock = setInterval(() => this.drawClock(), 1000);
  }

  drawClock() {
    const el = this.tail.querySelector(".clock");
    if (el) el.textContent = this.elapsed();
    if (this.wakeup && this.wakeup.at <= Date.now()) {
      this.wakeup = null;
      this.tick();
      this.drawTail();
    }
    const wake = this.tail.querySelector(".wake");
    if (wake) wake.textContent = this.wakeText();
  }

  elapsed() {
    const ts = this.since ?? this.rows.findLast((r) => r.k === "user")?.ts;
    return hms(ts ? (Date.now() - ts) / 1000 : 0);
  }

  wakeText() {
    const left = `Checking back in ${hms((this.wakeup.at - Date.now()) / 1000)}`;
    return this.wakeup.reason ? `${left} · ${this.wakeup.reason}` : left;
  }

  /** What the chat waits for. */
  status() {
    if (this.info?.error) return null;
    if (this.info?.settingUp) return working("Setting up the worktree…");
    if (app.runsNothing(this.listed)) return null;
    if (this.running) return working(h("span.clock", null, this.elapsed()));
    const kids = app.home?.workspaces.filter((w) => w.parent === this.ws && w.reports === this.code).length;
    const procs = this.background.length > 0 && ["Running in background: ", ...this.background.flatMap((p, n) =>
      [n ? ", " : "", h("button.proc", { onclick: () => this.output(p) }, p.title)])];
    const waits = [procs, kids && `Waiting for ${plural(kids, "subagent")}…`, this.wakeup && h("span.wake", null, this.wakeText())].filter(Boolean);
    if (waits.length) return working(h("span", null, ...waits.flatMap((w, n) => [n ? " · " : "", w].flat())));
    const state = this.info?.state;
    return this.info?.ran && ["queued", "planning", "coding", "reviewing", "verifying"].includes(state) ? working(`Workflow ${state}`) : null;
  }

  drawTail() {
    const els = [
      ...this.notes.map((n) => h("p.note", null, n)),
      ...this.sending.map((s) => s.routes && !s.error ? working(`Running ${s.text.split(/\s/)[0]}…`) : h("div.user.sending", null, s.text,
        s.images?.length > 0 && h("div.pics", null, ...s.images.map((p) => openable(`data:${p.mime};base64,${p.data}`, p.name).el)),
        h("span.faint", null, s.error || (this.info?.settingUp ? "Sends when the worktree is ready" : "Sending…")))),
    ];
    if (this.live && !this.live.done) els.push(this.live.el);
    if (this.info?.error) els.push(h("p.banner", null, icon("triangle-alert"), h("span", null, this.info.error)));
    const status = this.loaded && this.status();
    if (status) els.push(status);
    const stick = this.stick;
    this.tail.replaceChildren(...els);
    this.drawQueue();
    if (stick) this.toBottom();
  }

  drawQueue() {
    const list = (queued.get(this.key) || []).filter((m) => !m.going);
    this.queue.replaceChildren(...list.map((entry) => h("div.queued", null,
      h("span.caps", null, app.online() ? "Queued" : "Waiting to send"),
      h("span.line", null, [entry.text, entry.images?.length && plural(entry.images.length, "image")].filter(Boolean).join(" · ")),
      h("button.act", { "aria-label": "Remove from queue", onclick: () => {
        const { text, images } = entry;
        dequeue(this.key, entry);
        draft(this.key, [text, this.text.value].filter(Boolean).join("\n\n"));
        reattach(this.key, images);
        this.text.value = drafts.get(this.key) || "";
        this.grow();
        this.drawQueue();
        this.drawAttached();
        this.drawButtons();
      } }, icon("x")))));
  }

  /** A sent message that arrived in the transcript is not also "sending". */
  settle() {
    this.sending = this.sending.filter((s) => {
      // A long first turn leaves it above the loaded page.
      const landed = this.start > s.after
        || this.rows.some((r) => r.k === "user" && r.i >= s.after && r.text.trim() === s.text.trim());
      if (landed) first.delete(this.key);
      return !landed;
    });
  }

  drawCards() {
    const mine = forWorkspace(this.ws).filter((w) => !w.code || w.code === this.code || !this.info?.tabs.some((t) => t.code === w.code));
    const json = JSON.stringify(mine.map((w) => w.id));
    if (json === this.docked) return;
    this.docked = json;
    this.cards.replaceChildren(...mine.slice(0, 1).map(docked),
      ...(mine.length > 1 ? [h("p.more-waits", null, `+${mine.length - 1} waiting`)] : []));
    if (this.loaded) this.drawTail();
  }

  tabLabel(t) {
    return t.code === "MA" ? "Workflow" : t.title || "New chat";
  }

  tabIcon(t) {
    return t.running ? h("span.dot", { "aria-hidden": "true" }) : modeIcon(t.code === "MA" ? "loop" : t.mode);
  }

  openTab(code) {
    if (code === this.code) return this.toBottom(true);
    if (this.app) return this.retab(code);
    nav.replace(nav.path("ws", this.ws, code));
  }

  /** Ask Recur's screen stays in the tab bar: another of its chats opens in it. */
  retab(code) {
    Object.assign(this, {
      code, info: null, rows: [], start: 0, total: 0, since: null, loaded: false, pick: null, notes: [], live: null, unread: 0,
      blocks: new Map(), openGroups: new Map(), sending: [], docked: undefined,
    });
    this.list.replaceChildren(...skeleton(4, "div.skel.prose"));
    this.setRunning(false);
    this.drawAttached();
    this.reload();
  }

  /** Its tab tapped again: the latest. */
  rest() {
    return this.scroller.scrollHeight;
  }

  async newChat() {
    try {
      const tab = this.app ? await app.call("briefing.new_app_chat")
        : await app.call("workspaces.create_workspace_chat", { workspace_id: this.ws });
      if (!tab.code) throw new Error("This workspace cannot take another chat now.");
      if (this.app) return this.retab(tab.code);
      nav.replace(nav.path("ws", this.ws, tab.code));
    } catch (e) {
      toast(e.message, true);
    }
  }

  /** Closes a chat; the one that slides into its place takes over when it was this one. */
  async closeChat(code) {
    const at = this.info.tabs.findIndex((t) => t.code === code);
    try {
      const tabs = this.app ? await app.call("briefing.close_app_chat", { code })
        : await app.call("workspaces.close_workspace_chat", { workspace_id: this.ws, code });
      const next = tabs[Math.min(at, tabs.length - 1)]?.code;
      if (code === this.code && next) return this.app ? this.retab(next) : nav.replace(nav.path("ws", this.ws, next));
      this.loadInfo();
    } catch (e) {
      toast(e.message, true);
    }
  }

  chats() {
    if (!this.info) return;
    const { tabs } = this.info;
    const body = h("div.menu.chats", null, tabs.map((t) => h("div.chat", null,
      h("button", {
        "aria-current": t.code === this.code ? "true" : undefined,
        onclick: () => box.close().then(() => this.openTab(t.code)),
      }, this.tabIcon(t), h("span", null, this.tabLabel(t)),
      t.unseen && h("i.new", { role: "img", "aria-label": "unseen" }),
      t.code === this.code && icon("check")),
      tabs.length > 1 && !this.closed && h("button.close", {
        "aria-label": `Close ${this.tabLabel(t)}`, onclick: () => box.close().then(() => this.closeChat(t.code)),
      }, icon("x")))));
    const foot = !this.app && !this.closed && h("div.menu", null,
      h("button", { onclick: () => box.close().then(() => this.newChat()) }, icon("plus"), h("span", null, "New chat")));
    const box = nav.sheet({ title: "Chats", body, foot });
  }

  async sheet() {
    if (!this.info || this.opening) return;
    // Asked when the sheet opens, so the transcript never waits on git.
    this.opening = true;
    const offered = this.closed ? [] : await app.call("phone.git_actions", { workspace_id: this.ws }).catch(() => []);
    this.opening = false;
    const w = app.workspace(this.ws) || this.info;
    if (!w || this.gone) return;
    const { info } = this;
    const project = app.project(info.project);
    const where = app.sandbox(this.ws)?.name || app.machine(this.listed?.place)?.name;
    const git = offered.map(({ action, label }) => {
      const run = () => this.git(action, label);
      return [GIT[action], label, CONFIRM_GIT.includes(action) ? () => menu(`${label}?`, [[GIT[action], label, run]]) : run];
    });
    const box = actions({ ...w, ...info, pr: info.pr || w.pr }, h("div.about", null,
      h("dl.facts", null,
        project && [h("dt", null, "Project"), h("dd", null, pic(project), h("span", null, project.name))],
        info.branch && [h("dt", null, "Branch"), h("dd", null, h("span.branch.plain", null, visible(info.branch)))],
        !info.main && info.base && [h("dt", null, "Target"),
          h("dd", null, this.closed ? h("span.branch.plain", null, visible(info.base)) : this.target(info))],
        where && [h("dt", null, "Runs on"), h("dd", null, placeIcon(this.listed || w), h("span", null, where))]),
      info.ran && h("p.faint", null, `Workflow ${info.state}`)),
    h("div.about", null,
      info.plan && [h("h3", null, "Plan"), info.plan.summary && h("p.plan-sum", null, info.plan.summary), planSteps(info.plan.steps)],
      info.findings?.length > 0 && [h("h3", null, plural(info.findings.length, "finding")), findings(info.findings)],
      info.artifacts?.length > 0 && [h("h3", null, "Artifacts"), h("div.menu", null, info.artifacts.map((a) =>
        h("button", { onclick: () => box.close().then(() => this.artifact(a)) }, icon("file"), h("span", null, a.title || a.id))))]), git);
  }

  /** The branch it merges into: diffs and its PR compare against it. */
  target(info) {
    let groups = [["", [[info.base, visible(info.base)]]]];
    let at = info.base;
    const el = pick({
      label: "Target branch", value: info.base, groups, className: ".target-pick",
      face: (_, name) => h("span.branch.plain", null, name),
      onchange: async (b) => {
        el.disabled = true;
        try {
          await app.call("workspaces.set_workspace_base_branch", { workspace_id: this.ws, base_branch: b });
          at = b;
          toast(`Target branch is now ${visible(b)}`);
        } catch (e) {
          el.fill(groups, at);
          toast(e.message, true);
        } finally {
          el.disabled = false;
        }
        if (!this.gone) this.loadInfo();
      },
    });
    app.call("projects.list_branches", { project_id: info.project }).then((list) => {
      const named = new Map();
      for (const b of list) if (b.name !== info.branch) named.set(b.group, [...(named.get(b.group) || []), [b.name, visible(b.name)]]);
      groups = [...named].map(([label, names]) => [label || "Branches", names]);
      if (!list.some((b) => b.name === info.base)) groups.unshift(["", [[info.base, visible(info.base)]]]);
      el.fill(groups, el.value);
    }, () => {});
    return el;
  }

  async artifact(a) {
    const title = a.title || a.id;
    const loading = h("div.empty", { role: "status" }, h("span.spinner"), "Loading artifact…");
    let open = true;
    const { body } = nav.sheet({ title, body: loading, full: true, onclose: () => { open = false; } });
    try {
      const reply = app.call("phone.artifact", { workspace_id: this.ws, id: a.id });
      if (a.kind === "html") {
        const frame = h("iframe.artifact", {
          title, sandbox: "allow-scripts", src: new URL("artifact.html", import.meta.url), hidden: true,
        });
        const ready = new Promise((done) => frame.addEventListener("load", done, { once: true }));
        body.append(frame);
        const [got] = await Promise.all([reply, ready]);
        if (!open) return;
        frame.hidden = false;
        frame.contentWindow.postMessage(got.text, "*");
        loading.remove();
        return;
      }
      const got = await reply;
      if (!open) return;
      body.replaceChildren(got.image ? h("img.whole", { src: got.image, alt: title })
        : got.html != null ? html(h("div.md"), got.html) : pre(got.text, "Copy"));
    } catch (e) {
      if (open) body.replaceChildren(h("p.empty", { role: "alert" }, e.message));
    }
  }

  async git(action, label) {
    if (AGENT_GIT.includes(action)) return this.deliver({ text: `/${action}` });
    toast(`${label}…`);
    try {
      const out = await app.call("phone.git", { workspace_id: this.ws, action });
      toast(out.note, out.failed);
      if (out.then) this.deliver({ text: out.then });
    } catch (e) {
      toast(e.message, true);
    }
    if (!this.gone) this.loadInfo();
  }

  // ---- composer ----

  /** Up to 40% of what the keyboard leaves. */
  grow() {
    this.text.style.height = "auto";
    const most = (globalThis.visualViewport?.height || innerHeight) * 0.4;
    this.text.style.height = `${Math.min(this.text.scrollHeight, most)}px`;
    this.paint();
  }

  /** Draws the message's commands as the desktop's composer chips them. */
  paint() {
    const text = this.text.value;
    if (text.includes("/") && !this.known && app.online()) this.loadCommands().then(() => this.known && this.paint());
    const marks = chips(text, this.known);
    this.write.classList.toggle("inked", marks.length > 0);
    if (!marks.length) return this.ink.replaceChildren();
    const out = [];
    let at = 0;
    for (const [start, end, kind] of marks) {
      out.push(text.slice(at, start), h(`mark.k-${kind}`, null, text.slice(start, end)));
      at = end;
    }
    this.ink.replaceChildren(...out, text.slice(at), "\n");
    this.ink.scrollTop = this.text.scrollTop;
  }

  /** The `/` menu's commands, asked for once. */
  loadCommands() {
    if (this.app) return Promise.resolve(null);
    this.commands ??= app.call("phone.commands", { workspace_id: this.ws })
      .then((list) => (this.known = list))
      .catch(() => (this.commands = null));
    return this.commands;
  }

  get walks() {
    const tab = this.info?.tabs.find((t) => t.code === this.code);
    return this.code === "MA" || Boolean(tab?.walks);
  }

  /** A message may go into the running turn. */
  get steers() {
    return this.running && !this.walks && !this.app;
  }

  get steersFirst() {
    return this.steers && !app.home?.queue;
  }

  drawComposer() {
    const moving = app.online() && app.move(this.ws);
    const box = app.sandbox(this.ws);
    // A running one needs no word.
    const line = box && !(box.state === "running" || (box.state !== "starting" && box.runs)) ? box.line : "";
    const said = moving ? app.moveLine(moving) : app.online() ? line || this.closed : "";
    this.away.hidden = !said;
    this.away.replaceChildren(...(said ? [
      icon(moving ? (moving.over ? "triangle-alert" : "arrow-right-left") : box ? sandboxIcon(box) : "server-off"), h("span", null, said),
      h("span.acts", null,
        ...(box && !moving ? sandboxActs(box).map(([, label, action]) =>
          h("button", { onclick: (e) => act(e.currentTarget, () => sandbox({ id: this.ws }, action)) }, label)) : []),
        moving && (moving.cancel || moving.over) && h("button", { onclick: () => move.cancel({ id: this.ws }) }, moving.over ? "Dismiss" : "Cancel")),
    ] : []));
    this.drawPicks();
    this.drawButtons();
  }

  /** The last turn's context fill, as the desktop's composer ring shows it. */
  drawMeter() {
    const c = this.context;
    this.meter.hidden = !c;
    if (!c) return;
    const pct = Math.round(Math.min(1, c.used / c.limit) * 100);
    this.meter.setAttribute("aria-label", `Context ${pct}% used`);
    this.meter.replaceChildren(ring(pct));
  }

  contextSheet() {
    const c = this.context;
    if (!c) return;
    const pct = Math.round(Math.min(1, c.used / c.limit) * 100);
    const row = (label, value) => h("div.setting", null, h("span", null, label), h("span.value.mono", null, value));
    nav.sheet({ title: "Context", body: h("div.settings", null, h("div.card", null,
      row("Used", `${pct}%`), row("Free space", `${100 - pct}%`), row("Tokens", c.tokens),
      c.compacted && row("Last compact", "this session"))) });
  }

  async drawPicks() {
    if (!this.pick) return;
    const mine = { ...this.pick, ...picks.get(this.key) };
    const set = (change) => {
      picks.set(this.key, { ...picks.get(this.key), ...change });
      this.drawPicks();
    };
    const machine = this.listed?.place || "";
    const state = { ...mine, machine, fixed: this.walks, autopilot: !this.app, app: this.app, set };
    const load = !app.models.has(machine) && app.online() && !this.asking && app.loadModels(machine);
    this.choices ||= choices();
    this.choices.fill(state);
    if (!this.choices.isConnected) this.picks.replaceChildren(this.choices);
    if (load) {
      this.asking = true;
      await load.catch(() => {});
      this.asking = false;
      if (!this.gone) app.models.has(machine) ? this.drawPicks() : this.choices.fill(state);
    }
  }

  get images() {
    return attached.get(this.key) || [];
  }

  setImages(list) {
    if (list.length) attached.set(this.key, list);
    else attached.delete(this.key);
    this.drawAttached();
    this.drawButtons();
  }

  async pickImages() {
    this.setImages(await addImages(this.file, () => this.images));
  }

  drawAttached() {
    this.strip.replaceChildren(...thumbs(this.images, (p) => this.setImages(this.images.filter((x) => x !== p))));
  }

  drawButtons() {
    const has = Boolean(this.text.value.trim()) || this.images.length > 0;
    const online = app.online() && !this.closed;
    const queues = !app.online() && !this.closed;
    this.text.placeholder = app.online() && this.closed ? (app.sandbox(this.ws)?.closed ? app.sandbox(this.ws).closed : app.away(this.listed) ? `${app.away(this.listed).name} is offline` : "Read-only") : !online ? `${app.name()} is offline`
      : this.steersFirst ? "Steer the agent…"
        : this.running ? "Add a follow-up…"
          : this.code === "MA" ? "Ask where things stand, or steer the workflow…"
            : this.app ? "Ask about your work, or start some…" : "Message the agent…";
    const label = queues || (this.running && !this.steersFirst) ? "Queue" : !this.running ? "Send" : "Steer";
    this.attach.disabled = Boolean(this.closed);
    // Rebuilt buttons flash as they repaint, so typing keeps the ones already there.
    const drawn = [label, has, online, queues, Boolean(this.running), Boolean(this.steers)].join();
    if (drawn === this.drawn) return;
    this.drawn = drawn;
    const send = h("button.go", {
      "aria-label": label, title: online ? label : queues ? "Sends when the host is back" : OFFLINE, disabled: !has || !(online || queues),
      onclick: () => this.send(),
    }, icon("send"));
    if (this.steers && has && online) longPress(send, () => this.send(true));
    const stop = this.running && h("button.stop", {
      "aria-label": "Stop", title: online ? "Stop" : OFFLINE, disabled: !online,
      onclick: (e) => this.stop(e.currentTarget),
    }, icon("octagon-x"));
    this.buttons.replaceChildren(...[stop, send].filter(Boolean));
  }

  /** The `/` menu: prompt actions while the message is only `/name`, skills after any space, and
   *  what an action's complete script suggests for the args after it. */
  async suggest() {
    const value = this.text.value;
    const at = this.text.selectionStart;
    const m = /(?:^|\s)\/([a-z0-9-]*)$/.exec(value.slice(0, at));
    const typed = !m && /^\/([a-z][a-z0-9-]*)\s+([\s\S]*)$/.exec(value);
    if (!(m || typed) || !app.online()) return this.slash.replaceChildren();
    const list = await this.loadCommands();
    if (!list || this.text.value !== value) return;
    if (typed) return this.complete(list, typed[1], typed[2]);
    const start = at - m[1].length - 1;
    const lead = start === 0 && !value.slice(at).trim();
    const q = m[1];
    // As the desktop's menu: what each command is, by its icon and tag.
    const rows = [
      ...(lead ? list.prompts.map((p) => [p.slash, p.description || p.name, p.workflow ? "workflow" : "prompt", p.slots]) : []),
      ...list.skills.map((k) => [k.name, k.description || (k.scope === "user" ? "user" : "workspace"), "skill"]),
    ].filter(([name]) => name.includes(q)).sort((a, b) => b[0].startsWith(q) - a[0].startsWith(q)).slice(0, 6);
    // As on the desktop, an action that takes no args runs as it is picked.
    this.slash.replaceChildren(...rows.map(([name, about, kind, slots = []]) => h("button", {
      type: "button", onclick: () => (kind !== "skill" && !slots.length ? this.run(`/${name}`) : this.command(start, at, name)),
    }, kindIcon(kind),
    h("span", null, h("b", null, `/${name}`), ...slots.map((s) => h("i.slot", null, s)), about && h("small", null, about)),
    KIND[kind][1] && h("em.tag", null, KIND[kind][1]))));
  }

  /** Once typing pauses, as on the desktop. */
  async complete(list, slash, args) {
    if (!list.prompts.some((p) => p.slash === slash && p.complete)) return this.slash.replaceChildren();
    const value = this.text.value;
    await new Promise((r) => setTimeout(r, COMPLETE_DELAY));
    if (this.text.value !== value) return;
    const res = await app.call("phone.complete", { workspace_id: this.ws, slash, args }).catch(() => null);
    if (this.text.value !== value) return;
    const about = (hit) => [hit.badge, hit.detail].filter(Boolean).join(" · ");
    this.slash.replaceChildren(...(res?.hits || []).map((hit) => hit.inert
      ? h("p", null, hit.label)
      : h("button", { type: "button", onclick: () => this.run(value.slice(0, value.length - args.length) + hit.insert) },
        h("span", null, h("b", null, hit.label), about(hit) && h("small", null, about(hit))))),
    res?.message && h("p", null, res.message));
  }

  /** Sends `text` as the message, as picking an action whose args are filled does on the desktop. */
  run(text) {
    this.text.value = text;
    this.send();
  }

  /** Puts `text` in place of `[start, end)`; a command is followed by its args' suggestions. */
  command(start, end, text, slash = true) {
    const value = this.text.value;
    const head = `${value.slice(0, start)}${slash ? `/${text} ` : text}`;
    this.text.value = head + value.slice(end).replace(/^ /, "");
    this.text.focus();
    this.text.setSelectionRange(head.length, head.length);
    this.slash.replaceChildren();
    draft(this.key, this.text.value);
    this.grow();
    this.drawButtons();
    if (slash) this.suggest();
  }

  take() {
    const message = { text: this.text.value.trim(), images: this.images };
    this.text.value = "";
    this.slash.replaceChildren();
    draft(this.key, "");
    attached.delete(this.key);
    this.drawAttached();
    this.grow();
    this.drawButtons();
    return message;
  }

  send(other) {
    const ask = app.inbox?.questions.find((q) => q.workspaceId === this.ws && q.agentCode === this.code);
    const steer = other ? !this.steersFirst : this.steersFirst;
    if ((!this.text.value.trim() && !this.images.length) || this.closed) return;
    if (attachedSize(this.images) > MAX_ATTACHED) {
      toast("Images are over 10 MB in all. Remove some to send.", true);
      return;
    }
    const message = this.take();
    if (ask && app.online()) {
      // As on the desktop, a message to a chat that asked is the answer.
      app.call("questions.answer_question", { id: ask.id, choice: "", free_text: message.text, attachments: message.images })
        .catch((e) => this.restore(message, e))
        .finally(() => app.refresh());
      return;
    }
    if (!app.online() || (this.running && !steer)) {
      enqueue(this.key, message);
      this.drawQueue();
      return;
    }
    this.deliver(message);
  }

  /** `message` is `{text, images}`, or a queued message. */
  async deliver(message) {
    const { text, images } = message;
    // As on the desktop, an action that runs in another chat shows there, not here.
    const entry = { text, images, after: this.total, routes: Boolean(action(text, this.known)?.routes) };
    const key = this.key;
    const all = picks.get(key);
    // A workflow's chat takes only Simplify from the phone.
    const chosen = this.walks && all ? { simplify: all.simplify } : all;
    // The host keeps it as the chat's own from here on.
    picks.delete(key);
    if (chosen) this.pick = { ...this.pick, ...chosen };
    this.sending.push(entry);
    this.notes = [];
    this.drawTail();
    this.toBottom();
    try {
      // `effort` for hosts from before `flags`.
      const out = await post(key, message, { workspace_id: this.ws, code: this.code, text, images, ...chosen, effort: chosen?.flags?.effort });
      this.sending = this.sending.filter((s) => s !== entry);
      // A prompt action goes to the chat the host picked for it, which answers once its turn begins.
      const note = out?.code ? out.note : out;
      if (out?.code && out.code !== this.code) {
        if (note) toast(note, true);
        if (chosen) picks.set(key, { ...chosen, ...picks.get(key) });
        if (shownChat(key)) nav.replace(nav.path("ws", this.ws, out.code));
        return;
      }
      if (note) this.notes = [note];
      this.drawTail();
      this.tailSoon();
    } catch (e) {
      this.sending = this.sending.filter((s) => s !== entry);
      if (chosen && e.code !== "outcomeUnknown") picks.set(key, { ...chosen, ...picks.get(key) });
      if (waits(key, message)) this.drawTail();
      else this.failed(message, e, entry);
    }
  }

  failed(message, e, entry = { ...message, after: this.total }) {
    if (e.code === "outcomeUnknown") {
      entry.error = e.message;
      this.sending.push(entry);
      this.drawTail();
    } else {
      this.drawTail();
      this.restore(message, e);
    }
  }

  restore({ text, images }, e) {
    this.text.value = [text, this.text.value].filter(Boolean).join("\n\n");
    draft(this.key, this.text.value);
    reattach(this.key, images);
    this.drawAttached();
    this.grow();
    this.drawButtons();
    toast(e.message, true);
  }

  stop(button) {
    if (unqueue(this.key)) {
      this.text.value = drafts.get(this.key) || "";
      this.grow();
      this.drawQueue();
      this.drawAttached();
    }
    return act(button, () => this.app ? app.call("briefing.cancel_app_message", { code: this.code })
      : app.call("workspaces.cancel_workspace_message", { workspace_id: this.ws, code: this.code }));
  }
}

// ---- the transcript's structure, as crates/panes/chat/src/blocks.rs groups it ----

const STEPS = ["tool", "think", "compact", "fallback"];

/** A row of the turn that is followed by a tool, thought or fallback. */
function later(rows, at) {
  for (let n = at + 1; n < rows.length; n++) {
    if (["user", "turn", "agent", "fact", "fanout"].includes(rows[n].k)) return false;
    if (["tool", "think", "fallback"].includes(rows[n].k)) return true;
  }
  return false;
}

/** The desktop's blocks (`group_blocks`): narration and subagent notices fold into the steps. */
function group(rows) {
  const out = [];
  rows.forEach((r, n) => {
    // A host from before specialist rows sends a bare heading, its turn as the rows after it.
    if (r.k === "agent" && r.rows) {
      if (out.at(-1)?.agents) out.at(-1).rows.push(r);
      else out.push({ agents: true, rows: [r] });
      return;
    }
    const run = out.at(-1)?.steps ? out.at(-1) : null;
    const step = STEPS.includes(r.k) || (r.k === "note" && r.label === "Subagent" && later(rows, n)) ||
      (run && r.k === "text" && later(rows, n));
    if (!step) out.push({ rows: [r] });
    else if (run) run.rows.push(r);
    else out.push({ steps: true, rows: [r] });
  });
  return out;
}

/** `3 tool calls · 1 thought · 2 files · compaction`. */
function summary(head, rows) {
  const count = (k) => head.filter((r) => r.k === k).length;
  const [tools, thoughts, compacts, fallbacks] = ["tool", "think", "compact", "fallback"].map(count);
  const files = new Set(rows.map((r) => r.file).filter(Boolean)).size;
  return [
    tools && plural(tools, "tool call"), thoughts && plural(thoughts, "thought"), files && plural(files, "file"),
    compacts && (compacts === 1 ? "compaction" : `${compacts} compactions`),
    fallbacks && (fallbacks === 1 ? "model fallback" : `${fallbacks} model fallbacks`),
  ].filter(Boolean).join(" · ") || "steps";
}

const flat = (name, label, meta) => h("div.step", null, icon(name), h("span.label", null, label), meta && h("span.meta", null, meta));

/** The desktop's notice row: what sent it, and what it said. */
const notice = (r) => h("div.step.notice", null, icon("activity"), h("span.label", null, r.label || "Notice"), h("span.meta", null, r.text));

/** A child workspace's state, as the desktop's fan-out row words it (`cards/fanout.rs`). */
function childState(c) {
  const fin = (c.state || "").toLowerCase();
  if (fin.startsWith("conflict")) return { key: "conflict", label: c.state };
  if (fin.startsWith("failed") || fin.startsWith("stopped")) return { key: "failed", label: c.state };
  if (fin === "closed") return { key: "done", label: "closed" };
  const w = app.workspace(c.id);
  if (fin === "merged" || w?.state === "merged") return { key: "merged", label: "merged" };
  // simplify: an archived child is not in the phone's list, so it reads as its card last said.
  if (!w) return { key: "queued", label: c.state || "starting" };
  if (app.running(w) && w.state !== "escalated") return { key: "running", label: "working", live: true };
  if (!c.steps?.length && !["failed", "stopped", "escalated"].includes(w.state)) {
    return { key: "done", label: c.state === "settled" ? "finished" : "idle" };
  }
  const known = { escalated: ["needs", "needs you"], reviewing: ["reviewing", "reviewing"], coding: ["running", "working"],
    planning: ["running", "working"], queued: ["queued", "queued"], failed: ["failed", "failed"], stopped: ["failed", "stopped"],
    paused: ["done", "paused"] }[w.state];
  return known ? { key: known[0], label: known[1] } : { key: "running", label: w.state };
}

const CHILD_ICON = { merged: "git-merge", needs: "circle-alert", failed: "octagon-x", conflict: "octagon-x" };

/** One wave of child workspaces; a row opens its child. */
function fanout(r) {
  const w = r.wave;
  if (!w) return html(h("div.note.left"), r.html);
  const states = w.children.map(childState);
  const n = w.children.length;
  const merged = states.filter((s) => s.key === "merged").length;
  return h("div.card.fanout", null,
    h("div.fanout-head", null, icon("git-fork"), h("b", null, w.title || `Wave ${w.wave}`),
      w.after?.length > 0 && h("span", null, `after ${w.after.join(", ")}`),
      h("span", null, plural(n, "child workspace")), h("span.grow"),
      h("span", null, merged === n ? `${n} merged` : `${merged} of ${n} merged`)),
    w.children.map((c, at) => {
      const s = states[at];
      const steps = c.steps || [];
      return h(app.workspace(c.id) ? "a.fanout-row" : "div.fanout-row", { href: app.workspace(c.id) && nav.path("ws", c.id), "data-state": s.key },
        h("span.what", null, h("span.title", null, c.title), !steps.length && c.note && h("span.meta", null, c.note)),
        c.mode && h(`em.tag.mode-${c.mode}`, null, modeLabel(c.mode)),
        ...steps.map((x) => h("em.tag.faint", null, x)),
        h("span.state", null, s.live ? h("span.dot") : CHILD_ICON[s.key] && icon(CHILD_ICON[s.key]), s.label));
    }));
}

export function findings(list) {
  return h("div.card.findings", null, list.map((f) => {
    const title = findingTitle(f.text);
    const el = h("button.finding", { onclick: () => nav.sheet({
      title: "Finding",
      body: h("div.detail", null, h("p.finding-title", null, severity(f.severity), title),
        f.file && h("p.loc", null, dir(f.file), place(f)), f.text.trim() !== title && h("p.prose", null, f.text)),
    }) }, severity(f.severity), h("span.what", null, h("span.title", null, title), f.file && h("span.loc", null, place(f))));
    return el;
  }));
}

/** A sheet whose body `draw` fills, again every LIVE_POLL while it says the thing still runs. */
function live(body, title, draw) {
  let open = true;
  nav.sheet({ title, body, onclose: () => { open = false; } });
  (async () => {
    try {
      while (open && await draw()) await new Promise((done) => setTimeout(done, LIVE_POLL));
    } catch (e) {
      if (open) body.replaceChildren(h("p.note", null, e.message));
    }
  })();
}

/** Whole seconds, as the turn's clock counts. */
const hms = (sec) => {
  const s = Math.max(0, Math.round(sec));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  return m < 60 ? `${m}m ${String(s % 60).padStart(2, "0")}s` : `${Math.floor(m / 60)}h ${m % 60}m`;
};

/** A step's sheet: never its raw input when there is a better form. */
function detail(s, openChild) {
  const out = [];
  if (s.file) out.push(h("p.loc", null, dir(s.file), h("b", null, base(s.file))));
  if (s.command) out.push(pre(s.command, "Copy command"));
  else if (s.icon === "search" && s.meta) out.push(h("p.loc", null, s.meta));
  if (s.lines) {
    const box = h("div.diff.wrap.boxed");
    box.append(diffLines(s.lines));
    out.push(box);
  }
  if (s.prompt) out.push(html(h("div.md"), s.prompt));
  if (s.html) out.push(html(h("div.md"), s.html));
  if (s.todos?.length) out.push(planSteps(s.todos));
  for (const [k, v] of s.args || []) out.push(h("div.arg", null, h("h3", null, k), h("pre.input", null, v)));
  if (s.children?.length) out.push(h("div.steps", null, s.children.map((c) => h("button.step", { "data-state": c.err ? "err" : undefined, onclick: () => openChild(c) },
    icon(c.icon), h("span.label", null, c.label), c.meta && h("span.meta", null, c.meta)))));
  if (s.result?.trim()) {
    out.push(h("h3", null, s.err ? "Error" : "Output"), pre(s.result, "Copy output", s.err));
  }
  if (s.cut) out.push(h("p.note", null, "Shortened. The whole step is in Recur on the desktop."));
  if (!out.length) out.push(h("p.note", null, s.pending ? "Still running." : "No output."));
  return out;
}

const pre = (text, label, bad) => h("div.code", null, h(bad ? "pre.bad" : "pre", null, text), copyButton(label, () => text));

/** On unless turned off here or in the host's settings. */
function simplifyPick(simplify, machine, set) {
  const on = simplify ?? app.models.get(machine)?.simplify ?? true;
  return h("button.pick.simplify", {
    "aria-label": "Simplify", "aria-pressed": String(on), title: on ? "Simplify is on" : "Simplify is off",
    onclick: () => set({ simplify: !on }),
  }, h("span.face", null, icon("feather"), h("span", null, on ? "On" : "Off")));
}

/** The mode, model and flag chips of a composer, with what each shows; in Autopilot, its workflow and policy. */
function parts({ mode, model, flags, effort, workflow, policy, machine = "", fixed, autopilot, app: ask, set }) {
  if (fixed) return { mode: "loop", rows: [["Mode", h("span.pick.fixed", null, h("span.face", null, modeIcon("loop"), modeLabel("loop")))]] };
  const offered = autopilot ? [...MODES, "loop"] : MODES;
  const now = offered.includes(mode) ? mode : "agent";
  const modes = pick({
    label: "Mode", value: now, className: ".mode",
    groups: [["", offered.map((m) => [m, modeLabel(m)])]],
    face: (m, text) => [modeIcon(m), text],
    onchange: (m) => set({ mode: m }),
  });
  const offers = app.models.get(machine);
  if (!offers) return { mode: now, loading: app.asking.has(machine), rows: ask ? [] : [["Mode", modes]] };
  if (now === "loop") {
    // As the desktop dock: the conductor's model is the host's setting.
    const named = (label, list, at, key) => {
      const options = list.map((x) => [x.id, x.name || x.id]);
      if (at && !list.some((x) => x.id === at)) options.unshift([at, at]);
      // A new workflow starts on its own policy.
      return pick({ label, value: at, groups: [["", options]], className: ".model", onchange: (v) => set(key === "workflow" ? { workflow: v, policy: list.find((x) => x.id === v)?.policy || "" } : { [key]: v }) });
    };
    const flow = workflow || offers.autopilot?.workflow || "";
    return { mode: now, name: (offers.workflows || []).find((x) => x.id === flow)?.name || flow, rows: [["Mode", modes],
      ["Workflow", named("Workflow", offers.workflows || [], flow, "workflow")],
      ["Policy", named("Policy", offers.policies || [], policy || (offers.workflows || []).find((x) => x.id === flow)?.policy || offers.autopilot?.policy || "", "policy")]] };
  }
  const all = offers.groups.flatMap((g) => g.models);
  const at = model || offers.defaults?.[now]?.model || "";
  const groups = offers.groups.map((g) => [g.label, g.models.map((m) => [m.ref, m.label]), PROVIDER[g.provider] || "generic"]);
  const known = all.find((m) => m.ref === at);
  if (!known) groups.unshift(["Current", [[at, at ? at.slice(at.indexOf("/") + 1) : "Default model"]], PROVIDER[at.split("/")[0]] || "generic"]);
  // As the host: a flag is what was chosen where the model offers it, else the model's default.
  const shown = (m, from) => Object.fromEntries((m?.flags || []).map((d) => {
    const offered = (v) => d.options.find((o) => o.value === v);
    return [d.id, (offered(from?.[d.id]) || d.options.find((o) => o.default) || d.options[0])?.value];
  }));
  // A host from before `flags` sends only `effort`.
  const own = (x) => x?.flags ?? (x?.effort && { effort: x.effort });
  const picked = shown(known, model ? own({ flags, effort }) : { ...own(offers.defaults?.[now]), ...own({ flags, effort }) });
  const models = pick({
    label: "Model", value: at, groups, className: ".model", tiered: true,
    face: (ref, text) => [icon(PROVIDER[ref.split("/")[0]] || "generic"), h("span", null, text)],
    onchange: (m) => set({ model: m, flags: shown(all.find((x) => x.ref === m), picked) }),
  });
  const said = { name: known?.label || groups[0][1][0][1] };
  // Ask Recur is always Ask.
  const rows = ask ? [["Model", models]] : [["Mode", modes], ["Model", models]];
  const tokens = [];
  for (const d of known?.flags || []) {
    if (!d.options.length) continue;
    const value = picked[d.id];
    // As the desktop's chip: an on/off flag (two options, one `false`) shows its name when on, others their value.
    const toggle = d.options.length === 2 && d.options.some((o) => o.value === "false");
    tokens.push(toggle ? value !== "false" && d.label : d.options.find((o) => o.value === value)?.label);
    rows.push([d.label, pick({
      label: d.label, value, className: d.id === "effort" ? ".effort" : ".flag",
      groups: [["", d.options.map((o) => [o.value, o.label])]],
      onchange: (v) => set({ model: at, flags: { ...picked, [d.id]: v } }),
    })]);
  }
  said.effort = tokens.filter(Boolean).join(" · ");
  return { mode: now, ...said, rows };
}

/**
 * A composer's mode, model, flags and Simplify behind one chip, like mobile chat apps: the chip
 * shows them (Simplify only when on), its sheet changes them. `fill(state)` redraws both, so an open sheet stays open.
 */
export function choices() {
  const face = h("span.face");
  const body = h("div.card");
  const el = h("button.pick.choices", {
    "aria-haspopup": "dialog",
    onclick: () => nav.sheet({ title: el.app ? "Select model" : "Select mode and model", body: h("div.settings", null, body) }),
  }, face, icon("chevron-down"));
  el.fill = (state) => {
    const { mode, name, effort, loading, rows } = parts(state);
    const simplify = simplifyPick(state.simplify, state.machine || "", state.set);
    const on = !state.app && simplify.getAttribute("aria-pressed") === "true";
    el.app = state.app;
    if (!state.app) rows.push(["Simplify", simplify]);
    body.replaceChildren(...rows.map(([label, control]) => h("div.setting", null, h("span", null, label), control)));
    face.replaceChildren(...[!state.app && modeIcon(mode), state.fixed && h("span", null, modeLabel(mode)), on && h("span.simplify", { title: "Simplify is on" }, icon("feather")),
      name && h("span", null, name), effort && h("span.effort", null, effort),
      loading && h("span.wait", { "aria-hidden": "true" }, h("b"), h("b"))].filter(Boolean));
    el.setAttribute("aria-label", [!state.app && modeLabel(mode), on && "Simplify on", name, effort, loading && "loading models"].filter(Boolean).join(", "));
  };
  return el;
}
/** The action leading `text` that the engine runs: text after one that takes no args is a message. */
function action(text, list) {
  const lead = /^\/([a-z][a-z0-9-]*)(?=\s|$)/.exec(text);
  const p = lead && list?.prompts.find((x) => x.slash === lead[1]);
  return p && (p.slots.length || !text.slice(lead[0].length).trim()) ? p : null;
}

/** A status line under the transcript. */
const working = (...text) => h("p.working", { role: "status" }, h("span.dots", { "aria-hidden": "true" }, h("i"), h("i"), h("i")), ...text);

/** `[start, end, kind]` of each command in `text`, as the engine reads them: an action leading
 *  it, and skills between spaces anywhere. */
export function chips(text, list) {
  if (!list) return [];
  const out = [];
  const p = action(text, list);
  if (p) out.push([0, p.slash.length + 1, p.workflow ? "workflow" : "prompt"]);
  const skills = new Set(list.skills.map((k) => k.name));
  for (const m of text.matchAll(/(^|\s)\/([a-z][a-z0-9-]*)(?=\s|$)/g)) {
    const start = m.index + m[1].length;
    if (skills.has(m[2]) && !(out.length && start === 0)) out.push([start, start + m[2].length + 1, "skill"]);
  }
  return out;
}
const KIND = { workflow: ["refresh-cw", "Workflow"], prompt: ["prompt", "Prompt"], skill: ["slash", ""] };
const kindIcon = (kind) => {
  const el = icon(KIND[kind][0]);
  el.classList.add(`k-${kind}`);
  return el;
};
const PROVIDER = { "claude-code": "claude", codex: "codex", chatgpt: "codex", cursor: "cursor" };
