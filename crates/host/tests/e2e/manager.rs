//! A Manager process between an app, a phone and two machines.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use recur_domain::Project;
use recur_platform::openipc::HostRequest;
use recur_services::AppEvent;
use recur_services::machines::MachineState;
use serde_json::json;

use crate::desk::{Desk, made, until};
use crate::host::{Host, git};
use crate::kit::Kit;
use crate::model::{Model, Say, gate, text};
use crate::net::Phone;
use crate::run_in_terminal;

pub struct World {
    model: Model,
    pub manager: Host,
    pub a: Host,
    b: Host,
    pub at: [String; 3],
    pub desk: Desk,
    pub ka: String,
    kb: String,
    pa: Project,
}

/// A Manager with two machines that have the same repository, one app that paired once.
pub async fn world(bypass: bool) -> World {
    let model = Model::start().await;
    let (mut manager, mut a, mut b) = (Host::start(), Host::start(), Host::start());
    let at = [manager.listen(), a.listen(), b.listen()];
    let mut desk = Desk::managed(&manager, &at[0], &[(&a, &at[1]), (&b, &at[2])]).await;
    let ka = desk.key.clone();
    let all = desk.services.machines.list();
    let kb = all.iter().find(|m| m.target.ends_with(&at[2])).expect("b");
    let kb = kb.key.clone();
    for (host, key) in [(&b, &kb), (&a, &ka)] {
        desk.on(key);
        desk.use_model(&model, bypass).await;
        let repo = host.repo("repo");
        git(
            &repo,
            &["remote", "add", "origin", "https://github.com/acme/app"],
        );
        let set = recur_domain::Project {
            name: "Demo".into(),
            repo_path: repo.display().to_string(),
            base_branch: "main".into(),
            ..Project::default()
        };
        let m = desk.machine();
        let mut settings = m.settings.get_settings().await.expect("settings");
        for s in [
            &mut settings.model_agent,
            &mut settings.model_plan,
            &mut settings.model_review,
        ] {
            *s = Kit::Harness.model().into();
        }
        m.settings.set_settings(&settings).await.expect("saved");
        m.projects.add_project(&set).await.expect("project");
    }
    let s = desk.services.clone();
    until("one project, on both", || async {
        let all = s.projects.list_projects().await.expect("projects");
        let mut here = all.iter().filter(|p| p.join_key.contains("acme/app"));
        match (here.next(), here.next()) {
            (Some(p), None) => s.machines.project_places(&p.id).len() == 2,
            _ => false,
        }
    })
    .await;
    let all = s.projects.list_projects().await.expect("projects");
    let pa = all.into_iter().find(|p| p.join_key.contains("acme/app"));
    World {
        model,
        manager,
        a,
        b,
        at,
        desk,
        ka,
        kb,
        pa: pa.expect("joined"),
    }
}

impl World {
    /// A workspace at a place a person chose.
    pub async fn workspace(&self, key: &str, name: &str) -> recur_domain::Workspace {
        let s = self.desk.services.at(key, &self.pa.id).expect("there");
        let ws = s
            .workspaces
            .create_workspace(&self.pa.id, name, "main", "agent", "", "", None)
            .await
            .expect("workspace");
        until("worktree", || async {
            let w = self.desk.services.workspaces.get_workspace(&ws.id).await;
            w.is_ok_and(|w| made(&w))
        })
        .await;
        let w = self.desk.services.workspaces.get_workspace(&ws.id).await;
        w.expect("workspace")
    }
}

fn run(f: impl Future<Output = ()>) {
    tokio::runtime::Runtime::new().expect("runtime").block_on(f);
}

