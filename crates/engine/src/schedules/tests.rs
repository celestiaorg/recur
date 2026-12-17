//! Scheduled prompt tests: occurrences, missed/skipped/interrupted
//! runs, Run now, the plan and loop modes, Keep last N, and the
//! create_workspace tool that shares `launch_prompt_workspace`.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Local, TimeZone, Utc};
use recur_agent::catalog::{FlagDimension, FlagOption, ModelChoice, ModelGroup};
use recur_agent::error::ErrorKind;
use recur_agent::{Provider, ProviderError};
use recur_agent_tools::CreateWorkspaceRequest;
use recur_domain::{
    APP_AGENT_CODE, AgentRole, CHAT_MODE_ASK, CHAT_MODE_LOOP, CHAT_MODE_PLAN,
    CHILD_WORKSPACE_MODEL_AGENT, CHILD_WORKSPACE_MODEL_MODE, CHILD_WORKSPACE_MODEL_PARENT, Flags,
    PROVIDER_CLAUDE_CODE, Pr, PrSource, ScheduledPrompt, ScheduledPromptRun, Settings,
    UserQuestion, WorkspaceState,
};
use tokio_util::task::TaskTracker;

use crate::codes::{MAESTRO_AGENT_CODE, PAIR_AGENT_CODE};
use crate::lifecycle::PHASE_INTERRUPTED;
use crate::loops::test_support::{AsyncProvider, CaptureScript, ConvergeRunner, ctx_runner};
use crate::testing::{TempRepo, TestEngine, add_project, add_run_project, init_repo, wait_for};
use crate::turn::test_support::maestro_fixture;

async fn drain(t: &TaskTracker) {
    t.close();
    t.wait().await;
    t.reopen();
}

fn utc(y: i32, mo: u32, d: u32, h: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, mo, d, h, 0, 0).unwrap()
}

fn at_ms(ms: i64) -> DateTime<Local> {
    Utc.timestamp_millis_opt(ms).unwrap().with_timezone(&Local)
}

fn pin_clock(eng: &crate::Engine, t: DateTime<Utc>) {
    eng.set_clock(move || t.with_timezone(&Local));
}

fn scripted(session: &'static str, reply: &'static str) -> Arc<CaptureScript> {
    CaptureScript::new(move |_| maestro_fixture(session, reply))
}

struct Sx {
    te: TestEngine,
    _repo: TempRepo,
    proj: String,
}

impl Sx {
    fn new(provider: Option<Arc<dyn Provider>>) -> Self {
        let te = TestEngine::new(provider);
        let repo = init_repo();
        let proj = add_project(&te.store, &repo.path);
        Self {
            te,
            _repo: repo,
            proj,
        }
    }

    fn eng(&self) -> &Arc<crate::Engine> {
        &self.te.engine
    }

    /// Saves a test schedule with the clock pinned.
    async fn save(&self, project_id: &str) -> ScheduledPrompt {
        pin_clock(self.eng(), utc(2026, 9, 8, 8));
        self.eng()
            .save_scheduled_prompt(ScheduledPrompt {
                project_id: project_id.into(),
                name: "Check tests".into(),
                prompt: "Find missing tests".into(),
                base_branch: "main".into(),
                mode: "ask".into(),
                model: "claude-code/sonnet".into(),
                cadence: "daily".into(),
                time: "09:00".into(),
                time_zone: "UTC".into(),
                ..ScheduledPrompt::default()
            })
            .await
            .expect("save schedule")
    }

    /// Turns the test schedule into a watch schedule running `command`.
    async fn save_watch(&self, command: &str) -> ScheduledPrompt {
        let mut p = self.save(&self.proj).await;
        p.cadence = "watch".into();
        p.time.clear();
        p.watch_command = command.into();
        self.eng()
            .save_scheduled_prompt(p)
            .await
            .expect("save watch")
    }

    fn runs(&self) -> Vec<ScheduledPromptRun> {
        self.te.store.scheduled_prompt_runs().expect("runs")
    }

    async fn tick(&self, now: DateTime<Local>, startup: bool) {
        self.eng()
            .tick_scheduled_prompts(now, startup)
            .await
            .expect("tick");
    }

    async fn tick_locked(&self, now: DateTime<Local>) {
        let _g = self.eng().schedule.lock().await;
        self.tick(now, false).await;
    }

    async fn drain_schedules(&self) {
        drain(&self.eng().tasks.schedules).await;
    }
}

fn previous(p: &ScheduledPrompt) -> ScheduledPromptRun {
    ScheduledPromptRun {
        id: "previous".into(),
        schedule_id: p.id.clone(),
        due_at: p.next_run_at - 86_400_000,
        status: "running".into(),
        ..ScheduledPromptRun::default()
    }
}

fn hold_loop_slots(eng: &crate::Engine) -> usize {
    let mut slots = 0;
    while eng.governor().try_acquire_loop() {
        slots += 1;
    }
    slots
}

