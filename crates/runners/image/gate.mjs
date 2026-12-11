// The one way in and out of a box, which is on a network of its own with nothing else on it.
// In: the published port, to the host in the box. Out: CONNECT to port 443 of the domains in
// /gate/rule (a JSON list, read at every request), never to a private address.
import dns from "node:dns/promises";
import fs from "node:fs";
import http from "node:http";
import net from "node:net";

// Apart: a list of IPv6 also takes IPv4 for what is mapped into it.
const blocked = { 4: new net.BlockList(), 6: new net.BlockList() };
for (const [range, bits] of [
  ["0.0.0.0", 8], ["10.0.0.0", 8], ["100.64.0.0", 10], ["127.0.0.0", 8], ["169.254.0.0", 16],
  ["172.16.0.0", 12], ["192.0.0.0", 24], ["192.168.0.0", 16], ["198.18.0.0", 15], ["224.0.0.0", 3],
]) blocked[4].addSubnet(range, bits, "ipv4");
// Everything that is not global unicast, and the ways to write IPv4 that is.
for (const [range, bits] of [["::", 3], ["4000::", 2], ["8000::", 1], ["2002::", 16], ["2001::", 32]])
  blocked[6].addSubnet(range, bits, "ipv6");

function allowed(host, port) {
  let rule = [];
  try {
    rule = JSON.parse(fs.readFileSync("/gate/rule", "utf8"));
  } catch {}
  if (rule.includes("*")) return true;
  return port === 443 && rule.some((d) => (d.startsWith("*.") ? host.endsWith(d.slice(1)) : host === d));
}

async function dial(host, port) {
  for (const { address, family } of await dns.lookup(host, { all: true, order: "ipv4first" })) {
    if (!blocked[family].check(address, `ipv${family}`)) return net.connect(port, address);
  }
  throw new Error("no public address");
}

function join(a, b) {
  for (const [x, y] of [[a, b], [b, a]]) {
    x.setNoDelay?.(true);
    x.on("error", () => y.destroy());
    x.on("close", () => y.destroy());
    x.pipe(y);
  }
}

const proxy = http.createServer((req, res) => {
  res.writeHead(403, { "content-type": "text/plain" });
  res.end("This sandbox reaches allowed hosts over TLS only.\n");
});
proxy.on("connect", async (req, client, head) => {
  client.on("error", () => client.destroy());
  const m = /^\[?([^\]]+?)\]?:(\d+)$/.exec(req.url ?? "");
  const [host, port] = m ? [m[1].toLowerCase().replace(/\.$/, ""), Number(m[2])] : ["", 0];
  if (!m || net.isIP(host) || !allowed(host, port)) {
    client.end("HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\nx-recur: not allowed by this sandbox\r\n\r\n");
    return;
  }
  try {
    const up = await dial(host, port);
    up.once("error", () => client.destroy());
    up.once("connect", () => {
      client.write("HTTP/1.1 200 Connection Established\r\n\r\n");
      if (head.length) up.write(head);
      join(client, up);
    });
  } catch {
    client.end("HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\n\r\n");
  }
});
proxy.listen(3128, "0.0.0.0");

// Docker names the box, Incus says it in RECUR_BOX, and Apple container's driver writes its
// address, which each start changes.
function inside() {
  try {
    return fs.readFileSync("/gate/box", "utf8").trim() || "box";
  } catch {
    return process.env.RECUR_BOX || "box";
  }
}

net
  .createServer((client) => join(client, net.connect(7391, inside())))
  .listen(7000, "0.0.0.0");
for (const s of ["SIGTERM", "SIGINT"]) process.on(s, () => process.exit(0));
