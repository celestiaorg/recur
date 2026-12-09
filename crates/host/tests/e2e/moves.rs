//! Workspaces moved between real processes.

use std::path::Path;
use std::time::{Duration, Instant};

use recur_domain::{Message, Project, Workspace};
use recur_services::Services;
use recur_services::api::MoveStep;

use crate::desk::{Desk, made, until};
use crate::host::{Host, git};
use crate::kit::{Kit, each};
use crate::model::{Model, text};
use crate::net::Proxy;

/// A Manager process and two machines, with one repository, and an app over the Manager.
struct World {
    model: Model,
    manager: Host,
    a: Host,
    b: Host,
    at: [String; 3],
    desk: Desk,
    keys: [String; 2],
    project: Project,
    /// What is between the Manager and its machines, when that is looked at.
    wires: Vec<Proxy>,
}

async fn world(kit: Kit, through: Option<Duration>) -> World {
    let model = Model::start().await;
    let host = |_: &str| Host::start_with(|root| kit.env(root, &model.url));
    let (mut manager, mut a, mut b) = (Host::start(), host("a"), host("b"));
    let at = [manager.listen(), a.listen(), b.listen()];
    let mut wires = Vec::new();
    let mut reach = [at[1].clone(), at[2].clone()];
    if let Some(delay) = through {
        for r in &mut reach {
            let p = Proxy::start(r).await;
            p.delay(delay);
            *r = p.target().trim_start_matches("ws://").to_owned();
            wires.push(p);
        }
    }
    let machines = [(&a, reach[0].as_str()), (&b, reach[1].as_str())];
    let mut desk = Desk::managed(&manager, &at[0], &machines).await;
    let all = desk.services.machines.list();
    let key = |addr: &str| {
        let m = all.iter().find(|m| m.target.ends_with(addr));
        m.expect("machine").key.clone()
    };
    let keys = [key(&reach[0]), key(&reach[1])];
    for (host, key) in [(&b, &keys[1]), (&a, &keys[0])] {
        desk.on(key);
        desk.use_model(&model, true).await;
        kit.configure(&desk).await;
        let repo = host.repo("repo");
        git(
            &repo,
            &["remote", "add", "origin", "https://github.com/acme/app"],
        );
        desk.project(&repo).await;
    }
    let s = desk.services.clone();
    let app = async || {
        let all = s.projects.list_projects().await.expect("projects");
        all.into_iter().find(|p| p.join_key.contains("acme/app"))
    };
    until("one project, on both", || async {
        app()
            .await
            .is_some_and(|p| s.machines.project_places(&p.id).len() == 2)
    })
    .await;
    let project = app().await.expect("project");
    World {
        model,
        manager,
        a,
        b,
        at,
        desk,
        keys,
        project,
        wires,
    }
}

impl World {
    fn s(&self) -> Services {
        self.desk.services.clone()
    }

    async fn workspace(&self, key: &str, name: &str) -> Workspace {
        let s = self.s().at(key, &self.project.id).expect("there");
        let ws = s
            .workspaces
            .create_workspace(&self.project.id, name, "main", "agent", "", "", None)
            .await
            .expect("workspace");
        until("worktree", || async {
            let w = self.s().workspaces.get_workspace(&ws.id).await;
            w.is_ok_and(|w| made(&w))
        })
        .await;
        self.row(&ws.id).await
    }

    async fn row(&self, id: &str) -> Workspace {
        let w = self.s().workspaces.get_workspace(id).await;
        w.expect("workspace")
    }

    async fn start(&self, id: &str, key: &str) -> recur_services::Result<String> {
        self.s().manager.move_workspace(id, key, false).await
    }

    /// Waits until nothing moves, and it is at `key`.
    async fn there(&self, id: &str, key: &str) {
        let s = self.s();
        until("moved", || async {
            let m = s.machines.moves();
            if let Some(m) = m.iter().find(|m| m.step == MoveStep::Failed) {
                panic!("{}", m.error);
            }
            m.iter().all(|m| m.workspace_id != id)
                && s.machines.place(id).as_deref() == Some(key)
                && s.workspaces.get_workspace(id).await.is_ok()
        })
        .await;
    }

    async fn turn(&self, id: &str, marker: &str, rounds: Vec<Vec<crate::model::Say>>) {
        self.model.script(marker, rounds);
        let mark = self.desk.mark();
        let sent = self.desk.send(id, &format!("{marker} please"));
        sent.await.expect("joined").expect("turn");
        self.desk.idle(mark, id).await;
    }
}

