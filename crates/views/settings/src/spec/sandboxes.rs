//! Settings > Sandboxes.

use std::collections::BTreeMap;
use std::sync::Arc;

use gpui::TestAppContext;
use parking_lot::Mutex;
use recur_services::Error;
use recur_services::api::{
    DockerContext, SandboxCheck, SandboxKind, SandboxLimits, SandboxLine, SandboxLive,
    SandboxNetwork, SandboxOrphan, SandboxPrepared, SandboxProfile, SandboxProvider,
    SandboxSettings, SandboxSetup,
};
use recur_services::fake::Overrides;

use super::harness::{S, with};

type Keys = BTreeMap<String, String>;

const REFUSED: &str = "me@nas: Permission denied (publickey).\n\nRecur can't answer ssh prompts, so it needs key auth: the key on this Mac must be loaded in its ssh agent (ssh-add) or have no passphrase, and be in ~/.ssh/authorized_keys on the machine. This must work without a prompt: ssh me@nas";
const OLD: &str = "old has Docker 27.0.3. Sandboxes need Docker 28 or newer to block access to old and its network. Update Docker Engine on old (on Ubuntu or Debian: `sudo apt-get update && sudo apt-get install docker-ce docker-ce-cli`), then Check again.";
const MISSING: &str = "sh: 1: docker: not found\n\nDocker isn't installed on bare, or isn't on the PATH for ssh commands there.";

/// A Manager that keeps what it is told, and every call. Like the real one, connecting a provider
/// gives it a profile of its name.
#[derive(Clone, Default)]
struct Manager {
    set: Arc<Mutex<SandboxSettings>>,
    calls: Arc<Mutex<Vec<String>>>,
    keys: Arc<Mutex<Vec<(String, Keys)>>>,
    contexts: Arc<Mutex<Vec<DockerContext>>>,
    /// Incus is set up on `srv`.
    incus: Arc<Mutex<bool>>,
    /// Firecrab is set up, on `srv` or here.
    firecrab: Arc<Mutex<bool>>,
}

impl Manager {
    fn overrides(&self) -> Overrides {
        let m = || self.clone();
        let (a, b, c, d, e, f, g, h) = (m(), m(), m(), m(), m(), m(), m(), m());
        Overrides::default()
            .sandbox_settings(move |_, ()| Ok(a.set.lock().clone()))
            .probe_sandbox_provider(move |_, p: SandboxProvider| {
                f.calls
                    .lock()
                    .push(format!("probe {}|{}", p.ssh, p.context));
                if p.kind == SandboxKind::Firecrab {
                    return Ok(match *f.firecrab.lock() {
                        true => SandboxCheck {
                            name: FIRECRAB.into(),
                            ..SandboxCheck::default()
                        },
                        false => SandboxCheck {
                            error: NO_FIRECRAB.into(),
                            ..SandboxCheck::default()
                        },
                    });
                }
                if p.kind == SandboxKind::Incus {
                    return Ok(match *f.incus.lock() {
                        true => SandboxCheck {
                            name: INCUS.into(),
                            no_vms: true,
                            ..SandboxCheck::default()
                        },
                        false => SandboxCheck {
                            error: NO_INCUS.into(),
                            ..SandboxCheck::default()
                        },
                    });
                }
                let error = match p.ssh.as_str() {
                    "me@nas" => REFUSED,
                    "old" => OLD,
                    "bare" => MISSING,
                    _ => "",
                };
                Ok(SandboxCheck {
                    name: match error {
                        "" => "OrbStack, Docker 28.3.2".into(),
                        _ => String::new(),
                    },
                    error: error.into(),
                    ..SandboxCheck::default()
                })
            })
            .docker_contexts(move |_, ()| Ok(g.contexts.lock().clone()))
            .plan_incus({
                let m = self.clone();
                move |_, ssh: String| Ok(m.incus_plan(&ssh))
            })
            .set_up_incus({
                let m = self.clone();
                move |_, (ssh, commands): (String, Vec<String>)| {
                    m.calls
                        .lock()
                        .push(format!("set up {ssh}: {}", commands.join("; ")));
                    *m.incus.lock() = true;
                    Ok(m.incus_plan(&ssh))
                }
            })
            .plan_firecrab({
                let m = self.clone();
                move |_, at: String| Ok(m.firecrab_plan(&at))
            })
            .set_up_firecrab({
                let m = self.clone();
                move |_, (at, commands): (String, Vec<String>)| {
                    m.calls
                        .lock()
                        .push(format!("set up firecrab {at}: {}", commands.join("; ")));
                    *m.firecrab.lock() = true;
                    Ok(m.firecrab_plan(&at))
                }
            })
            .save_sandbox_provider(move |_, (p, key): (SandboxProvider, String)| {
                let mut set = b.set.lock();
                let id = match p.id.as_str() {
                    "" => format!("p{}", set.providers.len() + 1),
                    id => id.to_owned(),
                };
                let p = SandboxProvider {
                    id: id.clone(),
                    has_key: p.has_key || !key.is_empty(),
                    ..p
                };
                b.keys
                    .lock()
                    .push(("provider".into(), [("key".into(), key)].into()));
                if set.profiles.is_empty() {
                    set.profiles.push(SandboxProfile {
                        id: format!("f{id}"),
                        name: "Standard".into(),
                        ..SandboxProfile::default()
                    });
                }
                set.providers.retain(|x| x.id != p.id);
                set.providers.push(p);
                Ok(id)
            })
            .delete_sandbox_provider(move |_, id: String| {
                h.calls.lock().push(format!("remove {id}"));
                let mut set = h.set.lock();
                set.providers.retain(|p| p.id != id);
                Ok(())
            })
            .delete_sandbox_profile({
                let m = m();
                move |_, id: String| {
                    m.set.lock().profiles.retain(|p| p.id != id);
                    Ok(())
                }
            })
            .save_sandbox_profile(move |_, p: SandboxProfile| {
                let p = SandboxProfile {
                    id: if p.id.is_empty() { "f9".into() } else { p.id },
                    ..p
                };
                let mut set = c.set.lock();
                set.profiles.retain(|x| x.id != p.id);
                set.profiles.push(p.clone());
                Ok(p.id)
            })
            .set_sandbox_limits(move |_, l: SandboxLimits| {
                d.set.lock().limits = l;
                Ok(())
            })
            .delete_sandbox_orphan(move |_, (p, name): (String, String)| {
                e.calls.lock().push(format!("delete {p} {name}"));
                e.set.lock().orphans.clear();
                Ok(())
            })
    }

