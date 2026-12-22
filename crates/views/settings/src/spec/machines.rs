//! Settings > Machines: remote control of this machine, the list of others, and a machine's own
//! settings.

use std::sync::Arc;

use gpui::TestAppContext;
use parking_lot::Mutex;
use recur_domain::{CompatibleProvider, REDACTED, Settings};
use recur_services::Error;
use recur_services::api::{ChatGPTLogin, ChatGPTStatus, ClaudeStatus, HostJob, HostPlan};
use recur_services::fake::{Fake, Overrides, Seed};
use recur_services::machines::{HostStatus, Known, MachineState, PairedDevice};
use recur_ui::widgets::ToastKind;

use super::harness::{S, plain, with};
use super::openai::held;

fn listening(devices: Vec<PairedDevice>) -> HostStatus {
    HostStatus {
        name: "mac".into(),
        app: "0.7.2".into(),
        listen: Some("127.0.0.1:7391".into()),
        error: None,
        node: None,
        devices,
    }
}

fn device(id: &str, name: &str, kind: &str) -> PairedDevice {
    PairedDevice {
        id: id.into(),
        name: name.into(),
        kind: kind.into(),
        last_seen: 0,
    }
}

fn open(s: &mut S) {
    s.open_settings();
    s.section("Machines");
}

/// Shows the machine `mini`, whose settings are `set`; `host` answers its calls.
fn mini(s: &mut S, set: Settings, host: &Arc<Fake>) -> String {
    let empty = Seed {
        projects: Vec::new(),
        workspaces: Vec::new(),
        prs: Vec::new(),
        inbox: Vec::new(),
        ..Seed::e2e()
    };
    let key = s.fake.add_machine("mini", MachineState::Connected, empty);
    host.with_seed(|seed| seed.settings = set.clone());
    s.fake.machines().set_services(&key, host.services());
    let known = Known {
        settings: set,
        ..Known::default()
    };
    s.fake.machines().set_known(&key, known);
    s.fake.set_machine_state(&key, MachineState::Connected);
    s.settle();
    key
}

#[gpui::test]
async fn remote_control_turns_on_and_shows_where_it_listens(cx: &mut TestAppContext) {
    let mut s = plain(cx);
    open(&mut s);
    assert!(!s.has("btn:Pair a desktop"), "off: nothing to pair with");
    s.click("tog:allow remote control:false");
    assert!(s.saved().remote_control);
    *s.fake.host().status.lock() = listening(Vec::new());
    assert!(s.until(|s| s.has("status-head:Ok:Listening on 127.0.0.1:7391")));

    *s.fake.host().status.lock() = HostStatus {
        error: Some("127.0.0.1:7391: Address already in use".into()),
        ..HostStatus::default()
    };
    s.wait(2100);
    assert!(s.has("status-head:Bad:Not listening"));
    assert!(s.has("remote-error=127.0.0.1:7391: Address already in use"));

    s.fill("inp:Remote control address", "100.101.102.103:7391");
    s.keys("enter");
    assert_eq!(s.saved().remote_listen, "100.101.102.103:7391");
}

#[gpui::test]
async fn pairing_shows_a_code_until_it_is_used(cx: &mut TestAppContext) {
    let mut s = with(
        cx,
        |sd| sd.settings.remote_control = true,
        Overrides::default(),
    );
    *s.fake.host().status.lock() = listening(Vec::new());
    open(&mut s);
    *s.fake.host().pair_error.lock() = Some("too many codes".into());
    s.click("btn:Pair a desktop");
    assert!(!s.has("pair-code=ABCD-EFGH"));
    s.click("btn:Pair a desktop");
    assert!(s.has("pair-code=ABCD-EFGH"));
    assert!(!s.has("pair-qr"), "a desktop types it");
    s.fake
        .host()
        .status
        .lock()
        .devices
        .push(device("d1", "laptop", "desktop"));
    s.wait(2100);
    assert!(!s.has("pair-code=ABCD-EFGH"), "used");
    assert!(s.toasted(ToastKind::Success, "Device paired"));
    assert!(s.has("set-row:device:laptop"));
}

#[gpui::test]
async fn a_desktop_gets_one_link_to_paste(cx: &mut TestAppContext) {
    let mut s = with(
        cx,
        |sd| sd.settings.remote_control = true,
        Overrides::default(),
    );
    *s.fake.host().status.lock() = HostStatus {
        node: Some("ab12".into()),
        ..listening(Vec::new())
    };
    open(&mut s);
    assert!(s.has("status-head:Ok:Ready to pair"));
    s.click("btn:Pair a desktop");
    assert!(s.has("pair-code=ABCD-EFGH") && !s.has("pair-qr"));
    s.click("btn:Copy pairing");
    let copied = s.cx.read_from_clipboard().and_then(|c| c.text());
    assert_eq!(
        copied.as_deref(),
        Some("https://recur.build/pair/#pair=ABCD-EFGH&host=ab12")
    );
}

