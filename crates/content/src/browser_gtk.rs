//! The browser page on Linux: a WebKitGTK view on the `recur-webkit` thread (`webhost`). GTK 4
//! cannot place a widget in GPUI's window, so the page has a window of its own, under Recur's
//! address bar in the Observatory. There it gets WebKit's real input, IME, frame rate and
//! iframes, which the HTML preview's offscreen view (`html_gtk`) does not. The browser_screenshot
//! tool needs no input, so its pages have no window.
//!
//! The protections are macOS's: an ephemeral network session, Recur's ports blocked by the same
//! content rules and by the navigation policy, nothing loaded until the rules are attached, and
//! the picker with its message handler in a script world the page cannot reach.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures::channel::mpsc::UnboundedSender;
use futures::channel::oneshot;
use webkit6::gdk::ModifierType;
use webkit6::gio::{self, prelude::*};
use webkit6::glib::{self, Propagation};
use webkit6::prelude::*;
use webkit6::{
    LoadEvent, NavigationPolicyDecision, NetworkError, NetworkSession, PolicyDecisionType,
    PolicyError, SnapshotOptions, SnapshotRegion, UserContentFilterStore,
    UserContentInjectedFrames, UserContentManager, UserScript, UserScriptInjectionTime,
    WebProcessTerminationReason, WebView, gdk, gtk,
};

use crate::browser::{
    BrowserState, CaptureRect, LoadError, MAX_MESSAGE_BYTES, Msg, PICKER_JS, content_rules,
    is_blocked,
};
use crate::html_gtk::on_thread;

/// The picker's script world and its message handler, registered in that world only.
const WORLD: &str = "recur-capture";
const HANDLER: &str = "recurCapture";

struct View {
    web: WebView,
    /// None for a screenshot's page.
    window: Option<gtk::Window>,
    tx: UnboundedSender<Msg>,
    state: Arc<Mutex<BrowserState>>,
    ports: Vec<u16>,
    /// The content rules are attached: loads may start.
    ready: Cell<bool>,
    pending: RefCell<Option<String>>,
    /// A load was asked for and has nothing to show yet; the window comes up when it has.
    asked: Cell<bool>,
}

thread_local! {
    static VIEWS: RefCell<HashMap<u64, Rc<View>>> = RefCell::default();
}

/// A page on the WebKitGTK thread; dropping it closes its window.
pub(crate) struct Page {
    id: u64,
    state: Arc<Mutex<BrowserState>>,
}

fn with(id: u64, f: impl FnOnce(&Rc<View>) + Send + 'static) {
    on_thread(move || {
        let view = VIEWS.with(|v| v.borrow().get(&id).cloned());
        if let Some(v) = view {
            f(&v);
        }
    });
}

impl Page {
    /// `None` without a display.
    pub fn new(ports: &[u16], tx: UnboundedSender<Msg>) -> Option<Page> {
        Self::open(ports, tx, None)
    }

    /// A page without a window, `width` CSS pixels wide, running `hooks` in the page world
    /// before the page's own scripts.
    pub fn offscreen(
        ports: &[u16],
        tx: UnboundedSender<Msg>,
        hooks: &'static str,
        width: u32,
        height: u32,
    ) -> Option<Page> {
        let page = Self::open(ports, tx, Some(hooks))?;
        page.set_size(width, height);
        Some(page)
    }

