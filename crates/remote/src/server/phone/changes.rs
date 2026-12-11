//! Changed files and their diffs, read only. A diff is asked for by a path, which must be one of
//! the files the same source lists: nothing here opens a path a phone names.

use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};

use recur_domain::{DiffLine, FileDiff};
use recur_engine::prs::ops::visible_diff_text;
use recur_services::Services;
use recur_textmate::{
    Grammar, GrammarInfo, StateStack, TmCatalog, paint_for_meta, parse_theme_json, utf16_len,
};
use serde_json::{Value, json};

use super::{Result, blocking, clip};
use crate::protocol::{Args, CallError, ErrorCode};

const MAX_FILES: usize = 1000;
const MAX_LINES: usize = 400;
/// Further lines are read on the desktop.
const MAX_TOTAL: usize = 20_000;
const MAX_LINE: usize = 2000;
/// As the desktop's diff: the first 500 code lines are colored, and no longer line.
const MAX_HIGHLIGHT_LINES: usize = 500;
const MAX_HIGHLIGHT_BYTES: usize = 20_000;
/// The desktop's default editor theme for a dark and a light page (`SyncName::EditorTheme`).
const THEMES: [&str; 2] = ["recur", "paper"];

struct Source {
    files: Vec<FileDiff>,
    truncated: bool,
    base: String,
    uncommitted: BTreeSet<String>,
}

/// A pull request's files, a turn's, or a workspace's against its base.
async fn source(s: &Services, args: &Args, whole: bool) -> Result<Source> {
    let (pr, ws, message) = (
        args.str("pr_id"),
        args.str("workspace_id"),
        args.str("message_id"),
    );
    let plain = |files: Option<Vec<FileDiff>>| Source {
        files: files.unwrap_or_default(),
        truncated: false,
        base: String::new(),
        uncommitted: BTreeSet::new(),
    };
    if !pr.is_empty() {
        return Ok(plain(Some(s.prs.get_pr_files(pr).await?)));
    }
    if !message.is_empty() {
        let turn = s
            .workspaces
            .workspace_chat_turn_diff(ws, args.str("code"), message)
            .await?;
        return Ok(plain(turn.files));
    }
    let w = s.workspaces.get_workspace(ws).await?;
    let against_base = s.code.diff_vs_base(&w.project_id, ws);
    let (all, working) = if whole && !w.is_main {
        let (a, b) = tokio::try_join!(against_base, s.code.diff_working(&w.project_id, ws))?;
        (a, b.files)
    } else {
        (against_base.await?, None)
    };
    Ok(Source {
        files: all.files.unwrap_or_default(),
        truncated: all.truncated,
        base: if w.is_main {
            String::new()
        } else {
            w.base_branch
        },
        uncommitted: working.into_iter().flatten().map(|f| f.path).collect(),
    })
}

pub(super) async fn list(s: &Services, args: &Args) -> Result<Value> {
    let src = source(s, args, true).await?;
    blocking(move || {
        let (add, del) = src
            .files
            .iter()
            .fold((0, 0), |(a, d), f| (a + f.diff.add, d + f.diff.del));
        json!({
            "base": src.base,
            "truncated": src.truncated || src.files.len() > MAX_FILES,
            "total": src.files.len(),
            "diff": { "add": add, "del": del },
            "files": src.files.iter().take(MAX_FILES).map(|f| json!({
                "path": f.path,
                "old": f.old_path,
                "status": f.status,
                "diff": f.diff,
                "uncommitted": src.uncommitted.contains(&f.path),
            })).collect::<Vec<_>>(),
        })
    })
    .await
}

pub(super) async fn diff(s: &Services, mut args: Args) -> Result<Value> {
    let from: usize = args.take::<Option<usize>>("from")?.unwrap_or(0);
    let path = args.str("path").to_owned();
    let mut src = source(s, &args, false).await?;
    let at = src
        .files
        .iter()
        .take(MAX_FILES)
        .position(|f| f.path == path);
    let Some(at) = at else {
        return Err(CallError::new(
            ErrorCode::Denied,
            "this file is not one of the changed files",
        ));
    };
    let file = src.files.swap_remove(at);
    let hl = highlighter(s, &path, args.str("scheme") == "light").await;
    blocking(move || page(&file, from, hl.as_ref())).await
}

/// What the desktop's diff colors a file with: its grammar and the theme's colors.
#[derive(Clone)]
struct Hl {
    grammar: Arc<Grammar>,
    colors: Arc<Vec<String>>,
    pane: String,
}

/// Every grammar's description and text, and the two themes' texts.
type Bundles = (Vec<(GrammarInfo, Option<String>)>, [Option<String>; 2]);