#[gpui::test]
async fn a_pasted_link_adds_the_machine(cx: &mut TestAppContext) {
    let mut s = plain(cx);
    open(&mut s);
    s.click("btn:Add machine…");
    assert!(s.has("inp:Pairing link"), "the first way");
    s.fill("inp:Pairing link", "mini");
    s.click("btn:Add machine");
    assert!(s.has("machine-add-error=That is not a pairing link. It looks like https://recur.build/pair/#pair=ABCD-EFGH&host=…, from Settings > Machines > Pair a desktop on the other machine, or from recur host pair there."));
    s.fill(
        "inp:Pairing link",
        "https://recur.build/pair/#pair=ABCD-EFGH&host=ab12",
    );
    s.click("btn:Add machine");
    assert!(s.toasted(ToastKind::Success, "added"));
    assert!(s.has("set-row:machine:iroh://ab12"));

    s.click("btn:Add machine…");
    s.click("btn:Connect by address instead");
    s.fill(
        "inp:Machine address",
        "https://mini.tail.ts.net/#pair=WXYZ-2345",
    );
    s.click("btn:Add machine");
    assert!(
        s.has("set-row:machine:wss://mini.tail.ts.net"),
        "a link needs no code"
    );
}

#[gpui::test]
async fn the_relay_is_n0s_unless_one_is_given(cx: &mut TestAppContext) {
    let mut s = with(
        cx,
        |sd| sd.settings.remote_control = true,
        Overrides::default(),
    );
    *s.fake.host().status.lock() = listening(Vec::new());
    open(&mut s);
    assert!(!s.has("inp:Relay address"));
    s.click("btn:Relay Your own or paid relay");
    assert_eq!(s.saved().remote_relay, "", "nothing to save yet");
    s.fill("inp:Relay address", "https://relay.example.com");
    s.keys("enter");
    s.fill("inp:Relay token", "paid");
    s.keys("enter");
    assert_eq!(s.saved().remote_relay, "https://relay.example.com");
    assert_eq!(s.saved().remote_relay_token, "paid");
    s.click("btn:Relay Off");
    assert_eq!(s.saved().remote_relay, "off");
    assert!(!s.has("inp:Relay address"));
    s.click("btn:Relay n0 (free)");
    assert_eq!(s.saved().remote_relay, "");
}

#[gpui::test]
async fn a_phone_needs_an_address_it_can_open(cx: &mut TestAppContext) {
    let mut s = with(
        cx,
        |sd| sd.settings.remote_control = true,
        Overrides::default(),
    );
    *s.fake.host().status.lock() = listening(Vec::new());
    open(&mut s);
    s.click("btn:Pair a phone");
    s.click("btn:Show code");
    assert!(
        !s.has("pair-code=ABCD-EFGH"),
        "a phone cannot open a loopback address"
    );
    s.fill("inp:Address for phones", "https://mini.tail.ts.net");
    s.click("btn:Show code");
    assert!(s.has("pair-code=ABCD-EFGH") && s.has("pair-qr"));
    s.click("btn:Done pairing");
    assert!(!s.has("pair-code=ABCD-EFGH"));
}

#[gpui::test]
async fn a_phone_opens_the_website_page_without_an_address(cx: &mut TestAppContext) {
    let mut s = with(
        cx,
        |sd| sd.settings.remote_control = true,
        Overrides::default(),
    );
    *s.fake.host().status.lock() = HostStatus {
        node: Some("ab12".into()),
        ..listening(Vec::new())
    };
    open(&mut s);
    s.click("btn:Pair a phone");
    assert!(
        s.has("pair-code=ABCD-EFGH") && s.has("pair-qr"),
        "no address asked"
    );
    s.click("btn:Use a Tailscale address");
    assert!(!s.has("pair-code=ABCD-EFGH"));
    s.click("btn:Show code");
    assert!(
        !s.has("pair-code=ABCD-EFGH"),
        "the address is the point here"
    );
    s.fill("inp:Address for phones", "https://mini.tail.ts.net");
    s.click("btn:Show code");
    assert!(s.has("pair-code=ABCD-EFGH") && s.has("pair-qr"));
}

#[gpui::test]
async fn revoking_a_device_asks_first(cx: &mut TestAppContext) {
    let mut s = plain(cx);
    *s.fake.host().status.lock() = listening(vec![
        device("d1", "laptop", "desktop"),
        device("d2", "phone", "phone"),
    ]);
    open(&mut s);
    s.click("btn:Revoke phone");
    assert_eq!(s.fake.host().status.lock().devices.len(), 2);
    s.click("btn:Cancel revoke");
    s.click("btn:Revoke phone");
    s.click("btn:Yes, revoke");
    let left = s.fake.host().status.lock().devices.clone();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id, "d1");
    assert!(!s.has("set-row:device:phone"));
}

