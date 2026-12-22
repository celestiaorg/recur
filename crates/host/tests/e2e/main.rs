//! The real `recur-host` on a temp data dir: pair over its socket, connect, list workspaces, run
//! a command in a terminal, and shut down cleanly. Then the same through the desktop's router,
//! losing the host on the way. Its own binary: it spawns a process.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use recur_domain::{Project, machine_of};
use recur_platform::openipc::{self, HostRequest};
use recur_remote::{ConnState, PairRequest, RemoteClient, Router, RouterOptions, Target, pair};
use recur_services::api::GLOBAL_TERMINALS;
use recur_services::fake::{Fake, Overrides};
use recur_services::{AppEvent, Services};
use recur_store::TokenVault;

mod desk;
mod faults;
mod host;
mod kit;
mod manager;
mod model;
mod moves;
mod net;
mod numbers;
mod phone;
mod places;
mod ports;
mod sandboxes;
mod ssh;
mod turns;

use desk::until;
use host::{Host, command, git};

#[test]
fn pair_list_and_use_a_terminal() {
    let mut host = Host::start();
    let addr = host.listen();
    let data = std::fs::metadata(host.dir.path().join("data")).expect("data dir");
    assert_eq!(data.permissions().mode() & 0o077, 0, "other users' access");
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let code = host.code();
        let target = Target::parse(&format!("ws://{addr}")).expect("target");
        let paired = pair(
            &target,
            &PairRequest {
                code,
                name: "Laptop".into(),
                kind: "desktop".into(),
            },
        )
        .await
        .expect("paired");
        let client = RemoteClient::connect(
            &tokio::runtime::Handle::current(),
            target,
            paired.token.clone(),
        );
        let welcome = client.connected().await.expect("connected");
        assert_eq!(welcome.machine, paired.machine);

        let services = client.services();
        let workspaces = services.workspaces.list_workspaces().await.expect("list");
        assert!(workspaces.is_empty(), "{workspaces:?}");
        terminal(&client).await;

        let devices = host.ask(HostRequest::Devices).expect("devices").host;
        assert_eq!(devices.expect("list")[0]["name"], "Laptop");
        let revoked = host
            .ask(HostRequest::Revoke {
                device: paired.device.clone(),
            })
            .expect("revoke");
        assert!(revoked.ok, "{revoked:?}");
        let mut status = client.status();
        status
            .wait_for(|s| matches!(s.state, ConnState::Refused(_)))
            .await
            .expect("revoked connection closes");
    });

    // A second host on the same data dir is refused.
    let second = command(host.dir.path(), "127.0.0.1:0", &[])
        .stderr(Stdio::piped())
        .output()
        .expect("second");
    assert!(!second.status.success());
    let said = String::from_utf8_lossy(&second.stderr);
    assert!(said.contains("already running"), "{said}");

    let pid = host.child.id().to_string();
    Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .expect("kill");
    let status = host.child.wait().expect("exit");
    assert!(status.success(), "{status}");
    let data = host.dir.path().join("data");
    assert!(!openipc::sock_path(&data).exists(), "socket removed");
    assert!(data.join("recur.db").exists());
}

