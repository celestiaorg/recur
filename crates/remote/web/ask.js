// What waits for an answer: one thing to a screen, its actions under the thumb.

import { app } from "./app.js";
import { back, go, path, replace, top } from "./nav.js";
import { act, confirming, h, html, icon, toast, visible } from "./ui.js";

// Answers being typed survive a redraw.
const typed = new Map();
const chosen = new Map();
/** What was answered on this phone. */
const answered = new Set();
/** Inputs that were on screen to their end. */
const readToEnd = new Set();

const KINDS = {
  permission: ["shield", "Permission needed"],
  question: ["message-question", "Question for you"],
  escalation: ["triangle-alert", "Escalated"],
  plan: ["list-todo", "Plan ready for approval"],
};

/** Everything that waits, in the Inbox's order. */
export function waiting() {
  if (!app.inbox) return [];
  const { permissions, questions, escalations, plans, briefs } = app.inbox;
  const list = [
    ...permissions.map((x) => ({ kind: "permission", id: x.id, ws: x.workspaceId, code: x.agentCode, x })),
    ...questions.map((x) => ({ kind: "question", id: x.id, ws: x.workspaceId, code: x.agentCode, x })),
    ...escalations.map((x) => ({ kind: "escalation", id: x.id, ws: x.workspaceId, code: x.agentCode, x })),
    ...plans.map((x) => ({ kind: "plan", id: x.workspaceId, ws: x.workspaceId, code: "", x })),
  ];
  const order = (w) => (briefs.findIndex((b) => b.workspaceId === w.ws) + 1) || 1e6;
  return list.sort((a, b) => order(a) - order(b));
}

export const forWorkspace = (ws) => waiting().filter((w) => w.ws === ws);

const same = (a, b) => a.kind === b.kind && a.id === b.id;

export function open(frame, [kind, id]) {
  let drawn = "";
  let had = false;
  const draw = () => {
    const list = waiting();
    const item = list.find((w) => same(w, { kind, id }));
    frame.title(h("h1", null, (KINDS[kind] || KINDS.question)[1]), h("span.grow"),
      item && list.length > 1 && h("span.left", null, `${list.length} left`));
    const json = JSON.stringify(item?.x);
    if (json === drawn) return;
    if (!item && drawn && !answered.has(`${kind}:${id}`) && top() === me) toast("This was answered elsewhere.");
    drawn = json;
    had ||= Boolean(item);
    if (!item) {
      frame.body.replaceChildren(h("p.empty", null, app.inbox?.live ? "Nothing waits here any more." : "Loading…"));
      frame.foot.replaceChildren();
      return;
    }
    const part = kind === "permission" ? permission(item, frame, done)
      : kind === "plan" ? plan(item, done) : question(item, done);
    frame.body.replaceChildren(where(item), ...part.body);
    frame.foot.replaceChildren(...part.foot);
    part.after?.();
    state();
  };
  const state = () => {
    const off = !app.online();
    for (const b of frame.foot.querySelectorAll("button")) b.classList.toggle("offline", off);
  };
  /** Sends an answer, then shows the next thing that waits. One the host no longer wants says so. */
  async function done(button, method, args, said) {
    const next = waiting().filter((w) => !same(w, { kind, id }))[0];
    await act(button, async () => {
      try {
        const reply = await app.call(method, args);
        answered.add(`${kind}:${id}`);
        toast(typeof reply === "string" && reply ? reply : said);
        drop(kind, id);
        app.refresh();
      } catch (e) {
        answered.add(`${kind}:${id}`);
        toast(e.message, true);
        if (app.online()) await app.refresh();
      }
    });
    if (top() !== me || waiting().some((w) => same(w, { kind, id }))) return;
    if (next) replace(path("ask", next.kind, next.id), 1);
    else back();
  }
  // Back to a screen that was answered meanwhile goes on to the one under it.
  const show = () => had && !waiting().some((w) => same(w, { kind, id })) && back();
  const me = { lists: draw, state, online: draw, show };
  draw();
  return me;
}

/** Answered here: no list shows it until the host's next one. */
function drop(kind, id) {
  const key = `${kind}s`;
  app.inbox[key] = app.inbox[key].filter((x) => (kind === "plan" ? x.workspaceId : x.id) !== id);
}

function where(item) {
  const w = app.workspace(item.ws);
  const branch = w?.branch || app.brief(item.ws)?.branch;
  return h("a.where", { href: path("ws", item.ws, ...(item.code ? [item.code] : [])) },
    h("span.name", null, app.brief(item.ws)?.title || app.title(item.ws)),
    branch && h("span.branch", null, visible(branch)), icon("chevron-right"));
}

// ---- permissions ----

/** The exact input: each argument by name, nothing shortened, nothing invisible. */
function input(raw) {
  let args;
  try {
    args = JSON.parse(raw);
  } catch {
    return [h("pre.input", null, visible(raw))];
  }
  if (!args || typeof args !== "object" || Array.isArray(args)) return [h("pre.input", null, visible(raw))];
  return Object.entries(args).map(([k, v]) => h("div.arg", null,
    h("h3", null, visible(k)),
    h(k === "description" ? "p.input.words" : "pre.input", null, visible(typeof v === "string" ? v : JSON.stringify(v, null, 2)))));
}