    /// What the Manager's probe finds on `ssh`: `srv` lets sudo run without a password, `pw` asks
    /// for one, and `arch` is a system Recur does not set Incus up on.
    fn incus_plan(&self, ssh: &str) -> SandboxSetup {
        let line = |what: &str, ok: bool, found: &str| SandboxLine {
            what: what.into(),
            as_assumed: Some(ok),
            found: found.into(),
        };
        if *self.incus.lock() {
            return SandboxSetup {
                found: vec![line("Incus", true, "6.0.4 installed")],
                sudo: true,
                ..SandboxSetup::default()
            };
        }
        let mut s = SandboxSetup {
            system: "Debian GNU/Linux 13 (trixie)".into(),
            found: vec![
                line("System", ssh != "arch", "Debian GNU/Linux 13 (trixie)"),
                line("Incus", false, "not installed"),
            ],
            commands: INCUS_COMMANDS.iter().map(|c| (*c).to_owned()).collect(),
            sudo: ssh == "srv",
            notes: vec!["incus-admin gives me root-equivalent control of the server.".into()],
            ..SandboxSetup::default()
        };
        match ssh {
            "pw" => s.terminal = "ssh -t pw 'sudo sh -xc ...'".into(),
            "arch" => {
                s.commands.clear();
                s.blocked = ARCH.into();
            }
            _ => {}
        }
        s
    }

    /// What the Manager's probe finds for Firecrab: a bare Ubuntu server where sudo asks nothing.
    fn firecrab_plan(&self, at: &str) -> SandboxSetup {
        let line = |what: &str, ok: bool, found: &str| SandboxLine {
            what: what.into(),
            as_assumed: Some(ok),
            found: found.into(),
        };
        if *self.firecrab.lock() {
            return SandboxSetup {
                found: vec![line("Firecrab", true, "0.4.4 running on 127.0.0.1:5523")],
                sudo: true,
                ..SandboxSetup::default()
            };
        }
        SandboxSetup {
            system: "Ubuntu 24.04.5 LTS".into(),
            found: vec![
                line("System", true, "Ubuntu 24.04.5 LTS"),
                line("KVM", true, "/dev/kvm present"),
                line("Firecrab", false, "not installed"),
            ],
            commands: FIRECRAB_COMMANDS.iter().map(|c| (*c).to_owned()).collect(),
            sudo: at == "srv",
            ..SandboxSetup::default()
        }
    }

