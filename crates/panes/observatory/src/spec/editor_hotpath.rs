//! The editor hot path: lazy grammars, the synchronous dirty path and Cmd-S, live
//! refresh versus unsaved edits, tab-switch buffers, session restore across restarts (stashes,
//! caret and scroll, the view chip), Quick Open, read retries, and stash drift warnings.

use std::collections::BTreeMap;
use std::sync::Arc;

use gpui::TestAppContext;
use parking_lot::Mutex;
use recur_domain::{FileContent, TreeEntry};
use recur_editor::view_state::EditorViewMode;
use recur_services::Error;
use recur_services::fake::{Answer, Overrides, hold};
use recur_ui::widgets::ToastKind;

use super::harness::*;

const MAIN: &str = "package main\n\nfunc main() {}\n";

fn file(path: &str, content: &str) -> FileContent {
    let mut f = super::harness::file(path, "go", content, true);
    if path.ends_with(".png") {
        f.mime = "image/png".into();
    }
    f
}

type Files = Arc<Mutex<BTreeMap<String, String>>>;

fn files(list: &[(&str, &str)]) -> Files {
    Arc::new(Mutex::new(
        list.iter()
            .map(|(p, c)| (p.to_string(), c.to_string()))
            .collect(),
    ))
}

/// `goFileResolvers` / `twoFileResolvers`: a `src/` tree over `files`, all changed, with
/// writes persisted.
fn go_files(f: &Files, opts: Overrides) -> Overrides {
    let (f1, f2, f3, f4, f5, f6) = (
        f.clone(),
        f.clone(),
        f.clone(),
        f.clone(),
        f.clone(),
        f.clone(),
    );
    let row = |name: &str, path: &str| TreeEntry {
        name: name.into(),
        path: path.into(),
        ..Default::default()
    };
    opts.list_tree(move |_, (_, _, path)| {
        Ok(match path.as_str() {
            "" => {
                let mut v = tree(&[("src", "src", true)]);
                v.extend(
                    f1.lock()
                        .keys()
                        .filter(|p| !p.contains('/'))
                        .map(|p| row(p, p)),
                );
                v
            }
            "src" => f1
                .lock()
                .keys()
                .filter(|p| p.starts_with("src/"))
                .map(|p| row(&p[4..], p))
                .collect(),
            _ => Vec::new(),
        })
    })
    .list_changed_files(move |_, _| Ok(f2.lock().keys().cloned().collect()))
    .git_status(move |_, _| {
        Ok(f3
            .lock()
            .keys()
            .map(|p| (p.clone(), "m".to_owned()))
            .collect())
    })
    .read_file(move |_, (_, _, p)| {
        let body = f4.lock().get(&p).cloned().unwrap_or_else(|| MAIN.into());
        Ok(file(&p, &body))
    })
    .file_at_base(move |_, (_, _, path)| Ok(f5.lock().get(&path).cloned().unwrap_or_default()))
    .write_file(move |_, (_, _, path, content)| {
        f6.lock().insert(path, content);
        Ok(())
    })
}

/// `openFile`: changed files open in Diff; force Code.
fn open_file(h: &mut H, path: &str) {
    h.click(&format!("obs-node:file:{path}"));
    h.wait(50);
    if h.has("view-mode:Code") && h.read(|o, _| o.view_mode) != EditorViewMode::Code {
        h.click("view-mode:Code");
    }
    assert_eq!(h.read(|o, _| o.view_mode), EditorViewMode::Code);
}

fn type_at_end(h: &mut H, text: &str) {
    h.focus_editor();
    h.keys("secondary-end");
    h.type_text(text);
}

fn dirty(h: &mut H, path: &str) -> bool {
    let p = path.to_string();
    h.read(move |o, _| o.tab_is_dirty(&p))
}

fn modified(h: &mut H) -> bool {
    h.read(|o, _| o.active_dirty())
}

#[gpui::test]
async fn grammar_loads_lazily_typing_marks_dirty_synchronously_save_clears_it(
    cx: &mut TestAppContext,
) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    open_file(&mut h, "src/main.go");
    assert!(h.editor_doc().contains("func main() {}"));
    assert!(!dirty(&mut h, "src/main.go"));
    let scope = h.read(|o, cx| o.main_editor.as_ref().map(|e| e.read(cx).context().scope));
    assert_eq!(scope.as_deref(), Some("source.go"));
    type_at_end(&mut h, " // edit");
    // Synchronous: no emit debounce needed for the dot.
    assert!(dirty(&mut h, "src/main.go"));
    assert!(modified(&mut h));
    h.keys("secondary-s");
    h.wait(100);
    assert!(!dirty(&mut h, "src/main.go"));
    assert!(h.active_tab("src/main.go"));
}

#[gpui::test]
async fn reverting_a_local_edit_clears_the_unsaved_marker(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    open_file(&mut h, "src/main.go");
    type_at_end(&mut h, "X");
    assert!(dirty(&mut h, "src/main.go"));
    h.keys("backspace");
    assert!(!dirty(&mut h, "src/main.go"));
    assert!(!modified(&mut h));
    assert!(!h.editor_doc().contains('X'));
}

