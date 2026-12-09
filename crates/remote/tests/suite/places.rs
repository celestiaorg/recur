//! One list over several places: workspaces that keep their ids, projects and pull requests
//! that are one row.

use std::sync::Arc;

use recur_domain::{Pr, PrSource, Project, ProjectGroup, Workspace, machine_of};
use recur_services::events::{PrRef, PrUpdated, PrsSynced, WorkspaceUpdated};
use recur_services::fake::{Fake, Overrides, Seed};
use recur_services::machines::MachineState;
use recur_services::{AppEvent, ErrorKind, Services};
use serde_json::json;

use crate::router::{Client, add, fake, next, until_async};
use crate::support::{Host, lists_read, until};

fn project(id: &str, key: &str) -> Project {
    Project {
        id: id.into(),
        name: id.into(),
        join_key: key.into(),
        ..Project::default()
    }
}

fn workspace(id: &str, project: &str) -> Workspace {
    Workspace {
        id: id.into(),
        project_id: project.into(),
        ..Workspace::default()
    }
}

fn pr(id: &str, project: &str, number: i64, workspace: &str) -> Pr {
    Pr {
        id: id.into(),
        project_id: project.into(),
        number,
        workspace_id: workspace.into(),
        title: format!("as {id} has it"),
        source: PrSource::GitHub,
        ..Pr::default()
    }
}

/// A machine with these rows, that answers what it was asked about in the workspace's goal.
fn machine(f: impl FnOnce(&mut Seed)) -> (Arc<Fake>, Services) {
    let create =
        |_: &mut Seed, (project, ..): (String, String, String, String, String, String, _)| {
            Ok(workspace("new.toasty-bagel_aaaaaaaa", &project))
        };
    let (fake, services) = fake(Overrides::default().create_workspace(create));
    fake.with_seed(|s| {
        *s = Seed::default();
        f(s);
    });
    (fake, services)
}

/// This machine and two others, all connected and their rows here.
struct Three {
    here: Arc<Fake>,
    a: Arc<Fake>,
    b: Arc<Fake>,
    hosts: Vec<Host>,
    client: Client,
    router: Arc<recur_remote::Router>,
    services: Services,
    local: Services,
    ka: String,
    kb: String,
}

impl Three {
    async fn new(
        here: impl FnOnce(&mut Seed),
        a: impl FnOnce(&mut Seed),
        b: impl FnOnce(&mut Seed),
    ) -> Self {
        let (here, local) = machine(here);
        let (a, at_a) = machine(a);
        let (b, at_b) = machine(b);
        let hosts = vec![Host::start(at_a).await, Host::start(at_b).await];
        let client = Client::new();
        let (router, services) = client.start(local.clone());
        let ka = add(&services, &hosts[0]).await;
        // What both have is the first's.
        lists_read(&services, &[&hosts[0].services]).await;
        let kb = add(&services, &hosts[1]).await;
        lists_read(&services, &[&hosts[1].services]).await;
        let three = Self {
            here,
            a,
            b,
            hosts,
            client,
            router,
            services,
            local,
            ka,
            kb,
        };
        three.settled().await;
        three
    }

    /// Until what the machines have is what the list shows.
    async fn settled(&self) {
        let rows = |f: &Fake| f.with_seed(|s| s.workspaces.clone());
        let permanent: std::collections::HashSet<String> = [&self.a, &self.b]
            .iter()
            .flat_map(|f| rows(f))
            .map(|w| w.id)
            .filter(|id| recur_domain::is_permanent(id))
            .collect();
        let want = permanent.len();
        until_async("rows", || async {
            let projects = self.services.projects.list_projects().await.unwrap();
            let all = self.services.workspaces.list_workspaces().await.unwrap();
            let known: std::collections::HashSet<_> = projects.iter().map(|p| &p.id).collect();
            all.len() >= want && all.iter().all(|w| known.contains(&w.project_id))
        })
        .await;
    }

    async fn projects(&self) -> Vec<String> {
        let all = self.services.projects.list_projects().await.unwrap();
        all.into_iter().map(|p| p.id).collect()
    }

    async fn workspaces(&self) -> Vec<(String, String)> {
        let all = self.services.workspaces.list_workspaces().await.unwrap();
        let mut all: Vec<_> = all.into_iter().map(|w| (w.id, w.project_id)).collect();
        all.sort();
        all
    }
}

const W: &str = "app.toasty-bagel_k7mq2xf9";
const V: &str = "site.zesty-ramen_abcdefgh";
const KEY: &str = "github.com/acme/app";

fn app(s: &mut Seed, id: &str) {
    s.projects.push(project(id, KEY));
}

