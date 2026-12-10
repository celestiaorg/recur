//! The phone page's files, embedded. `/` and the service worker are always revalidated;
//! everything else lives under a path that changes with its content.

use std::sync::OnceLock;

use bytes::Bytes;
use http_body_util::Full;
use hyper::header::{self, HeaderName, HeaderValue};
use hyper::{HeaderMap, Response};
use sha2::{Digest as _, Sha256};

use super::Reply;

/// No inline script or style, nothing from another origin, and no framing. The trusted-types
/// policy is the one place HTML the host rendered enters the document.
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
    font-src 'self'; connect-src 'self'; manifest-src 'self'; worker-src 'self'; base-uri 'none'; \
    form-action 'none'; frame-ancestors 'none'; require-trusted-types-for 'script'; \
    trusted-types recur";

const JS: &str = "text/javascript; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";

struct File {
    name: &'static str,
    kind: &'static str,
    body: &'static [u8],
}

macro_rules! icons {
    ($($name:literal)*) => {
        &[$(($name, include_str!(concat!("../../../ui/assets/icons/", $name, ".svg")))),*]
    };
}

/// The desktop's icons the page draws, by file. Their last path part names them.
const ICONS: &[(&str, &str)] = icons! {
    "app/align-left" "app/arrow-right-left" "app/arrow-up" "app/bot" "app/box" "app/check" "app/chevron-down" "app/chevron-left"
    "app/chevron-right" "app/chevrons-right" "app/chevrons-up-down" "app/circle-check"
    "app/circle-dot" "app/circle-slash" "app/copy" "app/ellipsis" "app/eye" "app/file"
    "app/feather" "app/file-diff" "app/git-branch" "app/git-commit" "app/git-compare" "app/git-merge" "app/git-merge-queued"
    "app/git-pull-request" "app/git-pull-request-closed" "app/git-pull-request-draft"
    "app/github" "app/globe" "app/grid" "app/hard-drive" "app/hat-glasses" "app/house"
    "app/inbox" "app/inbox-empty" "app/layout-list" "app/lightbulb" "app/list-todo" "app/loader"
    "app/message" "app/message-code" "app/message-question" "app/message-square" "app/monitor" "app/notebook"
    "app/notebook-pen" "app/octagon-x" "app/moon" "app/pause" "app/pencil" "app/play" "app/plug" "app/plus"
    "app/pocket-knife" "app/queue-pop-out" "app/refresh-cw" "app/search" "app/send"
    "app/server" "app/server-off" "app/settings" "app/sev-critical" "app/sev-high" "app/sev-info" "app/sev-low"
    "app/sev-medium" "app/shield" "app/split" "app/trash" "app/triangle-alert" "app/undo" "app/upload" "app/x"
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
        &[$(File { name: $name, kind: $kind, body: include_bytes!($path) }),*]
    };
}

/// Served under `/a/<version>/`.
const FILES: &[File] = files! {
    "app.css", CSS, "../../web/app.css";
    "themes.css", CSS, "../../web/themes.css";
    "app.js", JS, "../../web/app.js";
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

/// Every file under `/a/<version>/`.
fn files() -> impl Iterator<Item = (&'static str, &'static str, &'static [u8])> {
    let sprite = std::iter::once(("icons.svg", "image/svg+xml", sprite()));
    FILES.iter().map(|f| (f.name, f.kind, f.body)).chain(sprite)
}

fn version() -> &'static str {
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
    if let Some((_, kind, text)) = ROOT.iter().find(|(p, _, _)| *p == path) {
        let body = Bytes::from(text.replace("{{v}}", version()));
        return Some(file(kind, "no-cache", body));
    }
    let (v, name) = path.strip_prefix("/a/")?.split_once('/')?;
    let (_, kind, body) = files().find(|f| v == version() && f.0 == name)?;
    let cache = "public, max-age=31536000, immutable";
    Some(file(kind, cache, Bytes::from_static(body)))
}

fn file(kind: &'static str, cache: &'static str, body: Bytes) -> Reply {
    let mut r = Response::new(Full::new(body));
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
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
        h.insert(name, HeaderValue::from_static(value));
    }
}
