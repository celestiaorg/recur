//! The phone page's files, embedded. `/` and the service worker are always revalidated;
//! everything else lives under a path that changes with its content.

use std::borrow::Cow;
use std::path::Path;
use std::sync::OnceLock;

use bytes::Bytes;
use http_body_util::Full;
use hyper::header::{self, HeaderName, HeaderValue};
use hyper::{HeaderMap, Response};
use sha2::{Digest as _, Sha256};

use super::Reply;

/// No inline script or style, nothing from another origin, and no framing of the app. The trusted-types
/// policy is the one place HTML the host rendered enters the document.
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
    font-src 'self'; connect-src 'self'; manifest-src 'self'; worker-src 'self'; base-uri 'none'; \
    form-action 'none'; frame-src 'self'; frame-ancestors 'none'; require-trusted-types-for 'script'; \
    trusted-types recur";

const JS: &str = "text/javascript; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";

struct File {
    name: &'static str,
    kind: &'static str,
    body: &'static [u8],
    path: &'static str,
}

impl File {
    /// Its name under `crates/remote/web`, if it is there.
    fn web(&self) -> Option<&'static str> {
        self.path.strip_prefix("../../web/")
    }
}

macro_rules! icons {
    ($($name:literal)*) => {
        &[$(($name, include_str!(concat!("../../../ui/assets/icons/", $name, ".svg")))),*]
    };
}

/// The desktop's icons the page draws, by file. Their last path part names them.
const ICONS: &[(&str, &str)] = icons! {
    "app/activity" "app/align-left" "app/arrow-right-left" "app/arrow-up" "app/bot" "app/box" "app/check" "app/chevron-down" "app/chevron-left"
    "app/chevron-right" "app/chevrons-right" "app/chevrons-up-down" "app/circle-alert" "app/circle-check" "app/clock"
    "app/circle-dot" "app/circle-fading-check" "app/circle-slash" "app/copy" "app/ellipsis" "app/eye" "app/eye-off" "app/file"
    "app/feather" "app/folder" "app/file-diff" "app/git-branch" "app/git-commit" "app/git-compare" "app/git-fork" "app/git-merge" "app/git-merge-queued"
    "app/git-pull-request" "app/git-pull-request-closed" "app/git-pull-request-draft"
    "app/github" "app/globe" "app/grid" "app/hard-drive" "app/hat-glasses" "app/house"
    "app/inbox" "app/inbox-empty" "app/layout-list" "app/lightbulb" "app/list-todo" "app/loader"
    "app/minimize" "app/message" "app/message-code" "app/message-question" "app/message-square" "app/monitor" "app/notebook"
    "app/notebook-pen" "app/octagon-x" "app/moon" "app/pause" "app/pencil" "app/play" "app/plug" "app/plus" "app/prompt"
    "app/pocket-knife" "app/queue-pop-out" "app/refresh-cw" "app/replace" "app/search" "app/send"
    "app/server" "app/server-off" "app/settings" "app/sev-critical" "app/sev-high" "app/sev-info" "app/sev-low"
    "app/sev-medium" "app/shield" "app/slash" "app/sliders-horizontal" "app/split" "app/trash" "app/triangle-alert" "app/undo" "app/upload"
    "app/x"
    "lucide/image-plus" "provider/claude" "provider/codex" "provider/cursor" "provider/generic"
};

/// One file of `<symbol>`s.
fn sprite() -> &'static [u8] {
    static S: OnceLock<String> = OnceLock::new();
    S.get_or_init(|| {
        let mut out = String::from("<svg xmlns=\"http://www.w3.org/2000/svg\">");
        for (path, svg) in ICONS {
            let name = path.rsplit('/').next().unwrap_or(path);
            let svg = svg.trim();
            let body = svg
                .strip_prefix("<svg")
                .and_then(|s| s.strip_suffix("</svg>"))
                .unwrap_or_default();
            out.push_str(&format!("<symbol id=\"{name}\"{body}</symbol>"));
        }
        out + "</svg>"
    })
    .as_bytes()
}

macro_rules! files {
    ($($name:literal, $kind:expr, $path:literal;)*) => {
        &[$(File {
            name: $name,
            kind: $kind,
            body: include_bytes!($path),
            path: $path,
        }),*]
    };
}

