// Pairing, the connection, notifications and the theme.

import { app, parseLink } from "./app.js";
import { pair } from "./net.js";
import { act, h, level, pick, toast } from "./ui.js";

const ua = navigator.userAgent;
const iOS = /iPhone|iPad|iPod/.test(ua) || (/Macintosh/.test(ua) && navigator.maxTouchPoints > 1);
const installed = matchMedia("(display-mode: standalone)").matches || navigator.standalone === true;

function deviceName() {
  if (/iPhone/.test(ua)) return "iPhone";
  if (iOS) return "iPad";
  return /Android/.test(ua) ? "Android phone" : "Browser";
}

const INSTALL = ["Tap Share in Safari, then Add to Home Screen.", "Open Recur from the home screen."];
const how = (list) => h("ol.how", null, list.map((s) => h("li", null, s)));

// ---- pairing ----

/** `ABCD-EFGH`, however it was typed or pasted. */
function formatted(s) {
  const code = s.toUpperCase().replace(/[^A-Z0-9]/g, "").slice(0, 8);
  return code.length > 4 ? `${code.slice(0, 4)}-${code.slice(4)}` : code;
}

const SITE = "site" in document.documentElement.dataset;

/** The link that pairs, for an installed app on iOS, which has its own storage. */
function linkFor(code, peer) {
  const token = peer.relay && peer.token ? `&token=${encodeURIComponent(peer.token)}` : "";
  const relay = peer.relay ? `&relay=${encodeURIComponent(peer.relay)}${token}` : "";
  return `${location.origin}${location.pathname}#pair=${code}&host=${peer.node}${relay}`;
}

/** The other hosts the website's page is paired with. */
function otherHosts() {
  const list = app.others();
  return list.length > 0 && h("div.card.pad", null,
    h("p", null, h("b", null, "Or open a host this device is paired with")),
    list.map((o) => h("div.setting", null, h("span", null, o.name || "A host"),
      h("button", { onclick: () => app.switchTo(o) }, "Open"))));
}

export function pairing(frame, link, host) {
  const refused = host?.state === "refused";
  let { peer } = link;
  const error = h("p.bad", { role: "alert" });
  const field = h("input", {
    id: "code", value: formatted(link.code), autocomplete: "one-time-code", autocapitalize: "characters", autocorrect: "off",
    spellcheck: "false", placeholder: "ABCD-EFGH", oninput: () => {
      const pasted = parseLink(field.value);
      if (pasted) {
        field.value = pasted.code;
        peer = pasted.peer || peer;
      }
      const atEnd = field.selectionEnd === field.value.length;
      const next = formatted(field.value);
      if (next !== field.value) {
        field.value = next;
        if (atEnd) field.setSelectionRange(next.length, next.length);
      }
      go.disabled = next.length < 9;
    },
  });
  const name = h("input", { id: "name", value: deviceName(), maxlength: "64", autocomplete: "off" });
  const go = h("button.primary", { onclick: submit, disabled: field.value.length < 9 }, "Pair this device");
  async function submit() {
    error.textContent = "";
    go.disabled = true;
    try {
      const paired = await pair(field.value.trim(), name.value.trim() || deviceName(), peer);
      app.host?.close();
      app.host = null;
      app.paired(paired.token, peer);
    } catch (e) {
      error.replaceChildren(...e.message.split("`").map((part, i) => (i % 2 ? h("code", null, part) : part)));
      go.disabled = false;
    }
  }
  const scanner = h("div.scanner");
  const scan = SITE && navigator.mediaDevices?.getUserMedia && h("button.scan", { onclick: () => scanLink(scanner, error, (found) => {
    field.value = formatted(found.code);
    peer = found.peer;
    submit();
  }) }, "Scan QR code");
  // A home screen app on iOS has its own storage, so pairing here would not pair it.
  const installFirst = iOS && !installed;
  const copy = peer && h("button.text", { onclick: () => navigator.clipboard.writeText(linkFor(link.code, peer))
    .then(() => toast("Copied. Paste it in the installed app."), () => toast("Could not copy. Scan the code again there.")) }, "Copy");
  frame.body.replaceChildren(h("form.pairing", { onsubmit: (e) => {
    e.preventDefault();
    if (!go.disabled) submit();
  } },
  h("div.mark", { "aria-hidden": "true" }),
  h("h1", null, refused ? "Pair again" : "Pair with this host"),
  refused
    ? h("p.muted", null, host.message)
    : SITE
      ? h("p.muted", null, "On the host, run ", h("code", null, "recur host pair --kind phone"), " and scan its QR code here, or paste its link.")
      : h("p.muted", null, "On the host, run ", h("code", null, "recur host pair --kind phone"), " and enter its code."),
  installFirst && h("div.card.pad", null,
    h("p", null, h("b", null, "For notifications, install Recur first")),
    peer && SITE
      ? [how([...INSTALL, "Tap Scan QR code there and scan the host's QR code."]), h("p.muted", null, "Or copy this link and paste it there: ", copy)]
      : peer
        ? how([h("span", null, "Copy this link: ", copy), ...INSTALL, "Paste the link there."])
        : how([...INSTALL, link.code ? `Enter the code ${link.code} there.` : "Enter the code there."]),
    h("p.muted", null, "Pairing here, in Safari, does not pair the installed app.")),
  scan, scanner,
  h("label", { for: "code" }, "Code"), field,
  h("label", { for: "name" }, "Name for this device"), name,
  error, go,
  refused && /do not match/.test(host.message) && h("button.text", { onclick: () => location.reload() }, "Reload"),
  otherHosts()));
  if (link.code && !refused && !installFirst) submit();
  return {};
}

