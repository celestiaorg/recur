// Changed files and their diffs: a workspace's, a turn's or a pull request's. Read only.

import { app } from "./app.js";
import { path, replace } from "./nav.js";
import { base, counts, dir, empty, h, icon, plural, skeleton, toast, visible } from "./ui.js";

const WRAP = "recur.wrap";
/** Lists already loaded, by source, for the next and the previous file. */
const lists = new Map();

const SOURCES = {
  w: ([ws]) => ({ workspace_id: ws }),
  t: ([ws, code, id]) => ({ workspace_id: ws, code, message_id: id }),
  p: ([pr]) => ({ pr_id: pr }),
};
const SIZE = { w: 1, t: 3, p: 1 };
const LETTER = { a: "A", d: "D", m: "M", r: "R", u: "U" };

const keyOf = (kind, ids) => [kind, ...ids].join("\n");

async function load(kind, ids) {
  const list = await app.call("phone.changes", SOURCES[kind](ids));
  if (lists.size > 8) lists.delete(lists.keys().next().value);
  lists.set(keyOf(kind, ids), list);
  return list;
}

export function open(frame, params, name) {
  if (name === "diff") return file(frame, params);
  return name === "turn" ? changed(frame, "t", params) : changed(frame, "w", params);
}

/** The rows of a list of changed files. */
const icondb = import("./icondb.js").then((m) => m.default[1][0], () => []);
const iconOf = new Map();

const isLight = () => getComputedStyle(document.documentElement).colorScheme === "light";

/** The desktop's file-type icon: the first of file-icons/atom's patterns that matches the name. */
function fileIcon(path) {
  const el = h("i.fico", { "aria-hidden": "true" });
  icondb.then((icons) => {
    const name = base(path);
    const light = isLight();
    const key = `${light}:${name}`;
    if (!iconOf.has(key)) {
      const hit = icons.find(([, , re]) => re instanceof RegExp && re.test(name));
      iconOf.set(key, /^\.env(\.|$)/i.test(name) ? ["dotenv-icon", light ? "medium-yellow" : "dark-yellow"]
        : hit ? [hit[0], hit[1]?.[light ? 0 : 1]] : ["text-icon", "medium-blue"]);
    }
    el.classList.add(...iconOf.get(key).filter(Boolean));
  });
  return el;
}

export function fileRows(kind, ids, list) {
  return h("div.rows.files", null, list.files.map((f) => {
    const status = LETTER[f.status] ? f.status : "m";
    return h("a.file", { href: path("diff", kind, ...ids, f.path) }, fileIcon(f.path),
      h("span.what", null, h("span.name", null, visible(base(f.path))),
        h("span.dir", null, h("bdi", null, visible(f.status === "r" && f.old ? `${f.old} →` : dir(f.path))))),
      counts(f.diff),
      h("span.git", { "data-s": status, "aria-label": STATUS[status] }, LETTER[status],
        f.uncommitted && h("i", { role: "img", "aria-label": "uncommitted" })));
  }));
}
const STATUS = { a: "added", d: "deleted", m: "modified", r: "renamed", u: "untracked" };

function changed(frame, kind, ids) {
  const key = keyOf(kind, ids);
  let list = lists.get(key);
  let error = "";
  const draw = () => {
    frame.title(h("h1", null, kind === "t" ? "Changes this turn" : "Changes"), h("span.grow"), list && counts(list.diff));
    if (!list) {
      frame.body.replaceChildren(...(error ? [empty("triangle-alert", "Could not load the changes", error)] : skeleton(5)));
      return;
    }
    frame.body.replaceChildren(
      ...(list.files.length
        ? [h("p.vs", null, h("span.caps", null, plural(list.total, "file")), list.base && ` vs ${list.base}`), fileRows(kind, ids, list)]
        : [empty("file-diff", "No changes", kind === "t" ? "This turn changed no files." : list.base && `Nothing differs from ${list.base}.`)]),
      ...(list.truncated ? [h("p.note", null, "More files changed than are listed here.")] : []));
  };
  const reload = async () => {
    if (!app.online()) return;
    try {
      list = await load(kind, ids);
      error = "";
    } catch (e) {
      error = e.message;
    }
    draw();
  };
  draw();
  reload();
  return { online: reload, show: () => kind === "w" && reload() };
}

// ---- one file ----

const ROW = { add: "add", del: "del", hunk: "hunk" };

/** `@@ -1,2 +3,4 @@ ctx` as the desktop labels a hunk. */
function hunkLabel(s) {
  const m = /^@@\s+-(\d+)(?:,(\d+))?\s+\+(\d+)(?:,(\d+))?\s+@@\s*(.*)$/.exec(s);
  if (!m) return s;
  const [start, count] = m[4] === "0" ? [+m[1], +(m[2] ?? 1)] : [+m[3], +(m[4] ?? 1)];
  const range = count <= 1 ? `Line ${start}` : `Lines ${start}–${start + count - 1}`;
  return m[5] ? `${range} · ${m[5]}` : range;
}