#[gpui::test]
async fn adding_a_machine_says_why_it_failed(cx: &mut TestAppContext) {
    let mut s = plain(cx);
    open(&mut s);
    s.click("btn:Add machine…");
    s.click("btn:Connect by address instead");
    s.click("btn:Add machine");
    assert!(s.fake.services().machines.list().is_empty(), "needs both");
    s.fill("inp:Machine address", "ssh://me@mini");
    s.fill("inp:Pairing code", "ABCD-EFGH");
    let said = "ssh: connect to host mini port 22: Connection refused";
    *s.fake.machines().add_error.lock() = Some(said.into());
    s.click("btn:Add machine");
    assert!(s.has(&format!("machine-add-error={said}")));
    s.fill("inp:Pairing code", "WXYZ-2345");
    assert!(!s.has(&format!("machine-add-error={said}")), "edited");
    s.click("btn:Add machine");
    assert!(s.toasted(ToastKind::Success, "added"));
    assert!(!s.has("form-modal:AddMachine"), "closed once added");
    assert_eq!(s.fake.services().machines.list().len(), 1);
    assert!(s.has("set-row:machine:ssh://me@mini"));
}

#[gpui::test]
async fn a_machine_is_renamed_retried_and_forgotten(cx: &mut TestAppContext) {
    let mut s = plain(cx);
    let host = Fake::fresh(Overrides::default());
    let key = mini(&mut s, Settings::default(), &host);
    open(&mut s);
    s.fake
        .set_machine_state(&key, MachineState::Offline("no route to host".into()));
    assert!(s.has("machine-why=no route to host"));
    s.click("btn:Retry");
    assert_eq!(s.fake.machines().retried.lock()[0], key);

    s.click("btn:Open mini");
    s.section("Agents");
    assert!(s.has("machine-settings:offline"), "settings need it here");
    s.section("Overview");
    s.fill("inp:Machine name", "Mac mini");
    s.keys("enter");
    assert_eq!(s.fake.services().machines.list()[0].name, "Mac mini");

    s.click("btn:Forget");
    s.click("btn:Cancel forget");
    s.click("btn:Forget");
    s.click("btn:Yes, forget");
    assert!(s.fake.services().machines.list().is_empty());
    assert!(s.has("btn:Add machine…"), "back to the list");
}

#[gpui::test]
async fn a_refused_machine_names_the_side_to_update(cx: &mut TestAppContext) {
    let mut s = plain(cx);
    let host = Fake::fresh(Overrides::default());
    let key = mini(&mut s, Settings::default(), &host);
    open(&mut s);
    let why = "The two Recur versions do not match: update Recur on mini (it is 0.7.2).";
    s.fake
        .set_machine_state(&key, MachineState::Refused(why.into()));
    assert!(s.has(&format!("machine-why={why}")));
    assert!(!s.has("btn:Retry"), "trying again cannot help");
}

#[gpui::test]
async fn another_machines_settings_are_saved_there(cx: &mut TestAppContext) {
    let mut s = plain(cx);
    let host = Fake::fresh(Overrides::default());
    mini(
        &mut s,
        Settings {
            max_agents: 8,
            ..Settings::default()
        },
        &host,
    );
    let mine = s.saved();
    open(&mut s);
    s.click("btn:Open mini");
    s.section("Agents");
    s.click("tog:toggle bypass permissions:false");
    s.section("General");
    s.fill("inp:Max concurrent agents", "3");
    s.keys("enter");
    s.fill("inp:Permission request time limit in minutes", "15");
    s.keys("enter");
    let theirs = host.with_seed(|s| s.settings.clone());
    assert!(theirs.bypass_permissions);
    assert_eq!(theirs.max_agents, 3);
    assert_eq!(theirs.permission_timeout_minutes, 15);
    assert_eq!(s.saved(), mine, "this machine's are its own");
}

#[gpui::test]
async fn a_stored_key_is_never_shown_and_kept_when_untouched(cx: &mut TestAppContext) {
    let tested = Arc::new(Mutex::new(Vec::<String>::new()));
    let (t, p) = (Arc::clone(&tested), Arc::clone(&tested));
    let mut s = plain(cx);
    let host = Fake::fresh(
        Overrides::default()
            .test_codex_key(move |_, (key, _)| {
                t.lock().push(key);
                Ok(Default::default())
            })
            .test_compatible_provider(move |_, provider| {
                p.lock().push(provider.api_key);
                Ok(Default::default())
            }),
    );
    let set = Settings {
        codex_api_key: REDACTED.into(),
        codex_chat_gpt_auth: false,
        compatible_providers: vec![CompatibleProvider {
            id: "groq".into(),
            name: "Groq".into(),
            base_url: "https://api.groq.com".into(),
            api_key: REDACTED.into(),
            models: vec![recur_domain::CompatibleModel {
                id: "llama".into(),
                label: "Llama".into(),
                context_window: 128_000,
                flags: Vec::new(),
            }],
            ..Default::default()
        }],
        ..Settings::default()
    };
    mini(&mut s, set, &host);
    open(&mut s);
    s.click("btn:Open mini");
    s.section("Agents");
    let field = |s: &mut S, key: &str| {
        let view = s.cx.update(|_, cx| {
            let v = crate::view::SettingsView::current(cx).unwrap();
            v.read(cx).machines.detail_for_spec().unwrap()
        });
        view.read_with(s.cx, |v, cx| v.field_value(key, cx))
    };
    s.reveal("inp:Codex API key");
    assert_eq!(field(&mut s, "codex-key"), "", "never its value");

    // A save elsewhere on the page carries the marker, which the host reads as "keep".
    s.click("tog:toggle bypass permissions:false");
    let theirs = host.with_seed(|s| s.settings.clone());
    assert_eq!(theirs.codex_api_key, REDACTED);
    assert_eq!(theirs.compatible_providers[0].api_key, REDACTED);

    // Testing without typing tests the stored one.
    s.click("inp:Codex API key");
    s.click("btn:Test");
    assert_eq!(*tested.lock(), [REDACTED]);

    s.fill("inp:Codex API key", "sk-new");
    s.click("btn:Save");
    let theirs = host.with_seed(|s| s.settings.clone());
    assert_eq!(theirs.codex_api_key, "sk-new");
    assert_eq!(theirs.compatible_providers[0].api_key, REDACTED);
}