#[gpui::test]
async fn crlf_on_disk_does_not_mark_the_buffer_unsaved(cx: &mut TestAppContext) {
    let opts = Overrides::default()
        .read_file(|_, (_, _, path)| Ok(file(&path, "package main\r\n\r\nfunc main() {}\r\n")));
    let mut h = mount(cx, opts, |_| {}, |_| {});
    open_file(&mut h, "src/main.go");
    assert!(h.editor_doc().contains("func main() {}"));
    assert!(!dirty(&mut h, "src/main.go"));
    assert!(!modified(&mut h));
}

#[gpui::test]
async fn the_files_explorer_shows_the_same_unsaved_dot_as_the_editor_tab(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    open_file(&mut h, "src/main.go");
    assert!(!h.has("obs-unsaved:src/main.go"));
    type_at_end(&mut h, " // edit");
    assert!(h.has("obs-unsaved:src/main.go"));
    h.keys("secondary-s");
    h.wait(100);
    assert!(!h.has("obs-unsaved:src/main.go"));
}

#[gpui::test]
async fn save_writes_the_live_buffer_even_when_typed_inside_the_debounce_window(
    cx: &mut TestAppContext,
) {
    let writes = Calls::default();
    let w2 = writes.clone();
    let opts = Overrides::default().write_file(move |_, (p, ws, path, content)| {
        push(&w2, &[&p, &ws, &path, &content]);
        Ok(())
    });
    let mut h = mount(cx, opts, |_| {}, |_| {});
    open_file(&mut h, "src/main.go");
    h.focus_editor();
    h.keys("secondary-end");
    h.cx.simulate_input("X");
    h.keys("secondary-s");
    h.wait(100);
    assert!(!dirty(&mut h, "src/main.go"));
    let w = writes.lock().clone();
    assert_eq!(w.len(), 1);
    assert!(w[0][3].contains('X'));
}

fn live_content() -> (Arc<Mutex<String>>, Overrides) {
    let content = Arc::new(Mutex::new(MAIN.to_string()));
    let c = content.clone();
    let opts = Overrides::default()
        .read_file(move |_, (_, _, path)| Ok(file(&path, &c.lock())))
        .file_at_base(|_, _| Ok(MAIN.into()));
    (content, opts)
}

#[gpui::test]
async fn an_external_on_disk_change_refreshes_a_clean_buffer(cx: &mut TestAppContext) {
    let (content, opts) = live_content();
    let mut h = mount(cx, opts, |_| {}, |_| {});
    open_file(&mut h, "src/main.go");
    *content.lock() = "package main\n\nfunc main() { AGENT_EDIT }\n".into();
    h.fs_changed();
    h.wait(100);
    assert!(h.editor_doc().contains("AGENT_EDIT"));
}

#[gpui::test]
async fn a_moved_merge_base_refreshes_the_gutter_and_diff_base(cx: &mut TestAppContext) {
    let base = Arc::new(Mutex::new("package merged\n".to_string()));
    let b = base.clone();
    let opts = Overrides::default()
        .read_file(|_, (_, _, path)| Ok(file(&path, MAIN)))
        .file_at_base(move |_, _| Ok(b.lock().clone()));
    let mut h = mount(cx, opts, |_| {}, |_| {});
    h.click("obs-node:file:src/main.go");
    h.wait(100);
    assert_eq!(h.read(|o, _| o.view_mode), EditorViewMode::Diff);
    let bases = |h: &mut H| {
        h.read(|o, _| {
            let cached = o.base_doc_cache.iter().find(|(p, _)| p == "src/main.go");
            (o.base_doc.clone(), cached.map(|(_, b)| b.clone()))
        })
    };
    let merged = "package merged\n".to_string();
    assert_eq!(bases(&mut h), (merged.clone(), Some(merged)));
    *base.lock() = MAIN.into();
    h.fs_changed();
    h.wait(100);
    assert_eq!(bases(&mut h), (MAIN.to_string(), Some(MAIN.to_string())));
}

fn merge_doc(h: &mut H) -> String {
    h.read(|o, cx| {
        o.merge_editor
            .as_ref()
            .map(|(_, e)| e.read(cx).peek_doc())
            .unwrap_or_default()
    })
}

#[gpui::test]
async fn diff_rehydrates_when_a_deleted_file_comes_back_on_disk(cx: &mut TestAppContext) {
    let status = Arc::new(Mutex::new(statuses(&[("src/gone.go", "d")])));
    let content: Arc<Mutex<Option<String>>> = Arc::default();
    let (s1, s2, c1, c2) = (
        status.clone(),
        status.clone(),
        content.clone(),
        content.clone(),
    );
    let opts = Overrides::default()
        .list_tree(move |_, (_, _, path)| {
            Ok(match path.as_str() {
                "" => tree(&[("src", "src", true)]),
                "src" if c1.lock().is_some() => tree(&[("gone.go", "src/gone.go", false)]),
                _ => Vec::new(),
            })
        })
        .list_changed_files(|_, _| Ok(strings(&["src/gone.go"])))
        .git_status(move |_, _| Ok(s1.lock().clone()))
        .working_status(move |_, _| Ok(s2.lock().clone()))
        .file_at_base(|_, _| Ok(MAIN.into()))
        .read_file(move |_, (_, _, path)| match c2.lock().clone() {
            None => Err(Error::new("src/gone.go: no such file or directory")),
            Some(c) => Ok(file(&path, &c)),
        });
    let mut h = mount(cx, opts, |_| {}, |_| {});
    h.click("obs-node:file:src/gone.go");
    h.wait(100);
    assert_eq!(h.read(|o, _| o.view_mode), EditorViewMode::Diff);
    assert!(h.read(|o, _| o.merge_editor.is_some()));
    *content.lock() = Some("package main\n\nfunc main() { RESTORED }\n".into());
    *status.lock() = statuses(&[("src/gone.go", "m")]);
    h.fs_changed();
    h.wait(200);
    assert!(merge_doc(&mut h).contains("RESTORED"));
}

