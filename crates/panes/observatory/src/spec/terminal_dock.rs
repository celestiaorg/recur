//! The terminal dock's contract with the terminal service (adopt, restore,
//! stream and ack, park on hide, close), its tabs and keys, maximize / beside / hidden center,
//! per-workspace chrome, keep-alive across workspace switches, and the run controls. The
//! ⌃` / ⌃⇧` bindings and the ⌘R / ⌘⇧R palettes belong to the shell and the palettes; their
//! effects on the dock (the dock chrome flags, run requests) are driven here through the
//! app state they set. Xterm's DOM class collisions have no GPUI counterpart.

use std::collections::BTreeMap;
use std::sync::Arc;

use base64::Engine as _;
use gpui::TestAppContext;
use parking_lot::Mutex;
use recur_domain::RunCommand;
use recur_services::api::{TermInfo, TerminalDockChrome, WorkspacePort};
use recur_services::fake::{Overrides, Seed};
use recur_services::machines::MachineState;
use recur_services::{AppEvent, Error};

use super::harness::*;
use crate::model::FocusZone;
use crate::model::MainSurface;
use recur_view_core::prefs::{PanelKey, TerminalPlacement};

type CallLog = Arc<Mutex<Vec<(&'static str, Vec<String>)>>>;

/// Every terminal call, answered as the terminal service would.
#[derive(Clone, Default)]
struct Term {
    calls: CallLog,
    roster: Arc<Mutex<Vec<TermInfo>>>,
    restored: Arc<Mutex<Vec<TermInfo>>>,
    chrome: Arc<Mutex<BTreeMap<String, TerminalDockChrome>>>,
    /// Every chrome `set_terminal_dock_chrome` saw.
    chrome_sets: Arc<Mutex<Vec<TerminalDockChrome>>>,
    n: Arc<Mutex<u32>>,
}

fn session(id: &str, ws: &str) -> TermInfo {
    TermInfo {
        id: id.into(),
        workspace_id: ws.into(),
        cwd: "/tmp/wt".into(),
        shell: "/bin/zsh".into(),
        title: "zsh".into(),
        created_at: "2026-01-01T00:00:00Z".into(),
        ..Default::default()
    }
}

impl Term {
    fn calls(&self, name: &str) -> Vec<Vec<String>> {
        self.calls
            .lock()
            .iter()
            .filter(|(n, _)| *n == name)
            .map(|(_, a)| a.clone())
            .collect()
    }

    fn log(&self, name: &'static str, args: &[&str]) {
        let args = args.iter().map(|a| (*a).to_owned()).collect();
        self.calls.lock().push((name, args));
    }

    fn opts(&self, opts: Overrides) -> Overrides {
        let t: Vec<Term> = (0..14).map(|_| self.clone()).collect();
        let t = |i: usize| t[i].clone();
        let (t1, t2, t3, t4, t5, t6, t7) = (t(1), t(2), t(3), t(4), t(5), t(6), t(7));
        let (t8, t9, t10, t11, t12, t13) = (t(8), t(9), t(10), t(11), t(12), t(13));
        opts.list_terminals(move |_, ws| {
            t1.log("ListTerminals", &[&ws]);
            Ok(t1
                .roster
                .lock()
                .iter()
                .filter(|s| s.workspace_id == ws)
                .cloned()
                .collect())
        })
        .restore_workspace_terminals(move |_, (ws, cols, rows)| {
            t2.log(
                "RestoreWorkspaceTerminals",
                &[&ws, &cols.to_string(), &rows.to_string()],
            );
            let mut roster = t2.roster.lock();
            if roster.iter().any(|s| s.workspace_id == ws && !s.background) {
                return Ok(roster
                    .iter()
                    .filter(|s| s.workspace_id == ws)
                    .cloned()
                    .collect());
            }
            let restored = t2.restored.lock().clone();
            roster.extend(restored.clone());
            Ok(restored)
        })
        .list_terminal_dock_chrome(move |_, ()| Ok(t3.chrome.lock().values().cloned().collect()))
        .set_terminal_dock_chrome(move |_, (ws, c)| {
            t4.log("SetTerminalDockChrome", &[&ws]);
            t4.chrome_sets.lock().push(c.clone());
            let mut chrome = t4.chrome.lock();
            if !c.open
                && !c.editor_hidden
                && !c.beside
                && c.beside_pct <= 0
                && c.placement.is_empty()
            {
                chrome.remove(&ws);
            } else {
                chrome.insert(
                    ws.clone(),
                    TerminalDockChrome {
                        workspace_id: ws,
                        ..c
                    },
                );
            }
            Ok(())
        })
        .open_terminal(move |_, (ws, cols, rows)| {
            t5.log("OpenTerminal", &[&ws, &cols.to_string(), &rows.to_string()]);
            let mut n = t5.n.lock();
            *n += 1;
            let s = session(&format!("sess-{n}"), &ws);
            t5.roster.lock().push(s.clone());
            Ok(s)
        })
        .attach_terminal(move |_, id| {
            t6.log("AttachTerminal", &[&id]);
            for s in t6.roster.lock().iter_mut().filter(|s| s.id == id) {
                s.hidden = false;
            }
            Ok(base64::engine::general_purpose::STANDARD.encode("replayed-scrollback\r\n"))
        })
        .write_terminal(move |_, (id, data)| {
            t7.log("WriteTerminal", &[&id, &data]);
            Ok(())
        })
        .close_terminal(move |_, id| {
            t8.log("CloseTerminal", &[&id]);
            t8.roster.lock().retain(|s| s.id != id);
            Ok(())
        })
        .reorder_terminals(move |_, (ws, ids)| {
            let mut args = vec![ws.as_str()];
            args.extend(ids.iter().map(String::as_str));
            t9.log("ReorderTerminals", &args);
            let mut roster = t9.roster.lock();
            let (mine, others): (Vec<TermInfo>, Vec<TermInfo>) =
                roster.drain(..).partition(|s| s.workspace_id == ws);
            if ids.len() != mine.len() {
                return Err(Error::new("ReorderTerminals: not a permutation"));
            }
            *roster = others;
            for id in ids {
                if let Some(s) = mine.iter().find(|s| s.id == id) {
                    roster.push(s.clone());
                }
            }
            Ok(())
        })
        .detach_terminal(move |_, id| {
            t10.log("DetachTerminal", &[&id]);
            Ok(())
        })
        .ack_terminal(move |_, (id, n)| {
            t11.log("AckTerminal", &[&id, &n.to_string()]);
            Ok(())
        })
        .resize_terminal(move |_, (id, cols, rows)| {
            t12.log(
                "ResizeTerminal",
                &[&id, &cols.to_string(), &rows.to_string()],
            );
            Ok(())
        })
        .clear_terminal({
            let t = self.clone();
            move |_, id| {
                t.log("ClearTerminal", &[&id]);
                Ok(())
            }
        })
        .interrupt_terminal(move |_, id| {
            t13.log("InterruptTerminal", &[&id]);
            Ok(())
        })
        .hide_terminal({
            let t = self.clone();
            move |_, id| {
                t.log("HideTerminal", &[&id]);
                for s in t.roster.lock().iter_mut().filter(|s| s.id == id) {
                    s.hidden = true;
                }
                Ok(())
            }
        })
        .list_loop_agents(|_, _| Ok(Vec::new()))
    }
}

/// The Run commands the project's `project.toml` declares (`seedWithRuns`).
fn with_runs(runs: &[(&str, &str)]) -> impl FnOnce(&mut Seed) {
    let runs: Vec<RunCommand> = runs
        .iter()
        .map(|(n, c)| RunCommand {
            name: (*n).into(),
            cmd: (*c).into(),
        })
        .collect();
    move |s| {
        if let Some(p) = s.projects.iter_mut().find(|p| p.id == "storefront") {
            p.run_commands = runs;
        }
    }
}

/// The dock's own chords: ⌘ on macOS; on Linux Ctrl+Shift, since the terminal keeps Ctrl chords
/// (`dock_key`).
fn dock_chord(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("cmd-{key}")
    } else {
        format!("ctrl-shift-{key}")
    }
}

fn dock_tabs(h: &mut H) -> Vec<(String, String, bool)> {
    h.read(|o, cx| {
        o.dock
            .as_ref()
            .map(|(_, d)| {
                d.read(cx)
                    .tabs
                    .iter()
                    .map(|t| (t.id.clone(), t.title.clone(), t.exited))
                    .collect()
            })
            .unwrap_or_default()
    })
}

fn active_term(h: &mut H) -> String {
    h.read(|o, cx| {
        o.dock
            .as_ref()
            .map(|(_, d)| d.read(cx).active_id.clone())
            .unwrap_or_default()
    })
}

fn dock_open(h: &mut H) -> bool {
    h.has("term-dock")
}

