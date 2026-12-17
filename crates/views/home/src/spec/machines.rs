//! New workspace and New project on another machine.

use std::sync::{Arc, Mutex};

use gpui::TestAppContext;
use recur_domain::Settings;
use recur_services::AppEvent;
use recur_services::Error;
use recur_services::api::{ModelChoice, ModelGroup, SandboxChoice, SandboxStart};
use recur_services::events::MachinesChanged;
use recur_services::fake::{Fake, Overrides, Seed};
use recur_services::machines::{Known, MachineState};

use super::harness::{S, boot_fake};
use crate::new_project::NewProjectModal;
use crate::new_task::NewTaskModal;

fn mini(s: &mut S, fake: &Arc<Fake>, state: MachineState) -> String {
    let seed = Seed {
        workspaces: Vec::new(),
        prs: Vec::new(),
        inbox: Vec::new(),
        // The same projects, joined where they say so.
        projects: fake.with_seed(|s| s.projects.clone()),
        ..Seed::e2e()
    };
    let key = fake.add_machine("mini", state, seed);
    let model = ModelChoice {
        model_ref: "claude-code/mini-model".into(),
        label: "mini model".into(),
        ..Default::default()
    };
    fake.machines().set_known(
        &key,
        Known {
            settings: Settings {
                model_agent: "claude-code/mini-model".into(),
                ..Settings::default()
            },
            models: vec![ModelGroup {
                provider: "claude-code".into(),
                label: "Claude Code".into(),
                models: vec![model],
            }],
            ..Known::default()
        },
    );
    fake.dispatch(AppEvent::MachinesChanged(MachinesChanged {
        machine: key.clone(),
        rows: true,
        ..Default::default()
    }));
    s.settle();
    key
}

fn open_new_task(s: &mut S, project: &str) -> gpui::Entity<NewTaskModal> {
    s.state
        .update(s.cx, |st, cx| st.open_new_task(project, None, cx));
    s.settle();
    s.cx.update(|_, cx| NewTaskModal::current(cx))
        .expect("modal")
}

#[gpui::test]
fn a_project_only_elsewhere_runs_there(cx: &mut TestAppContext) {
    let branches = Arc::new(Mutex::new(Vec::<String>::new()));
    let b = Arc::clone(&branches);
    let fake = Fake::fresh(Overrides::default().list_branches(move |_, id| {
        b.lock().unwrap().push(id);
        Ok(Vec::new())
    }));
    let mut s = boot_fake(cx, &fake);
    let key = mini(&mut s, &fake, MachineState::Connected);
    let m = open_new_task(&mut s, "storefront");
    let model = |s: &mut S| m.read_with(s.cx, |m, _| m.model().0.to_string());
    let local = model(&mut s);
    assert_ne!(local, "claude-code/mini-model");
    assert!(s.has("sel:Runs on=This machine"));
    assert!(!s.has("nt-setup-cancel"));
    m.update_in(s.cx, |m, window, cx| {
        m.pick_repo(&format!("{key}~storefront"), window, cx)
    });
    s.settle();
    assert!(s.has("sel:Repository=storefront"));
    assert!(s.has("sel:Runs on=mini"), "where it is");
    assert_eq!(model(&mut s), "claude-code/mini-model", "its default");
    assert!(
        branches
            .lock()
            .unwrap()
            .contains(&format!("{key}~storefront"))
    );

    m.update_in(s.cx, |m, window, cx| m.pick_repo("storefront", window, cx));
    s.settle();
    assert_eq!(model(&mut s), local, "and back");
}