let scanning = false;

/** Reads frames from the camera into `into` until one holds a pairing link, or Cancel. */
async function scanLink(into, error, found) {
  if (scanning) return;
  scanning = true;
  error.textContent = "";
  let stream;
  try {
    stream = await navigator.mediaDevices.getUserMedia({ video: { facingMode: "environment" } });
  } catch {
    error.textContent = "Recur cannot use the camera. Allow it, or paste the link into the code field.";
    scanning = false;
    return;
  }
  let live = true;
  const stop = () => {
    live = false;
    for (const t of stream.getTracks()) t.stop();
    into.replaceChildren();
  };
  try {
    const { readQr } = await import("./link.js");
    const video = h("video", { playsinline: true, muted: true, "aria-label": "Camera" });
    video.muted = true;
    video.srcObject = stream;
    into.replaceChildren(video, h("button.text", { onclick: stop }, "Cancel"));
    video.play().catch(() => {});
    const canvas = document.createElement("canvas");
    const ctx = canvas.getContext("2d", { willReadFrequently: true });
    while (live) {
      await new Promise((r) => setTimeout(r, 150));
      if (!into.isConnected) stop();
      const { videoWidth: vw, videoHeight: vh } = video;
      if (!live || !vw) continue;
      const s = Math.min(1, 800 / Math.max(vw, vh));
      const w = (canvas.width = Math.round(vw * s));
      const hh = (canvas.height = Math.round(vh * s));
      ctx.drawImage(video, 0, 0, w, hh);
      const link = parseLink((await readQr(w, hh, ctx.getImageData(0, 0, w, hh).data)) || "");
      if (live && link?.peer) {
        stop();
        found(link);
      }
    }
  } catch {
    error.textContent = "Recur could not read the QR code. Paste the link into the code field.";
  } finally {
    stop();
    scanning = false;
  }
}

// ---- push ----

function keyBytes(b64url) {
  const b64 = b64url.replace(/-/g, "+").replace(/_/g, "/");
  return Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
}

const supported = () => "serviceWorker" in navigator && "PushManager" in globalThis && "Notification" in globalThis;

async function subscription() {
  const reg = await navigator.serviceWorker.ready;
  return reg.pushManager.getSubscription();
}

async function register(sub) {
  const { endpoint, keys } = sub.toJSON();
  await app.call("phone.push_subscribe", { subscription: { endpoint, p256dh: keys.p256dh, auth: keys.auth } });
}