#[test]
fn the_router_merges_a_real_host_and_survives_losing_it() {
    let mut host = Host::start();
    let addr = host.listen();
    let repo = host.repo("repo");

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let local = Fake::fresh(Overrides::default()).services();
        let alone = local.workspaces.list_workspaces().await.expect("local");
        let client_dir = tempfile::tempdir().expect("tempdir");
        let (_router, services) = Router::start(
            local,
            &tokio::runtime::Handle::current(),
            RouterOptions {
                data_dir: client_dir.path().to_owned(),
                tokens: Arc::new(TokenVault::new(client_dir.path(), false)),
                machine_id: None,
                device_name: "Laptop".into(),
            },
        );
        let target = format!("ws://{addr}");
        let m = services
            .machines
            .add(&target, &host.code())
            .await
            .expect("added");
        until("connected", || async {
            services.machines.list()[0].connected()
        })
        .await;
        let machine = services.machines.services(&m.key).expect("services");

        let project = machine
            .projects
            .add_project(&Project {
                name: "Demo".into(),
                repo_path: repo.display().to_string(),
                base_branch: "main".into(),
                ..Project::default()
            })
            .await
            .expect("project");
        assert_eq!(machine_of(&project.id), Some(&*m.key));
        until("project listed", || async {
            let all = services.projects.list_projects().await.expect("projects");
            all.iter().any(|p| p.id == project.id)
        })
        .await;

        let ws = services
            .workspaces
            .create_workspace(&project.id, "Try it", "main", "agent", "", "", None)
            .await
            .expect("workspace");
        assert!(recur_domain::is_permanent(&ws.id), "{}", ws.id);
        assert_eq!(services.machines.place(&ws.id), Some(m.key.clone()));
        until("worktree", || async {
            let w = services.workspaces.get_workspace(&ws.id).await.expect("ws");
            !w.worktree_path.is_empty() && Path::new(&w.worktree_path).join("README.md").exists()
        })
        .await;
        let file = services
            .code
            .read_file(&project.id, &ws.id, "README.md")
            .await
            .expect("file");
        assert_eq!(file.content, "hello from the host\n");
        until("workspace listed", || async {
            let all = services.workspaces.list_workspaces().await.expect("list");
            all.iter().any(|w| w.id == ws.id)
        })
        .await;
        run_in_terminal(&services, &ws.id).await;

        // No id with a prefix reached the host.
        let db = std::fs::read(host.dir.path().join("data/recur.db")).expect("db");
        let wal = std::fs::read(host.dir.path().join("data/recur.db-wal")).unwrap_or_default();
        for bytes in [db, wal] {
            let hit = bytes.windows(m.key.len()).any(|w| w == m.key.as_bytes());
            assert!(!hit, "a prefixed id is in the host's database");
        }

        host.kill();
        until("offline", || async {
            !services.machines.list()[0].connected()
        })
        .await;
        let began = Instant::now();
        let all = services.workspaces.list_workspaces().await.expect("list");
        // Nothing waits for it to answer.
        assert!(began.elapsed() < Duration::from_secs(10));
        assert!(all.iter().any(|w| w.id == ws.id), "the last rows stay");
        let local: Vec<_> = all
            .into_iter()
            .filter(|w| services.machines.place(&w.id).is_none())
            .collect();
        assert_eq!(local, alone);
        let here = services.workspaces.get_workspace(&alone[0].id).await;
        assert_eq!(here.expect("local").id, alone[0].id);
        services
            .workspaces
            .get_workspace(&ws.id)
            .await
            .expect_err("offline");

        host.restart(&addr);
        services.machines.retry(&m.key);
        until("back", || async { services.machines.list()[0].connected() }).await;
        let again = services.workspaces.get_workspace(&ws.id).await;
        assert_eq!(again.expect("recovered").id, ws.id);
        run_in_terminal(&services, &ws.id).await;
    });
}