#[gpui::test]
async fn an_external_on_disk_change_refreshes_a_clean_diff_buffer(cx: &mut TestAppContext) {
    let (content, opts) = live_content();
    let mut h = mount(cx, opts, |_| {}, |_| {});
    h.click("obs-node:file:src/main.go");
    h.wait(100);
    assert_eq!(h.read(|o, _| o.view_mode), EditorViewMode::Diff);
    assert!(merge_doc(&mut h).contains("func main() {}"));
    *content.lock() = "package main\n\nfunc main() { AGENT_EDIT }\n".into();
    h.fs_changed();
    h.wait(100);
    assert!(merge_doc(&mut h).contains("AGENT_EDIT"));
}

#[gpui::test]
async fn an_external_on_disk_change_must_not_clobber_unsaved_local_edits(cx: &mut TestAppContext) {
    let (content, opts) = live_content();
    let mut h = mount(cx, opts, |_| {}, |_| {});
    open_file(&mut h, "src/main.go");
    type_at_end(&mut h, "LOCAL");
    *content.lock() = "package main\n\nfunc main() { AGENT_EDIT }\n".into();
    h.fs_changed();
    h.wait(1200);
    let doc = h.editor_doc();
    assert!(
        doc.contains("LOCAL") && !doc.contains("AGENT_EDIT"),
        "{doc:?}"
    );
}

fn two() -> Files {
    files(&[("src/main.go", MAIN), ("src/other.go", "package other\n")])
}

fn click_tab(h: &mut H, path: &str) {
    let p = path.to_string();
    h.update(move |o, window, cx| o.open_path(crate::OpenRequest::new(p), window, cx).detach());
    h.wait(50);
    if h.has("view-mode:Code") && h.read(|o, _| o.view_mode) != EditorViewMode::Code {
        h.click("view-mode:Code");
    }
}

#[gpui::test]
async fn tab_switch_restores_the_saved_buffer(cx: &mut TestAppContext) {
    let f = two();
    let mut h = mount(cx, go_files(&f, Overrides::default()), |_| {}, |_| {});
    open_file(&mut h, "src/main.go");
    type_at_end(&mut h, "KEEPME");
    h.keys("secondary-s");
    h.wait(100);
    assert!(!dirty(&mut h, "src/main.go"));
    open_file(&mut h, "src/other.go");
    assert!(h.editor_doc().contains("package other"));
    click_tab(&mut h, "src/main.go");
    assert!(h.editor_doc().contains("KEEPME"));
}

#[gpui::test]
async fn unsaved_edits_survive_a_tab_switch_without_discarding(cx: &mut TestAppContext) {
    let f = two();
    let mut h = mount(cx, go_files(&f, Overrides::default()), |_| {}, |_| {});
    open_file(&mut h, "src/main.go");
    type_at_end(&mut h, "KEEPME");
    assert!(dirty(&mut h, "src/main.go"));
    open_file(&mut h, "src/other.go");
    let doc = h.editor_doc();
    assert!(doc.contains("package other") && !doc.contains("KEEPME"));
    assert!(dirty(&mut h, "src/main.go"));
    click_tab(&mut h, "src/main.go");
    assert!(h.editor_doc().contains("KEEPME"));
    assert!(dirty(&mut h, "src/main.go"));
}

/// Quit after the debounced session patch lands, then remount in `restarted` over the same
/// files and session store.
fn restart<'a>(h: H, restarted: &'a mut TestAppContext, f: &Files, store: &SessionStore) -> H<'a> {
    let mut h = h;
    h.wait(600);
    h.quit();
    let mut h = mount(
        restarted,
        store.install(go_files(f, Overrides::default())),
        |_| {},
        |_| {},
    );
    h.wait(200);
    h
}

#[gpui::test]
async fn unsaved_edits_survive_an_app_restart(
    cx: &mut TestAppContext,
    restarted: &mut TestAppContext,
) {
    let f = two();
    let store = SessionStore::default();
    let mut h = mount(
        cx,
        store.install(go_files(&f, Overrides::default())),
        |_| {},
        |_| {},
    );
    open_file(&mut h, "src/main.go");
    type_at_end(&mut h, "KEEPME");
    assert!(dirty(&mut h, "src/main.go"));
    let mut h = restart(h, restarted, &f, &store);
    if h.read(|o, _| o.view_mode) != EditorViewMode::Code {
        h.click("view-mode:Code");
    }
    assert!(h.editor_doc().contains("KEEPME"));
    assert!(dirty(&mut h, "src/main.go"));
}

