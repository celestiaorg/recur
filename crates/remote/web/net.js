// The host connection (docs/remote.md): hello, calls by id, events with a position.

const PROTOCOL = 1;
const SILENCE = 50_000;
const PROBE = 4_000;
const BACKOFF = [500, 1000, 2000, 4000, 8000, 15000];

export class HostError extends Error {
  constructor(code, message) {
    super(message);
    this.code = code;
  }
}

export function randomId() {
  return [...crypto.getRandomValues(new Uint8Array(16))]
    .map((b) => b.toString(16).padStart(2, "0"))
    .join("");
}

// The host remembers results per client (docs/remote.md, Calls). A tab keeps its client id over a
// reload, so a message sent again after one is not run twice. It is taken while the page runs, so
// a duplicated tab gets its own: two connections of one client would close each other.
const CLIENT = "recur.client";
const client = sessionStorage.getItem(CLIENT) || randomId();
sessionStorage.removeItem(CLIENT);
addEventListener("pagehide", () => sessionStorage.setItem(CLIENT, client));
addEventListener("pageshow", (e) => e.persisted && sessionStorage.removeItem(CLIENT));

/** The page on Recur's website names its host; the host's own page has none. */
const SITE = "site" in document.documentElement.dataset;

/** Exchanges a pairing code for this device's token, at the host `peer` names on the website. */
export async function pair(code, name, peer) {
  const body = { code, name, kind: "phone" };
  if (peer) {
    let answer;
    try {
      answer = await (await import("./link.js")).pair(peer, body);
    } catch {
      throw new HostError("offline", "The host did not answer. Is Recur running there, with remote control on?");
    }
    if (answer.error) throw new HostError("pair", answer.error);
    return answer;
  }
  if (SITE) throw new HostError("pair", "The code alone does not name the host. Scan the QR code `recur host pair --kind phone` shows, or paste its link.");
  let res;
  try {
    res = await fetch("/pair", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
    });
  } catch {
    throw new HostError("offline", "The host did not answer.");
  }
  const answer = await res.json().catch(() => ({}));
  if (!res.ok) throw new HostError("pair", answer.error || `The host answered ${res.status}.`);
  return answer;
}

/** Events: `state`, `online`, and each host event as `host:<name>` (`host:*` for all). */
export class Host extends EventTarget {
  /** `peer`: the NodeId and relay of a host that the website's page reaches over iroh. */
  constructor(token, peer = null) {
    super();
    this.token = token;
    this.peer = peer;
    this.client = client;
    this.state = "connecting";
    this.message = "";
    this.welcome = null;
    this.last = null;
    // Larger than any id this client used before a reload.
    this.nextId = Date.now() * 1000;
    this.pending = new Map();
    this.tries = 0;
    this.attempts = 0;
    this.heard = 0;
    this.watch = setInterval(() => this.checkSilence(), 5000);
    this.connect();
  }

  close() {
    clearInterval(this.watch);
    clearTimeout(this.timer);
    this.token = null;
    this.socket?.close();
  }

  set(state, message = "") {
    this.state = state;
    this.message = message;
    this.dispatchEvent(new Event("state"));
  }

  emit(name, detail) {
    this.dispatchEvent(new CustomEvent(name, { detail }));
  }

  async open() {
    if (this.peer) return new (await import("./link.js")).Socket(this.peer);
    const scheme = location.protocol === "https:" ? "wss" : "ws";
    return new WebSocket(`${scheme}://${location.host}/ws`);
  }

  async connect() {
    clearTimeout(this.timer);
    if (!this.token || this.state === "refused") return;
    const attempt = ++this.attempts;
    const ws = await this.open().catch(() => null);
    if (attempt !== this.attempts || !this.token) return ws?.close();
    if (!ws) {
      this.set("offline", "This page could not load what it needs to reach the host.");
      return this.retry();
    }
    // Replaced first: link.js's Socket calls `onclose` inside `close()`, and the old one's must not
    // count as the connection's.
    const old = this.socket;
    this.socket = ws;
    old?.close();
    this.heard = Date.now();
    this.parts = new Map();
    this.blocks = new Map();
    ws.onopen = () => ws.send(JSON.stringify({
      type: "hello",
      protocol: PROTOCOL,
      app: document.documentElement.dataset.version,
      token: this.token,
      client: this.client,
      last: this.last || undefined,
      view: "all",
    }));
    ws.onmessage = (e) => {
      if (this.socket !== ws) return;
      this.heard = Date.now();
      this.frame(JSON.parse(e.data));
    };
    ws.onclose = () => {
      if (this.socket !== ws) return;
      this.socket = null;
      if (this.state === "refused") return;
      this.set("offline", this.message);
      this.retry();
    };
  }