    fn provider(&self, i: usize) -> SandboxProvider {
        self.set.lock().providers[i].clone()
    }
}

const INCUS: &str = "Incus 6.0.4 on srv: 60 GB free in the pool default, no virtual machines";
const NO_INCUS: &str = "bash: line 2: exec: incus: not found\n\nIncus is not installed on srv, or not on the PATH ssh commands get there. Set it up with Install below, or install it there with `sudo apt install incus`, then Check again.";
const INCUS_COMMANDS: &[&str] = &[
    "apt-get update",
    "DEBIAN_FRONTEND=noninteractive apt-get install -y incus",
    "usermod -aG incus-admin me",
    "incus profile device get default root pool >/dev/null 2>&1 || incus admin init --minimal",
];
const ARCH: &str = "Recur can set up Incus on Debian 13, Ubuntu 24.04 or newer, and Fedora, and this is Arch Linux. Install Incus there following https://linuxcontainers.org/incus/docs/main/installing/, add the user with `sudo usermod -aG incus-admin me`, sign out and back in, run `incus admin init --minimal`, then Check again.";

const FIRECRAB: &str =
    "Firecrab 0.4.4 (Firecracker 1.18.0) on srv, Ubuntu 24.04.5 LTS: 686 GB free";
const NO_FIRECRAB: &str = "curl: (7) Failed to connect to 127.0.0.1 port 5523 after 0 ms: Couldn't connect to server\n\nFirecrab's API does not answer at 127.0.0.1:5523 on srv.";
const FIRECRAB_COMMANDS: &[&str] = &[
    "curl -fsSLo /tmp/firecrab-install.sh https://github.com/SteelCrab/firecrab/releases/download/v0.4.4/install.sh",
    "echo '7e060590a5f4e2a8b5292679efc6cbcca521e1f0de6d8d6d31bca83fd1426d3b  /tmp/firecrab-install.sh' | sha256sum -c -",
    "bash /tmp/firecrab-install.sh --version v0.4.4",
];

fn open(s: &mut S) {
    s.open_settings();
    s.section("Sandboxes");
}

fn page<'a>(m: &Manager, cx: &'a mut TestAppContext) -> S<'a> {
    let mut s = with(cx, |_| {}, m.overrides());
    open(&mut s);
    s
}

#[gpui::test]
async fn an_empty_page_offers_every_vendor(cx: &mut TestAppContext) {
    let m = Manager::default();
    let mut s = page(&m, cx);
    assert!(s.has("set-row:sandbox-vendor:Docker"));
    assert!(s.has("set-row:sandbox-vendor:Vercel"));
    assert!(s.has("set-row:sandbox-vendor:Sprites"));
    assert!(s.has("set-row:sandbox-vendor:E2B"));
    assert!(s.has("set-row:sandbox-vendor:InstaBox"));
    assert!(
        !s.has("inp:Hours a month"),
        "limits once something is there"
    );
    assert!(!s.has("btn:sandbox-add"), "the vendors are the add");
}

#[gpui::test]
async fn docker_on_this_mac_is_found_and_connected_with_a_profile(cx: &mut TestAppContext) {
    let m = Manager::default();
    let mut s = page(&m, cx);
    s.click("btn:sandbox-add-docker");
    assert!(s.has("sandbox-probe=OrbStack, Docker 28.3.2"));
    assert_eq!(*m.calls.lock(), ["probe |"]);
    s.click("btn:sandbox-provider-save");
    let p = m.provider(0);
    assert_eq!(
        (p.kind, &*p.ssh, &*p.context),
        (SandboxKind::Docker, "", "")
    );
    assert!(p.name.starts_with("Docker on this "), "{}", p.name);
    let row = format!("set-row:sandbox-provider:{}", p.name);
    assert!(s.has(&row));
    // The first one comes with a profile to pick, one step from its form.
    s.click("btn:sandbox-edit-profile:Standard");
    assert!(s.has("btn:sbx-size-Small") && s.has("inp:Name"));
    s.keys("escape");
    assert!(s.has("btn:sandbox-add"), "another can be added");
}

