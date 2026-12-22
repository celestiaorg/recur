// DOM helpers. Every string from the host goes through text nodes; only HTML the host sanitized
// goes through `html`.

import { sheet } from "./nav.js";

const policy = globalThis.trustedTypes?.createPolicy("recur", {
  createHTML: (s) => s,
  createScriptURL: (s) => {
    if (s !== "sw.js") throw new TypeError("not a script of this page");
    return s;
  },
});

/** The one script the page loads by name. */
export const SERVICE_WORKER = policy ? policy.createScriptURL("sw.js") : "sw.js";

const V = document.documentElement.dataset.version;
const SVG = "http://www.w3.org/2000/svg";

export const reduced = () => matchMedia("(prefers-reduced-motion: reduce)").matches;

/** An element holding HTML the host rendered and sanitized. */
export function html(el, sanitized) {
  el.innerHTML = policy ? policy.createHTML(String(sanitized)) : String(sanitized);
  for (const table of el.querySelectorAll("table")) {
    const box = document.createElement("div");
    box.className = "wide";
    table.replaceWith(box);
    box.append(table);
  }
  for (const pre of el.querySelectorAll("pre")) {
    const box = h("div.code", null, copyButton("Copy code", () => pre.textContent));
    pre.replaceWith(box);
    box.prepend(pre);
  }
  for (const a of el.querySelectorAll("a[href]")) {
    if (LOCAL.test(a.href)) {
      a.addEventListener("click", (e) => {
        e.preventDefault();
        toast("That is on the computer the agent runs on, and a phone cannot open it. Open it from the app.", true);
      });
    }
  }
  return el;
}

/** An address of the computer it is opened on, which for text of a host is not this phone. */
const LOCAL = /^https?:\/\/(([^/:]+\.)?localhost\.?|127(\.\d+){3}|0\.0\.0\.0|\[::1?\])([:/]|$)/i;

/** `h("button.primary", { onclick }, "Text", child)`. */
export function h(spec, props, ...children) {
  const [tag, ...classes] = spec.split(".");
  const el = document.createElement(tag || "div");
  if (classes.length) el.className = classes.join(" ");
  if (tag === "button") el.type = "button";
  for (const [k, v] of Object.entries(props || {})) {
    if (v === undefined || v === null || v === false) continue;
    if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
    else if (k === "value") el.value = v;
    else if (k === "tint") el.style.setProperty("--c", v);
    else el.setAttribute(k, v === true ? "" : v);
  }
  el.append(...children.flat().filter((c) => c !== null && c !== undefined && c !== false && c !== ""));
  return el;
}

/** One of the desktop's icons. */
export function icon(name) {
  const svg = document.createElementNS(SVG, "svg");
  svg.setAttribute("aria-hidden", "true");
  svg.classList.add("icon");
  const use = document.createElementNS(SVG, "use");
  use.setAttribute("href", `a/${V}/icons.svg#${name}`);
  svg.append(use);
  return svg;
}

/** Amber from 70% used, coral from 90%, as the desktop's meters. */
export const level = (pct) => (pct >= 90 ? "high" : pct >= 70 ? "warm" : "");