fn term_lit(h: &mut H) -> bool {
    h.read(|o, _| o.focus_zone == FocusZone::Terminal)
}

fn term_out(h: &mut H, id: &str, text: &str) {
    h.event(AppEvent::Term(recur_term::Event::Data {
        id: id.into(),
        viewer: 0,
        answer: true,
        data: text.as_bytes().to_vec(),
    }));
}

fn open_dock(h: &mut H) {
    h.click("obs-term-toggle");
    h.wait(100);
    assert!(dock_open(h));
}

/// Picks `option` in the Terminal button's placement menu.
fn pick_placement(h: &mut H, option: &str) {
    open_placement_menu(h);
    h.click(&format!("sel-opt:{option}"));
    h.wait(100);
}

fn open_placement_menu(h: &mut H) {
    let shown = h.read(|o, cx| o.term_placement(cx).label());
    h.click(&format!(
        "sel:Terminal placement=Terminal placement: {shown}"
    ));
}

fn placement(h: &mut H) -> TerminalPlacement {
    h.read(|o, cx| o.term_placement(cx))
}

#[gpui::test]
async fn toggle_opens_a_shell_streams_output_and_acks_it(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    assert!(h.has("term-pane:sess-1"));
    let opens = t.calls("OpenTerminal");
    assert_eq!(opens.len(), 1);
    assert!(!t.calls("AttachTerminal").is_empty());
    // Opened at the dock's measured geometry, not a blind 80×24.
    let (cols, rows) = (
        opens[0][1].parse::<i64>().unwrap_or(0),
        opens[0][2].parse::<i64>().unwrap_or(0),
    );
    assert!(cols >= 20 && rows > 3, "{cols}×{rows}");
    term_out(&mut h, "sess-1", &"x".repeat(40 * 1024));
    h.wait(200);
    let acks = t.calls("AckTerminal");
    assert!(!acks.is_empty());
    assert_eq!(acks[0][0], "sess-1");
    assert!(acks[0][1].parse::<i64>().unwrap_or(0) >= 32 * 1024);
}

#[gpui::test]
async fn dropping_an_explorer_file_or_folder_onto_the_terminal_inserts_the_path(
    cx: &mut TestAppContext,
) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    let root = format!("/mock/worktrees/{WS}");
    for (sel, path) in [
        ("obs-node:file:src/main.go", "src/main.go"),
        ("obs-node:dir:src", "src"),
    ] {
        h.drag(sel, "term-pane:sess-1");
        let abs = format!("{root}/{path}");
        let hits = t
            .calls("WriteTerminal")
            .iter()
            .filter(|a| a.get(1).is_some_and(|s| s.trim() == abs))
            .count();
        assert_eq!(hits, 1, "{path}");
    }
}

#[gpui::test]
async fn dropping_a_review_file_row_onto_the_terminal_inserts_the_path(cx: &mut TestAppContext) {
    let t = Term::default();
    let opts = Overrides::default()
        .working_status(|_, _| Ok([("src/main.go".to_owned(), "m".to_owned())].into()))
        .diff_working(|_, _| {
            Ok(serde_json::from_value(serde_json::json!({"files": [
                {"path": "src/main.go", "status": "m", "diff": {"add": 1, "del": 0}}
            ]}))
            .unwrap())
        });
    let mut h = mount(cx, t.opts(opts), |_| {}, |_| {});
    open_dock(&mut h);
    h.click("obs-left-toggle");
    h.update(|o, _, cx| o.refresh_working_status(cx).detach());
    h.settle();
    h.click("obs-review-toggle");
    h.drag("fl-row:file:src/main.go", "term-pane:sess-1");
    let abs = format!("/mock/worktrees/{WS}/src/main.go");
    let hits = t
        .calls("WriteTerminal")
        .iter()
        .filter(|a| a.get(1).is_some_and(|s| s.trim() == abs))
        .count();
    assert_eq!(hits, 1);
}

#[gpui::test]
async fn reopening_adopts_the_running_shell_instead_of_spawning_another(cx: &mut TestAppContext) {
    let t = Term::default();
    let live = TermInfo {
        title: "npm run dev".into(),
        ..session("sess-live", WS)
    };
    t.roster.lock().push(live);
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    assert_eq!(dock_tabs(&mut h)[0].1, "npm run dev");
    assert!(t.calls("OpenTerminal").is_empty());
    // Hiding parks the view (the session stays attached); only Close kills the shell.
    h.click("term-act:hide");
    assert!(!dock_open(&mut h));
    assert!(t.calls("CloseTerminal").is_empty());
    assert!(t.calls("DetachTerminal").is_empty());
}

#[gpui::test]
async fn restart_restore_respawns_saved_tabs_instead_of_a_blank_shell(cx: &mut TestAppContext) {
    let t = Term::default();
    let a = TermInfo {
        title: "server".into(),
        ..session("sess-a", WS)
    };
    let b = TermInfo {
        cwd: "/tmp/other".into(),
        created_at: "2026-01-01T00:00:01Z".into(),
        active: true,
        ..session("sess-b", WS)
    };
    *t.restored.lock() = vec![a, b];
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    let tabs = dock_tabs(&mut h);
    assert_eq!(tabs.len(), 2);
    assert_eq!(tabs[0].1, "server");
    assert_eq!(active_term(&mut h), "sess-b");
    assert!(t.calls("OpenTerminal").is_empty());
    assert_eq!(t.calls("RestoreWorkspaceTerminals").len(), 1);
}

#[gpui::test]
async fn restart_restore_puts_saved_tabs_ahead_of_live_background_processes(
    cx: &mut TestAppContext,
) {
    let t = Term::default();
    t.roster.lock().push(TermInfo {
        title: "npm run dev".into(),
        background: true,
        ..session("sess-bg", WS)
    });
    *t.restored.lock() = vec![TermInfo {
        title: "server".into(),
        active: true,
        ..session("sess-a", WS)
    }];
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    let ids: Vec<String> = dock_tabs(&mut h).into_iter().map(|t| t.0).collect();
    assert_eq!(ids, vec!["sess-a", "sess-bg"]);
    assert_eq!(active_term(&mut h), "sess-a");
    assert!(t.calls("OpenTerminal").is_empty());
    assert_eq!(t.calls("RestoreWorkspaceTerminals").len(), 1);
}

#[gpui::test]
async fn tabs_open_switch_and_close(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    assert_eq!(dock_tabs(&mut h).len(), 1);
    h.click("term-act:new");
    h.wait(100);
    assert_eq!(dock_tabs(&mut h).len(), 2);
    assert_eq!(active_term(&mut h), "sess-2");
    // Both panes stay mounted so a background shell keeps a live screen.
    let panes = h.read(|o, cx| o.dock.as_ref().map_or(0, |(_, d)| d.read(cx).panes.len()));
    assert_eq!(panes, 2);
    h.click("tab-chip:term-tab-sess-1");
    assert_eq!(active_term(&mut h), "sess-1");
    h.click("tab-close:term-tab-sess-1");
    h.wait(100);
    assert_eq!(dock_tabs(&mut h).len(), 1);
    assert!(!t.calls("CloseTerminal").is_empty());
    // Closing the last tab closes the drawer.
    h.click("tab-close:term-tab-sess-2");
    h.wait(100);
    assert!(!dock_open(&mut h));
}

#[gpui::test]
async fn dragging_a_terminal_tab_reorders_the_strip_and_survives_remount(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    h.click("term-act:new");
    h.wait(100);
    assert_eq!(dock_tabs(&mut h)[0].0, "sess-1");
    let first = h.bounds("tab-chip:term-tab-sess-1").expect("first");
    let second = h.bounds("tab-chip:term-tab-sess-2:on").expect("second");
    h.drag_points(
        second.center(),
        gpui::point(first.left() + gpui::px(8.), first.center().y),
    );
    h.wait(100);
    assert_eq!(dock_tabs(&mut h)[0].0, "sess-2");
    let last = t
        .calls("ReorderTerminals")
        .last()
        .cloned()
        .expect("reorder");
    assert_eq!(last[1], "sess-2");
    h.click("obs-term-toggle");
    assert!(!dock_open(&mut h));
    open_dock(&mut h);
    let ids: Vec<String> = dock_tabs(&mut h).into_iter().map(|t| t.0).collect();
    assert_eq!(ids, vec!["sess-2", "sess-1"]);
}

#[gpui::test]
async fn a_click_that_drifts_a_little_still_selects_the_terminal_tab(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    h.click("term-act:new");
    h.wait(100);
    assert_eq!(active_term(&mut h), "sess-2");
    let first = h.bounds("tab-chip:term-tab-sess-1").expect("first");
    h.drag_points(
        first.center(),
        first.center() + gpui::point(gpui::px(3.), gpui::px(0.)),
    );
    assert_eq!(active_term(&mut h), "sess-1");
    assert!(t.calls("ReorderTerminals").is_empty());
}