#[gpui::test]
async fn docker_on_a_server_over_ssh(cx: &mut TestAppContext) {
    let m = Manager::default();
    let mut s = page(&m, cx);
    s.click("btn:sandbox-add-docker");
    s.click("btn:engine A server over ssh");
    assert!(s.has("btn:sandbox-to-machines"));
    // Nothing to connect to yet.
    s.click("btn:sandbox-provider-save");
    assert!(m.set.lock().providers.is_empty());

    // ssh refuses: its words, and what to do.
    s.fill("inp:SSH host", "me@nas");
    s.click("btn:sandbox-ssh-check");
    assert!(s.has(&format!("sandbox-error={REFUSED}")));
    s.click("btn:sandbox-provider-save");
    assert!(
        m.set.lock().providers.is_empty(),
        "not while it does not work"
    );

    // Docker is too old there, or not there at all.
    s.fill("inp:SSH host", "old");
    s.keys("enter");
    assert!(s.has(&format!("sandbox-error={OLD}")));
    s.fill("inp:SSH host", "bare");
    s.keys("enter");
    assert!(s.has(&format!("sandbox-error={MISSING}")));

    // A name of the ssh config, which works.
    s.fill("inp:SSH host", "build-box");
    s.keys("enter");
    assert!(s.has("sandbox-probe=OrbStack, Docker 28.3.2"));
    s.click("btn:sandbox-provider-save");
    let p = m.provider(0);
    assert_eq!((&*p.ssh, &*p.context), ("build-box", ""));
    assert_eq!(p.name, "Docker on build-box");
    assert!(s.has("set-row:sandbox-provider:Docker on build-box"));
}

#[gpui::test]
async fn the_server_option_leads_to_machines(cx: &mut TestAppContext) {
    let m = Manager::default();
    let mut s = page(&m, cx);
    s.click("btn:sandbox-add-docker");
    s.click("btn:engine A server over ssh");
    s.click("btn:sandbox-to-machines");
    assert!(!s.has("btn:sandbox-to-machines"));
    assert!(s.has("btn:Add machine…"), "Add a machine is there");
}

#[gpui::test]
async fn an_existing_context_is_offered_only_when_there_is_one(cx: &mut TestAppContext) {
    let m = Manager::default();
    let ctx = |name: &str, endpoint: &str| DockerContext {
        name: name.into(),
        endpoint: endpoint.into(),
        current: name == "orbstack",
    };
    *m.contexts.lock() = vec![ctx(
        "orbstack",
        "unix:///Users/me/.orbstack/run/docker.sock",
    )];
    let mut s = page(&m, cx);
    s.click("btn:sandbox-add-docker");
    assert!(!s.has("btn:engine A Docker context you set up"));
    s.click("btn:sandbox-provider-cancel");

    m.contexts
        .lock()
        .push(ctx("far", "ssh://me@far.example.com"));
    s.click("btn:sandbox-add-docker");
    s.click("btn:engine A Docker context you set up");
    assert!(
        !s.has("btn:context orbstack"),
        "this machine's own are This Mac"
    );
    s.click("btn:context far");
    assert!(s.has("sandbox-probe=OrbStack, Docker 28.3.2"));
    s.click("btn:sandbox-provider-save");
    let p = m.provider(0);
    assert_eq!(
        (&*p.ssh, &*p.context, &*p.name),
        ("", "far", "Docker on far")
    );
}

#[gpui::test]
async fn vercel_by_its_fields(cx: &mut TestAppContext) {
    let m = Manager::default();
    let mut s = page(&m, cx);
    s.click("btn:sandbox-add-vercel");
    assert!(!s.has("btn:engine A server over ssh"), "it runs at Vercel");
    s.fill("inp:Access token", "vcp_secret");
    s.fill("inp:Team id", "team_acme");
    s.fill("inp:Project id", "prj_1");
    // Where its sandboxes are made is the provider's, for every profile.
    s.fill("inp:Region", "fra1");
    s.click("btn:sandbox-provider-save");
    let p = m.provider(0);
    assert_eq!(
        (p.kind, &*p.name, &*p.team, &*p.project, p.has_key),
        (SandboxKind::Vercel, "Vercel", "team_acme", "prj_1", true)
    );
    assert_eq!(p.region, "fra1");
    assert!(s.has("set-row:sandbox-provider:Vercel"));
    assert!(s.has("btn:sandbox-try"));
    assert!(s.has("btn:sandbox-edit-profile:Standard"));
}