#[gpui::test]
fn runs_on_follows_the_choice_and_is_remembered(cx: &mut TestAppContext) {
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let made = |at: &'static str| {
        let (a, b) = (Arc::clone(&log), Arc::clone(&log));
        Overrides::default()
            .list_branches(move |_, id| {
                a.lock().unwrap().push(format!("branches of {id} {at}"));
                Ok(vec![])
            })
            .create_workspace(move |_, (project, ..)| {
                b.lock()
                    .unwrap()
                    .push(format!("workspace of {project} {at}"));
                Err(Error::new("no"))
            })
    };
    let fake = Fake::fresh(made("here"));
    let there = Fake::fresh(made("there"));
    fake.with_seed(|s| {
        let p = s.projects.iter_mut().find(|p| p.id == "storefront");
        p.unwrap().join_key = "github.com/acme/storefront".into();
    });
    let mut s = boot_fake(cx, &fake);
    let key = mini(&mut s, &fake, MachineState::Connected);
    fake.machines().set_services(&key, there.services());
    s.state.read_with(s.cx, |st, _| {
        assert!(
            st.project(&format!("{key}~storefront")).is_none(),
            "one project on both"
        );
        let names: Vec<_> = st.project_places("storefront");
        assert_eq!(names.len(), 2, "{names:?}");
    });
    let m = open_new_task(&mut s, "storefront");
    let model = |s: &mut S| m.read_with(s.cx, |m, _| m.model().0.to_string());
    let local = model(&mut s);
    assert!(s.has("sel:Runs on=This machine"));
    let took = |log: &Mutex<Vec<String>>| std::mem::take(&mut *log.lock().unwrap());
    let first = took(&log);
    assert!(
        first.iter().all(|l| l.ends_with("here")) && !first.is_empty(),
        "{first:?}"
    );

    s.click("sel:Runs on=This machine");
    s.click("sel-opt:mini");
    assert!(s.has("sel:Runs on=mini"));
    assert_eq!(model(&mut s), "claude-code/mini-model", "its default");
    let there = took(&log);
    assert!(there.contains(&"branches of storefront there".to_owned()));
    assert!(there.contains(&"workspace of storefront there".to_owned()));
    assert!(there.iter().all(|l| l.ends_with("there")), "{there:?}");
    fake.with_seed(|s| assert_eq!(s.runs_on.get("storefront"), Some(&key)));

    // Another project does not follow, and this one is remembered.
    m.update_in(s.cx, |m, window, cx| m.pick_repo("payments", window, cx));
    s.settle();
    assert!(!s.has("sel:Runs on=mini"));
    assert_eq!(model(&mut s), local);
    m.update_in(s.cx, |m, window, cx| m.pick_repo("storefront", window, cx));
    s.settle();
    assert!(s.has("sel:Runs on=mini"));

    // Gone from there, it runs here.
    fake.set_machine_state(&key, MachineState::Offline("gone".into()));
    s.settle();
    assert!(s.has("nt-offline:mini is offline."));
    m.update_in(s.cx, |m, window, cx| m.run_on("", window, cx));
    s.settle();
    assert!(s.has("sel:Runs on=This machine"));
    assert!(!s.has("nt-offline:mini is offline."));
}

#[gpui::test]
fn nothing_starts_on_a_machine_out_of_reach(cx: &mut TestAppContext) {
    let created = Arc::new(Mutex::new(Vec::<String>::new()));
    let c = Arc::clone(&created);
    let fake = Fake::fresh(
        Overrides::default().create_workspace(move |_, (project, ..)| {
            c.lock().unwrap().push(project);
            Err(Error::new("no"))
        }),
    );
    let mut s = boot_fake(cx, &fake);
    let key = mini(&mut s, &fake, MachineState::Offline("gone".into()));
    open_new_task(&mut s, &format!("{key}~storefront"));
    assert!(s.has("nt-offline:mini is offline."));
    assert!(s.has("nt-go:off"));
    assert!(created.lock().unwrap().is_empty(), "nor ahead of time");
}