#[tokio::test(flavor = "multi_thread")]
async fn one_project_on_three_machines_is_one_row() {
    let t = Three::new(
        |s| {
            app(s, "app");
            app(s, "app-2");
            s.workspaces.push(workspace("app.old-one", "app"));
        },
        |s| {
            app(s, "website");
            s.projects.push(project("app", ""));
            s.workspaces.push(workspace(W, "website"));
            s.workspaces.push(workspace("app.old-one", "app"));
        },
        |s| {
            app(s, "app");
            s.projects.push(project("infra", "github.com/acme/infra"));
            s.workspaces.push(workspace("app.old-one", "app"));
            s.workspaces.push(workspace(V, "infra"));
        },
    )
    .await;
    let (ka, kb) = (t.ka.as_str(), t.kb.as_str());
    let infra = format!("{kb}~infra");
    let unjoined = format!("{ka}~app");
    assert_eq!(t.projects().await, ["app", "app-2", &unjoined, &infra]);
    let mut want = vec![
        ("app.old-one".to_owned(), "app".to_owned()),
        (W.to_owned(), "app".to_owned()),
        (format!("{ka}~app.old-one"), unjoined.clone()),
        (format!("{kb}~app.old-one"), "app".to_owned()),
        (V.to_owned(), infra.clone()),
    ];
    want.sort();
    assert_eq!(t.workspaces().await, want);

    // Where each is.
    let m = &t.services.machines;
    for (id, at) in [
        ("app.old-one", None),
        (W, Some(ka)),
        (V, Some(kb)),
        ("app.never-seen_zzzzzzzz", None),
        (&*format!("{ka}~app.old-one"), Some(ka)),
    ] {
        assert_eq!(m.place(id).as_deref(), at, "{id}");
    }
    let places = [
        (None, "app".to_owned()),
        (Some(ka.to_owned()), "website".to_owned()),
        (Some(kb.to_owned()), "app".to_owned()),
    ];
    assert_eq!(m.project_places("app"), places);

    // Calls go there with that machine's own ids.
    let got = t.services.workspaces.get_workspace(W).await.unwrap();
    assert_eq!((got.id.as_str(), got.project_id.as_str()), (W, "app"));
    let legacy = format!("{kb}~app.old-one");
    let got = t.services.workspaces.get_workspace(&legacy).await.unwrap();
    assert_eq!((got.id, got.project_id), (legacy, "app".to_owned()));
    let got = t.services.workspaces.get_workspace("app.old-one").await;
    assert_eq!(got.unwrap().id, "app.old-one");

    // Created where a person chose.
    for (key, there) in [("", None), (ka, Some(ka)), (kb, Some(kb))] {
        let s = t.services.at(key, "app").unwrap();
        let ws = s
            .workspaces
            .create_workspace("app", "x", "", "agent", "", "", None)
            .await
            .unwrap();
        assert_eq!(ws.project_id, "app", "on {key:?}");
        if there.is_some() {
            // The reply itself says where it is.
            t.services.workspaces.get_workspace(W).await.unwrap();
        }
    }
    let e = t.services.at(ka, &infra).err().unwrap();
    assert_eq!(e.kind, ErrorKind::NotThere, "{}", e.message);
    assert!(e.message.contains("host"), "{}", e.message);
    assert_eq!(
        t.services.at("", &infra).err().unwrap().kind,
        ErrorKind::NotThere
    );
    let e = m.services(ka).unwrap().projects.list_branches(&infra).await;
    assert_eq!(e.unwrap_err().kind, ErrorKind::NotThere);
    // Without a choice it is the row's own machine.
    let branches = t.services.projects.list_branches("app").await;
    assert!(branches.is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_legacy_id_on_two_machines_never_mixes() {
    let seed = |s: &mut Seed, name: &str| {
        app(s, "app");
        let mut w = workspace("app.old-one", "app");
        w.goal = name.into();
        s.workspaces.push(w);
        s.prs.push(pr("482", "app", 0, "app.old-one"));
    };
    let t = Three::new(|s| seed(s, "here"), |s| seed(s, "a"), |s| seed(s, "b")).await;
    for (prefix, goal) in [
        ("".to_owned(), "here"),
        (format!("{}~", t.ka), "a"),
        (format!("{}~", t.kb), "b"),
    ] {
        let id = format!("{prefix}app.old-one");
        let ws = t.services.workspaces.get_workspace(&id).await.unwrap();
        assert_eq!((ws.id.as_str(), ws.goal.as_str()), (id.as_str(), goal));
        let pr = t
            .services
            .prs
            .get_pr(&format!("{prefix}482"))
            .await
            .unwrap();
        assert_eq!((pr.workspace_id, pr.project_id.as_str()), (id, "app"));
    }
    assert_eq!(t.workspaces().await.len(), 3);
    assert_eq!(t.projects().await, ["app"]);
    assert_eq!(t.services.prs.list_prs().await.unwrap().len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_workspace_listed_twice_is_one_row() {
    let seed = |s: &mut Seed| {
        app(s, "app");
        s.workspaces.push(workspace(W, "app"));
    };
    let t = Three::new(|s| app(s, "app"), seed, seed).await;
    assert_eq!(t.workspaces().await, [(W.to_owned(), "app".to_owned())]);
    assert_eq!(t.services.machines.place(W).as_ref(), Some(&t.ka));
    let conflicts = t.services.manager.list_conflicts().await.unwrap();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(
        (&conflicts[0].machine, &conflicts[0].claimant),
        (&t.ka, &t.kb)
    );
    // A human says which it is.
    let choose = t.services.manager.resolve_conflict(W, &t.kb).await;
    choose.unwrap();
    assert_eq!(t.services.machines.place(W).as_ref(), Some(&t.kb));
    // This machine wins once it has it too.
    t.here.with_seed(|s| s.workspaces.push(workspace(W, "app")));
    assert_eq!(t.workspaces().await.len(), 1);
    assert_eq!(t.services.machines.place(W), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_workspace_is_routed_before_its_event_is_seen() {
    let mut t = Three::new(|s| app(s, "app"), |s| app(s, "app"), |s| app(s, "app")).await;
    let mut events = t.services.subscribe();
    t.b.with_seed(|s| s.workspaces.push(workspace(W, "app")));
    t.b.dispatch(AppEvent::WorkspaceUpdated(Arc::new(WorkspaceUpdated {
        workspace_id: W.into(),
        ..Default::default()
    })));
    let seen = next(
        &mut events,
        |e| matches!(e, AppEvent::WorkspaceUpdated(w) if w.workspace_id == W),
    );
    seen.await;
    assert_eq!(t.services.machines.place(W).as_deref(), Some(&*t.kb));
    assert_eq!(t.services.workspaces.get_workspace(W).await.unwrap().id, W);
    until_async("listed", || async { t.workspaces().await.len() == 1 }).await;

    // Offline, its place is still known, and a cold start knows it too.
    let file = t.client.dir.path().join(format!("machines/{}.json", t.kb));
    until("on disk", || {
        std::fs::read_to_string(&file).is_ok_and(|s| s.contains(W))
    })
    .await;
    for h in &mut t.hosts {
        h.stop().await;
    }
    until("offline", || {
        let all = t.services.machines.list();
        all.iter()
            .all(|m| matches!(m.state, MachineState::Offline(_)))
    })
    .await;
    assert_eq!(t.workspaces().await, [(W.to_owned(), "app".to_owned())]);
    assert!(t.services.workspaces.get_workspace(W).await.is_err());
    let (kb, client, local) = (t.kb.clone(), t.client, t.local.clone());
    drop((t.router, t.services));
    let (_router, cold) = client.start(local);
    assert_eq!(cold.machines.place(W), Some(kb));
    let rows = cold.workspaces.list_workspaces().await.unwrap();
    assert_eq!(
        (rows[0].id.as_str(), rows[0].project_id.as_str()),
        (W, "app")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn pull_requests_seen_from_several_places_are_one_row() {
    let t = Three::new(
        |s| {
            app(s, "app");
            s.prs.push(pr("gh-app-7", "app", 7, ""));
            s.prs.push(pr("gh-app-9", "app", 9, ""));
        },
        |s| {
            app(s, "site");
            s.workspaces.push(workspace(W, "site"));
            s.workspaces[0].host_pr_id = "gh-site-9".into();
            s.prs.push(pr("gh-site-7", "site", 7, W));
            s.prs.push(pr("gh-site-9", "site", 9, ""));
            s.prs.push(pr("gh-site-8", "site", 8, ""));
        },
        |s| {
            app(s, "app");
            s.prs.push(pr("gh-app-7", "app", 7, ""));
            s.prs.push(pr("gh-app-8", "app", 8, ""));
        },
    )
    .await;
    let only_a = format!("{}~gh-site-8", t.ka);
    let list = || async {
        let mut all = t.services.prs.list_prs().await.unwrap();
        all.sort_by_key(|p| p.number);
        let row = |p: Pr| (p.id, p.project_id, p.workspace_id, p.title);
        all.into_iter().map(row).collect::<Vec<_>>()
    };
    let row = |id: &str, ws: &str, title: &str| {
        (
            id.to_owned(),
            "app".to_owned(),
            ws.to_owned(),
            format!("as {title} has it"),
        )
    };
    let want = [
        row("gh-app-7", W, "gh-app-7"),
        row(&only_a, "", "gh-site-8"),
        row("gh-app-9", "", "gh-app-9"),
    ];
    until_async("one row each", || async { list().await == want }).await;
    let all = t.services.workspaces.list_workspaces().await.unwrap();
    assert_eq!(all[0].host_pr_id, "gh-app-9", "ids inside rows too");

    // Drafts and calls are the workspace's machine's; what the pull request is, its row's own.
    t.a.with_seed(|s| s.prs[0].pending_comments = vec![Default::default()]);
    let got = t.services.prs.get_pr("gh-app-7").await.unwrap();
    assert_eq!(
        (got.id.as_str(), got.workspace_id.as_str()),
        ("gh-app-7", W)
    );
    assert_eq!(
        (got.title.as_str(), got.pending_comments.len()),
        ("as gh-app-7 has it", 1)
    );
    let closed = t.services.prs.close_pr("gh-app-7").await.unwrap();
    assert_eq!(closed.title, "as gh-site-7 has it", "it did it");
    // Another place can still be asked.
    let b = t.services.at(&t.kb, "app").unwrap();
    assert_eq!(
        b.prs.get_pr("gh-app-7").await.unwrap().title,
        "as gh-app-7 has it"
    );

    // Events of any place are about the one row; a place without the workspace does not take
    // it away, and a row that is another's is not removed.
    let mut events = t.services.subscribe();
    t.b.dispatch(AppEvent::PrRemoved(PrRef {
        pr_id: "gh-app-7".into(),
    }));
    t.b.dispatch(AppEvent::PrUpdated(Arc::new(PrUpdated {
        pr_id: "gh-app-7".into(),
        project_id: Some("app".into()),
        number: Some(7),
        source: Some(PrSource::GitHub),
        workspace_id: Some(String::new()),
        title: Some("new title".into()),
        ..Default::default()
    })));
    t.a.dispatch(AppEvent::PrUpdated(Arc::new(PrUpdated {
        pr_id: "gh-site-7".into(),
        project_id: Some("site".into()),
        number: Some(7),
        source: Some(PrSource::GitHub),
        workspace_id: Some(W.into()),
        title: Some("theirs".into()),
        checks_ok: Some(true),
        pending_comments: Some(Vec::new()),
        ..Default::default()
    })));
    t.a.dispatch(AppEvent::PrsSynced(PrsSynced {
        project_id: "site".into(),
        prs: Some(Arc::new(vec![
            pr("gh-site-7", "site", 7, W),
            pr("gh-site-9", "site", 9, ""),
        ])),
    }));
    let mut left = 3;
    while left > 0 {
        let ev = next(&mut events, |e| {
            matches!(
                e,
                AppEvent::PrRemoved(_) | AppEvent::PrUpdated(_) | AppEvent::PrsSynced(_)
            )
        })
        .await;
        left -= 1;
        match ev {
            AppEvent::PrRemoved(_) => panic!("not its row"),
            AppEvent::PrUpdated(p) => {
                assert_eq!(p.pr_id, "gh-app-7");
                assert_eq!((&p.title, p.checks_ok), (&None, None), "not its to say");
                match &p.workspace_id {
                    Some(w) => assert_eq!((w.as_str(), &p.pending_comments), (W, &Some(vec![]))),
                    None => assert_eq!(p.pending_comments, None),
                }
            }
            AppEvent::PrsSynced(s) => {
                assert_eq!(s.project_id, "app");
                assert!(s.prs.iter().all(|p| p.is_empty()), "nor are its rows");
            }
            _ => unreachable!(),
        }
    }

    // One that this machine finds takes the name from the machine that had it first.
    t.here
        .with_seed(|s| s.prs.push(pr("gh-app-8", "app", 8, "")));
    t.here.dispatch(AppEvent::PrUpdated(Arc::new(PrUpdated {
        pr_id: "gh-app-8".into(),
        project_id: Some("app".into()),
        number: Some(8),
        source: Some(PrSource::GitHub),
        ..Default::default()
    })));
    let want = [
        row("gh-app-7", W, "gh-app-7"),
        row("gh-app-8", "", "gh-app-8"),
        row("gh-app-9", "", "gh-app-9"),
    ];
    until_async("renamed", || async { list().await == want }).await;

    // Without the place of its workspace, the row's own answers.
    let mut t = t;
    t.hosts[0].stop().await;
    until("offline", || !t.services.machines.list()[0].connected()).await;
    let got = t.services.prs.get_pr("gh-app-7").await.unwrap();
    assert_eq!(got.title, "as gh-app-7 has it");
}

/// Where this machine has no project, its settings are not whoever was added first's.
#[tokio::test(flavor = "multi_thread")]
async fn a_project_elsewhere_is_set_where_most_of_its_work_is() {
    let t = Three::new(
        |_| {},
        |s| {
            app(s, "first");
            s.workspaces.push(workspace(W, "first"));
        },
        |s| {
            app(s, "busy");
            for n in ["aaaaaaaa", "bbbbbbbb"] {
                let id = format!("app.misty-scone_{n}");
                s.workspaces.push(workspace(&id, "busy"));
            }
        },
    )
    .await;
    let all = t.services.projects.list_projects().await.unwrap();
    let id = format!("{}~first", t.ka);
    assert_eq!(all.len(), 1);
    assert_eq!((all[0].id.as_str(), all[0].name.as_str()), (&*id, "busy"));
    let set = Project {
        app_url: "http://here".into(),
        ..all[0].clone()
    };
    let saved = t.services.projects.update_project_run_config(&set).await;
    assert_eq!(saved.unwrap().id, id);
    let url = |f: &Fake| f.with_seed(|s| s.projects[0].app_url.clone());
    assert_eq!(
        (url(&t.a), url(&t.b)),
        (String::new(), "http://here".into())
    );
    // What it says it has and another has is not its work.
    t.a.with_seed(|s| {
        for n in ["aaaaaaaa", "bbbbbbbb"] {
            let id = format!("app.misty-scone_{n}");
            s.workspaces.push(workspace(&id, "first"));
        }
    });
    t.a.dispatch(AppEvent::WorkspaceUpdated(Arc::new(WorkspaceUpdated {
        workspace_id: "app.misty-scone_cccccccc".into(),
        ..Default::default()
    })));
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let all = t.services.projects.list_projects().await.unwrap();
    assert_eq!(all[0].name, "busy");
}

/// A start without the machine must know where it is, however slow the other lists are.
#[tokio::test(flavor = "multi_thread")]
async fn where_a_workspace_is_is_kept_before_the_slow_lists_are_here() {
    let slow = Overrides::default()
        .get_briefing(|_, ()| recur_services::fake::Answer::later(std::future::pending()));
    let (there, at) = fake(slow);
    there.with_seed(|s| {
        *s = Seed::default();
        app(s, "app");
        s.workspaces.push(workspace(W, "app"));
    });
    let host = Host::start(at).await;
    let client = Client::new();
    let (_router, services) = client.start(machine(|_| {}).1);
    let key = add(&services, &host).await;
    let file = client.dir.path().join(format!("machines/{key}.json"));
    until("on disk", || {
        std::fs::read_to_string(&file).is_ok_and(|s| s.contains(W))
    })
    .await;
}

/// A start goes on with what was begun before it knows what this machine has.
#[tokio::test(flavor = "multi_thread")]
async fn a_project_of_this_machine_is_set_up_elsewhere_right_after_a_start() {
    use recur_services::api::ProjectInstall;
    let (answer, _held) = recur_services::fake::hold();
    let first = parking_lot::Mutex::new(Some(answer));
    let here = Overrides::default()
        .list_projects(move |seed, ()| {
            let held = first.lock().take();
            held.unwrap_or_else(|| Ok(seed.projects.clone()).into())
        })
        .export_project(|_, _| {
            Ok(ProjectInstall {
                remote: "https://github.com/acme/app".into(),
                ..ProjectInstall::default()
            })
        });
    let (here, local) = fake(here);
    here.with_seed(|s| {
        *s = Seed::default();
        app(s, "app");
    });
    let installs = Overrides::default().install_project(|_, _| Ok(project("app", KEY)));
    let (there, at) = fake(installs);
    there.with_seed(|s| *s = Seed::default());
    let host = Host::start(at).await;
    let client = Client::new();
    let (_router, services) = client.start(local);
    let key = add(&services, &host).await;
    let set_up = services.manager.ensure_project(&key, "app").await;
    assert!(set_up.is_ok(), "{set_up:?}");
}

/// A list that is on its way is of before what was heard of since.
#[tokio::test(flavor = "multi_thread")]
async fn one_that_is_heard_of_while_the_list_is_read_is_listed() {
    let held = Arc::new(parking_lot::Mutex::new(None));
    let slot = Arc::clone(&held);
    let (there, at) = fake(Overrides::default().list_workspaces(move |seed, ()| {
        let held = slot.lock().take();
        held.unwrap_or_else(|| Ok(seed.workspaces.clone()).into())
    }));
    there.with_seed(|s| {
        *s = Seed::default();
        app(s, "app");
    });
    let host = Host::start(at).await;
    let client = Client::new();
    let (_router, services) = client.start(machine(|_| {}).1);
    add(&services, &host).await;
    lists_read(&services, &[&host.services]).await;
    let mut events = services.subscribe();
    let mut hear = async |id: &'static str| {
        there.dispatch(AppEvent::WorkspaceUpdated(Arc::new(WorkspaceUpdated {
            workspace_id: id.into(),
            ..Default::default()
        })));
        let its = |e: &AppEvent| matches!(e, AppEvent::WorkspaceUpdated(w) if w.workspace_id == id);
        next(&mut events, its).await;
    };
    let (answer, release) = recur_services::fake::hold();
    *held.lock() = Some(answer);
    hear(V).await;
    until("asked", || held.lock().is_none()).await;
    there.with_seed(|s| s.workspaces.push(workspace(W, "app")));
    hear(W).await;
    release.send(Ok(Vec::new()));
    until_async("listed", || async {
        let all = services.workspaces.list_workspaces().await.unwrap();
        all.iter().any(|w| w.id == W)
    })
    .await;
}

/// Its events come faster than a list may lag.
#[tokio::test(flavor = "multi_thread")]
async fn the_lists_of_a_busy_machine_are_read() {
    let seed = |s: &mut Seed| {
        app(s, "app");
        s.workspaces.push(workspace(W, "app"));
    };
    let t = Three::new(|_| {}, seed, |_| {}).await;
    t.a.with_seed(|s| s.workspaces[0].goal = "new".into());
    until_async("read", || async {
        t.a.dispatch(AppEvent::WorkspaceUpdated(Arc::new(WorkspaceUpdated {
            workspace_id: W.into(),
            ..Default::default()
        })));
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        t.services.workspaces.list_workspaces().await.unwrap()[0].goal == "new"
    })
    .await;
}

/// A machine that joins a project takes no pull request of it but its own workspaces'.
#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_goes_only_where_its_workspace_is() {
    let on = |branch: &str, p: Pr| Pr {
        branch: branch.into(),
        ..p
    };
    let t = Three::new(
        |s| {
            app(s, "app");
            for n in [7, 8, 9] {
                let p = pr(&format!("gh-app-{n}"), "app", n, "");
                s.prs.push(on(&format!("b{n}"), p));
            }
        },
        |s| {
            app(s, "app");
            let w = workspace(W, "app");
            s.workspaces.push(Workspace {
                branch: "b8".into(),
                ..w
            });
            s.prs.push(on("b8", pr("gh-app-8", "app", 8, W)));
        },
        |s| {
            app(s, "app");
            let v = workspace(V, "app");
            s.workspaces.push(Workspace {
                branch: "mine".into(),
                ..v
            });
            // Its own workspace is of another branch, and the other is another's.
            s.prs.push(on("mine", pr("gh-app-7", "app", 7, V)));
            s.prs.push(on("b9", pr("gh-app-9", "app", 9, W)));
        },
    )
    .await;
    until_async("held", || async {
        let all = t.services.prs.list_prs().await.unwrap();
        let of = |n| all.iter().find(|p| p.number == n).unwrap();
        of(8).workspace_id == W && of(7).workspace_id.is_empty() && of(9).workspace_id.is_empty()
    })
    .await;
    for (n, at) in [(7, "app"), (8, "app"), (9, "app")] {
        let id = format!("gh-{at}-{n}");
        t.services.prs.close_pr(&id).await.unwrap();
    }
    let closed = |f: &Fake| {
        f.with_seed(|s| {
            let closed = s.prs.iter().filter(|p| p.state == "Closed");
            closed.map(|p| p.number).collect::<Vec<_>>()
        })
    };
    assert_eq!(
        (closed(&t.here), closed(&t.a), closed(&t.b)),
        (vec![7, 9], vec![8], vec![])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_joins_and_parts_as_places_come_and_go() {
    let t = Three::new(
        |s| s.projects.push(project("notes", "")),
        |s| {
            app(s, "app");
            s.workspaces.push(workspace(W, "app"));
        },
        |s| {
            app(s, "site");
            s.workspaces.push(workspace(V, "site"));
        },
    )
    .await;
    let at_a = format!("{}~app", t.ka);
    assert_eq!(t.projects().await, ["notes", &at_a]);
    let both = |p: &str| vec![(W.to_owned(), p.to_owned()), (V.to_owned(), p.to_owned())];
    assert_eq!(t.workspaces().await, both(&at_a));

    // This machine's checkout takes the row over.
    t.here.with_seed(|s| app(s, "mine"));
    let mut events = t.services.subscribe();
    assert_eq!(t.projects().await, ["notes", "mine"]);
    next(
        &mut events,
        |e| matches!(e, AppEvent::MachinesChanged(m) if m.rows),
    )
    .await;
    assert_eq!(t.workspaces().await, both("mine"));
    t.settled().await;
    let got = t.services.workspaces.get_workspace(V).await.unwrap();
    assert_eq!(got.project_id, "mine");

    // Gone again, the machines' rows are theirs.
    t.here.with_seed(|s| s.projects.retain(|p| p.id != "mine"));
    assert_eq!(t.projects().await, ["notes", &at_a]);
    assert_eq!(t.workspaces().await, both(&at_a));
    t.services.machines.forget(&t.ka).await.unwrap();
    let at_b = format!("{}~site", t.kb);
    assert_eq!(t.projects().await, ["notes", &at_b]);
    assert_eq!(t.workspaces().await, [(V.to_owned(), at_b)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn order_and_groups_span_places() {
    let group = |id: &str| ProjectGroup {
        id: id.into(),
        name: id.into(),
        ..ProjectGroup::default()
    };
    let t = Three::new(
        |s| {
            s.projects.push(project("one", ""));
            s.projects.push(project("two", ""));
            s.project_groups.push(group("g"));
        },
        |s| {
            let infra = Project {
                group_id: "theirs".into(),
                ..project("infra", "")
            };
            s.projects.push(infra);
            s.project_groups.push(group("theirs"));
            s.project_groups.push(group("empty"));
        },
        |s| s.projects.push(project("lab", "")),
    )
    .await;
    let infra = format!("{}~infra", t.ka);
    let lab = format!("{}~lab", t.kb);
    let groups = || async {
        let all = t.services.projects.list_project_groups().await.unwrap();
        all.into_iter().map(|g| g.id).collect::<Vec<_>>()
    };
    let theirs = format!("{}~theirs", t.ka);
    assert_eq!(groups().await, ["g", &theirs], "only groups with rows");

    let order = [
        lab.clone(),
        "two".to_owned(),
        infra.clone(),
        "one".to_owned(),
    ];
    t.services.projects.reorder_projects(&order).await.unwrap();
    assert_eq!(t.projects().await, order);
    let here = t.local.projects.list_projects().await.unwrap();
    let here: Vec<_> = here.into_iter().map(|p| p.id).collect();
    assert_eq!(here, ["two", "one"], "its own order is its own");

    let set = t.services.projects.set_project_group(&infra, "g").await;
    assert_eq!(set.unwrap().group_id, "g");
    let of = |id: String| {
        let services = t.services.clone();
        async move {
            let all = services.projects.list_projects().await.unwrap();
            all.into_iter().find(|p| p.id == id).unwrap()
        }
    };
    assert_eq!(of(infra.clone()).await.group_id, "g");
    assert_eq!(groups().await, ["g"]);
    // Folding it does not move it there, nor change its group on its machine.
    let mut p = of(infra.clone()).await;
    p.open = true;
    let saved = t.services.projects.update_project_run_config(&p).await;
    assert_eq!(saved.unwrap().group_id, "g");
    let at_a = t.a.with_seed(|s| s.projects[0].clone());
    assert!(at_a.open && at_a.group_id == "theirs", "{at_a:?}");

    let set = t.services.projects.set_project_group("one", "g").await;
    assert_eq!(set.unwrap().group_id, "g");
    assert_eq!(machine_of(&of(lab).await.id), Some(&*t.kb));
}

/// A save is opaque but for the workspace it is of: digests and part names travel exactly, even
/// where they look like ids.
#[tokio::test(flavor = "multi_thread")]
async fn a_manifest_is_exact_but_for_its_workspace() {
    use recur_domain::{Place, SaveHave, SaveImport, SaveManifest, SavePart, WorkspaceRelease};
    const NASTY: [&str; 4] = [
        "m0123456789ab~app.old-one",
        W,
        "app",
        "/workspaces/app.old-one/a.png",
    ];
    let manifest = |workspace: &str| {
        let part = |name: &str| SavePart {
            name: name.into(),
            sha256: format!("m0123456789ab~{name}"),
            size: 1,
        };
        let mut m = SaveManifest {
            workspace_id: workspace.into(),
            digest: NASTY[0].into(),
            mark: NASTY[1].into(),
            title: NASTY[0].into(),
            parts: NASTY.iter().map(|n| part(n)).collect(),
            ..SaveManifest::default()
        };
        m.code.branch = NASTY[0].into();
        m.code.base_branch = "app".into();
        m.code.bundle = Some(part(NASTY[0]));
        m
    };
    let place = Place {
        machine: "m0123456789ab".into(),
        name: NASTY[0].into(),
    };
    let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let (imports, pieces) = (Arc::clone(&seen), Arc::clone(&seen));
    let released = place.clone();
    let overrides = Overrides::default()
        .take_save(move |_, (id, _)| Ok(manifest(&id)))
        .read_save_part(|_, (_, sha256, _)| Ok(sha256))
        .begin_import(move |_, (project, m)| {
            let sent = serde_json::to_value(&m).unwrap();
            imports.lock().push((project, sent));
            Ok(SaveImport {
                workspace_id: m.workspace_id,
                digest: m.digest,
                ..SaveImport::default()
            })
        })
        .put_save_part(move |_, (id, sha256, _, data)| {
            pieces.lock().push((id, serde_json::json!([sha256, data])));
            Ok(1)
        })
        .release(move |_, (id, to, generation, digest)| {
            assert_eq!(to, released);
            Ok(WorkspaceRelease {
                workspace_id: id,
                generation,
                to,
                digest,
                recovered: false,
            })
        });
    let (there, at_there) = fake(overrides);
    there.with_seed(|s| {
        *s = Seed::default();
        app(s, "theirs");
    });
    let host = Host::start(at_there).await;
    let (_here, local) = machine(|s| app(s, "app"));
    let client = Client::new();
    let (_router, services) = client.start(local);
    let key = add(&services, &host).await;
    until("joined", || {
        services.machines.project_places("app").len() == 2
    })
    .await;
    let s = services.machines.services(&key).unwrap().saves;

    for (own, shown) in [
        ("app.old-one", format!("{key}~app.old-one")),
        (W, W.to_owned()),
    ] {
        let got = s.take_save(&shown, &SaveHave::default()).await.unwrap();
        assert_eq!(got, manifest(&shown), "only the workspace is this client's");
        for p in &got.parts {
            let data = s.read_save_part(&shown, &p.sha256, 0).await.unwrap();
            assert_eq!(data, p.sha256);
        }
        let import = s.begin_import("app", &got).await.unwrap();
        assert_eq!(
            (import.workspace_id, &import.digest),
            (shown.clone(), &got.digest)
        );
        let sent = seen.lock().pop().unwrap();
        let want = serde_json::to_value(manifest(own)).unwrap();
        assert_eq!(sent, ("theirs".to_owned(), want), "exactly what was taken");
        s.put_save_part(&shown, NASTY[0], 0, NASTY[0])
            .await
            .unwrap();
        let sent = seen.lock().pop().unwrap();
        assert_eq!(
            sent,
            (own.to_owned(), serde_json::json!([NASTY[0], NASTY[0]]))
        );
        let release = s.release(&shown, &place, 1, NASTY[0]).await.unwrap();
        assert_eq!(
            (release.to, release.digest.as_str()),
            (place.clone(), NASTY[0])
        );
        assert_eq!(release.workspace_id, shown);
    }
}

/// A move as the Manager makes it: the copy that was let go leaves the list once the workspace
/// is listed where it went, and calls follow it.
#[tokio::test(flavor = "multi_thread")]
async fn a_moved_workspace_is_followed_and_its_copy_hidden() {
    use recur_domain::{Place, Released};
    let t = Three::new(
        |s| app(s, "app"),
        |s| {
            app(s, "app");
            s.workspaces.push(workspace(W, "app"));
        },
        |s| app(s, "app"),
    )
    .await;
    assert_eq!(t.services.machines.place(W).as_ref(), Some(&t.ka));
    let changed = || {
        AppEvent::WorkspaceUpdated(Arc::new(WorkspaceUpdated {
            workspace_id: W.into(),
            ..Default::default()
        }))
    };
    // Released, and nowhere else yet: the copy is what there is.
    t.a.with_seed(|s| {
        s.workspaces[0].released = Some(Released {
            to: Place {
                machine: t.kb.clone(),
                name: "B".into(),
            },
            ..Released::default()
        });
    });
    t.a.dispatch(changed());
    let copy = || async {
        let all = t.services.workspaces.list_workspaces().await.unwrap();
        all.len() == 1 && all[0].released.is_some()
    };
    until_async("the copy", copy).await;

    // Another machine has it now; its event is heard though the list here says otherwise.
    t.b.with_seed(|s| {
        s.workspaces.push(Workspace {
            generation: 1,
            ..workspace(W, "app")
        });
    });
    t.b.dispatch(changed());
    until("there", || {
        t.services.machines.place(W).as_ref() == Some(&t.kb)
    })
    .await;
    let all = t.services.workspaces.list_workspaces().await.unwrap();
    assert!(all.len() == 1 && all[0].released.is_none(), "{all:?}");

    // And then here.
    t.b.with_seed(|s| s.workspaces[0].released = Some(Released::default()));
    t.here.with_seed(|s| {
        s.workspaces.push(Workspace {
            generation: 2,
            ..workspace(W, "app")
        });
    });
    t.here.dispatch(changed());
    until("here", || t.services.machines.place(W).is_none()).await;
    assert_eq!(t.workspaces().await, [(W.to_owned(), "app".to_owned())]);
}

/// The phone's methods over a router, as a Manager serves them.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_of_a_manager_sees_one_list_too() {
    let main = |id: &str| Workspace {
        is_main: true,
        ..workspace(id, "app")
    };
    let t = Three::new(
        |s| {
            app(s, "app");
            s.workspaces.push(main("app.cozy-hash_aaaaaaaa"));
        },
        |s| {
            app(s, "app");
            s.workspaces.push(main("app.cozy-hash_bbbbbbbb"));
            s.workspaces.push(workspace(W, "app"));
        },
        |s| {
            app(s, "site");
            s.workspaces.push(workspace("app.old-one", "site"));
        },
    )
    .await;
    let host = Host::start(t.services.clone()).await;
    let mut phone = crate::phone::phone(&host).await;
    let home = phone.call(1, "phone.home", json!({})).await;
    let ids = |of: &str| {
        let rows = home["ok"][of].as_array().unwrap().iter();
        let mut ids: Vec<_> = rows.map(|r| r["id"].as_str().unwrap().to_owned()).collect();
        ids.sort();
        ids
    };
    assert_eq!(ids("projects"), ["app"]);
    let old = format!("{}~app.old-one", t.kb);
    let mut want = vec![
        "app.cozy-hash_aaaaaaaa".to_owned(),
        W.to_owned(),
        old.clone(),
    ];
    want.sort();
    assert_eq!(ids("workspaces"), want, "one working copy");
    for (n, id) in [W, &old].into_iter().enumerate() {
        let got = phone
            .call(
                2 + n as u64,
                "phone.workspace",
                json!({ "workspace_id": id }),
            )
            .await;
        assert_eq!(got["ok"]["id"], *id, "{got}");
        assert_eq!(got["ok"]["project"], "app");
    }
}