/// A tab on its way to the chat crosses its neighbors without moving them.
#[gpui::test]
async fn dragging_a_terminal_tab_off_the_strip_keeps_the_order(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    h.click("term-act:new");
    h.wait(100);
    let first = h.bounds("tab-chip:term-tab-sess-1").expect("first");
    let second = h.bounds("tab-chip:term-tab-sess-2:on").expect("second");
    h.drag_points(
        second.center(),
        gpui::point(first.left(), first.top() - gpui::px(120.)),
    );
    h.wait(300);
    let ids: Vec<String> = dock_tabs(&mut h).into_iter().map(|t| t.0).collect();
    assert_eq!(ids, vec!["sess-1", "sess-2"]);
    assert!(t.calls("ReorderTerminals").is_empty());
}

#[gpui::test]
async fn cmd_l_in_the_terminal_adds_its_tab_not_the_open_file(cx: &mut TestAppContext) {
    use crate::obs::ObservatoryEvent;
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    h.open("src/main.go");
    open_dock(&mut h);
    h.click("term-pane:sess-1");
    h.keys(&dock_chord("l"));
    h.wait(100);
    let events = h.events.borrow();
    assert!(events.contains(&ObservatoryEvent::AddTerminalMention {
        id: "sess-1".into(),
        title: "zsh".into(),
        selection: String::new(),
    }));
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ObservatoryEvent::AddEditorMention { .. }))
    );
}

/// The selected workspace stays active behind the Terminals page: its dock leaves the page's
/// ⌘T / ⌘W alone.
#[gpui::test]
async fn tab_menu_actions_skip_the_dock_behind_the_terminals_page(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    h.click("term-pane:sess-1");
    assert!(term_lit(&mut h));
    h.state_update(|s, cx| {
        s.set_terminal_prefs(|p| p.page = true, cx);
        s.go(recur_view_core::ViewName::Terminals, None, cx);
    });
    h.event(AppEvent::MenuAction("close-tab".into()));
    h.event(AppEvent::MenuAction("new-tab".into()));
    h.wait(100);
    assert_eq!(dock_tabs(&mut h).len(), 1);
    assert!(t.calls("CloseTerminal").is_empty());
    assert_eq!(t.calls("OpenTerminal").len(), 1);
}

#[gpui::test]
async fn cmd_t_and_cmd_w_open_and_close_tabs_while_the_dock_is_focused(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    h.click("term-pane:sess-1");
    assert!(term_lit(&mut h));
    h.keys(&dock_chord("t"));
    h.wait(100);
    assert_eq!(dock_tabs(&mut h).len(), 2);
    assert_eq!(active_term(&mut h), "sess-2");
    h.keys(&dock_chord("w"));
    h.wait(100);
    assert_eq!(dock_tabs(&mut h).len(), 1);
    assert_eq!(t.calls("CloseTerminal").len(), 1);
    // Focus elsewhere: the chords leave the dock alone.
    h.focus_editor();
    h.update(|o, window, cx| window.focus(&o.main_focus, cx));
    h.keys(&dock_chord("t"));
    h.wait(100);
    assert_eq!(dock_tabs(&mut h).len(), 1);
}

#[gpui::test]
async fn cmd_f_opens_the_terminal_find_bar_while_the_dock_is_focused(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    h.click("term-pane:sess-1");
    h.keys(&dock_chord("f"));
    let open = h.read(|o, cx| o.dock.as_ref().is_some_and(|(_, d)| d.read(cx).find_open));
    assert!(open);
}

#[gpui::test]
async fn opt_cmd_arrows_rotate_through_tabs_while_the_dock_is_focused(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    h.click("term-act:new");
    h.click("term-act:new");
    h.wait(100);
    assert_eq!(dock_tabs(&mut h).len(), 3);
    assert_eq!(active_term(&mut h), "sess-3");
    h.click("term-pane:sess-3");
    h.keys("secondary-alt-left");
    assert_eq!(active_term(&mut h), "sess-2");
    h.keys("secondary-alt-left");
    assert_eq!(active_term(&mut h), "sess-1");
    h.keys("secondary-alt-left");
    assert_eq!(active_term(&mut h), "sess-3");
    h.keys("secondary-alt-right");
    assert_eq!(active_term(&mut h), "sess-1");
    h.update(|o, window, cx| window.focus(&o.main_focus, cx));
    h.keys("secondary-alt-right");
    assert_eq!(active_term(&mut h), "sess-1");
}

#[gpui::test]
async fn the_active_tab_accent_tracks_which_panel_has_focus(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    h.keys("secondary-p");
    h.type_text("main.go");
    h.wait(100);
    assert!(h.has("qo-row:0"));
    h.keys("enter");
    h.wait(100);
    assert!(h.active_tab("src/main.go"));
    assert_eq!(h.read(|o, _| o.focus_zone), FocusZone::Editor);
    open_dock(&mut h);
    h.click("term-pane:sess-1");
    assert!(term_lit(&mut h));
    h.focus_editor();
    assert_eq!(h.read(|o, _| o.focus_zone), FocusZone::Editor);
    // The explorer is part of the editor workbench.
    h.update(|o, window, cx| window.focus(&o.files_focus, cx));
    assert_eq!(h.read(|o, _| o.focus_zone), FocusZone::Editor);
}

#[gpui::test]
async fn cmd_1_2_3_focus_agent_editor_and_terminal(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    h.keys("secondary-3");
    h.wait(400);
    assert!(dock_open(&mut h));
    let focused = h.cx.update(|window, cx| {
        h.obs
            .read(cx)
            .dock
            .as_ref()
            .is_some_and(|(_, d)| d.read(cx).contains_focus(window, cx))
    });
    assert!(focused);
    assert!(term_lit(&mut h));
    h.keys("secondary-2");
    assert!(!term_lit(&mut h));
    h.events.borrow_mut().clear();
    h.keys("secondary-1");
    h.wait(100);
    assert!(h.has("obs-left"));
    assert!(
        h.events
            .borrow()
            .contains(&crate::ObservatoryEvent::FocusAgentComposer)
    );
    assert!(!term_lit(&mut h));
    // From another left panel, ⌘1 switches back to the agent.
    h.state_update(|s, cx| {
        use recur_view_core::prefs::{CodePanelKey, PanelSide};
        s.set_code_panel_side(CodePanelKey::Outline, PanelSide::Left, cx)
    });
    h.click("panel-toggle:outline");
    h.events.borrow_mut().clear();
    h.keys("secondary-1");
    h.wait(100);
    assert_eq!(
        h.read(|o, _| o.left_kind),
        recur_view_core::prefs::CodePanelKey::Maestro
    );
    assert!(
        h.events
            .borrow()
            .contains(&crate::ObservatoryEvent::FocusAgentComposer)
    );
}

#[gpui::test]
async fn an_exited_shell_keeps_its_tab_so_the_final_output_stays_readable(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    h.event(AppEvent::Term(recur_term::Event::Exit {
        id: "sess-1".into(),
        workspace_id: WS.into(),
        exit_code: 127,
    }));
    let tabs = dock_tabs(&mut h);
    assert_eq!(tabs.len(), 1);
    assert!(tabs[0].1.contains("exited (127)"), "{tabs:?}");
    assert!(tabs[0].2);
}

#[gpui::test]
async fn background_process_tabs_hide_on_close_and_stop_kills_them(cx: &mut TestAppContext) {
    let t = Term::default();
    let bg = |id: &str| TermInfo {
        title: "npm run dev".into(),
        background: true,
        started_by: "PA".into(),
        ..session(id, WS)
    };
    t.roster.lock().push(bg("sess-bg"));
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    assert_eq!(active_term(&mut h), "sess-bg");
    assert!(h.has("term-act:stop"));
    // An agent starts another one while the dock is open: it shows up without taking focus.
    t.roster.lock().push(bg("sess-bg2"));
    h.event(AppEvent::Term(recur_term::Event::Open {
        id: "sess-bg2".into(),
        workspace_id: WS.into(),
    }));
    h.wait(100);
    assert_eq!(dock_tabs(&mut h).len(), 2);
    assert_eq!(active_term(&mut h), "sess-bg");
    // Closing a live background tab only hides it; the process keeps running.
    h.click("tab-close:term-tab-sess-bg2");
    h.wait(100);
    assert_eq!(t.calls("HideTerminal"), [vec!["sess-bg2".to_string()]]);
    assert!(t.calls("CloseTerminal").is_empty());
    assert_eq!(dock_tabs(&mut h).len(), 1);
    // Stop kills it.
    h.click("term-act:stop");
    h.wait(100);
    assert_eq!(t.calls("CloseTerminal"), [vec!["sess-bg".to_string()]]);
}