/// Every harness goes on with the chat it had, told the paths of where it is.
#[test]
fn each_harness_goes_on_after_a_move() {
    each(&[Kit::Harness, Kit::Claude, Kit::Codex], async |kit| {
        let w = world(kit, None).await;
        let ws = w.workspace(&w.keys[0], "Tour").await;
        let id = ws.id.clone();
        let touch = |f: &str| {
            vec![
                vec![kit.bash(&format!("echo hi > {f}"))],
                vec![text("Done.")],
            ]
        };
        w.turn(&id, "MARK-ONE", touch("one.txt")).await;
        until("one.txt", || async {
            Path::new(&ws.worktree_path).join("one.txt").exists()
        })
        .await;
        let mut before = ws;
        for (n, (to, marker, last)) in [(1, "MARK-TWO", "MARK-ONE"), (0, "MARK-THREE", "MARK-TWO")]
            .into_iter()
            .enumerate()
        {
            w.start(&id, &w.keys[to]).await.expect("moves");
            w.there(&id, &w.keys[to]).await;
            let now = w.row(&id).await;
            assert_ne!(now.worktree_path, before.worktree_path);
            let file = format!("then-{n}.txt");
            w.turn(&id, marker, touch(&file)).await;
            let dir = Path::new(&now.worktree_path);
            assert!(dir.join("one.txt").exists() && dir.join(&file).exists());
            until("the copy is gone", || async {
                !Path::new(&before.worktree_path).exists()
            })
            .await;
            // What the model was told.
            let asked = w.model.requests(marker);
            let first = asked.first().expect("asked").to_string();
            assert!(first.contains(last), "{kit:?}: the chat before");
            assert!(
                first.contains("echo hi > one.txt"),
                "{kit:?}: and its tools"
            );
            assert!(first.contains(&now.worktree_path), "{kit:?}: where it is");
            assert!(
                !first.contains(&before.worktree_path),
                "{kit:?}: and not where it was"
            );
            // It goes on in a session of its own.
            let next = format!("{marker}-NEXT");
            w.turn(&id, &next, vec![vec![text("Still.")]]).await;
            println!(
                "{kit:?}: first request {} bytes, next {}",
                first.len(),
                w.model.requests(&next)[0].to_string().len()
            );
            before = now;
        }
    });
}