/// What Settings > Machines and New project do: what the machine offers, a key that never comes
/// back, a clone there added as a project, and its end as `Stop the host and open` asks.
#[test]
fn a_machine_is_set_up_from_another() {
    let mut host = Host::start();
    let addr = host.listen();
    let home = host.dir.path().join("home");
    let src = home.join("widgets");
    std::fs::create_dir(&src).expect("repo");
    git(&src, &["init", "-q", "-b", "main"]);
    git(&src, &["commit", "-q", "--allow-empty", "-m", "first"]);
    std::fs::create_dir(home.join("code")).expect("parent");

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let client_dir = tempfile::tempdir().expect("tempdir");
        let (_router, services) = Router::start(
            Fake::fresh(Overrides::default()).services(),
            &tokio::runtime::Handle::current(),
            RouterOptions {
                data_dir: client_dir.path().to_owned(),
                tokens: Arc::new(TokenVault::new(client_dir.path(), false)),
                machine_id: None,
                device_name: "Laptop".into(),
            },
        );
        let target = format!("ws://{addr}");
        let wrong = services.machines.add(&target, "AAAA-AAAA").await;
        let e = wrong.expect_err("wrong code").message;
        assert!(e.contains("wrong or expired"), "{e}");
        let m = services.machines.add(&target, &host.code()).await;
        let m = m.expect("added");
        until("known", || async {
            services.machines.known(&m.key).is_some()
        })
        .await;
        let known = services.machines.known(&m.key).expect("known");
        assert!(!known.loops.is_empty() && !known.prompts.is_empty());

        let machine = services.machines.services(&m.key).expect("services");
        let mut set = machine.settings.get_settings().await.expect("settings");
        set.codex_api_key = "sk-secret".into();
        set.max_agents = 3;
        let saved = machine.settings.set_settings(&set).await.expect("saved");
        assert_eq!(saved.codex_api_key, recur_domain::REDACTED);
        until("its settings here", || async {
            let k = services.machines.known(&m.key).expect("known");
            k.settings.max_agents == 3 && k.settings.codex_api_key == recur_domain::REDACTED
        })
        .await;
        let kept = client_dir
            .path()
            .join("machines")
            .join(format!("{}.json", m.key));
        let kept = std::fs::read_to_string(kept).expect("the last rows");
        assert!(!kept.contains("sk-secret"));

        let list = machine.projects.list_directories("", false).await;
        let list = list.expect("folders");
        assert!(Path::new(&list.path).ends_with("home"), "{list:?}");
        let names: Vec<_> = list.dirs.iter().map(|d| (&*d.name, d.repo)).collect();
        assert!(names.contains(&("widgets", true)) && names.contains(&("code", false)));
        let url = format!("file://{}", src.display());
        let parent = home.join("code").display().to_string();
        let at = machine.projects.clone_repository(&url, &parent).await;
        let project = services
            .projects
            .add_project(&Project {
                id: format!("{}{}", m.key, recur_domain::MACHINE_SEP),
                name: "Widgets".into(),
                repo_path: at.expect("cloned"),
                ..Project::default()
            })
            .await
            .expect("project");
        assert_eq!(machine_of(&project.id), Some(&*m.key));
        let all = services.projects.list_projects().await.expect("projects");
        assert!(all.iter().any(|p| p.id == project.id), "listed at once");
    });

    let sock = openipc::sock_path(&host.dir.path().join("data"));
    assert!(openipc::headless_owner(&sock));
    let stopped = host.ask(HostRequest::Stop { if_idle: true }).expect("stop");
    assert!(stopped.ok && stopped.host.is_some());
    assert!(host.child.wait().expect("exit").success());
    assert!(!openipc::headless_owner(&sock));
}

/// A host that is already running, here a Linux one in Docker with no display: `RECUR_E2E_TARGET`
/// (`ws://127.0.0.1:<published port>`), `RECUR_E2E_CODE` (`recur host pair`) and `RECUR_E2E_REPO`
/// (a git repository over there).
#[test]
#[ignore = "needs a host; see RECUR_E2E_TARGET"]
fn the_router_uses_a_host_elsewhere() {
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k}"));
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_router, services) = Router::start(
            Fake::fresh(Overrides::default()).services(),
            &tokio::runtime::Handle::current(),
            RouterOptions {
                data_dir: dir.path().to_owned(),
                tokens: Arc::new(TokenVault::new(dir.path(), false)),
                machine_id: None,
                device_name: "Laptop".into(),
            },
        );
        let m = services
            .machines
            .add(&var("RECUR_E2E_TARGET"), &var("RECUR_E2E_CODE"))
            .await
            .expect("added");
        until("connected", || async {
            services.machines.list()[0].connected()
        })
        .await;
        let machine = services.machines.services(&m.key).expect("services");
        let project = machine
            .projects
            .add_project(&Project {
                name: "Demo".into(),
                repo_path: var("RECUR_E2E_REPO"),
                base_branch: "main".into(),
                ..Project::default()
            })
            .await
            .expect("project");
        let ws = services
            .workspaces
            .create_workspace(&project.id, "Try it", "main", "agent", "", "", None)
            .await
            .expect("workspace");
        until("listed", || async {
            let all = services.workspaces.list_workspaces().await.expect("list");
            all.iter()
                .any(|w| w.id == ws.id && !w.worktree_path.is_empty())
        })
        .await;
        run_in_terminal(&services, &ws.id).await;
    });
}

async fn terminal(client: &Arc<RemoteClient>) {
    run_in_terminal(&client.services(), GLOBAL_TERMINALS).await;
}