function permission({ x: p }, frame, done) {
  const key = `${p.id}\n${p.tool}\n${p.input}`;
  const end = h("i.end");
  const more = h("button.more-below", { onclick: () => end.scrollIntoView({ block: "end" }) },
    "More below", icon("chevron-down"));
  const deny = h("button.deny", { onclick: () => done(deny, "permissions.answer_permission", {
    id: p.id, allow: false, reason: "Denied from a phone", remember: false,
  }, "Denied") }, "Deny");
  const allow = confirming("button.primary", "Allow", "Allow once", (b) => done(b, "permissions.answer_permission", {
    id: p.id, allow: true, reason: "", remember: false,
  }, "Allowed once"));
  const gate = (read) => {
    more.hidden = read;
    allow.firstElementChild.disabled = !read;
  };
  const label = p.label && p.label !== p.tool ? p.label : "";
  return {
    body: [
      h("div.ask", null, h("h2.tool", null, icon("shield"), h("span", null, visible(label || p.tool)),
        label && h("small", null, visible(p.tool))), input(p.input)),
      end,
    ],
    foot: [more, h("div.actions", null, deny, allow)],
    after: () => {
      gate(readToEnd.has(key));
      const watch = new IntersectionObserver((seen) => {
        if (!frame.el.isConnected) watch.disconnect();
        if (!seen.some((s) => s.isIntersecting)) return;
        readToEnd.add(key);
        watch.disconnect();
        gate(true);
      }, { root: frame.body });
      watch.observe(end);
    },
  };
}

// ---- questions ----

function question({ kind, ws, code, x: q }, done) {
  const key = q.id;
  const text = h("textarea", {
    rows: "1", "aria-label": "Your answer",
    placeholder: q.options?.length ? "Or type your own answer…" : "Your answer…",
    value: typed.get(key) || "",
    oninput: () => {
      typed.set(key, text.value);
      ready();
    },
  });
  const answer = h("button.primary", { onclick: () => {
    const args = { choice: chosen.get(key) || "", free_text: text.value.trim() };
    if (kind === "question") done(answer, "questions.answer_question", { id: q.id, ...args, attachments: [] }, "Answered");
    else done(answer, "escalation.answer_escalation", { workspace_id: ws, agent_code: code, ...args }, "Answered");
  } }, "Answer");
  const ready = () => {
    answer.disabled = !chosen.get(key) && !text.value.trim();
    text.style.height = "auto";
    text.style.height = `${Math.min(text.scrollHeight + 2, 120)}px`;
  };
  const options = (q.options || []).map((o) => h("label.option", null,
    h("input", { type: "radio", name: key, checked: chosen.get(key) === o.text, onchange: () => {
      chosen.set(key, o.text);
      ready();
    } }),
    h("span", null, h("b", null, o.text), o.tag && o.tag !== "notes" && h("span.chip", null, o.tag), o.desc && h("small", null, o.desc))));
  return {
    body: [h("div.ask", null, html(h("div.md.question"), q.html), q.context && html(h("div.md.context"), q.context))],
    foot: [
      options.length > 0 && h("fieldset", { "aria-label": "Options" }, options),
      h("div.answer", null, text, answer),
    ].filter(Boolean),
    after: ready,
  };
}

// ---- plans ----

const STEP = { done: ["circle-check", "Done"], in_progress: ["loader", "In progress"], doing: ["loader", "In progress"] };

export const steps = (list) => h("ol.plan", null, list.map((s) => {
  const [glyph, label] = STEP[s.status] || ["circle-dot", "To do"];
  return h("li", { "data-status": STEP[s.status] ? s.status : "todo" },
    h("span.ck", { role: "img", "aria-label": label }, icon(glyph)), s.title);
}));

function plan({ ws, x: p }, done) {
  const approve = confirming("button.primary", "Approve plan", "Approve", (b) =>
    done(b, "workspaces.approve_plan", { workspace_id: ws }, "Plan approved"));
  const chat = h("button", { onclick: () => go(path("ws", ws)) }, "Open chat");
  return {
    body: [h("div.ask", null,
      p.summary && h("h2.summary", null, p.summary),
      p.steps.length > 0 && steps(p.steps),
      p.html && html(h("div.md"), p.html))],
    foot: [h("div.actions", null, chat, approve)],
  };
}

/** The line over a chat's composer that opens what waits there. */
export function docked(item) {
  const [glyph, label] = KINDS[item.kind];
  const { x } = item;
  const line = item.kind === "permission" ? [x.label || x.tool, x.summary].filter(Boolean).join(" · ")
    : item.kind === "plan" ? x.summary : "";
  return h("a.docked", { href: path("ask", item.kind, item.id) },
    icon(glyph), h("span", null, h("b", null, label), h("span.line", null, line ? visible(line) : text(x.html))), icon("chevron-right"));
}

function text(sanitized) {
  return html(h("div"), sanitized || "").textContent;
}
