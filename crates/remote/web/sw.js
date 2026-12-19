// Shows pushes and keeps the page's files for when the host is away. It holds no token and calls
// nothing on the host: a push carries all it needs.
const CACHE = "recur-{{v}}";
// Where the page is: the host's root, or /pair/ on Recur's website.
const ROOT = new URL("./", location).pathname;
const DIR = `${ROOT}a/{{v}}/`;
const FILES = [
  "app.css", "themes.css", "app.js", "artifact.html", "ask.js", "chat.js", "create.js", "diff.js", "home.js",
  "inbox.js", "move.js", "nav.js", "net.js", "prs.js", "settings.js", "theme.js", "ui.js", "icons.svg",
  "icon-192.png", "badge-96.png", "inter-400.ttf", "inter-500.ttf", "inter-600.ttf",
  "mono-400.ttf", "icondb.js", "file-icons.css", "file-colors.css", "file-octicons.css", "file-dotenv.css",
  "file-icons.woff2", "octicons.woff2", "mfixx.woff2", "devopicons.woff2", "fontawesome.woff2",
];

self.addEventListener("install", (e) => {
  self.skipWaiting();
  e.waitUntil(
    caches.open(CACHE).then((c) => c.addAll([ROOT, ...FILES.map((f) => DIR + f)])),
  );
});

self.addEventListener("activate", (e) => {
  e.waitUntil(
    caches.keys()
      .then((keys) => Promise.all(keys.filter((k) => k !== CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim()),
  );
});

self.addEventListener("fetch", (e) => {
  const url = new URL(e.request.url);
  if (e.request.method !== "GET" || url.origin !== location.origin) return;
  if (url.pathname === ROOT) {
    e.respondWith(fetch(e.request).catch(() => caches.match(ROOT)));
  } else if (url.pathname.startsWith(DIR)) {
    // The website's page loads its wasm only when it connects: kept on first use.
    e.respondWith(caches.match(url.pathname).then((hit) => hit || fetch(e.request).then(async (res) => {
      if (res.ok) await (await caches.open(CACHE)).put(url.pathname, res.clone());
      return res;
    })));
  }
});

self.addEventListener("push", (e) => {
  let m = {};
  try {
    m = e.data.json();
  } catch {
    // Not from this host; a notification must still show.
  }
  const target = String(m.target || "inbox");
  e.waitUntil(
    self.registration.showNotification(String(m.title || "Recur"), {
      body: String(m.body || ""),
      tag: target,
      icon: DIR + "icon-192.png",
      badge: DIR + "badge-96.png",
      data: { target },
    }),
  );
});

function hash(target) {
  const [ws, code] = target.split("/");
  return code
    ? `#/ws/${encodeURIComponent(ws)}/${encodeURIComponent(code)}`
    : "#/inbox";
}

self.addEventListener("notificationclick", (e) => {
  e.notification.close();
  const to = hash(String(e.notification.data?.target || "inbox"));
  e.waitUntil(
    self.clients.matchAll({ type: "window" }).then(async (open) => {
      const page = open[0];
      if (!page) return self.clients.openWindow(ROOT + to);
      page.postMessage({ open: to });
      return page.focus();
    }),
  );
});
