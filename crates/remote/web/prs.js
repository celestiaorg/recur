// Pull requests: their conversation, files and checks, and approving, commenting and merging.

import { app } from "./app.js";
import { fileRows } from "./diff.js";
import { groupHead } from "./inbox.js";
import { path, pullable, sheet } from "./nav.js";
import { act, checkIcon, confirming, counts, empty, h, html, icon, plural, prIcon, skeleton, toast, visible } from "./ui.js";

/** Comments being typed, by pull request. */
const typed = new Map();

const GROUPS = [
  ["you", "Needs your attention", "coral"],
  ["loop", "Workspace is responding", "amber"],
  ["open", "Open", "emerald"],
  ["merged", "Merged", "indigo"],
];

export function open(frame, [id, tab], name) {
  return name === "pr" ? detail(frame, id, tab) : list(frame);
}

function list(frame) {
  let error = "";
  const draw = () => {
    frame.title(h("h1", null, "Pull requests"), h("span.connecting-note", null, `Connecting to ${app.name()}…`));
    frame.body.replaceChildren(...rows());
  };
  const rows = () => {
    if (!app.prs) return error ? [empty("triangle-alert", "Could not load pull requests", error)] : skeleton(6, "div.skel.two");
    const { prs, projects } = app.prs;
    if (!prs.length) return [empty("git-pull-request", "No pull requests yet", "Pull requests of the host's projects show up here.")];
    const known = GROUPS.map(([g]) => g);
    const groups = [...GROUPS, ...[...new Set(prs.map((p) => p.group))].filter((g) => !known.includes(g)).map((g) => [g, g, "faint"])];
    return groups.map(([g, label, color]) => {
      const mine = prs.filter((p) => p.group === g);
      return mine.length > 0 && h("section", null, groupHead(label, mine.length, color),
        h("div.rows", null, mine.map((p) => row(p, projects[p.project]))));
    }).filter(Boolean);
  };
  const load = () => app.loadPrs().catch((e) => {
    error = e.message;
    draw();
  });
  pullable(frame, load);
  draw();
  if (app.online()) load();
  return { lists: draw, online: load };
}

function row(p, project) {
  return h("a.row.pr", { href: path("pr", p.id) },
    h("span.tile", { "data-life": p.life }, prIcon(p.life)),
    h("span.what", null,
      h("span.top", null, h("span.title", null, p.title), h("span.grow"), h("span.faint", null, p.when)),
      h("span.top", null, h("span.line", null, h("span.num", null, `#${p.number}`), [p.why, project].filter(Boolean).join(" · ")),
        h("span.grow"), checkIcon(p.checks), counts(p.diff))));
}

const TABS = ["Conversation", "Files changed", "Checks"];
const TAB_ICON = { Conversation: "message", "Files changed": "file-diff" };

function detail(frame, id, start) {
  let pr = null;
  let files = null;
  let error = "";
  let at = TABS.includes(start) ? start : TABS[0];
  const draw = () => {
    const known = pr || app.prs?.prs.find((p) => p.id === id);
    frame.title(h("h1", null, "Pull request"), h("span.grow"), known && counts(known.diff),
      known?.url && h("a.ib", { href: known.url, target: "_blank", rel: "noopener noreferrer", "aria-label": "Open in GitHub" }, icon("github")));
    const ws = app.workspace(known?.workspace);
    const where = ws && h("a.where", { href: path("ws", ws.id) }, h("span.name", null, app.title(ws.id)), icon("chevron-right"));
    if (!pr) {
      frame.body.replaceChildren(...(error ? [empty("triangle-alert", "Could not load this pull request", error)]
        : [where, known ? head(known) : "", ...skeleton(5, "div.skel.prose")].filter(Boolean)));
      return;
    }
    const n = { Conversation: pr.comments.length, "Files changed": pr.files || files?.total || 0 };
    const passed = pr.checkList.filter((c) => c.kind === "pass").length;
    frame.body.replaceChildren(...[where, head(pr)].filter(Boolean),
      h("div.seg", { role: "tablist" }, TABS.map((t) => h("button", {
        role: "tab", "aria-selected": String(t === at), onclick: () => {
          at = t;
          draw();
        },
      }, t === "Checks" ? checkIcon(pr.checks) : icon(TAB_ICON[t]), h("span", null, t), t === "Checks"
        ? pr.checkList.length > 0 && h("b", null, `${passed}/${pr.checkList.length}`)
        : n[t] > 0 && h("b", null, n[t])))),
      ...(at === "Conversation" ? conversation(pr) : at === "Checks" ? checks(pr) : changed()));
    frame.foot.replaceChildren(...actions());
  };
  /** Sends a decision and shows what the pull request is then. */
  const run = (button, method, args, said) => act(button, async () => {
    const now = await app.call(method, { pr_id: id, ...args });
    toast(said(now));
    await load();
  });
  /** What may be decided here, under the thumb: nothing once it is merged or closed. */
  const actions = () => {
    if (pr.locked) return [];
    const m = pr.merge;
    const merge = !m ? null
      : m.off ? h("button", { disabled: true }, m.label)
        : m.kind === "ready" ? h("button.primary", { onclick: (e) => run(e.currentTarget, "prs.ready_pr", {}, () => "Ready for review") }, m.label)
          : confirming("button.primary", m.label, m.label === "Merge" ? `Merge into ${visible(pr.base)}` : "Add to queue",
            (b) => run(b, "prs.merge_pr", { method: "" }, (now) => (/merged/i.test(now?.state) ? "Merged" : "Added to the merge queue")));
    return [
      m?.off && m.why && h("p.note", null, m.why),
      h("div.actions", null,
        h("button", { onclick: () => comment(id, load) }, "Comment"),
        pr.approves && confirming("button", "Approve", pr.pendingNotes
          ? `Approve #${pr.number} with ${plural(pr.pendingNotes, "line note")}`
          : `Approve #${pr.number}`,
          (b) => run(b, "prs.submit_review", { kind: "approve", body: "" }, () => "Approved")),
        merge),
    ].filter(Boolean);
  };
  const changed = () => {
    if (!files) {
      app.call("phone.changes", { pr_id: id }).then((list) => {
        files = list;
        if (at === TABS[1]) draw();
      }, (e) => {
        files = { files: [], total: 0, error: e.message };
        if (at === TABS[1]) draw();
      });
      return skeleton(4);
    }
    if (!files.files.length) return [empty("file-diff", files.error ? "Could not load the files" : "No files changed", files.error)];
    return [fileRows("p", [id], files)];
  };
  const load = async () => {
    if (!app.online()) return;
    try {
      pr = await app.call("phone.pr", { id });
      error = "";
    } catch (e) {
      error = e.message;
    }
    draw();
  };
  draw();
  load();
  return {
    online: load,
    event: (name, d) => {
      if (name === "pr.updated" && (!d.prId || d.prId === id)) load();
    },
  };
}

