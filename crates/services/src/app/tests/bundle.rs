//! The bundle service.

use recur_domain::{Project, ScheduledPrompt, Workspace};
use recur_engine::session_config::AgentConfig;

use super::{Fx, FxOpts, write};
use crate::api::PolicyInfo;

#[tokio::test(flavor = "multi_thread")]
async fn invalidate_catalog_rereads_script_bodies() {
    let fx = Fx::new().await;
    let dir = format!("{}/A", fx.svc.config().bundles.default_dir);
    write(
        format!("{dir}/bundle.toml"),
        r#"
[bundle]
name = "A"
id = "11111111-1111-4111-8111-111111111111"
[[command]]
id = "11111111-1111-4111-8111-111111111201"
name = "Run"
category = "Text"
interpreter = "typescript"
script = "src/x.ts"
"#,
    );
    let read = || {
        let cat = fx.svc.discover_catalog().unwrap();
        assert_eq!(cat.commands.len(), 1);
        cat.commands[0].body.clone()
    };
    write(format!("{dir}/src/x.ts"), "old");
    assert_eq!(read(), "old");
    write(format!("{dir}/src/x.ts"), "new");
    fx.s.bundle.invalidate_catalog().await.unwrap();
    assert_eq!(read(), "new");
    fx.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_policy_is_forgotten_everywhere_it_was_picked() {
    let fx = Fx::with(FxOpts {
        file_store: true,
        ..FxOpts::default()
    })
    .await;
    let b = &fx.s.bundle;
    let mine = PolicyInfo {
        name: "Night shift".into(),
        max_rounds: 3,
        on_max_rounds: "proceed".into(),
        plan_approval: "never".into(),
        extend_rounds: 1,
        fix_from: "low".into(),
        ..PolicyInfo::default()
    };
    let made = b.save_policy(&mine).await.unwrap();
    assert_eq!(made.id, "user.policies.night-shift");
    assert_eq!((made.max_rounds, made.fix_from.as_str()), (3, "low"));
    let edited = PolicyInfo {
        max_rounds: 5,
        ..made.clone()
    };
    assert_eq!(b.save_policy(&edited).await.unwrap().max_rounds, 5);
    assert_eq!(b.list_policies().await.unwrap().len(), 1);

    let store = fx.store();
    store
        .add_project(Project {
            id: "p".into(),
            name: "p".into(),
            ..Project::default()
        })
        .unwrap();
    store
        .add_workspace(Workspace {
            id: "W-1".into(),
            project_id: "p".into(),
            policy_id: made.id.clone(),
            ..Workspace::default()
        })
        .unwrap();
    store
        .save_scheduled_prompt(&ScheduledPrompt {
            id: "s".into(),
            project_id: "p".into(),
            name: "s".into(),
            prompt: "p".into(),
            base_branch: "main".into(),
            mode: "loop".into(),
            model: "claude-code/sonnet".into(),
            policy_id: made.id.clone(),
            cadence: "cron".into(),
            cron: "0 9 * * *".into(),
            time_zone: "UTC".into(),
            ..ScheduledPrompt::default()
        })
        .unwrap();
    store
        .add_workspace(Workspace {
            id: "W-2".into(),
            project_id: "p".into(),
            loop_id: "pr".into(),
            policy_id: "recur.policies.cautious".into(),
            ..Workspace::default()
        })
        .unwrap();
    for (ws, loop_id) in [("W-1", ""), ("W-2", "docs")] {
        let chat = fx
            .svc
            .engine
            .ensure_agent_session(ws, "pair", "PA", "Agent", "claude-code")
            .unwrap();
        let mut cfg = AgentConfig::parse(&chat.config_json);
        cfg.loop_id = loop_id.into();
        cfg.policy_id = made.id.clone();
        store
            .update_session_config_json(&chat.id, &serde_json::to_string(&cfg).unwrap())
            .unwrap();
    }
    assert_eq!(fx.svc.engine.chat_loop_policy("W-1", "PA").1, made.id);
    let mut set = store.settings();
    set.default_policy = made.id.clone();
    set.loop_policies = [
        ("docs".into(), made.id.clone()),
        ("pr".into(), "recur.policies.cautious".into()),
    ]
    .into();
    store.set_settings(set);

    let mut events = fx.s.subscribe();
    b.delete_policy(&made.id).await.unwrap();
    let told = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(ev) = events.recv().await {
            if matches!(&ev, crate::AppEvent::WorkspaceUpdated(u) if u.workspace_id == "W-1" && u.chats_changed)
            {
                return;
            }
        }
        panic!("events closed");
    });
    told.await.expect("the workspace reloads");
    assert!(b.list_policies().await.unwrap().is_empty());
    assert!(store.workspace("W-1").unwrap().policy_id.is_empty());
    assert!(store.scheduled_prompts().unwrap()[0].policy_id.is_empty());
    assert!(fx.svc.engine.chat_loop_policy("W-1", "PA").1.is_empty());
    assert_eq!(
        fx.svc.engine.chat_loop_policy("W-2", "PA"),
        ("docs".into(), "recur.policies.balanced".into()),
        "its own workflow's policy, not the workspace's"
    );
    let set = store.settings();
    assert!(set.default_policy.is_empty());
    assert_eq!(
        set.loop_policies.into_iter().collect::<Vec<_>>(),
        [("pr".to_string(), "recur.policies.cautious".to_string())]
    );
    fx.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn resetting_another_bundles_policy_keeps_its_picks() {
    let fx = Fx::new().await;
    write(
        format!("{}/Team/bundle.toml", fx.svc.config().bundles.user_dir),
        r#"
[bundle]
name = "Team"
id = "team"
version = "1.0.0"
[[policy]]
id = "team.policies.strict"
name = "Strict"
max_rounds = 3
"#,
    );
    let b = &fx.s.bundle;
    let strict = b.list_policies().await.unwrap().remove(0);
    let mut set = fx.store().settings();
    set.default_policy = strict.id.clone();
    fx.store().set_settings(set);
    let edited = PolicyInfo {
        max_rounds: 7,
        ..strict.clone()
    };
    assert_eq!(b.save_policy(&edited).await.unwrap().max_rounds, 7);
    b.delete_policy(&strict.id).await.unwrap();
    assert_eq!(b.list_policies().await.unwrap()[0], strict);
    assert_eq!(fx.store().settings().default_policy, strict.id);
    fx.close().await;
}
