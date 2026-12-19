//! The scenes of other machines, Manager, moves, saves, ports and sandboxes, over the same demo
//! story. They are for looking at (`RECUR_CAPTURE_MACHINES=1`); the website has none of them.

use gpui_kit::Context;
use recur_domain::Workspace;
use recur_services::Services;
use recur_services::api::{
    DockerContext, HostPlan, KeptSaves, MoveStep, PlaceConflict, Sandbox, SandboxCheck,
    SandboxChoice, SandboxKind, SandboxNetwork, SandboxOrphan, SandboxPrepared, SandboxPrice,
    SandboxProfile, SandboxProvider, SandboxSettings, SandboxState, Sandboxes, SaveStatus,
    SavesOverview, TermInfo, WorkspaceMove, WorkspacePort,
};
use recur_services::fake::{Fake, Overrides, Seed};
use recur_services::machines::{MachineState, WorkspaceCopy};
use recur_view_core::AppState;

/// The workspace that is moved, and whose story the other machines' workspaces tell.
const WORKSPACE: &str = "LOOP-2231";

/// Whether the machines have a Manager, and it answers.
#[derive(Clone, Copy, PartialEq)]
enum Managed {
    No,
    Here,
    Away,
}

#[derive(Clone, Copy)]
pub enum Place {
    /// One of another machine, and New workspace.
    Elsewhere,
    NewWorkspace,
    /// Settings > Machines with a Manager, a machine's page, choosing a Manager, and one that
    /// is away.
    Machines,
    Machine,
    ChooseManager,
    ManagerAway,
    /// Moving the workspace: where to, what is asked, and what is said.
    MoveTo,
    MoveAsk,
    Moving,
    Recover,
    RecoverAsk,
    /// Adding a machine over ssh: at first, the plan, one with something missing, an error.
    #[cfg_attr(not(feature = "offscreen"), allow(dead_code))]
    AddHost(&'static str),
    /// The workspace in a sandbox, by the screen's name, with its panel.
    Sandbox,
    SandboxPanel,
    NewSandbox,
    Sandboxes,
    /// Settings > Sandboxes: the vendors to add one of, a provider's form by its scene, a
    /// profile's form, and one being removed.
    SandboxAdd,
    SandboxProvider,
    SandboxProfile,
    SandboxRemove,
    /// The ports of one of another machine.
    Ports,
    /// This machine with remote control on, by the scene's name: as it is, a desktop's pairing
    /// link, and a relay of one's own.
    ThisMachine,
    /// Add a machine by a pasted link, or by address.
    AddMachine(bool),
    /// Settings > Workflows, a shipped policy's form, and a new one's.
    Workflows,
}

pub const PLACES: [(&str, Place); 54] = [
    ("sandbox-starting", Place::Sandbox),
    ("sandbox-waking", Place::Sandbox),
    ("sandbox-running", Place::SandboxPanel),
    ("sandbox-running-hosted", Place::SandboxPanel),
    ("sandbox-running-menu", Place::SandboxPanel),
    ("sandbox-running-delete", Place::SandboxPanel),
    ("sandbox-question", Place::Sandbox),
    ("sandbox-asleep", Place::SandboxPanel),
    ("sandbox-finished", Place::Sandbox),
    ("sandbox-deleted", Place::SandboxPanel),
    ("sandbox-lost", Place::Sandbox),
    ("sandbox-lost-unsaved", Place::Sandbox),
    ("sandbox-failed", Place::Sandbox),
    ("new-sandbox", Place::NewSandbox),
    ("move-to-sandbox", Place::MoveTo),
    ("move-to-sandbox-profiles", Place::MoveTo),
    ("settings-sandboxes", Place::Sandboxes),
    ("settings-sandboxes-empty", Place::Sandboxes),
    ("settings-sandbox-add", Place::SandboxAdd),
    ("settings-sandbox-docker", Place::SandboxProvider),
    ("settings-sandbox-docker-ssh", Place::SandboxProvider),
    (
        "settings-sandbox-docker-ssh-refused",
        Place::SandboxProvider,
    ),
    (
        "settings-sandbox-docker-ssh-missing",
        Place::SandboxProvider,
    ),
    ("settings-sandbox-docker-ssh-old", Place::SandboxProvider),
    ("settings-sandbox-docker-context", Place::SandboxProvider),
    ("settings-sandbox-provider", Place::SandboxProvider),
    ("settings-sandbox-profile", Place::SandboxProfile),
    ("settings-sandbox-remove", Place::SandboxRemove),
    ("settings-this-machine", Place::ThisMachine),
    ("settings-pair-desktop", Place::ThisMachine),
    ("settings-relay-own", Place::ThisMachine),
    ("settings-add-machine", Place::AddMachine(false)),
    ("settings-add-machine-address", Place::AddMachine(true)),
    ("settings-add-host", Place::AddHost("")),
    ("settings-host-plan", Place::AddHost("me@mini")),
    ("settings-host-missing", Place::AddHost("bare")),
    ("settings-host-error", Place::AddHost("me@nas")),
    ("settings-workflows", Place::Workflows),
    ("settings-policy-edit", Place::Workflows),
    ("settings-policy-new", Place::Workflows),
    ("ports", Place::Ports),
    ("elsewhere", Place::Elsewhere),
    ("new-workspace", Place::NewWorkspace),
    ("settings-machines", Place::Machines),
    ("settings-machine", Place::Machine),
    ("settings-choose-manager", Place::ChooseManager),
    ("settings-manager-away", Place::ManagerAway),
    ("move-to", Place::MoveTo),
    ("move-ask", Place::MoveAsk),
    ("move-running", Place::Moving),
    ("move-failed", Place::Moving),
    ("move-copy", Place::Moving),
    ("recover", Place::Recover),
    ("recover-ask", Place::RecoverAsk),
];

impl Place {
    /// The agent column left of the editor.
    pub fn chat_open(self) -> bool {
        self.files_open() || matches!(self, Place::Ports)
    }