/// Served under `/a/<version>/`.
const FILES: &[File] = files! {
    "app.css", CSS, "../../web/app.css";
    "themes.css", CSS, "../../web/themes.css";
    "app.js", JS, "../../web/app.js";
    "artifact.html", "text/html; charset=utf-8", "../../web/artifact.html";
    "ask.js", JS, "../../web/ask.js";
    "chat.js", JS, "../../web/chat.js";
    "create.js", JS, "../../web/create.js";
    "diff.js", JS, "../../web/diff.js";
    "home.js", JS, "../../web/home.js";
    "inbox.js", JS, "../../web/inbox.js";
    "link.js", JS, "../../web/link.js";
    "move.js", JS, "../../web/move.js";
    "nav.js", JS, "../../web/nav.js";
    "net.js", JS, "../../web/net.js";
    "prs.js", JS, "../../web/prs.js";
    "settings.js", JS, "../../web/settings.js";
    "theme.js", JS, "../../web/theme.js";
    "ui.js", JS, "../../web/ui.js";
    "icon-180.png", "image/png", "../../web/icon-180.png";
    "icon-192.png", "image/png", "../../web/icon-192.png";
    "icon-512.png", "image/png", "../../web/icon-512.png";
    "badge-96.png", "image/png", "../../web/badge-96.png";
    "inter-400.ttf", "font/ttf", "../../../ui/assets/fonts/Inter-400.ttf";
    "inter-500.ttf", "font/ttf", "../../../ui/assets/fonts/Inter-500.ttf";
    "inter-600.ttf", "font/ttf", "../../../ui/assets/fonts/Inter-600.ttf";
    "mono-400.ttf", "font/ttf", "../../../ui/assets/fonts/JetBrainsMono-400.ttf";
    "icondb.js", JS, "../../../ui/assets/file-icons/icondb.js";
    "file-icons.css", CSS, "../../../ui/assets/file-icons/icons.css";
    "file-colors.css", CSS, "../../../ui/assets/file-icons/colors.css";
    "file-octicons.css", CSS, "../../../ui/assets/file-icons/atom-octicons.css";
    "file-dotenv.css", CSS, "../../../ui/assets/file-icons/dotenv-fix.css";
    "file-icons.woff2", "font/woff2", "../../../ui/assets/file-icons/fonts/file-icons.woff2";
    "octicons.woff2", "font/woff2", "../../../ui/assets/file-icons/fonts/octicons.woff2";
    "mfixx.woff2", "font/woff2", "../../../ui/assets/file-icons/fonts/mfixx.woff2";
    "devopicons.woff2", "font/woff2", "../../../ui/assets/file-icons/fonts/devopicons.woff2";
    "fontawesome.woff2", "font/woff2", "../../../ui/assets/file-icons/fonts/fontawesome.woff2";
};

/// Served at the root, with `{{v}}` replaced by the version.
const ROOT: &[(&str, &str, &str)] = &[
    (
        "/",
        "text/html; charset=utf-8",
        include_str!("../../web/index.html"),
    ),
    ("/sw.js", JS, include_str!("../../web/sw.js")),
    (
        "/manifest.webmanifest",
        "application/manifest+json",
        include_str!("../../web/manifest.webmanifest"),
    ),
];

/// `RECUR_PHONE_WEB=<crates/remote/web>` in a debug build serves the page's own files from
/// there, read on every request, so an edit shows on reload (`mise run dev:phone`).
pub(super) fn dev_dir() -> Option<&'static Path> {
    if !cfg!(debug_assertions) {
        return None;
    }
    DEV.get_or_init(|| std::env::var_os("RECUR_PHONE_WEB").map(Into::into))
        .as_deref()
}

static DEV: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();