#[gpui::test]
async fn sign_ins_run_from_here(cx: &mut TestAppContext) {
    let methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let m = Arc::clone(&methods);
    let mut s = plain(cx);
    let host = Fake::fresh(
        Overrides::default()
            .get_chat_gpt_status(|_, ()| Ok(ChatGPTStatus::default()))
            .start_chat_gpt_login(move |_, (_, method)| {
                m.lock().push(method);
                Ok(ChatGPTLogin {
                    login_id: "l1".into(),
                    auth_url: "https://auth.openai.com/device".into(),
                    method: "headless".into(),
                    user_code: "WXYZ-1234".into(),
                })
            })
            .wait_chat_gpt_login(held())
            .get_claude_status(|_, ()| {
                Ok(ClaudeStatus {
                    error: "Not signed in".into(),
                    version: "2.1".into(),
                    ..Default::default()
                })
            })
            .github_login(|_, ()| Err(Error::new("not logged in"))),
    );
    mini(&mut s, Settings::default(), &host);
    open(&mut s);
    s.click("btn:Open mini");
    s.section("Agents");
    assert!(s.has("status-head:Bad:Not signed in"), "Claude and GitHub");
    s.click("btn:Continue with ChatGPT");
    assert_eq!(*methods.lock(), ["headless"], "no callback reaches mini");
    assert!(s.has("chatgpt-code=WXYZ-1234"));
    assert!(s.has("inp:ChatGPT sign-in link"));
    assert!(
        !s.has("btn:Sign in with ChatGPT"),
        "Codex's browser sign-in needs mini's own browser"
    );
}

#[gpui::test]
async fn a_machine_has_its_own_sections_in_the_nav(cx: &mut TestAppContext) {
    let mut s = plain(cx);
    let host = Fake::fresh(Overrides::default());
    mini(&mut s, Settings::default(), &host);
    s.open_settings();
    s.section("General");
    assert!(s.has("tog:toggle terminals page:false"));
    s.section("Machines");
    s.click("btn:Open mini");
    assert!(s.has("set-nav:All settings") && s.has("set-nav:Overview:on"));
    assert!(!s.has("set-nav:Appearance") && !s.has("set-nav:Sandboxes"));

    s.section("General");
    assert!(s.has("inp:Max concurrent agents"));
    assert!(
        !s.has("tog:toggle terminals page:false"),
        "this window's own"
    );

    s.section("Pull requests");
    s.click("tog:Conventional Commits:false");
    assert!(host.with_seed(|s| s.settings.conventional_commits));
    assert!(!s.saved().conventional_commits, "saved there only");

    s.click("set-nav:All settings");
    assert!(s.has("set-nav:Machines:on") && s.has("btn:Open mini"));
}

#[gpui::test]
async fn copying_settings_writes_them_there(cx: &mut TestAppContext) {
    let mut s = with(
        cx,
        |sd| {
            let set = &mut sd.settings;
            set.max_agents = 3;
            set.model_agent = "cursor/composer-2.5".into();
            set.cursor_api_key = "key_local".into();
            set.new_projects_dir = "/Users/me/src".into();
            set.mcp_servers = vec![recur_domain::McpServer {
                id: "fs".into(),
                transport: "stdio".into(),
                command: "/opt/bin/fs-mcp".into(),
                enabled: true,
                ..Default::default()
            }];
        },
        Overrides::default(),
    );
    let host = Fake::fresh(Overrides::default());
    mini(
        &mut s,
        Settings {
            max_agents: 8,
            ..Settings::default()
        },
        &host,
    );
    let mine = s.saved();
    open(&mut s);
    s.click("btn:Open mini");
    s.click("btn:Copy settings");
    assert!(s.has(
        "copy-note=Agent / Coder stays on claude-code/claude-sonnet-5-5: Cursor isn't set up on mini."
    ));
    assert!(s.has("copy-note=fs runs /opt/bin/fs-mcp, which may not exist on mini."));
    assert!(s.has("tog:copy API keys:false"), "keys only when chosen");
    s.click("btn:Copy:on");
    assert!(s.toasted(ToastKind::Success, "Settings saved"));
    assert!(!s.has("copy-modal"));
    let theirs = host.with_seed(|s| s.settings.clone());
    assert_eq!(theirs.max_agents, 3);
    assert_eq!(theirs.mcp_servers, mine.mcp_servers);
    assert!(theirs.model_agent.is_empty(), "no Cursor there");
    assert!(theirs.cursor_api_key.is_empty() && theirs.new_projects_dir.is_empty());
    assert_eq!(s.saved(), mine);
}