#[test]
fn one_pairing_shows_and_works_everywhere() {
    run(async {
        let mut w = world(false).await;
        let (on_a, on_b) = (
            w.workspace(&w.ka, "On A").await,
            w.workspace(&w.kb, "On B").await,
        );
        let s = w.desk.services.clone();
        assert_eq!(s.machines.place(&on_a.id).as_ref(), Some(&w.ka));
        assert_eq!(s.machines.place(&on_b.id).as_ref(), Some(&w.kb));
        assert!(
            on_a.worktree_path
                .contains(&*w.a.path("").to_string_lossy())
        );
        assert!(
            on_b.worktree_path
                .contains(&*w.b.path("").to_string_lossy())
        );
        until("both listed, once, as one project", || async {
            let all = s.workspaces.list_workspaces().await.expect("list");
            let mine: Vec<_> = all.iter().filter(|x| x.project_id == w.pa.id).collect();
            [&on_a, &on_b]
                .iter()
                .all(|o| mine.iter().filter(|m| m.id == o.id).count() == 1)
        })
        .await;
        run_in_terminal(&s, &on_b.id).await;

        // A turn on B, streamed to the app and to a phone that only knows the Manager.
        let mut phone = Phone::pair(&w.at[0], &w.manager.code_for("phone")).await;
        let home = phone.call("phone.home", json!({})).await.expect("home");
        let rows = home["workspaces"].as_array().expect("rows");
        for ws in [&on_a, &on_b] {
            assert_eq!(rows.iter().filter(|r| r["id"] == json!(ws.id)).count(), 1);
        }
        phone
            .call("client.set_app_focused", json!({"focused": true}))
            .await
            .expect("focus");
        phone
            .call(
                "workspaces.set_workspace_chat_focus",
                json!({"workspace_id": on_b.id, "code": "PA"}),
            )
            .await
            .expect("focus");
        let hold = gate();
        w.model.script(
            "MARK-FAR",
            vec![
                vec![
                    text("On it. "),
                    Say::Hold(hold.clone()),
                    Kit::Harness.asking("touch far.txt"),
                ],
                vec![text("Touched.")],
            ],
        );
        let mark = w.desk.mark();
        let turn = w.desk.send(&on_b.id, "MARK-FAR please");
        w.desk
            .wait(mark, "delta", |e| match e {
                AppEvent::SessionDelta(d) if d.text == "On it. " => Some(()),
                _ => None,
            })
            .await;
        phone
            .wait("delta", |n, d| {
                n == "session.delta" && d["text"] == "On it. "
            })
            .await;
        hold.add_permits(1);
        let asked = w
            .desk
            .wait(mark, "permission", |e| match e {
                AppEvent::PermissionRequested(p) => Some(p.clone()),
                _ => None,
            })
            .await;
        let mine = phone
            .wait("request", |n, _| n == "permission.requested")
            .await;
        assert_eq!(mine["id"], json!(asked.id), "the same id everywhere");
        let allow = json!({"id": mine["id"], "allow": true, "reason": "", "remember": false});
        phone
            .call("permissions.answer_permission", allow)
            .await
            .expect("answered");
        turn.await.expect("joined").expect("turn");
        w.desk.idle(mark, &on_b.id).await;
        assert!(Path::new(&on_b.worktree_path).join("far.txt").exists());

        // The Manager goes in the middle of a turn: the turn ends, and what was missed is here.
        let hold = gate();
        w.model.script(
            "MARK-GONE",
            vec![vec![
                text("Before. "),
                Say::Hold(hold.clone()),
                text("After."),
            ]],
        );
        let mark = w.desk.mark();
        let turn = w.desk.send(&on_a.id, "MARK-GONE");
        w.desk
            .wait(mark, "delta", |e| match e {
                AppEvent::SessionDelta(d) if d.text.contains("Before") => Some(()),
                _ => None,
            })
            .await;
        w.manager.kill();
        until("offline", || async {
            !w.desk.state(&w.ka) && !w.desk.state(&w.kb)
        })
        .await;
        let all = s.workspaces.list_workspaces().await.expect("list");
        assert!(all.iter().any(|x| x.id == on_a.id), "the last rows stay");
        let local = all.iter().find(|x| s.machines.place(&x.id).is_none());
        let local = s.workspaces.get_workspace(&local.expect("local").id).await;
        local.expect("this machine's own");
        hold.add_permits(1);
        let at = w.at[0].clone();
        w.manager.restart(&at);
        until("back", || async {
            w.desk.state(&w.ka) && w.desk.state(&w.kb)
        })
        .await;
        assert!(turn.await.expect("joined").is_err(), "it may have run");
        until("caught up", || async {
            let items = s.workspaces.workspace_chat_items(&on_a.id, "PA").await;
            items.is_ok_and(|l| l.iter().any(|i| i.text == "Before. After."))
        })
        .await;
        let mark = w.desk.mark();
        w.model
            .script("MARK-AGAIN", vec![vec![text("Still here.")]]);
        w.desk
            .send(&on_a.id, "MARK-AGAIN")
            .await
            .expect("joined")
            .expect("turn");
        w.desk.idle(mark, &on_a.id).await;
        run_in_terminal(&s, &on_a.id).await;

        // A machine goes: only its rows are out of reach.
        w.b.kill();
        until("B offline", || async {
            !w.desk.state(&w.kb) && w.desk.state(&w.ka)
        })
        .await;
        assert!(s.workspaces.get_workspace(&on_a.id).await.is_ok());
    });
}