#[gpui::test]
async fn sprites_by_a_token_alone(cx: &mut TestAppContext) {
    let m = Manager::default();
    let mut s = page(&m, cx);
    s.click("btn:sandbox-add-sprites");
    assert!(!s.has("btn:engine A server over ssh"), "it runs at Fly.io");
    for other in ["inp:Team id", "inp:Project id"] {
        assert!(!s.has(other), "{other}");
    }
    s.fill("inp:API token", "fm2_secret");
    assert!(
        !s.has("inp:Image") && !s.has("inp:Region"),
        "a sprite is Fly.io's"
    );
    s.click("btn:sandbox-provider-save");
    let p = m.provider(0);
    assert_eq!(
        (p.kind, &*p.name, p.has_key),
        (SandboxKind::Sprites, "Sprites", true)
    );
    assert_eq!(m.keys.lock()[0].1["key"], "fm2_secret");
    assert!(s.has("set-row:sandbox-provider:Sprites"));
    assert!(s.has("btn:sandbox-try"));
    // Connecting the first provider makes a profile to pick at once.
    assert!(s.has("btn:sandbox-edit-profile:Standard"));
}

#[gpui::test]
async fn instabox_by_a_key_alone(cx: &mut TestAppContext) {
    let m = Manager::default();
    let mut s = page(&m, cx);
    s.click("btn:sandbox-add-instabox");
    s.fill("inp:API key", "ibk_secret");
    s.click("btn:sandbox-provider-save");
    let p = m.provider(0);
    assert_eq!(
        (p.kind, &*p.name, p.has_key),
        (SandboxKind::Instabox, "InstaBox", true)
    );
    assert_eq!(m.keys.lock()[0].1["key"], "ibk_secret");
    assert!(s.has("set-row:sandbox-provider:InstaBox"));
    assert!(!s.has("btn:sandbox-try"), "it has no test run");
}

#[gpui::test]
async fn e2b_by_a_key_and_its_own_server_only_when_asked(cx: &mut TestAppContext) {
    let m = Manager::default();
    let mut s = page(&m, cx);
    s.click("btn:sandbox-add-e2b");
    assert!(!s.has("btn:engine A server over ssh"), "it runs at E2B");
    // E2B's own, unless a person says otherwise.
    assert!(!s.has("inp:Server"));
    s.fill("inp:API key", "e2b_secret");
    s.click("btn:sandbox-provider-save");
    let p = m.provider(0);
    assert_eq!(
        (p.kind, &*p.name, &*p.server, p.has_key),
        (SandboxKind::E2b, "E2B", "", true)
    );
    assert_eq!(m.keys.lock()[0].1["key"], "e2b_secret");
    assert!(s.has("set-row:sandbox-provider:E2B"));
    assert!(s.has("btn:sandbox-try"));

    let m = Manager::default();
    let mut s = page(&m, cx);
    s.click("btn:sandbox-add-e2b");
    s.click("btn:sandbox-self-hosted");
    assert!(!s.has("btn:sandbox-self-hosted"));
    s.fill("inp:API key", "e2b_mine");
    s.fill("inp:Server", "e2b.example.com");
    s.click("btn:sandbox-provider-save");
    let p = m.provider(0);
    assert_eq!(
        (&*p.name, &*p.server),
        ("E2B at e2b.example.com", "e2b.example.com")
    );
    // Its form shows the server it has.
    s.click("btn:sandbox-edit-provider");
    assert!(s.has("inp:Server") && !s.has("btn:sandbox-self-hosted"));
}

fn three(m: &Manager) {
    let provider = |id: &str, name: &str, kind| SandboxProvider {
        id: id.into(),
        name: name.into(),
        kind,
        ..SandboxProvider::default()
    };
    let profile = |id: &str, name: &str| SandboxProfile {
        id: id.into(),
        name: name.into(),
        ..SandboxProfile::default()
    };
    let mut set = m.set.lock();
    set.providers = vec![
        provider("p1", "Docker on this Mac", SandboxKind::Docker),
        SandboxProvider {
            ssh: "me@build-box".into(),
            ..provider("p2", "Docker on build-box", SandboxKind::Docker)
        },
        provider("p3", "Vercel", SandboxKind::Vercel),
    ];
    set.profiles = vec![
        profile("a", "Standard"),
        profile("b", "Small"),
        profile("c", "Large"),
    ];
    set.checks.insert(
        "p2".into(),
        SandboxCheck {
            error: OLD.into(),
            ..SandboxCheck::default()
        },
    );
    set.prepared = vec![SandboxPrepared {
        provider: "p1".into(),
        project_id: "storefront".into(),
        at: 1,
        ..SandboxPrepared::default()
    }];
}