fn release_loop_slots(eng: &crate::Engine, slots: usize) {
    for _ in 0..slots {
        eng.governor().release_loop();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scheduled_prompt_runs_once_in_a_fresh_workspace() {
    let c = scripted("scheduled-session", "Tests checked.");
    let sx = Sx::new(Some(c.provider()));
    let p = sx.save(&sx.proj).await;
    for _ in 0..2 {
        sx.tick_locked(at_ms(p.next_run_at)).await;
    }
    sx.drain_schedules().await;
    let runs = sx.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, "finished", "{:?}", runs[0]);
    let ws = sx
        .te
        .store
        .workspace(&runs[0].workspace_id)
        .expect("workspace");
    assert!(
        !ws.worktree_path.is_empty() && !ws.scheduled_prompt_pending,
        "{ws:?}"
    );
    assert_eq!(ws.schedule_id, p.id);
    let spec = c.with_role(AgentRole::Coder).remove(0);
    assert_eq!(spec.worktree.to_string_lossy(), ws.worktree_path);
    for tool in spec.allowed_tools.unwrap_or_default() {
        assert!(
            tool != "Edit" && tool != "Write",
            "Ask scheduled run exposed {tool}"
        );
    }
    let id = sx.eng().run_scheduled_prompt_now(&p.id).await.unwrap();
    sx.drain_schedules().await;
    assert_ne!(id, ws.id, "Run now reused the workspace");
    assert!(recur_domain::is_permanent(&id), "{id}");
    sx.te.close().await;
}

#[tokio::test]
async fn a_scheduled_prompt_missed_paused_and_deleted() {
    let sx = Sx::new(None);
    let p = sx.save(&sx.proj).await;
    let due = p.next_run_at;
    sx.tick(at_ms(due), true).await;
    let runs = sx.runs();
    assert!(
        runs.len() == 1 && runs[0].status == "missed" && runs[0].workspace_id.is_empty(),
        "{runs:?}"
    );
    let day = 86_400_000;
    sx.tick(at_ms(due + day + 120_000), false).await;
    let runs = sx.runs();
    assert!(runs.len() == 2 && runs[1].status == "missed", "{runs:?}");
    sx.eng().pause_scheduled_prompt(&p.id, true).await.unwrap();
    sx.tick(at_ms(due + day), false).await;
    assert_eq!(sx.runs().len(), 2);
    sx.eng().delete_scheduled_prompt(&p.id).await.unwrap();
    sx.tick(at_ms(due + 2 * day), false).await;
    assert!(sx.runs().is_empty());
    sx.te.close().await;
}

#[tokio::test]
async fn a_scheduled_prompt_overlap_and_restart() {
    let sx = Sx::new(None);
    let p = sx.save(&sx.proj).await;
    let r = previous(&p);
    sx.te.store.claim_scheduled_prompt(&p, &r).unwrap();
    assert!(sx.eng().run_scheduled_prompt_now(&p.id).await.is_err());
    sx.tick(at_ms(p.next_run_at), false).await;
    let runs = sx.runs();
    assert!(runs.len() == 2 && runs[1].status == "skipped", "{runs:?}");
    sx.tick(at_ms(p.next_run_at), true).await;
    assert_eq!(sx.runs()[0].status, "interrupted");
    let claimed = sx.te.store.claim_scheduled_prompt(&p, &r);
    assert!(matches!(claimed, Ok(false)), "{claimed:?}");
    sx.te.close().await;
}

#[tokio::test]
async fn an_interrupted_run_blocks_overlap_until_idle() {
    let sx = Sx::new(None);
    let p = sx.save(&sx.proj).await;
    let ws = sx
        .eng()
        .create_workspace(&p.project_id, "Needs you", "main")
        .await
        .unwrap();
    let st = &sx.te.store;
    st.update_workspace(&ws.id, |w| {
        w.run_started = true;
        w.state = WorkspaceState::Escalated;
        w.phase = "asking a question".into();
    });
    let r = previous(&p);
    st.claim_scheduled_prompt(&p, &r).unwrap();
    st.link_scheduled_prompt_run(&r.id, &ws.id).unwrap();
    sx.tick(sx.eng().now(), true).await;
    let got = sx.runs();
    assert!(got.len() == 1 && got[0].status == "interrupted", "{got:?}");
    assert!(sx.eng().run_scheduled_prompt_now(&p.id).await.is_err());
    st.update_workspace(&ws.id, |w| {
        w.state = WorkspaceState::Coding;
        w.phase = "coding".into();
    });
    assert!(sx.eng().run_scheduled_prompt_now(&p.id).await.is_err());
    sx.tick(at_ms(p.next_run_at), false).await;
    let runs = sx.runs();
    assert!(runs.len() == 2 && runs[1].status == "skipped", "{runs:?}");
    st.update_workspace(&ws.id, |w| {
        w.state = WorkspaceState::Paused;
        w.phase = "idle".into();
    });
    sx.eng()
        .run_scheduled_prompt_now(&p.id)
        .await
        .expect("an idle interrupted workspace must not block Run now");
    sx.te.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_setup_failure_fails_the_run() {
    let sx = Sx::new(None);
    let repo = init_repo();
    let proj = add_run_project(
        &sx.te.store,
        recur_domain::Project {
            id: "schedule-fail".into(),
            name: "Fail".into(),
            repo_path: repo.path.clone(),
            base_branch: "main".into(),
            setup_cmd: "exit 1".into(),
            ..recur_domain::Project::default()
        },
    );
    let p = sx.save(&proj.id).await;
    let id = sx.eng().run_scheduled_prompt_now(&p.id).await.unwrap();
    sx.drain_schedules().await;
    let runs = sx.runs();
    assert!(
        runs.len() == 1
            && runs[0].status == "failed"
            && !runs[0].detail.is_empty()
            && runs[0].workspace_id == id,
        "{runs:?}"
    );
    sx.te.close().await;
}

#[tokio::test]
async fn recovery_does_not_resume_a_scheduled_chat() {
    let sx = Sx::new(None);
    let eng = sx.eng();
    let ws = eng
        .create_workspace(&sx.proj, "Interrupted scheduled run", "main")
        .await
        .unwrap();
    eng.ensure_pair_agent(&ws.id, PAIR_AGENT_CODE, "sonnet");
    sx.te
        .store
        .update_agent(&ws.id, PAIR_AGENT_CODE, |a| a.status = "working".into());
    let sess = eng
        .ensure_agent_session(
            &ws.id,
            AgentRole::Coder.as_str(),
            PAIR_AGENT_CODE,
            "Agent",
            PROVIDER_CLAUDE_CODE,
        )
        .unwrap();
    sx.te
        .store
        .set_session_status(&sess.id, "streaming")
        .unwrap();
    sx.te
        .store
        .update_workspace(&ws.id, |w| w.scheduled_prompt_pending = true);
    eng.recover();
    assert!(eng.interrupted_chats.lock().is_empty());
    assert!(
        !sx.te
            .store
            .workspace(&ws.id)
            .unwrap()
            .scheduled_prompt_pending
    );
    sx.te.close().await;
}

#[tokio::test]
async fn scheduled_prompt_validation() {
    let sx = Sx::new(None);
    let p = sx.save(&sx.proj).await;
    let mutations: [fn(&mut ScheduledPrompt); 6] = [
        |p| p.prompt = " ".into(),
        |p| p.project_id = "missing".into(),
        |p| p.base_branch = "missing".into(),
        |p| p.mode = "invalid".into(),
        |p| p.model = "invalid/model".into(),
        |p| p.time_zone = "Local".into(),
    ];
    for mutate in mutations {
        let mut bad = p.clone();
        mutate(&mut bad);
        assert!(
            sx.eng().save_scheduled_prompt(bad.clone()).await.is_err(),
            "accepted {bad:?}"
        );
    }
    sx.te.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_provider_failure_fails_the_run() {
    let provider = AsyncProvider::wrap(|_req, _cx| async {
        Err(ProviderError::new(ErrorKind::Failed, "provider exploded"))
    });
    let sx = Sx::new(Some(provider));
    let p = sx.save(&sx.proj).await;
    sx.eng().run_scheduled_prompt_now(&p.id).await.unwrap();
    sx.drain_schedules().await;
    let runs = sx.runs();
    assert!(
        runs.len() == 1 && runs[0].status == "failed" && !runs[0].detail.is_empty(),
        "{runs:?}"
    );
    sx.te.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_now_at_the_due_time_consumes_the_occurrence() {
    let sx = Sx::new(Some(scripted("scheduled", "Done").provider()));
    let p = sx.save(&sx.proj).await;
    let due = Utc.timestamp_millis_opt(p.next_run_at).unwrap();
    pin_clock(sx.eng(), due);
    sx.eng().run_scheduled_prompt_now(&p.id).await.unwrap();
    sx.drain_schedules().await;
    sx.tick(at_ms(p.next_run_at), false).await;
    let saved = sx.eng().scheduled_prompt(&p.id).unwrap();
    assert!(
        saved.next_run_at > p.next_run_at && sx.runs().len() == 1,
        "{saved:?}"
    );
    sx.te.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_joins_the_scheduled_worker() {
    for mode in [CHAT_MODE_ASK, CHAT_MODE_LOOP] {
        let sx = Sx::new(Some(ctx_runner()));
        let mut p = sx.save(&sx.proj).await;
        p.mode = mode.into();
        sx.eng().save_scheduled_prompt(p.clone()).await.unwrap();
        sx.eng().start_scheduled_prompts().await.unwrap();
        let id = sx.eng().run_scheduled_prompt_now(&p.id).await.unwrap();
        let eng = Arc::clone(sx.eng());
        let active = move || {
            eng.live_chat_turn(&id, PAIR_AGENT_CODE).is_some()
                || eng.running_loop_by_id(&id).is_some()
        };
        wait_for(
            Duration::from_secs(5),
            "scheduled execution starts",
            &active,
        )
        .await;
        sx.eng().shutdown().await;
        assert!(
            sx.eng().schedule.lock().await.ticker.is_none(),
            "{mode}: Shutdown left the scheduler running"
        );
        assert!(!active(), "{mode}: Shutdown left the execution running");
        assert!(sx.eng().run_scheduled_prompt_now(&p.id).await.is_err());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pending_mode_remount_blocks_overlap() {
    let sx = Sx::new(Some(scripted("scheduled", "Done").provider()));
    let p = sx.save(&sx.proj).await;
    let id = sx.eng().run_scheduled_prompt_now(&p.id).await.unwrap();
    sx.drain_schedules().await;
    let generation = sx.eng().alloc_continue_gen(&id, PAIR_AGENT_CODE);
    let mut r = sx.runs().remove(0);
    r.status = "waiting".into();
    sx.te.store.update_scheduled_prompt_run(&r).unwrap();
    sx.te
        .store
        .update_workspace(&id, |w| w.scheduled_prompt_pending = true);
    assert!(sx.eng().run_scheduled_prompt_now(&p.id).await.is_err());
    sx.tick(sx.eng().now(), false).await;
    assert_eq!(sx.runs()[0].status, "waiting");
    sx.eng().drop_continue_gen(generation);
    sx.tick(sx.eng().now(), false).await;
    let ws = sx.te.store.workspace(&id).unwrap();
    assert_eq!(sx.runs()[0].status, "finished");
    assert!(!ws.scheduled_prompt_pending);
    sx.te.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scheduled_plan_and_loop_modes() {
    let c = scripted("scheduled", "Plan ready");
    let sx = Sx::new(Some(c.provider()));
    let eng = sx.eng();
    let mut p = sx.save(&sx.proj).await;
    p.mode = CHAT_MODE_PLAN.into();
    p.cadence = "cron".into();
    p.cron = "*/15 9-17 * * MON-FRI".into();
    p.flags = Flags::from([("effort".to_owned(), "low".to_owned())]);
    p.simplify = Some(false);
    let mut p = eng.save_scheduled_prompt(p).await.unwrap();
    eng.run_scheduled_prompt_now(&p.id).await.unwrap();
    sx.drain_schedules().await;
    let runs = sx.runs();
    assert!(runs.len() == 1 && runs[0].status == "finished", "{runs:?}");
    let spec = c.with_role(AgentRole::Coder).remove(0);
    assert_eq!(spec.flags.get("effort").map(String::as_str), Some("low"));
    assert!(!spec.append_system_prompt.contains("SIMPLIFY MODE"));
    assert_eq!(
        eng.chat_simplify(&runs[0].workspace_id, PAIR_AGENT_CODE),
        Some(false)
    );

    let slots = hold_loop_slots(eng);
    p.id.clear();
    p.mode = CHAT_MODE_LOOP.into();
    p.name = "Short name".into();
    p.prompt = "Do the full task\nwith extra instructions".into();
    let p = eng.save_scheduled_prompt(p).await.unwrap();
    assert!(!p.loop_id.is_empty() && !p.policy_id.is_empty());
    let id = eng.run_scheduled_prompt_now(&p.id).await.unwrap();
    sx.drain_schedules().await;
    let st = &sx.te.store;
    let ws = st.workspace(&id).unwrap();
    assert!(ws.has_run() && ws.state == WorkspaceState::Queued, "{ws:?}");
    assert_eq!(
        (ws.goal.as_str(), ws.short.as_str()),
        (p.name.as_str(), p.name.as_str())
    );
    assert_eq!(eng.chat_loop_goal(&id, PAIR_AGENT_CODE).0, p.prompt);
    let (model, flags, mode) = eng.workspace_chat_selection(&id, PAIR_AGENT_CODE);
    assert_eq!(
        (model.as_str(), mode.as_str()),
        (p.model.as_str(), CHAT_MODE_LOOP)
    );
    assert_eq!(flags.get("effort").map(String::as_str), Some("low"));
    assert_eq!(eng.chat_simplify(&id, MAESTRO_AGENT_CODE), Some(false));
    for state in [
        WorkspaceState::Queued,
        WorkspaceState::Paused,
        WorkspaceState::Escalated,
    ] {
        st.update_workspace(&id, |w| {
            w.state = state.clone();
            w.phase = "needs input".into();
        });
        assert!(
            eng.run_scheduled_prompt_now(&p.id).await.is_err(),
            "allowed overlap in {state:?}"
        );
    }
    st.update_workspace(&id, |w| {
        w.state = WorkspaceState::Paused;
        w.phase = "artifact".into();
    });
    assert!(
        !eng.scheduled_chat_active(&id),
        "an artifact pause kept the schedule busy"
    );
    st.update_workspace(&id, |w| {
        w.state = WorkspaceState::Paused;
        w.phase = "idle".into();
    });
    sx.tick(eng.now(), false).await;
    for run in sx.runs() {
        assert!(
            run.schedule_id != p.id || run.status == "finished",
            "{run:?}"
        );
    }
    release_loop_slots(eng, slots);
    sx.te.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_on_startup_cron_runs_only_at_start() {
    let sx = Sx::new(Some(scripted("scheduled", "Done").provider()));
    let mut p = sx.save(&sx.proj).await;
    p.cadence = "cron".into();
    p.cron = "@reboot".into();
    sx.eng().save_scheduled_prompt(p).await.unwrap();
    sx.tick(sx.eng().now(), false).await;
    assert!(
        sx.runs().is_empty(),
        "a startup schedule ran on an ordinary tick"
    );
    sx.eng().start_scheduled_prompts().await.unwrap();
    sx.drain_schedules().await;
    sx.eng().start_scheduled_prompts().await.unwrap();
    let runs = sx.runs();
    assert!(runs.len() == 1 && runs[0].status == "finished", "{runs:?}");
    sx.te.close().await;
}

#[tokio::test]
async fn a_scheduled_loop_is_not_replayed_on_recovery() {
    let sx = Sx::new(None);
    for state in [WorkspaceState::Queued, WorkspaceState::Coding] {
        let ws = sx
            .eng()
            .create_workspace(&sx.proj, "Interrupted loop", "main")
            .await
            .unwrap();
        sx.te.store.update_workspace(&ws.id, |w| {
            w.run_started = true;
            w.state = state.clone();
            w.scheduled_prompt_pending = true;
        });
        sx.eng().recover();
        let got = sx.te.store.workspace(&ws.id).unwrap();
        assert!(
            got.state == WorkspaceState::Paused
                && got.phase != PHASE_INTERRUPTED
                && !got.scheduled_prompt_pending,
            "eligible for automatic replay: {got:?}"
        );
    }
    sx.te.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scheduled_loop_completes_its_graph() {
    let runner = ConvergeRunner::new(&[0]);
    let sx = Sx::new(Some(runner.provider()));
    sx.te.install_fixture_pack();
    let mut p = sx.save(&sx.proj).await;
    p.mode = CHAT_MODE_LOOP.into();
    p.loop_id = "test.loops.converge".into();
    p.policy_id = "test.policies.fail".into();
    p.name = "Short name".into();
    p.prompt = "Do the full task\nwith extra instructions".into();
    let p = sx.eng().save_scheduled_prompt(p).await.unwrap();
    let id = sx.eng().run_scheduled_prompt_now(&p.id).await.unwrap();
    sx.drain_schedules().await;
    let (st, eng, wid) = (Arc::clone(&sx.te.store), Arc::clone(sx.eng()), id.clone());
    wait_for(
        Duration::from_secs(15),
        "scheduled loop completes graph",
        || {
            st.workspace(&wid).is_some_and(|w| w.phase == "idle")
                && eng.running_loop_by_id(&wid).is_none()
        },
    )
    .await;
    sx.tick(sx.eng().now(), false).await;
    let runs = sx.runs();
    assert!(runs.len() == 1 && runs[0].status == "finished", "{runs:?}");
    let ws = sx.te.store.workspace(&id).unwrap();
    assert!(
        !ws.scheduled_prompt_pending && ws.loop_id == p.loop_id,
        "{ws:?}"
    );
    assert_eq!(ws.goal, p.name);
    assert!(
        runner
            .state
            .lock()
            .specs
            .iter()
            .any(|s| s.prompt.contains("with extra instructions")),
        "planner/coder did not receive the full multiline prompt"
    );
    sx.te.close().await;
}

fn spawned(sx: &Sx, title: &str) -> recur_domain::Workspace {
    sx.te
        .store
        .workspaces()
        .into_iter()
        .rfind(|w| w.goal == title)
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_workspace_from_chat() {
    let c = scripted("spawned", "Triaged.");
    let sx = Sx::new(Some(c.provider()));
    let eng = sx.eng();
    let caller = eng.create_workspace(&sx.proj, "triage", "").await.unwrap();
    eng.ensure_pair_agent(&caller.id, PAIR_AGENT_CODE, "");
    eng.remember_workspace_chat_selection(
        &caller.id,
        PAIR_AGENT_CODE,
        "sonnet",
        None,
        "agent",
        Some(false),
    )
    .await;
    let req = CreateWorkspaceRequest {
        title: "ACME-12: Fix login redirect".into(),
        prompt: "Fix the redirect described in ACME-12.".into(),
        ..CreateWorkspaceRequest::default()
    };
    let reply = eng
        .create_workspace_from_chat(&caller.id, PAIR_AGENT_CODE, req.clone())
        .await;
    assert!(reply.starts_with("Created "), "{reply}");
    sx.drain_schedules().await;
    let ws = spawned(&sx, &req.title);
    assert!(
        !ws.id.is_empty()
            && ws.id != caller.id
            && ws.project_id == sx.proj
            && !ws.worktree_path.is_empty()
            && !ws.scheduled_prompt_pending,
        "{ws:?}"
    );
    assert!(ws.schedule_id.is_empty());
    let spec = c
        .with_role(AgentRole::Coder)
        .into_iter()
        .find(|s| s.worktree.to_string_lossy() == ws.worktree_path)
        .expect("spawned turn");
    assert_eq!(spec.prompt, req.prompt);
    assert_eq!(eng.chat_simplify(&ws.id, PAIR_AGENT_CODE), Some(false));
    let again = eng
        .create_workspace_from_chat(&caller.id, PAIR_AGENT_CODE, req.clone())
        .await;
    assert!(again.contains("already exists"), "{again}");
    assert_eq!(sx.te.store.workspaces().len(), 2);
    for bad in [
        CreateWorkspaceRequest {
            project_id: "missing".into(),
            ..CreateWorkspaceRequest::default()
        },
        CreateWorkspaceRequest {
            base_branch: "missing".into(),
            ..CreateWorkspaceRequest::default()
        },
        CreateWorkspaceRequest {
            mode: "loop".into(),
            loop_id: "no.such.loop".into(),
            ..CreateWorkspaceRequest::default()
        },
    ] {
        let bad = CreateWorkspaceRequest {
            title: "x".into(),
            prompt: "y".into(),
            ..bad
        };
        let r = eng
            .create_workspace_from_chat(&caller.id, PAIR_AGENT_CODE, bad.clone())
            .await;
        assert!(r.starts_with("create_workspace:"), "{bad:?} = {r}");
    }
    sx.te.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ask_recur_create_workspace_sends_attached_images() {
    let c = scripted("spawned", "Done.");
    let sx = Sx::new(Some(c.provider()));
    let eng = sx.eng();
    let shot = recur_domain::ChatAttachment {
        id: "shot".into(),
        name: "shot.png".into(),
        mime: "image/png".into(),
        data: "aGVsbG8=".into(),
    };
    crate::attachments::prepare_chat_attachments(
        &eng.data_dir,
        crate::app_chat::APP_CHAT_ATTACHMENTS_ID,
        "",
        &[shot],
    )
    .unwrap();
    let req = CreateWorkspaceRequest {
        title: "Brief replies".into(),
        prompt: "Make replies briefer, see the screenshot.".into(),
        project_id: sx.proj.clone(),
        attachments: vec!["nope".into()],
        ..CreateWorkspaceRequest::default()
    };
    let r = eng
        .create_workspace_from_chat("", APP_AGENT_CODE, req.clone())
        .await;
    assert_eq!(r, "create_workspace: no attached image nope in this chat");
    let req = CreateWorkspaceRequest {
        attachments: vec!["shot".into()],
        ..req
    };
    let r = eng
        .create_workspace_from_chat("", APP_AGENT_CODE, req.clone())
        .await;
    assert!(r.starts_with("Created workspace "), "{r}");
    sx.drain_schedules().await;
    let ws = spawned(&sx, &req.title);
    let spec = c
        .with_role(AgentRole::Coder)
        .into_iter()
        .find(|s| s.worktree.to_string_lossy() == ws.worktree_path)
        .expect("spawned turn");
    assert_eq!(spec.prompt, format!("{}\n⟦attachment:shot⟧", req.prompt));
    assert_eq!(spec.images.len(), 1);
    sx.te.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn working_copy_creates_child_workspaces() {
    let c = scripted("spawned", "Done.");
    let sx = Sx::new(Some(c.provider()));
    let eng = sx.eng();
    let main = eng.open_main_workspace(&sx.proj).await.unwrap();
    eng.ensure_pair_agent(&main.id, PAIR_AGENT_CODE, "");
    let req = CreateWorkspaceRequest {
        title: "Child of the working copy".into(),
        prompt: "Do the thing.".into(),
        ..CreateWorkspaceRequest::default()
    };
    let reply = eng
        .create_workspace_from_chat(&main.id, PAIR_AGENT_CODE, req.clone())
        .await;
    assert!(reply.starts_with("Created subagent "), "{reply}");
    sx.drain_schedules().await;
    let ws = spawned(&sx, &req.title);
    assert_eq!(ws.parent_id, main.id, "{ws:?}");
    assert_eq!(ws.base_branch, main.branch, "{ws:?}");
    assert!(!ws.worktree_path.is_empty(), "{ws:?}");
    sx.te.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ask_recur_creates_and_directs_workspaces() {
    let c = CaptureScript::new(|_| crate::turn::test_support::maestro_tool_fixture("spawned"));
    let sx = Sx::new(Some(c.provider()));
    let eng = sx.eng();
    eng.set_fan_out_poll(Duration::from_millis(50));
    let req = CreateWorkspaceRequest {
        title: "Fix login redirect".into(),
        prompt: "Fix the redirect.".into(),
        ..CreateWorkspaceRequest::default()
    };
    let r = eng
        .create_workspace_from_chat("", APP_AGENT_CODE, req.clone())
        .await;
    assert!(r.contains("projects: proj (proj)"), "{r}");
    let req = CreateWorkspaceRequest {
        project_id: "PROJ".into(),
        standalone: Some(false),
        ..req
    };
    let r = eng
        .create_workspace_from_chat("", APP_AGENT_CODE, req.clone())
        .await;
    assert!(r.starts_with("Created workspace "), "{r}");
    sx.drain_schedules().await;
    let ws = spawned(&sx, &req.title);
    assert!(
        ws.parent_id.is_empty() && ws.project_id == sx.proj,
        "{ws:?}"
    );
    let reports = |c: &CaptureScript| {
        c.with_role(AgentRole::Maestro)
            .iter()
            .filter(|s| {
                s.route.code == APP_AGENT_CODE
                    && s.prompt.starts_with(&format!("Workspace {}", ws.id))
            })
            .count()
    };
    let (st, wid) = (Arc::clone(&sx.te.store), ws.id.clone());
    let settled = || {
        st.workspace(&wid)
            .and_then(|w| w.fan_out)
            .is_some_and(|f| f.outcome == "settled")
    };
    wait_for(Duration::from_secs(10), "first report", &settled).await;
    assert_eq!(reports(&c), 1);
    let report = c
        .with_role(AgentRole::Maestro)
        .into_iter()
        .find(|s| s.prompt.starts_with(&format!("Workspace {}", ws.id)))
        .unwrap();
    let tools = report.allowed_tools.unwrap_or_default();
    assert!(
        tools
            .iter()
            .any(|t| t == recur_agent_tools::names::mcp::MESSAGE_WORKSPACE)
            && !tools.iter().any(|t| {
                t == recur_agent_tools::names::mcp::ANSWER_QUESTION
                    || t == recur_agent_tools::names::mcp::CREATE_PROJECT
            }),
        "{tools:?}"
    );
    let shot = recur_domain::ChatAttachment {
        id: "shot".into(),
        name: "shot.png".into(),
        mime: "image/png".into(),
        data: "aGVsbG8=".into(),
    };
    eng.send_app_message_viewing(
        APP_AGENT_CODE,
        "How is this going?",
        &ws.id,
        "",
        None,
        &[shot],
    )
    .await;
    assert!(
        c.with_role(AgentRole::Maestro).iter().any(|s| {
            s.prompt.contains(&format!("workspace {} (", ws.id))
                && s.prompt.contains("open in the Inbox")
                && s.prompt.ends_with("How is this going?\n⟦attachment:shot⟧")
                && s.images.len() == 1
        }),
        "the turn is told which workspace is open and gets the image"
    );
    let r = eng.read_workspace_from_app(&ws.id, false).await;
    for want in [
        format!("Workspace {}", ws.id),
        "has finished".into(),
        "Committed changes vs main".into(),
        "Recent tool steps".into(),
        "- Read auth.go".into(),
    ] {
        assert!(r.contains(&want), "{want:?} in {r}");
    }
    let pr = sx
        .te
        .store
        .add_pr(Pr {
            workspace_id: ws.id.clone(),
            project_id: sx.proj.clone(),
            number: 12,
            title: "Fix login redirect".into(),
            state: "In review".into(),
            checks_ok: true,
            has_checks: true,
            ..Pr::default()
        })
        .unwrap();
    eng.note_pr_checks(&pr.id, true);
    sx.te.store.update_pr(&pr.id, |p| {
        p.checks_ok = false;
        p.checks = Some(vec![recur_domain::Check {
            name: "lint".into(),
            detail: "clippy: unused import".into(),
            status: "fail".into(),
            ..Default::default()
        }]);
    });
    eng.note_pr_checks(&pr.id, true);
    let c3 = Arc::clone(&c);
    wait_for(Duration::from_secs(10), "CI notice", || {
        c3.with_role(AgentRole::Maestro).iter().any(|s| {
            s.prompt.starts_with("CI is failing") && s.prompt.contains("- lint failed: clippy")
        })
    })
    .await;
    let r = eng.read_workspace_from_app(&ws.id, false).await;
    assert!(
        r.contains("PR #12") && r.contains("checks failing: lint"),
        "{r}"
    );
    let o = eng.workspace_overview(&ws.id).unwrap();
    assert_eq!(o.context.brief.workspace_id, ws.id);
    assert!(o.recent_steps.iter().any(|s| s == "Read auth.go"), "{o:?}");
    assert_eq!(o.last_reply, "Auth looks fine.");
    assert_eq!(o.failing_checks.len(), 1);
    assert_eq!(o.context.pr.unwrap().checks, "failing: lint");
    assert!(eng.workspace_overview("nope").is_err());
    let changes = eng.workspace_changes(&ws.id).await;
    assert_eq!(changes.base_branch, "main");
    assert!(changes.files.is_empty(), "{changes:?}");
    let r = eng
        .attach_ref_mentions(
            &format!(
                "@workspace:{} and @project:proj and @workspace:gone status?",
                ws.id
            ),
            "wire",
        )
        .await;
    for want in [
        format!("### @workspace:{}", ws.id),
        format!("Workspace {} (", ws.id),
        "Project proj (id proj)".into(),
        format!("- {} ", ws.id),
        "### @workspace:gone\n(not found)".into(),
    ] {
        assert!(r.contains(&want), "{want:?} in {r}");
    }
    assert!(r.ends_with("</system_instruction>\n\nwire"), "{r}");
    assert_eq!(eng.attach_ref_mentions("`@project:proj`", "w").await, "w");
    let r = eng.read_workspace_from_app("nope", false).await;
    assert!(r.starts_with("read_workspace: no workspace"), "{r}");
    let r = eng
        .message_workspace_from_app(
            APP_AGENT_CODE,
            &ws.id,
            "Also add a test.",
            "",
            &["nope".into()],
        )
        .await;
    assert_eq!(r, "message_workspace: no attached image nope in this chat");
    let r = eng
        .message_workspace_from_app(
            APP_AGENT_CODE,
            &ws.id,
            "Also add a test.",
            "",
            &["shot".into()],
        )
        .await;
    assert!(r.contains("started a new Agent chat turn"), "{r}");
    wait_for(Duration::from_secs(10), "second report", || {
        reports(&c) == 2
    })
    .await;
    wait_for(Duration::from_secs(10), "second report settles", &settled).await;
    assert!(
        c.with_role(AgentRole::Coder)
            .iter()
            .any(|s| s.prompt == "Also add a test.\n⟦attachment:shot⟧" && s.images.len() == 1),
        "the image goes along to the workspace agent"
    );
    eng.send_workspace_message(
        &ws.id,
        PAIR_AGENT_CODE,
        "Human follow-up",
        "sonnet",
        None,
        &[],
        "agent",
        "",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(reports(&c), 2, "a human turn does not report to Ask Recur");
    let r = eng.message_workspace_from_inbox(&ws.id, "Fix checks").await;
    assert_eq!(r.as_deref(), Ok("Started a turn on the workspace"));
    wait_for(Duration::from_secs(10), "inbox turn", || {
        c.with_role(AgentRole::Coder)
            .iter()
            .any(|s| s.prompt == "Fix checks")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        reports(&c),
        2,
        "an Inbox message does not report to Ask Recur"
    );
    let pending_after = |notices: usize| {
        st.update_workspace(&wid, |w| {
            let f = w.fan_out.as_mut().unwrap();
            f.outcome = crate::chat::children::CHILD_OUTCOME_REPORT_PENDING.into();
            f.note = notices.to_string();
        })
    };
    pending_after(1);
    eng.rearm_app_reports();
    assert!(settled(), "a report delivered before the restart settles");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(reports(&c), 2, "rearm resent a delivered report");
    pending_after(2);
    eng.rearm_app_reports();
    wait_for(Duration::from_secs(10), "rearmed report", || {
        reports(&c) == 3
    })
    .await;
    wait_for(Duration::from_secs(10), "rearmed report settles", &settled).await;
    let r = eng
        .message_workspace_from_app(APP_AGENT_CODE, "nope", "hi", "", &[])
        .await;
    assert!(r.starts_with("message_workspace: no open workspace"), "{r}");
    sx.te.close().await;
}

fn picker_catalog() -> Vec<ModelGroup> {
    let choice = |r: &str| ModelChoice {
        model_ref: r.into(),
        label: r.into(),
        flags: vec![FlagDimension {
            id: "effort".into(),
            label: "Effort".into(),
            options: vec![FlagOption {
                value: "max".into(),
                label: "Max".into(),
                default: true,
            }],
        }],
        ..ModelChoice::default()
    };
    vec![
        ModelGroup {
            provider: "claude-code".into(),
            label: "Claude Code".into(),
            models: vec![choice("claude-code/opus"), choice("claude-code/sonnet")],
        },
        ModelGroup {
            provider: "cursor".into(),
            label: "Cursor".into(),
            models: vec![choice("cursor/composer-2.5")],
        },
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_workspace_from_chat_follows_the_child_model_setting() {
    const OPUS: &str = "claude-code/opus";
    const COMPOSER: &str = "cursor/composer-2.5";
    for (setting, model, catalog, want, not, effort) in [
        ("", "", true, "composer", "", Some("low")),
        (
            CHILD_WORKSPACE_MODEL_PARENT,
            "",
            true,
            "composer",
            "",
            Some("low"),
        ),
        (
            CHILD_WORKSPACE_MODEL_MODE,
            "",
            true,
            "sonnet",
            "composer",
            None,
        ),
        (
            CHILD_WORKSPACE_MODEL_AGENT,
            "",
            true,
            "composer",
            "",
            Some("low"),
        ),
        (
            CHILD_WORKSPACE_MODEL_MODE,
            OPUS,
            true,
            "opus",
            "sonnet",
            Some("max"),
        ),
        (
            CHILD_WORKSPACE_MODEL_PARENT,
            OPUS,
            true,
            "opus",
            "composer",
            Some("max"),
        ),
        (
            CHILD_WORKSPACE_MODEL_AGENT,
            OPUS,
            true,
            "opus",
            "composer",
            Some("max"),
        ),
        (
            CHILD_WORKSPACE_MODEL_AGENT,
            COMPOSER,
            true,
            "composer",
            "",
            Some("low"),
        ),
        (
            CHILD_WORKSPACE_MODEL_AGENT,
            OPUS,
            false,
            "opus",
            "composer",
            None,
        ),
    ] {
        let c = scripted("spawned", "Triaged.");
        let sx = Sx::new(Some(c.provider()));
        let eng = sx.eng();
        if catalog {
            eng.set_model_catalog(picker_catalog());
        }
        let caller = eng.create_workspace(&sx.proj, "triage", "").await.unwrap();
        eng.ensure_pair_agent(&caller.id, PAIR_AGENT_CODE, "");
        let low = Flags::from([("effort".to_owned(), "low".to_owned())]);
        eng.remember_workspace_chat_selection(
            &caller.id,
            PAIR_AGENT_CODE,
            COMPOSER,
            Some(&low),
            "agent",
            None,
        )
        .await;
        let mut set = sx.te.store.settings();
        set.model_agent = "claude-code/sonnet".into();
        set.child_workspace_model = setting.into();
        sx.te.store.set_settings(set);
        let reply = eng
            .create_workspace_from_chat(
                &caller.id,
                PAIR_AGENT_CODE,
                CreateWorkspaceRequest {
                    title: "ACME-12: model pick".into(),
                    prompt: "Fix it.".into(),
                    model: model.into(),
                    ..CreateWorkspaceRequest::default()
                },
            )
            .await;
        assert!(reply.starts_with("Created "), "{reply}");
        sx.drain_schedules().await;
        let spec = c.with_role(AgentRole::Coder).remove(0);
        assert!(
            spec.model.contains(want),
            "{setting:?}: model = {}",
            spec.model
        );
        if !not.is_empty() {
            assert!(
                !spec.model.contains(not),
                "{setting:?}: model = {}",
                spec.model
            );
        }
        if effort.is_some() {
            assert_eq!(
                spec.flags.get("effort").map(String::as_str),
                effort,
                "{setting:?} {model:?}"
            );
        }
        sx.te.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_workspace_from_chat_rejects_a_model_outside_the_picker() {
    let sx = Sx::new(Some(scripted("spawned", "Triaged.").provider()));
    let eng = sx.eng();
    eng.set_model_catalog(picker_catalog());
    let caller = eng.create_workspace(&sx.proj, "triage", "").await.unwrap();
    let reply = eng
        .create_workspace_from_chat(
            &caller.id,
            PAIR_AGENT_CODE,
            CreateWorkspaceRequest {
                title: "ACME-13: bad model".into(),
                prompt: "Fix it.".into(),
                model: "codex/gpt-9".into(),
                ..CreateWorkspaceRequest::default()
            },
        )
        .await;
    assert_eq!(
        reply,
        "create_workspace: model \"codex/gpt-9\" is not available; use one of: claude-code/opus, claude-code/sonnet, cursor/composer-2.5"
    );
    assert!(
        sx.te
            .store
            .workspaces()
            .iter()
            .all(|w| w.parent_id.is_empty())
    );
    sx.te.close().await;
}

#[test]
fn create_workspace_model_note_lists_models_and_follows_the_setting() {
    let groups = picker_catalog();
    let note = |setting: &str, from_app: bool| {
        let set = Settings {
            child_workspace_model: setting.into(),
            ..Settings::default()
        };
        crate::chat::create_tool::create_workspace_model_note(&set, &groups, from_app)
    };
    let list = "Available models: claude-code/opus, claude-code/sonnet, cursor/composer-2.5. ";
    let only_named = "Set model only when the human named a model for this child; otherwise omit it and Settings decide.";
    for setting in ["", CHILD_WORKSPACE_MODEL_PARENT, CHILD_WORKSPACE_MODEL_MODE] {
        assert_eq!(note(setting, false), format!("{list}{only_named}"));
    }
    assert_eq!(
        note(CHILD_WORKSPACE_MODEL_AGENT, false),
        format!(
            "{list}Choose the model that fits each child's task; omit to use this chat's model."
        )
    );
    assert!(
        note(CHILD_WORKSPACE_MODEL_AGENT, true).ends_with("omit to use that mode's default model.")
    );
    assert_eq!(
        crate::chat::create_tool::create_workspace_model_note(&Settings::default(), &[], false),
        only_named
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_once_schedule_stays_exhausted_after_run_now_and_resume() {
    let sx = Sx::new(Some(scripted("once", "Done").provider()));
    let eng = sx.eng();
    pin_clock(eng, utc(2026, 9, 8, 8));
    let p = eng
        .save_scheduled_prompt(ScheduledPrompt {
            project_id: sx.proj.clone(),
            name: "Once".into(),
            prompt: "ping".into(),
            base_branch: "main".into(),
            mode: "ask".into(),
            model: "claude-code/sonnet".into(),
            cadence: "once".into(),
            date: "2026-09-10".into(),
            time: "09:00".into(),
            time_zone: "UTC".into(),
            ..ScheduledPrompt::default()
        })
        .await
        .unwrap();
    pin_clock(eng, utc(2026, 9, 10, 8));
    eng.run_scheduled_prompt_now(&p.id).await.unwrap();
    sx.drain_schedules().await;
    eng.pause_scheduled_prompt(&p.id, true).await.unwrap();
    eng.pause_scheduled_prompt(&p.id, false).await.unwrap();
    assert_eq!(eng.scheduled_prompt(&p.id).unwrap().next_run_at, 0);
    sx.te.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_workspace_clears_pending_without_a_run_row() {
    let sx = Sx::new(Some(scripted("spawned", "Triaged.").provider()));
    let eng = sx.eng();
    let caller = eng.create_workspace(&sx.proj, "triage", "").await.unwrap();
    eng.ensure_pair_agent(&caller.id, PAIR_AGENT_CODE, "");
    let slots = hold_loop_slots(eng);
    sx.te.install_fixture_pack();
    let req = CreateWorkspaceRequest {
        title: "ACME-12: Fix login".into(),
        prompt: "Fix the redirect.\nInclude tests.".into(),
        mode: CHAT_MODE_LOOP.into(),
        loop_id: "test.loops.converge".into(),
        policy_id: "test.policies.fail".into(),
        ..CreateWorkspaceRequest::default()
    };
    let reply = eng
        .create_workspace_from_chat(&caller.id, PAIR_AGENT_CODE, req.clone())
        .await;
    assert!(reply.starts_with("Created "), "{reply}");
    sx.drain_schedules().await;
    let ws = spawned(&sx, &req.title);
    assert!(!ws.id.is_empty() && ws.scheduled_prompt_pending, "{ws:?}");
    assert!(sx.runs().is_empty());
    assert_eq!(eng.chat_loop_goal(&ws.id, PAIR_AGENT_CODE).0, req.prompt);
    sx.te.store.update_workspace(&ws.id, |w| {
        w.state = WorkspaceState::Paused;
        w.phase = "idle".into();
    });
    sx.tick(eng.now(), false).await;
    assert!(
        !sx.te
            .store
            .workspace(&ws.id)
            .unwrap()
            .scheduled_prompt_pending,
        "tick left the pending marker with no schedule-run row"
    );
    release_loop_slots(eng, slots);
    sx.te.close().await;
}

#[tokio::test]
async fn scheduled_workspace_origins_are_stamped() {
    let sx = Sx::new(None);
    let ws = sx
        .eng()
        .create_workspace(&sx.proj, "legacy run", "main")
        .await
        .unwrap();
    let p = sx.save(&sx.proj).await;
    let r = ScheduledPromptRun {
        id: "run".into(),
        schedule_id: p.id.clone(),
        due_at: 100,
        status: "finished".into(),
        ..ScheduledPromptRun::default()
    };
    sx.te.store.claim_scheduled_prompt(&p, &r).unwrap();
    sx.te
        .store
        .link_scheduled_prompt_run(&r.id, &ws.id)
        .unwrap();
    sx.eng().stamp_scheduled_workspace_origins();
    assert_eq!(sx.te.store.workspace(&ws.id).unwrap().schedule_id, p.id);
    sx.te.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keep_last_n_prunes_the_oldest() {
    let sx = Sx::new(Some(
        scripted("scheduled-session", "Tests checked.").provider(),
    ));
    let p = sx.save(&sx.proj).await;
    let mut set = sx.te.store.settings();
    set.scheduled_workspace_keep = 1;
    sx.te.store.set_settings(set);
    sx.tick_locked(at_ms(p.next_run_at)).await;
    sx.drain_schedules().await;
    let first = sx.runs()[0].workspace_id.clone();
    sx.eng().run_scheduled_prompt_now(&p.id).await.unwrap();
    sx.drain_schedules().await;
    let runs = sx.runs();
    assert_eq!(runs.len(), 2);
    assert!(sx.te.store.workspace(&first).is_some_and(|w| w.archived));
    let newer = sx.te.store.workspace(&runs[1].workspace_id).unwrap();
    assert!(!newer.archived && newer.schedule_id == p.id, "{newer:?}");
    sx.te.close().await;
}

/// Two scheduled workspaces (older, newer) under a Keep last `keep` setting.
async fn keep_pair(keep: i64) -> (Sx, String, recur_domain::Workspace, recur_domain::Workspace) {
    let sx = Sx::new(None);
    let p = sx.save(&sx.proj).await;
    let mut set = sx.te.store.settings();
    set.scheduled_workspace_keep = keep;
    sx.te.store.set_settings(set);
    let older = sx
        .eng()
        .create_workspace(&p.project_id, "older", "main")
        .await
        .unwrap();
    let newer = sx
        .eng()
        .create_workspace(&p.project_id, "newer", "main")
        .await
        .unwrap();
    let st = &sx.te.store;
    let older = st
        .update_workspace(&older.id, |w| w.schedule_id = p.id.clone())
        .unwrap();
    let newer = st
        .update_workspace(&newer.id, |w| w.schedule_id = p.id.clone())
        .unwrap();
    (sx, p.id, older, newer)
}

#[tokio::test]
async fn keep_skips_a_parked_solo_chat() {
    let (sx, id, older, _) = keep_pair(1).await;
    sx.eng().ask_user_broker().park(
        UserQuestion {
            workspace_id: older.id.clone(),
            agent_code: "PA2".into(),
            question: "color?".into(),
            ..UserQuestion::default()
        },
        None,
    );
    sx.eng().prune_scheduled_workspaces(&id).await;
    assert!(
        sx.te
            .store
            .workspace(&older.id)
            .is_some_and(|w| !w.archived)
    );
    assert_eq!(sx.eng().pending_ask_users().len(), 1);
    sx.te.close().await;
}

#[tokio::test]
async fn keep_skips_a_solo_open_pr() {
    let (sx, id, older, _) = keep_pair(1).await;
    sx.te
        .store
        .add_pr(Pr {
            id: "gh-42".into(),
            workspace_id: older.id.clone(),
            number: 42,
            source: PrSource::GitHub,
            draft: true,
            state: "In review".into(),
            ..Pr::default()
        })
        .unwrap();
    assert_ne!(older.state, WorkspaceState::PrOpen);
    sx.eng().prune_scheduled_workspaces(&id).await;
    assert!(
        sx.te
            .store
            .workspace(&older.id)
            .is_some_and(|w| !w.archived)
    );
    sx.te.close().await;
}

#[tokio::test]
async fn keep_skips_a_dirty_worktree() {
    let (sx, id, older, _) = keep_pair(1).await;
    assert!(!older.worktree_path.is_empty());
    let path = std::path::Path::new(&older.worktree_path).join("scratch.txt");
    std::fs::write(&path, "keep me\n").unwrap();
    sx.eng().prune_scheduled_workspaces(&id).await;
    assert!(
        sx.te
            .store
            .workspace(&older.id)
            .is_some_and(|w| !w.archived)
    );
    assert!(path.exists(), "the uncommitted file must stay");
    sx.te.close().await;
}

#[tokio::test]
async fn keep_prunes_an_artifact_completion() {
    let (sx, id, older, newer) = keep_pair(1).await;
    sx.te.store.update_workspace(&older.id, |w| {
        w.run_started = true;
        w.state = WorkspaceState::Paused;
        w.phase = "artifact".into();
    });
    sx.eng().prune_scheduled_workspaces(&id).await;
    assert!(sx.te.store.workspace(&older.id).is_some_and(|w| w.archived));
    assert!(
        sx.te
            .store
            .workspace(&newer.id)
            .is_some_and(|w| !w.archived)
    );
    sx.te.close().await;
}

#[test]
fn watch_lines_become_events_appended_to_the_prompt() {
    use crate::schedules::watch::{parse_event, prompt_with_events};
    assert_eq!(parse_event("  \r\n"), None);
    assert_eq!(
        parse_event("{\"run\": 7}\n"),
        Some(serde_json::json!({"run": 7}))
    );
    assert_eq!(
        parse_event("ERROR disk full\r\n"),
        Some(serde_json::json!("ERROR disk full"))
    );
    assert_eq!(prompt_with_events("Fix it", &[]), "Fix it");
    let events = [
        serde_json::json!({"run": 7}),
        serde_json::json!("ERROR disk full"),
    ];
    assert_eq!(
        prompt_with_events("Fix it", &events),
        "Fix it\n\nWatch events (2), oldest first:\n```json\n[\n  {\"run\":7},\n  \"ERROR disk full\"\n]\n```"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watch_events_wait_for_the_active_run_then_start_one_run() {
    let c = scripted("watch-session", "Handled.");
    let sx = Sx::new(Some(c.provider()));
    let p = sx.save_watch("true").await;
    assert_eq!(p.next_run_at, 0);
    let prompts = || -> Vec<String> {
        c.with_role(AgentRole::Coder)
            .into_iter()
            .map(|s| s.prompt)
            .filter(|s| s.starts_with("Find missing tests"))
            .collect()
    };
    let t0 = utc(2026, 9, 8, 9).timestamp_millis();
    sx.eng().push_watch_lines(&p.id, &[r#"{"run":1}"#]);
    sx.tick_locked(at_ms(t0)).await;
    sx.drain_schedules().await;
    assert_eq!(sx.runs().len(), 1);
    assert_eq!(sx.runs()[0].status, "finished", "{:?}", sx.runs());
    assert!(prompts()[0].contains(r#"{"run":1}"#), "{:?}", prompts());

    let busy = ScheduledPromptRun {
        id: "busy".into(),
        schedule_id: p.id.clone(),
        due_at: t0 + 1,
        status: "running".into(),
        ..ScheduledPromptRun::default()
    };
    sx.te.store.claim_scheduled_prompt(&p, &busy).unwrap();
    sx.eng()
        .push_watch_lines(&p.id, &["first failure", "", r#"{"run":2}"#]);
    sx.tick_locked(at_ms(t0 + 2_000)).await;
    assert_eq!(sx.runs().len(), 2, "an active run holds the events");
    assert_eq!(sx.eng().watch_status(&p.id).unwrap().pending, 2);

    sx.te
        .store
        .update_scheduled_prompt_run(&ScheduledPromptRun {
            status: "finished".into(),
            ..busy
        })
        .unwrap();
    sx.tick_locked(at_ms(t0 + 3_000)).await;
    sx.drain_schedules().await;
    let runs = sx.runs();
    assert_eq!(runs.len(), 3, "{runs:?}");
    assert_eq!(runs[2].status, "finished", "{runs:?}");
    let last = prompts().pop().unwrap();
    assert!(
        last.contains("Watch events (2)")
            && last.contains("\"first failure\"")
            && last.contains(r#"{"run":2}"#),
        "{last}"
    );
    assert_eq!(sx.eng().watch_status(&p.id).unwrap().pending, 0);

    sx.eng().pause_scheduled_prompt(&p.id, true).await.unwrap();
    sx.eng().push_watch_lines(&p.id, &["while paused"]);
    sx.tick_locked(at_ms(t0 + 4_000)).await;
    assert_eq!(sx.runs().len(), 3, "a paused schedule starts nothing");
    sx.te.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_watcher_restarts_on_exit_and_stops_on_pause() {
    let sx = Sx::new(None);
    let p = sx
        .save_watch(
            r#"printf '{"n":1}\nplain text\n\n'; echo "$RECUR_PROJECT_ID"; echo "${WATCH_TOKEN:-}"; echo boom >&2; exit 3"#,
        )
        .await;
    sx.eng().start_scheduled_prompts().await.unwrap();
    let busy = ScheduledPromptRun {
        id: "busy".into(),
        schedule_id: p.id.clone(),
        due_at: 1,
        status: "running".into(),
        ..ScheduledPromptRun::default()
    };
    sx.te.store.claim_scheduled_prompt(&p, &busy).unwrap();
    let eng = Arc::clone(sx.eng());
    let id = p.id.clone();
    wait_for(Duration::from_secs(5), "the watcher exits twice", || {
        eng.watch_status(&id).is_some_and(|s| {
            s.pending >= 6 && s.error == "exit status 3: boom" && s.last_event_at > 0
        })
    })
    .await;
    let events = sx.eng().take_watch_events(&p.id);
    assert_eq!(
        events[..3],
        [
            serde_json::json!({"n": 1}),
            serde_json::json!("plain text"),
            serde_json::json!(sx.proj),
        ]
    );
    let mut proj = sx.te.store.project(&sx.proj).unwrap();
    proj.env = "WATCH_TOKEN=fresh".into();
    proj.write_project_file = true;
    sx.te.store.update_project_run_config(proj).unwrap();
    wait_for(Duration::from_secs(5), "a restart sees the new Env", || {
        eng.take_watch_events(&id)
            .contains(&serde_json::json!("fresh"))
    })
    .await;

    let pid_file = std::path::Path::new(&sx._repo.path).join(".watch-pid");
    let edited = ScheduledPrompt {
        watch_command: format!("echo $$ > '{}'; exec sleep 600", pid_file.display()),
        ..sx.eng().scheduled_prompt(&p.id).unwrap()
    };
    sx.eng().save_scheduled_prompt(edited).await.unwrap();
    wait_for(Duration::from_secs(5), "the edited command runs", || {
        std::fs::read_to_string(&pid_file).is_ok_and(|s| s.ends_with('\n'))
            && eng.watch_status(&id).is_some_and(|s| s.running)
    })
    .await;
    let pid = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .to_owned();
    let alive = move || {
        std::process::Command::new("kill")
            .args(["-0", &pid])
            .status()
            .is_ok_and(|s| s.success())
    };
    assert!(alive());
    sx.eng().pause_scheduled_prompt(&p.id, true).await.unwrap();
    wait_for(Duration::from_secs(5), "Pause stops the watcher", || {
        eng.watch_status(&id).is_none() && !alive()
    })
    .await;
    sx.te.close().await;
}