#[gpui::test]
async fn hidden_background_processes_reopen_or_stop_from_the_dock(cx: &mut TestAppContext) {
    let t = Term::default();
    let bg = |id: &str| TermInfo {
        title: "npm run dev".into(),
        background: true,
        ..session(id, WS)
    };
    t.roster
        .lock()
        .extend([session("sess-1", WS), bg("sess-bg"), bg("sess-bg2")]);
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    assert!(!h.has("term-act:hidden"));
    h.click("tab-close:term-tab-sess-bg");
    h.wait(100);
    assert_eq!(dock_tabs(&mut h).len(), 2);
    h.click("term-act:hidden");
    h.wait(100);
    assert!(h.has("term-bg-row:sess-bg"));
    // Reopening re-attaches the session and focuses its tab.
    let attached = t.calls("AttachTerminal").len();
    h.click("term-bg-row:sess-bg");
    h.wait(100);
    assert_eq!(active_term(&mut h), "sess-bg");
    assert_eq!(dock_tabs(&mut h).len(), 3);
    assert!(t.calls("AttachTerminal")[attached..].contains(&vec!["sess-bg".to_string()]));
    assert!(!h.has("term-act:hidden"));
    // Stop from the list kills a hidden one.
    h.click("tab-close:term-tab-sess-bg2");
    h.wait(100);
    h.click("term-act:hidden");
    h.wait(100);
    h.click("term-bg-stop:sess-bg2");
    h.wait(100);
    assert_eq!(t.calls("CloseTerminal"), [vec!["sess-bg2".to_string()]]);
    assert!(!h.has("term-act:hidden"));
    assert_eq!(dock_tabs(&mut h).len(), 2);
}

/// Has `mini` have the workspace, with these ports.
fn on_mini(h: &mut H, ports: Vec<WorkspacePort>) -> String {
    let key = h
        .fake
        .add_machine("mini", MachineState::Connected, Seed::default());
    h.fake.machines().put(&key, WS);
    h.fake.with_seed(|s| s.ports.insert(WS.into(), ports));
    h.fake.set_machine_state(&key, MachineState::Connected);
    h.wait(100);
    key
}

#[gpui::test]
async fn a_dock_opened_before_its_machine_connects_waits_for_it(cx: &mut TestAppContext) {
    let t = Term::default();
    t.roster.lock().push(session("sess-1", WS));
    let up = Arc::new(Mutex::new(false));
    let (r, u, g) = (Arc::clone(&t.roster), Arc::clone(&up), Arc::clone(&up));
    let away = |up: &Mutex<bool>| match *up.lock() {
        true => Ok(()),
        false => Err(Error {
            message: "not connected to the host".into(),
            kind: recur_services::ErrorKind::Unreached,
        }),
    };
    let opts = t
        .opts(Overrides::default())
        .list_terminals(move |_, _| away(&u).map(|()| r.lock().clone()))
        .git_status(move |_, _| away(&g).map(|()| Default::default()));
    let mut h = mount(cx, opts, |_| {}, |_| {});
    let key = on_mini(&mut h, Vec::new());
    h.fake.set_machine_state(&key, MachineState::Connecting);
    h.wait(100);
    h.state_update(|s, cx| s.set_terminal_dock_open(WS, true, cx));
    h.wait(100);
    assert!(dock_tabs(&mut h).is_empty());
    assert!(t.calls("OpenTerminal").is_empty(), "none is started");
    assert!(h.toasts().is_empty(), "{:?}", h.toasts());

    *up.lock() = true;
    h.fake.set_machine_state(&key, MachineState::Connected);
    h.wait(100);
    assert_eq!(dock_tabs(&mut h).len(), 1);
    assert_eq!(active_term(&mut h), "sess-1");
    assert!(t.calls("OpenTerminal").is_empty());
}

fn port(port: u16, own: bool, process: &str) -> WorkspacePort {
    WorkspacePort {
        port,
        own,
        listening: !process.is_empty(),
        process: process.into(),
        url: if own {
            "http://127.0.0.1:4300/app?x=1".into()
        } else {
            String::new()
        },
    }
}

#[gpui::test]
async fn ports_of_a_workspace_elsewhere_open_here_and_stop(cx: &mut TestAppContext) {
    let t = Term::default();
    t.roster.lock().push(session("sess-1", WS));
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    assert!(!h.has("term-act:ports"), "nothing new here");
    on_mini(
        &mut h,
        vec![port(4300, true, ""), port(5173, false, "node")],
    );
    h.click("term-act:ports");
    h.wait(100);
    assert!(h.has("term-port:4300:nothing listens there yet"));
    assert!(h.has("term-port:5173:not forwarded"));
    let forwards = |h: &H| h.fake.machines().forwards.lock().clone();
    assert!(forwards(&h).is_empty(), "nobody asked yet");

    h.click("term-port-open:5173");
    h.wait(100);
    assert_eq!(h.cx.opened_url().as_deref(), Some("http://localhost:5173/"));
    assert!(h.has("term-port:5173:localhost:5173 here"));
    // Its own port may move with it, and its app's address is this computer's whatever it says.
    *h.fake.machines().forward_as.lock() = Some(Ok(50123));
    h.click("term-port-open:4300");
    h.wait(100);
    assert_eq!(
        h.cx.opened_url().as_deref(),
        Some("http://localhost:50123/app?x=1")
    );
    assert!(h.has("term-port:4300:localhost:50123 here, where 4300 is taken"));
    assert_eq!(
        forwards(&h).iter().map(|f| f.port).collect::<Vec<_>>(),
        [5173, 0]
    );

    h.click("term-port-stop:5173");
    h.wait(100);
    assert_eq!(forwards(&h).len(), 1);
    assert!(h.has("term-port:5173:not forwarded"));
    // Gone there, still here until it is stopped.
    h.fake.with_seed(|s| s.ports.clear());
    h.wait(3000);
    assert!(!h.has("term-port:5173:not forwarded"));
    assert!(h.has("term-port-stop:50123"));
}

#[gpui::test]
async fn a_projects_ports_are_forwarded_by_themselves_when_it_says_so(cx: &mut TestAppContext) {
    let t = Term::default();
    t.roster.lock().push(session("sess-1", WS));
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    on_mini(&mut h, vec![port(4300, true, "")]);
    h.click("term-act:ports");
    h.wait(100);
    h.click("term-ports-auto:false");
    h.wait(3000);
    let project = h
        .state
        .read_with(h.cx, |s, _| s.workspace(WS).unwrap().project_id.clone());
    assert_eq!(h.fake.with_seed(|s| s.forwarded.clone()), [project]);
    let ports = |h: &H| {
        let all = h.fake.machines().forwards.lock().clone();
        all.iter().map(|f| f.port).collect::<Vec<_>>()
    };
    assert!(ports(&h).is_empty(), "nothing listens yet");
    h.fake.with_seed(|s| {
        s.ports.insert(
            WS.into(),
            vec![port(4300, true, "node"), port(9229, false, "node")],
        )
    });
    h.wait(3000);
    assert_eq!(ports(&h), [0, 9229]);
    // One that is not at its own number says why.
    {
        let machines = h.fake.machines();
        let mut all = machines.forwards.lock();
        (all[1].local, all[1].reserved) = (50_300, true);
    }
    h.click("term-act:ports");
    h.click("term-act:ports");
    assert!(h.has("term-port:9229:localhost:50300 here, as 9229 is left to this computer's own"));
    // What the person stopped stays stopped.
    h.click("term-port-stop:9229");
    h.wait(6000);
    assert_eq!(ports(&h), [0]);
    h.click("term-ports-auto:true");
    assert!(h.fake.with_seed(|s| s.forwarded.is_empty()));
}

fn toasted(h: &mut H, said: &str) -> bool {
    h.cx.update(|_, cx| {
        let store = recur_ui::widgets::ToastStore::global(cx).read(cx);
        store.toasts().iter().any(|t| t.text.contains(said))
    })
}