#[gpui::test]
async fn three_providers_share_their_profiles(cx: &mut TestAppContext) {
    let m = Manager::default();
    three(&m);
    let mut s = page(&m, cx);
    for name in ["Docker on this Mac", "Docker on build-box", "Vercel"] {
        assert!(s.has(&format!("set-row:sandbox-provider:{name}")), "{name}");
    }
    assert!(s.has(&format!("sandbox-error={OLD}")), "a check says why");
    assert!(s.has("set-row:sandbox-ready:storefront:Docker on this Mac"));
    // A provider is turned off without removing it: its card folds, its check stays.
    s.click("override:Use Vercel:true");
    assert!(s.has("override:Use Vercel:false"));
    assert!(!s.has("set-row:sandbox-provider:Vercel"));
    assert!(m.set.lock().providers.iter().any(|p| p.id == "p3" && p.off));
    s.click("override:Use Vercel:false");
    assert!(s.has("set-row:sandbox-provider:Vercel"));
    assert!(s.has("btn:sandbox-ready-off"));
    for name in ["Standard", "Small", "Large"] {
        assert!(s.has(&format!("btn:sandbox-edit-profile:{name}")), "{name}");
    }
    s.click("btn:sandbox-edit-profile:Large");
    assert!(!s.has("inp:CPUs"), "a size of its own only when asked");
    s.click("btn:sbx-size-Large");
    s.fill("inp:Run time with Recur closed", "30");
    assert!(
        s.has("sandbox-stops-after=30 min"),
        "read back as it is typed"
    );
    s.click("btn:sbx-network-Allowlist");
    s.fill("inp:Domains", "example.com, *.example.org");
    assert!(!s.has("inp:Anthropic API key"), "a profile takes no key");
    s.click("btn:sandbox-profile-save");
    let p = m.set.lock().profiles.iter().find(|p| p.id == "c").cloned();
    let p = p.unwrap();
    assert_eq!(
        (&*p.name, p.cpus, p.memory_mb, p.run_min),
        ("Large", 8, 16384, 30)
    );
    assert_eq!(p.network, SandboxNetwork::Only);
    assert_eq!(p.domains, ["example.com", "*.example.org"]);

    s.click("btn:sandbox-edit-profile:Large");
    s.click("btn:sbx-size-Custom");
    assert!(s.has("inp:CPUs"));
    s.fill("inp:CPUs", "6");
    s.fill("inp:Name", "Larger");
    s.click("btn:sandbox-profile-save");
    assert!(!s.has("form-modal:Profile"), "saved, it closes");
    let p = m.set.lock().profiles.iter().find(|p| p.id == "c").cloned();
    assert_eq!(p.map(|p| (p.name, p.cpus)), Some(("Larger".into(), 6)));

    // An Open profile hides its domains but keeps them.
    s.click("btn:sandbox-edit-profile:Larger");
    s.click("btn:sbx-network-Open");
    s.click("btn:sandbox-profile-save");
    s.click("btn:sandbox-edit-profile:Larger");
    s.fill("inp:Name", "Large");
    s.click("btn:sandbox-profile-save");
    let p = m.set.lock().profiles.iter().find(|p| p.id == "c").cloned();
    let p = p.unwrap();
    assert_eq!(p.network, SandboxNetwork::Open);
    assert_eq!(p.domains, ["example.com", "*.example.org"]);

    // Removing one asks first, in its form.
    s.click("btn:sandbox-edit-profile:Small");
    s.click("btn:sandbox-profile-remove");
    s.click("btn:sandbox-profile-remove-no");
    assert!(s.has("form-modal:Profile") && s.has("btn:sandbox-profile-remove"));
    s.click("btn:sandbox-profile-remove");
    s.click("btn:sandbox-profile-remove-yes");
    assert!(!s.has("form-modal:Profile"));
    assert!(!m.set.lock().profiles.iter().any(|p| p.name == "Small"));
    assert!(!s.has("btn:sandbox-edit-profile:Small"));

    s.fill("inp:Hours a month", "20");
    s.keys("enter");
    assert_eq!(m.set.lock().limits.month_hours, 20);
}