async function subscribe() {
  const key = keyBytes(await app.call("phone.push_key"));
  const reg = await navigator.serviceWorker.ready;
  const old = await reg.pushManager.getSubscription();
  const same = old?.options.applicationServerKey
    && String(new Uint8Array(old.options.applicationServerKey)) === String(key);
  if (old && !same) await old.unsubscribe();
  await register(same ? old : await reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: key }));
}

/** Browsers replace subscriptions, and the host drops dead ones: keep the host's copy current. */
export async function resubscribe() {
  if (!supported() || Notification.permission !== "granted") return;
  if (await subscription().catch(() => null)) await subscribe().catch(() => {});
}

async function notifications(box) {
  const say = (state, ...parts) => box.replaceChildren(setting("Notifications", state), ...parts);
  const note = (...parts) => h("p.note", null, ...parts);
  if (!isSecureContext) {
    return say("Off", note("They need HTTPS, and this page came over plain HTTP. On the host, run"),
      h("pre.cmd", null, "tailscale serve --bg 7391"),
      note("then open the https address it prints and pair there. Everything else works here."));
  }
  if (iOS && !installed) {
    return say("Off", note("On iPhone and iPad, notifications work only in the installed app."),
      how([...INSTALL, "Pair it with a new code from the host.", "Turn on notifications here."]));
  }
  if (!supported()) return say("Off", note("This browser has no Web Push."));
  if (Notification.permission === "denied") {
    return say("Blocked", note("Allow notifications for this page in the browser's site settings, then reload."));
  }
  const on = Notification.permission === "granted" && (await subscription().catch(() => null));
  if (on) {
    const off = h("button", { onclick: () => act(off, async () => {
      await app.call("phone.push_unsubscribe");
      await on.unsubscribe();
      await notifications(box);
    }) }, "Turn off");
    return say(off, note("On when an agent needs you, or a chat finishes while nobody looks at it."));
  }
  const turnOn = h("button.primary", { onclick: () => act(turnOn, async () => {
    if ((await Notification.requestPermission()) === "granted") await subscribe();
    await notifications(box);
  }) }, "Turn on");
  say(turnOn, note("Hear when an agent needs you or a chat finishes. A notification says that, and nothing about your code or prompts."));
}

// ---- the screen ----

// Names and keys of crates/ui/src/theme.rs; a test there compares them.
const THEMES = [
  ["default", "Charcoal"], ["paper", "Paper"], ["slate", "Slate"], ["coolglow", "Cool Glow"],
  ["catppuccin-mocha", "Catppuccin Mocha"], ["catppuccin-latte", "Catppuccin Latte"],
  ["nord", "Nord"], ["gruvbox", "Gruvbox"],
];

const setting = (label, value, mono) => h("div.setting", null, h("span", null, label), typeof value === "string"
  ? h(mono ? "span.value.mono" : "span.value", null, value) : value);
const section = (title, ...rows) => h("section.settings", null, h("h2.caps", null, title), h("div.card", null, rows));

// ---- usage ----

function resetIn(at) {
  const sec = Math.max(0, Math.round((at - Date.now()) / 1000));
  if (sec < 60) return "resets now";
  if (sec < 3600) return `resets in ${Math.floor(sec / 60)}m`;
  return sec < 86400 ? `resets in ${Math.floor(sec / 3600)}h` : `resets in ${Math.floor(sec / 86400)}d`;
}

function bar(pct) {
  const fill = h("i");
  fill.style.width = `${Math.min(100, pct)}%`;
  return h("span.fill", { "data-level": level(pct) || undefined }, fill);
}

