//! One repository on three machines, one of them the desktop's own: what a person sees is one
//! project with workspaces everywhere, and what they do lands where it belongs.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;

use recur_domain::{Project, Workspace, is_permanent};
use recur_remote::{PairRequest, RemoteClient, Router, RouterOptions, Target, pair};
use recur_services::{ErrorKind, Services};
use recur_store::{Store, TokenVault, paths};
use serde_json::json;

use crate::desk::until;
use crate::host::{Host, git};
use crate::run_in_terminal;

const OLD: &str = "app.old-one";

/// A host that has the repository as project `id`, a workspace of the same legacy id as the
/// others have, and a `gh` that lists what `prs.json` in the parent of its data says.
fn host(id: &str, name: &str) -> Host {
    Host::start_with(|root| {
        let repo = root.join("repo");
        std::fs::create_dir(&repo).expect("repo");
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "the same everywhere\n").expect("file");
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "first"]);
        // Each machine spells the remote its own way.
        let url = match name {
            "here" => "git@github.com:acme/app.git",
            "a" => "https://github.com/acme/app",
            _ => "ssh://git@GitHub.com:22/acme/app.git",
        };
        git(&repo, &["remote", "add", "origin", url]);
        let old = root.join("worktrees/app/old-one");
        let path = old.display().to_string();
        git(&repo, &["worktree", "add", "-qb", "old-one", &path]);
        std::fs::write(old.join("where.txt"), name).expect("file");

        std::fs::create_dir(root.join("data")).expect("data");
        let store = Store::open(&paths::db_path(&root.join("data"))).expect("store");
        let project = |id: &str, repo: &Path| Project {
            id: id.into(),
            name: id.into(),
            repo_path: repo.display().to_string(),
            base_branch: "main".into(),
            ..Project::default()
        };
        store.add_project(project(id, &repo)).expect("project");
        if name == "b" {
            let alone = root.join("alone");
            std::fs::create_dir(&alone).expect("repo");
            git(&alone, &["init", "-q", "-b", "main"]);
            git(&alone, &["commit", "-q", "--allow-empty", "-m", "first"]);
            store.add_project(project("alone", &alone)).expect("second");
        }
        let legacy = Workspace {
            id: OLD.into(),
            project_id: id.into(),
            goal: name.into(),
            short: name.into(),
            branch: "old-one".into(),
            base_branch: "main".into(),
            worktree_path: path,
            ..Workspace::default()
        };
        store.add_workspace(legacy).expect("workspace");
        store.close().expect("closed");

        let bin = root.join("home/.local/bin");
        std::fs::create_dir_all(&bin).expect("bin");
        let prs = root.join("prs.json");
        std::fs::write(&prs, "[]").expect("prs");
        let gh = format!(
            "#!/bin/sh\ncase \"$*\" in\n\
             *\"pr list\"*open*) cat '{}' ;;\n*\"pr list\"*) echo '[]' ;;\n\
             *user*) echo tester ;;\n*\"auth status\"*|*--version*) ;;\n*) exit 1 ;;\nesac\n",
            prs.display()
        );
        std::fs::write(bin.join("gh"), gh).expect("gh");
        let run = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(bin.join("gh"), run).expect("mode");
        Vec::new()
    })
}

async fn workspaces(s: &Services) -> Vec<(String, String)> {
    let all = s.workspaces.list_workspaces().await.expect("list");
    let mut all: Vec<_> = all.into_iter().map(|w| (w.id, w.project_id)).collect();
    all.sort();
    all
}

