// The page on Recur's website reaches its host over iroh (docs/remote.md, Phone page): the same
// frames as the host's WebSocket, to the NodeId the pairing link named. The wasm loads on first use.

let loaded = null;
const wasm = () => (loaded ||= import("./phone_link.js").then(async (m) => {
  await m.default();
  return m;
}));

/** Answers a pairing request as `POST /pair` does. */
export async function pair(peer, body) {
  const m = await wasm();
  return JSON.parse(await m.pair(peer.node, peer.relay || undefined, peer.token || undefined, JSON.stringify(body)));
}

/** The text of a QR code in an RGBA camera frame, if it holds one. */
export async function readQr(width, height, rgba) {
  return (await wasm()).read_qr(width, height, rgba);
}

/** What net.js uses of a WebSocket: `onopen`, `onmessage`, `onclose`, `send` and `close`. */
export class Socket {
  constructor(peer) {
    this.sending = Promise.resolve();
    this.run(peer);
  }

  async run({ node, relay, token }) {
    try {
      const link = await (await wasm()).Link.connect(node, relay || undefined, token || undefined);
      if (this.ended) return link.close();
      this.link = link;
      this.onopen?.();
      for (let text; (text = await link.recv()) != null && !this.ended;) this.onmessage?.({ data: text });
    } catch {
      // Unreachable, or the connection broke: both are a close.
    }
    this.end();
  }

  /** In order: a frame waits for the one before it. */
  send(text) {
    const { link } = this;
    this.sending = this.sending.then(() => link?.send(text)).catch(() => this.end());
  }

  close() {
    this.end();
  }

  end() {
    if (this.ended) return;
    this.ended = true;
    this.link?.close();
    this.onclose?.();
  }
}