#[gpui::test]
async fn links_to_localhost_are_the_workspaces_machines(cx: &mut TestAppContext) {
    let t = Term::default();
    t.roster.lock().push(session("sess-1", WS));
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    let open = |h: &mut H, href: &str| {
        h.state.update(h.cx, |s, cx| s.open_link(href, WS, cx));
        h.wait(100);
        h.cx.opened_url()
    };
    // Here it is this computer's.
    let here = open(&mut h, "http://localhost:5173/x");
    assert_eq!(here.as_deref(), Some("http://localhost:5173/x"));
    assert!(h.fake.machines().forwards.lock().is_empty());

    let key = on_mini(&mut h, vec![port(5173, false, "node")]);
    let web = open(&mut h, "https://example.com/");
    assert_eq!(web.as_deref(), Some("https://example.com/"));
    *h.fake.machines().forward_as.lock() = Some(Ok(50200));
    let there = open(&mut h, "http://0.0.0.0:5173/x?y#z");
    assert_eq!(there.as_deref(), Some("http://localhost:50200/x?y#z"));
    assert!(toasted(
        &mut h,
        "mini's localhost:5173 is localhost:50200 here"
    ));

    let said = "No terminal of this workspace on mini listens on port 9999.";
    *h.fake.machines().forward_as.lock() = Some(Err(said.into()));
    let refused = open(&mut h, "http://localhost:9999/");
    assert_eq!(refused, there, "nothing opens");
    assert!(toasted(&mut h, "localhost:9999 is on mini, not here."));

    h.fake
        .set_machine_state(&key, MachineState::Offline("asleep".into()));
    h.wait(100);
    assert_eq!(open(&mut h, "http://localhost:5173/"), there);
    assert!(toasted(&mut h, "mini is offline"));
}

fn obs_dock_boxes(h: &mut H) -> (gpui::Bounds<gpui::Pixels>, gpui::Bounds<gpui::Pixels>) {
    (
        h.bounds("obs").expect("obs"),
        h.bounds("term-dock").expect("dock"),
    )
}

fn near(a: gpui::Bounds<gpui::Pixels>, b: gpui::Bounds<gpui::Pixels>) -> f32 {
    f32::from((a.size.height - b.size.height).abs())
        + f32::from((a.size.width - b.size.width).abs())
        + f32::from((a.origin.y - b.origin.y).abs())
        + f32::from((a.origin.x - b.origin.x).abs())
}

#[gpui::test]
async fn ctrl_shift_backtick_maximizes_the_dock_over_the_observatory_and_back(
    cx: &mut TestAppContext,
) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    h.state_update(|s, cx| s.set_terminal_dock_open(WS, true, cx));
    h.wait(100);
    let (_, normal) = obs_dock_boxes(&mut h);
    h.state_update(|s, cx| s.set_terminal_dock_maximized(WS, true, cx));
    h.wait(400);
    assert!(h.read(|o, _| o.term_overlaying()));
    let (obs, max) = obs_dock_boxes(&mut h);
    assert!(near(obs, max) < 8., "{obs:?} {max:?}");
    assert!(max.size.height > normal.size.height);
    // The chrome stays in the tree under the overlay.
    assert!(h.has("obs-toolbar") && h.has("obs-side"));
    // The side panel's resize handle does not drag through the overlay.
    let side = h.bounds("obs-side").expect("side");
    let width = h.read(|o, cx| o.state.read(cx).panels.size(PanelKey::ObsSide));
    let edge = gpui::point(side.left() + gpui::px(1.), side.center().y);
    h.drag_points(edge, gpui::point(edge.x - gpui::px(80.), edge.y));
    assert_eq!(
        h.read(|o, cx| o.state.read(cx).panels.size(PanelKey::ObsSide)),
        width
    );
    h.state_update(|s, cx| s.set_terminal_dock_maximized(WS, false, cx));
    h.wait(400);
    assert!(!h.read(|o, _| o.term_overlaying()));
    let (_, back) = obs_dock_boxes(&mut h);
    assert!(f32::from((back.size.height - normal.size.height).abs()) < 3.);
}

#[gpui::test]
async fn the_grid_keeps_its_size_while_maximize_animates(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    h.state_update(|s, cx| s.set_terminal_dock_open(WS, true, cx));
    h.wait(100);
    let grid = |h: &mut H| {
        h.read(|o, cx| {
            let d = o.dock.as_ref().expect("dock").1.read(cx);
            d.pane(d.active_id()).expect("pane").read(cx).size()
        })
    };
    let normal = grid(&mut h);
    h.update(|_, _, cx| recur_ui::motion::thaw(cx));
    h.state_update(|s, cx| s.set_terminal_dock_maximized(WS, true, cx));
    h.wait(100);
    assert!(h.read(|o, _| o.term_max_anim.is_some()));
    assert_eq!(grid(&mut h), normal);
    h.wait(400);
    let max = grid(&mut h);
    assert!(max.1 > normal.1, "{normal:?} {max:?}");
    h.state_update(|s, cx| s.set_terminal_dock_maximized(WS, false, cx));
    h.wait(100);
    assert_eq!(grid(&mut h), max);
    h.wait(400);
    assert_eq!(grid(&mut h), normal);
}

#[gpui::test]
async fn maximize_and_restore_while_the_dock_is_beside_the_editor(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    pick_placement(&mut h, "Beside the editor");
    assert!(h.read(|o, cx| o.term_beside_layout(cx)));
    let beside = h.bounds("term-dock").expect("dock");
    h.state_update(|s, cx| s.set_terminal_dock_maximized(WS, true, cx));
    h.wait(400);
    let (obs, max) = obs_dock_boxes(&mut h);
    assert!(near(obs, max) < 8.);
    h.state_update(|s, cx| s.set_terminal_dock_maximized(WS, false, cx));
    h.wait(400);
    assert!(h.read(|o, cx| o.term_beside_layout(cx)));
    let back = h.bounds("term-dock").expect("dock");
    assert!(near(back, beside) < 8.);
}

#[gpui::test]
async fn a_hidden_center_leaves_the_terminal_a_row_under_the_chat(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    for option in [
        "Below the editor",
        "Below the chat and editor",
        "Beside the editor",
    ] {
        pick_placement(&mut h, option);
        h.click("obs-center-toggle");
        assert!(h.read(|o, cx| o.center_hidden(cx)), "{option}");
        assert!(dock_open(&mut h) && !h.has("obs-main"));
        let [dock, chat, side, obs] =
            ["term-dock", "obs-left", "obs-side", "obs"].map(|s| h.bounds(s).expect(s));
        assert_eq!((dock.left(), dock.right()), (chat.left(), chat.right()));
        assert_eq!((dock.top(), dock.bottom()), (chat.bottom(), obs.bottom()));
        assert_eq!(dock.size.height, gpui::px(dock_height(&mut h)), "{option}");
        assert_eq!(
            (side.left(), side.bottom()),
            (chat.right(), obs.bottom()),
            "the right panel keeps the whole height"
        );
        let saved = dock_height(&mut h);
        drag_top_edge(&mut h, dock);
        assert_eq!(dock_height(&mut h), saved + 100., "{option}");
        h.state_update(|s, cx| s.set_panel(PanelKey::TerminalDock, saved, cx));

        h.state_update(|s, cx| s.set_terminal_dock_maximized(WS, true, cx));
        h.wait(400);
        let (obs, max) = obs_dock_boxes(&mut h);
        assert!(near(obs, max) < 8., "{option}");
        h.state_update(|s, cx| s.set_terminal_dock_maximized(WS, false, cx));
        h.wait(400);
        assert!(near(h.bounds("term-dock").expect("dock"), dock) < 8.);

        h.click("obs-term-toggle");
        assert!(!dock_open(&mut h));
        assert!(
            h.read(|o, cx| o.center_hidden(cx)),
            "closing it leaves the center hidden"
        );
        h.click("obs-term-toggle");
        h.wait(100);
        assert!(dock_open(&mut h) && h.read(|o, cx| o.center_hidden(cx)));
        h.click("obs-center-toggle");
        assert!(h.has("obs-main") && h.has("obs-editors"));
    }
}

#[gpui::test]
async fn in_place_of_the_editor_the_terminal_hides_and_shows_with_the_center(
    cx: &mut TestAppContext,
) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    pick_placement(&mut h, "In place of the editor");
    for show in ["toggle", "button", "ctrl-backtick", "cmd-3"] {
        h.click("obs-center-toggle");
        h.wait(100);
        assert!(h.read(|o, cx| o.center_hidden(cx)), "{show}");
        assert!(!dock_open(&mut h));
        match show {
            "toggle" => h.click("obs-center-toggle"),
            "button" => h.click("obs-term-toggle"),
            "ctrl-backtick" => h.state_update(|s, cx| s.toggle_terminal_dock(WS, cx)),
            _ => h.keys("secondary-3"),
        }
        h.wait(100);
        assert!(!h.read(|o, cx| o.center_hidden(cx)), "{show}");
        assert!(h.read(|o, cx| o.term_is_center(cx)) && dock_open(&mut h));
    }
    // Nor does deleting the selected file while it is hidden give the terminal's place away.
    for path in ["src/main.go", "README.md"] {
        h.open(path);
    }
    h.click("obs-term-toggle");
    h.click("obs-center-toggle");
    h.update(|o, window, cx| o.drop_open_path("README.md", window, cx));
    h.wait(100);
    h.click("obs-center-toggle");
    h.wait(100);
    assert!(h.read(|o, cx| o.term_is_center(cx)) && dock_open(&mut h));
    // A view button reopens the center on its view, not under the terminal.
    h.click("obs-center-toggle");
    h.click("obs-review-toggle");
    assert!(h.has("obs-review-host") && !dock_open(&mut h));
}

