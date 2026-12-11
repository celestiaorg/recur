//! Markdown and other untrusted HTML for the phone page, rendered here so the page never parses
//! either. Stricter than `recur_content::markdown`: raw HTML shows as its source, only `data:`
//! images load, and no class, id or style survives.

use std::sync::OnceLock;

use comrak::arena_tree::NodeEdge;
use comrak::nodes::NodeValue;
use comrak::{Arena, Options};

/// Longer text is shown as it is.
const MAX_MARKDOWN: usize = 512 * 1024;
/// The sanitizer's time is quadratic in how deep elements nest.
const MAX_DEPTH: usize = 100;
const MAX_HTML: usize = 64 * 1024;

fn sanitizer() -> &'static ammonia::Builder<'static> {
    static B: OnceLock<ammonia::Builder<'static>> = OnceLock::new();
    B.get_or_init(|| {
        let mut b = ammonia::Builder::empty();
        b.tags(
            [
                "a",
                "blockquote",
                "br",
                "code",
                "del",
                "em",
                "h1",
                "h2",
                "h3",
                "h4",
                "h5",
                "h6",
                "hr",
                "img",
                "input",
                "li",
                "ol",
                "p",
                "pre",
                "strong",
                "table",
                "tbody",
                "td",
                "th",
                "thead",
                "tr",
                "ul",
            ]
            .into(),
        )
        .clean_content_tags(["script", "style", "svg", "math"].into())
        .generic_attributes([].into())
        .tag_attributes(
            [
                ("a", ["href"].into()),
                ("img", ["src", "alt"].into()),
                ("input", ["type", "checked", "disabled"].into()),
                ("ol", ["start"].into()),
                ("td", ["align"].into()),
                ("th", ["align"].into()),
            ]
            .into(),
        )
        .url_schemes(["http", "https", "mailto", "data"].into())
        .url_relative(ammonia::UrlRelative::Deny)
        .link_rel(Some("noopener noreferrer"))
        .set_tag_attribute_value("a", "target", "_blank")
        .set_tag_attribute_value("input", "type", "checkbox")
        .set_tag_attribute_value("input", "disabled", "")
        .attribute_filter(|tag, attr, value| {
            let keep = match (tag, attr) {
                (_, "href") => !starts_with(value, "data:"),
                (_, "src") => data_image(value),
                _ => true,
            };
            keep.then(|| value.into())
        });
        b
    })
}

fn starts_with(url: &str, prefix: &str) -> bool {
    url.trim_start()
        .get(..prefix.len())
        .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
}

fn data_image(url: &str) -> bool {
    ["png", "jpeg", "gif", "webp"]
        .iter()
        .any(|kind| starts_with(url, &format!("data:image/{kind};")))
}

/// GitHub-flavored markdown as sanitized HTML.
pub(crate) fn render(src: &str) -> String {
    if src.len() > MAX_MARKDOWN {
        return plain(src);
    }
    let mut o = Options::default();
    o.extension.strikethrough = true;
    o.extension.table = true;
    o.extension.autolink = true;
    o.extension.tasklist = true;
    o.render.hardbreaks = true;
    o.render.escape = true;
    let arena = Arena::new();
    let root = comrak::parse_document(&arena, src, &o);
    let mut depth = 0;
    for edge in root.traverse() {
        let node = match edge {
            NodeEdge::Start(node) => node,
            NodeEdge::End(_) => {
                depth -= 1;
                continue;
            }
        };
        depth += 1;
        if depth > MAX_DEPTH {
            return plain(src);
        }
        let mut data = node.data_mut();
        if let NodeValue::Image(link) = &data.value
            && !data_image(&link.url)
        {
            let link = link.clone();
            data.value = NodeValue::Link(link);
        }
    }
    let mut html = String::new();
    let _ = comrak::format_html(root, &o, &mut html);
    sanitizer().clean(&html).to_string()
}

/// Text as it is, escaped.
pub(crate) fn plain(src: &str) -> String {
    format!("<pre>{}</pre>", ammonia::clean_text(src))
}