    fn open(
        ports: &[u16],
        tx: UnboundedSender<Msg>,
        offscreen: Option<&'static str>,
    ) -> Option<Page> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let state = Arc::new(Mutex::new(BrowserState::default()));
        let (shared, ports) = (state.clone(), ports.to_vec());
        on_thread(move || {
            let view = View::build(ports, tx, shared, offscreen);
            VIEWS.with(|v| v.borrow_mut().insert(id, view));
        })
        .then_some(Page { id, state })
    }

    pub fn load(&self, url: &str) {
        let url = url.to_string();
        with(self.id, move |v| {
            // WebKitGTK connects to a page's server before it asks the policy.
            if is_blocked(&url, &v.ports) {
                v.web.stop_loading();
                return v.send(Msg::Failed(LoadError::Blocked));
            }
            v.asked.set(true);
            if v.ready.get() {
                v.web.load_uri(&url);
            } else {
                *v.pending.borrow_mut() = Some(url);
            }
        });
    }

    /// Back (`-1`), forward (`1`) or reload (`0`).
    pub fn go(&self, dir: i32) {
        with(self.id, move |v| match dir {
            d if d < 0 => v.web.go_back(),
            d if d > 0 => v.web.go_forward(),
            _ => v.web.reload(),
        });
    }

    pub fn stop(&self) {
        with(self.id, |v| v.web.stop_loading());
    }

    /// Brings the page's window to the front.
    pub fn show(&self) {
        with(self.id, |v| v.show());
    }

    pub fn state(&self) -> BrowserState {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_picking(&self, on: bool) {
        with(self.id, move |v| {
            if on {
                v.show();
            }
            let js = if on {
                "window.__recurCapture && __recurCapture.start()"
            } else {
                "window.__recurCapture && __recurCapture.stop()"
            };
            v.web
                .evaluate_javascript(js, Some(WORLD), None, gio::Cancellable::NONE, |_| {});
        });
    }

    /// Runs `js` in the page world; its string result, or empty. The page controls it.
    pub fn eval_page(&self, js: &str) -> oneshot::Receiver<String> {
        let (tx, rx) = oneshot::channel();
        let js = js.to_string();
        with(self.id, move |v| {
            v.web
                .evaluate_javascript(&js, None, None, gio::Cancellable::NONE, move |res| {
                    let s = res.ok().filter(|v| v.is_string());
                    let _ = tx.send(s.map(|v| v.to_str().to_string()).unwrap_or_default());
                });
        });
        rx
    }

    /// A PNG of `rect` (CSS px, as the picker reports it), or `None` when the snapshot fails.
    pub fn snapshot(&self, rect: CaptureRect) -> oneshot::Receiver<Option<Vec<u8>>> {
        let (tx, rx) = oneshot::channel();
        with(self.id, move |v| {
            let css = f64::from(v.web.width().max(1));
            v.pixels(move |img| {
                let png = img.and_then(|img| {
                    let scale = f64::from(img.width()) / css;
                    let at = |n: f64| (n * scale).round().max(0.) as u32;
                    let cut = image::imageops::crop_imm(
                        &img,
                        at(rect.x),
                        at(rect.y),
                        at(rect.width),
                        at(rect.height),
                    )
                    .to_image();
                    let mut out = std::io::Cursor::new(Vec::new());
                    cut.write_to(&mut out, image::ImageFormat::Png).ok()?;
                    Some(out.into_inner())
                });
                let _ = tx.send(png);
            });
        });
        rx
    }

    /// Lays an offscreen page out at `width` x `height` CSS pixels.
    pub fn set_size(&self, width: u32, height: u32) {
        with(self.id, move |v| {
            v.web
                .size_allocate(&gtk::Allocation::new(0, 0, width as i32, height as i32), -1);
        });
    }

    /// The laid out page's pixels.
    pub fn image(&self) -> oneshot::Receiver<Option<image::RgbaImage>> {
        let (tx, rx) = oneshot::channel();
        with(self.id, move |v| {
            v.pixels(move |img| {
                let _ = tx.send(img);
            })
        });
        rx
    }

    pub fn remove(self) {}
}

impl Drop for Page {
    fn drop(&mut self) {
        let id = self.id;
        on_thread(move || {
            let view = VIEWS.with(|v| v.borrow_mut().remove(&id));
            if let Some(w) = view.as_ref().and_then(|v| v.window.as_ref()) {
                w.destroy();
            }
        });
    }
}

impl View {
    fn build(
        ports: Vec<u16>,
        tx: UnboundedSender<Msg>,
        state: Arc<Mutex<BrowserState>>,
        offscreen: Option<&'static str>,
    ) -> Rc<View> {
        let ucm = UserContentManager::new();
        if let Some(hooks) = offscreen {
            ucm.add_script(&UserScript::new(
                hooks,
                UserContentInjectedFrames::TopFrame,
                UserScriptInjectionTime::Start,
                &[],
                &[],
            ));
        } else {
            ucm.register_script_message_handler(HANDLER, Some(WORLD));
            ucm.add_script(&UserScript::for_world(
                PICKER_JS,
                UserContentInjectedFrames::TopFrame,
                UserScriptInjectionTime::End,
                WORLD,
                &[],
                &[],
            ));
        }
        let web = WebView::builder()
            .network_session(&NetworkSession::new_ephemeral())
            .user_content_manager(&ucm)
            .build();
        let window = offscreen.is_none().then(|| {
            gtk::Window::builder()
                .title("Browser")
                .default_width(1200)
                .default_height(860)
                .hide_on_close(true)
                .child(&web)
                .build()
        });
        let view = Rc::new(View {
            web,
            window,
            tx,
            state,
            ports,
            ready: Cell::new(false),
            pending: RefCell::default(),
            asked: Cell::new(false),
        });
        view.connect(&ucm);
        view.attach_rules(ucm);
        view
    }

