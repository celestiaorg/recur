//! Where rendered markdown text sits in its source: blocks carry comrak's `data-sourcepos`,
//! and a block's text maps back into that span character by character.

use std::ops::Range;

/// A `data-sourcepos` span: the 1-based (line, byte column) of its first and last bytes.
pub type SourcePos = ((usize, usize), (usize, usize));

/// A source selection as the editor's `MentionSelection` reports one: 1-based lines, and the
/// 1-based UTF-16 columns of its first and last characters unless it covers whole lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceSelection {
    pub start_line: usize,
    pub end_line: usize,
    pub cols: Option<(usize, usize)>,
}

/// `data-sourcepos="l:c-l:c"`.
pub fn parse(attr: &str) -> Option<SourcePos> {
    let (a, b) = attr.split_once('-')?;
    let at = |p: &str| {
        let (l, c) = p.split_once(':')?;
        Some((l.parse().ok()?, c.parse().ok()?))
    };
    Some((at(a)?, at(b)?))
}

fn offset(src: &str, (line, col): (usize, usize)) -> usize {
    let start = match line {
        0 | 1 => 0,
        n => src
            .match_indices('\n')
            .nth(n - 2)
            .map_or(src.len(), |(i, _)| i + 1),
    };
    src.floor_char_boundary((start + col.saturating_sub(1)).min(src.len()))
}

/// The entity at the start of `s` (`&name;`, `&#n;`, `&#xh;`), decoded, and its length.
fn entity(s: &str) -> Option<(String, usize)> {
    let (semi, _) = s.char_indices().take(34).find(|&(_, c)| c == ';')?;
    let name = &s[1..semi];
    let decoded = if let Some(num) = name.strip_prefix('#') {
        let n = match num.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => num.parse().ok()?,
        };
        char::from_u32(n)
            .filter(|&c| c != '\0')
            .unwrap_or('\u{fffd}')
            .to_string()
    } else {
        let &(a, b) = html5ever::data::NAMED_ENTITIES.get(&s[1..=semi])?;
        [a, b]
            .into_iter()
            .filter(|&c| c != 0)
            .filter_map(char::from_u32)
            .collect()
    };
    (!decoded.is_empty()).then_some((decoded, semi + 1))
}

/// The emoji shortcode at the start of `s`, expanded, and its length.
fn shortcode(s: &str) -> Option<(String, usize)> {
    let end = s[1..].find(':')? + 1;
    let name = &s[1..end];
    let valid = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-');
    if name.is_empty() || !name.chars().all(valid) {
        return None;
    }
    Some((
        crate::emoji::emoji_for_shortcode(name)?.to_string(),
        end + 1,
    ))
}

/// The source bytes of `range` of `rendered`, a block's text drawn from `src` at `pos`. Each
/// rendered character takes the nearest source that produces it: itself, an entity or emoji
/// shortcode that decodes to it, or a fence tab drawn as spaces. Markup between is skipped;
/// a character no source produces stays where the match is.
pub fn source_range(
    src: &str,
    pos: SourcePos,
    rendered: &str,
    range: Range<usize>,
) -> Option<Range<usize>> {
    let base = offset(src, pos.0);
    let end = src.ceil_char_boundary((offset(src, pos.1) + 1).min(src.len()));
    let block = src.get(base..end)?;
    let chars: Vec<(usize, char)> = rendered.char_indices().collect();
    let (mut i, mut at, mut col) = (0, 0, 0);
    let (mut first, mut last) = (None, None);
    while let Some(&(ri, c)) = chars.get(i).filter(|(ri, _)| *ri < range.end) {
        let rest = &rendered[ri..];
        // (source offset, source length, rendered chars it produces)
        let hit = block[at..].char_indices().find_map(|(k, sc)| {
            let tail = &block[at + k..];
            let decoded = match sc {
                '&' => entity(tail),
                ':' => shortcode(tail),
                _ => None,
            };
            let decoded = decoded
                .filter(|(d, n)| rest.starts_with(d.as_str()) && !rest.starts_with(&tail[..*n]))
                .map(|(d, n)| (at + k, n, d.chars().count()));
            let tab = (sc == '\t' && c == ' ').then(|| {
                let spaces = rest.chars().take(8 - col % 8).take_while(|&x| x == ' ');
                (at + k, 1, spaces.count())
            });
            decoded
                .or(tab)
                .or_else(|| (sc == c).then_some((at + k, sc.len_utf8(), 1)))
        });
        let (k, n, m) = hit.unwrap_or((at, 0, 1));
        for &(rj, ch) in &chars[i..(i + m).min(chars.len())] {
            if rj >= range.start && rj < range.end {
                first.get_or_insert(k);
                last = Some(k + n);
            }
            col = if ch == '\n' { 0 } else { col + 1 };
        }
        i += m;
        at = k + n;
    }
    let (first, last) = (first?, last?);
    (last > first).then(|| base + first..base + last)
}