// simplify: read once per process, so bundles changed while the host runs color diffs after a
// restart. Re-read on the bundles' change event when that matters.
static BUNDLES: tokio::sync::OnceCell<Arc<Bundles>> = tokio::sync::OnceCell::const_new();

async fn highlighter(s: &Services, path: &str, light: bool) -> Option<Hl> {
    let bundles = BUNDLES
        .get_or_try_init(|| async {
            let infos = s.bundle.list_grammars().await?;
            let texts = futures::future::join_all(
                infos.iter().map(|g| s.bundle.read_grammar(&g.scope_name)),
            )
            .await;
            let grammars = infos
                .iter()
                .zip(texts)
                .filter_map(|(g, text)| {
                    let info = serde_json::from_value(serde_json::to_value(g).ok()?).ok()?;
                    Some((info, text.ok()))
                })
                .collect();
            let (dark, light) = tokio::join!(
                s.bundle.read_theme(THEMES[0]),
                s.bundle.read_theme(THEMES[1])
            );
            Ok::<_, recur_services::Error>(Arc::new((grammars, [dark.ok(), light.ok()])))
        })
        .await
        .ok()?
        .clone();
    let path = path.to_owned();
    blocking(move || pick(&bundles, &path, light))
        .await
        .ok()
        .flatten()
}

/// By light scheme and grammar scope; `None` where there is none to color with.
type Compiled = HashMap<(bool, String), Option<Hl>>;

/// The file's grammar under the scheme's theme, compiled once per grammar and theme.
fn pick(bundles: &Bundles, path: &str, light: bool) -> Option<Hl> {
    static CACHE: OnceLock<Mutex<Compiled>> = OnceLock::new();
    let mut catalog = TmCatalog::new();
    for (info, text) in &bundles.0 {
        let text = text.clone();
        catalog.add_grammar(info.clone(), Rc::new(move || text.clone()));
    }
    let scope = catalog.resolve_scope_for_path(path, None)?;
    let cache = CACHE.get_or_init(Default::default);
    let key = (light, scope);
    if let Some(hit) = cache.lock().ok()?.get(&key) {
        return hit.clone();
    }
    let theme = bundles.1[usize::from(light)].as_deref()?;
    catalog.set_active_theme(Rc::new(
        parse_theme_json(theme, THEMES[usize::from(light)]).ok()?,
    ));
    let hl = catalog.load_grammar(&key.1).then(|| {
        Some(Hl {
            grammar: catalog.engine().grammar(&key.1)?,
            colors: Arc::new(catalog.color_map().to_vec()),
            pane: catalog.active_pane_background(&key.1),
        })
    });
    let hl = hl.flatten();
    cache.lock().ok()?.insert(key, hl.clone());
    hl
}

/// Each line's `[length in UTF-16 units, color index, font style]` runs, as the desktop's diff
/// paints them: deletions carry the old side's grammar state, additions the new side's, context
/// both, and a hunk restarts them.
fn paint(hl: &Hl, lines: &[DiffLine]) -> Vec<Option<Vec<[u32; 3]>>> {
    let (mut old, mut new): (Option<StateStack>, Option<StateStack>) = (None, None);
    let mut code = 0;
    lines
        .iter()
        .map(|l| {
            let stack = match l.r#type.as_str() {
                "hunk" => {
                    (old, new) = (None, None);
                    return None;
                }
                "del" => &mut old,
                "add" | "ctx" => &mut new,
                _ => return None,
            };
            code += 1;
            let text = visible_diff_text(&l.code_html);
            if code > MAX_HIGHLIGHT_LINES || text.is_empty() || text.len() > MAX_HIGHLIGHT_BYTES {
                return None;
            }
            let r = hl.grammar.tokenize_line2(&text, stack.as_ref()).ok()?;
            *stack = Some(r.rule_stack);
            if l.r#type == "ctx" {
                old = new.clone();
            }
            let mut runs: Vec<[u32; 3]> = Vec::new();
            for (k, pair) in r.tokens.as_chunks::<2>().0.iter().enumerate() {
                let start = (pair[0] as usize).min(text.len());
                let end = r.tokens.get(2 * k + 2).map_or(text.len(), |&e| e as usize);
                let piece = text.get(start..end.clamp(start, text.len()))?;
                let p = paint_for_meta(pair[1], false, &hl.colors, &[], &hl.pane);
                let (color, style) = (p.foreground.unwrap_or(0), p.font_style);
                let len = utf16_len(piece) as u32;
                match runs.last_mut() {
                    Some(last) if (last[1], last[2]) == (color, style) => last[0] += len,
                    _ if len == 0 => {}
                    _ => runs.push([len, color, style]),
                }
            }
            Some(runs)
        })
        .collect()
}