#[test]
fn one_repository_on_three_machines() {
    let (mut here, mut a, mut b) = (host("app", "here"), host("site", "a"), host("app", "b"));
    let addrs = [here.listen(), a.listen(), b.listen()];
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        // The desktop's own backend: a whole one, in a process that can reach nothing of ours.
        let target = Target::parse(&format!("ws://{}", addrs[0])).expect("target");
        let req = PairRequest {
            code: here.code(),
            name: "window".into(),
            kind: "desktop".into(),
        };
        let paired = pair(&target, &req).await.expect("paired");
        let handle = tokio::runtime::Handle::current();
        let own = RemoteClient::connect(&handle, target, paired.token);
        own.connected().await.expect("connected");
        let local = own.services();

        let dir = tempfile::tempdir().expect("tempdir");
        let (_router, s) = Router::start(
            local.clone(),
            &handle,
            RouterOptions {
                data_dir: dir.path().to_owned(),
                tokens: Arc::new(TokenVault::new(dir.path(), false)),
                machine_id: Some(paired.machine),
                device_name: "Laptop".into(),
            },
        );
        let add = async |h: &Host, addr: &str| {
            let m = s.machines.add(&format!("ws://{addr}"), &h.code()).await;
            m.expect("added").key
        };
        let ka = add(&a, &addrs[1]).await;
        let kb = add(&b, &addrs[2]).await;
        let alone = format!("{kb}~alone");
        until("one row", || async {
            let all = s.projects.list_projects().await.expect("projects");
            let ids: Vec<_> = all.iter().map(|p| p.id.as_str()).collect();
            ids == ["app", &*alone]
        })
        .await;

        // The same legacy id three times: three workspaces of one project.
        let old = [OLD.to_owned(), format!("{ka}~{OLD}"), format!("{kb}~{OLD}")];
        until("the old ones", || async {
            let all = workspaces(&s).await;
            let want = old
                .iter()
                .all(|id| all.contains(&(id.clone(), "app".into())));
            want && all.len() == 3
        })
        .await;
        for (id, name) in old.iter().zip(["here", "a", "b"]) {
            let ws = s.workspaces.get_workspace(id).await.expect("old");
            assert_eq!((ws.goal.as_str(), &ws.id), (name, id));
            let f = s.code.read_file("app", id, "where.txt").await;
            assert_eq!(f.expect("file").content, name);
        }

        // Made on each, opened on each: files, a chat, a terminal.
        let mut made = Vec::new();
        for (key, name) in [("", "here"), (&*ka, "a"), (&*kb, "b")] {
            let at = s.at(key, "app").expect("has the project");
            let ws = at
                .workspaces
                .create_workspace("app", "Try it", "main", "agent", "", "", None)
                .await
                .unwrap_or_else(|e| panic!("on {name}: {e}"));
            assert!(is_permanent(&ws.id), "{}", ws.id);
            assert_eq!(ws.project_id, "app");
            assert_eq!(s.machines.place(&ws.id).unwrap_or_default(), key);
            until("worktree", || async {
                let w = s.workspaces.get_workspace(&ws.id).await;
                w.is_ok_and(|w| crate::desk::made(&w))
            })
            .await;
            let w = s.workspaces.get_workspace(&ws.id).await.expect("made");
            let slug = w.branch.rsplit('/').next().expect("branch").to_owned();
            assert!(!slug.contains('_'), "a person's name for it: {slug}");
            assert!(Path::new(&w.worktree_path).ends_with(&slug));
            s.code
                .write_file("app", &ws.id, "where.txt", name)
                .await
                .expect("written");
            let f = s.code.read_file("app", &ws.id, "where.txt").await;
            assert_eq!(f.expect("file").content, name);
            let tab = s.workspaces.create_workspace_chat(&ws.id).await;
            let tab = tab.expect("chat");
            let items = s.workspaces.workspace_chat_items(&ws.id, &tab.code).await;
            assert!(items.expect("items").is_empty());
            let chats = s.workspaces.list_workspace_chats(&ws.id).await;
            assert!(chats.expect("chats").iter().any(|t| t.code == tab.code));
            run_in_terminal(&s, &ws.id).await;
            made.push(w);
        }
        until("all listed", || async {
            let all = workspaces(&s).await;
            let has = |w: &Workspace| all.contains(&(w.id.clone(), "app".into()));
            made.iter().all(has) && all.len() == 6
        })
        .await;
        for (host, w) in [(&here, &made[0]), (&a, &made[1]), (&b, &made[2])] {
            assert!(
                w.worktree_path
                    .contains(&*host.path("").display().to_string())
            );
        }

        // A project one machine has.
        let e = s.at(&ka, &alone).err().expect("not there");
        assert_eq!(e.kind, ErrorKind::NotThere, "{}", e.message);
        let at_b = s.at(&kb, &alone).expect("there");
        assert!(at_b.projects.list_branches(&alone).await.is_ok());

        // Every machine's gh lists the same pull requests; the first is of a's workspace.
        let listed = |number: i64, head: &str| {
            json!({
                "number": number, "title": format!("PR {number}"), "state": "OPEN",
                "url": format!("https://github.com/acme/app/pull/{number}"),
                "headRefName": head, "baseRefName": "main",
                "author": {"login": "tester"},
            })
        };
        let prs = json!([listed(7, &made[1].branch), listed(8, "elsewhere")]).to_string();
        for h in [&here, &a, &b] {
            std::fs::write(h.path("prs.json"), &prs).expect("prs");
        }
        for key in ["", &*ka, &*kb] {
            let at = s.at(key, "app").expect("there");
            at.prs.sync_github_prs().await.expect("synced");
        }
        let row = |n: i64| format!("gh-app-{n}");
        let want = [(row(7), made[1].id.clone()), (row(8), String::new())];
        until("one row each", || async {
            let all = s.prs.list_prs().await.expect("prs");
            let app = all.into_iter().filter(|p| p.project_id == "app");
            let mut app: Vec<_> = app.map(|p| (p.id, p.workspace_id)).collect();
            app.sort();
            app == want
        })
        .await;

        // No id of this client reached a machine.
        for h in [&here, &a, &b] {
            for file in ["recur.db", "recur.db-wal"] {
                let bytes = std::fs::read(h.path("data").join(file)).unwrap_or_default();
                for key in [&ka, &kb] {
                    let hit = bytes.windows(key.len()).any(|w| w == key.as_bytes());
                    assert!(!hit, "a prefixed id is in {file}");
                }
            }
        }

        // One goes and comes back: its rows stay, the others work.
        a.kill();
        until("offline", || async {
            let all = s.machines.list();
            all.iter().any(|m| m.key == ka && !m.connected())
        })
        .await;
        assert_eq!(workspaces(&s).await.len(), 6);
        assert!(s.workspaces.get_workspace(&made[1].id).await.is_err());
        for w in [&made[0], &made[2]] {
            let got = s
                .workspaces
                .get_workspace(&w.id)
                .await
                .expect("still there");
            assert_eq!(got.project_id, "app");
        }
        let at_a = s.at(&ka, "app").expect("saved");
        assert!(at_a.projects.list_branches("app").await.is_err());
        a.restart(&addrs[1]);
        s.machines.retry(&ka);
        until("back", || async {
            let at_a = s.at(&ka, "app").expect("saved");
            at_a.projects.list_branches("app").await.is_ok()
        })
        .await;
        let f = s.code.read_file("app", &made[1].id, "where.txt").await;
        assert_eq!(f.expect("file").content, "a");
        run_in_terminal(&s, &made[1].id).await;
        assert_eq!(s.projects.list_projects().await.expect("list").len(), 2);
    });
}