#[gpui::test]
async fn caret_and_scroll_survive_an_app_restart(
    cx: &mut TestAppContext,
    restarted: &mut TestAppContext,
) {
    let long: String = (1..=80).map(|i| format!("// line {i}\n")).collect();
    let f = files(&[("src/main.go", &long)]);
    let store = SessionStore::default();
    let mut h = mount(
        cx,
        store.install(go_files(&f, Overrides::default())),
        |_| {},
        |_| {},
    );
    open_file(&mut h, "src/main.go");
    h.focus_editor();
    // Document end: ⌘↓ is CodeMirror's macOS binding, Ctrl+End elsewhere.
    h.keys(if cfg!(target_os = "macos") {
        "cmd-down"
    } else {
        "ctrl-end"
    });
    let line = h.read(|o, _| o.cursor_line);
    assert!(line == 80 || line == 81, "{line}");
    let top = h.read(|o, cx| {
        o.main_editor
            .as_ref()
            .map_or(0., |e| e.read(cx).scroll_top())
    });
    assert!(top > 0.);
    let mut h = restart(h, restarted, &f, &store);
    assert_eq!(h.read(|o, _| o.view_mode), EditorViewMode::Code);
    let line = h.read(|o, _| o.cursor_line);
    assert!(line == 80 || line == 81, "{line}");
    let top = h.read(|o, cx| {
        o.main_editor
            .as_ref()
            .map_or(0., |e| e.read(cx).scroll_top())
    });
    assert!(top > 0.);
}

#[gpui::test]
async fn the_code_chip_survives_an_app_restart(
    cx: &mut TestAppContext,
    restarted: &mut TestAppContext,
) {
    let f = files(&[("src/main.go", MAIN)]);
    let store = SessionStore::default();
    let mut h = mount(
        cx,
        store.install(go_files(&f, Overrides::default())),
        |_| {},
        |_| {},
    );
    open_file(&mut h, "src/main.go");
    let mut h = restart(h, restarted, &f, &store);
    assert_eq!(h.read(|o, _| o.view_mode), EditorViewMode::Code);
    assert!(h.read(|o, _| o.main_editor.is_some()));
}

#[gpui::test]
async fn the_diff_chip_survives_an_app_restart(
    cx: &mut TestAppContext,
    restarted: &mut TestAppContext,
) {
    let f = files(&[("src/main.go", MAIN)]);
    let store = SessionStore::default();
    let mut h = mount(
        cx,
        store.install(go_files(&f, Overrides::default())),
        |_| {},
        |_| {},
    );
    h.click("obs-node:file:src/main.go");
    h.wait(100);
    assert_eq!(h.read(|o, _| o.view_mode), EditorViewMode::Diff);
    let mut h = restart(h, restarted, &f, &store);
    assert_eq!(h.read(|o, _| o.view_mode), EditorViewMode::Diff);
    assert!(h.read(|o, _| o.merge_editor.is_some()));
}

#[gpui::test]
async fn the_diff_chip_survives_restart_when_git_status_lags_the_session(
    cx: &mut TestAppContext,
    restarted: &mut TestAppContext,
) {
    let f = files(&[("src/main.go", MAIN)]);
    let store = SessionStore::default();
    let mut h = mount(
        cx,
        store.install(go_files(&f, Overrides::default())),
        |_| {},
        |_| {},
    );
    h.click("obs-node:file:src/main.go");
    h.wait(100);
    assert_eq!(h.read(|o, _| o.view_mode), EditorViewMode::Diff);
    h.wait(600);
    h.quit();
    // GitStatus answers late after the restart.
    let (answer, release) = hold();
    let slot = Arc::new(Mutex::new(Some(answer)));
    let opts = store
        .install(go_files(&f, Overrides::default()))
        .git_status(move |_, _| -> Answer<recur_services::Result<_>> {
            slot.lock()
                .take()
                .unwrap_or_else(|| Ok(statuses(&[("src/main.go", "m")])).into())
        });
    let mut h = mount(restarted, opts, |_| {}, |_| {});
    h.wait(200);
    assert_eq!(h.read(|o, _| o.view_mode), EditorViewMode::Diff);
    release.send(Ok(statuses(&[("src/main.go", "m")])));
    h.wait(700);
    assert_eq!(h.read(|o, _| o.view_mode), EditorViewMode::Diff);
    assert!(h.read(|o, _| o.merge_editor.is_some()));
}

#[gpui::test]
async fn the_preview_chip_survives_an_app_restart(
    cx: &mut TestAppContext,
    restarted: &mut TestAppContext,
) {
    let f = files(&[("README.md", "# Hello\n\nWorld\n")]);
    let store = SessionStore::default();
    let opts = |o: Overrides| go_files(&f, o).file_at_base(|_, _| Ok("# Hello\n".into()));
    let mut h = mount(
        cx,
        store.install(opts(Overrides::default())),
        |_| {},
        |_| {},
    );
    h.click("obs-node:file:README.md");
    h.wait(50);
    h.click("view-mode:Preview");
    assert_eq!(h.read(|o, _| o.view_mode), EditorViewMode::Preview);
    assert!(h.read(|o, _| o.file_preview.is_some()));
    h.wait(600);
    h.quit();
    let mut h = mount(
        restarted,
        store.install(opts(Overrides::default())),
        |_| {},
        |_| {},
    );
    h.wait(200);
    assert_eq!(h.read(|o, _| o.view_mode), EditorViewMode::Preview);
    assert!(h.read(|o, _| o.file_preview.is_some()));
}