    fn send(&self, msg: Msg) {
        let _ = self.tx.unbounded_send(msg);
    }

    fn show(&self) {
        if let Some(w) = &self.window {
            w.present();
        }
    }

    /// Copies what the page shows to where the UI reads it.
    fn changed(&self, loading: Option<bool>) {
        let title = self.web.title().map(String::from).unwrap_or_default();
        if let Some(w) = &self.window {
            w.set_title(Some(if title.is_empty() { "Browser" } else { &title }));
        }
        let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        *s = BrowserState {
            url: self.web.uri().map(String::from).unwrap_or_default(),
            title,
            loading: loading.unwrap_or(s.loading),
            can_go_back: self.web.can_go_back(),
            can_go_forward: self.web.can_go_forward(),
            error: None,
        };
        drop(s);
        self.send(Msg::Changed);
    }

    fn connect(self: &Rc<Self>, ucm: &UserContentManager) {
        let weak = Rc::downgrade(self);
        let on = move |f: &dyn Fn(&Rc<View>)| {
            if let Some(v) = Weak::upgrade(&weak) {
                f(&v);
            }
        };
        let web = &self.web;
        let v = on.clone();
        web.connect_uri_notify(move |_| v(&|v| v.changed(None)));
        let v = on.clone();
        web.connect_title_notify(move |_| v(&|v| v.changed(None)));
        let v = on.clone();
        web.connect_load_changed(move |_, ev| {
            v(&|v| match ev {
                LoadEvent::Started => {
                    v.changed(Some(true));
                    v.send(Msg::Started);
                }
                LoadEvent::Committed => {
                    v.changed(None);
                    if v.asked.take() {
                        v.show();
                    }
                }
                LoadEvent::Finished => v.changed(Some(false)),
                _ => {}
            })
        });
        let v = on.clone();
        web.connect_load_failed(move |_, _, _, e| {
            if let Some(e) = failure(e) {
                v(&|v| v.send(Msg::Failed(e.clone())));
            }
            true
        });
        let v = on.clone();
        web.connect_web_process_terminated(move |_, why| {
            let why = match why {
                WebProcessTerminationReason::ExceededMemoryLimit => "The page ran out of memory.",
                _ => "The page crashed.",
            };
            v(&|v| v.send(Msg::Failed(LoadError::Failed(why.into()))));
        });
        // `target=_blank` and `window.open` load here instead of a new window (below).
        web.connect_create(|_, _| None);
        let weak = Rc::downgrade(self);
        web.connect_decide_policy(move |web, decision, ty| {
            let new_window = ty == PolicyDecisionType::NewWindowAction;
            if ty != PolicyDecisionType::NavigationAction && !new_window {
                return false;
            }
            let uri = decision
                .downcast_ref::<NavigationPolicyDecision>()
                .and_then(|d| d.navigation_action())
                .and_then(|a| a.request())
                .and_then(|r| r.uri())
                .map(String::from)
                .unwrap_or_default();
            let scheme = uri.split(':').next().unwrap_or_default();
            let known = ["http", "https", "about", "data", "blob"]
                .iter()
                .any(|s| scheme.eq_ignore_ascii_case(s));
            let view = weak.upgrade();
            let blocked = view.as_ref().is_none_or(|v| is_blocked(&uri, &v.ports));
            if known && !blocked && !new_window {
                decision.use_();
                return true;
            }
            decision.ignore();
            if known && !blocked {
                web.load_uri(&uri);
            }
            // WebKitGTK does not say which frame navigates: it is the page's own while the load
            // asked for has not begun to show.
            if blocked
                && let Some(v) = view
                && v.asked.get()
            {
                v.send(Msg::Failed(LoadError::Blocked));
            }
            true
        });
        let v = on.clone();
        ucm.connect_script_message_received(Some(HANDLER), move |_, value| {
            let body = value.to_str();
            if value.is_string() && body.len() <= MAX_MESSAGE_BYTES {
                v(&|v| v.send(Msg::Picker(body.to_string())));
            }
        });
        if let Some(window) = &self.window {
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            keys.connect_key_pressed(move |_, key, _, mods| {
                let used = Cell::new(false);
                on(&|v| used.set(v.key(key, mods)));
                if used.get() {
                    Propagation::Stop
                } else {
                    Propagation::Proceed
                }
            });
            window.add_controller(keys);
        }
    }