/** A 16px fill ring for `pct` percent. */
export function ring(pct) {
  const svg = document.createElementNS(SVG, "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("aria-hidden", "true");
  svg.classList.add("ring");
  if (level(pct)) svg.dataset.level = level(pct);
  for (const fill of [100, pct]) {
    const c = document.createElementNS(SVG, "circle");
    for (const [k, v] of [["cx", 8], ["cy", 8], ["r", 6], ["pathLength", 100], ["stroke-dasharray", `${fill} 100`]]) c.setAttribute(k, v);
    svg.append(c);
  }
  return svg;
}

const compact = (n) => (n < 10_000 ? String(n) : `${Math.round(n / 1000)}k`);

/** +N −M. */
export function counts(diff) {
  if (!diff || (!diff.add && !diff.del)) return null;
  return h("span.counts", { "aria-label": `${diff.add} added, ${diff.del} removed` },
    h("span.add", null, `+${compact(diff.add)}`), " ", h("span.del", null, `−${compact(diff.del)}`));
}

export const badge = (n, label) => (n > 0 ? h("span.badge", { "aria-label": label }, n > 9 ? "9+" : n) : null);

/** A project's picture. */
export function pic(p) {
  const image = /^data:image\/(png|jpeg|gif|webp);base64,[A-Za-z0-9+/=]+$/.test(p.pic || "");
  const color = /^(var\(--[a-z0-9-]+\)|#[0-9a-f]{3,8})$/i.test(p.color || "") ? p.color : undefined;
  return image
    ? h("img.pic", { src: p.pic, alt: "", tint: color })
    : h(dark(color) ? "span.pic.dark" : "span.pic", { tint: color, "aria-hidden": "true" }, p.pic || p.name.slice(0, 1));
}

/** A custom color dark enough for light ink, at the desktop's relative-luminance knee. */
function dark(color) {
  if (!color?.startsWith("#")) return false;
  const d = color.slice(1);
  const [r, g, b] = (d.length < 6 ? [...d.slice(0, 3)].map((c) => c + c) : d.match(/../g)).map((x) => {
    const c = parseInt(x, 16) / 255;
    return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * r + 0.7152 * g + 0.0722 * b <= 0.12;
}

const MODE = {
  ask: ["Ask", "message-question"],
  plan: ["Plan", "notebook"],
  agent: ["Agent", "message-code"],
  review: ["Review", "git-compare"],
  loop: ["Autopilot", "refresh-cw"],
};
export const MODES = ["agent", "ask", "plan", "review"];
export const modeLabel = (mode) => (MODE[mode] || MODE.agent)[0];
export function modeIcon(mode) {
  const key = MODE[mode] ? mode : "agent";
  const el = icon(MODE[key][1]);
  el.classList.add(`mode-${key}`);
  return el;
}

const PR_ICON = {
  open: "git-pull-request",
  draft: "git-pull-request-draft",
  queued: "git-merge-queued",
  merged: "git-merge",
  closed: "git-pull-request-closed",
};
export function prIcon(life) {
  const el = icon(PR_ICON[life] || PR_ICON.open);
  el.classList.add(`pr-${life}`);
  return el;
}

const CHECKS = {
  fail: ["x", "Checks failing"],
  pending: ["loader", "Checks running"],
  pass: ["check", "Checks passed"],
  skip: ["circle-slash", "Skipped"],
};
export function checkIcon(kind) {
  if (!CHECKS[kind]) return null;
  return h(`span.check-${kind}.ck`, { role: "img", "aria-label": CHECKS[kind][1] }, icon(CHECKS[kind][0]));
}

export const severity = (sev) => {
  const key = ["critical", "high", "medium", "info"].includes(sev) ? sev : "low";
  return h(`span.sev-${key}.ck`, { role: "img", "aria-label": key }, icon(`sev-${key}`));
};

/** The first sentence, as the desktop's findings lists title a finding. */
export function findingTitle(text) {
  const t = String(text).replace(/\s+/g, " ").trim();
  const end = t.search(/[.!?](\s|$)/);
  const head = end > 0 && end < 110 ? t.slice(0, end + 1) : t;
  return head.length > 120 ? `${head.slice(0, 117)}…` : head || "Finding";
}

export const base = (path) => path.slice(path.lastIndexOf("/") + 1);
export const dir = (path) => path.slice(0, path.lastIndexOf("/") + 1);

export function place(f) {
  const line = f.line > 0 ? `:${f.line}${f.endLine > f.line ? `–${f.endLine}` : ""}` : "";
  return base(f.file || "") + line;
}

/** Characters that hide or reorder text show as their code point. */
export function visible(s) {
  return String(s).replace(
    /(?![\n\t])[\p{Cc}\p{Cf}\p{Co}\p{Cn}\p{Zl}\p{Zp}\p{Default_Ignorable_Code_Point}]/gu,
    (c) => `[U+${c.codePointAt(0).toString(16).toUpperCase().padStart(4, "0")}]`,
  );
}

export function ago(ms) {
  if (!ms) return "";
  const s = Math.max(0, (Date.now() - ms) / 1000);
  if (s < 60) return "just now";
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  if (s < 86400) return `${Math.floor(s / 3600)}h`;
  const d = Math.floor(s / 86400);
  if (d < 14) return `${d}d`;
  return d < 30 ? `${Math.floor(d / 7)}w` : `${Math.floor(d / 30)}mo`;
}

export function duration(ms) {
  const s = ms / 1000;
  if (s < 10) return `${s.toFixed(1)}s`;
  if (s < 60) return `${Math.round(s)}s`;
  const t = Math.round(s);
  const sec = String(t % 60).padStart(2, "0");
  const m = Math.floor(t / 60);
  return m >= 60 ? `${Math.floor(m / 60)}h ${m % 60}m ${sec}s` : `${m}m ${sec}s`;
}

export const plural = (n, one, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;

export function toast(text, bad) {
  const el = h(bad ? "div.toast.bad" : "div.toast", null, String(text));
  document.getElementById("toasts").replaceChildren(el);
  setTimeout(() => el.remove(), bad ? 6000 : 2500);
}

/** A button that asks once more, with Cancel where the first tap landed. It takes the whole row
 *  meanwhile, so nothing else is under the finger. */
export function confirming(spec, label, again, run) {
  const box = h("div.confirm");
  const close = () => {
    box.classList.remove("open");
    box.replaceChildren(ask);
  };
  const ask = h(spec, { onclick: () => {
    const opened = performance.now();
    const cancel = h("button", { onclick: close }, "Cancel");
    const go = h(spec, { onclick: () => {
      if (performance.now() - opened > 350) run(go);
    } }, again);
    box.classList.add("open");
    box.replaceChildren(go, cancel);
    cancel.focus();
  } }, label);
  box.append(ask);
  return box;
}

/** Why a control is off while the host is out of reach. */
export const OFFLINE = "Offline. Nothing is sent until the host is back.";

/** Runs a call from a button: disabled meanwhile, its error in a toast. */
export async function act(button, run) {
  button.disabled = true;
  try {
    return await run();
  } catch (e) {
    toast(e.message, true);
  } finally {
    button.disabled = false;
  }
}

export async function copy(text, said = "Copied") {
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    // Plain HTTP has no clipboard API.
    const area = h("textarea.sr", { readonly: true, value: text });
    document.body.append(area);
    area.select();
    const done = document.execCommand("copy");
    area.remove();
    if (!done) return toast("This browser does not allow copying here.", true);
  }
  toast(said);
}

export function copyButton(label, text) {
  const button = h("button.act", { "aria-label": label, title: label, onclick: async () => {
    await copy(text());
    button.replaceChildren(icon("check"));
    setTimeout(() => button.replaceChildren(icon("copy")), 1500);
  } }, icon("copy"));
  return button;
}

/** Calls `run` on a long press or a secondary click, and drops the click that ends it. */
export function longPress(el, run) {
  let timer = 0;
  let at = null;
  let fired = false;
  const stop = () => clearTimeout(timer);
  el.addEventListener("pointerdown", (e) => {
    fired = false;
    at = [e.clientX, e.clientY];
    stop();
    timer = setTimeout(() => {
      fired = true;
      run();
    }, 450);
  });
  el.addEventListener("pointermove", (e) => {
    if (at && Math.hypot(e.clientX - at[0], e.clientY - at[1]) > 8) stop();
  });
  for (const name of ["pointerup", "pointercancel", "pointerleave"]) el.addEventListener(name, stop);
  el.addEventListener("contextmenu", (e) => {
    e.preventDefault();
    stop();
    if (!fired) run();
    fired = true;
  });
  el.addEventListener("click", (e) => {
    if (!fired) return;
    fired = false;
    e.preventDefault();
    e.stopImmediatePropagation();
  }, true);
  return el;
}

/**
 * The desktop's picker chip, choosing from a sheet. `groups` is `[label, [[value, text]], icon]`;
 * `off(value)` greys a choice out. `tiered` puts a search on top, and when there are several named
 * groups a column of them beside the list, which shows the picked group's options, like the
 * desktop's model picker.
 */
export function pick({ label, value, groups, face, onchange, off, tiered, className = "" }) {
  let list = [];
  let current = value;
  let query = "";
  let tier = "";
  const text = (v) => list.flatMap(([, options]) => options).find(([x]) => x === v)?.[1] || "";
  const show = (v) => [face ? face(v, text(v)) : text(v)].flat().filter(Boolean)
    .map((c) => (typeof c === "string" ? h("span", null, c) : c));
  const shown = h("span.face");
  const draw = () => {
    shown.replaceChildren(...show(current));
    el.value = current;
    el.setAttribute("aria-label", `${label}: ${text(current)}`);
  };
  let box;
  const choices = h("div");
  const column = h("nav", { "aria-label": `${label} groups` });
  const named = () => list.filter(([name]) => name);
  const rows = () => {
    const tiers = tiered && named().length > 1;
    const q = query.toLowerCase();
    const shownGroups = list
      .filter(([name]) => !tiers || q || !name || name === tier)
      .map(([name, options]) => [name, options.filter(([, t]) => !q || `${name} ${t}`.toLowerCase().includes(q))])
      .filter(([, options]) => options.length);
    if (!shownGroups.length) return [empty("search", "Nothing matches")];
    return shownGroups.flatMap(([name, options]) => [
      name && (!tiers || q) && h("h3.caps.pick-group", null, name),
      h("div.menu", null, options.map(([v]) => h("button", {
        value: v,
        "aria-current": v === current ? "true" : null,
        disabled: off?.(v),
        onclick: async () => {
          await box.close();
          if (v === current) return;
          current = v;
          draw();
          onchange(v);
        },
      }, tiers && name ? h("span", null, text(v)) : show(v), v === current && icon("check")))),
    ].filter(Boolean));
  };
  const redraw = () => {
    choices.replaceChildren(...rows());
    column.hidden = !!query;
    for (const b of column.children) b.setAttribute("aria-current", String(b.value === tier));
  };
  const drawColumn = () => {
    const chosen = list.find(([, options]) => options.some(([v]) => v === current))?.[0];
    column.replaceChildren(...named().map(([name, , glyph]) => h("button", {
      value: name, onclick: () => {
        tier = name;
        redraw();
      },
    }, glyph && icon(glyph), h("span", null, name), name === chosen && h("i", { role: "img", "aria-label": "has the current choice" }))));
  };
  const top = () => {
    if (!tiered) return [choices];
    query = "";
    tier = list.find(([, options]) => options.some(([v]) => v === current))?.[0] || named()[0]?.[0];
    drawColumn();
    const field = h("input", {
      type: "search", "aria-label": `Search ${label.toLowerCase()}s`, placeholder: "Search",
      autocapitalize: "off", autocomplete: "off", spellcheck: "false",
      oninput: () => {
        query = field.value.trim();
        redraw();
      },
    });
    const search = h("div.search", null, icon("search"), field);
    if (named().length < 2) return [search, choices];
    return [search, h("div.tiered", null, column, choices)];
  };
  const open = () => {
    const body = top();
    redraw();
    // Full height, so switching groups does not resize the sheet.
    box = sheet({ title: label, body, full: tiered && named().length > 1 });
  };
  const el = h(`button.pick${className}`, { "aria-haspopup": "dialog", onclick: open }, shown, icon("chevron-down"));
  el.fill = (next, at) => {
    list = next;
    current = at;
    draw();
    if (!box?.panel.isConnected) return;
    if (tiered) drawColumn();
    redraw();
  };
  el.fill(groups, value);
  return el;
}

/** A list of things to do, from the bottom edge. `items` is `[icon, label, run, extra]`. */
export function menu(title, items, head, more) {
  const list = h("div.menu", null, items.filter(Boolean).map(([glyph, label, run, extra]) =>
    h("button", { onclick: async () => {
      await box.close();
      run();
    } }, typeof glyph === "string" ? icon(glyph) : glyph, h("span", null, label), extra)));
  const box = sheet({ title, body: [head, list, more] });
  return box;
}

/** Placeholder rows while a list loads for the first time. */
export const skeleton = (n, spec = "div.skel") =>
  Array.from({ length: n }, () => h(spec, { "aria-hidden": "true" }, h("i"), h("span", null, h("b"), h("b"))));

export const empty = (glyph, title, text, ...more) =>
  h("div.empty", null, glyph && h("span.tile", null, icon(glyph)), h("h2", null, title), text && h("p", null, text), ...more);