#[gpui::test]
async fn quick_open_filters_the_file_index(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    h.keys("secondary-p");
    assert!(h.has("quick-open"));
    h.type_text("main");
    h.wait(100);
    assert!(h.has("qo-row:0"));
    h.type_text("zzzzz");
    h.wait(100);
    assert!(!h.has("qo-row:0"));
}

/// Quick Open covers the whole window like the palettes, and nothing under it takes the
/// pointer: a press on a panel toggle under the scrim only closes it.
#[gpui::test]
async fn quick_open_covers_the_window_and_blocks_the_page(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    let toggle = h.bounds("panel-toggle:search").expect("toggle").center();
    let before = h.read(|o, _| o.right_kind);
    h.keys("secondary-p");
    let back = h.bounds("qo-back").expect("scrim");
    let viewport = h.cx.update(|window, _| window.viewport_size());
    assert_eq!(back.size, viewport);
    h.cx.simulate_mouse_move(toggle, None, gpui::Modifiers::none());
    h.cx.simulate_click(toggle, gpui::Modifiers::none());
    h.wait(50);
    assert!(!h.has("quick-open"));
    assert_eq!(h.read(|o, _| o.right_kind), before);
}

#[gpui::test]
async fn search_toggles_turn_on_and_the_panel_keeps_rendering(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    h.click("panel-toggle:search");
    h.click("search-opt:search-case");
    h.click("search-opt:search-regex");
    assert!(h.read(|o, _| o.search_case && o.search_regex));
    assert!(h.has("search-opt:search-case"));
    assert!(h.has("search-opt:search-regex"));
}

#[gpui::test]
async fn search_builds_only_the_hits_near_the_viewport(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    h.click("panel-toggle:search");
    h.update(|o, _, cx| {
        o.hits = (0..400)
            .map(|i| recur_domain::SearchHit {
                path: format!("src/f{}.go", i / 10),
                line: i % 10 + 1,
                preview: "fmt.Println()".into(),
                ..Default::default()
            })
            .collect();
        cx.notify();
    });
    h.wait(50);
    assert!(h.has("obs-hit:0"));
    assert!(!h.has("obs-hit:399"));
}

#[gpui::test]
async fn quick_open_hydrates_the_picked_file_without_a_read_failed_toast(cx: &mut TestAppContext) {
    let f = two();
    let f2 = f.clone();
    let opts = go_files(&f, Overrides::default())
        .list_files(move |_, _| Ok(f2.lock().keys().cloned().collect()));
    let mut h = mount(cx, opts, |_| {}, |_| {});
    // Opening a file must not steal the side panel.
    h.click("panel-toggle:search");
    assert_eq!(
        h.read(|o, _| o.right_kind),
        recur_view_core::prefs::CodePanelKey::Search
    );
    h.keys("secondary-p");
    h.type_text("other");
    h.wait(100);
    h.keys("enter");
    h.wait(100);
    assert!(!h.has("quick-open"));
    assert!(h.active_tab("src/other.go"));
    h.click("view-mode:Code");
    assert!(h.editor_doc().contains("package other"));
    assert_eq!(
        h.read(|o, _| o.right_kind),
        recur_view_core::prefs::CodePanelKey::Search
    );
    assert!(!h.has_toast(ToastKind::Error, "Read failed"));
}

#[gpui::test]
async fn quick_open_scrolls_the_explorer_to_the_selected_file_when_files_is_showing(
    cx: &mut TestAppContext,
) {
    let mut list = vec![("src/main.go".to_string(), MAIN.to_string())];
    for i in 0..40 {
        list.push((format!("src/f{i:02}.go"), format!("package f{i}\n")));
    }
    let f: Files = Arc::new(Mutex::new(list.into_iter().collect()));
    let f2 = f.clone();
    let opts = go_files(&f, Overrides::default())
        .list_files(move |_, _| Ok(f2.lock().keys().cloned().collect()));
    let mut h = mount(cx, opts, |_| {}, |_| {});
    assert_eq!(
        h.read(|o, _| o.right_kind),
        recur_view_core::prefs::CodePanelKey::Files
    );
    let last = "src/f39.go";
    let visible = |h: &mut H| {
        let pane = h.bounds("obs-files");
        let row = h.bounds(&format!("obs-node:file:{last}"));
        match (pane, row) {
            (Some(p), Some(r)) => {
                r.top() >= p.top() - gpui::px(1.) && r.bottom() <= p.bottom() + gpui::px(1.)
            }
            _ => false,
        }
    };
    assert!(!visible(&mut h));
    for _ in 0..2 {
        h.keys("secondary-p");
        h.type_text("f39");
        h.wait(100);
        h.keys("enter");
        h.wait(100);
        assert_eq!(h.read(|o, _| o.tree_path.clone()), last);
        assert!(visible(&mut h));
        // Re-picking the already-open file still scrolls.
        h.update(|o, _, _| {
            o.files_scroll
                .set_offset(gpui::point(gpui::px(0.), gpui::px(0.)))
        });
        assert!(!visible(&mut h));
    }
}

