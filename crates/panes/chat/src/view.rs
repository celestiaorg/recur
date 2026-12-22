//! `AgentChat`'s root (`<div class="chat">`): the scrolling transcript with its edge fades,
//! the fork menu, the dock, the lightbox and image menu, drops, and the window-level keys
//! the chat listens for.

use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, App, AppContext as _, AvailableSpace, Bounds, ClickEvent, Context, DragMoveEvent,
    Element, ElementId, Entity, ExternalPaths, GlobalElementId, InspectorElementId,
    InteractiveElement, IntoElement, KeystrokeEvent, LayoutId, ParentElement, Pixels, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Subscription, Window, canvas,
    div, point, px, size,
};
use recur_ui::guard::Guarded;
use recur_ui::selection;
use recur_ui::shadow::{css_box_shadow, with_shadow};
use recur_ui::text::{LineHeight, text};
use recur_ui::{IconName, Theme, icon, rgba};
use recur_view_core::file_drag::{ArtifactDrag, TerminalDrag, WorkspaceFileDrag};

use crate::chat::{AgentChat, ChatEvent};
use crate::style::hsla;
use crate::transcript_ui::NEAR_BOTTOM_PX;

fn quote_selection_hint(
    sel: Entity<selection::State>,
    scroll: ScrollHandle,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    canvas(
        move |_, window, cx| {
            let state = sel.read(cx);
            if !window.is_window_active() || !state.is_focused(window) {
                return None;
            }
            let visible = window.content_mask().bounds;
            let viewport = scroll.bounds().intersect(&visible);
            let selected = state.visible_bounds(viewport)?;
            let t = Theme::of(cx).tokens;
            let shortcut = if cx.platform_info().is_mac() {
                "⌘L"
            } else {
                "Ctrl+L"
            };
            let mut hint = recur_ui::style::card(t.pane_2, t.line, 5.)
                .id("quote-selection-hint")
                .debug_selector(|| "quote-selection-hint".into())
                .occlude()
                .cursor_pointer()
                .hover(move |s| s.bg(hsla(t.pane)))
                .on_click(on_click)
                .flex()
                .items_center()
                .gap(px(6.))
                .px(px(7.))
                .py(px(3.))
                .text_size(px(11.))
                .text_color(hsla(t.muted))
                .child(text("Add to chat").nowrap())
                .child(recur_ui::kbd::kbd(shortcut))
                .into_any_element();
            let natural = AvailableSpace::MaxContent;
            let size = hint.layout_as_root(size(natural, natural), window, cx);
            let fit = if viewport.size.width >= size.width && viewport.size.height >= size.height {
                viewport
            } else {
                visible
            };
            let gap = px(6.);
            let (x, y) = (selected.left(), selected.top());
            let (w, h) = (size.width, size.height);
            let placements = [
                (
                    point(x, selected.bottom() + gap),
                    fit.bottom() - selected.bottom() - h,
                ),
                (point(x, y - h - gap), y - fit.top() - h),
                (
                    point(selected.right() + gap, y),
                    fit.right() - selected.right() - w,
                ),
                (point(x - w - gap, y), x - fit.left() - w),
            ];
            let (origin, _) = placements
                .into_iter()
                .find(|(_, room)| *room >= gap)
                .or_else(|| placements.into_iter().max_by_key(|&(_, room)| room))?;
            let limit = point(fit.right() - w, fit.bottom() - h);
            let origin = origin.min(&limit).max(&fit.origin);
            hint.prepaint_at(origin, window, cx);
            Some(hint)
        },
        |_, hint, window, cx| {
            if let Some(mut hint) = hint {
                hint.paint(window, cx);
            }
        },
    )
    .absolute()
    .inset_0()
    .into_any_element()
}

impl AgentChat {
    /// Quotes the transcript selection into the draft; false when there is nothing to quote.
    fn quote_selected(
        &mut self,
        sel: &Entity<selection::State>,
        chat_key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.props.readonly || self.props.reset_key != chat_key {
            return false;
        }
        let text = sel.read(cx).text();
        if text.is_empty() {
            return false;
        }
        self.append_quote(None, &text, window, cx);
        true
    }