/// `kill -9` and a machine asleep, at moments nobody chose. `RECUR_E2E_MOVES=60` for more.
#[test]
fn killed_or_asleep_at_any_moment() {
    each(&[Kit::Harness], async |kit| {
        let mut w = world(kit, None).await;
        let id = w.workspace(&w.keys[0], "Rough").await.id;
        let rounds: u64 = std::env::var("RECUR_E2E_MOVES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(6);
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut random = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut at = 0;
        let mut said = Vec::new();
        for n in 0..rounds {
            let to = 1 - at;
            w.start(&id, &w.keys[to]).await.expect("moves");
            let wait = Duration::from_millis(random(2500));
            tokio::time::sleep(wait).await;
            let (who, asleep) = ((n % 3) as usize, n % 2 == 1);
            let what = format!(
                "round {n}: {who} {} after {wait:?}",
                if asleep { "asleep" } else { "killed" }
            );
            println!("{what}");
            let addr = w.at[who].clone();
            let host = match who {
                0 => &mut w.manager,
                1 => &mut w.a,
                _ => &mut w.b,
            };
            if asleep {
                host.signal("STOP");
                tokio::time::sleep(Duration::from_secs(3)).await;
                host.signal("CONT");
            } else {
                host.kill();
                tokio::time::sleep(Duration::from_millis(random(1500))).await;
                host.restart(&addr);
            }
            until(&what, || async {
                w.desk.state(&w.keys[0]) && w.desk.state(&w.keys[1])
            })
            .await;
            w.there(&id, &w.keys[to]).await;
            at = to;
            let marker = format!("MARK-R{n}-");
            let bash = kit.bash(&format!("echo {marker} >> all.txt"));
            w.turn(&id, &marker, vec![vec![bash], vec![text("ok")]])
                .await;
            said.push(marker);
            let dir = w.row(&id).await.worktree_path;
            let all = std::fs::read_to_string(Path::new(&dir).join("all.txt")).expect("file");
            assert_eq!(all.lines().collect::<Vec<_>>(), said, "{what}");
            // One machine has it, and no other a trace.
            let other = if at == 0 { &w.b } else { &w.a };
            until("cleared", || async {
                let left = std::fs::read_dir(other.path("data/incoming"));
                left.map_or(0, Iterator::count) == 0
            })
            .await;
            let s = w.s();
            let there = s.machines.services(&w.keys[1 - at]).expect("machine");
            until("only one", || async {
                there.workspaces.get_workspace(&id).await.is_err()
            })
            .await;
        }
    });
}

/// `RECUR_E2E_REPO=<a repository>` `cargo nextest run --release -p recur-host --run-ignored only
/// --no-capture -E 'test(moves::what_a_move_costs)'`
#[test]
#[ignore = "prints numbers"]
fn what_a_move_costs() {
    let repo = std::env::var("RECUR_E2E_REPO").expect("RECUR_E2E_REPO");
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    for delay in [Duration::ZERO, Duration::from_millis(20)] {
        rt.block_on(costs(&repo, delay));
    }
}

async fn costs(repo: &str, delay: Duration) {
    let mut w = world(Kit::Harness, Some(delay)).await;
    // Without its setup, which is this machine's.
    let src = w.manager.path("src");
    let clone = |from: &str, to: &Path| {
        let to = to.to_str().expect("path");
        git(Path::new("/"), &["clone", "-q", "--no-local", from, to]);
    };
    clone(repo, &src);
    git(&src, &["checkout", "-q", "-B", "main"]);
    git(&src, &["rm", "-q", ".recur/project.toml"]);
    git(&src, &["commit", "-qm", "no setup"]);
    for (host, key) in [(&w.a, &w.keys[0]), (&w.b, &w.keys[1])] {
        let to = host.path("big");
        clone(src.to_str().expect("path"), &to);
        let url = "https://github.com/acme/big";
        git(&to, &["remote", "set-url", "origin", url]);
        w.desk.on(key);
        w.desk.project(&to).await;
    }
    let s = w.s();
    let big = async || {
        let all = s.projects.list_projects().await.expect("projects");
        all.into_iter().find(|p| p.join_key.contains("acme/big"))
    };
    until("joined", || async {
        big()
            .await
            .is_some_and(|p| s.machines.project_places(&p.id).len() == 2)
    })
    .await;
    w.project = big().await.expect("big");
    let ws = w.workspace(&w.keys[0], "Costly").await;
    let id = ws.id.clone();
    let dir = Path::new(&ws.worktree_path).to_owned();
    let files = git(&dir, &["ls-files", "*.rs"]);
    for f in files.lines().take(50) {
        let path = dir.join(f);
        let mut now = std::fs::read_to_string(&path).expect("file");
        now.push_str("// changed\n");
        std::fs::write(path, now).expect("write");
    }
    w.turn(&id, "MARK-START", vec![vec![text("Started.")]])
        .await;
    // A long chat.
    w.a.kill();
    let store =
        recur_store::Store::open(&recur_store::paths::db_path(&w.a.path("data"))).expect("store");
    let sess = store.session_for_loop_agent(&id, "PA").expect("session");
    for n in 0..4000 {
        let role = if n % 2 == 0 { "user" } else { "assistant" };
        let said = format!("message {n} {}", "lorem ipsum dolor sit amet ".repeat(20));
        store
            .append_message(
                &sess.id,
                Message {
                    role: role.into(),
                    stream_status: "complete".into(),
                    content: Some(vec![recur_domain::ContentBlock::text(&said)]),
                    ..Message::default()
                },
            )
            .expect("message");
    }
    store.close().expect("closed");
    let addr = w.at[1].clone();
    w.a.restart(&addr);
    until("back", || async { w.desk.state(&w.keys[0]) }).await;
    for (n, to) in [1, 0, 1].into_iter().enumerate() {
        let bytes = || -> Vec<u64> {
            let all = w.wires.iter().map(|p| p.bytes());
            all.map(|(up, down)| (up + down) / 1024).collect()
        };
        let (began, before) = (Instant::now(), bytes());
        w.start(&id, &w.keys[to]).await.expect("moves");
        let (mut held, mut over) = (None, None);
        while over.is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let all = s.machines.moves();
            let m = all.iter().find(|m| m.workspace_id == id);
            match m {
                Some(m) if m.step == MoveStep::Failed => panic!("{}", m.error),
                Some(m) if m.held() => _ = held.get_or_insert_with(Instant::now),
                None if s.machines.place(&id).as_ref() == Some(&w.keys[to]) => {
                    over = Some(Instant::now());
                }
                _ => {}
            }
            assert!(began.elapsed() < Duration::from_secs(300), "{m:?}");
        }
        let held = held.map(|h| over.expect("over") - h);
        println!(
            "{delay:?} move {n}: {:.1?} in all, held {held:.1?}, KB on the wire {:?}",
            began.elapsed(),
            bytes()
                .iter()
                .zip(&before)
                .map(|(a, b)| a - b)
                .collect::<Vec<_>>()
        );
    }
    let size = std::process::Command::new("du")
        .args(["-sk", &w.manager.path("data/saves").display().to_string()])
        .output()
        .expect("du");
    println!("store: {}", String::from_utf8_lossy(&size.stdout).trim());
}