#[gpui::test]
async fn opt_cmd_e_leaves_the_terminal_as_it_is(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    h.keys("secondary-alt-e");
    h.wait(100);
    assert!(h.read(|o, cx| o.center_hidden(cx)) && !dock_open(&mut h));
    h.keys("secondary-alt-e");
    assert!(!h.read(|o, cx| o.center_hidden(cx)));
}

#[gpui::test]
async fn a_hidden_center_survives_a_reload_with_the_terminal_closed(
    cx: &mut TestAppContext,
    restarted: &mut TestAppContext,
) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    h.click("obs-center-toggle");
    let saved = t.chrome_sets.lock().last().cloned().expect("saved");
    assert!(saved.editor_hidden && !saved.open);
    h.quit();
    let mut h = restart_mount(restarted, &t);
    h.wait(100);
    assert!(h.read(|o, cx| o.center_hidden(cx)));
    assert!(!dock_open(&mut h) && !h.has("obs-main"));
}

#[gpui::test]
async fn hiding_the_dock_clears_maximize(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    // From closed, maximize opens the dock.
    h.state_update(|s, cx| s.set_terminal_dock_maximized(WS, true, cx));
    h.wait(400);
    assert!(dock_open(&mut h));
    assert!(h.read(|o, _| o.term_overlaying()));
    h.state_update(|s, cx| s.set_terminal_dock_open(WS, false, cx));
    h.wait(400);
    assert!(!dock_open(&mut h));
    h.state_update(|s, cx| s.set_terminal_dock_open(WS, true, cx));
    h.wait(400);
    assert!(dock_open(&mut h));
    assert!(!h.read(|o, _| o.term_overlaying()));
}

#[gpui::test]
async fn dock_visibility_and_maximize_are_per_workspace(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    h.state_update(|s, cx| s.set_terminal_dock_maximized(WS, true, cx));
    h.wait(400);
    assert!(h.read(|o, _| o.term_overlaying()));
    h.switch_to(PROJECT, "LOOP-2229");
    assert!(!dock_open(&mut h));
    assert!(!h.read(|o, _| o.term_overlaying()));
    h.state_update(|s, cx| s.set_terminal_dock_open("LOOP-2229", true, cx));
    h.wait(400);
    assert!(dock_open(&mut h));
    assert!(!h.read(|o, _| o.term_overlaying()));
    h.switch_to(PROJECT, WS);
    h.wait(400);
    assert!(h.read(|o, _| o.term_overlaying()));
}

#[gpui::test]
async fn switching_workspaces_restores_the_last_focused_chrome_not_the_terminal(
    cx: &mut TestAppContext,
) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    h.keys("secondary-p");
    h.type_text("main.go");
    h.wait(100);
    h.keys("enter");
    h.wait(100);
    assert!(h.active_tab("src/main.go"));
    open_dock(&mut h);
    h.focus_editor();
    assert_eq!(h.read(|o, _| o.focus_zone), FocusZone::Editor);
    let attaches = |t: &Term| t.calls("AttachTerminal").len();
    h.switch_to(PROJECT, "LOOP-2229");
    let before = attaches(&t);
    h.switch_to(PROJECT, WS);
    h.wait(100);
    assert!(h.active_tab("src/main.go"));
    assert!(dock_open(&mut h));
    // Keep-alive: the pane came back from the park, so no new attach.
    assert_eq!(attaches(&t), before);
    assert_eq!(h.read(|o, _| o.focus_zone), FocusZone::Editor);
    let dock_focused = h.cx.update(|window, cx| {
        h.obs
            .read(cx)
            .dock
            .as_ref()
            .is_some_and(|(_, d)| d.read(cx).contains_focus(window, cx))
    });
    assert!(!dock_focused);
    h.click("term-pane:sess-1");
    assert!(term_lit(&mut h));
    h.switch_to(PROJECT, "LOOP-2229");
    h.switch_to(PROJECT, WS);
    h.wait(100);
    assert!(term_lit(&mut h));
}

/// The dock chrome store survives a restart (`ListTerminalDockChrome`).
fn restart_mount<'a>(cx: &'a mut TestAppContext, t: &Term) -> H<'a> {
    mount(cx, t.opts(Overrides::default()), |_| {}, |_| {})
}

#[gpui::test]
async fn the_dock_survives_a_reload_and_stays_out_of_the_way_when_never_opened(
    cx: &mut TestAppContext,
    restarted: &mut TestAppContext,
) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    assert!(!dock_open(&mut h));
    assert!(t.calls("OpenTerminal").is_empty());
    open_dock(&mut h);
    h.quit();
    let mut h = restart_mount(restarted, &t);
    h.wait(100);
    assert!(dock_open(&mut h));
}

#[gpui::test]
async fn maximize_survives_a_reload(cx: &mut TestAppContext, restarted: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    h.state_update(|s, cx| s.set_terminal_dock_maximized(WS, true, cx));
    h.wait(400);
    assert!(h.read(|o, _| o.term_overlaying()));
    assert!(t.chrome_sets.lock().iter().any(|c| c.maximized));
    h.quit();
    let mut h = restart_mount(restarted, &t);
    h.wait(400);
    assert!(dock_open(&mut h));
    assert!(h.read(|o, _| o.term_overlaying()));
}

#[gpui::test]
async fn beside_survives_a_reload_via_dock_chrome(
    cx: &mut TestAppContext,
    restarted: &mut TestAppContext,
) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    pick_placement(&mut h, "Beside the editor");
    assert!(h.read(|o, cx| o.term_beside_layout(cx)));
    assert!(
        t.chrome_sets
            .lock()
            .iter()
            .any(|c| c.beside && c.placement == "beside")
    );
    h.quit();
    let mut h = restart_mount(restarted, &t);
    h.wait(100);
    assert!(h.read(|o, cx| o.term_beside_layout(cx)));
    assert!(dock_open(&mut h));
}

#[gpui::test]
async fn a_beside_flag_from_before_the_placement_menu_still_puts_the_terminal_beside(
    cx: &mut TestAppContext,
) {
    let t = Term::default();
    t.chrome.lock().insert(
        WS.into(),
        TerminalDockChrome {
            workspace_id: WS.into(),
            open: true,
            beside: true,
            ..Default::default()
        },
    );
    let mut h = restart_mount(cx, &t);
    h.wait(100);
    assert_eq!(placement(&mut h), TerminalPlacement::Beside);
    assert!(h.read(|o, cx| o.term_beside_layout(cx)));
    assert!(dock_open(&mut h));
}

fn dock_height(h: &mut H) -> f32 {
    h.read(|o, cx| o.state.read(cx).panels.size(PanelKey::TerminalDock))
}

/// Drags the dock's top edge 100px up.
fn drag_top_edge(h: &mut H, dock: gpui::Bounds<gpui::Pixels>) {
    let edge = gpui::point(dock.center().x, dock.top() + gpui::px(1.));
    h.drag_points(edge, gpui::point(edge.x, edge.y - gpui::px(100.)));
}

#[gpui::test]
async fn each_placement_lays_the_dock_out_against_the_chat_the_center_and_the_right_panel(
    cx: &mut TestAppContext,
) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    let boxes = |h: &mut H| {
        ["term-dock", "obs-left", "obs-main", "obs-side"].map(|sel| h.bounds(sel).expect(sel))
    };

    let [dock, chat, main, side] = boxes(&mut h);
    assert_eq!(
        (dock.left(), dock.right(), dock.bottom()),
        (main.left(), main.right(), main.bottom()),
        "below the editor: the center column's own bottom"
    );
    assert_eq!(chat.bottom(), dock.bottom());
    assert_eq!(side.bottom(), dock.bottom());

    pick_placement(&mut h, "Below the chat and editor");
    assert!(h.read(|o, cx| o.term_full_layout(cx)));
    let [dock, chat, main, side] = boxes(&mut h);
    let obs = h.bounds("obs").expect("obs");
    assert_eq!(
        (dock.left(), dock.right(), dock.bottom()),
        (chat.left(), main.right(), obs.bottom()),
        "under the chat and the center"
    );
    assert_eq!(dock.top(), chat.bottom());
    assert_eq!(dock.top(), main.bottom());
    assert_eq!(
        (side.left(), side.bottom()),
        (dock.right(), obs.bottom()),
        "the right panel keeps the whole height beside it"
    );
    let saved = dock_height(&mut h);
    drag_top_edge(&mut h, dock);
    let tall = dock_height(&mut h);
    assert_eq!(tall, saved + 100., "its top edge resizes it");
    assert_eq!(
        h.bounds("term-dock").expect("dock").size.height,
        gpui::px(tall)
    );

    pick_placement(&mut h, "In place of the editor");
    assert!(h.read(|o, cx| o.term_is_center(cx)));
    let [dock, chat, main, side] = boxes(&mut h);
    assert_eq!(dock, main, "the center column is the terminal");
    assert_eq!((dock.left(), dock.right()), (chat.right(), side.left()));
    assert_eq!((dock.top(), dock.bottom()), (chat.top(), chat.bottom()));
    assert!(!h.has("obs-editors") && !h.has("obs-center-tabs"));
    drag_top_edge(&mut h, dock);
    assert_eq!(dock_height(&mut h), tall, "it has no height to drag");

    pick_placement(&mut h, "Beside the editor");
    assert!(h.read(|o, cx| o.term_beside_layout(cx)));
    let [dock, _, main, _] = boxes(&mut h);
    let editors = h.bounds("obs-editors").expect("editors");
    assert_eq!(
        (dock.top(), dock.bottom(), dock.right()),
        (main.top(), main.bottom(), main.right())
    );
    assert!(editors.right() <= dock.left() && editors.left() == main.left());
}