pub async fn run_in_terminal(services: &Services, workspace: &str) {
    let mut events = services.subscribe();
    let t = services
        .terminal
        .open_terminal(workspace, 80, 24)
        .await
        .expect("terminal");
    let replay = services
        .terminal
        .attach_terminal(&t.id)
        .await
        .expect("attach");
    let mut seen = base64::engine::general_purpose::STANDARD
        .decode(replay)
        .expect("base64");
    // Split in the source so the echoed command line does not match.
    services
        .terminal
        .write_terminal(&t.id, "echo remote-\"\"marker\n")
        .await
        .expect("write");
    let read = async {
        while !String::from_utf8_lossy(&seen).contains("remote-marker") {
            match events.recv().await {
                Some(AppEvent::Term(recur_term::Event::Data { id, data, .. })) if id == t.id => {
                    let n = data.len() as i64;
                    seen.extend(data);
                    services.terminal.ack_terminal(&id, n).await.expect("ack");
                }
                Some(_) => {}
                None => panic!("events ended"),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(60), read)
        .await
        .expect("terminal output in time");
    services
        .terminal
        .close_terminal(&t.id)
        .await
        .expect("close");
}

#[test]
fn a_terminal_survives_a_restart_of_the_host() {
    let mut host = Host::start();
    let addr = host.listen();
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let target = Target::parse(&format!("ws://{addr}")).expect("target");
        let paired = pair(
            &target,
            &PairRequest {
                code: host.code(),
                name: "Laptop".into(),
                kind: "desktop".into(),
            },
        )
        .await
        .expect("paired");
        let client =
            RemoteClient::connect(&tokio::runtime::Handle::current(), target, paired.token);
        client.connected().await.expect("connected");
        let services = client.services();
        let t = services
            .terminal
            .open_terminal(GLOBAL_TERMINALS, 80, 24)
            .await
            .expect("terminal");
        let pid = echo_pid(&services, &t.id, "before").await;

        host.signal("TERM");
        assert!(host.child.wait().expect("exit").success());
        host.restart(&addr);
        let mut status = client.status();
        status
            .wait_for(|s| matches!(s.state, ConnState::Connected))
            .await
            .expect("reconnected");

        let listed = services
            .terminal
            .list_terminals(GLOBAL_TERMINALS)
            .await
            .expect("list");
        assert!(
            listed.iter().any(|i| i.id == t.id && !i.exited),
            "{listed:?}"
        );
        let replay = services
            .terminal
            .attach_terminal(&t.id)
            .await
            .expect("attach");
        let replay = base64::engine::general_purpose::STANDARD
            .decode(replay)
            .expect("base64");
        let before = format!("before-{pid}");
        assert!(
            String::from_utf8_lossy(&replay).contains(&before),
            "earlier output replays"
        );
        services
            .terminal
            .detach_terminal(&t.id)
            .await
            .expect("detach");
        assert_eq!(
            echo_pid(&services, &t.id, "after").await,
            pid,
            "the same shell"
        );
        services
            .terminal
            .close_terminal(&t.id)
            .await
            .expect("close");
    });
}

/// Has the shell of terminal `id` print `<word>-$$` and returns the pid it printed.
async fn echo_pid(services: &Services, id: &str, word: &str) -> String {
    let mut events = services.subscribe();
    let mut seen = base64::engine::general_purpose::STANDARD
        .decode(services.terminal.attach_terminal(id).await.expect("attach"))
        .expect("base64");
    let pat = regex::Regex::new(&format!(r"{word}-(\d+)")).expect("regex");
    let start = String::from_utf8_lossy(&seen).len();
    services
        .terminal
        .write_terminal(id, &format!("echo {word}-$$\n"))
        .await
        .expect("write");
    let read = async {
        loop {
            if let Some(c) = pat.captures(&String::from_utf8_lossy(&seen)[start..]) {
                return c[1].to_string();
            }
            match events.recv().await {
                Some(AppEvent::Term(recur_term::Event::Data { id: got, data, .. }))
                    if got == id =>
                {
                    let n = data.len() as i64;
                    seen.extend(data);
                    services.terminal.ack_terminal(id, n).await.expect("ack");
                }
                Some(_) => {}
                None => panic!("events ended"),
            }
        }
    };
    let pid = tokio::time::timeout(Duration::from_secs(60), read)
        .await
        .expect("terminal output in time");
    services.terminal.detach_terminal(id).await.expect("detach");
    pid
}
