//! Hiding the center column: the chat alone, with the toolbar over it, until something is
//! opened.

use gpui::{Modifiers, TestAppContext, px, size};
use recur_services::AppEvent;
use recur_services::api::TerminalDockChrome;
use recur_services::fake::Overrides;
use recur_view_core::prefs::{CodePanelKey, PanelKey, PanelSide, TerminalPlacement};

use super::harness::*;
use super::observatory::{artifact, artifact_assets, presented};
use crate::model::{FocusZone, MainSurface};
use crate::obs::ObservatoryEvent;

fn hidden(h: &mut H) -> bool {
    let hidden = h.read(|o, cx| o.center_hidden(cx));
    assert_eq!(
        hidden,
        !h.has("obs-main"),
        "a hidden center is not laid out"
    );
    assert_eq!(hidden, !h.has("obs-work"));
    hidden
}

fn surface(h: &mut H) -> MainSurface {
    h.read(|o, cx| o.main_surface(cx))
}

fn composer_focuses(h: &H) -> usize {
    h.events
        .borrow()
        .iter()
        .filter(|e| matches!(e, ObservatoryEvent::FocusAgentComposer))
        .count()
}

#[gpui::test]
async fn the_toggle_hides_the_center_and_reopens_it_on_the_last_view(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    h.click("obs-review-toggle");
    let tools = [
        "obs-center-toggle",
        "obs-editor-toggle",
        "obs-review-toggle",
    ];
    let before = tools.map(|t| h.bounds(t).unwrap());
    assert!(before[0].right() <= before[1].left(), "it comes first");
    h.click("obs-center-toggle");
    assert!(hidden(&mut h));
    assert!(!h.has("obs-center-tabs") && !h.has("obs-review-host"));
    assert_eq!(
        tools.map(|t| h.bounds(t).unwrap()),
        before,
        "the toolbar stays put"
    );
    let (chat, side, obs) = (
        h.bounds("obs-left").unwrap(),
        h.bounds("obs-side").unwrap(),
        h.bounds("obs").unwrap(),
    );
    assert_eq!((chat.left(), chat.right()), (obs.left(), side.left()));
    assert_eq!(chat.bottom(), obs.bottom());
    assert!(h.read(|o, cx| {
        [MainSurface::Editor, MainSurface::Review]
            .into_iter()
            .all(|s| !o.surface_showing(s, cx))
    }));

    h.click("obs-center-toggle");
    assert!(!hidden(&mut h));
    assert_eq!(surface(&mut h), MainSurface::Review);
    assert!(h.has("obs-review-host"));
}

#[gpui::test]
async fn opening_anything_brings_the_center_back(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    for (button, view) in [
        ("obs-review-toggle", MainSurface::Review),
        ("obs-pr-toggle", MainSurface::Pr),
        ("obs-editor-toggle", MainSurface::Editor),
    ] {
        h.click("obs-center-toggle");
        assert!(hidden(&mut h));
        h.click(button);
        assert!(!hidden(&mut h), "{button}");
        assert_eq!(surface(&mut h), view);
        // The view it was already on.
        h.click("obs-center-toggle");
        assert!(hidden(&mut h));
        h.click(button);
        assert!(!hidden(&mut h), "{button}");
        assert_eq!(surface(&mut h), view);
    }

    h.click("obs-center-toggle");
    h.keys("secondary-alt-r");
    assert!(!hidden(&mut h));
    assert_eq!(surface(&mut h), MainSurface::Review);

    h.click("obs-center-toggle");
    h.click("obs-node:file:src/main.go");
    assert!(!hidden(&mut h));
    assert!(h.active_tab("src/main.go"));

    h.click("obs-center-toggle");
    h.keys("secondary-2");
    assert!(!hidden(&mut h), "⌘2");
    for _ in 0..2 {
        h.cx.update(|window, cx| window.simulate_next_frame(cx));
        h.settle();
    }
    assert!(h.update(|o, window, cx| o.main_focus.contains_focused(window, cx)));
}

#[gpui::test]
async fn opt_cmd_e_goes_to_the_editor_then_hides_the_center_then_shows_it(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    h.click("obs-review-toggle");
    h.keys("secondary-alt-e");
    assert!(!hidden(&mut h));
    assert_eq!(surface(&mut h), MainSurface::Editor);
    h.keys("secondary-alt-e");
    assert!(hidden(&mut h));
    assert!(
        !h.read(|o, cx| o.term_open(cx)),
        "the terminal stays closed"
    );
    h.keys("secondary-alt-e");
    assert!(!hidden(&mut h));

    h.click("obs-review-toggle");
    h.click("obs-center-toggle");
    h.keys("secondary-alt-e");
    assert!(!hidden(&mut h));
    assert_eq!(surface(&mut h), MainSurface::Editor, "shown on the editor");
}