#[gpui::test]
fn a_project_is_added_from_a_folder_or_a_clone_there(cx: &mut TestAppContext) {
    let added = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let cloned = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let fail = Arc::new(Mutex::new(true));
    let (a, c, f) = (Arc::clone(&added), Arc::clone(&cloned), Arc::clone(&fail));
    let fake = Fake::fresh(
        Overrides::default()
            .add_project(move |_, p| {
                a.lock().unwrap().push((p.id.clone(), p.repo_path.clone()));
                Ok(p)
            })
            .clone_repository(move |_, (url, parent)| {
                if std::mem::take(&mut *f.lock().unwrap()) {
                    return Err(Error::new("fatal: repository not found"));
                }
                c.lock().unwrap().push((url, parent.clone()));
                Ok(format!("{parent}/app"))
            }),
    );
    let mut s = boot_fake(cx, &fake);
    let key = mini(&mut s, &fake, MachineState::Connected);
    let open = |s: &mut S| {
        s.state
            .update(s.cx, |st, cx| st.open_new_project(false, cx));
        s.settle();
        s.click("sel:Machine=This machine");
        s.click("sel-opt:mini");
        assert!(s.has("sel:Machine=mini"));
    };
    let path = |s: &mut S| {
        let m = s.cx.update(|_, cx| NewProjectModal::current(cx)).unwrap();
        m.read_with(s.cx, |m, cx| m.repo_path(cx))
    };
    open(&mut s);
    s.click("np-browse");
    assert_eq!(path(&mut s), "/home/dev", "its home folder");
    assert!(s.has("np-dir:storefront") && !s.has("np-dir:.config"));
    s.click("tog:Show hidden folders:false");
    assert!(s.has("np-dir:.config"));
    s.click("np-dir:storefront");
    assert_eq!(path(&mut s), "/home/dev/storefront");
    s.click("np-dir:..");
    assert_eq!(path(&mut s), "/home/dev");
    s.click("np-dir:storefront");
    s.click("np-go:on");
    assert_eq!(
        *added.lock().unwrap(),
        [(format!("{key}~"), "/home/dev/storefront".to_string())],
        "an id that names only the machine"
    );

    open(&mut s);
    s.click("np-source:Clone from a URL");
    assert!(s.has("np-go:off"));
    s.fill("inp:Repository URL", "https://github.com/me/app.git");
    s.fill("inp:Repository path", "/home/dev/code");
    s.click("np-go:on");
    assert!(s.has("np-error:fatal: repository not found"));
    s.click("np-go:on");
    assert_eq!(
        *cloned.lock().unwrap(),
        [(
            "https://github.com/me/app.git".to_string(),
            "/home/dev/code".to_string()
        )]
    );
    assert_eq!(added.lock().unwrap()[1].1, "/home/dev/code/app");
}

#[gpui::test]
fn a_project_is_set_up_first_where_it_is_not(cx: &mut TestAppContext) {
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let fail = Arc::new(Mutex::new(true));
    let fakes = Arc::new(std::sync::OnceLock::<Arc<Fake>>::new());
    let (a, b, f) = (Arc::clone(&log), Arc::clone(&log), Arc::clone(&fail));
    let cell = Arc::clone(&fakes);
    let fake = Fake::fresh(
        Overrides::default()
            .ensure_project(move |_, (machine, project)| {
                a.lock().unwrap().push(format!("set up {project}"));
                if std::mem::take(&mut *f.lock().unwrap()) {
                    return Err(Error::new(
                        "no machine that has this project can be reached",
                    ));
                }
                cell.get().unwrap().machines().set_up(&machine, &project);
                Ok(project)
            })
            .create_workspace(move |_, (project, ..)| {
                b.lock().unwrap().push(format!("workspace of {project}"));
                Err(Error::new("no"))
            }),
    );
    fakes.set(Arc::clone(&fake)).ok();
    let mut s = boot_fake(cx, &fake);
    mini(&mut s, &fake, MachineState::Connected);
    let m = open_new_task(&mut s, "storefront");
    log.lock().unwrap().clear();
    s.click("sel:Runs on=This machine");
    s.click("sel-opt:mini");
    let line = "nt-setup:storefront is not on mini yet. Recur sets it up there for you.";
    assert!(s.has(line));
    assert!(
        log.lock().unwrap().is_empty(),
        "nothing before it is asked for"
    );
    // An empty task is a workspace too.
    m.update_in(s.cx, |m, window, cx| m.submit(window, cx));
    s.settle();
    assert_eq!(
        *log.lock().unwrap(),
        ["set up storefront"],
        "and no workspace"
    );
    assert!(s.has(line) && s.has("nt-go:on"), "it can be tried again");
    m.update_in(s.cx, |m, window, cx| m.submit(window, cx));
    s.settle();
    let log = log.lock().unwrap();
    assert_eq!(log[1], "set up storefront");
    assert!(
        log.contains(&"workspace of storefront".to_owned()),
        "{log:?}"
    );
}