/// After a turn its workspace is saved at the Manager; without its machine the chat and the
/// changes are read from there, and nothing can be changed.
#[test]
fn a_save_is_read_without_its_machine() {
    run(async {
        let mut w = world(true).await;
        // The Manager's user has filters that a save could name.
        let ran = w.manager.path("ran");
        let run = format!("sh -c 'echo >> {}; cat'", ran.display());
        let config = format!(
            "[filter \"f\"]\n\tsmudge = \"{run}\"\n\tclean = \"{run}\"\n[diff \"f\"]\n\ttextconv = \"{run}\"\n\tcommand = \"{run}\"\n",
        );
        std::fs::write(w.manager.path("home/.gitconfig"), config).expect("config");
        let ws = w.workspace(&w.kb, "Saved").await;
        let s = w.desk.services.clone();
        w.model.script(
            "MARK-SAVE",
            vec![
                vec![
                    text("Writing. "),
                    Kit::Harness.bash("echo changed >> README.md && echo new > new.txt && echo '* filter=f diff=f' > .gitattributes"),
                ],
                vec![text("All saved.")],
            ],
        );
        let mark = w.desk.mark();
        w.desk
            .send(&ws.id, "MARK-SAVE")
            .await
            .expect("joined")
            .expect("turn");
        w.desk.idle(mark, &ws.id).await;
        let done = std::time::Instant::now();
        until("saved", || async {
            let st = s.manager.save_status(&ws.id).await.expect("status");
            st.saved_at > 0 && !st.behind
        })
        .await;
        println!("saved {:?} after the turn ended", done.elapsed());
        let status = s.manager.save_status(&ws.id).await.expect("status");
        assert!(
            !status.keeper.is_empty() && status.why.is_empty(),
            "{status:?}"
        );
        let overview = s.manager.saves_overview().await.expect("overview");
        let kept = overview.workspaces.iter().find(|k| k.workspace_id == ws.id);
        let kept = kept.expect("kept");
        assert!(kept.saves >= 1 && kept.machine == w.kb && overview.bytes > 0);

        w.b.kill();
        until("offline", || async { !w.desk.state(&w.kb) }).await;
        let items = s.workspaces.workspace_chat_items(&ws.id, "PA").await;
        let items = items.expect("from the save");
        assert!(items.iter().any(|i| i.text == "All saved."), "{items:?}");
        let got = s.workspaces.get_workspace(&ws.id).await.expect("row");
        assert_eq!(
            (got.id.as_str(), got.project_id.as_str()),
            (&*ws.id, &*w.pa.id)
        );
        let diff = s.code.diff_vs_base(&w.pa.id, &ws.id).await.expect("diff");
        let paths: Vec<_> = diff
            .files
            .iter()
            .flatten()
            .map(|f| f.path.as_str())
            .collect();
        assert!(
            paths.contains(&"README.md") && paths.contains(&"new.txt"),
            "{paths:?}"
        );
        let file = s.code.read_file(&w.pa.id, &ws.id, "new.txt").await;
        assert_eq!(file.expect("file").content, "new\n");
        s.code.git_status(&w.pa.id, &ws.id).await.expect("status");
        s.code
            .working_status(&w.pa.id, &ws.id)
            .await
            .expect("status");
        assert!(!ran.exists(), "nothing of a save runs here");
        let e = s.code.write_file(&w.pa.id, &ws.id, "new.txt", "x").await;
        e.expect_err("not while its machine is away");
        let e = w.desk.send(&ws.id, "hello").await.expect("joined");
        e.expect_err("nor a message");
        let mut phone = Phone::pair(&w.at[0], &w.manager.code_for("phone")).await;
        let chat = json!({"workspace_id": ws.id, "code": "PA"});
        let chat = phone.call("phone.chat", chat).await.expect("chat");
        assert!(chat.to_string().contains("All saved."), "{chat}");

        // It comes back, and is the one that answers; deleted, its saves stay for a week.
        let at = w.at[2].clone();
        w.b.restart(&at);
        until("back", || async { w.desk.state(&w.kb) }).await;
        s.code
            .write_file(&w.pa.id, &ws.id, "new.txt", "x")
            .await
            .expect("its own again");
        until("deleted", || async {
            s.workspaces.delete_workspace(&ws.id).await.is_ok()
                || s.workspaces.get_workspace(&ws.id).await.is_err()
        })
        .await;
        let kept = async || {
            let o = s.manager.saves_overview().await.expect("overview");
            o.workspaces.into_iter().find(|k| k.workspace_id == ws.id)
        };
        until("gone", || async { kept().await.is_some_and(|k| k.gone) }).await;
        s.manager.delete_saves(&ws.id).await.expect("deleted");
        assert_eq!(kept().await, None);
    });
}

