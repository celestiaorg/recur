// What needs you, what is working and what to pick up, as the desktop's Inbox lists them.

import { app, gear } from "./app.js";
import { forWorkspace } from "./ask.js";
import { path, pullable, go } from "./nav.js";
import { act, ago, badge, counts, empty, h, html, icon, plural, skeleton } from "./ui.js";

const PREVIEW = 8;
const REASON = {
  permission: ["shield", "coral"],
  question: ["message-question", "coral"],
  escalation: ["triangle-alert", "coral"],
  retryable_failure: ["refresh-cw", "coral"],
  failure: ["octagon-x", "coral"],
  plan_approval: ["list-todo", "warn"],
  findings: ["hat-glasses", "warn"],
  pr_attention: ["git-pull-request", "emerald"],
  unseen_chat: ["message-code", "cyan"],
  active_agent: ["bot", "amber"],
  unfinished_plan: ["list-todo", "indigo"],
  dirty_idle: ["file-diff", "indigo"],
  recent_chat: ["message-square", "indigo"],
};
const BUCKETS = [["needs", "Needs you", "coral"], ["working", "Working", "amber"], ["pickup", "Pick up", "indigo"]];

let expanded = false;

export function open(frame) {
  const { body } = frame;
  const draw = () => {
    frame.title(h("h1", null, "Inbox"), h("span.connecting-note", null, `Connecting to ${app.name()}…`),
      h("span.grow"), app.inbox?.items.some((i) => i.unread) && markAll(), gear());
    body.replaceChildren(...rows(draw));
  };
  pullable(frame, () => app.refresh(true));
  draw();
  return { lists: draw };
}

const markAll = () => {
  const button = h("button.text", { onclick: () => act(button, () =>
    app.call("inbox.mark_all_inbox_read").then(() => app.refresh())) }, "Mark all read");
  return button;
};

export const groupHead = (label, n, color) => h("h2.group", null, h("i", { tint: `var(--${color})` }), label, " ", h("b", null, n));

function rows(draw) {
  if (!app.inbox) return skeleton(7, "div.skel.two");
  const { briefs, items } = app.inbox;
  const unread = (id) => items.filter((i) => i.unread && i.workspaceId === id).length;
  const out = [];
  for (const [bucket, label, color] of BUCKETS) {
    const list = briefs.filter((b) => b.bucket === bucket);
    if (!list.length) continue;
    const shown = bucket === "pickup" && !expanded ? list.slice(0, PREVIEW) : list;
    out.push(h("section", null, groupHead(label, list.length, color),
      h("div.rows", null, shown.map((b) => row(b, unread(b.workspaceId)))),
      bucket === "pickup" && list.length > PREVIEW && h("button.more", { onclick: () => {
        expanded = !expanded;
        draw();
      } }, expanded ? "Show fewer" : `Show all ${list.length}`)));
  }
  const carded = new Set(briefs.map((b) => b.workspaceId));
  const rest = items.filter((i) => !carded.has(i.workspaceId));
  if (rest.length) {
    out.push(h("section", null, groupHead("Elsewhere", rest.length, "faint"), h("div.rows", null, rest.map(notice))));
  }
  if (out.length) return out;
  return [empty("inbox-empty", "Nothing in flight",
    "When a workspace needs you, is working, or is ready to pick up, it shows up here with its notifications.")];
}

function row(b, unread) {
  const [glyph, color] = REASON[b.reasons?.[0]] || ["box", "muted"];
  const title = b.title || app.title(b.workspaceId);
  return h("a.row.brief", {
    href: target(b),
    onclick: () => seen(b),
    "data-bucket": b.bucket,
  },
  h("i.unread", { class: unread || b.changed ? "unread on" : "unread" }),
  h(b.running ? "span.tile.live" : "span.tile", { tint: `var(--${color})`, "data-c": color }, icon(glyph)),
  h("span.what", null,
    h("span.top", null, h("span.title", null, title), badge(unread, plural(unread, "unread notification")),
      h("span.grow"), counts(b.diff) || h("span.faint", null, ago(b.at))),
    b.now === undefined ? h("span.line.wait", { "aria-hidden": "true" }) : h("span.line", null, b.now || b.branch)));
}

/** What waits for an answer has its own screen; the rest opens where it happens. */
function target(b) {
  if (b.bucket === "needs") {
    const asked = forWorkspace(b.workspaceId)[0];
    if (asked) return path("ask", asked.kind, asked.id);
    const pr = app.workspace(b.workspaceId)?.pr;
    if (pr && b.reasons?.[0] === "pr_attention") return path("pr", pr.id);
  }
  return path("ws", b.workspaceId, ...(b.chat ? [b.chat] : []));
}

/** Opening a row reads its notifications, as on the desktop. */
export function seen(b) {
  if (!app.online()) return;
  const quiet = () => {};
  for (const i of app.inbox.items) {
    if (i.unread && i.workspaceId === b.workspaceId) {
      i.unread = false;
      app.call("inbox.mark_inbox_read", { id: i.id }).catch(quiet);
    }
  }
  if (b.at && b.changed) {
    b.changed = false;
    app.call("briefing.mark_workspace_viewed", { workspace_id: b.workspaceId, seen_through_activity_at: b.at }).catch(quiet);
  }
}

const KIND = { pause: "pause", pr: "git-pull-request", loop: "refresh-cw", merge: "check", chat: "message-code" };

function notice(i) {
  const color = /^var\(--([a-z]+)\)$/.exec(i.color || "")?.[1] || "muted";
  const [kind, id, code] = i.target.split(":");
  const to = kind === "pr" ? path("pr", id)
    : ["chat", "workspace", "loop"].includes(kind) ? path("ws", id, ...(kind === "chat" && code ? [code] : []))
      : i.workspaceId ? path("ws", i.workspaceId) : path("prs");
  return h("button.row.brief", { class: i.unread ? "row brief" : "row brief read", onclick: () => {
    if (i.unread && app.online()) app.call("inbox.mark_inbox_read", { id: i.id }).then(() => app.refresh(), () => {});
    go(to);
  } },
  h("i.unread", { class: i.unread ? "unread on" : "unread" }),
  h("span.tile", { tint: `var(--${color})` }, icon(KIND[i.kind] || "box")),
  h("span.what", null,
    h("span.top", null, html(h("span.title"), i.html), h("span.grow"), h("span.faint", null, i.time)),
    h("span.line", null, i.sub)));
}