#[gpui::test]
async fn removing_a_provider_says_which_profiles_go(cx: &mut TestAppContext) {
    let m = Manager::default();
    three(&m);
    let mut s = page(&m, cx);
    s.click("btn:sandbox-remove:Docker on build-box");
    assert!(s.has("sandbox-remove-says=Remove this provider? Profiles are kept."));
    s.click("btn:sandbox-remove-yes");
    assert_eq!(*m.calls.lock(), ["remove p2"]);
    assert!(!s.has("set-row:sandbox-provider:Docker on build-box"));
    assert!(
        s.has("btn:sandbox-edit-profile:Small"),
        "profiles are everyone's"
    );
}

#[gpui::test]
async fn what_is_left_over_is_deleted_only_when_asked_twice(cx: &mut TestAppContext) {
    let m = Manager::default();
    {
        let mut set = m.set.lock();
        set.providers = vec![SandboxProvider {
            id: "p1".into(),
            name: "Docker".into(),
            ..SandboxProvider::default()
        }];
        set.orphans = vec![SandboxOrphan {
            provider: "p1".into(),
            name: "s1".into(),
            ..SandboxOrphan::default()
        }];
        set.live.insert(
            "p1".into(),
            SandboxLive {
                running: false,
                lines: vec![SandboxLine {
                    what: "WebSockets through the port's URL".into(),
                    as_assumed: Some(false),
                    found: "it answered 404".into(),
                }],
            },
        );
    }
    let mut s = page(&m, cx);
    assert!(s.has("set-row:sandbox-orphan:s1"));
    s.click("btn:sandbox-orphan-delete");
    assert!(m.calls.lock().is_empty());
    s.click("btn:sandbox-orphan-delete");
    assert_eq!(*m.calls.lock(), ["delete p1 s1"]);
    assert!(!s.has("set-row:sandbox-orphan:s1"));
}

#[gpui::test]
async fn a_finished_check_says_only_what_failed(cx: &mut TestAppContext) {
    let m = Manager::default();
    {
        let mut set = m.set.lock();
        set.providers = vec![SandboxProvider {
            id: "p1".into(),
            name: "Docker".into(),
            ..SandboxProvider::default()
        }];
        let line = |what: &str, ok, found: &str| SandboxLine {
            what: what.into(),
            as_assumed: ok,
            found: found.into(),
        };
        set.live.insert(
            "p1".into(),
            SandboxLive {
                running: false,
                lines: vec![
                    line("Cost", None, "$0.02"),
                    line("Its machine", Some(true), "x86_64"),
                    line("A file can be placed", Some(false), "disk full"),
                ],
            },
        );
    }
    let mut s = page(&m, cx);
    assert!(s.has("sandbox-line=1 of 2 checks failed"));
    assert!(s.has("sandbox-line=A file can be placed: disk full"));
    assert!(!s.has("sandbox-line=Its machine: x86_64"));
    assert!(!s.has("sandbox-line=Cost: $0.02"));
}

#[gpui::test]
async fn without_the_manager_the_page_says_whose_it_is(cx: &mut TestAppContext) {
    let o = Overrides::default().sandbox_settings(|_, ()| Err(Error::new("offline")));
    let mut s = with(cx, |_| {}, o);
    open(&mut s);
    assert!(s.has("sandboxes-none"));
}

#[gpui::test]
async fn incus_is_set_up_on_a_server_then_connected(cx: &mut TestAppContext) {
    let m = Manager::default();
    let mut s = page(&m, cx);
    assert!(s.has("set-row:sandbox-vendor:Incus"));
    s.click("btn:sandbox-add-incus");
    // A server is the one place it runs: no choice to make.
    assert!(!s.has("btn:engine A server over ssh"));
    s.fill("inp:SSH host", "srv");
    s.keys("enter");
    // What was found, and every command, as it runs, before anything runs.
    assert!(s.has("sandbox-setup=needed"));
    for c in INCUS_COMMANDS {
        assert!(s.has(&format!("sandbox-setup-command={c}")), "{c}");
    }
    assert!(!m.calls.lock().iter().any(|c| c.starts_with("set up")));
    s.click("btn:sandbox-provider-save");
    assert!(m.set.lock().providers.is_empty(), "not before it works");

    s.click("btn:sandbox-setup-install");
    assert!(s.until(|s| s.has(&format!("sandbox-probe={INCUS}"))));
    assert!(
        m.calls
            .lock()
            .contains(&format!("set up srv: {}", INCUS_COMMANDS.join("; "))),
        "{:?}",
        m.calls.lock()
    );
    // Without KVM there are no VMs to turn on.
    s.click("tog:virtual machines:false");
    assert!(s.has("tog:virtual machines:false"));
    s.click("btn:sandbox-provider-save");
    let p = m.provider(0);
    assert_eq!(
        (p.kind, &*p.ssh, &*p.name),
        (SandboxKind::Incus, "srv", "Incus on srv")
    );
    assert!(!p.vm);
}