#[gpui::test]
async fn the_terminal_button_shows_and_hides_except_in_place_of_the_editor_where_it_switches(
    cx: &mut TestAppContext,
) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    for option in [
        "Below the editor",
        "Below the chat and editor",
        "Beside the editor",
    ] {
        pick_placement(&mut h, option);
        assert!(
            dock_open(&mut h),
            "{option}: choosing it shows the terminal"
        );
        h.click("obs-term-toggle");
        assert!(!dock_open(&mut h), "{option}: the button hides");
        h.click("obs-term-toggle");
        h.wait(100);
        assert!(dock_open(&mut h), "{option}: and shows");
    }

    pick_placement(&mut h, "In place of the editor");
    assert!(h.read(|o, cx| o.term_is_center(cx)));
    h.click("obs-term-toggle");
    assert!(dock_open(&mut h), "it is showing: the button does nothing");
    h.click("obs-editor-toggle");
    assert!(!dock_open(&mut h) && h.has("obs-editors"));
    h.click("obs-term-toggle");
    h.wait(100);
    assert!(dock_open(&mut h) && !h.has("obs-editors"));
    h.click("obs-review-toggle");
    assert!(!dock_open(&mut h), "the review takes the center");
    assert_eq!(h.read(|o, cx| o.main_surface(cx)), MainSurface::Review);
    // Over the review, the review's own button switches back to it.
    h.click("obs-term-toggle");
    h.wait(100);
    assert!(h.read(|o, cx| o.term_is_center(cx)));
    h.click("obs-review-toggle");
    assert!(!dock_open(&mut h));
    assert_eq!(h.read(|o, cx| o.main_surface(cx)), MainSurface::Review);
    // The plan's view takes the center from it the same way.
    super::observatory::set_plan(&mut h, true);
    {
        let view = MainSurface::Plan;
        let toggle = format!("obs-{}-toggle", view.key());
        h.click("obs-term-toggle");
        h.wait(100);
        assert!(h.read(|o, cx| o.term_is_center(cx)) && !h.has("obs-list-column"));
        h.click(&toggle);
        assert!(!dock_open(&mut h), "{view:?} takes the center");
        assert_eq!(h.read(|o, cx| o.main_surface(cx)), view);
        assert!(h.has("obs-list-column"));
        // Over the view, its own button switches back to it.
        h.click("obs-term-toggle");
        h.wait(100);
        assert!(h.read(|o, cx| o.term_is_center(cx)));
        h.click(&toggle);
        assert!(!dock_open(&mut h) && h.has("obs-list-column"));
    }
}

#[gpui::test]
async fn ctrl_backtick_in_place_of_the_editor_switches_to_the_terminal_and_back(
    cx: &mut TestAppContext,
) {
    let t = Term::default();
    let mut h = mount(
        cx,
        t.opts(Overrides::default()),
        |st| st.set("recur.terminalPlacement", "center"),
        |_| {},
    );
    h.click("obs-review-toggle");
    assert_eq!(h.read(|o, cx| o.main_surface(cx)), MainSurface::Review);
    // What ⌃` does (the shell's binding).
    h.state_update(|s, cx| s.toggle_terminal_dock(WS, cx));
    h.wait(100);
    assert!(h.read(|o, cx| o.term_is_center(cx)));
    assert!(dock_open(&mut h) && term_lit(&mut h));
    assert_eq!(h.bounds("term-dock"), h.bounds("obs-main"));
    h.state_update(|s, cx| s.toggle_terminal_dock(WS, cx));
    h.wait(100);
    assert!(!dock_open(&mut h), "back to the view it covered");
    assert_eq!(h.read(|o, cx| o.main_surface(cx)), MainSurface::Review);
    // ⌥⌘E is the same switch there, to and from the editor.
    h.keys("secondary-alt-e");
    assert_eq!(h.read(|o, cx| o.main_surface(cx)), MainSurface::Editor);
    assert!(!dock_open(&mut h));
    h.keys("secondary-alt-e");
    h.wait(100);
    assert!(h.read(|o, cx| o.term_is_center(cx)));
}

#[gpui::test]
async fn the_placement_menu_checks_the_choice_and_remembers_it_per_workspace(
    cx: &mut TestAppContext,
    restarted: &mut TestAppContext,
) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_placement_menu(&mut h);
    for p in TerminalPlacement::ALL {
        assert!(h.has(&format!("sel-opt:{}", p.label())));
    }
    assert!(
        !h.has("sel-opt:Use default"),
        "nothing to clear while it follows the default"
    );
    h.keys("escape");
    assert!(!h.has("sel-opt:Beside the editor"), "Esc dismisses it");
    open_placement_menu(&mut h);
    h.click("obs-main");
    assert!(
        !h.has("sel-opt:Beside the editor"),
        "and so does a press outside"
    );
    assert_eq!(placement(&mut h), TerminalPlacement::Below);
    assert!(!dock_open(&mut h));

    pick_placement(&mut h, "Below the chat and editor");
    assert!(dock_open(&mut h) && h.read(|o, cx| o.term_full_layout(cx)));
    assert!(h.has("sel:Terminal placement=Terminal placement: Below the chat and editor"));
    let checked = h.read(|o, cx| {
        let (menu, _) = o.term_place_menu.as_ref().expect("menu");
        menu.read(cx).value().to_string()
    });
    assert_eq!(checked, "full");
    assert_eq!(
        t.chrome_sets.lock().last().map(|c| c.placement.clone()),
        Some("full".into())
    );

    h.switch_to(PROJECT, "LOOP-2229");
    assert_eq!(placement(&mut h), TerminalPlacement::Below);
    assert!(h.has("sel:Terminal placement=Terminal placement: Below the editor"));
    h.switch_to(PROJECT, WS);
    assert_eq!(placement(&mut h), TerminalPlacement::Full);
    h.quit();
    let mut h = restart_mount(restarted, &t);
    h.wait(100);
    assert!(h.read(|o, cx| o.term_full_layout(cx)));
}

#[gpui::test]
async fn use_default_clears_the_workspace_placement_and_the_default_reaches_the_rest(
    cx: &mut TestAppContext,
) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    pick_placement(&mut h, "Beside the editor");
    // The Settings row: only workspaces without their own placement follow it.
    h.state_update(|s, cx| s.set_terminal_placement_default(TerminalPlacement::Full, cx));
    assert_eq!(placement(&mut h), TerminalPlacement::Beside);
    h.switch_to(PROJECT, "LOOP-2229");
    assert_eq!(placement(&mut h), TerminalPlacement::Full);
    h.state_update(|s, cx| s.set_terminal_dock_open("LOOP-2229", true, cx));
    h.wait(100);
    assert!(h.read(|o, cx| o.term_full_layout(cx)));

    h.switch_to(PROJECT, WS);
    h.wait(100);
    pick_placement(&mut h, "Use default");
    assert_eq!(placement(&mut h), TerminalPlacement::Full);
    assert!(h.read(|o, cx| o.term_full_layout(cx)), "it stays showing");
    let saved = t.chrome_sets.lock().last().cloned().expect("saved");
    assert!(saved.placement.is_empty() && !saved.beside);
    open_placement_menu(&mut h);
    assert!(!h.has("sel-opt:Use default"));
}