#[gpui::test]
async fn the_add_modal_is_reached_by_tab_and_closed_by_escape(cx: &mut TestAppContext) {
    let mut s = plain(cx);
    open(&mut s);
    s.click("btn:Add machine…");
    s.type_text("mini");
    s.keys("escape");
    assert!(!s.has("form-modal:AddMachine"));
    s.click("btn:Add machine…");
    s.click("btn:Connect by address instead");
    s.click("inp:Pairing code");
    s.type_text("ABCD-EFGH");
    s.keys("shift-tab");
    s.type_text("ssh://me@mini");
    s.click("btn:Add machine");
    assert!(s.toasted(ToastKind::Success, "added"));
    assert!(
        s.has("set-row:machine:ssh://me@mini"),
        "shift-tab reached the address"
    );
}

/// A Manager with a machine, as the list shows them.
fn managed(s: &mut S) -> (String, String) {
    let empty = || Seed {
        projects: Vec::new(),
        workspaces: Vec::new(),
        prs: Vec::new(),
        inbox: Vec::new(),
        ..Seed::e2e()
    };
    let m = s.fake.add_machine("mini", MachineState::Connected, empty());
    let box_ = s
        .fake
        .add_machine("big box", MachineState::Connected, empty());
    s.fake.machines().set_manager_of(&m, false);
    s.fake.machines().set_via(&box_, &m, false);
    s.fake.set_machine_state(&m, MachineState::Connected);
    s.settle();
    (m, box_)
}

#[gpui::test]
async fn choosing_a_manager_asks_whether_it_may_run_things_here(cx: &mut TestAppContext) {
    let mut s = plain(cx);
    open(&mut s);
    assert!(!s.has("inp:Manager address"));
    s.click("btn:Use another Manager");
    s.click("btn:Cancel form");
    s.click("btn:Use another Manager");
    assert!(
        s.has("tog:let it run things on this machine:false"),
        "off unless it is turned on"
    );
    s.click("btn:Use as Manager");
    assert!(s.fake.services().machines.manager().is_none(), "needs both");
    s.fill("inp:Manager address", "ssh://me@mini");
    s.fill("inp:Manager code", "ABCD-EFGH");
    let said = "wrong or expired code";
    *s.fake.machines().add_error.lock() = Some(said.into());
    s.click("btn:Use as Manager");
    assert!(s.has(&format!("manager-error={said}")));
    s.fill("inp:Manager code", "WXYZ-2345");
    assert!(!s.has(&format!("manager-error={said}")), "edited");
    s.click("btn:Use as Manager");
    assert!(s.toasted(ToastKind::Success, "manages your machines"));
    let m = s.fake.services().machines.manager().unwrap();
    assert!(!m.offer);
    assert!(s.has("set-row:manager") && !s.has("inp:Manager address"));
    assert!(
        !s.has("set-row:machine:ssh://me@mini"),
        "not among the machines"
    );
}

/// Machines this app is paired with: `mini` is connected, `laptop` offline, and a sandbox and a
/// machine that dials in here could never be the Manager.
fn paired(s: &mut S) -> String {
    let empty = || Seed {
        projects: Vec::new(),
        workspaces: Vec::new(),
        prs: Vec::new(),
        inbox: Vec::new(),
        ..Seed::e2e()
    };
    let mini = s.fake.add_machine("mini", MachineState::Connected, empty());
    let offline = MachineState::Offline("no route to host".into());
    s.fake.add_machine("laptop", offline, empty());
    let sandbox = s.fake.add_machine("box", MachineState::Connected, empty());
    s.fake.machines().set_sandbox(&sandbox);
    let dialed = s
        .fake
        .add_machine("runner", MachineState::Connected, empty());
    s.fake.machines().set_via(&dialed, "", true);
    s.fake.set_machine_state(&mini, MachineState::Connected);
    s.settle();
    mini
}

#[gpui::test]
async fn the_manager_is_picked_from_paired_machines_without_a_code(cx: &mut TestAppContext) {
    let mut s = plain(cx);
    let mini = paired(&mut s);
    open(&mut s);
    s.click("btn:Use another Manager");
    assert!(s.has("set-row:manager-pick:mini") && s.has("set-row:manager-pick:laptop"));
    assert!(!s.has("set-row:manager-pick:box") && !s.has("set-row:manager-pick:runner"));
    assert!(
        !s.has("inp:Manager address"),
        "no code for a paired machine"
    );
    assert!(s.has("pick-why=no route to host. It can be the Manager once it is connected."));
    s.click("btn:Use laptop");
    assert!(s.fake.services().machines.manager().is_none(), "offline");

    let said = "mini is not connected.";
    *s.fake.machines().add_error.lock() = Some(said.into());
    s.click("btn:Use mini");
    assert!(s.has(&format!("manager-error={said}")));
    s.click("tog:let it run things on this machine:false");
    s.click("btn:Use mini");
    assert!(s.toasted(ToastKind::Success, "mini manages your machines"));
    let m = s.fake.services().machines.manager().unwrap();
    assert!(m.key == mini && m.offer);
    assert!(!s.has("form-modal:Manager") && s.has("set-row:manager"));
}