#[gpui::test]
fn a_sandbox_is_a_place_to_run_on(cx: &mut TestAppContext) {
    let log = Arc::new(Mutex::new(Vec::<SandboxStart>::new()));
    let a = Arc::clone(&log);
    let fake = Fake::fresh(Overrides::default().start_sandbox(move |_, start| {
        a.lock().unwrap().push(start);
        Ok("storefront.toasty-bagel_k7mq2xf9".into())
    }));
    let mut s = boot_fake(cx, &fake);
    let choice = |provider: &str, id: &str, why: &str| SandboxChoice {
        provider: provider.into(),
        profile: id.into(),
        name: format!("{id} box"),
        provider_name: match provider {
            "p1" => "Docker".into(),
            _ => "Vercel".into(),
        },
        cpus: 2,
        memory_mb: 4096,
        run_min: 60,
        why_not: why.into(),
        ..SandboxChoice::default()
    };
    let full = "4 sandboxes run, which is the limit.";
    fake.machines().sandboxes.lock().choices = vec![
        choice("p1", "small", ""),
        choice("p1", "big", ""),
        choice("p2", "small", full),
        choice("p2", "big", full),
    ];
    fake.dispatch(AppEvent::MachinesChanged(MachinesChanged {
        sandboxes: true,
        ..Default::default()
    }));
    s.settle();
    let m = open_new_task(&mut s, "storefront");
    assert!(!s.has("sel:Profile=small box"), "no profile on a machine");
    // A provider first, then its profile beside it.
    s.click("sel:Runs on=This machine");
    assert!(s.has("sel-opt:Docker") && s.has("sel-opt:Vercel"));
    assert!(!s.has("sel-opt:big box"), "one row a provider");
    s.click("sel-opt:Docker");
    assert!(s.has("sel:Runs on=Docker") && s.has("sel:Profile=small box"));
    let note = "Starts a sandbox on Docker: 2 CPU, 4 GB. Its agents do not ask before they run commands. With nobody there it stops after 1 h.";
    assert!(
        !s.has(&format!("nt-setup:{note}")),
        "a sandbox that can start needs no note"
    );
    assert!(s.has("nt-go:on"));
    s.click("sel:Profile=small box");
    s.click("sel-opt:big box");
    assert!(s.has("sel:Profile=big box"));
    // Profiles are the same everywhere: another provider keeps the one picked.
    s.click("sel:Runs on=Docker");
    s.click("sel-opt:Vercel");
    assert!(s.has("sel:Runs on=Vercel") && s.has("sel:Profile=big box"));
    assert!(s.has(&format!("nt-setup:{full}")));
    assert!(!s.has("nt-go:on"), "none can start now");
    m.update_in(s.cx, |m, window, cx| {
        m.run_on("sandbox:p1/small", window, cx)
    });
    s.settle();
    m.update_in(s.cx, |m, window, cx| m.submit(window, cx));
    s.settle();
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(
        (
            &*log[0].provider,
            &*log[0].profile,
            &*log[0].start.project_id
        ),
        ("p1", "small", "storefront")
    );
    assert!(log[0].start.id.is_empty(), "the Manager names it");
    let seed = s.state.read_with(s.cx, |st, _| {
        st.workspace_seeds
            .get("storefront.toasty-bagel_k7mq2xf9")
            .cloned()
    });
    let seed = seed.expect("the dock shows the pick while the box starts");
    assert_eq!(
        (&*seed.mode, &seed.model, &*seed.text),
        (&*log[0].start.mode, &log[0].start.model, ""),
        "an empty text keeps the dock from sending the opening twice"
    );
}