#[gpui::test]
async fn maximize_and_restore_under_every_column_and_in_place_of_the_editor(
    cx: &mut TestAppContext,
) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    for option in ["Below the chat and editor", "In place of the editor"] {
        pick_placement(&mut h, option);
        let rest = h.bounds("term-dock").expect("dock");
        h.state_update(|s, cx| s.set_terminal_dock_maximized(WS, true, cx));
        h.wait(400);
        let (obs, max) = obs_dock_boxes(&mut h);
        assert!(near(obs, max) < 8., "{option}: {obs:?} {max:?}");
        h.state_update(|s, cx| s.set_terminal_dock_maximized(WS, false, cx));
        h.wait(400);
        assert!(!h.read(|o, _| o.term_overlaying()));
        let back = h.bounds("term-dock").expect("dock");
        assert!(near(back, rest) < 8., "{option}: {rest:?} {back:?}");
    }
}

#[gpui::test]
async fn the_stacked_layout_keeps_the_full_width_dock_under_the_stack(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(
        cx,
        t.opts(Overrides::default()),
        |st| st.set("recur.terminalPlacement", "full"),
        |_| {},
    );
    h.cx.simulate_resize(gpui::size(gpui::px(900.), gpui::px(800.)));
    h.settle();
    open_dock(&mut h);
    let (obs, dock) = obs_dock_boxes(&mut h);
    let (chat, main) = (
        h.bounds("obs-left").expect("chat"),
        h.bounds("obs-main").expect("main"),
    );
    assert_eq!(
        (dock.left(), dock.right(), dock.bottom()),
        (obs.left(), obs.right(), obs.bottom())
    );
    assert!(chat.bottom() <= main.top() && main.bottom() <= dock.top());
}

fn runs_mount<'a>(cx: &'a mut TestAppContext, t: &Term, runs: &[(&str, &str)]) -> H<'a> {
    mount_seeded(
        cx,
        with_runs(runs),
        t.opts(Overrides::default()),
        |_| {},
        |_| {},
    )
}

fn dev_running(h: &mut H) -> bool {
    h.state.read_with(h.cx, |s, _| s.run.is_any_run_running(WS))
}

fn writes(t: &Term, pat: &str) -> usize {
    t.calls("WriteTerminal")
        .iter()
        .filter(|a| a.get(1).is_some_and(|s| s.contains(pat)))
        .count()
}

#[gpui::test]
async fn run_types_into_a_live_tab_stop_interrupts_another_run_reuses_it(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = runs_mount(cx, &t, &[("dev", "pnpm dev --port $RECUR_PORT")]);
    open_dock(&mut h);
    assert!(h.has("term-act:run"));
    h.click("term-act:run");
    h.wait(1000);
    assert!(dev_running(&mut h));
    let last = t.calls("WriteTerminal").last().cloned().expect("write");
    let cmd = last[1].clone();
    assert!(cmd.contains("pnpm dev") && !cmd.contains("exec"), "{cmd:?}");
    let opens = t.calls("OpenTerminal").len();
    h.click("term-act:run");
    h.wait(1000);
    assert!(!dev_running(&mut h));
    assert!(!t.calls("InterruptTerminal").is_empty());
    assert!(dock_tabs(&mut h).iter().all(|t| !t.2));
    h.click("term-act:run");
    h.wait(1000);
    assert!(dev_running(&mut h));
    assert_eq!(writes(&t, "pnpm dev"), 2);
    assert_eq!(t.calls("OpenTerminal").len(), opens);
}

#[gpui::test]
async fn titlebar_stop_dev_interrupts_the_process_even_if_the_dock_is_hidden(
    cx: &mut TestAppContext,
) {
    let t = Term::default();
    let mut h = runs_mount(cx, &t, &[("dev", "pnpm dev --port $RECUR_PORT")]);
    // The titlebar's Run dev.
    h.state_update(|s, cx| {
        s.request_run_dev(WS, None, cx);
    });
    h.wait(1000);
    assert!(dock_open(&mut h));
    assert!(dev_running(&mut h));
    h.click("term-act:hide");
    assert!(!dock_open(&mut h));
    assert!(dev_running(&mut h));
    let closes = t.calls("CloseTerminal").len();
    // The titlebar's Stop dev.
    h.state_update(|s, cx| {
        s.request_stop_run(WS, "dev", cx);
    });
    h.wait(1000);
    assert!(!dev_running(&mut h));
    assert!(!dock_open(&mut h));
    assert!(!t.calls("InterruptTerminal").is_empty());
    assert_eq!(t.calls("CloseTerminal").len(), closes);
}

#[gpui::test]
async fn an_idle_run_returns_the_controls_to_run_without_killing_the_tab(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = runs_mount(cx, &t, &[("dev", "pnpm dev --port $RECUR_PORT")]);
    open_dock(&mut h);
    h.click("term-act:run");
    h.wait(1000);
    assert!(dev_running(&mut h));
    let n = t.calls("OpenTerminal").len();
    for _ in 0..10 {
        h.event(AppEvent::Term(recur_term::Event::Idle {
            id: format!("sess-{n}"),
            workspace_id: WS.into(),
        }));
        h.wait(200);
        if !dev_running(&mut h) {
            break;
        }
    }
    assert!(!dev_running(&mut h));
    assert!(h.has("term-act:run"));
    assert!(dock_tabs(&mut h).iter().all(|t| !t.2));
}

#[gpui::test]
async fn an_exited_run_session_returns_the_controls_to_run(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = runs_mount(cx, &t, &[("dev", "pnpm dev --port $RECUR_PORT")]);
    open_dock(&mut h);
    h.click("term-act:run");
    h.wait(1000);
    assert!(dev_running(&mut h));
    let n = t.calls("OpenTerminal").len();
    h.event(AppEvent::Term(recur_term::Event::Exit {
        id: format!("sess-{n}"),
        workspace_id: WS.into(),
        exit_code: 0,
    }));
    h.wait(100);
    assert!(!dev_running(&mut h));
}

#[gpui::test]
async fn a_palette_run_opens_the_dock_and_types_the_command(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = runs_mount(
        cx,
        &t,
        &[
            ("dev", "pnpm dev --port $RECUR_PORT"),
            ("test", "go test ./..."),
        ],
    );
    // ⌘R's palette picks `test`; ⌘⇧R's stop palette then stops it.
    h.state_update(|s, cx| {
        let run = recur_domain::RunCommand {
            name: "test".into(),
            cmd: "go test ./...".into(),
        };
        s.request_run_dev(WS, Some(run), cx);
    });
    h.wait(1000);
    assert!(dock_open(&mut h));
    assert_eq!(writes(&t, "go test"), 1);
    h.state_update(|s, cx| {
        s.request_stop_run(WS, "test", cx);
    });
    h.wait(1000);
    assert!(!t.calls("InterruptTerminal").is_empty());
}

/// ⌘F opens the find bar, it counts matches, the case toggle narrows
/// them, and Escape closes it.
#[gpui::test]
async fn find_opens_on_cmd_f_counts_matches_and_closes_on_escape(cx: &mut TestAppContext) {
    let t = Term::default();
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    open_dock(&mut h);
    term_out(&mut h, "sess-1", "hello world\r\nHello again\r\n");
    h.wait(100);
    h.click("term-pane:sess-1");
    h.keys(&dock_chord("f"));
    let find = |h: &mut H| {
        h.read(|o, cx| {
            o.dock
                .as_ref()
                .map(|(_, d)| {
                    let d = d.read(cx);
                    (d.find_open, d.find.read(cx).count_label(cx))
                })
                .unwrap_or_default()
        })
    };
    assert!(find(&mut h).0);
    h.type_text("hello");
    h.wait(100);
    assert_eq!(find(&mut h).1, "1 / 2");
    h.keys("secondary-alt-c");
    h.wait(100);
    assert_eq!(find(&mut h).1, "1 / 1");
    h.keys("escape");
    assert!(!find(&mut h).0);
}

/// `animateTermFill` hands keys to the shell (`focusTerminalPanel`): maximizing from the
/// header button lights the dock and focuses the active pane.
#[gpui::test]
async fn the_maximize_button_puts_keys_in_the_active_shell(cx: &mut TestAppContext) {
    let t = Term::default();
    t.chrome.lock().insert(
        WS.into(),
        TerminalDockChrome {
            workspace_id: WS.into(),
            open: true,
            ..Default::default()
        },
    );
    let mut h = mount(cx, t.opts(Overrides::default()), |_| {}, |_| {});
    h.wait(100);
    assert!(dock_open(&mut h));
    h.click("term-act:maximize");
    h.wait(600);
    assert!(h.read(|o, _| o.term_overlaying()));
    assert!(term_lit(&mut h));
    let pane_focused = h.update(|o, window, cx| {
        o.dock.as_ref().is_some_and(|(_, d)| {
            let d = d.read(cx);
            d.panes.get(&d.active_id).is_some_and(|p| {
                gpui_kit::Focusable::focus_handle(p.read(cx), cx).is_focused(window)
            })
        })
    });
    assert!(pane_focused);
}