#[gpui::test]
async fn a_new_machine_is_still_paired_by_address_and_code(cx: &mut TestAppContext) {
    let mut s = plain(cx);
    let mini = paired(&mut s);
    open(&mut s);
    s.click("btn:Use another Manager");
    s.click("btn:Add a new machine");
    assert!(s.has("inp:Manager address") && !s.has("set-row:manager-pick:mini"));
    s.click("btn:Back to paired machines");
    assert!(!s.has("inp:Manager address") && s.has("set-row:manager-pick:mini"));
    s.click("btn:Add a new machine");
    s.fill("inp:Manager address", "ssh://me@studio");
    s.fill("inp:Manager code", "ABCD-EFGH");
    s.click("btn:Use as Manager");
    assert!(s.toasted(ToastKind::Success, "manages your machines"));
    let m = s.fake.services().machines.manager().unwrap();
    let all = s.fake.services().machines.list();
    let studio = all.iter().find(|x| x.name == "ssh://me@studio").unwrap();
    assert!(m.key == studio.key && m.key != mini && !m.offer);
}

#[gpui::test]
async fn what_the_manager_may_do_here_is_a_switch(cx: &mut TestAppContext) {
    let mut s = plain(cx);
    let (m, _) = managed(&mut s);
    open(&mut s);
    s.click("tog:run things on this machine:false");
    assert!(s.fake.services().machines.manager().unwrap().offer);
    assert!(s.has("status-head:Ok:Connected"));
    s.fake
        .machines()
        .set_offered(MachineState::Offline("no route to host".into()));
    s.fake.set_machine_state(&m, MachineState::Connected);
    s.settle();
    assert!(s.has("status-head:Bad:Not connected") && s.has("offer-why=no route to host"));
    s.click("tog:run things on this machine:true");
    assert!(!s.fake.services().machines.manager().unwrap().offer);
    assert!(!s.has("status-head:Bad:Not connected"));
}

#[gpui::test]
async fn leaving_a_manager_asks_first(cx: &mut TestAppContext) {
    let mut s = plain(cx);
    managed(&mut s);
    open(&mut s);
    assert!(s.has("set-row:manager") && s.has("set-row:machine:big box"));
    s.click("btn:Leave Manager");
    s.click("btn:Cancel leave");
    assert!(s.fake.services().machines.manager().is_some());
    s.click("btn:Leave Manager");
    s.click("btn:Yes, leave");
    assert!(s.fake.services().machines.manager().is_none());
    assert!(s.fake.services().machines.list().is_empty());
    assert!(s.has("btn:Use another Manager"));
}

#[gpui::test]
async fn an_offline_manager_says_so_and_is_retried(cx: &mut TestAppContext) {
    let mut s = plain(cx);
    let (m, _) = managed(&mut s);
    open(&mut s);
    let state = MachineState::Offline("no route to host".into());
    s.fake.set_machine_state(&m, state);
    assert!(s.has("machine-why=no route to host"));
    s.click("btn:Retry");
    assert_eq!(s.fake.machines().retried.lock()[0], m);
}

#[gpui::test]
async fn saves_are_shown_and_freed(cx: &mut TestAppContext) {
    use recur_services::api::{KeptSaves, SavesOverview};
    let deleted = Arc::new(Mutex::new(Vec::<String>::new()));
    let set = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
    let (d, d2, on) = (Arc::clone(&deleted), Arc::clone(&deleted), Arc::clone(&set));
    let mut s = with(
        cx,
        |_| {},
        Overrides::default()
            .saves_overview(move |_, ()| {
                let kept = |id: &str, gone| KeptSaves {
                    workspace_id: id.into(),
                    title: id.into(),
                    saved_at: 1,
                    saves: 2,
                    bytes: 3_000_000,
                    gone,
                    ..Default::default()
                };
                let gone = d.lock().contains(&"old".to_owned());
                let mut workspaces = vec![kept("live", false)];
                if !gone {
                    workspaces.push(kept("old", true));
                }
                Ok(SavesOverview {
                    bytes: 6_000_000,
                    workspaces,
                    ..Default::default()
                })
            })
            .delete_saves(move |_, id| {
                d2.lock().push(id);
                Ok(())
            })
            .set_saving(move |_, args| {
                on.lock().push(args);
                Ok(())
            }),
    );
    let (_, box_) = managed(&mut s);
    open(&mut s);
    assert!(!s.has("set-row:saved:old"));
    s.click("btn:Show saves");
    // What nothing lists goes on from its save.
    s.click("btn:Continue old");
    s.state.update(s.cx, |s, cx| {
        let to = s.overlays.move_to.clone().expect("open");
        assert!(to.recover && to.workspace_id == "old");
        s.close_move(cx);
    });
    s.click("btn:Delete saves of old");
    s.click("btn:Cancel delete saves");
    assert!(deleted.lock().is_empty());
    s.click("btn:Delete saves of old");
    s.click("btn:Yes, delete saves");
    assert_eq!(*deleted.lock(), ["old"]);
    assert!(s.until(|s| !s.has("set-row:saved:old")));
    assert!(s.has("set-row:saved:live"));
    s.click("tog:back up its own workspaces:false");
    s.click("btn:Open big box");
    s.click("tog:back up its workspaces:true");
    assert_eq!(*set.lock(), [(String::new(), true), (box_, false)]);
}