fn page(f: &FileDiff, from: usize, hl: Option<&Hl>) -> Value {
    let lines = f.lines.as_deref().unwrap_or_default();
    let shown = lines.len().min(MAX_TOTAL);
    let from = from.min(shown);
    let to = shown.min(from + MAX_LINES);
    let mut out: Vec<Value> = lines[from..to].iter().map(line).collect();
    let mut colors = None;
    if let Some(hl) = hl.filter(|_| from < MAX_HIGHLIGHT_LINES) {
        for (o, runs) in out
            .iter_mut()
            .zip(paint(hl, &lines[..to]).into_iter().skip(from))
        {
            if let Some(runs) = runs.filter(|r| !r.is_empty()) {
                o["h"] = json!(runs);
            }
        }
        colors = Some(&hl.colors);
    }
    json!({
        "path": f.path,
        "total": shown,
        "binary": f.lines.is_none() && f.status != "r",
        "cut": lines.len() > MAX_TOTAL,
        "lines": out,
        "colors": colors,
    })
}

fn line(l: &DiffLine) -> Value {
    let text = visible_diff_text(clip(&l.code_html, 8 * MAX_LINE));
    let mut out = json!({ "t": l.r#type, "s": clip(&text, MAX_LINE) });
    if text.len() > MAX_LINE {
        out["cut"] = json!(true);
    }
    for (k, v) in [("o", &l.old), ("n", &l.new)] {
        if !v.is_empty() {
            out[k] = json!(clip(v, 12));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_diff_comes_in_pieces_and_as_text() {
        let line = |n: usize| DiffLine {
            new: n.to_string(),
            r#type: "add".into(),
            code_html: format!("<b>{n}</b> &lt;img&gt; {}", "x".repeat(3000)),
            ..Default::default()
        };
        let f = FileDiff {
            lines: Some((0..1000).map(line).collect()),
            ..Default::default()
        };
        let p = page(&f, 800, None);
        assert_eq!(p["total"], 1000);
        assert_eq!(p["lines"].as_array().unwrap().len(), 200);
        let first = &p["lines"][0];
        assert!(first["s"].as_str().unwrap().starts_with("800 <img> x"));
        assert_eq!((&first["cut"], &first["n"]), (&json!(true), &json!("800")));
        assert_eq!(page(&f, 5000, None)["lines"], json!([]));
    }

    #[test]
    fn a_diff_is_colored_as_the_desktop_colors_it() {
        let mut e = recur_textmate::TmEngine::new();
        let theme = parse_theme_json(
            r##"{"name":"t","tokenColors":[
                {"settings":{"foreground":"#d4d4d4","background":"#1e1e1e"}},
                {"scope":"keyword","settings":{"foreground":"#c586c0","fontStyle":"bold"}},
                {"scope":"comment","settings":{"foreground":"#6a9955"}}
            ]}"##,
            "t",
        )
        .expect("theme");
        let colors = e.set_theme(theme.raw_theme);
        e.register_grammar(
            "source.t",
            r#"{"scopeName":"source.t","patterns":[
                {"begin":"/\\*","end":"\\*/","name":"comment.block.t"},
                {"match":"\\bfn\\b","name":"keyword.control.t"}
            ]}"#,
            "t.json",
            &[],
        );
        assert!(matches!(e.ensure_grammar("source.t"), Ok(true)));
        let hl = Hl {
            grammar: e.grammar("source.t").expect("compiled"),
            colors: Arc::new(colors),
            pane: "#1e1e1e".into(),
        };
        let line = |t: &str, code: &str| DiffLine {
            r#type: t.into(),
            code_html: code.into(),
            ..Default::default()
        };
        let lines = [
            line("ctx", "/* é"),
            line("add", "fn */ fn"),
            line("hunk", "@@"),
            line("del", "*/ fn"),
        ];
        let runs = paint(&hl, &lines);
        let color = |c: u32| hl.colors[c as usize].to_ascii_lowercase();
        let first = runs[0].as_ref().expect("colored");
        assert_eq!((first[0][0], color(first[0][1]).as_str()), (4, "#6a9955"));
        // The comment the context line opened goes on in the added line, then a bold keyword.
        let second = runs[1].as_ref().expect("colored");
        assert_eq!(color(second[0][1]), "#6a9955");
        assert_eq!((color(second[2][1]).as_str(), second[2][2]), ("#c586c0", 2));
        assert!(runs[2].is_none());
        // A hunk starts the grammar over: `*/` is no comment's end.
        let last = runs[3].as_ref().expect("colored");
        assert_ne!(color(last[0][1]), "#6a9955");
    }
}
