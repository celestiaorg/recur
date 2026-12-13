// New workspace: the desktop's prompt with its project and branch above and its pickers below.

import { app } from "./app.js";
import { addImages, arriving, attached, choices, thumbs } from "./chat.js";
import { go, path, sheet } from "./nav.js";
import { act, h, icon, pick, pic, toast } from "./ui.js";

const KEPT = "recur.new";

/** The last project, and a prompt that was not sent. */
function kept() {
  try {
    return JSON.parse(localStorage.getItem(KEPT)) || {};
  } catch {
    return {};
  }
}

export function open(project) {
  if (!app.home) return toast("The projects are not here yet.");
  const git = app.home.projects.filter((p) => p.git);
  const shown = git.filter((p) => !p.hidden || p.id === project);
  const projects = shown.length ? shown : git;
  if (!projects.length) return toast("Add a project in Recur on the host first.", true);
  const state = { mode: "agent", model: "", flags: undefined, base: "", text: "", ...kept() };
  if (project) state.project = project;
  if (!projects.some((p) => p.id === state.project)) state.project = projects[0].id;
  const keep = () => localStorage.setItem(KEPT, JSON.stringify({ project: state.project, mode: state.mode, text: state.text, on: state.on }));

  const machines = app.machines();
  const profiles = app.home.profiles || [];
  const elsewhere = machines.length + profiles.length > 0;
  const profile = (key) => profiles.find((p) => p.key === key);
  const name = (key) => machines.find((m) => m.key === key)?.name || app.name();
  const up = (key) => !key || machines.find((m) => m.key === key)?.online || profile(key)?.why === "";
  /** Which machine's models a new one there has: a sandbox's agents are as the project's. */
  const models = () => profile(state.machine) ? places()[0] || "" : state.machine;
  const places = () => projects.find((p) => p.id === state.project)?.places || [""];
  /** The machine last chosen for the project, else the first that has it. */
  const settle = () => {
    const last = state.on?.[state.project];
    state.machine = [last, ...places().filter(up), "", ...machines.map((m) => m.key)].find((k) => k !== undefined && up(k) && (!k || name(k)));
  };
  settle();

  const chips = h("div.picks.top");
  const note = h("p.note.setup", { hidden: true });
  const chosen = choices();
  const picks = h("div.picks", null, chosen);
  const images = () => attached.get("new") || [];
  const setImages = (list) => {
    if (list.length) attached.set("new", list);
    else attached.delete("new");
    strip.replaceChildren(...thumbs(images(), (p) => setImages(images().filter((x) => x !== p))));
  };
  const strip = h("div.attached");
  const file = h("input", { type: "file", accept: "image/*", multiple: true, hidden: true,
    onchange: async () => setImages(await addImages(file, images)) });
  const attach = h("button.ib", { "aria-label": "Add images", onclick: () => file.click() }, icon("image-plus"));
  const text = h("textarea", {
    "aria-label": "Prompt", placeholder: "What should the agent do?", value: state.text,
    oninput: () => {
      state.text = text.value;
      keep();
      ready();
    },
  });
  const create = h("button.primary.create", { onclick: () => act(create, async () => {
    const prompt = state.text.trim();
    const made = await app.call("phone.create", {
      project_id: state.project, base_branch: state.base, mode: state.mode,
      model: state.model, flags: state.flags, effort: state.flags?.effort, simplify: state.simplify, prompt, images: images(),
      ...(elsewhere && { machine: state.machine }),
    });
    arriving(made.id, made.code, prompt, images());
    state.text = "";
    keep();
    setImages([]);
    app.refresh(true);
    await go(path("ws", made.id, made.code));
  }).then(ready), "aria-label": "Create workspace" }, "Create");
  const ready = () => { create.disabled = !state.text.trim() || !app.online(); };

  const projectPick = pick({
    label: "Project", value: state.project, groups: [["", projects.map((p) => [p.id, p.name])]],
    face: (id, name) => {
      const p = projects.find((x) => x.id === id);
      return [p && pic(p), h("span", null, name)];
    },
    onchange: (id) => {
      state.project = id;
      state.base = "";
      settle();
      keep();
      placed();
      branches();
    },
  });
  const machinePick = elsewhere && pick({
    label: "Runs on", value: "", groups: [], className: ".place-pick", off: (key) => !up(key),
    face: (key, text) => [icon(profile(key) ? "box" : key ? "server" : "monitor"), h("span", null, text)],
    onchange: (key) => {
      state.machine = key;
      state.on = { ...state.on, [state.project]: key };
      state.model = "";
      state.flags = undefined;
      keep();
      placed();
      branches();
    },
  });
  /** Where it will run, and whether the project has to get there first. */
  function placed() {
    if (machinePick) {
      machinePick.fill([["", [["", app.name()], ...machines.map((m) => [m.key, m.online ? m.name : `${m.name} (offline)`])]],
        ...(profiles.length ? [["New sandbox", profiles.map((p) => [p.key, p.why ? `${p.name} (${p.why})` : p.name])]] : [])], state.machine);
      const sandbox = profile(state.machine);
      const missing = !sandbox && !places().includes(state.machine);
      note.hidden = !missing && !sandbox;
      note.textContent = sandbox ? sandbox.note : missing ? `${projects.find((p) => p.id === state.project).name} is not on ${name(state.machine)} yet. Recur sets it up there for you.` : "";
    }
    const load = app.loadModels(models());
    drawPicks();
    load.then(drawPicks, drawPicks);
  }
  const branch = pick({ label: "Base branch", value: "", groups: [["", [["", "main"]]]], className: ".branch-pick",
    face: (_, name) => [icon("git-branch"), h("span", null, name)],
    onchange: (b) => { state.base = b; } });
  chips.append(projectPick, ...(machinePick ? [machinePick] : []), branch);
  async function branches() {
    const id = state.project;
    const p = projects.find((x) => x.id === id);
    const first = ["", [["", p.base || "default branch"]]];
    branch.fill([first], "");
    const list = await app.call("projects.list_branches", { project_id: id }).catch(() => []);
    if (id !== state.project) return;
    const groups = new Map();
    for (const b of list) groups.set(b.group, [...(groups.get(b.group) || []), [b.name, b.name]]);
    branch.fill([first, ...[...groups].map(([label, names]) => [label || "Branches", names])], state.base);
  }
  const set = (change) => {
    Object.assign(state, change);
    keep();
    drawPicks();
  };
  const drawPicks = () => chosen.fill({ ...state, machine: models(), set });

  const box = sheet({
    title: "New workspace", full: true,
    body: h("div.task", null, chips, note, strip, text, file),
    foot: h("div.in-row", null, attach, picks, create),
  });
  setImages(images());
  placed();
  ready();
  branches();
  text.focus();
  return box;
}