/// The HTML the host itself writes into titles and PR comments, down to the same allowlist.
pub(crate) fn sanitize(html: &str) -> String {
    if html.len() > MAX_HTML {
        return plain(html);
    }
    sanitizer().clean(html).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_github_flavored_markdown() {
        let html = render("# T\n\n- [x] done\n\n| a |\n|--|\n| `b` |\n\n~~c~~ *d*\nnext");
        for want in [
            "<h1>T</h1>",
            "checkbox",
            "<td><code>b</code></td>",
            "<del>c</del>",
            "<em>d</em><br>",
        ] {
            assert!(html.contains(want), "{want}: {html}");
        }
        assert_eq!(
            render("[x](https://a.test/)"),
            "<p><a href=\"https://a.test/\" target=\"_blank\" rel=\"noopener noreferrer\">x</a></p>\n"
        );
    }

    #[test]
    fn images_load_only_from_data() {
        let img = "data:image/png;base64,iVBORw0KGgo=";
        assert!(render(&format!("![a]({img})")).contains(&format!("src=\"{img}\"")));
        for src in [
            "https://tracker.test/p.png",
            "/assets/x.png",
            "data:image/svg+xml;base64,PHN2Zz4=",
            "data:text/html;base64,PHN2Zz4=",
        ] {
            let html = render(&format!("![alt text]({src})"));
            assert!(!html.contains("<img"), "{src}: {html}");
            assert!(html.contains("alt text"), "{html}");
        }
        assert!(!sanitize("<img src=\"https://t.test/x.png\">").contains("src"));
    }

    const HOSTILE: &[&str] = &[
        "<script>alert(1)</script>",
        "<img src=x onerror=alert(1)>",
        "<svg onload=alert(1)><script>alert(1)</script></svg>",
        "<math><mtext><table><mglyph><style><!--</style><img title=\"--&gt;&lt;img src=1 onerror=alert(1)&gt;\">",
        "<iframe srcdoc=\"<script>alert(1)</script>\"></iframe>",
        "<a href=\"javascript:alert(1)\">x</a>",
        "<a href=\" java\nscript:alert(1)\">x</a>",
        "<base href=\"https://evil.test/\">",
        "<form action=https://evil.test><button>x</button></form>",
        "<meta http-equiv=refresh content=\"0;url=https://evil.test\">",
        "<p style=\"position:fixed;inset:0\" id=app class=toast onclick=alert(1)>x</p>",
        "<noscript><p title=\"</noscript><img src=x onerror=alert(1)>\">",
        "<template><img src=x onerror=alert(1)></template>",
        "<details open ontoggle=alert(1)>x</details>",
        "[x](javascript:alert(1))",
        "[x](JaVaScRiPt&colon;alert(1))",
        "[x](&#106;avascript:alert(1))",
        "[x](data:text/html,<script>alert(1)</script>)",
        "[x](vbscript:x)",
        "[x](//evil.test)",
        "[x](\"onmouseover=alert(1))",
        "![x](x\"onerror=\"alert(1))",
        "![](javascript:alert(1))",
        "<https://evil.test/\"onmouseover=alert(1)>",
        "```\"><script>alert(1)</script>\n</code></pre><script>alert(1)</script>\n```",
        "`</code><script>alert(1)</script>`",
        "| <script>alert(1)</script> |\n|--|\n| <img src=x onerror=alert(1)> |",
        "[a]: javascript:alert(1)\n\n[a]",
    ];

    /// Every tag left in `html` and its attributes are on the allowlist.
    fn assert_inert(src: &str, html: &str) {
        let lower = html.to_lowercase();
        for part in lower.split('<').skip(1) {
            let tag = part.split('>').next().unwrap();
            let name = tag
                .trim_start_matches('/')
                .split([' ', '\n'])
                .next()
                .unwrap();
            assert!(
                !matches!(
                    name,
                    "script"
                        | "style"
                        | "svg"
                        | "math"
                        | "iframe"
                        | "base"
                        | "form"
                        | "button"
                        | "meta"
                        | "template"
                        | "noscript"
                        | "details"
                        | "object"
                        | "embed"
                        | "link"
                        | "textarea"
                        | "select"
                ),
                "{src}: {html}"
            );
            for bad in [
                " on",
                " style=",
                " class=",
                " id=",
                "javascript:",
                "vbscript:",
                "srcdoc",
            ] {
                // Text inside a quoted URL is percent-encoded, so a space is an attribute.
                assert!(!tag.contains(bad), "{bad} in {src}: {html}");
            }
            assert!(
                !tag.contains("href=\"data:") && !tag.contains("href=\"//"),
                "{html}"
            );
        }
    }

    #[test]
    fn hostile_input_is_inert() {
        for src in HOSTILE {
            assert_inert(src, &render(src));
            assert_inert(src, &sanitize(src));
            assert_inert(src, &plain(src));
        }
    }

    #[test]
    fn raw_html_shows_as_its_source() {
        assert!(render("Vec<T> and <b>x</b>").contains("&lt;b&gt;x&lt;/b&gt;"));
    }

    #[test]
    fn pathological_input_returns() {
        let start = std::time::Instant::now();
        for src in [">", "> ", "[", "*a", "<ul>", "<blockquote>"] {
            let src = src.repeat(500_000 / src.len());
            render(&src);
            sanitize(&src);
        }
        sanitize(&"<ul>".repeat(MAX_HTML / 4));
        assert!(start.elapsed().as_secs() < 10, "{:?}", start.elapsed());
    }
}