    /// The window-level keys (`svelte:window onkeydown` and the effects' `keydown`
    /// listeners), plus the keys a focused prompt slot hands the chat.
    pub(crate) fn intercept_keys(cx: &mut Context<Self>) -> Subscription {
        let me = cx.entity().downgrade();
        cx.intercept_keystrokes(move |ev: &KeystrokeEvent, window, cx| {
            let Some(chat) = me.upgrade() else { return };
            let k = &ev.keystroke;
            let m = k.modifiers;
            // A focused prompt slot: Backspace at an empty start, menu keys, ⌘.
            if chat.read(cx).focused_slot(window, cx).is_some() {
                let kd = gpui_kit::KeyDownEvent {
                    keystroke: k.clone(),
                    is_held: false,
                    prefer_character_input: false,
                };
                let handled = chat.update(cx, |c, cx| c.on_slot_key(&kd, window, cx));
                if handled {
                    cx.stop_propagation();
                    return;
                }
            }
            if k.key == "escape" && !m.modified() {
                let c = chat.read(cx);
                if c.fork_menu.is_some() {
                    chat.update(cx, |c, cx| {
                        c.fork_menu = None;
                        cx.notify();
                    });
                    cx.stop_propagation();
                    return;
                }
                if c.meter.read(cx).is_open() {
                    chat.update(cx, |c, cx| c.meter.update(cx, |m, cx| m.close(cx)));
                    cx.stop_propagation();
                    return;
                }
                let menu = c.menu_open() && c.focus.is_focused(window);
                let composing = !c.digest_comment_for.is_empty();
                if !menu
                    && !composing
                    && let Some(req) = c.chat_permissions(cx).first().cloned()
                {
                    let state = c.state.clone();
                    state.update(cx, |s, cx| {
                        s.answer_permission(&req.id, false, "denied by the human", false, cx)
                    });
                    cx.stop_propagation();
                }
                return;
            }
            // ⌘⇧⌫ / Ctrl+Shift+Backspace: stop, only while focus is inside the chat.
            if k.key == "backspace" && m.shift && !m.alt && (m.platform || m.control) {
                let c = chat.read(cx);
                let live =
                    c.props.shell_active && (c.props.sending || c.props.can_stop) && c.hooks.stop;
                let inside = c.focus.contains_focused(window, cx)
                    || c.focus.is_focused(window)
                    || c.focused_slot(window, cx).is_some();
                if live && inside {
                    chat.update(cx, |c, cx| c.stop(cx));
                    cx.stop_propagation();
                }
            }
        })
    }

    /// The scroller's top / bottom fades (`fadeScrollEdges` over `.chat-scroll`'s mask): a
    /// `--bg` gradient over the opaque chat background equals the mask.
    fn fades(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let t = Theme::of(cx).tokens;
        let bg = self.backdrop(&t);
        let fade = if self.props.session_body {
            20.
        } else if self.props.compact {
            32.
        } else {
            40.
        };
        let top = -f32::from(self.scroll.offset().y);
        let max = f32::from(self.scroll.max_offset().y).max(0.);
        let show_top = !self.fade_ready || top > 1.;
        let show_bot = self.fade_ready && max > NEAR_BOTTOM_PX && top < max - NEAR_BOTTOM_PX;
        let grad = |from: f32, to: f32| {
            recur_ui::style::gradient_fill(180., (bg.with_alpha(from), 0.), (bg.with_alpha(to), 1.))
        };
        let mut out = Vec::new();
        if show_top {
            out.push(
                div()
                    .debug_selector(|| "fade-top".into())
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(px(fade))
                    .child(grad(1., 0.))
                    .into_any_element(),
            );
        }
        if show_bot {
            out.push(
                div()
                    .debug_selector(|| "fade-bot".into())
                    .absolute()
                    .bottom_0()
                    .left_0()
                    .right_0()
                    .h(px(fade))
                    .child(grad(0., 1.))
                    .into_any_element(),
            );
        }
        out
    }