/// `range` of `src` as the editor reports a selection.
pub fn selection(src: &str, range: Range<usize>) -> SourceSelection {
    let line_start = |i: usize| src[..i].rfind('\n').map_or(0, |n| n + 1);
    let line_of = |i: usize| src[..i].matches('\n').count() + 1;
    let col = |i: usize| src[line_start(i)..i].encode_utf16().count() + 1;
    let last = src.floor_char_boundary(range.end.saturating_sub(1).max(range.start));
    let end_of_line = src[last..].find('\n').map_or(src.len(), |n| last + n);
    let whole = range.start == line_start(range.start) && range.end >= end_of_line;
    SourceSelection {
        start_line: line_of(range.start),
        end_line: line_of(last),
        cols: (!whole).then(|| (col(range.start), col(last))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pick(src: &str, pos: &str, rendered: &str, sel: &str) -> SourceSelection {
        let at = rendered.find(sel).unwrap();
        let r = source_range(src, parse(pos).unwrap(), rendered, at..at + sel.len()).unwrap();
        selection(src, r)
    }

    #[test]
    fn maps_rendered_text_past_markup() {
        let src = "# Title\n\nSome **bold** and [a link](https://x.test) here.\n";
        let pos = parse("3:1-3:48").unwrap();
        let rendered = "Some bold and a link here.";
        let r = source_range(src, pos, rendered, 5..15).unwrap();
        assert_eq!(&src[r.clone()], "bold** and [a");
        let s = selection(src, r);
        assert_eq!(
            s,
            SourceSelection {
                start_line: 3,
                end_line: 3,
                cols: Some((8, 20))
            }
        );
        let s = pick(src, "3:1-3:48", rendered, "here");
        assert_eq!(
            s,
            SourceSelection {
                start_line: 3,
                end_line: 3,
                cols: Some((44, 47))
            }
        );
    }

    #[test]
    fn decoded_entities_and_emoji_map_to_their_source() {
        let src = "Use &lt;div&gt; :rocket: then x < y\n";
        let rendered = "Use <div> 🚀 then x < y";
        let s = pick(src, "1:1-1:35", rendered, "<div>");
        assert_eq!(
            s,
            SourceSelection {
                start_line: 1,
                end_line: 1,
                cols: Some((5, 15))
            }
        );
        let s = pick(src, "1:1-1:35", rendered, "🚀 then");
        assert_eq!(
            s,
            SourceSelection {
                start_line: 1,
                end_line: 1,
                cols: Some((17, 29))
            }
        );
        let s = pick(src, "1:1-1:35", rendered, "x < y");
        assert_eq!(
            s,
            SourceSelection {
                start_line: 1,
                end_line: 1,
                cols: Some((31, 35))
            }
        );
        let src = "`&amp;` &#169; &#x1F600;\n";
        let s = pick(src, "1:1-1:24", "&amp; © 😀", "&amp; ©");
        assert_eq!(
            s,
            SourceSelection {
                start_line: 1,
                end_line: 1,
                cols: Some((2, 14))
            }
        );
    }

    #[test]
    fn fence_tabs_map_from_the_spaces_they_draw() {
        let src = "```\nif x {\n\treturn\n}\n```\n";
        let rendered = "if x {\n        return\n}";
        let s = pick(src, "1:1-5:3", rendered, "return");
        assert_eq!(
            s,
            SourceSelection {
                start_line: 3,
                end_line: 3,
                cols: Some((2, 7))
            }
        );
        let s = pick(src, "1:1-5:3", rendered, "    return");
        assert_eq!(
            s,
            SourceSelection {
                start_line: 3,
                end_line: 3,
                cols: None
            }
        );
    }

    #[test]
    fn whole_lines_drop_columns() {
        let src = "intro\n\n```\nneedle\n```\n";
        let s = pick(src, "3:1-5:3", "needle", "needle");
        assert_eq!(
            s,
            SourceSelection {
                start_line: 4,
                end_line: 4,
                cols: None
            }
        );
        let s = pick(src, "3:1-5:3", "needle", "eed");
        assert_eq!(
            s,
            SourceSelection {
                start_line: 4,
                end_line: 4,
                cols: Some((2, 4))
            }
        );
    }

    #[test]
    fn spans_lines_and_counts_utf16_columns() {
        let src = "- é one\n- two\n";
        let s = pick(src, "1:1-1:8", "é one", "one");
        assert_eq!(
            s,
            SourceSelection {
                start_line: 1,
                end_line: 1,
                cols: Some((5, 7))
            }
        );
        let src = "> first line\n> second\n";
        let s = pick(src, "1:3-2:8", "first line\nsecond", "line\nsec");
        assert_eq!(
            s,
            SourceSelection {
                start_line: 1,
                end_line: 2,
                cols: Some((9, 5))
            }
        );
    }
}