/// `name` under the dev dir, else what was embedded.
fn read(web: Option<&str>, embedded: &'static [u8]) -> Cow<'static, [u8]> {
    match dev_dir()
        .zip(web)
        .and_then(|(d, n)| std::fs::read(d.join(n)).ok())
    {
        Some(b) => Cow::Owned(b),
        None => Cow::Borrowed(embedded),
    }
}

/// `/` is `index.html`, the others are named by their route.
fn root_file(route: &'static str) -> &'static str {
    if route == "/" {
        "index.html"
    } else {
        &route[1..]
    }
}

/// Every file under `/a/<version>/`.
fn files() -> impl Iterator<Item = (&'static str, &'static str, &'static [u8])> {
    let sprite = std::iter::once(("icons.svg", "image/svg+xml", sprite()));
    FILES.iter().map(|f| (f.name, f.kind, f.body)).chain(sprite)
}

fn version() -> Cow<'static, str> {
    if let Some(dir) = dev_dir() {
        // The dev dir's modification times, cheap enough to take on every request, and the
        // embedded files, so a rebuild that changes the sprite or fonts moves it too.
        let mut h = Sha256::new();
        h.update(embedded());
        let web = FILES.iter().filter_map(File::web);
        for name in web.chain(ROOT.iter().map(|r| root_file(r.0))) {
            let at = std::fs::metadata(dir.join(name)).and_then(|m| m.modified());
            h.update(format!("{name}{at:?}"));
        }
        return Cow::Owned(recur_base::hex(h.finalize())[..16].to_owned());
    }
    Cow::Borrowed(embedded())
}

fn embedded() -> &'static str {
    static V: OnceLock<String> = OnceLock::new();
    V.get_or_init(|| {
        let mut h = Sha256::new();
        for (name, _, body) in files() {
            h.update(name);
            h.update((body.len() as u64).to_be_bytes());
            h.update(body);
        }
        for (_, _, text) in ROOT {
            h.update(text);
        }
        recur_base::hex(h.finalize())[..16].to_owned()
    })
}

/// The file at `path`, if the page has it.
pub(super) fn get(path: &str) -> Option<Reply> {
    if let Some((route, kind, text)) = ROOT.iter().find(|(p, _, _)| *p == path) {
        let text = read(Some(root_file(route)), text.as_bytes());
        let body = String::from_utf8_lossy(&text).replace("{{v}}", &version());
        return Some(file(route, kind, "no-cache", Bytes::from(body)));
    }
    let (v, name) = path.strip_prefix("/a/")?.split_once('/')?;
    // A dev dir answers any version: a save between the page and its files must not 404.
    if dev_dir().is_none() && v != version() {
        return None;
    }
    if let Some(f) = FILES.iter().find(|f| f.name == name && dev_dir().is_some()) {
        let body = Bytes::from(read(f.web(), f.body).into_owned());
        return Some(file(name, f.kind, "no-cache", body));
    }
    let (_, kind, body) = files().find(|f| f.0 == name)?;
    let cache = "public, max-age=31536000, immutable";
    Some(file(name, kind, cache, Bytes::from_static(body)))
}

fn file(name: &str, kind: &'static str, cache: &'static str, body: Bytes) -> Reply {
    let mut r = Response::new(Full::new(body));
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    if name == "artifact.html" {
        h.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("sandbox allow-scripts; frame-ancestors 'self'"),
        );
        h.insert(
            header::X_FRAME_OPTIONS,
            HeaderValue::from_static("SAMEORIGIN"),
        );
    }
    r
}

/// On every answer of the listener.
pub(super) fn secure(h: &mut HeaderMap) {
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, CSP),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (
            HeaderName::from_static("cross-origin-opener-policy"),
            "same-origin",
        ),
        (
            HeaderName::from_static("cross-origin-resource-policy"),
            "same-origin",
        ),
    ] {
        h.entry(name).or_insert(HeaderValue::from_static(value));
    }
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt as _;

    use super::*;

    async fn text(path: &str) -> String {
        let body = get(path).expect(path).into_body().collect().await.unwrap();
        String::from_utf8(body.to_bytes().to_vec()).unwrap()
    }

    #[tokio::test]
    async fn a_dev_dir_serves_edits_under_a_new_version() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<p>{{v}}</p>").unwrap();
        std::fs::write(dir.path().join("app.js"), "one").unwrap();
        DEV.set(Some(dir.path().into())).unwrap();

        let before = text("/").await;
        assert_eq!(text("/a/any/app.js").await, "one");
        assert!(
            text("/a/any/themes.css").await.contains("--"),
            "embedded fallback"
        );

        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(dir.path().join("app.js"), "two").unwrap();
        assert_eq!(text("/a/any/app.js").await, "two");
        assert_ne!(text("/").await, before);
    }
}