#[gpui::test]
async fn one_of_the_chat_and_the_center_always_shows(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    let left = |h: &mut H| h.has("obs-left");
    for (hide_left, hide_center) in [
        ("obs-left-toggle", "obs-center-toggle"),
        ("secondary-alt-b", "secondary-alt-e"),
    ] {
        let press = |h: &mut H, what: &str| {
            if what.starts_with("obs-") {
                h.click(what);
            } else {
                h.keys(what);
            }
        };
        press(&mut h, hide_left);
        assert!(!left(&mut h));
        press(&mut h, hide_center);
        assert!(
            hidden(&mut h) && left(&mut h),
            "{hide_center} shows the chat"
        );
        press(&mut h, hide_left);
        assert!(
            !hidden(&mut h) && !left(&mut h),
            "{hide_left} shows the center"
        );
        press(&mut h, hide_left);
        assert!(!hidden(&mut h) && left(&mut h), "and it stays");
    }
}

#[gpui::test]
async fn the_toggle_needs_a_left_column(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    h.click("obs-center-toggle");
    assert!(hidden(&mut h));
    h.state_update(|s, cx| {
        for k in CodePanelKey::ALL {
            s.set_code_panel_side(k, PanelSide::Right, cx);
        }
    });
    assert!(!hidden(&mut h), "with nothing on the left the center shows");
    assert!(!h.has("obs-center-toggle"));
    h.keys("secondary-alt-e");
    assert!(!hidden(&mut h));
}

#[gpui::test]
async fn restored_tabs_leave_the_center_hidden(
    cx: &mut TestAppContext,
    second: &mut TestAppContext,
) {
    let store = SessionStore::default();
    let mut h = mount(cx, store.install(Overrides::default()), |_| {}, |_| {});
    h.click("obs-node:file:src/main.go");
    h.click("obs-center-toggle");
    h.switch_to(PROJECT, "LOOP-2229");
    assert!(!hidden(&mut h), "each workspace has its own");
    h.switch_to(PROJECT, WS);
    assert!(hidden(&mut h));
    assert_eq!(h.selected(), "src/main.go");
    h.quit();

    let opts = store
        .install(Overrides::default())
        .list_terminal_dock_chrome(|_, ()| {
            Ok(vec![TerminalDockChrome {
                workspace_id: WS.into(),
                editor_hidden: true,
                ..Default::default()
            }])
        });
    let mut h = mount(second, opts, |_| {}, |_| {});
    h.wait(200);
    assert_eq!(h.selected(), "src/main.go");
    assert!(hidden(&mut h));
}

#[gpui::test]
async fn hiding_the_center_moves_the_keys_to_the_chat(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    h.click("obs-node:file:src/main.go");
    h.click("view-mode:Code");
    h.focus_editor();
    let before = composer_focuses(&h);
    h.keys("secondary-alt-e");
    h.wait(10);
    assert!(hidden(&mut h));
    assert_eq!(composer_focuses(&h), before + 1);
    // A workspace coming back does not aim at the hidden editor either.
    let token = h.read(|o, _| o.root_token);
    h.update(|o, window, cx| {
        let queued = window.focused(cx);
        o.restore_chrome_focus(crate::model::FocusZone::Editor, token, queued, window, cx);
    });
    assert_eq!(composer_focuses(&h), before + 2);
    assert!(hidden(&mut h));
}

#[gpui::test]
async fn the_flyout_stays_out_over_a_chat_that_took_the_center(cx: &mut TestAppContext) {
    let mut h = mount(
        cx,
        Overrides::default(),
        |st| st.set("recur.sidePanelFloat", "true"),
        |_| {},
    );
    let main = h.bounds("obs-main").unwrap();
    h.click("obs-center-toggle");
    assert!(hidden(&mut h));
    let (chat, obs) = (h.bounds("obs-left").unwrap(), h.bounds("obs").unwrap());
    assert_eq!((chat.left(), chat.right()), (obs.left(), obs.right()));
    h.click("obs-side-toggle");
    h.click_at(
        gpui::point(main.left() + px(40.), main.center().y),
        Modifiers::none(),
    );
    assert!(h.read(|o, _| o.show_side), "a press on the chat leaves it");
    h.click("panel-toggle:files");
    h.click("obs-node:file:src/main.go");
    assert!(!hidden(&mut h), "a pick from it shows the center");
    assert!(h.read(|o, _| o.show_side));
}