#[gpui::test]
async fn a_single_keystroke_reaches_diff_after_the_emit_debounce(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    open_file(&mut h, "src/main.go");
    type_at_end(&mut h, "X");
    assert!(dirty(&mut h, "src/main.go"));
    h.wait(200);
    h.click("view-mode:Diff");
    assert!(merge_doc(&mut h).contains('X'));
}

#[gpui::test]
async fn reverting_a_restored_stash_clears_the_unsaved_marker(cx: &mut TestAppContext) {
    let f = two();
    let mut h = mount(cx, go_files(&f, Overrides::default()), |_| {}, |_| {});
    open_file(&mut h, "src/main.go");
    type_at_end(&mut h, "X");
    assert!(dirty(&mut h, "src/main.go"));
    open_file(&mut h, "src/other.go");
    assert!(dirty(&mut h, "src/main.go"));
    click_tab(&mut h, "src/main.go");
    assert!(h.editor_doc().contains('X'));
    h.focus_editor();
    h.keys("secondary-end");
    h.keys("backspace");
    assert!(!dirty(&mut h, "src/main.go"));
    assert!(!modified(&mut h));
}

#[gpui::test]
async fn closing_the_last_tab_does_not_restore_it_after_restart(
    cx: &mut TestAppContext,
    restarted: &mut TestAppContext,
) {
    let f = files(&[("src/main.go", MAIN)]);
    let store = SessionStore::default();
    let mut h = mount(
        cx,
        store.install(go_files(&f, Overrides::default())),
        |_| {},
        |_| {},
    );
    open_file(&mut h, "src/main.go");
    h.click("tab-close:file-tab:src/main.go");
    assert!(!h.has_tab("src/main.go"));
    let mut h = restart(h, restarted, &f, &store);
    assert!(!h.has_tab("src/main.go"));
    assert!(h.read(|o, _| o.editor_path.is_empty()));
}

#[gpui::test]
async fn re_clicking_a_file_retries_after_a_failed_read(cx: &mut TestAppContext) {
    let reads = Arc::new(Mutex::new(0));
    let r = reads.clone();
    let opts = Overrides::default().read_file(move |_, (_, _, path)| {
        let mut n = r.lock();
        *n += 1;
        if *n == 1 {
            return Err(Error::new("binary or non-UTF-8 file"));
        }
        Ok(file(&path, "package main\n\nfunc main() { RETRY_OK }\n"))
    });
    let mut h = mount(cx, opts, |_| {}, |_| {});
    h.click("obs-node:file:src/main.go");
    h.wait(100);
    assert!(h.has_toast(ToastKind::Error, "Read failed"));
    // Code stays disabled; Diff mounts against the base, not a stuck overlay.
    assert!(h.read(|o, _| o.file.is_none()));
    assert!(h.read(|o, _| o.merge_editor.is_some()));
    assert!(!h.has("obs-load-overlay"));
    h.click("obs-node:file:src/main.go");
    h.wait(100);
    h.click("view-mode:Code");
    assert!(h.editor_doc().contains("RETRY_OK"));
}

#[gpui::test]
async fn restoring_a_stash_warns_when_disk_changed_while_the_tab_was_away(cx: &mut TestAppContext) {
    let f = two();
    let mut h = mount(cx, go_files(&f, Overrides::default()), |_| {}, |_| {});
    open_file(&mut h, "src/main.go");
    type_at_end(&mut h, "KEEPME");
    open_file(&mut h, "src/other.go");
    f.lock().insert(
        "src/main.go".into(),
        "package main\n\nfunc main() { AGENT_EDIT }\n".into(),
    );
    click_tab(&mut h, "src/main.go");
    assert!(h.has_toast(ToastKind::Info, "changed on disk"));
    let doc = h.editor_doc();
    assert!(doc.contains("KEEPME") && !doc.contains("AGENT_EDIT"));
    h.focus_editor();
    h.keys("secondary-end");
    for _ in 0.."KEEPME".len() {
        h.keys("backspace");
    }
    // Back to the stash-time disk text, but disk moved on.
    assert!(dirty(&mut h, "src/main.go"));
    assert!(modified(&mut h));
}

/// `src/main.go` with unsaved edits while an agent rewrites it on disk.
fn dirty_with_agent_edit<'a>(cx: &'a mut TestAppContext, f: &Files) -> H<'a> {
    let mut h = mount(cx, go_files(f, Overrides::default()), |_| {}, |_| {});
    open_file(&mut h, "src/main.go");
    type_at_end(&mut h, "KEEPME");
    h.wait(600);
    f.lock().insert(
        "src/main.go".into(),
        "package main\n\nfunc main() { AGENT_EDIT }\n".into(),
    );
    h
}