const LABEL: &str = "build.recur.test=moves";

fn docker(args: &[&str]) -> String {
    let out = std::process::Command::new("docker").args(args).output();
    let out = out.expect("docker");
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "docker {args:?}: {err}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// `recur-host` in a container of its own.
struct Box_ {
    id: String,
    port: String,
}

impl Box_ {
    /// Shares the network of `beside`, where its port is `port`.
    fn start(bin: &str, port: u16, beside: Option<&Box_>) -> Self {
        let mount = format!("{bin}:/recur:ro");
        let listen = format!("0.0.0.0:{port}");
        let net = beside.map(|b| format!("container:{}", b.id));
        // The same after a restart.
        let here = crate::host::own_port().to_string();
        let publish = format!("127.0.0.1:{here}:7391");
        let mut args = vec!["run", "-d", "--label", LABEL, "-v", &mount];
        match &net {
            Some(n) => args.extend(["--network", n.as_str()]),
            None => args.extend(["-p", &publish]),
        }
        for e in [
            "HOME=/root",
            "RECUR_DATA_DIR=/root/data",
            "RECUR_WORKTREES_DIR=/root/worktrees",
            "GIT_AUTHOR_NAME=t",
            "GIT_AUTHOR_EMAIL=t@example.com",
            "GIT_COMMITTER_NAME=t",
            "GIT_COMMITTER_EMAIL=t@example.com",
        ] {
            args.extend(["-e", e]);
        }
        args.extend([
            "recur-moves-build",
            "/recur/recur-host",
            "--listen",
            &listen,
        ]);
        args.push("--allow-unencrypted");
        Self {
            id: docker(&args),
            port: here,
        }
    }

    fn sh(&self, script: &str) -> String {
        docker(&["exec", &self.id, "sh", "-c", script])
    }

    fn code(&self) -> String {
        for _ in 0..100 {
            let args = [
                "exec",
                &self.id,
                "/recur/recur-cli",
                "host",
                "pair",
                "--json",
            ];
            let out = std::process::Command::new("docker")
                .args(args)
                .output()
                .expect("docker");
            let said: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
            if let Some(code) = said["code"].as_str() {
                return code.to_owned();
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        panic!("no code");
    }

    fn repo(&self) {
        self.sh(
            "mkdir /root/repo && cd /root/repo && git init -q -b main && echo hello > README.md && git add . && git commit -qm first && git remote add origin https://github.com/acme/app",
        );
    }
}

impl Drop for Box_ {
    fn drop(&mut self) {
        let _ = std::process::Command::new("docker")
            .args(["rm", "-f", "-v", &self.id])
            .output();
    }
}

/// A Manager in a Linux container, a second Linux machine, and this Mac: three file systems,
/// three paths, and processes that die or sleep. `RECUR_E2E_LINUX` is a folder with a Linux
/// `recur-host` and `recur-cli`; `recur-moves-build` an image they run in.
#[test]
#[ignore = "needs containers"]
fn between_a_mac_and_linux() {
    let bin = std::env::var("RECUR_E2E_LINUX").expect("RECUR_E2E_LINUX");
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let kit = Kit::Harness;
        let model = Model::start().await;
        let manager = Box_::start(&bin, 7391, None);
        let linux = Box_::start(&bin, 7392, Some(&manager));
        let mut mac = Host::start();
        mac.listen();
        let target = format!("ws://127.0.0.1:{}", manager.port);
        let code = manager.code();
        let mut desk = Desk::managing(&target, &code).await;
        let s = desk.services.clone();
        until("the Manager", || async { s.machines.list()[0].connected() }).await;
        let km = desk.key.clone();
        let kb = s.machines.add("ws://127.0.0.1:7392", &linux.code()).await.expect("linux").key;
        mac.ask(recur_platform::openipc::HostRequest::Join {
            target: target.clone(),
            code: manager.code(),
        })
        .expect("asked")
        .host
        .expect("joined");
        let find = || s.machines.list().into_iter().find(|m| m.dialed);
        until("the mac", || async { find().is_some_and(|m| m.connected()) }).await;
        let ka = find().expect("mac").key;
        manager.repo();
        linux.repo();
        let here = mac.repo("repo");
        git(&here, &["remote", "add", "origin", "https://github.com/acme/app"]);
        let away = model.url.replace("127.0.0.1", "host.docker.internal");
        for (key, repo, url) in [
            (&km, "/root/repo".to_owned(), &away),
            (&kb, "/root/repo".to_owned(), &away),
            (&ka, here.display().to_string(), &model.url),
        ] {
            desk.on(key);
            let mut there = model.clone();
            there.url.clone_from(url);
            desk.use_model(&there, true).await;
            kit.configure(&desk).await;
            desk.project(Path::new(&repo)).await;
        }
        let project = || async {
            let all = s.projects.list_projects().await.expect("projects");
            all.into_iter().find(|p| p.join_key.contains("acme/app"))
        };
        until("one project on three", || async {
            project()
                .await
                .is_some_and(|p| s.machines.project_places(&p.id).len() == 3)
        })
        .await;
        let project = project().await.expect("project");
        let at = s.at(&kb, &project.id).expect("there");
        let ws = at
            .workspaces
            .create_workspace(&project.id, "Abroad", "main", "agent", "", "", None)
            .await
            .expect("workspace");
        let id = ws.id.clone();
        until("worktree", || async {
            let w = s.workspaces.get_workspace(&id).await;
            w.is_ok_and(|w| w.phase == "editing")
        })
        .await;
        let turn = async |marker: &str, script: &str| {
            model.script(
                marker,
                vec![vec![kit.bash(script)], vec![text("Done.")]],
            );
            let mark = desk.mark();
            let sent = desk.send(&id, &format!("{marker} please"));
            sent.await.expect("joined").expect("turn");
            desk.idle(mark, &id).await;
        };
        // NFC and NFD names, a name that is not ASCII, an executable, a link, line endings, a file
        // that is staged and changed again.
        turn(
            "MARK-MAKE",
            "printf 'a\\r\\nb\\r\\n' > crlf.txt; printf 'x\\n' > 'naïve 文件.txt'; printf '#!/bin/sh\\necho ran\\n' > run.sh; chmod +x run.sh; ln -s run.sh link; printf 'one\\n' > staged; git add staged; printf 'two\\n' >> staged; mkdir -p deep/er; printf 'z' > deep/er/no-newline",
        )
        .await;
        let check = "cd \"$(pwd)\"; cksum < crlf.txt; cksum < 'naïve 文件.txt'; ./run.sh; readlink link; git diff --cached --name-only; git diff --name-only; cksum < deep/er/no-newline; git status --porcelain | sort";
        let place = |key: &str| {
            let (s, id, key) = (s.clone(), id.clone(), key.to_owned());
            async move { s.machines.place(&id).as_deref() == Some(&key) }
        };
        let look = async |key: &str| {
            let w = s.workspaces.get_workspace(&id).await.expect("row");
            let script = format!("cd '{}' && {check}", w.worktree_path);
            if key == ka {
                let out = std::process::Command::new("sh").args(["-c", &script]).output();
                let out = out.expect("sh");
                assert!(out.status.success(), "{out:?}");
                return String::from_utf8_lossy(&out.stdout).trim().to_owned();
            }
            let b = if key == km { &manager } else { &linux };
            b.sh(&script)
        };
        let mut want = look(&kb).await;
        assert!(want.contains("ran") && want.contains("run.sh"), "{want}");
        let mut said = vec!["MARK-MAKE".to_owned()];
        let mut now = kb.clone();
        for (n, to) in [&ka, &km, &kb, &ka, &kb, &km, &ka].into_iter().enumerate() {
            let began = Instant::now();
            s.manager.move_workspace(&id, to, false).await.expect("moves");
            // Something is killed or sleeps on the way, at a moment that varies.
            tokio::time::sleep(Duration::from_millis(150 + 420 * n as u64)).await;
            match n % 4 {
                0 => {
                    docker(&["pause", &linux.id]);
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    docker(&["unpause", &linux.id]);
                }
                1 => {
                    mac.kill();
                    let addr = "127.0.0.1:0";
                    mac.child = crate::host::command(mac.dir.path(), addr, &[]).spawn().expect("again");
                }
                2 => {
                    docker(&["kill", "-s", "KILL", &linux.id]);
                    docker(&["start", &linux.id]);
                }
                _ => {
                    mac.signal("STOP");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    mac.signal("CONT");
                }
            }
            until("arrived", || async {
                let m = s.machines.moves();
                let failed = m.iter().find(|m| m.step == MoveStep::Failed);
                assert!(failed.is_none(), "move {n}: {failed:?}");
                let w = s.workspaces.get_workspace(&id).await;
                // Not its save, which is read while it starts again.
                let live = w.is_ok_and(|w| !w.worktree_path.contains("/saves/views/"));
                m.is_empty() && place(to).await && live && desk.state(to)
            })
            .await;
            println!("move {n}: {:.1?}", began.elapsed());
            assert_eq!(look(to).await, want, "move {n}: the files");
            let marker = format!("MARK-N{n}-");
            turn(&marker, &format!("echo {marker} >> log.txt")).await;
            let asked = model.requests(&marker)[0].to_string();
            let w = s.workspaces.get_workspace(&id).await.expect("row");
            assert!(asked.contains(&w.worktree_path), "the path of where it is");
            assert!(asked.contains(said.last().expect("said")), "the chat");
            said.push(marker);
            want = look(to).await;
            now.clone_from(to);
        }
        assert_eq!(now, ka);
        // To Linux, where two names are two files, and not back.
        s.manager.move_workspace(&id, &kb, false).await.expect("moves");
        until("on linux", || async { s.machines.moves().is_empty() && place(&kb).await }).await;
        turn("MARK-CASE", "echo a > Case.txt; echo b > case.txt").await;
        s.manager.move_workspace(&id, &ka, false).await.expect("begins");
        until("refused", || async {
            s.machines.moves().iter().any(|m| m.step == MoveStep::Failed)
        })
        .await;
        let failed = s.machines.moves().remove(0);
        println!("refused: {}", failed.error);
        assert!(failed.error.contains("ase.txt"), "{}", failed.error);
        s.manager.cancel_move(&id).await.expect("put away");
        turn("MARK-STILL", "echo still >> log.txt").await;
        assert!(place(&kb).await);
        // The Manager dies in the middle of a move to itself.
        s.manager.move_workspace(&id, &km, false).await.expect("moves");
        tokio::time::sleep(Duration::from_millis(900)).await;
        docker(&["kill", "-s", "KILL", &manager.id]);
        docker(&["start", &manager.id]);
        // Its network went with it.
        docker(&["restart", "-t", "0", &linux.id]);
        until("back", || async { find().is_some() && s.machines.list()[0].connected() }).await;
        let end = Instant::now() + Duration::from_secs(60);
        while !(s.machines.moves().is_empty() && place(&km).await) {
            let states: Vec<_> = s.machines.list().into_iter().map(|m| (m.name, m.state)).collect();
            assert!(Instant::now() < end, "{:?} {states:?}", s.machines.moves());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        turn("MARK-LAST", "echo last >> log.txt").await;
        let log = manager.sh(&format!(
            "cat '{}/log.txt'",
            s.workspaces.get_workspace(&id).await.expect("row").worktree_path
        ));
        assert!(log.ends_with("still\nlast"), "{log}");
        assert_eq!(log.lines().count(), 9, "{log}");
    });
}

/// To the Manager's own machine and back: it is listed, and on the machine it came from.
#[test]
fn there_and_back_again() {
    each(&[Kit::Harness], async |kit| {
        let w = world(kit, None).await;
        let id = w.workspace(&w.keys[0], "Round").await.id;
        let all = w.s().machines.list();
        let m = all.iter().find(|m| m.target.ends_with(&w.at[0]));
        let manager = m.expect("the Manager").key.clone();
        for to in [&manager, &w.keys[0]] {
            w.start(&id, to).await.expect("moves");
            w.there(&id, to).await;
            let s = w.s();
            until("listed", || async {
                let all = s.workspaces.list_workspaces().await.expect("list");
                all.iter().any(|x| x.id == id)
            })
            .await;
        }
    });
}