    /// `.turn-end-fork-menu`: Fork chat / Fork to new workspace.
    fn fork_menu_el(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.fork_menu.clone()?;
        if !self.hooks.fork_to_workspace {
            return None;
        }
        let t = Theme::of(cx).tokens;
        let item = |id: &'static str,
                    ic: IconName,
                    s: &'static str,
                    to_ws: bool,
                    cx: &mut Context<Self>| {
            let mid = menu.message_id.clone();
            div()
                .id(id)
                .debug_selector(move || format!("fork-item:{s}"))
                .flex()
                .items_center()
                .gap(px(8.))
                .w_full()
                .px(px(10.))
                .py(px(8.))
                .rounded(px(5.))
                .text_size(px(12.5))
                .text_color(hsla(t.text))
                .cursor_pointer()
                .hover(|s| s.bg(hsla(t.pane)))
                .child(icon(ic).size(px(14.)).color(hsla(t.muted)))
                .child(text(s).line_height(LineHeight::Normal).nowrap())
                .on_click(cx.guarded_listener(move |c, _, _, cx| {
                    c.fork_menu = None;
                    cx.emit(if to_ws {
                        ChatEvent::ForkToWorkspace(mid.clone())
                    } else {
                        ChatEvent::Fork(mid.clone())
                    });
                    cx.notify();
                }))
        };
        let panel = recur_ui::style::card(t.pane_2, t.line_bright, 8.)
            .min_w(px(220.))
            .p(px(4.))
            .child(item("fork-chat", IconName::Split, "Fork chat", false, cx))
            .child(item(
                "fork-ws",
                IconName::Plus,
                "Fork to new workspace",
                true,
                cx,
            ));
        let panel = with_shadow(
            panel,
            &[css_box_shadow(0., 10., 28., 0., rgba(0, 0, 0, 0.45))],
            8.,
        )
        .id("fork-menu")
        .occlude()
        .on_mouse_down_out(cx.guarded_listener(|c, _, _, cx| {
            c.fork_menu = None;
            cx.notify();
        }));
        Some(
            gpui_kit::deferred(recur_ui::style::anchored_at(menu.left, menu.top, panel))
                .with_priority(80)
                .into_any_element(),
        )
    }
}

impl AgentChat {
    /// The transcript pane and the dock pane, built once the chat is an entity.
    fn panes(
        &mut self,
        cx: &mut Context<Self>,
    ) -> (
        gpui_kit::Entity<crate::panes::TranscriptPane>,
        gpui_kit::Entity<crate::panes::DockPane>,
    ) {
        if self.panes.is_none() {
            let me = cx.entity();
            let transcript = cx.new(|cx| crate::panes::TranscriptPane::new(&me, cx));
            let dock = cx.new(|_| crate::panes::DockPane::new(&me));
            self.panes = Some((transcript, dock));
        }
        self.panes.clone().expect("panes")
    }

    /// Redraws the transcript without its ancestors (the pane is isolated): a scroll step's
    /// pin, restore or new stub window changes only what the transcript shows.
    pub(crate) fn notify_transcript(&mut self, cx: &mut Context<Self>) {
        match &self.panes {
            Some((transcript, _)) if !self.props.session_body && !self.props.composer_only => {
                transcript.update(cx, |_, cx| cx.notify())
            }
            _ => cx.notify(),
        }
    }

    /// Redraws the composer dock without invalidating the transcript (see `panes`).
    pub(crate) fn notify_dock(&mut self, cx: &mut Context<Self>) {
        match &self.panes {
            Some((_, dock)) if !self.props.session_body && !self.props.composer_only => {
                dock.update(cx, |_, cx| cx.notify())
            }
            _ => cx.notify(),
        }
    }