#[gpui::test]
async fn stacked_the_chat_takes_the_height(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    h.cx.simulate_resize(size(px(900.), px(800.)));
    h.settle();
    assert_eq!(h.bounds("obs-left").unwrap().size.height, px(200.));
    h.click("obs-center-toggle");
    assert!(hidden(&mut h));
    let (chat, side, body) = (
        h.bounds("obs-left").unwrap(),
        h.bounds("obs-side").unwrap(),
        h.bounds("obs-body").unwrap(),
    );
    assert_eq!((chat.top(), chat.bottom()), (body.top(), side.top()));
    assert_eq!((side.bottom(), chat.right()), (body.bottom(), body.right()));
    assert!(chat.size.height > px(400.));
    h.click("obs-side-toggle");
    assert_eq!(
        h.bounds("obs-left").unwrap().size.height,
        h.bounds("obs-body").unwrap().size.height
    );
    assert!(h.read(|o, cx| o.state.read(cx).panels.size(PanelKey::MaestroDock)) < 900.);
}

#[gpui::test]
async fn keys_in_the_files_panel_leave_a_hidden_editor_alone(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    for path in ["src/main.go", "README.md"] {
        h.open(path);
    }
    h.click("view-mode:Code");
    let (open, selected) = (h.open_files(), h.selected());
    assert_eq!(open.len(), 2);
    h.click("obs-center-toggle");
    h.update(|o, window, cx| window.focus(&o.files_focus, cx));
    h.settle();
    assert!(h.read(|o, _| o.focus_zone == FocusZone::Editor));
    for key in ["secondary-w", "secondary-alt-right", "secondary-alt-left"] {
        h.keys(key);
        assert!(hidden(&mut h), "{key}");
    }
    for action in ["find", "goto-line", "close-tab", "next-tab", "prev-tab"] {
        h.event(AppEvent::MenuAction(action.into()));
        assert!(hidden(&mut h), "{action}");
    }
    assert_eq!((h.open_files(), h.selected()), (open, selected));
    let editor_untouched = h.read(|o, cx| {
        o.main_editor
            .as_ref()
            .is_none_or(|e| !e.read(cx).is_search_open())
    });
    assert!(editor_untouched);
    assert!(h.update(|o, window, cx| o.files_focus.contains_focused(window, cx)));
    let menu = h.read(|o, cx| o.state.read(cx).menu_state.clone());
    assert_eq!(
        (menu.close_tab, menu.next_tab, menu.find, menu.goto_line),
        (Some(false), Some(false), Some(false), Some(false))
    );
}

#[gpui::test]
async fn deleting_the_selected_file_leaves_a_hidden_center_on_its_view(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    for path in ["src/main.go", "README.md"] {
        h.open(path);
    }
    h.click("obs-review-toggle");
    h.click("obs-center-toggle");
    h.update(|o, window, cx| o.drop_open_path("README.md", window, cx));
    h.wait(100);
    assert!(hidden(&mut h));
    assert_eq!(h.selected(), "src/main.go");
    h.click("obs-center-toggle");
    assert_eq!(surface(&mut h), MainSurface::Review);
}

#[gpui::test]
async fn the_editor_works_where_it_shows_with_the_center_flagged_hidden(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    h.open("README.md");
    h.click("view-mode:Code");
    h.click("obs-center-toggle");
    h.state_update(|s, cx| {
        for k in CodePanelKey::ALL {
            s.set_code_panel_side(k, PanelSide::Right, cx);
        }
    });
    assert!(!hidden(&mut h));
    h.focus_editor();
    let before = h.read(|o, _| o.view_mode);
    h.keys("secondary-shift-v");
    assert_ne!(h.read(|o, _| o.view_mode), before);
}

#[gpui::test]
async fn split_keys_leave_a_hidden_split_and_the_focus_alone(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    h.open("src/main.go");
    h.click("view-mode:Code");
    h.click("obs-center-toggle");
    let focus_files = |h: &mut H| {
        h.update(|o, window, cx| window.focus(&o.files_focus, cx));
        h.settle();
    };
    let in_files = |h: &mut H| h.update(|o, window, _| o.files_focus.is_focused(window));
    focus_files(&mut h);
    h.keys("secondary-\\");
    assert!(hidden(&mut h) && in_files(&mut h));
    assert!(!h.read(|o, _| o.split_open), "none opens");

    h.click("obs-center-toggle");
    h.keys("secondary-\\");
    assert!(h.read(|o, _| o.split_open));
    h.click("obs-editor-pane:split");
    assert!(h.read(|o, _| o.focused_pane == crate::model::Pane::Split && o.cursor_line > 0));
    h.click("obs-center-toggle");
    focus_files(&mut h);
    h.keys("secondary-\\");
    assert!(hidden(&mut h) && in_files(&mut h));
    assert!(h.read(|o, _| o.split_open), "nor does one close");
    h.keys("f5");
    h.wait(100);
    assert!(h.has_toast(recur_ui::widgets::ToastKind::Info, "Reloaded from disk"));
    assert!(hidden(&mut h) && in_files(&mut h), "f5");
    h.update(|o, window, cx| o.close_split(window, cx));
    h.settle();
    assert!(in_files(&mut h), "closing it from elsewhere");
}