#[gpui::test]
async fn incus_where_sudo_asks_runs_in_a_terminal_and_elsewhere_says_how(cx: &mut TestAppContext) {
    let m = Manager::default();
    let typed = Arc::new(Mutex::new(Vec::<String>::new()));
    let t = typed.clone();
    let overrides = m
        .overrides()
        .open_terminal(|_, (ws, _, _): (String, i64, i64)| {
            Ok(recur_services::api::TermInfo {
                id: "t1".into(),
                workspace_id: ws,
                ..Default::default()
            })
        })
        .write_terminal(move |_, (id, data): (String, String)| {
            t.lock().push(format!("{id} {data}"));
            Ok(())
        });
    let mut s = with(cx, |_| {}, overrides);
    open(&mut s);
    s.click("btn:sandbox-add-incus");
    s.fill("inp:SSH host", "pw");
    s.keys("enter");
    assert!(s.has("sandbox-setup=needed"));
    s.click("btn:sandbox-setup-install");
    assert_eq!(*typed.lock(), ["t1 ssh -t pw 'sudo sh -xc ...'\r"]);
    assert!(
        !m.calls.lock().iter().any(|c| c.starts_with("set up")),
        "Recur runs nothing itself"
    );

    // Done in the terminal: it is looked at again.
    *m.incus.lock() = true;
    s.wait(3100);
    assert!(s.until(|s| s.has(&format!("sandbox-probe={INCUS}"))));

    // A system it does not set up: the manual steps, with their commands.
    s.click("btn:sandbox-provider-cancel");
    *m.incus.lock() = false;
    s.click("btn:sandbox-add-incus");
    s.fill("inp:SSH host", "arch");
    s.keys("enter");
    assert!(s.has(&format!("sandbox-error={ARCH}")));
    assert!(!s.has("btn:sandbox-setup-install"));
}

#[gpui::test]
async fn firecrab_is_set_up_on_a_server_then_connected(cx: &mut TestAppContext) {
    let m = Manager::default();
    let mut s = page(&m, cx);
    assert!(s.has("set-row:sandbox-vendor:Firecracker (Firecrab)"));
    s.click("btn:sandbox-add-firecrab");
    // This machine, or a server over ssh.
    assert!(s.has("btn:engine A server over ssh"));
    s.click("btn:engine A server over ssh");
    s.fill("inp:SSH host", "srv");
    s.keys("enter");
    assert!(s.has("sandbox-setup=needed"));
    for c in FIRECRAB_COMMANDS {
        assert!(s.has(&format!("sandbox-setup-command={c}")), "{c}");
    }
    assert!(!m.calls.lock().iter().any(|c| c.starts_with("set up")));
    s.click("btn:sandbox-provider-save");
    assert!(m.set.lock().providers.is_empty(), "not before it works");

    s.click("btn:sandbox-setup-install");
    assert!(s.until(|s| s.has(&format!("sandbox-probe={FIRECRAB}"))));
    assert!(
        m.calls.lock().contains(&format!(
            "set up firecrab srv: {}",
            FIRECRAB_COMMANDS.join("; ")
        )),
        "{:?}",
        m.calls.lock()
    );
    s.click("btn:sandbox-provider-save");
    let p = m.provider(0);
    assert_eq!(
        (p.kind, &*p.ssh, &*p.name),
        (SandboxKind::Firecrab, "srv", "Firecrab on srv")
    );
}

#[gpui::test]
async fn firecrab_on_this_machine_when_it_is_there(cx: &mut TestAppContext) {
    let m = Manager::default();
    *m.firecrab.lock() = true;
    let mut s = page(&m, cx);
    s.click("btn:sandbox-add-firecrab");
    assert!(!s.has("sandbox-setup=needed"), "nothing to set up");
    assert!(s.has(&format!("sandbox-probe={FIRECRAB}")));
    s.click("btn:sandbox-provider-save");
    let p = m.provider(0);
    assert_eq!((p.kind, &*p.ssh), (SandboxKind::Firecrab, ""));
    assert!(p.name.starts_with("Firecrab on this "), "{}", p.name);
}
