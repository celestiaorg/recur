// A model for sandboxes, which the Manager's model proxy reaches for every host
// (RECUR_TEST_MODEL_UPSTREAM). It keeps nothing: what it says is in the message itself, `SCRIPT[[...rounds]]END`, a round per tool result since.
import http from "node:http";

const texts = (i) => (Array.isArray(i.content) ? i.content : [{ text: i.content }]).map((p) => p.text || "").join("\n");

function round(input) {
  const said = input.map((i) => (i.role === "user" ? texts(i) : ""));
  let at = -1;
  for (const [i, t] of said.entries()) if (t.trim()) at = i;
  const script = /SCRIPT([\s\S]*?)END/.exec(said[at] || "");
  if (!script) return [["text", `Heard: ${(said[at] || "").trim().slice(-400)}`]];
  const done = input.slice(at).filter((i) => i.type === "function_call_output");
  const rounds = JSON.parse(script[1]);
  return rounds[done.length] || [["text", `Last: ${JSON.stringify(done.at(-1)?.output ?? "")}`]];
}

// What signed each request, for the test to read at /seen.
const seen = [];

http.createServer((req, res) => {
  let body = "";
  req.on("data", (d) => (body += d));
  req.on("end", async () => {
    if (req.url === "/seen") return res.end(JSON.stringify(seen));
    seen.push(`${req.method} ${req.url.split("?")[0]} ${req.headers.authorization || "-"} ${req.headers["chatgpt-account-id"] || "-"}`);
    if (!req.url.includes("/responses")) return res.end('{"data":[]}');
    const { input = [], tools = [] } = JSON.parse(body);
    res.writeHead(200, { "content-type": "text/event-stream" });
    const send = (v) => res.write(`event: ${v.type}\ndata: ${JSON.stringify(v)}\n\n`);
    send({ type: "response.created", response: { id: "r" } });
    let n = 0;
    for (const [kind, a, b] of tools.length ? round(input) : [["text", "A title"]]) {
      const id = `item_${Date.now()}_${n++}`;
      if (kind === "sleep") {
        seen.push("sleeping");
        await new Promise((r) => setTimeout(r, a));
      }
      if (kind === "text") {
        send({ type: "response.output_item.added", output_index: n, item: { type: "message", role: "assistant", id, content: [] } });
        send({ type: "response.output_text.delta", item_id: id, output_index: n, content_index: 0, delta: a });
        send({ type: "response.output_item.done", output_index: n, item: { type: "message", role: "assistant", id, content: [{ type: "output_text", text: a, annotations: [] }] } });
      }
      if (kind === "call") send({ type: "response.output_item.done", output_index: n, item: { type: "function_call", id, call_id: id, name: a, arguments: JSON.stringify(b) } });
    }
    send({ type: "response.completed", response: { id: "r", status: "completed", output: [], usage: { input_tokens: 10, output_tokens: 5, total_tokens: 15 } } });
    res.end();
  });
}).listen(18080, "127.0.0.1");