/** A line's code in the host's theme colors (`l.h`: UTF-16 length, color index, font style runs). */
function colored(l, colors) {
  const s = l.s.replace(/\r$/, "");
  if (!l.h || !colors) return [visible(s) || " "];
  const out = [];
  let at = 0;
  for (const [n, c, f] of l.h) {
    if (at >= s.length) break;
    const span = h("span", null, visible(s.slice(at, at + n)));
    at += n;
    if (/^#[0-9a-f]{3,8}$/i.test(colors[c] || "")) span.style.color = colors[c];
    if (f & 1) span.style.fontStyle = "italic";
    if (f & 2) span.style.fontWeight = "600";
    if (f & 4) span.style.textDecoration = "underline";
    out.push(span);
  }
  if (at < s.length) out.push(visible(s.slice(at)));
  return out;
}

/** Diff lines as elements: text nodes only, with what hides or reorders code spelled out. */
export function diffLines(lines, colors) {
  const out = document.createDocumentFragment();
  for (const l of lines) {
    const kind = ROW[l.t] || "ctx";
    if (kind === "hunk") {
      out.append(h("div.dl.hunk", null, visible(hunkLabel(l.s))));
      continue;
    }
    out.append(h(`div.dl.${kind}`, null,
      h("span.no", { "aria-hidden": "true" }, (kind === "del" ? l.o : l.n) || ""),
      kind !== "ctx" && h("span.sr", null, kind === "add" ? "added " : "removed "),
      h("span.cd", null, colored(l, colors), l.cut && h("em", null, " … line cut"))));
  }
  return out;
}

function file(frame, [kind, ...rest]) {
  if (!SOURCES[kind]) {
    frame.title(h("h1", null, "Changes"));
    return {};
  }
  const ids = rest.slice(0, SIZE[kind]);
  const name = rest.slice(SIZE[kind]).join("/");
  const source = SOURCES[kind](ids);
  let total = null;
  let from = 0;
  let busy = false;
  let gone = false;
  let wrap = localStorage.getItem(WRAP) !== "off";
  const code = h("div.diff");
  const end = h("i.end");
  const toggle = h("button.ib", { "aria-label": "Wrap lines", onclick: () => {
    wrap = !wrap;
    localStorage.setItem(WRAP, wrap ? "on" : "off");
    set();
  } }, icon("align-left"));
  const set = () => {
    code.classList.toggle("wrap", wrap);
    toggle.setAttribute("aria-pressed", String(wrap));
  };
  const draw = () => {
    const list = lists.get(keyOf(kind, ids));
    const at = list ? list.files.findIndex((f) => f.path === name) : -1;
    const f = list?.files[at];
    frame.title(h("div.heading", null, h("h1", null, visible(base(name))), dir(name) && h("p", null, h("bdi", null, visible(dir(name))))), f && counts(f.diff), toggle);
    const step = (to, label, glyph) => {
      const next = list?.files[to];
      return h("button", { "aria-label": label, disabled: !next, onclick: () => replace(path("diff", kind, ...ids, next.path), to > at ? 1 : 0) }, icon(glyph));
    };
    frame.foot.replaceChildren(...(list?.files.length > 1 && at >= 0
      ? [h("div.pager", null, step(at - 1, "Previous file", "chevron-left"), h("span", null, `${at + 1} of ${list.files.length}`), step(at + 1, "Next file", "chevron-right"))]
      : []));
  };
  // Colors are the theme's of the scheme the page asked in: another scheme reads the file again.
  let light = isLight();
  let asked = 0;
  const restyle = () => {
    if (gone || isLight() === light) return;
    light = isLight();
    asked += 1;
    [total, from] = [null, 0];
    code.replaceChildren();
    more();
  };
  const scheme = matchMedia("(prefers-color-scheme: dark)");
  scheme.addEventListener("change", restyle);
  const more = async () => {
    if (busy || gone || !app.online() || (total !== null && from >= total)) return;
    busy = true;
    const mine = asked;
    try {
      const page = await app.call("phone.diff", { ...source, path: name, from, scheme: light ? "light" : "dark" });
      if (gone || mine !== asked) return;
      if (total === null) frame.body.replaceChildren(code, end);
      total = page.total;
      from += page.lines.length;
      code.append(diffLines(page.lines, page.colors));
      if (!total) {
        frame.body.replaceChildren(empty("file", page.binary ? "Binary file" : "No lines changed", page.binary ? "Its contents do not show as text." : ""));
      } else if (from >= total && page.cut) {
        code.append(h("p.note", null, "The rest of this file is too large to show here. Read it in Recur on the desktop."));
      }
      if (from < total) requestAnimationFrame(() => near() && more());
    } catch (e) {
      if (total === null) frame.body.replaceChildren(empty("triangle-alert", "Could not load this file", e.message));
      else toast(e.message, true);
    } finally {
      busy = false;
      if (mine !== asked || (from < (total ?? 0) && near())) more();
    }
  };
  const near = () => end.isConnected && end.getBoundingClientRect().top < innerHeight * 2;
  frame.body.append(...skeleton(12, "div.skel.code"));
  frame.body.addEventListener("scroll", () => near() && more(), { passive: true });
  set();
  draw();
  if (!lists.has(keyOf(kind, ids)) && app.online()) load(kind, ids).then(draw, () => {});
  more();
  return {
    online: () => {
      draw();
      if (total === null) more();
    },
    show: restyle,
    leave: () => {
      gone = true;
      scheme.removeEventListener("change", restyle);
    },
  };
}
