//! Link opening: absolute http(s) links leave the app for the OS browser, even when
//! they point at the app's own origin; relative hrefs do nothing natively.

use std::rc::Rc;

use gpui_kit::{App, Global};

/// `isExternalHttpUrl`: the normalized URL when `href` is absolute http(s).
pub fn external_http_url(href: &str) -> Option<String> {
    let raw = crate::js::trim(href);
    if raw.is_empty() {
        return None;
    }
    let u = url::Url::parse(raw).ok()?;
    matches!(u.scheme(), "http" | "https").then(|| u.to_string())
}

type Opener = Rc<dyn Fn(&str, &str, &mut App)>;

struct Open(Opener);

impl Global for Open {}

/// Has `f` open the links of text that is of a workspace: it gets the address and the workspace.
pub fn set_opener(f: impl Fn(&str, &str, &mut App) + 'static, cx: &mut App) {
    cx.set_global(Open(Rc::new(f)));
}

/// [`open_external_url`] for a link in text of `workspace`, whose `localhost` may be another
/// machine. Without one it is the workspace that is open, if any.
pub fn open_url_of(href: &str, workspace: &str, cx: &mut App) {
    let Some(url) = external_http_url(href) else {
        return;
    };
    match cx.try_global::<Open>().map(|o| Rc::clone(&o.0)) {
        Some(open) => open(&url, workspace, cx),
        None => cx.open_url(&url),
    }
}

/// `openExternalUrl`.
pub fn open_external_url(href: &str, cx: &mut App) {
    if let Some(url) = external_http_url(href) {
        cx.open_url(&url);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_absolute_http_urls_open() {
        assert_eq!(
            external_http_url(" https://x.test/a b").as_deref(),
            Some("https://x.test/a%20b")
        );
        assert_eq!(
            external_http_url("http://x.test").as_deref(),
            Some("http://x.test/")
        );
        assert!(external_http_url("/workspaces/1").is_none());
        assert!(external_http_url("javascript:alert(1)").is_none());
        assert!(external_http_url("mailto:a@b.c").is_none());
    }
}