    /// The window's shortcuts: Recur does not see keys pressed in it.
    fn key(&self, key: gdk::Key, mods: ModifierType) -> bool {
        let (ctrl, shift, alt) = (
            ModifierType::CONTROL_MASK,
            ModifierType::SHIFT_MASK,
            ModifierType::ALT_MASK,
        );
        let mods = mods & (ctrl | shift | alt | ModifierType::SUPER_MASK);
        match key.to_lower() {
            gdk::Key::l if mods == ctrl => self.send(Msg::FocusAddress),
            gdk::Key::c if mods == ctrl | shift => self.send(Msg::ToggleCapture),
            gdk::Key::r if mods == ctrl => self.web.reload(),
            gdk::Key::F5 if mods.is_empty() => self.web.reload(),
            gdk::Key::Left if mods == alt => self.web.go_back(),
            gdk::Key::Right if mods == alt => self.web.go_forward(),
            gdk::Key::w if mods == ctrl => {
                if let Some(w) = &self.window {
                    w.close();
                }
            }
            _ => return false,
        }
        true
    }

    /// Compiles the content rules and attaches them, then starts the load asked for meanwhile.
    /// Until then nothing loads; rules that do not compile leave the page blank.
    fn attach_rules(self: &Rc<Self>, ucm: UserContentManager) {
        if self.ports.is_empty() {
            self.ready.set(true);
            return;
        }
        // The identifier is a file name: one per page, so that two never write the same one.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = format!(
            "{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let dir = glib::user_cache_dir().join("recur").join("browser-rules");
        let store = UserContentFilterStore::new(&dir.to_string_lossy());
        let rules = glib::Bytes::from_owned(content_rules(&self.ports).into_bytes());
        let weak = Rc::downgrade(self);
        let (saved, name) = (store.clone(), id.clone());
        store.save(&id, &rules, gio::Cancellable::NONE, move |res| {
            let Some(v) = weak.upgrade() else { return };
            match res {
                Ok(filter) => {
                    ucm.add_filter(&filter);
                    saved.remove(&name, gio::Cancellable::NONE, |_| {});
                    v.ready.set(true);
                    if let Some(url) = v.pending.borrow_mut().take() {
                        v.web.load_uri(&url);
                    }
                }
                Err(e) => v.send(Msg::Failed(LoadError::Failed(e.to_string()))),
            }
        });
    }

    /// What the view shows, as straight RGBA.
    fn pixels(&self, done: impl FnOnce(Option<image::RgbaImage>) + 'static) {
        self.web.snapshot(
            SnapshotRegion::Visible,
            SnapshotOptions::NONE,
            gio::Cancellable::NONE,
            move |res| {
                done(res.ok().and_then(|texture| {
                    let mut dl = gdk::TextureDownloader::new(&texture);
                    dl.set_format(gdk::MemoryFormat::R8g8b8a8);
                    let (bytes, stride) = dl.download_bytes();
                    let (w, h) = (texture.width() as usize, texture.height() as usize);
                    let mut rgba = Vec::with_capacity(w * h * 4);
                    for row in 0..h {
                        rgba.extend_from_slice(&bytes[row * stride..row * stride + w * 4]);
                    }
                    image::RgbaImage::from_raw(w as u32, h as u32, rgba)
                }));
            },
        );
    }
}

/// Why the page's own load failed; `None` when another load replaced it or the policy refused it.
fn failure(e: &glib::Error) -> Option<LoadError> {
    use gio::IOErrorEnum as Io;
    if e.matches(NetworkError::Cancelled)
        || e.matches(PolicyError::FrameLoadInterruptedByPolicyChange)
    {
        return None;
    }
    let unreachable = e.kind::<gio::ResolverError>().is_some()
        || matches!(
            e.kind::<Io>(),
            Some(
                Io::ConnectionRefused
                    | Io::BrokenPipe
                    | Io::HostNotFound
                    | Io::HostUnreachable
                    | Io::NetworkUnreachable
                    | Io::TimedOut
            )
        );
    Some(if unreachable {
        LoadError::Unreachable
    } else {
        LoadError::Failed(e.message().to_string())
    })
}