fn answer_prompt(h: &mut H, button: &str) {
    h.cx.pending_prompt().expect("a confirm");
    h.cx.simulate_prompt_answer(button);
    h.wait(600);
}

fn close_and_discard(h: &mut H, path: &str) {
    h.update(|o, window, cx| o.close_tabs(vec![path.to_string()], window, cx));
    answer_prompt(h, "Discard");
}

fn assert_shows_disk(h: &mut H) {
    let doc = h.editor_doc();
    assert!(
        doc.contains("AGENT_EDIT") && !doc.contains("KEEPME"),
        "{doc}"
    );
    assert!(!dirty(h, "src/main.go"));
    assert!(!h.read(|o, _| o.dirty()));
}

#[gpui::test]
async fn reload_replaces_unsaved_edits_with_the_disk_text(cx: &mut TestAppContext) {
    let f = two();
    let mut h = dirty_with_agent_edit(cx, &f);
    h.click("crumb:reload");
    answer_prompt(&mut h, "Cancel");
    assert!(h.editor_doc().contains("KEEPME"));
    assert!(dirty(&mut h, "src/main.go"));
    h.click("crumb:reload");
    answer_prompt(&mut h, "Reload");
    assert_shows_disk(&mut h);
    // A later edit and tab switch start from the disk text.
    type_at_end(&mut h, "AGAIN");
    open_file(&mut h, "src/other.go");
    click_tab(&mut h, "src/main.go");
    let doc = h.editor_doc();
    assert!(doc.contains("AGENT_EDIT") && doc.contains("AGAIN"), "{doc}");
}

#[gpui::test]
async fn reloading_the_split_pane_replaces_unsaved_edits_in_both_panes(cx: &mut TestAppContext) {
    let f = two();
    let mut h = mount(cx, go_files(&f, Overrides::default()), |_| {}, |_| {});
    open_file(&mut h, "src/main.go");
    type_at_end(&mut h, "KEEPME");
    h.wait(600);
    h.update(|o, window, cx| {
        o.split_open = true;
        o.open_in_split(
            "src/main.go",
            0,
            0,
            crate::obs::ExplorerReveal::Reveal,
            false,
            0,
            0,
            window,
            cx,
        )
        .detach();
    });
    h.wait(600);
    assert!(h.split_doc().contains("KEEPME"));
    f.lock().insert(
        "src/main.go".into(),
        "package main\n\nfunc main() { AGENT_EDIT }\n".into(),
    );
    h.update(|o, window, cx| o.reload_from_disk(window, cx));
    answer_prompt(&mut h, "Reload");
    let doc = h.split_doc();
    assert!(
        doc.contains("AGENT_EDIT") && !doc.contains("KEEPME"),
        "{doc}"
    );
    assert!(!h.read(|o, _| o.split_dirty()));
    assert_shows_disk(&mut h);
}

#[gpui::test]
async fn reopening_a_discarded_tab_shows_the_disk_text(cx: &mut TestAppContext) {
    let f = two();
    let mut h = dirty_with_agent_edit(cx, &f);
    close_and_discard(&mut h, "src/main.go");
    assert!(!h.has_tab("src/main.go"));
    open_file(&mut h, "src/main.go");
    h.wait(600);
    assert_shows_disk(&mut h);
}

#[gpui::test]
async fn reopening_a_discarded_background_tab_shows_the_disk_text(cx: &mut TestAppContext) {
    let f = two();
    let mut h = dirty_with_agent_edit(cx, &f);
    open_file(&mut h, "src/other.go");
    close_and_discard(&mut h, "src/main.go");
    open_file(&mut h, "src/main.go");
    h.wait(600);
    assert_shows_disk(&mut h);
}

/// An image tab unmounts the editor, which parks its tabs process-wide.
#[gpui::test]
async fn reopening_a_discarded_parked_tab_shows_the_disk_text(cx: &mut TestAppContext) {
    let f = two();
    f.lock().insert("src/logo.png".into(), String::new());
    let mut h = dirty_with_agent_edit(cx, &f);
    h.click("obs-node:file:src/logo.png");
    h.wait(600);
    assert!(h.read(|o, _| o.main_editor.is_none()));
    close_and_discard(&mut h, "src/main.go");
    open_file(&mut h, "src/main.go");
    h.wait(600);
    assert_shows_disk(&mut h);
}

#[gpui::test]
async fn restoring_a_stash_after_a_restart_warns_when_disk_moved_meanwhile(
    cx: &mut TestAppContext,
    restarted: &mut TestAppContext,
) {
    let f = two();
    let store = SessionStore::default();
    let mut h = mount(
        cx,
        store.install(go_files(&f, Overrides::default())),
        |_| {},
        |_| {},
    );
    open_file(&mut h, "src/main.go");
    type_at_end(&mut h, "KEEPME");
    h.wait(600);
    h.quit();
    f.lock().insert(
        "src/main.go".into(),
        "package main\n\nfunc main() { AGENT_EDIT }\n".into(),
    );
    let mut h = mount(
        restarted,
        store.install(go_files(&f, Overrides::default())),
        |_| {},
        |_| {},
    );
    h.wait(200);
    assert!(h.has_toast(ToastKind::Info, "changed on disk"));
    if h.read(|o, _| o.view_mode) != EditorViewMode::Code {
        h.click("view-mode:Code");
    }
    let doc = h.editor_doc();
    assert!(doc.contains("KEEPME") && !doc.contains("AGENT_EDIT"));
    assert!(dirty(&mut h, "src/main.go"));
}