/** A comment for the conversation, typed in a sheet so the keyboard has room. */
function comment(id, posted) {
  const text = h("textarea", {
    "aria-label": "Comment", placeholder: "Leave a comment…", value: typed.get(id) || "",
    oninput: () => {
      typed.set(id, text.value);
      post.disabled = !text.value.trim();
    },
  });
  const post = h("button.primary", { disabled: !text.value.trim(), onclick: () => act(post, async () => {
    await app.call("prs.add_pr_comment", { pr_id: id, file: "", line: 0, body: text.value.trim(), start_line: 0, finding_id: "" });
    typed.delete(id);
    await box.close();
    toast("Commented");
    posted();
  }) }, "Comment");
  const box = sheet({ title: "Comment", body: h("div.task", null, text), foot: h("div.in-row", null, h("span.grow"), post) });
  text.focus();
}

function head(p) {
  return h("div.pr-head", null,
    h("p.pr-state", null, h("span.pill", { "data-life": p.life }, p.status), h("span.num", null, icon(p.github ? "github" : "hard-drive"), `#${p.number}`)),
    h("h2", null, p.title),
    h("p.in", null, h("span.branch", null, visible(p.branch)), h("span", { "aria-label": "into" }, "→"), h("span.branch.plain", null, visible(p.base))),
    p.reviewers?.length > 0 && h("ul.people", null, p.reviewers.map((r) => h("li", null, h("b", null, r.name), h("span", { "data-s": r.state }, r.label)))));
}

function conversation(pr) {
  const cards = [
    pr.summary.length > 0 && h("article.card.cmt", null, h("p.by", null, avatar(pr.author), h("b", null, pr.author), h("span.faint", null, pr.when)),
      pr.summary.map((s) => html(h("div.md"), s))),
    ...pr.comments.map((c) => h("article.card.cmt", null,
      h("p.by", null, avatar(c.author, c.code, c.avatar), h("b", null, c.author), c.verb && h("span", null, c.verb), h("span.faint", null, c.time)), html(h("div.md"), c.html))),
  ].filter(Boolean);
  return cards.length ? cards : [empty("message-square", "Nothing here yet")];
}

/** A person's initials on the color the host gives them; a gradient falls back to plain. */
function avatar(name, code, css = "") {
  const color = /^background:\s*(var\(--[a-z0-9-]+\)|#[0-9a-f]{3,8})\s*(;|$)/i.exec(css)?.[1];
  return h(color ? "span.av.tinted" : "span.av", { tint: color, "aria-hidden": "true" }, code || (name || "?").slice(0, 2));
}

const KIND = { fail: "failed", pending: "in progress", pass: "successful", skip: "skipped" };

function checks(pr) {
  if (!pr.checkList.length) return [empty("check", pr.checkTitle)];
  const by = Object.entries(KIND).map(([k, label]) => [k, label, pr.checkList.filter((c) => c.kind === k)]).filter(([, , l]) => l.length);
  return [h("div.card.checks", null,
    h("p.check-sum", null, checkIcon(pr.checks), h("b", null, pr.checkTitle), h("span.faint", null, by.map(([, label, l]) => `${l.length} ${label}`).join(", "))),
    by.flatMap(([, , l]) => l).map((c) => h("p.check", null, checkIcon(c.kind), h("span.title", null, c.name), h("span.faint", null, c.detail))))];
}