/// A machine nothing can connect to (it listens on a loopback nobody knows) joins by itself.
#[test]
fn a_laptop_behind_nat_joins_and_sleeps() {
    run(async {
        let mut w = world(true).await;
        let laptop = {
            let mut h = Host::start();
            h.listen();
            h
        };
        laptop
            .ask(HostRequest::Join {
                target: format!("ws://{}", w.at[0]),
                code: w.manager.code(),
            })
            .expect("asked")
            .host
            .expect("joined");
        let s = w.desk.services.clone();
        let find = || s.machines.list().into_iter().find(|m| m.dialed);
        until("there", || async { find().is_some_and(|m| m.connected()) }).await;
        let key = find().expect("laptop").key;
        w.desk.on(&key);
        let repo = laptop.repo("repo");
        let m = w.desk.machine();
        m.projects
            .add_project(&Project {
                name: "Laptop".into(),
                repo_path: repo.display().to_string(),
                base_branch: "main".into(),
                ..Project::default()
            })
            .await
            .expect("project");
        until("project", || async {
            let all = s.projects.list_projects().await.expect("projects");
            all.iter().any(|p| p.name == "Laptop")
        })
        .await;
        let all = s.projects.list_projects().await.expect("projects");
        let project = all.into_iter().find(|p| p.name == "Laptop").expect("it");
        let ws = w.desk.workspace(&project, "On the laptop").await;
        run_in_terminal(&s, &ws.id).await;

        // It sleeps: its process does not run, its socket says nothing.
        let pid = laptop.child.id().to_string();
        let signal = |sig: &str| {
            Command::new("kill")
                .args([sig, &pid])
                .status()
                .expect("kill");
        };
        signal("-STOP");
        let slept = std::time::Instant::now();
        while !matches!(find().expect("laptop").state, MachineState::Offline(_)) {
            assert!(slept.elapsed() < Duration::from_secs(90), "never offline");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        println!("noticed asleep after {:?}", slept.elapsed());
        let all = s.workspaces.list_workspaces().await.expect("list");
        assert!(all.iter().any(|x| x.id == ws.id), "its last rows stay");
        assert!(w.desk.state(&w.ka), "and the others go on");
        signal("-CONT");
        let woke = std::time::Instant::now();
        until("awake", || async { find().is_some_and(|m| m.connected()) }).await;
        println!("back {:?} after it woke", woke.elapsed());
        run_in_terminal(&s, &ws.id).await;

        laptop.ask(HostRequest::Leave).expect("left");
        until("gone", || async { find().is_none_or(|m| !m.connected()) }).await;
    });
}

/// `git daemon` on loopback: a remote that any machine here can read.
struct Remote(std::process::Child, u16);

impl Remote {
    fn start(root: &Path) -> Self {
        let port = crate::host::own_port();
        let child = Command::new("git")
            .args([
                "daemon",
                "--export-all",
                "--reuseaddr",
                "--listen=127.0.0.1",
            ])
            .arg(format!("--port={port}"))
            .arg(format!("--base-path={}", root.display()))
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("git daemon");
        Self(child, port)
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        let _ = Command::new("pkill")
            .args(["-P", &self.0.id().to_string()])
            .status();
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A project gets to a machine that lacks it from its remote, or by a bundle, and is one project.
#[test]
fn a_project_is_set_up_where_it_is_not() {
    run(async {
        let mut w = world(true).await;
        let s = w.desk.services.clone();
        let m = s.machines.services(&w.ka).expect("a");
        let root = tempfile::tempdir().expect("root");
        let bare = root.path().join("tools.git");
        let path = |p: &Path| p.display().to_string();
        let add = async |name: &str, repo: &Path| {
            m.projects
                .add_project(&Project {
                    name: name.into(),
                    repo_path: path(repo),
                    base_branch: "main".into(),
                    color: "var(--red)".into(),
                    pic: "lucide:rocket".into(),
                    env: "SECRET=hunter2".into(),
                    delete_branch_on_remove: true,
                    ..Project::default()
                })
                .await
                .expect("project")
        };
        // One that has a remote.
        let cloned = w.a.repo("tools");
        git(&cloned, &["clone", "-q", "--bare", ".", &path(&bare)]);
        let remote = Remote::start(root.path());
        let url = format!("git://127.0.0.1:{}/tools.git", remote.1);
        git(&cloned, &["remote", "add", "origin", &url]);
        let tools = add("Tools", &cloned).await;
        // One that has none, and one whose remote B cannot read.
        let alone = w.a.repo("alone");
        std::fs::write(alone.join("big.bin"), random(3 << 20)).expect("file");
        git(&alone, &["add", "."]);
        git(&alone, &["commit", "-qm", "big"]);
        git(&alone, &["branch", "topic"]);
        let alone = add("Alone", &alone).await;
        let private = w.a.repo("private");
        let gone = "git://127.0.0.1:9/private.git";
        git(&private, &["remote", "add", "origin", gone]);
        let private = add("Private", &private).await;

        until("listed", || async {
            let all = s.projects.list_projects().await.expect("projects");
            ["Tools", "Alone", "Private"]
                .iter()
                .all(|n| all.iter().any(|p| p.name == *n))
        })
        .await;
        let find = async |name: &str| {
            let all = s.projects.list_projects().await.expect("projects");
            let mut named: Vec<_> = all.into_iter().filter(|p| p.name == name).collect();
            assert_eq!(named.len(), 1, "{name} is one row");
            named.remove(0)
        };
        let _ = (&tools, &alone, &private);
        for (name, how) in [
            ("Tools", "clone"),
            ("Alone", "bundle"),
            ("Private", "bundle"),
        ] {
            let p = find(name).await;
            let e = s.at(&w.kb, &p.id).err().expect("not there");
            assert_eq!(e.kind, recur_services::ErrorKind::NotThere);
            let began = std::time::Instant::now();
            // Asked for twice, it is set up once.
            let (one, two) = tokio::join!(
                s.manager.ensure_project(&w.kb, &p.id),
                s.manager.ensure_project(&w.kb, &p.id),
            );
            let id = one.unwrap_or_else(|e| panic!("{name}: {}", e.message));
            assert_eq!(id, two.expect("the same"));
            println!("{name} by {how} in {:?}", began.elapsed());
            let p = find(name).await;
            assert_eq!(p.id, id);
            let setups = s.manager.list_project_setups().await.expect("setups");
            assert!(setups.iter().all(|s| s.done), "{setups:?}");
            let there = s.at(&w.kb, &p.id).expect("there");
            let got = there.projects.get_project(&p.id).await.expect("project");
            assert_eq!(
                (got.name.as_str(), got.color.as_str()),
                (name, "var(--red)")
            );
            assert_eq!(got.pic, "lucide:rocket");
            // Nothing that runs, and none of its settings.
            assert!(
                !got.delete_branch_on_remove && got.env.is_empty(),
                "{got:?}"
            );
            assert!(got.repo_path.contains("/home/Recur/"), "{}", got.repo_path);
            let repo = Path::new(&got.repo_path);
            assert_eq!(git(repo, &["status", "--porcelain"]), "");
            assert_eq!(git(repo, &["rev-parse", "--abbrev-ref", "HEAD"]), "main");
            let remotes = git(repo, &["remote", "-v"]);
            match name {
                "Tools" => assert!(remotes.contains(&url), "{remotes}"),
                "Private" => assert!(remotes.contains(gone), "{remotes}"),
                _ => {
                    assert_eq!(remotes, "");
                    assert!(git(repo, &["branch"]).contains("topic"));
                    assert!(repo.join("big.bin").exists());
                }
            }
            let ws = there
                .workspaces
                .create_workspace(&p.id, "There", "main", "agent", "", "", None)
                .await
                .expect("workspace");
            assert_eq!(s.machines.place(&ws.id).as_ref(), Some(&w.kb));
        }
        // Of several other machines none is taken in place of one that cannot be cloned from.
        let third = {
            let mut h = Host::start();
            let at = h.listen();
            let added = s.machines.add(&format!("ws://{at}"), &h.code()).await;
            (added.expect("added").key, h)
        };
        until("third", || async { w.desk.state(&third.0) }).await;
        let p = find("Private").await;
        let e = s.manager.ensure_project(&third.0, &p.id).await;
        let e = e.expect_err("two have it");
        assert!(e.message.contains("Several machines"), "{}", e.message);
        assert!(s.at(&third.0, &p.id).is_err());
        // No machine that has it can be reached: it says so, and can be tried again.
        let more = w.a.repo("more");
        add("More", &more).await;
        until("listed", || async {
            let all = s.projects.list_projects().await.expect("projects");
            all.iter().any(|p| p.name == "More")
        })
        .await;
        let p = find("More").await;
        w.a.kill();
        until("offline", || async { !w.desk.state(&w.ka) }).await;
        let e = s
            .manager
            .ensure_project(&w.kb, &p.id)
            .await
            .expect_err("no");
        assert!(e.message.contains("can be reached"), "{}", e.message);
        let at = w.at[1].clone();
        w.a.restart(&at);
        until("back", || async { w.desk.state(&w.ka) }).await;
        s.manager.ensure_project(&w.kb, &p.id).await.expect("now");
    });
}

fn random(n: usize) -> Vec<u8> {
    let mut x = 0x2545_f491_4f6c_dd1du64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x as u8
    };
    (0..n).map(|_| next()).collect()
}

/// CPU seconds a process has used.
fn cpu(pid: u32) -> f64 {
    let out = Command::new("/bin/ps")
        .args(["-o", "time=", "-p", &pid.to_string()])
        .output()
        .expect("ps");
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let parts = text.split([':', '-']).map(|p| p.parse().unwrap_or(0.0));
    parts.fold(0.0, |sum: f64, p: f64| sum * 60.0 + p)
}

/// What a Manager in between costs, against the same machine reached directly.
/// `cargo nextest run --release -p recur-host --run-ignored only --no-capture -E 'test(manager::what)'`
#[test]
#[ignore = "measures"]
fn what_a_manager_costs() {
    use crate::numbers::{spread, time};
    run(async {
        let mut w = world(true).await;
        let ws = w.workspace(&w.ka, "Numbers").await;
        let mut direct = Desk::pair(&w.a, &format!("ws://{}", w.at[1])).await;
        until("listed", || async {
            let all = direct.services.workspaces.list_workspaces().await;
            all.is_ok_and(|l| l.iter().any(|x| x.id == ws.id))
        })
        .await;
        for (name, desk) in [("direct", &direct), ("Manager", &w.desk)] {
            let t = time(500, || desk.services.workspaces.get_workspace(&ws.id)).await;
            spread(&format!("get_workspace, {name}"), t);
            let t = &desk.services.terminal;
            let term = t.open_terminal(&ws.id, 80, 24).await.expect("open");
            t.attach_terminal(&term.id).await.expect("attach");
            tokio::time::sleep(Duration::from_secs(1)).await;
            let mut echoes = Vec::new();
            for i in 0..40u8 {
                let key = char::from(b'a' + i % 26).to_string();
                let mark = desk.mark();
                let at = std::time::Instant::now();
                t.write_terminal(&term.id, &key).await.expect("write");
                desk.wait_quickly(mark, |e| match e {
                    AppEvent::Term(recur_term::Event::Data { id, .. }) if *id == term.id => {
                        Some(())
                    }
                    _ => None,
                })
                .await;
                echoes.push(at.elapsed());
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            spread(&format!("keystroke echo, {name}"), echoes);
            t.close_terminal(&term.id).await.expect("close");
        }
        // A long reply, as a model writes it, and what each hop does with it.
        for who in [
            "nobody on the Manager",
            "an app on the Manager",
            "an app and a phone",
        ] {
            let mut phone = None;
            if who.starts_with("nobody") {
                w.desk.die();
            } else if who.ends_with("Manager") {
                w.desk.relaunch().await;
            } else {
                let mut p = Phone::pair(&w.at[0], &w.manager.code_for("phone")).await;
                let chat = json!({"workspace_id": ws.id, "code": "PA"});
                let focus = p.call("workspaces.set_workspace_chat_focus", chat).await;
                focus.expect("focus");
                phone = Some(tokio::spawn(async move {
                    p.listen(Duration::from_secs(120)).await;
                }));
            }
            let marker: &'static str = format!("MARK-N-{}", who.len()).leak();
            let flood = Say::Flood(6000, Duration::from_millis(2));
            w.model.script(marker, vec![vec![flood]]);
            let pids = [w.a.child.id(), w.manager.child.id()];
            tokio::time::sleep(Duration::from_secs(3)).await;
            let before = pids.map(cpu);
            let mark = direct.mark();
            let began = std::time::Instant::now();
            let sent = direct.send(&ws.id, &format!("{marker} go"));
            sent.await.expect("joined").expect("turn");
            direct.idle(mark, &ws.id).await;
            let took = began.elapsed();
            tokio::time::sleep(Duration::from_secs(1)).await;
            let after = pids.map(cpu);
            println!(
                "6,000 deltas in {took:.1?}, {who}: machine {:.2} s CPU, Manager {:.2} s CPU",
                after[0] - before[0],
                after[1] - before[1],
            );
            if let Some(p) = phone {
                p.abort();
            }
            direct.forget();
            w.desk.forget();
        }
        direct.die();
    });
}

/// The Manager in a Linux container, which reaches nothing on this machine: an app pairs with it
/// and a machine here dials it. `RECUR_E2E_MANAGER=127.0.0.1:PORT` and `RECUR_E2E_CODES=A,B`, two
/// codes of it.
#[test]
#[ignore = "needs a container"]
fn a_manager_in_a_container() {
    let var = |k: &str| std::env::var(k).expect("set");
    let (addr, codes) = (var("RECUR_E2E_MANAGER"), var("RECUR_E2E_CODES"));
    let (one, two) = codes.split_once(',').expect("two codes");
    run(async {
        let model = Model::start().await;
        let mut laptop = Host::start();
        laptop.listen();
        let target = format!("ws://{addr}");
        laptop
            .ask(HostRequest::Join {
                target: target.clone(),
                code: one.into(),
            })
            .expect("asked")
            .host
            .expect("joined");
        let mut desk = Desk::managing(&target, two).await;
        let s = desk.services.clone();
        let find = || s.machines.list().into_iter().find(|m| m.dialed);
        until("there", || async { find().is_some_and(|m| m.connected()) }).await;
        desk.on(&find().expect("laptop").key);
        desk.use_model(&model, true).await;
        let project = desk.project(&laptop.repo("repo")).await;
        let ws = desk.workspace(&project, "Through Linux").await;
        run_in_terminal(&s, &ws.id).await;
        model.script("MARK-LINUX", vec![vec![text("Through a container.")]]);
        let mark = desk.mark();
        let sent = desk.send(&ws.id, "MARK-LINUX");
        sent.await.expect("joined").expect("turn");
        desk.idle(mark, &ws.id).await;
        until("saved there", || async {
            let st = s.manager.save_status(&ws.id).await.expect("status");
            st.saved_at > 0 && !st.behind
        })
        .await;
        laptop.kill();
        until("offline", || async {
            find().is_some_and(|m| !m.connected())
        })
        .await;
        let items = s.workspaces.workspace_chat_items(&ws.id, "PA").await;
        let items = items.expect("read in the container");
        assert!(items.iter().any(|i| i.text == "Through a container."));
        let diff = s.code.diff_vs_base(&project.id, &ws.id).await;
        diff.expect("and the code");
    });
}