#[gpui::test]
async fn a_conflict_is_shown_and_chosen_by_a_person(cx: &mut TestAppContext) {
    use recur_services::api::PlaceConflict;
    let chosen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let (c, c2) = (Arc::clone(&chosen), Arc::clone(&chosen));
    let keys = Arc::new(Mutex::new((String::new(), String::new())));
    let k = Arc::clone(&keys);
    let mut s = with(
        cx,
        |_| {},
        Overrides::default()
            .list_conflicts(move |_, ()| {
                let (machine, claimant) = k.lock().clone();
                let open = c.lock().len() < 2 && !machine.is_empty();
                Ok(open
                    .then(|| PlaceConflict {
                        workspace_id: "app.toasty-bagel_k7mq2xf9".into(),
                        title: "Bound the refresh".into(),
                        machine,
                        claimant,
                    })
                    .into_iter()
                    .collect())
            })
            .resolve_conflict(move |_, args| {
                c2.lock().push(args);
                Ok(())
            }),
    );
    let (m, box_) = managed(&mut s);
    *keys.lock() = (m.clone(), box_.clone());
    open(&mut s);
    assert!(s.has("set-row:conflict:app.toasty-bagel_k7mq2xf9"));
    s.click("btn:Use big box's");
    assert_eq!(chosen.lock()[0].1, box_);
    s.click("btn:Keep mini's");
    assert_eq!(chosen.lock()[1].1, m);
    assert!(s.until(|s| !s.has("set-row:conflict:app.toasty-bagel_k7mq2xf9")));
}

fn installing() -> HostPlan {
    HostPlan {
        action: "install".into(),
        system: "Debian GNU/Linux 13 (trixie)".into(),
        version: "0.7.2".into(),
        manager: "laptop".into(),
        changes: vec![
            "Put recur-host 0.7.2 into /home/me/.local/share/recur-host/0.7.2.".into(),
            "Pair laptop. It gets the same access there as your ssh login.".into(),
        ],
        notes: vec!["It starts again by itself.".into()],
        ..HostPlan::default()
    }
}

fn job(id: &str, f: impl FnOnce(&mut HostJob)) -> HostJob {
    let mut j = HostJob {
        id: id.into(),
        step: "Copying recur-host there".into(),
        ..HostJob::default()
    };
    f(&mut j);
    j
}

#[gpui::test]
async fn a_machine_is_added_over_ssh(cx: &mut TestAppContext) {
    let asked = Arc::new(Mutex::new(Vec::<(String, Vec<String>, bool)>::new()));
    let a = Arc::clone(&asked);
    let mut s = with(
        cx,
        |_| {},
        Overrides::default()
            .plan_host(|_, _| Ok(installing()))
            .install_host(move |_, (id, changes, force)| {
                a.lock().push((id, changes, force));
                Ok(())
            }),
    );
    open(&mut s);
    s.click("btn:Add machine…");
    s.click("btn:Install it over ssh");
    s.fill("inp:SSH host", "big");
    s.keys("enter");
    assert!(s.has("host-plan=Install recur-host 0.7.2 on big"));
    s.click("btn:Cancel host");
    assert!(asked.lock().is_empty(), "nothing was agreed to");

    s.fill("inp:SSH host", "big-box");
    s.click("btn:Continue");
    assert!(s.has("host-change=Pair laptop. It gets the same access there as your ssh login."));
    s.fake
        .with_seed(|sd| sd.host_jobs = vec![job("big-box", |_| {})]);
    s.click("btn:Install and add");
    assert_eq!(
        *asked.lock(),
        [("big-box".into(), installing().changes, false)]
    );
    assert!(s.has("host-step=Copying recur-host there"));
    // Closing the modal or leaving the page stops nothing.
    s.keys("escape");
    assert!(!s.has("form-modal:AddMachine"));
    s.section("General");
    s.section("Machines");
    assert!(s.has("add-status=big-box: Copying recur-host there"));
    s.click("btn:Add machine…");
    assert!(s.has("host-step=Copying recur-host there"));
    s.fake
        .with_seed(|sd| sd.host_jobs = vec![job("big-box", |j| j.done = true)]);
    s.wait(500);
    assert!(s.toasted(ToastKind::Success, "big-box added"));
    assert!(!s.has("form-modal:AddMachine"), "closed once added");
    assert!(s.fake.with_seed(|sd| sd.host_jobs.is_empty()), "put away");
}