  retry() {
    clearTimeout(this.timer);
    const wait = BACKOFF[Math.min(this.tries++, BACKOFF.length - 1)];
    this.timer = setTimeout(() => this.connect(), wait);
  }

  /** Called when the page shows again or the network is back. */
  wake() {
    if (this.state === "refused" || !this.token) return;
    if (this.state !== "online" || !this.socket) {
      this.tries = 0;
      this.connect();
      return;
    }
    // A phone's socket can be dead without saying so: the next answer tells.
    const before = this.heard;
    setTimeout(() => {
      if (this.heard === before) this.drop();
    }, PROBE);
  }

  drop() {
    const ws = this.socket;
    this.socket = null;
    ws?.close();
    this.set("offline");
    this.tries = 0;
    this.connect();
  }

  checkSilence() {
    if (this.socket && Date.now() - this.heard > SILENCE) this.drop();
  }

  frame(f) {
    switch (f.type) {
      case "welcome": {
        const same = this.last?.epoch === f.epoch;
        this.last = { epoch: f.epoch, seq: same ? this.last.seq : f.seq };
        this.welcome = f;
        this.tries = 0;
        this.resume(f.resumed);
        this.set("online");
        this.emit("online");
        return;
      }
      case "refused":
        if (f.retry) {
          this.message = f.message;
          return;
        }
        this.fail(new HostError("offline", this.sided(f.message)));
        this.set("refused", this.sided(f.message));
        return;
      case "reply":
        this.reply(f.id, f);
        return;
      case "part": {
        const text = (this.parts.get(f.id) || "") + f.data;
        if (!f.last) {
          this.parts.set(f.id, text);
          return;
        }
        this.parts.delete(f.id);
        this.reply(f.id, JSON.parse(text));
        return;
      }
      case "event":
        if (f.seq) this.last.seq = f.seq;
        if (!this.complete(f)) return;
        this.emit(`host:${f.name}`, f.data);
        this.emit("host:*", { name: f.name, data: f.data });
        return;
      case "resync":
        this.last.seq = f.seq;
        this.emit("online");
        return;
      case "tick":
        this.last.seq = Math.max(this.last.seq, f.seq);
    }
  }

  /** A streamed block comes whole once, then only what was added to it (`more`). */
  complete({ name, data, more }) {
    if (!["session.delta", "session.thinking"].includes(name) || data.text == null) return !more;
    const key = [name, data.workspaceId, data.code, data.surface, data.ownerCode, data.parentId].join("\n");
    const had = this.blocks.get(key);
    if (more && had === undefined) return false;
    if (more) data.text = had + data.text;
    if (data.replace && !data.done) this.blocks.set(key, data.text);
    else this.blocks.delete(key);
    return true;
  }

  /** The website's page can be newer or older than its host: say which one to update. */
  sided(message) {
    if (!this.peer || !/do not match/.test(message)) return message;
    if (!/this device/.test(message)) return message;
    return "Versions do not match: this page is older than the host. Reload it. If that does not help, Recur's website has not caught up with the host's version yet.";
  }

  reply(id, body) {
    const call = this.pending.get(id);
    if (!call) return;
    this.pending.delete(id);
    if (body.error?.code === "unknownMethod" && this.peer) {
      const host = this.welcome?.name || "the host";
      call.reject(new HostError("unknownMethod", `This page is newer than ${host}: update Recur on ${host}.`));
    } else if (body.error) call.reject(new HostError(body.error.code, body.error.message));
    else call.resolve(body.ok ?? null);
  }

  /** Calls in flight when the connection broke: asked again by id, or their outcome is unknown. */
  resume(remembered) {
    if (remembered) {
      for (const { frame } of this.pending.values()) this.socket.send(frame);
      return;
    }
    this.fail(new HostError(
      "outcomeUnknown",
      "The host restarted: this may or may not have run. Check before trying again.",
    ));
  }

  fail(error) {
    const calls = [...this.pending.values()];
    this.pending.clear();
    for (const c of calls) c.reject(error);
  }

  /** Nothing is sent while offline. The same `id` again returns the first result. */
  call(method, args = {}, id = this.nextId++) {
    if (this.state !== "online" || !this.socket) {
      return Promise.reject(new HostError("offline", "Not connected. Nothing was sent."));
    }
    const frame = JSON.stringify({ type: "call", id, method, args });
    return new Promise((resolve, reject) => {
      this.pending.set(id, { frame, resolve, reject });
      this.socket.send(frame);
    });
  }
}