    /// The Files side panel.
    pub fn files_open(self) -> bool {
        matches!(
            self,
            Place::Elsewhere
                | Place::MoveTo
                | Place::MoveAsk
                | Place::Moving
                | Place::Recover
                | Place::RecoverAsk
                | Place::Sandbox
                | Place::SandboxPanel
        )
    }

    fn managed(self) -> Managed {
        match self {
            Place::Machines | Place::Machine => Managed::Here,
            Place::ManagerAway => Managed::Away,
            _ => Managed::No,
        }
    }

    pub fn open(self, s: &mut AppState, chat: &str, cx: &mut Context<AppState>) {
        match self {
            Place::Elsewhere => s.open_workspace("storefront.toasty-bagel_k7mq2xf9", false, cx),
            Place::MoveTo | Place::MoveAsk | Place::Moving => {
                s.open_workspace_chat(WORKSPACE, chat, cx)
            }
            Place::Sandbox | Place::SandboxPanel => s.open_workspace_chat(BOXED, chat, cx),
            Place::NewSandbox => {
                s.set_runs_on("storefront", "sandbox:p2/big", cx);
                s.open_new_task("storefront", None, cx);
            }
            Place::Sandboxes
            | Place::SandboxAdd
            | Place::SandboxProvider
            | Place::SandboxProfile
            | Place::SandboxRemove => s.open_settings(Some("sandboxes"), cx),
            Place::Recover | Place::RecoverAsk => {
                s.open_workspace("storefront.smoky-tart_cdefghjk", false, cx)
            }
            Place::Ports => {
                let ws = "storefront.toasty-bagel_k7mq2xf9";
                s.open_workspace(ws, false, cx);
                s.set_terminal_dock_open(ws, true, cx);
                s.forward(ws, 5173, false, cx).detach();
            }
            Place::AddHost(_) | Place::ThisMachine | Place::AddMachine(_) => {
                s.open_settings(Some("machines"), cx)
            }
            Place::Workflows => s.open_settings(Some("loops"), cx),
            Place::NewWorkspace => {
                let mini = s.machines[0].key.clone();
                s.set_runs_on("storefront", &mini, cx);
                s.open_new_task("storefront", None, cx);
            }
            Place::Machines | Place::Machine | Place::ChooseManager | Place::ManagerAway => {
                s.open_settings(Some("machines"), cx)
            }
        }
    }
}

pub fn on() -> bool {
    std::env::var_os("RECUR_CAPTURE_MACHINES").is_some()
}

/// The workspace whose checkout and chats a workspace shows: the other machines' ids have a place
/// in them, the demo's have none.
pub fn story(id: &str) -> &str {
    if id.contains('.') { WORKSPACE } else { id }
}

const MIN: i64 = 60_000;
/// The workspace that is in a sandbox.
const BOXED: &str = "storefront.toasty-tart_cdfghjkm";

fn sandbox_settings() -> SandboxSettings {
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
    let docker = provider("p1", "Docker on this Mac", SandboxKind::Docker);
    let server = SandboxProvider {
        ssh: "me@build-box".into(),
        ..provider("p3", "Docker on build-box", SandboxKind::Docker)
    };
    let vercel = SandboxProvider {
        team: "team_acme".into(),
        project: "prj_sandboxes".into(),
        has_key: true,
        ..provider("p2", "Vercel", SandboxKind::Vercel)
    };
    let price = |what: &str, usd, per: &str| SandboxPrice {
        what: what.into(),
        usd,
        per: per.into(),
    };
    SandboxSettings {
        providers: vec![docker, server, vercel],
        checks: [
            (
                "p1".to_owned(),
                SandboxCheck {
                    name: "OrbStack, Docker 28.3.2".into(),
                    running: 1,
                    limits_network: true,
                    stops_when_done: true,
                    ..SandboxCheck::default()
                },
            ),
            (
                "p3".to_owned(),
                SandboxCheck {
                    error: OLD.into(),
                    ..SandboxCheck::default()
                },
            ),
            (
                "p2".to_owned(),
                SandboxCheck {
                    name: "acme, project sandboxes".into(),
                    prices: vec![
                        price("Active CPU", 0.128, "hour"),
                        price("Provisioned Memory", 0.0212, "GB-hour"),
                    ],
                    prices_url: "https://vercel.com/docs/sandbox/pricing".into(),
                    max_run_min: 24 * 60,
                    limits_network: true,
                    ..SandboxCheck::default()
                },
            ),
        ]
        .into(),
        profiles: vec![
            profile("small", "Standard"),
            SandboxProfile {
                cpus: 4,
                memory_mb: 8192,
                network: SandboxNetwork::Only,
                domains: vec!["registry.npmjs.org".into()],
                ..profile("locked", "Locked down")
            },
            SandboxProfile {
                cpus: 8,
                memory_mb: 16384,
                run_min: 180,
                delete_finished: true,
                ..profile("big", "Big")
            },
        ],
        used: 7 * 60 * MIN + 24 * MIN,
        orphans: vec![SandboxOrphan {
            provider: "p1".into(),
            name: "s7k2m9".into(),
            running: false,
            label: "storefront.old-soup_abcdefgh".into(),
        }],
        prepared: vec![SandboxPrepared {
            provider: "p1".into(),
            project_id: "storefront".into(),
            at: recur_view_core::sandboxes::now_ms() - 90 * MIN,
            ..SandboxPrepared::default()
        }],
        ..SandboxSettings::default()
    }
}

const OLD: &str = "build-box has Docker 27.0.3. Sandboxes need Docker 28 or newer to block access to build-box itself and its network. Update Docker Engine on build-box (on Ubuntu or Debian: `sudo apt-get update && sudo apt-get install docker-ce docker-ce-cli`), then Check again.";

/// What the Manager finds where a Docker form points.
fn probe(p: &SandboxProvider) -> SandboxCheck {
    let error = match p.ssh.as_str() {
        "me@nas" => {
            "No ED25519 host key is known for nas.lan and you have requested strict checking.\nHost key verification failed.\n\nRun this once in a terminal on this Mac and accept its key: ssh me@nas"
        }
        "me@bare" => {
            "sh: 1: docker: not found\n\nDocker isn't installed on bare, or isn't on the PATH for ssh commands there. Install Docker Engine there: https://docs.docker.com/engine/install/ (on Ubuntu or Debian: `curl -fsSL https://get.docker.com | sudo sh`), then Check again."
        }
        "me@build-box" => OLD,
        _ => "",
    };
    let name = match (p.ssh.as_str(), p.context.as_str()) {
        ("", "") => "OrbStack, Docker 28.3.2",
        ("", _) => "Ubuntu 24.04.1 LTS, Docker 28.1.1",
        _ => "Debian GNU/Linux 13 (trixie), Docker 28.2.2",
    };
    SandboxCheck {
        name: if error.is_empty() {
            name.into()
        } else {
            String::new()
        },
        error: error.into(),
        ..SandboxCheck::default()
    }
}

/// The Docker form each scene shows.
fn provider_scene(scene: &str) -> SandboxProvider {
    let docker = SandboxProvider::default();
    let ssh = |s: &str| SandboxProvider {
        ssh: s.into(),
        ..SandboxProvider::default()
    };
    match scene {
        "settings-sandbox-docker" => docker,
        "settings-sandbox-docker-ssh" => ssh("me@mini"),
        "settings-sandbox-docker-ssh-refused" => ssh("me@nas"),
        "settings-sandbox-docker-ssh-missing" => ssh("me@bare"),
        "settings-sandbox-docker-ssh-old" => ssh("me@build-box"),
        "settings-sandbox-docker-context" => SandboxProvider {
            context: "far".into(),
            ..docker
        },
        _ => SandboxProvider {
            kind: SandboxKind::Vercel,
            ..docker
        },
    }
}

/// What one of the demo's workspaces runs in, by scene.
fn sandboxes(scene: &str, key: &str) -> Sandboxes {
    let now = recur_view_core::sandboxes::now_ms();
    let b = Sandbox {
        workspace_id: BOXED.into(),
        machine: key.into(),
        title: "Session refresh".into(),
        saved: true,
        profile: "big".into(),
        profile_name: "Big".into(),
        provider_name: "Vercel".into(),
        kind: SandboxKind::Vercel,
        safe: true,
        ran: 47 * MIN,
        as_of: now,
        estimate: Some(0.31),
        network: "GitHub and package registries".into(),
        ..Sandbox::default()
    };
    let b = match scene {
        "sandbox-starting" => Sandbox {
            now: "Setting up project".into(),
            safe: false,
            ran: 0,
            ..b
        },
        s if s.starts_with("sandbox-running") => Sandbox {
            state: SandboxState::Running,
            since: now - 47 * MIN,
            ends: now + 62 * MIN,
            unsaved: s.ends_with("-delete"),
            ..b
        },
        "sandbox-question" => Sandbox {
            state: SandboxState::NeedsYou,
            ..b
        },
        "sandbox-asleep" => Sandbox {
            state: SandboxState::Asleep,
            why: "Stopped at max run time.".into(),
            ..b
        },
        "sandbox-finished" => Sandbox {
            state: SandboxState::Finished,
            ..b
        },
        "sandbox-deleted" => Sandbox {
            state: SandboxState::Finished,
            deleted: true,
            ..b
        },
        "sandbox-waking" => Sandbox {
            now: "Waking".into(),
            ..b
        },
        "sandbox-lost" => Sandbox {
            state: SandboxState::Lost,
            why: "Vercel no longer has this sandbox. Changes after its latest backup are lost.".into(),
            ..b
        },
        "sandbox-lost-unsaved" => Sandbox {
            state: SandboxState::Lost,
            why: "Vercel no longer has this sandbox.".into(),
            saved: false,
            ..b
        },
        "sandbox-failed" => Sandbox {
            state: SandboxState::Failed,
            why: "Vercel quota reached: 10 of 10 sandboxes run. Delete sandboxes, or raise the limit with Vercel.".into(),
            ran: 0,
            safe: false,
            ..b
        },
        s if s.starts_with("settings") || s.starts_with("new-") || s.starts_with("move") => {
            Sandbox {
                state: SandboxState::Running,
                workspace_id: "LOOP-2218".into(),
                since: now - 47 * MIN,
                ends: now + 62 * MIN,
                ..b
            }
        }
        _ => return Sandboxes::default(),
    };
    let choice = |id: &str, name: &str, cpus, memory_mb, kind, why: &str| SandboxChoice {
        provider: match kind {
            SandboxKind::Vercel => "p2".into(),
            _ => "p1".into(),
        },
        profile: id.into(),
        name: name.into(),
        provider_name: match kind {
            SandboxKind::Vercel => "Vercel".into(),
            _ => "Docker on this Mac".into(),
        },
        kind,
        cpus,
        memory_mb,
        run_min: if id == "big" { 180 } else { 60 },
        why_not: why.into(),
        ..SandboxChoice::default()
    };
    Sandboxes {
        choices: [SandboxKind::Docker, SandboxKind::Vercel]
            .into_iter()
            .flat_map(|kind| {
                let why = match (kind, scene) {
                    (SandboxKind::Vercel, s) if s != "new-sandbox" => {
                        "4 sandboxes run, which is the limit."
                    }
                    _ => "",
                };
                [
                    choice("small", "Standard", 2, 4096, kind, why),
                    choice("locked", "Locked down", 4, 8192, kind, why),
                    choice("big", "Big", 8, 16384, kind, why),
                ]
            })
            .collect(),
        boxes: vec![b],
        ..Sandboxes::default()
    }
}

/// The demo's fakes, with the other machines when the scenes are on.
pub fn services(scene: &str, place: Option<Place>, seed: Seed, o: Overrides) -> Services {
    if !on() {
        return Fake::new(seed, o).services();
    }
    let managed = match scene {
        "sandbox-running-hosted" => Managed::Here,
        _ => place.map_or(Managed::No, Place::managed),
    };
    let saved_at = chrono::Utc::now().timestamp_millis() - 6 * 60_000;
    let o = if scene == "move-ask" {
        let dev = TermInfo {
            id: "t1".into(),
            title: "pnpm dev".into(),
            busy: true,
            ..Default::default()
        };
        o.list_terminals(move |_, _| Ok(vec![dev.clone()]))
    } else {
        o
    };
    let o = o.save_status(move |_, _| {
        Ok(SaveStatus {
            saved_at,
            keeper: "Mac mini".into(),
            left: vec!["server.pem (may hold credentials)".into()],
            ..SaveStatus::default()
        })
    });
    let o = o.plan_host(|_, id| match id.as_str() {
        "me@nas" => Err(recur_services::Error::new(
            "No ED25519 host key is known for nas.lan and you have requested strict checking.\nHost key verification failed.\n\nRun this once in a terminal on MacBook Pro and accept its key: ssh me@nas",
        )),
        _ => Ok(HostPlan {
            action: "install".into(),
            system: "Debian GNU/Linux 13 (trixie)".into(),
            version: "0.7.2".into(),
            manager: "MacBook Pro".into(),
            changes: [
                "Install recur-host 0.7.2 in /home/me/.local/share/recur-host/0.7.2 and make it the active version.",
                "Run it as a user service for me, listening on 127.0.0.1:7391 (recur-host.service in ~/.config/systemd/user).",
                "Let the user me run services without a login (loginctl enable-linger). If that's not allowed, it runs as a standalone process until the machine restarts.",
                "Keep its data in /home/me/.config/Recur.",
                "Pair MacBook Pro. It gets the same access there as your ssh login.",
            ]
            .map(str::to_owned)
            .into(),
            notes: vec!["After the machine restarts, recur-host starts automatically and chats resume. Terminals and dev servers do not.".into()],
            blocked: match id.as_str() {
                "bare" => "Missing git, the JavaScriptCore library (WebKitGTK 6.0). Run there: sudo sh -c 'apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends git libjavascriptcoregtk-6.0-1'".into(),
                _ => String::new(),
            },
            ..HostPlan::default()
        }),
    });
    let o = o
        .saves_overview(|_, ()| {
            let now = chrono::Utc::now().timestamp_millis();
            let kept = |id: &str, title: &str, mb: i64, min: i64, gone| KeptSaves {
                workspace_id: id.into(),
                title: title.into(),
                machine: format!("m{:012x}", 0xa1),
                saved_at: now - min * 60_000,
                saves: 5,
                bytes: mb * 1_000_000,
                gone,
            };
            Ok(SavesOverview {
                bytes: 412_000_000,
                workspaces: vec![
                    kept("a", "Nightly import", 38, 2, false),
                    kept("b", "Search results page", 12, 190, false),
                    kept("c", "Try the new parser", 4, 12_000, true),
                ],
                ..Default::default()
            })
        })
        .list_conflicts(move |_, ()| {
            Ok((managed == Managed::Here)
                .then(|| PlaceConflict {
                    workspace_id: "storefront.zesty-ramen_abcdefgh".into(),
                    title: "Search results page".into(),
                    machine: format!("m{:012x}", 0xa0),
                    claimant: format!("m{:012x}", 0xa1),
                })
                .into_iter()
                .collect())
        })
        .probe_sandbox_provider(|_, p: SandboxProvider| Ok(probe(&p)))
        .docker_contexts(|_, ()| {
            let c = |name: &str, endpoint: &str, current| DockerContext {
                name: name.into(),
                endpoint: endpoint.into(),
                current,
            };
            Ok(vec![
                c(
                    "orbstack",
                    "unix:///Users/me/.orbstack/run/docker.sock",
                    true,
                ),
                c(
                    "desktop-linux",
                    "unix:///Users/me/.docker/run/docker.sock",
                    false,
                ),
                c("far", "ssh://me@far.example.com", false),
            ])
        })
        // Settings shows the shipped workflows when none are listed.
        .list_loops(|_, ()| Ok(Vec::new()))
        .sandbox_settings({
            let empty = matches!(
                scene,
                "settings-sandboxes-empty" | "settings-sandbox-docker"
            ) || scene.starts_with("settings-sandbox-docker-");
            move |_, ()| {
                Ok(match empty {
                    true => Default::default(),
                    false => sandbox_settings(),
                })
            }
        });
    let mut seed = seed;
    seed.settings.remote_control = matches!(place, Some(Place::ThisMachine));
    if scene == "settings-relay-own" {
        seed.settings.remote_relay = "https://relay.example.com".into();
        seed.settings.remote_relay_token = "paid".into();
    }
    seed.projects[0].join_key = "github.com/acme/storefront".into();
    // It is at work here, with subagents.
    for w in &mut seed.workspaces {
        if w.id == WORKSPACE {
            w.group = "active".into();
            w.state = "coding".into();
            w.status_label = "Working".into();
            w.phase = "coding".into();
        } else if !w.parent_id.is_empty() {
            w.parent_id = WORKSPACE.into();
        }
    }
    let all = seed.clone();
    let fake = Fake::new(seed, o);
    *fake.host().status.lock() = recur_services::machines::HostStatus {
        name: "MacBook Pro".into(),
        app: "0.7.2".into(),
        listen: Some("127.0.0.1:7391".into()),
        node: Some("4f1c9a2e7b3d8e5f0a6c1b9d2e7f3a8c5b0d6e1f2a7c3b8d9e4f0a5b1c6d2e7f".into()),
        ..Default::default()
    };
    // The first project again, with these of its workspaces under ids that stay.
    let there = |ids: &[(&str, &str, &str)]| {
        let mut rows = all.clone();
        rows.projects.truncate(1);
        rows.prs.clear();
        rows.inbox.clear();
        rows.workspaces = ids
            .iter()
            .map(|(of, id, name)| {
                let w = all.workspaces.iter().find(|w| w.id == *of);
                let mut w = w.expect("a demo workspace").clone();
                w.id = (*id).into();
                w.short = (*name).into();
                w.parent_id.clear();
                w
            })
            .collect();
        rows
    };
    let mut mini = there(&[
        (
            "LOOP-2235",
            "storefront.toasty-bagel_k7mq2xf9",
            "Price rounding",
        ),
        (
            "LOOP-2224",
            "storefront.zesty-ramen_abcdefgh",
            "Search results page",
        ),
    ]);
    let mut infra = all.projects[1].clone();
    infra.id = "infra".into();
    infra.name = "infra".into();
    infra.pic = "I".into();
    infra.color = "var(--emerald)".into();
    mini.projects.push(infra);
    let mut w = mini.workspaces[1].clone();
    w.id = "infra.crispy-udon_hjkmnpqr".into();
    w.project_id = "infra".into();
    w.short = "Rotate the certificates".into();
    mini.workspaces.push(w);
    for id in [
        "storefront.toasty-bagel_k7mq2xf9",
        "storefront.zesty-ramen_abcdefgh",
    ] {
        let port = |port, own, process: &str| WorkspacePort {
            port,
            own,
            listening: !process.is_empty(),
            process: process.into(),
            url: String::new(),
        };
        let ports = vec![
            port(4310, true, "node"),
            port(5173, false, "vite"),
            port(9229, false, "node"),
        ];
        fake.with_seed(|s| s.ports.insert(id.into(), ports));
    }
    let why = "build.lan did not answer in time";
    let first = fake.add_machine("Mac mini", MachineState::Connected, mini);
    let build = fake.add_machine(
        "Build box",
        MachineState::Offline(why.into()),
        there(&[(
            "LOOP-2224",
            "storefront.smoky-tart_cdefghjk",
            "Nightly import",
        )]),
    );
    let m = fake.machines();
    m.set_up(&first, "storefront");
    match scene {
        "move-running" | "move-failed" => {
            let failed = scene == "move-failed";
            m.moves.lock().push(WorkspaceMove {
                workspace_id: "LOOP-2231".into(),
                to: first.clone(),
                step: match failed {
                    true => MoveStep::Failed,
                    false => MoveStep::Preparing,
                },
                now: "Sending it, 45%".into(),
                error: match failed {
                    true => "Can't move these files: server.pem (may hold credentials). Commit, ignore or remove them first.".into(),
                    false => String::new(),
                },
                can_cancel: !failed,
                ..WorkspaceMove::default()
            });
        }
        "move-copy" => m.copies.lock().push(WorkspaceCopy {
            machine: first.clone(),
            generation: 2,
            lost: true,
            at: 1,
        }),
        _ => {}
    }
    let mut key = String::new();
    if scene.starts_with("sandbox-") {
        let mut rows = there(&[("LOOP-2231", BOXED, "Session refresh")]);
        let kids = all.workspaces.iter().filter(|w| w.parent_id == "LOOP-2231");
        rows.workspaces
            .extend(kids.enumerate().map(|(i, w)| Workspace {
                id: format!("storefront.toasty-kid{i}_cdfghjkm"),
                parent_id: BOXED.into(),
                ..w.clone()
            }));
        let up = match scene {
            s if s.starts_with("sandbox-running") => MachineState::Connected,
            _ => MachineState::Offline("The sandbox is not running.".into()),
        };
        key = fake.add_machine("Big", up, rows);
    }
    let m = fake.machines();
    *m.sandboxes.lock() = sandboxes(scene, &key);
    fake.machines().set_app(&first, "0.7.2");
    fake.machines().set_app(&build, "0.7.1");
    if managed != Managed::No {
        let m = fake.machines();
        m.set_manager_of(&first, true);
        m.set_via(&build, &first, false);
        let none = || there(&[]);
        let book = fake.add_machine("MacBook Air", MachineState::Connected, none());
        m.set_via(&book, &first, true);
        let key = fake.add_machine("bench", MachineState::Connected, none());
        m.set_target(&key, "ws://100.101.102.103:7391");
        if managed == Managed::Away {
            let why = "mini.lan did not answer in time".to_owned();
            for k in [&first, &build, &book] {
                fake.set_machine_state(k, MachineState::Offline(why.clone()));
            }
            m.set_offered(MachineState::Offline(why));
        }
    }
    fake.services()
}

/// Draws without the display, which may be locked or asleep.
#[cfg(feature = "offscreen")]
pub async fn look(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    state: &gpui_kit::Entity<AppState>,
    place: Option<Place>,
    scene: &str,
    file: &std::path::Path,
) -> Result<(), String> {
    use gpui_kit::{AppContext as _, point, px};

    use super::mac;

    let mut drawn: Result<image::RgbaImage, String> = Err("not drawn".into());
    for round in 0..20 {
        mac::sleep(cx, 100).await;
        if round == 12
            && let Ok(at) = std::env::var("RECUR_CAPTURE_CLICK")
            && let Some((x, y)) = at.split_once(',')
            && let (Ok(x), Ok(y)) = (x.parse::<f32>(), y.parse::<f32>())
        {
            mac::click(cx, window, point(px(x), px(y)));
        }
        if round == 7 {
            mac::dismiss_toasts(cx, window);
        }
        drawn = cx
            .update_window(window, |_, window, cx| {
                if round == 8
                    && let Some(view) = recur_view_settings::view::SettingsView::current(cx)
                {
                    let key = state.read(cx).machines.get(1).map(|m| m.key.clone());
                    view.update(cx, |v, cx| match (place, key) {
                        (Some(Place::Machines), _) => v.show_saves(cx),
                        (Some(Place::AddHost("")), _) => {
                            use recur_view_settings::sections::machines::AddWay;
                            v.open_add_machine(window, cx);
                            v.set_add_way(AddWay::Ssh, window, cx);
                        }
                        (Some(Place::ThisMachine), _) if scene == "settings-pair-desktop" => {
                            v.pair("desktop", cx)
                        }
                        (Some(Place::AddMachine(by_address)), _) => {
                            v.open_add_machine(window, cx);
                            if by_address {
                                use recur_view_settings::sections::machines::AddWay;
                                v.set_add_way(AddWay::Address, window, cx);
                            }
                        }
                        (Some(Place::AddHost(id)), _) => v.look_at_host(id, window, cx),
                        (Some(Place::ChooseManager), _) => v.choose_manager(window, cx),
                        (Some(Place::Machine), Some(key)) => v.open_machine(&key, window, cx),
                        _ => {}
                    });
                }
                if round == 8
                    && let Some(view) = recur_view_settings::view::SettingsView::current(cx)
                {
                    view.update(cx, |v, cx| match place {
                        Some(Place::SandboxAdd) => v.add_sandbox_place(cx),
                        Some(Place::SandboxProvider) => v.open_provider(provider_scene(scene), cx),
                        Some(Place::SandboxProfile) => {
                            v.open_profile(sandbox_settings().profiles[2].clone(), cx)
                        }
                        Some(Place::SandboxRemove) => v.ask_remove_provider("p1", cx),
                        Some(Place::Workflows) if scene == "settings-policy-edit" => {
                            v.open_policy_named("Aggressive", cx)
                        }
                        Some(Place::Workflows) if scene == "settings-policy-new" => {
                            v.new_policy(window, cx)
                        }
                        _ => {}
                    });
                }
                let id = state.read(cx).selected_workspace_id.clone();
                match place {
                    Some(Place::SandboxPanel) if round == 10 => {
                        state.update(cx, |s, cx| s.toggle_sandbox_panel(&id, cx));
                    }
                    Some(Place::SandboxPanel) if round == 11 => {
                        state.update(cx, |s, cx| match scene {
                            "sandbox-running-menu" => s.set_sandbox_menu(true, cx),
                            "sandbox-running-delete" => s.delete_sandbox(
                                &id,
                                recur_services::api::SandboxAction::Delete,
                                cx,
                            ),
                            _ => {}
                        })
                    }
                    Some(Place::MoveTo | Place::MoveAsk | Place::RecoverAsk) if round == 10 => {
                        state.update(cx, |s, cx| s.open_move(&id, cx));
                    }
                    // Docker on this Mac, the last provider but one.
                    Some(Place::MoveTo) if round == 13 && scene == "move-to-sandbox-profiles" => {
                        let keys = std::iter::repeat_n("down", 20).chain(["up", "enter"]);
                        for k in keys {
                            let k = gpui_kit::Keystroke::parse(k).expect("a key");
                            window.dispatch_keystroke(k, cx);
                        }
                    }
                    Some(Place::MoveAsk | Place::RecoverAsk) if round == 13 => {
                        window.dispatch_keystroke(
                            gpui_kit::Keystroke::parse("enter").expect("a key"),
                            cx,
                        );
                    }
                    _ => {}
                }
                window.refresh();
                window.draw(cx).clear(cx);
                window.render_to_image().map_err(|e| e.to_string())
            })
            .map_err(|e| e.to_string())?;
    }
    drawn?.save(file).map_err(|e| e.to_string())
}