    /// The scrolling transcript with its probe, fades and fork menu (`.chat-scroll` and what
    /// hangs off it).
    pub(crate) fn transcript_main(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.tc_shift = crate::rows::tc_icon_shift(window);
        self.scale = window.scale_factor();
        self.snapshot_tool_data(cx);
        // What it shows from the store as of now (see `transcript_store_changed`).
        self.transcript_store_changed(cx);
        self.markdown_seen.clear();
        self.sync_turn_clock(cx);
        self.scroll_for_frame();
        let session = self.props.session_body;
        let compact = self.props.compact;
        self.anchor_layout.0.set(None);
        self.anchor_layout.1.set(None);
        let kids = self.transcript_children(window, cx);
        let entity = cx.entity();
        let (content, block) = self.anchor_layout.clone();
        let hold = {
            let entity = entity.clone();
            canvas(
                move |_, window, cx| {
                    let (Some(content), Some(block)) = (content.get(), block.get()) else {
                        return;
                    };
                    let at =
                        window.layout_bounds(block).top() - window.layout_bounds(content).top();
                    entity.update(cx, |c, cx| c.hold_anchor_in_layout(f32::from(at), cx));
                },
                |_, _, _, _| {},
            )
            .absolute()
        };
        let probe = canvas(
            move |b, _, cx| {
                let h = f32::from(b.size.height);
                let e = entity.clone();
                cx.defer(move |cx| e.update(cx, |c, cx| c.on_scroll_frame(h, cx)));
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0();
        // A switch back restores the saved offset as the content above it settles; showing
        // those frames would scroll in from the top, so the content shows once it is in place.
        let restoring = self.restoring_scroll();
        let col = div()
            .flex()
            .flex_col()
            .w_full()
            .when(!session, |d| d.max_w(px(720.)).mx_auto())
            .when(restoring, |d| d.opacity(0.))
            .children(kids);
        // The horizontal half of the tie nudge (see the spacer above the scroller), inside
        // the content-sized scroll column.
        let col = if session {
            col.into_any_element()
        } else {
            // `items_start`: a stretched item is laid out twice (measured, then stretched),
            // and this one is the whole transcript.
            div()
                .flex()
                .items_start()
                .child(div().flex_1().min_w_0().flex().flex_col().child(col))
                .into_any_element()
        };
        let id = SharedString::from(format!("chat-scroll-{}", self.props.reset_key));
        let mut quote_hint = None;
        let scroller = if session {
            div()
                .id(id)
                .debug_selector(|| "chat-scroll".into())
                .track_scroll(&self.scroll)
                .overflow_y_scroll()
                .flex_initial()
                .min_h_0()
                .max_h(px(self.props.session_max))
                .pt(px(2.))
                .px(px(10.))
                .pb(px(6.))
                .child(col)
                .into_any_element()
        } else {
            // `.chat-scroll` gets the default scroller; the classic bar ("Show scroll bars:
            // Always") takes layout width while the transcript overflows.
            let pad = if compact { 18. } else { 28. };
            let area = recur_ui::widgets::scrollbar::scroll_area(id)
                .track(&self.scroll)
                .child(LayoutTap {
                    child: div()
                        .debug_selector(|| "chat-scroll".into())
                        .pt(px(if compact { 18. } else { 26. }))
                        .px(px(pad))
                        .pb(px(8.))
                        .child(col)
                        .into_any_element(),
                    slot: self.anchor_layout.0.clone(),
                });
            // Text selects across messages, as the page selects across the transcript.
            let chat_key = self.props.reset_key.clone();
            let sel = selection::state(format!("chat-selection-{chat_key}"), window, cx);
            quote_hint = (!self.props.readonly && !restoring).then(|| {
                let (click_sel, key) = (sel.clone(), chat_key.clone());
                let on_click = cx.guarded_listener(move |c, _: &ClickEvent, window, cx| {
                    c.quote_selected(&click_sel, &key, window, cx);
                });
                quote_selection_hint(sel.clone(), self.scroll.clone(), on_click)
            });
            let scope = selection::scope(&sel, false, area, cx);
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(scope)
                .on_key_down(cx.guarded_listener(
                    move |c, e: &gpui_kit::KeyDownEvent, window, cx| {
                        let k = &e.keystroke;
                        let m = k.modifiers;
                        if k.key != "l" || !m.secondary(cx) || m.shift || m.alt {
                            return;
                        }
                        if sel.read(cx).is_focused(window)
                            && c.quote_selected(&sel, &chat_key, window, cx)
                        {
                            cx.stop_propagation();
                        }
                    },
                ))
                .into_any_element()
        };
        let main = div()
            .relative()
            .when(!session, |d| d.size_full().min_h_0())
            .when(session, |d| d.flex_initial().min_h_0())
            .flex()
            .flex_col()
            // Before the scroller: its prepaint applies the offset `hold` sets.
            .child(hold)
            .child(scroller)
            .child(probe)
            .children(self.fades(cx))
            .children(quote_hint)
            .children(self.fork_menu_el(cx))
            .into_any_element();
        // Drop the cached markdown of rows that left the transcript.
        let seen = std::mem::take(&mut self.markdown_seen);
        self.markdown.retain(|k, _| seen.contains(k));
        self.streams.retain(|k, _| seen.contains(k));
        let perms: Vec<String> = self
            .chat_permissions(cx)
            .into_iter()
            .map(|r| r.id)
            .collect();
        let qs: Vec<String> = self.chat_questions(cx).into_iter().map(|q| q.id).collect();
        self.cards.retain(&perms, &qs);
        main
    }

    fn render_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = Theme::of(cx).tokens;
        self.scale = window.scale_factor();
        let composer_only = self.props.composer_only;
        let session = self.props.session_body;
        let mut root = div()
            .id(SharedString::from(format!("chat-{}", self.props.reset_key)))
            .debug_selector(|| "chat".into())
            .relative()
            .flex()
            .flex_col()
            .min_h_0()
            // `.nt-body .chat.composer-only { height: auto; background: transparent }`.
            .when(!session && !composer_only, |d| d.size_full().bg(hsla(t.bg)))
            .when(composer_only, |d| d.w_full())
            .when(session, |d| d.max_h(px(self.props.session_max)))
            .text_size(px(self.props.font_size))
            .text_color(hsla(t.text));
        if session || composer_only {
            // Content-sized: a cached view needs a definite size, and these are small.
            if session {
                let main = self.transcript_main(window, cx);
                root = root.child(main);
            }
            if let Some(dock) = self.dock(window, cx) {
                root = root.child(dock);
            }
        } else {
            let (transcript, dock) = self.panes(cx);
            let fit = dock.read(cx).fit.clone();
            if let Some(f) = self.find.as_ref().filter(|f| f.open) {
                root = root.child(f.bar.clone());
            }
            root = root
                .child(recur_ui::style::isolated_view(
                    &transcript,
                    gpui_kit::StyleRefinement::default().flex_1().min_h_0(),
                ))
                .child(fit.view(dock.clone(), window));
        }
        if let Some(lb) = &self.lightbox {
            root = root.child(lb.clone());
        }
        if let Some(menu) = &self.img_ctx {
            root = root.child(menu.clone());
        }
        if self.props.readonly {
            return root;
        }
        let root = root
            .on_drag_move::<ExternalPaths>(cx.guarded_listener(
                |c, ev: &DragMoveEvent<ExternalPaths>, _, cx| {
                    let over = ev.bounds.contains(&ev.event.position);
                    if over != c.file_drop_over {
                        c.file_drop_over = over;
                        cx.notify();
                    }
                },
            ))
            .on_drop(cx.guarded_listener(|c, paths: &ExternalPaths, window, cx| {
                c.file_drop_over = false;
                let list: Vec<String> = paths
                    .0
                    .iter()
                    .map(|p| p.to_string_lossy().to_string())
                    .collect();
                c.apply_os_drop(list, window, cx);
            }));
        if self.app_surface() {
            return root;
        }
        root.on_drag_move::<WorkspaceFileDrag>(cx.guarded_listener(
            |c, ev: &DragMoveEvent<WorkspaceFileDrag>, _, cx| {
                let over = ev.bounds.contains(&ev.event.position);
                if over != c.file_drop_over {
                    c.file_drop_over = over;
                    cx.notify();
                }
            },
        ))
        .on_drag_move::<ArtifactDrag>(cx.guarded_listener(
            |c, ev: &DragMoveEvent<ArtifactDrag>, _, cx| {
                let over = ev.bounds.contains(&ev.event.position);
                if over != c.file_drop_over {
                    c.file_drop_over = over;
                    cx.notify();
                }
            },
        ))
        .on_drag_move::<TerminalDrag>(cx.guarded_listener(
            |c, ev: &DragMoveEvent<TerminalDrag>, _, cx| {
                let over = ev.bounds.contains(&ev.event.position);
                if over != c.file_drop_over {
                    c.file_drop_over = over;
                    cx.notify();
                }
            },
        ))
        .on_drop(
            cx.guarded_listener(|c, drag: &WorkspaceFileDrag, window, cx| {
                let paths = drag.paths.clone();
                c.drop_explorer_paths(&paths, window, cx);
            }),
        )
        .on_drop(cx.guarded_listener(|c, drag: &ArtifactDrag, window, cx| {
            c.drop_artifact(drag, window, cx)
        }))
        .on_drop(cx.guarded_listener(|c, drag: &TerminalDrag, window, cx| {
            c.drop_terminal(drag, window, cx)
        }))
    }
}

impl Render for AgentChat {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        recur_ui::guard::view(self, window, cx, Self::render_view)
    }
}

/// Records its child's layout node, so a pass between layout and paint can read where the
/// layout put it.
pub(crate) struct LayoutTap {
    pub child: AnyElement,
    pub slot: crate::chat::LayoutSlot,
}

impl IntoElement for LayoutTap {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for LayoutTap {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let id = self.child.request_layout(window, cx);
        self.slot.set(Some(id));
        (id, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }
}