/** The host's plan quotas, as the desktop's sidebar meter shows them. */
async function usage(box) {
  if (!app.online()) return;
  const got = await app.call("phone.usage").catch(() => null);
  const list = got?.providers || [];
  box.hidden = !got;
  if (!got) return;
  const win = (w) => {
    const extra = w.id === "extra" && w.detail;
    const pct = Math.round((w.usedPct || 0) * 10) / 10;
    return h("div.quota", null,
      h("div.quota-head", null, h("span", null, w.label), h("span.value.mono", null, extra ? w.detail : `${pct.toFixed(1)}%`)),
      !extra && bar(pct),
      !extra && w.detail && h("p.faint", null, w.detail),
      w.resetsAt > 0 && h("p.faint", null, resetIn(w.resetsAt)));
  };
  box.replaceChildren(h("h2.caps", null, got.stale ? "Usage, last known" : "Usage"), h("div.card", null,
    list.length ? list.map((p) => h("div.provider", null,
      h("div.quota-head", null, h("b", null, p.name), (p.email || p.plan) && h("span.faint.mono", null, p.email || p.plan)),
      p.error ? [h("p.bad", null, p.error), p.hint && h("p.faint", null, p.hint)] : p.windows.map(win)))
      : h("p.note", null, "No plan quotas yet. Sign in to Claude Code, Codex or ChatGPT on the host.")));
}

export function open(frame) {
  frame.title(h("h1", null, "Settings"));
  const about = h("div.card");
  const machines = h("section.settings", { hidden: true });
  const push = h("div.card");
  const quotas = h("section.settings", { hidden: true });
  const draw = () => {
    const w = app.host?.welcome;
    const state = { online: "Connected", offline: "Offline", connecting: "Connecting" }[app.host?.state] || "Offline";
    about.replaceChildren(
      setting("State", h("span.value", null, h("i.led", { "data-state": app.host?.state }), state)),
      setting("Host", w?.name || app.name()),
      SITE ? setting("Reached through", "a relay, end to end encrypted") : setting("Address", location.host, true),
      setting("Recur", w?.app || "unknown", true));
    const list = app.machines();
    machines.hidden = !list.length;
    machines.replaceChildren(h("h2.caps", null, "Machines"), h("div.card", null, list.map((m) =>
      setting(m.name, h("span.value", null, h("i.led", { "data-state": m.online ? "online" : "offline" }), m.online ? "Connected" : "Offline")))));
  };
  const theme = pick({
    label: "Theme", value: localStorage.getItem("recur.theme") || "", groups: [["", [["", "System"], ...THEMES]]],
    onchange: (key) => {
      if (key) localStorage.setItem("recur.theme", key);
      else localStorage.removeItem("recur.theme");
      globalThis.applyTheme(key);
    },
  });
  const forget = h("button.danger", { onclick: () => forget.replaceWith(sure) }, "Forget this host");
  const sure = h("div.actions", null,
    h("button", { onclick: () => sure.replaceWith(forget) }, "Cancel"),
    h("button.danger", { onclick: async () => {
      if (app.online()) await app.call("phone.push_unsubscribe").catch(() => {});
      app.unpair();
      toast("This device forgot the host.");
    } }, "Forget"));
  const others = app.others();
  frame.body.replaceChildren(
    h("section.settings", null, h("h2.caps", null, "Connection"), about),
    machines,
    quotas,
    ...(others.length ? [h("section.settings", null, h("h2.caps", null, "Other hosts"), h("div.card", null,
      others.map((o) => setting(o.name || "A host", h("button", { onclick: () => app.switchTo(o) }, "Open"))),
      h("p.note", null, "To pair another, run ", h("code", null, "recur host pair --kind phone"), " on it and scan the code.")))] : []),
    h("section.settings", null, h("h2.caps", null, "This device"), push, h("div.card", null, setting("Theme", theme))),
    section("Kept on this device",
      h("p.note", null, "The pairing token, your drafts and queued messages, and the names, branches and counts of projects, workspaces and pull requests, so lists show at once. Nothing from chats or commands. Forgetting removes all of it."),
      h("p.note", null, "To cut off a lost phone, run ", h("code", null, "recur host revoke"), " on the host."),
      h("div.setting", null, forget)));
  draw();
  notifications(push);
  usage(quotas);
  return { state: draw, online: () => (draw(), usage(quotas)), lists: draw };
}