#[gpui::test]
async fn what_is_in_the_way_is_said_with_the_next_step(cx: &mut TestAppContext) {
    let tries = Arc::new(Mutex::new(0));
    let t = Arc::clone(&tries);
    let mut s = with(
        cx,
        |_| {},
        Overrides::default().plan_host(move |_, _| {
            let mut n = t.lock();
            *n += 1;
            match *n {
                1 => Err(Error::new(
                    "Host key verification failed.\n\nRun this once in a terminal on laptop and accept its key: ssh mini",
                )),
                _ => Ok(HostPlan {
                    blocked: "git missing. Run there: sudo apt-get install git".into(),
                    ..installing()
                }),
            }
        }),
    );
    open(&mut s);
    s.click("btn:Add machine…");
    s.click("btn:Install it over ssh");
    s.fill("inp:SSH host", "me@mini");
    s.click("btn:Continue");
    assert!(s.has("host-error=Host key verification failed."));
    assert!(s.has("host-next=Run this once in a terminal on laptop and accept its key: ssh mini"));
    s.click("btn:Try again");
    assert!(s.has("host-blocked=git missing. Run there: sudo apt-get install git"));
    assert!(!s.has("btn:Install and add"));
    s.click("btn:Copy command");
    let copied = s.cx.read_from_clipboard().and_then(|c| c.text());
    assert_eq!(copied.as_deref(), Some("sudo apt-get install git"));
    s.click("btn:Cancel host");
    assert!(s.has("inp:SSH host"));
}

#[gpui::test]
async fn another_version_is_said_and_updated_from_the_machines_page(cx: &mut TestAppContext) {
    let forced = Arc::new(Mutex::new(Vec::<bool>::new()));
    let f = Arc::clone(&forced);
    let mut s = with(
        cx,
        |_| {},
        Overrides::default()
            .plan_host(|_, _| {
                Ok(HostPlan {
                    action: "update".into(),
                    from: "0.7.1".into(),
                    ..installing()
                })
            })
            .install_host(move |_, (_, _, force)| {
                f.lock().push(force);
                Ok(())
            }),
    );
    let host = Fake::fresh(Overrides::default());
    let key = mini(&mut s, Settings::default(), &host);
    s.fake.machines().set_app(&key, "0.7.2");
    s.fake.set_machine_state(&key, MachineState::Connected);
    open(&mut s);
    s.click("btn:Open mini");
    assert!(s.has("version=Same version as this app.") && !s.has("btn:Update host"));
    s.fake.machines().set_app(&key, "0.9.0");
    s.fake.set_machine_state(&key, MachineState::Connected);
    s.settle();
    assert!(!s.has("btn:Update host"), "this app is behind, not it");
    s.fake.machines().set_app(&key, "0.7.1");
    s.fake.set_machine_state(&key, MachineState::Connected);
    s.click("btn:Update host");
    assert!(s.has("host-plan=Update mini from 0.7.1 to 0.7.2"));
    let busy = job(&key, |j| {
        j.busy = true;
        j.step = "Waiting until its agents are done".into();
    });
    s.fake.with_seed(|sd| sd.host_jobs = vec![busy]);
    s.click("btn:Update");
    assert!(s.has("host-step=Waiting until its agents are done"));
    s.click("btn:Do it now");
    assert_eq!(*forced.lock(), [false], "asks first");
    s.click("btn:Keep waiting");
    s.click("btn:Do it now");
    s.click("btn:Interrupt them");
    assert_eq!(*forced.lock(), [false, true]);
    s.fake
        .with_seed(|sd| sd.host_jobs = vec![job(&key, |j| j.error = "gone\n\nTry again.".into())]);
    s.wait(500);
    assert!(s.has("host-error=gone") && s.has("host-next=Try again."));

    // One that refuses to talk at all can be updated as well.
    s.click("btn:Close host");
    let why = "The two Recur versions do not match: update Recur on mini (it is 0.6.0).";
    s.fake
        .set_machine_state(&key, MachineState::Refused(why.into()));
    assert!(s.has("btn:Update host"));
}

#[gpui::test]
async fn uninstalling_says_what_goes_and_what_stays(cx: &mut TestAppContext) {
    let done = Arc::new(Mutex::new(Vec::<(bool, bool)>::new()));
    let d = Arc::clone(&done);
    let mut s = with(
        cx,
        |_| {},
        Overrides::default()
            .plan_uninstall(|_, (_, erase)| {
                let last = if erase {
                    "Delete /home/me/data."
                } else {
                    "Keep /home/me/data."
                };
                Ok(HostPlan {
                    action: "uninstall".into(),
                    changes: vec![
                        "Stop recur-host and remove its service.".into(),
                        last.into(),
                    ],
                    ..installing()
                })
            })
            .uninstall_host(move |_, (_, erase, force)| {
                d.lock().push((erase, force));
                Ok(())
            }),
    );
    let host = Fake::fresh(Overrides::default());
    let key = mini(&mut s, Settings::default(), &host);
    open(&mut s);
    s.click("btn:Open mini");
    s.click("btn:Uninstall");
    assert!(s.has("host-change=Keep /home/me/data."));
    s.click("tog:delete its data too:false");
    assert!(s.has("host-change=Delete /home/me/data."));
    s.click("tog:delete its data too:true");
    s.fake
        .with_seed(|sd| sd.host_jobs = vec![job(&key, |j| j.done = true)]);
    s.click("btn:Uninstall host");
    assert_eq!(*done.lock(), [(false, false)]);
    s.wait(500);
    assert!(s.toasted(ToastKind::Success, "taken off mini"));
    assert!(s.has("btn:Add machine…"), "back to the list");
}
