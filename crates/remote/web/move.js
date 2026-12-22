// Moving a workspace to another machine, and going on from the save of one whose machine is away.

import { app } from "./app.js";
import { ago, h, menu, toast } from "./ui.js";

const where = (p) => p.key ? p.name : app.name();

/** Asks where, then what is left to decide. */
export async function open(w) {
  let ask;
  try {
    ask = await app.call("phone.move_places", { workspace_id: w.id });
  } catch (e) {
    return toast(e.message, true);
  }
  const { recover } = ask;
  const can = ask.places.filter((p) => !p.why);
  const cannot = ask.places.filter((p) => p.why);
  const note = (p) => p.why || (p.there ? "" : "Set up there first");
  menu(recover ? "Continue on" : "Move to", can.map((p) => [
    p.key.startsWith("sandbox:") ? "box" : p.key ? "server" : "monitor", where(p), () => decide(w, p, ask), note(p) && h("span.faint", null, note(p)),
  ]), null, cannot.length > 0 && h("div.about", null, cannot.map((p) =>
    h("p.faint", null, `${where(p)}: ${p.why}`))));
}

function decide(w, p, { recover, left, programs, savedAt }) {
  const start = (stop) => async () => {
    try {
      await app.call("phone.move", { workspace_id: w.id, machine: p.key, stop, recover });
      app.refresh(true);
    } catch (e) {
      toast(e.message, true);
    }
  };
  if (recover) {
    const then = ago(savedAt);
    const when = then && then !== "just now" ? `${then} ago` : then;
    const box = app.sandbox(w.id);
    const from = box ? "its sandbox" : app.machine(w.place)?.name || "its machine";
    return menu(`Continue on ${where(p)}?`, [["arrow-right-left", "Continue there", start(false)]],
      h("div.about", null,
        h("p", null, `It goes on from its last backup${when ? ` (${when})` : ""}.`),
        !box?.deleted && h("p", null, `What was done on ${from} after that is only there. When ${from} is back, its copy is read-only, and you choose on a computer whether to keep or discard it.`),
        left.length > 0 && h("p", null, `Not in the backup: ${left.join(", ")}.`)));
  }
  const busy = app.running(w);
  if (!busy && !programs.length) return start(false)();
  menu(`Move to ${where(p)}?`, [
    ["arrow-right-left", busy ? "Move when this turn ends" : "Move", start(false)],
    busy && ["octagon-x", "Stop and move now", start(true)],
  ], h("div.about", null,
    busy && h("p", null, "An agent is at work."),
    programs.length > 0 && h("p", null, `${programs.join(", ")} ${programs.length > 1 ? "end" : "ends"} with the move.`)));
}

/** Calls a move off, or puts a failed one away. */
export async function cancel(w) {
  try {
    await app.call("phone.cancel_move", { workspace_id: w.id });
  } catch (e) {
    toast(e.message, true);
  }
}