#[gpui::test]
async fn opening_a_restored_stash_in_the_split_pane_warns_when_disk_moved(
    cx: &mut TestAppContext,
    restarted: &mut TestAppContext,
) {
    let f = two();
    let store = SessionStore::default();
    let mut h = mount(
        cx,
        store.install(go_files(&f, Overrides::default())),
        |_| {},
        |_| {},
    );
    open_file(&mut h, "src/other.go");
    type_at_end(&mut h, "OTHER");
    open_file(&mut h, "src/main.go");
    type_at_end(&mut h, "KEEPME");
    h.wait(600);
    h.quit();
    f.lock().insert(
        "src/other.go".into(),
        "package other\n\nfunc Other() { AGENT_EDIT }\n".into(),
    );
    let mut h = mount(
        restarted,
        store.install(go_files(&f, Overrides::default())),
        |_| {},
        |_| {},
    );
    h.wait(200);
    assert!(h.has_tab("src/other.go"));
    if h.read(|o, _| o.view_mode) != EditorViewMode::Code {
        h.click("view-mode:Code");
    }
    h.focus_editor();
    h.keys("secondary-\\");
    assert!(h.read(|o, _| o.split_open));
    h.click("obs-editor-pane:split");
    click_tab(&mut h, "src/other.go");
    assert!(h.has_toast(ToastKind::Info, "changed on disk"));
    let doc = h.split_doc();
    assert!(
        doc.contains("OTHER") && !doc.contains("AGENT_EDIT"),
        "{doc:?}"
    );
}

/// The preview does not intercept ⌘F when an editor owns the event:
/// with the preview in the main pane and the same file's code in the split, ⌘F from the split
/// editor opens the editor's search and leaves the preview's find bar closed.
#[gpui::test]
async fn cmd_f_in_the_split_editor_stays_out_of_the_preview_find(cx: &mut TestAppContext) {
    let f = files(&[("README.md", "# Hello\n\nneedle\n")]);
    let mut h = mount(cx, go_files(&f, Overrides::default()), |_| {}, |_| {});
    h.click("obs-node:file:README.md");
    h.wait(50);
    if h.read(|o, _| o.view_mode) != EditorViewMode::Code {
        h.click("view-mode:Code");
    }
    h.click("crumb:split");
    assert!(h.read(|o, _| o.split_open));
    h.click("view-mode:Preview");
    assert!(h.read(|o, _| o.file_preview.is_some()));
    let split = h.read(|o, _| o.split_editor.clone()).expect("split editor");
    h.update(|_, window, cx| {
        let f = gpui_kit::Focusable::focus_handle(split.read(cx), cx);
        window.focus(&f, cx);
    });
    h.keys("secondary-f");
    let (editor_find, preview_find) = h.read(|o, cx| {
        (
            o.split_editor
                .as_ref()
                .is_some_and(|e| e.read(cx).is_search_open()),
            o.file_preview
                .as_ref()
                .is_some_and(|(_, p)| p.read(cx).is_search_open()),
        )
    });
    assert!(editor_find);
    assert!(!preview_find);
}

/// ⌘L with text selected in the markdown preview mentions the file where that text sits in
/// the source, as the same selection in the editor would.
#[gpui::test]
async fn cmd_l_in_the_markdown_preview_mentions_the_selected_source(cx: &mut TestAppContext) {
    let f = files(&[(
        "README.md",
        "# Hello\n\nintro\n\n```rust\nrustup\n```\n\n- Run tests\n- Read docs\n",
    )]);
    let mut h = mount(cx, go_files(&f, Overrides::default()), |_| {}, |_| {});
    h.click("obs-node:file:README.md");
    h.wait(50);
    if h.read(|o, _| o.view_mode) != EditorViewMode::Preview {
        h.click("view-mode:Preview");
    }
    h.wait(50);
    let mention = |h: &mut H| {
        h.keys("secondary-l");
        h.wait(50);
        let ev = h.events.borrow_mut().drain(..).find_map(|e| match e {
            crate::obs::ObservatoryEvent::AddEditorMention {
                path,
                start_line,
                end_line,
                start_col,
                end_col,
            } => Some((path, start_line, end_line, start_col, end_col)),
            _ => None,
        });
        ev.expect("mention")
    };
    h.dblclick("md-pre-content");
    assert_eq!(mention(&mut h), ("README.md".into(), 6, 6, 0, 0));
    let read = h.update(|o, window, cx| {
        let (_, fp) = o.file_preview.as_ref()?;
        fp.read(cx).test_text_bounds("Read", window, cx)
    });
    h.dblclick_at(read.expect("list item").center());
    assert_eq!(mention(&mut h), ("README.md".into(), 10, 10, 3, 6));
    h.click("md-pre-content");
    h.keys("secondary-a");
    assert_eq!(mention(&mut h), ("README.md".into(), 1, 10, 3, 11));
}