#[gpui::test]
async fn reloading_from_disk_leaves_a_hidden_center_on_its_view(cx: &mut TestAppContext) {
    let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
    h.open("src/main.go");
    h.click("obs-review-toggle");
    h.click("obs-center-toggle");
    h.update(|o, window, cx| window.focus(&o.files_focus, cx));
    h.settle();
    h.keys("f5");
    h.wait(100);
    assert!(h.has_toast(recur_ui::widgets::ToastKind::Info, "Reloaded from disk"));
    assert!(hidden(&mut h));
    h.click("obs-center-toggle");
    assert_eq!(surface(&mut h), MainSurface::Review);
}

#[gpui::test]
async fn reloading_an_artifact_leaves_a_hidden_or_covered_center_as_it_is(cx: &mut TestAppContext) {
    let art = artifact("art-1", "Report");
    let listed = art.clone();
    let opts = artifact_assets(vec![("art-1.md", "# Report\n")])
        .list_artifacts(move |_, _| Ok(vec![listed.clone()]));
    let mut h = mount(cx, opts, |_| {}, |_| {});
    h.event(presented(WS, art));
    h.wait(100);
    h.click("obs-review-toggle");
    h.click("obs-center-toggle");
    let reload = |h: &mut H| {
        h.update(|o, window, cx| window.focus(&o.files_focus, cx));
        h.settle();
        h.keys("f5");
        h.wait(100);
        assert!(h.has_toast(recur_ui::widgets::ToastKind::Info, "Reloaded from disk"));
        assert!(h.update(|o, window, _| o.files_focus.is_focused(window)));
    };
    reload(&mut h);
    assert!(hidden(&mut h));
    assert_eq!(surface(&mut h), MainSurface::Review);

    h.click("obs-center-toggle");
    h.click("obs-editor-toggle");
    h.state_update(|s, cx| {
        s.set_terminal_placement(WS, Some(TerminalPlacement::Center), cx);
        s.set_terminal_dock_open(WS, true, cx);
    });
    h.wait(100);
    reload(&mut h);
    assert!(h.read(|o, cx| o.term_is_center(cx)));
}

#[gpui::test]
async fn reloading_under_the_terminal_leaves_it_and_the_focus_alone(cx: &mut TestAppContext) {
    for split in [false, true] {
        let mut h = mount(cx, Overrides::default(), |_| {}, |_| {});
        h.open("src/main.go");
        h.click("view-mode:Code");
        if split {
            h.keys("secondary-\\");
            h.click("obs-editor-pane:split");
        }
        h.state_update(|s, cx| {
            s.set_terminal_placement(WS, Some(TerminalPlacement::Center), cx);
            s.set_terminal_dock_open(WS, true, cx);
        });
        h.wait(100);
        h.update(|o, window, cx| {
            o.cursor_line = 2;
            window.focus(&o.files_focus, cx);
        });
        h.settle();
        h.keys("f5");
        h.wait(100);
        assert!(h.has_toast(recur_ui::widgets::ToastKind::Info, "Reloaded from disk"));
        assert!(h.read(|o, cx| o.term_is_center(cx)));
        assert!(
            h.update(|o, window, _| o.files_focus.is_focused(window)),
            "split: {split}"
        );

        for maximized in [false, true] {
            h.state_update(|s, cx| {
                s.set_terminal_dock_open(WS, true, cx);
                s.set_terminal_dock_maximized(WS, maximized, cx);
            });
            h.wait(400);
            assert!(h.read(|o, cx| o.term_is_center(cx) && o.term_overlaying() == maximized));
            h.update(|o, window, cx| {
                o.highlight_line = 0;
                window.focus(&o.files_focus, cx);
                o.quick_open.update(cx, |_, cx| {
                    cx.emit(crate::quick_open::QuickOpenEvent::PickSymbol {
                        name: "main".into(),
                        line: 3,
                    })
                })
            });
            h.settle();
            let case = format!("split: {split}, maximized: {maximized}");
            assert!(!h.read(|o, cx| o.term_is_center(cx)), "{case}");
            assert_eq!(h.read(|o, _| o.highlight_line), 3, "{case}");
            assert!(
                h.update(|o, window, cx| {
                    let editor = if split {
                        &o.split_editor
                    } else {
                        &o.main_editor
                    };
                    editor.as_ref().is_some_and(|e| {
                        gpui_kit::Focusable::focus_handle(e.read(cx), cx).is_focused(window)
                    })
                }),
                "{case}"
            );
        }
        h.quit();
    }
}
