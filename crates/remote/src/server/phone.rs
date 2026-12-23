//! What the phone page calls beyond the service methods `methods.txt` gives it: small read models
//! (a service's own lists carry project environments, whole diffs and transcripts) and writes
//! that take only what a phone may choose. Of a model's flags that is any value the host's catalog
//! offers. A phone may attach images to a message or a new workspace, and
//! cannot pass display text or a fresh session, or start Autopilot. On a pull request it may
//! approve, comment in the conversation, and merge the way the project's settings say. On a workspace it may run the git actions the
//! desktop's titlebar offers it then, the same way. Ask Recur's chats are the workspace reads
//! and sends with no workspace id.

mod changes;
mod steps;

use std::collections::BTreeMap;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use recur_agent::context_usage::{format_tokens, from_chat_items};
use recur_agent_tools::display::permission_tools::permission_tool_label;
use recur_domain::{
    Agent, ArtifactKind, CHAT_MODE_AGENT, CHAT_MODE_LOOP, ChatAttachment, ChatItem, Check,
    FEED_CARD_FAN_OUT, FeedItem, Finding, Flags, Plan, Pr, PrSource, Project, SessionView,
    Settings, UPDATE_WORKSPACE_AUTOSTASH, UPDATE_WORKSPACE_CONFLICT, UPDATE_WORKSPACE_NOOP,
    UpdateWorkspaceResult, Workspace, WorkspaceBrief, WorkspaceChatTab, WorkspaceLandState,
    WorkspaceStart, effective_merge_method, effective_update_base_method, normalize_chat_mode,
};
use recur_engine::app_chat::APP_CHAT_ATTACHMENTS_ID;
use recur_engine::chat::wakeups::{WAKEUP_NOTICE_PREFIX, wakeup_due};
use recur_engine::view::chat::{AgentMsg, agent_error_detail, agent_error_title, map_chat_items};
use recur_engine::view::loop_cockpit::{is_phase_kickoff_fact, specialist_mode, specialist_name};
use recur_engine::view::loops::{default_loop_id, default_policy_id};
use recur_engine::view::modes::{
    CatalogModel, chat_has_started, resolved_default_for_mode, ws_run_active,
};
use recur_engine::view::pr_merge_action::{MergeActionKind, pr_merge_action};
use recur_engine::view::prompts::{
    PromptTabPick, PromptTabQuery, parse_committed_prompt_line, pick_prompt_tab, prompt_enabled,
};
use recur_forge::view::{
    RollupKind, checks_heading, group_checks, pr_attention_labels, pr_checks_rollup, pr_reviewers,
    review_state_label,
};
use recur_services::api::{
    LoopInfo, ModelChoice, ModelGroup, MoveStep, PolicyInfo, PromptActionInfo,
    PromptCompleteRequestDto, Sandbox, SandboxAction, SandboxStart, SandboxState,
    WorkspaceChatSelection, WorkspaceMove, sandbox_of,
};
use recur_services::{AppEvent, ErrorKind, Services};
use serde_json::{Value, json};

use self::steps::Step;

use super::Hub;
use crate::markdown;
use crate::protocol::{Args, CallError, ErrorCode};
use crate::push::Subscription;

/// Every `phone.*` method.
pub const METHODS: &[&str] = &[
    ARTIFACT,
    "phone.cancel_move",
    "phone.changes",
    "phone.chat",
    "phone.commands",
    "phone.complete",
    "phone.create",
    "phone.diff",
    "phone.git",
    "phone.git_actions",
    "phone.home",
    IMAGE,
    "phone.inbox",
    MARKDOWN,
    "phone.models",
    "phone.move",
    "phone.move_places",
    "phone.moves",
    "phone.pr",
    "phone.prs",
    "phone.push_key",
    "phone.push_subscribe",
    "phone.push_unsubscribe",
    "phone.sandbox",
    "phone.send",
    "phone.step",
    "phone.terminal",
    "phone.usage",
    "phone.workspace",
];

/// Called many times while text streams, and harmless to run again: its results are not
/// remembered.
pub(super) const MARKDOWN: &str = "phone.markdown";
/// Not remembered either: images would crowd out the results that must be.
pub(super) const IMAGE: &str = "phone.image";
/// Not remembered, for the same reason.
pub(super) const ARTIFACT: &str = "phone.artifact";

/// The modes a phone may choose.
const MODES: [&str; 4] = ["agent", "ask", "plan", "review"];
const MAX_ROWS: usize = 200;
const MAX_FINDINGS: usize = 50;
const MAX_ARTIFACTS: usize = 50;
const MAX_HITS: usize = 25;
const MAX_PIC: usize = 32 * 1024;
const MAX_THINKING: usize = 8 * 1024;
const RENDER_TIMEOUT: Duration = Duration::from_secs(2);
const SETUP_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const SETUP_POLL: Duration = Duration::from_secs(5);
/// How often a send that went to another chat looks for its turn there.
const STARTED_POLL: Duration = Duration::from_millis(200);
/// The engine's markers: a message it injected into a live turn, and one it sends an agent
/// itself.
const INJECTED: &str = "\u{2060}inject";
const HIDDEN: char = '\u{2064}';
/// The most of a process's output tail a phone gets.
const MAX_OUTPUT: usize = 64 * 1024;

type Result<T> = std::result::Result<T, CallError>;

/// Refuses the service arguments a phone may not set.
pub(super) fn check(method: &str, args: &Args) -> Result<()> {
    let set = |name: &str| match args.0.get(name) {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(v) => v != &json!([]),
    };
    let refused = match method {
        // "For the rest of the turn" is more than the one call the phone showed.
        "permissions.answer_permission" => "remember",
        "prs.merge_pr" => "method",
        // A note on a line waits for a review a phone cannot write.
        "prs.add_pr_comment" => "file",
        "prs.submit_review" => "kind",
        _ => return Ok(()),
    };
    let widened = match refused {
        "kind" => args.str("kind") != "approve",
        _ => set(refused),
    };
    if widened {
        return Err(CallError::new(
            ErrorCode::Denied,
            format!("a phone may not set {refused}"),
        ));
    }
    Ok(())
}

pub(super) async fn run(hub: &Hub, device: &str, method: &str, mut args: Args) -> Result<Value> {
    let s = &hub.services;
    match method {
        "phone.home" => home(s).await,
        "phone.models" => models(s, args.str("machine")).await,
        "phone.inbox" => inbox(s).await,
        "phone.moves" => Ok(moves(s)),
        "phone.move_places" => move_places(s, args.str("workspace_id")).await,
        "phone.move" => move_to(s, &args).await,
        "phone.cancel_move" => {
            let id = args.str("workspace_id");
            s.manager.cancel_move(id).await?;
            Ok(Value::Null)
        }
        "phone.workspace" => match args.str("workspace_id") {
            "" => ask_recur(s).await,
            id => workspace(s, id).await,
        },
        "phone.git" => git(s, args.str("workspace_id"), args.str("action")).await,
        "phone.git_actions" => {
            let (.., offered) = git_state(s, args.str("workspace_id")).await?;
            Ok(offered
                .into_iter()
                .map(|(action, label)| json!({ "action": action, "label": label }))
                .collect())
        }
        "phone.chat" => {
            let before: Option<usize> = args.take("before")?;
            let from: Option<usize> = args.take("from")?;
            let limit: Option<usize> = args.take("limit")?;
            let limit = limit.unwrap_or(MAX_ROWS).clamp(1, MAX_ROWS);
            let (ws, code) = (args.str("workspace_id"), args.str("code"));
            chat(s, ws, code, before, from, limit).await
        }
        "phone.step" => step(s, &args).await,
        "phone.terminal" => terminal(s, args.str("workspace_id"), args.str("id")).await,
        "phone.commands" => commands(s, args.str("workspace_id")).await,
        "phone.complete" => complete(s, &args).await,
        "phone.changes" => changes::list(s, &args).await,
        "phone.diff" => changes::diff(s, args).await,
        MARKDOWN => {
            let text: String = args.take("text")?;
            Ok(json!(render(vec![text]).await.remove(0)))
        }
        "phone.sandbox" => sandbox(s, &args).await,
        "phone.send" => send(s, &mut args).await,
        IMAGE => image(s, args.str("workspace_id"), args.str("file")).await,
        ARTIFACT => artifact(s, args.str("workspace_id"), args.str("id")).await,
        "phone.create" => create(s, &mut args).await,
        "phone.prs" => prs(s).await,
        "phone.usage" => usage(s).await,
        "phone.pr" => pr(s, args.str("id")).await,
        "phone.push_key" => Ok(json!(push(hub)?.public_key())),
        "phone.push_subscribe" => {
            let sub: Subscription = args.take("subscription")?;
            push(hub)?
                .subscribe(&hub.devices, device, sub)
                .await
                .map_err(|e| CallError::new(ErrorCode::BadArgs, e))?;
            Ok(Value::Null)
        }
        "phone.push_unsubscribe" => {
            push(hub)?
                .unsubscribe(device)
                .map_err(|e| CallError::new(ErrorCode::Service, e.to_string()))?;
            Ok(Value::Null)
        }
        _ => Err(CallError::new(
            ErrorCode::UnknownMethod,
            format!("this host cannot do this ({method}): update it"),
        )),
    }
}

fn push(hub: &Hub) -> Result<&crate::push::Push> {
    let none = || CallError::new(ErrorCode::Service, "this host sends no pushes");
    hub.push.as_deref().ok_or_else(none)
}

/// Runs rendering off the runtime, and not for long: the text can be anything.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    match tokio::time::timeout(RENDER_TIMEOUT, tokio::task::spawn_blocking(f)).await {
        Ok(Ok(v)) => Ok(v),
        _ => Err(CallError::new(
            ErrorCode::Service,
            "the host could not render this in time",
        )),
    }
}

/// Markdown as sanitized HTML. Text that takes too long shows as it is.
async fn render(texts: Vec<String>) -> Vec<String> {
    let work = texts.clone();
    blocking(move || work.iter().map(|t| markdown::render(t)).collect())
        .await
        .unwrap_or_else(|_| texts.iter().map(|t| markdown::plain(t)).collect())
}

fn clip(s: &str, max: usize) -> &str {
    let mut at = max.min(s.len());
    while !s.is_char_boundary(at) {
        at -= 1;
    }
    &s[..at]
}

fn title(w: &Workspace) -> &str {
    [w.short.trim(), w.goal_label().trim(), w.branch.trim()]
        .into_iter()
        .find(|t| !t.is_empty())
        .unwrap_or("Workspace")
}

/// A project's picture: an image, or the letters that stand for it.
fn pic(p: &Project) -> &str {
    let pic = p.pic.trim();
    match pic.split_once(':') {
        // simplify: a project with an icon shows its first letter; send the icon when one is
        // missed.
        None if !pic.is_empty() => clip(pic, 16),
        Some(("data", rest)) if rest.starts_with("image/") && pic.len() <= MAX_PIC => pic,
        _ => "",
    }
}

fn lifecycle(p: &Pr) -> &'static str {
    let state = p.state.to_lowercase();
    if state.contains("merged") {
        "merged"
    } else if state.contains("closed") {
        "closed"
    } else if p.group == "merged" {
        "merged"
    } else if p.merge_queued {
        "queued"
    } else if p.draft || p.merge_state_status.eq_ignore_ascii_case("draft") {
        "draft"
    } else {
        "open"
    }
}

/// Of a PR that is still open.
fn checks(p: &Pr) -> &'static str {
    match pr_checks_rollup(p) {
        _ if matches!(lifecycle(p), "merged" | "closed") => "",
        RollupKind::Fail => "fail",
        RollupKind::Pending => "pending",
        RollupKind::Pass => "pass",
        RollupKind::None => "",
    }
}

/// The PR a workspace's chrome shows: a forge's over a local one, then an open one, then the
/// newest.
fn pr_of<'a>(prs: &'a [Pr], workspace: &str) -> Option<&'a Pr> {
    let rank = |p: &Pr| {
        let settled = matches!(lifecycle(p), "merged" | "closed");
        (p.source != PrSource::GitHub, settled)
    };
    prs.iter()
        .filter(|p| p.workspace_id == workspace)
        .reduce(|best, p| if rank(p) <= rank(best) { p } else { best })
}

fn pr_chip(p: &Pr) -> Value {
    json!({ "id": p.id, "number": p.number, "life": lifecycle(p), "checks": checks(p) })
}

/// What changes seldom. Listing workspaces has the host recount every worktree's diff, so the page
/// asks for this when it connects and patches it from events; what moves is in `phone.inbox`.
async fn home(s: &Services) -> Result<Value> {
    let (projects, groups, workspaces, prs, settings) = tokio::try_join!(
        s.projects.list_projects(),
        s.projects.list_project_groups(),
        s.workspaces.list_workspaces(),
        s.prs.list_prs(),
        s.settings.get_settings(),
    )?;
    Ok(json!({
        "queue": settings.queue_follow_ups,
        "machines": s.machines.list().iter().map(|m| json!({
            "key": m.key,
            "name": m.name,
            "online": m.connected(),
            "sandbox": m.sandbox,
        })).collect::<Vec<_>>(),
        "moves": moves(s),
        "sandboxes": sandboxes(s),
        "profiles": profiles(s),
        "groups": groups.iter().map(|g| json!({ "id": g.id, "name": g.name })).collect::<Vec<_>>(),
        "projects": projects.iter().map(|p| json!({
            "id": p.id,
            "name": p.name,
            "hidden": p.hidden,
            "pic": pic(p),
            "color": p.color,
            "group": p.group_id,
            "git": p.is_git,
            "base": p.base_branch,
            // The machines that have it; the host's own is "".
            "places": s.machines.project_places(&p.id).into_iter()
                .map(|(key, _)| key.unwrap_or_default()).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "workspaces": workspaces.iter().filter(|w| !w.archived && !w.is_pr_chat_host() && own_main(s, w)).map(|w| json!({
            "id": w.id,
            "project": w.project_id,
            "title": title(w),
            "branch": w.branch,
            "base": w.base_branch,
            "main": w.is_main,
            "at": w.last_activity_at,
            "diff": w.diff,
            "parent": w.parent_id,
            "place": s.machines.place(&w.id),
            "gone": w.released.as_ref().map(|r| if r.to.name.is_empty() { &r.to.machine } else { &r.to.name }),
            "steps": w.parent_step_ids,
            "scheduled": !w.schedule_id.trim().is_empty(),
            "state": w.state,
            "parked": w.state.as_str() == "escalated" || w.group.as_str() == "needs",
            // The parent's chat that waits for this child's report.
            "reports": w.fan_out.as_ref().is_none_or(|f| f.outcome.is_empty() || f.outcome == "report-pending")
                .then(|| match w.fan_out.as_ref().map_or("", |f| f.chat.as_str()) {
                    "" => "PA",
                    code => code,
                }),
            "pr": pr_of(&prs, &w.id).map(pr_chip),
        })).collect::<Vec<_>>(),
    }))
}

/// The sandboxes there are, as their rows say them.
fn sandboxes(s: &Services) -> Value {
    let now = crate::devices::now_ms();
    let all = s.machines.sandboxes().boxes;
    json!(
        all.iter()
            .map(|b| json!({
                "id": b.workspace_id,
                "machine": b.machine,
                "name": format!("{} on {}", b.profile_name, b.provider_name),
                "state": b.state,
                "line": b.line(now),
                "wakes": b.wakes(),
                "runs": b.since != 0,
                "deleted": b.deleted,
                "saved": b.saved,
                "closed": b.closed(),
                "movingIn": b.moving_in,
                "safe": b.safe,
                // It starts again: nothing new is on its way.
                "waking": b.state == SandboxState::Starting && b.ran > 0,
            }))
            .collect::<Vec<_>>()
    )
}

/// What a new sandbox may be. A phone starts work on one and changes none.
fn profiles(s: &Services) -> Value {
    let all = s.machines.sandboxes().choices;
    json!(
        all.iter()
            .map(|c| json!({
                "key": c.place(),
                "name": c.label(),
                "why": c.why_not,
                "note": match c.asks {
                    true => "Commands require approval.",
                    false => "Commands run without approval.",
                },
            }))
            .collect::<Vec<_>>()
    )
}

/// Wakes one, has it sleep, or tries again or gives up what did not start. What loses work is
/// not a phone's.
async fn sandbox(s: &Services, args: &Args) -> Result<Value> {
    let action = match args.str("action") {
        "wake" => SandboxAction::Wake,
        "sleep" => SandboxAction::Sleep,
        "retry" => SandboxAction::Retry,
        "cancel" => SandboxAction::Cancel,
        _ => return Err(bad("a phone may wake it, stop it, try again or give up")),
    };
    let id = args.str("workspace_id");
    s.manager.sandbox_action(id, action).await?;
    Ok(Value::Null)
}

/// The workspaces on their way between machines. What a machine answered is text.
fn moves(s: &Services) -> Value {
    let all = s.machines.moves();
    json!(
        all.iter()
            // Files of a machine are not a phone's to copy.
            .filter(|m| m.step != MoveStep::Arrived)
            .map(|m| json!({
                "id": m.workspace_id,
                "to": m.to,
                "toName": m.to_name,
                "recover": m.recover,
                "step": m.step,
                "held": m.held(),
                "over": m.over(),
                "now": m.now,
                "waits": m.waits,
                "error": m.error,
                "cancel": m.can_cancel,
                "stuck": m.can_recover,
            }))
            .collect::<Vec<_>>()
    )
}

/// Where a workspace may go: what is asked is whether it is moved or goes on from its save, as
/// its machine is there or not.
async fn move_places(s: &Services, id: &str) -> Result<Value> {
    let w = s.workspaces.get_workspace(id).await;
    let listed = match &w {
        Ok(w) => Some(w.project_id.clone()),
        Err(_) => {
            let all = s.workspaces.list_workspaces().await?;
            all.into_iter().find(|w| w.id == id).map(|w| w.project_id)
        }
    };
    let project = listed.ok_or_else(|| bad("there is no such workspace"))?;
    let recover = recovers(s, id);
    let programs = match (recover, s.on(id)) {
        (false, Ok(there)) => {
            let all = there.terminal.list_terminals(id).await.unwrap_or_default();
            let busy = all.into_iter().filter(|t| t.busy && !t.exited);
            busy.map(|t| t.title).collect()
        }
        _ => Vec::new(),
    };
    let saved = match recover {
        true => s.manager.save_status(id).await?,
        false => Default::default(),
    };
    Ok(json!({
        "recover": recover,
        "left": saved.left,
        "savedAt": saved.saved_at,
        "programs": programs,
        "places": s.machines.move_places(id, &project, recover).iter().map(|p| json!({
            "key": p.key,
            "name": p.name,
            "there": p.there,
            "why": p.why_not,
        })).collect::<Vec<_>>(),
    }))
}

/// Its machine does not answer.
fn recovers(s: &Services, id: &str) -> bool {
    let key = s.machines.place(id);
    let boxes = s.machines.sandboxes().boxes;
    let asleep = |b: &Sandbox| Some(&b.machine) == key.as_ref() && b.wakes() && !b.deleted;
    if boxes.iter().any(asleep) {
        return false;
    }
    let all = s.machines.list();
    let away = key.is_some_and(|k| all.iter().all(|m| m.key != k || !m.connected()));
    let stuck = |m: &WorkspaceMove| m.workspace_id == id && m.can_recover;
    away || s.machines.moves().iter().any(stuck)
}

async fn move_to(s: &Services, args: &Args) -> Result<Value> {
    let (id, machine) = (args.str("workspace_id"), args.str("machine"));
    let recover = recovers(s, id);
    // What the page asked about is what is done.
    if args.0.get("recover") != Some(&json!(recover)) {
        return Err(bad("its machine came or went meanwhile: look again"));
    }
    if recover {
        s.manager.recover_workspace(id, machine).await?;
        return Ok(json!(id));
    }
    let stop = args.0.get("stop") == Some(&json!(true));
    Ok(json!(s.manager.move_workspace(id, machine, stop).await?))
}

/// What a machine (empty is the host) offers, and what each mode takes there.
async fn models(s: &Services, machine: &str) -> Result<Value> {
    let (settings, models, loops, policies) = offers(s, machine).await?;
    let catalog: Vec<CatalogModel> = models
        .iter()
        .flat_map(|g| {
            g.models.iter().map(move |m| CatalogModel {
                r#ref: m.model_ref.clone(),
                label: m.label.clone(),
                group: g.label.clone(),
                provider: g.provider.clone(),
                flags: m.flags.clone(),
            })
        })
        .collect();
    let defaults: BTreeMap<&str, Value> = MODES
        .iter()
        .map(|mode| {
            let d = resolved_default_for_mode(mode, Some(&settings), &catalog);
            (*mode, json!({ "model": d.model, "flags": d.flags }))
        })
        .collect();
    let item = |id: &str, name: &str, hint: &str| json!({ "id": id, "name": name, "hint": hint });
    Ok(json!({
        "groups": models,
        "defaults": defaults,
        "simplify": settings.simplify_enabled(),
        "workflows": loops.iter().map(|l| {
            let mut w = item(&l.id, &l.name, &l.hint);
            w["policy"] = default_policy_id(Some(&settings), &l.id).into();
            w
        }).collect::<Vec<_>>(),
        "policies": policies.iter().map(|p| item(&p.id, &p.name, &p.hint)).collect::<Vec<_>>(),
        "autopilot": { "workflow": default_loop_id(Some(&settings)), "policy": default_policy_id(Some(&settings), &default_loop_id(Some(&settings))) },
    }))
}

/// What a machine (empty is the host) offers: its settings, models, and the workflows and
/// policies its Settings leave on.
async fn offers(
    s: &Services,
    machine: &str,
) -> Result<(Settings, Vec<ModelGroup>, Vec<LoopInfo>, Vec<PolicyInfo>)> {
    let (settings, models, loops, policies) = match machine {
        "" => tokio::try_join!(
            s.settings.get_settings(),
            s.settings.list_model_catalog(),
            s.bundle.list_loops(),
            s.bundle.list_policies(),
        )?,
        key => {
            let known = s.machines.known(key);
            let k = known.ok_or_else(|| bad("that machine has not said what it offers yet"))?;
            (
                k.settings.clone(),
                k.models.clone(),
                k.loops.clone(),
                k.policies.clone(),
            )
        }
    };
    let loops = loops
        .into_iter()
        .filter(|l| !l.id.is_empty() && !settings.disabled_bundle_loops.contains(&l.id))
        .collect();
    let policies = policies
        .into_iter()
        .filter(|p| !p.id.is_empty() && !settings.disabled_bundle_policies.contains(&p.id))
        .collect();
    Ok((settings, models, loops, policies))
}

/// Of a project on several machines, the working copy of its row's own.
fn own_main(s: &Services, w: &Workspace) -> bool {
    !w.is_main || s.machines.place(&w.id) == s.machines.place(&w.project_id)
}

fn plan_json(p: &Plan) -> Value {
    json!({
        "summary": p.summary,
        "html": markdown::render(&p.body),
        "steps": p.steps.iter().map(|s| json!({ "title": s.title, "status": s.status })).collect::<Vec<_>>(),
        "approved": p.approved,
    })
}

fn plan_of(w: &Workspace) -> Option<&Plan> {
    w.plan
        .as_ref()
        .filter(|p| !p.body.trim().is_empty() || !p.steps.is_empty())
}

fn brief(b: &WorkspaceBrief) -> Value {
    json!({
        "workspaceId": b.workspace_id,
        "project": b.project_id,
        "title": b.title,
        "branch": b.branch,
        "bucket": b.bucket,
        "reasons": b.reasons,
        "now": if b.now.is_empty() { &b.next } else { &b.now },
        "at": b.last_activity_at,
        "changed": b.changed_since_viewed,
        "diff": { "add": b.diff_add, "del": b.diff_del },
        "chat": b.latest_chat_code,
        "pr": b.pr_number,
        "running": b.active_agents > 0 || b.reasons.iter().flatten().any(|r| r == "active_agent"),
    })
}

async fn inbox(s: &Services) -> Result<Value> {
    let (briefing, counts, permissions, questions, items) = tokio::try_join!(
        s.briefing.get_briefing(),
        s.workspaces.attention_counts(),
        s.permissions.list_pending_permissions(),
        s.questions.list_pending_questions(),
        s.inbox.get_inbox(),
    )?;
    let briefs = briefing.workspaces.unwrap_or_default();
    let mut escalations = Vec::new();
    let mut plans = Vec::new();
    for b in &briefs {
        let has = |reason: &str| b.reasons.iter().flatten().any(|r| r == reason);
        if has(recur_domain::BRIEF_REASON_ESCALATION)
            && let Ok(e) = s.escalation.get_escalation(&b.workspace_id).await
            && e.status == "open"
        {
            escalations.push(e);
        }
        if has(recur_domain::BRIEF_REASON_PLAN_APPROVAL)
            && let Ok(w) = s.workspaces.get_workspace(&b.workspace_id).await
            && let Some(p) = plan_of(&w)
        {
            plans.push((w.id.clone(), p.clone()));
        }
    }
    blocking(move || {
        json!({
            "briefs": briefs.iter().map(brief).collect::<Vec<_>>(),
            "unseen": counts.by_workspace,
            "askUnseen": counts.app_unseen,
            "permissions": permissions.iter().map(|p| {
                let mut out = json!(p);
                out["label"] = json!(permission_tool_label(&p.tool));
                out
            }).collect::<Vec<_>>(),
            "questions": questions.iter().map(|q| json!({
                "id": q.id,
                "workspaceId": q.workspace_id,
                "agentCode": q.agent_code,
                "html": markdown::render(&q.question),
                "context": markdown::render(&q.context),
                "options": q.options,
            })).collect::<Vec<_>>(),
            "escalations": escalations.iter().map(|e| json!({
                "id": e.id,
                "workspaceId": e.workspace_id,
                "agentCode": e.agent_code,
                "html": markdown::render(&e.question),
                "context": markdown::render(&e.context),
                "options": e.options,
            })).collect::<Vec<_>>(),
            "plans": plans.iter().map(|(id, p)| {
                let mut plan = plan_json(p);
                plan["workspaceId"] = json!(id);
                plan
            }).collect::<Vec<_>>(),
            "items": items.iter().map(|i| json!({
                "id": i.id,
                "kind": i.kind,
                "html": markdown::sanitize(&i.title),
                "sub": i.sub,
                "time": i.time,
                "unread": i.unread,
                "target": i.target,
                "workspaceId": i.workspace_id,
            })).collect::<Vec<_>>(),
        })
    })
    .await
}

fn busy(agents: &[Agent], code: &str) -> bool {
    agents.iter().any(|a| a.code == code && working(a))
}

fn working(a: &Agent) -> bool {
    matches!(
        a.status.as_str(),
        "working" | "directing" | "planning" | "replanning"
    )
}

/// The worktree is still being made; the first message waits for it.
fn setting_up(w: &Workspace) -> bool {
    !w.is_main && !create_failed(w) && (w.phase == "creating" || w.worktree_path.trim().is_empty())
}

fn create_failed(w: &Workspace) -> bool {
    !w.last_error.is_empty()
        && !w.has_run()
        && (w.status_label == "Couldn't create" || w.phase == "failed")
}

fn online(s: &Services, key: &str) -> bool {
    let all = s.machines.list();
    all.iter().any(|m| m.key == key && m.connected())
}

async fn workspace(s: &Services, id: &str) -> Result<Value> {
    let (w, tabs, agents, prs, findings, artifacts) = tokio::try_join!(
        s.workspaces.get_workspace(id),
        s.workspaces.list_workspace_chats(id),
        s.agents.list_loop_agents(id),
        s.prs.list_prs(),
        s.observatory.list_findings(id),
        s.artifacts.list_artifacts(id),
    )?;
    let away = match s.machines.place(id).filter(|key| !online(s, key)) {
        // Read from its newest save.
        Some(_) => s.manager.save_status(id).await.ok().map(|st| st.saved_at),
        None => None,
    };
    blocking(move || {
        let mut out = workspace_json(&w, &tabs, &agents);
        out["savedAt"] = json!(away);
        out["pr"] = json!(pr_of(&prs, &w.id).map(pr_chip));
        out["findings"] = findings
            .iter()
            .filter(|f| f.status == "open")
            .take(MAX_FINDINGS)
            .map(finding_json)
            .collect();
        out["artifacts"] = artifacts
            .iter()
            .take(MAX_ARTIFACTS)
            .map(|a| json!({ "id": a.id, "title": a.title, "kind": a.kind }))
            .collect();
        out
    })
    .await
}

/// The git actions the desktop's titlebar offers for the workspace now (`LandView`), with their
/// labels, in its order.
fn git_actions(
    w: &Workspace,
    land: &WorkspaceLandState,
    prs: &[Pr],
    project: &Project,
    settings: &Settings,
) -> Vec<(&'static str, String)> {
    let blocked = setting_up(w) || create_failed(w);
    let settled = |p: &Pr| matches!(lifecycle(p), "merged" | "closed");
    let state = w.state.as_str();
    let hand = !w.is_main
        && w.host_pr_id.trim().is_empty()
        && state != "merged"
        && state != "pr_open"
        && !ws_run_active(Some(w));
    let on = (hand || w.is_main) && !blocked;
    let github = project.pr_on_github;
    let pr = pr_of(prs, &w.id).filter(|p| p.source == PrSource::GitHub);
    let pr_open = pr.is_some_and(|p| !settled(p))
        || (land.pr_source == "gh" && !land.pr_id.is_empty() && !pr.is_some_and(settled));
    let number = pr.map_or(land.pr_number, |p| p.number);
    let remote = !land.remote.is_empty();
    let commit = on && land.dirty && !land.unmerged;
    let update = if w.is_main {
        on && remote && (land.behind_base > 0 || land.unmerged)
    } else {
        on && !commit && (land.behind_base > 0 || land.unmerged)
    };
    let push =
        on && w.is_main && remote && land.ahead_base > 0 && land.behind_base == 0 && !land.unmerged;
    let merge = on
        && hand
        && !commit
        && !update
        && land.ahead_base > 0
        && !pr_open
        && !(github && remote && land.require_pr);
    let open_pr = github
        && !pr_open
        && !pr.is_some_and(|p| lifecycle(p) == "merged")
        && !w.is_main
        && !blocked
        && state != "merged"
        && !ws_run_active(Some(w))
        && (hand || pr_of(prs, &w.id).is_some() || !land.pr_id.is_empty());
    let clean = hand && on && github && pr_open && !land.dirty && !land.unmerged;
    let (ahead, behind) = (land.ahead_remote, land.behind_remote);
    let base = match w.base_branch.trim() {
        "" => "main",
        b => ["origin/", "upstream/"]
            .iter()
            .find_map(|p| b.strip_prefix(p).filter(|r| !r.is_empty()))
            .unwrap_or(b),
    };
    let merge_with = effective_merge_method(project, settings);
    let update_with = effective_update_base_method(project, settings);
    let update_label = match (update_with.as_str() == "rebase", w.is_main) {
        (true, true) => format!("Rebase onto {}", or_remote(&land.base)),
        (true, false) => format!("Rebase onto {base}"),
        (false, true) => format!("Update from {}", or_remote(&land.base)),
        (false, false) => format!("Update with {base}"),
    };
    let into = if remote && !land.base.is_empty() {
        format!("{} to {}", merge_with.label(), land.base)
    } else {
        format!("{} into {base}", merge_with.label())
    };
    let pr_label = |verb: &str| format!("{verb} {}", pr_name(number));
    [
        (commit, "commit", "Commit".to_string()),
        (update, "update", update_label),
        (push, "push", format!("Push to {}", or_remote(&land.remote))),
        (merge, "merge", into),
        (open_pr, "open-pr", "Open PR".to_string()),
        (clean && behind > 0, "pull-pr", pr_label("Pull from")),
        (
            clean && ahead > 0 && behind == 0,
            "push-pr",
            pr_label("Push to"),
        ),
        (
            clean && ahead > 0 && behind > 0,
            "force-push-pr",
            pr_label("Force push to"),
        ),
    ]
    .into_iter()
    .filter(|(show, ..)| *show)
    .map(|(_, action, label)| (action, label))
    .collect()
}

fn pr_name(number: i64) -> String {
    match number {
        0 => "the PR".into(),
        n => format!("PR #{n}"),
    }
}

fn or_remote(s: &str) -> &str {
    if s.is_empty() { "remote" } else { s }
}

/// Runs one of `git_actions` that needs no agent, if the workspace offers it now. Says what
/// happened, and `then` is a prompt action for the chat when a person or an agent must go on.
async fn git(s: &Services, id: &str, action: &str) -> Result<Value> {
    let (w, land, project, settings, working, offered) = git_state(s, id).await?;
    if working {
        return Err(CallError::new(
            ErrorCode::Denied,
            "wait until the agent finishes",
        ));
    }
    let Some((_, label)) = offered.into_iter().find(|(a, _)| *a == action) else {
        return Err(CallError::new(
            ErrorCode::Denied,
            "this is not offered for the workspace now",
        ));
    };
    let merge_with = effective_merge_method(&project, &settings);
    let update_with = effective_update_base_method(&project, &settings);
    let said = |note: String| json!({ "note": note });
    match action {
        "update" | "pull-pr" => {
            let res = match action {
                "pull-pr" => s.workspaces.pull_workspace_pr(id).await?,
                _ if w.is_main => {
                    s.workspaces
                        .update_working_copy_from_remote(id, update_with.as_str())
                        .await?
                }
                _ => {
                    s.workspaces
                        .update_workspace_with_base(id, update_with.as_str())
                        .await?
                }
            };
            let done = match action {
                "pull-pr" => format!("Pulled from {}", pr_name(land.pr_number)),
                _ => "Updated".into(),
            };
            Ok(updated(&res, done))
        }
        "merge" => match s.workspaces.merge_workspace(id, merge_with.as_str()).await {
            Ok(_) => Ok(said(label)),
            Err(e) => Ok(json!({
                "note": format!("Could not merge: {}", e.message),
                "failed": true,
                "then": format!("/fix-merge {}", e.message),
            })),
        },
        "push" => {
            s.workspaces.push_working_copy(id).await?;
            Ok(said(format!("Pushed to {}", or_remote(&land.remote))))
        }
        "push-pr" | "force-push-pr" => {
            let force = action == "force-push-pr";
            s.workspaces.open_workspace_pr(id, force).await?;
            let verb = if force { "Force-pushed" } else { "Pushed" };
            Ok(said(format!("{verb} to {}", pr_name(land.pr_number))))
        }
        _ => Err(bad("the agent does this: send its prompt action")),
    }
}

type GitState = (
    Workspace,
    WorkspaceLandState,
    Project,
    Settings,
    bool,
    Vec<(&'static str, String)>,
);

/// The workspace, its git state, project and settings, whether an agent works in it, and the
/// `git_actions` it offers now: none while an agent works.
async fn git_state(s: &Services, id: &str) -> Result<GitState> {
    let (w, land, prs, agents, settings) = tokio::try_join!(
        s.workspaces.get_workspace(id),
        s.workspaces.workspace_land_state(id),
        s.prs.list_prs(),
        s.agents.list_loop_agents(id),
        s.settings.get_settings(),
    )?;
    // Without the project, the Settings defaults decide, as on the desktop.
    let project = s
        .projects
        .get_project(&w.project_id)
        .await
        .unwrap_or_default();
    let working = agents.iter().any(working);
    let offered = if working {
        Vec::new()
    } else {
        git_actions(&w, &land, &prs, &project, &settings)
    };
    Ok((w, land, project, settings, working, offered))
}

fn updated(res: &UpdateWorkspaceResult, done: String) -> Value {
    match res.status.as_str() {
        UPDATE_WORKSPACE_CONFLICT => json!({
            "note": "Conflicts: the agent resolves them",
            "then": "/update",
        }),
        UPDATE_WORKSPACE_AUTOSTASH => json!({
            "note": "Updated, but uncommitted edits could not be reapplied: they are in git stash",
            "failed": true,
        }),
        UPDATE_WORKSPACE_NOOP => json!({ "note": "Already up to date" }),
        _ if res.pushed_pr != 0 => {
            let verb = if res.force_pushed {
                "force-pushed"
            } else {
                "pushed"
            };
            json!({ "note": format!("{done}, and {verb} to PR #{}", res.pushed_pr) })
        }
        _ => json!({ "note": done }),
    }
}

fn finding_json(f: &Finding) -> Value {
    json!({
        "severity": f.severity,
        "file": f.file,
        "line": f.line,
        "endLine": f.end_line,
        "text": clip(&f.message, 4096),
    })
}

fn workspace_json(w: &Workspace, tabs: &[WorkspaceChatTab], agents: &[Agent]) -> Value {
    json!({
        "id": w.id,
        "project": w.project_id,
        "title": title(w),
        "branch": w.branch,
        "base": w.base_branch,
        "main": w.is_main,
        "state": w.state,
        "ran": w.has_run(),
        "settingUp": setting_up(w),
        "error": w.last_error,
        "diff": w.diff,
        "at": w.last_activity_at,
        "plan": plan_of(w).map(plan_json),
        "tabs": tabs.iter().map(|t| json!({
            "code": t.code,
            "title": t.title,
            "mode": t.mode,
            "unseen": t.unseen,
            "running": busy(agents, &t.code),
            "walks": t.code == "MA" || t.loop_started,
        })).collect::<Vec<_>>(),
    })
}

/// Transcript rows `[start, end)` by item: the last `limit`, those before `before`, or those
/// from `from` on.
async fn chat(
    s: &Services,
    ws: &str,
    code: &str,
    before: Option<usize>,
    from: Option<usize>,
    limit: usize,
) -> Result<Value> {
    let (items, root, agents, running, pick, terms) = if ws.is_empty() {
        let (items, tabs, chosen) = tokio::try_join!(
            transcript(s, ws, code),
            s.briefing.list_app_chats(),
            s.briefing.app_chat_selection(code),
        )?;
        let running = tabs.iter().any(|t| t.code == code && t.running);
        let pick = json!({ "mode": "ask", "model": chosen.model, "flags": chosen.flags });
        (items, String::new(), Vec::new(), running, pick, Vec::new())
    } else {
        let (items, agents, w, chosen, tabs, terms) = tokio::try_join!(
            transcript(s, ws, code),
            s.agents.list_loop_agents(ws),
            s.workspaces.get_workspace(ws),
            s.workspaces.workspace_chat_selection(ws, code),
            s.workspaces.list_workspace_chats(ws),
            async { Ok(s.terminal.list_terminals(ws).await.unwrap_or_default()) },
        )?;
        let pick = pick_json(&chosen, tabs.iter().find(|t| t.code == code), &w);
        let running = busy(&agents, code);
        (items, w.worktree_path, agents, running, pick, terms)
    };
    // The running background processes this chat started, as the desktop's status row names them.
    let background: Vec<Value> = terms
        .iter()
        .filter(|t| t.background && !t.exited && t.started_by == code)
        .map(|t| json!({ "id": t.id, "title": t.title }))
        .collect();
    let context = from_chat_items(&items).map(|u| {
        let (used, limit) = (u.used_tokens(), u.context_window);
        json!({
            "used": used,
            "limit": limit,
            "tokens": format!("{}/{}", format_tokens(used), format_tokens(limit)),
            "compacted": u.compacted,
        })
    });
    // The last user message may be pages above a long turn's end.
    let since = items
        .iter()
        .rev()
        .filter(|i| i.role == "user")
        .find_map(|i| row(i, &root, &mut std::iter::empty()).filter(|r| r["k"] == "user"))
        .map(|r| r["ts"].clone());
    let total = items.len();
    let end = before.unwrap_or(total).min(total);
    let start = match from {
        Some(from) => from.min(end).max(end.saturating_sub(MAX_ROWS)),
        None => end.saturating_sub(limit),
    };
    let order = shown(&items, start, end);
    // A specialist's dispatch is one row holding its own.
    let texts = order
        .iter()
        .flat_map(|&i| {
            let i = &items[i];
            std::iter::once(i).chain(if i.kind == "agent" {
                &i.children[..]
            } else {
                &[]
            })
        })
        .filter_map(reply)
        .collect();
    let mut html = render(texts).await.into_iter();
    let rows: Vec<Value> = order
        .into_iter()
        .filter_map(|i| {
            let mut row = row(&items[i], &root, &mut html)?;
            if row["k"] == "turn" && ws.is_empty() {
                // Ask Recur changes no files and cannot fork or reset.
                row["id"] = Value::Null;
                row["files"] = Value::Null;
            } else if row["k"] == "turn" {
                row["findings"] = filed(&items[..i], &root).into();
            }
            if row["k"] == "agent" {
                let code = &items[i].description;
                let later = items[i + 1..]
                    .iter()
                    .any(|n| n.kind == "agent" && &n.description == code);
                row["live"] = json!(!later && busy(&agents, code));
            }
            row["i"] = json!(i);
            Some(row)
        })
        .collect();
    Ok(json!({
        "start": start,
        "total": total,
        "rows": rows,
        "running": running,
        "since": since,
        "background": background,
        "wakeup": wakeup(&items, chrono::Utc::now().timestamp_millis()),
        "context": context,
        "pick": pick,
    }))
}

/// Ask Recur's tabs, as a workspace with no id, so the chat screen shows them.
async fn ask_recur(s: &Services) -> Result<Value> {
    let tabs = s.briefing.list_app_chats().await?;
    Ok(json!({
        "id": "",
        "title": "Ask Recur",
        "tabs": tabs.iter().map(|t| json!({
            "code": t.code,
            "title": t.title,
            "mode": t.mode,
            "unseen": t.unseen,
            "running": t.running,
        })).collect::<Vec<_>>(),
    }))
}

/// The chat's pending schedule_wakeup (due unix ms, reason) until its notice arrives, as the
/// desktop counts down to it (`pending_wakeup`).
fn wakeup(items: &[ChatItem], now: i64) -> Option<Value> {
    for i in items.iter().rev() {
        let note = i.role == "user"
            && i.text
                .strip_prefix(HIDDEN)
                .is_some_and(|t| t.trim_start().starts_with(WAKEUP_NOTICE_PREFIX));
        if note {
            return None;
        }
        if i.kind == "tool"
            && i.tool.ends_with("schedule_wakeup")
            && !i.result_pending
            && !i.result_error
        {
            let at = wakeup_due(&i.result)?.timestamp_millis();
            let input: Value = serde_json::from_str(&i.input).unwrap_or(Value::Null);
            let reason = input["reason"].as_str().unwrap_or("").trim();
            return (at > now).then(|| json!({ "at": at, "reason": clip(reason, 240) }));
        }
    }
    None
}

/// The output of a background process an agent started in the workspace. Other terminals are
/// the user's own and stay off the phone.
async fn terminal(s: &Services, ws: &str, id: &str) -> Result<Value> {
    let list = s.terminal.list_terminals(ws).await?;
    let t = list
        .iter()
        .find(|t| t.id == id && t.background && !t.started_by.is_empty())
        .ok_or_else(|| CallError::new(ErrorCode::Service, "this process is gone"))?;
    let text = s.terminal.read_terminal(id, 0).await?;
    let tail = &text[text.floor_char_boundary(text.len().saturating_sub(MAX_OUTPUT))..];
    Ok(json!({ "title": t.title, "text": tail, "exited": t.exited, "code": t.exit_code }))
}

/// A chat's transcript as the desktop shows it: a workflow's chat interleaves its specialists'
/// turns and the workflow's milestones (`merge_loop_cockpit`); any other, its child workspaces' cards.
async fn transcript(s: &Services, ws: &str, code: &str) -> recur_services::Result<Vec<ChatItem>> {
    if ws.is_empty() {
        return s.briefing.app_chat_items(code).await;
    }
    let (items, tabs, mut facts) = tokio::try_join!(
        s.workspaces.workspace_chat_items(ws, code),
        s.workspaces.list_workspace_chats(ws),
        s.workspaces.workspace_facts(ws),
    )?;
    if code != "MA" && !tabs.iter().any(|t| t.code == code && t.loop_started) {
        facts.retain(|f| f.card == FEED_CARD_FAN_OUT);
        return Ok(cockpit(items, Vec::new(), facts, code));
    }
    let sessions = s.workspaces.workspace_sessions(ws, code, "").await?;
    Ok(cockpit(items, sessions, facts, code))
}

fn cockpit(
    items: Vec<ChatItem>,
    sessions: Vec<SessionView>,
    facts: Vec<FeedItem>,
    code: &str,
) -> Vec<ChatItem> {
    let mut extras: Vec<(i64, Vec<ChatItem>)> = Vec::new();
    for s in sessions {
        let name = if s.name.is_empty() {
            specialist_name(&s.code)
        } else {
            s.name
        };
        // Each prompt the workflow sent starts a turn; the prompt itself is not the human's.
        for turn in s.items.unwrap_or_default().split(|i| i.role == "user") {
            let turn: Vec<ChatItem> = turn.iter().filter(|i| i.kind != "turn").cloned().collect();
            let ts = turn
                .iter()
                .map(|i| i.ts)
                .find(|&t| t > 0)
                .unwrap_or(s.created_at);
            if turn.is_empty() {
                continue;
            }
            let head = ChatItem {
                role: "assistant".into(),
                kind: "agent".into(),
                text: name.clone(),
                description: s.code.clone(),
                ts,
                children: turn,
                ..ChatItem::default()
            };
            extras.push((ts, vec![head]));
        }
    }
    let owned = |chat: &str| chat == code || chat.is_empty() && (code == "PA" || code == "MA");
    for f in facts {
        if owned(&f.chat_code) && !is_phase_kickoff_fact(&f.text) {
            let fanout = f.card == FEED_CARD_FAN_OUT;
            let fact = ChatItem {
                role: "assistant".into(),
                kind: if fanout { "fanout" } else { "fact" }.into(),
                text: f.text,
                input: if fanout { f.data } else { String::new() },
                ts: f.ts,
                ..ChatItem::default()
            };
            extras.push((f.ts, vec![fact]));
        }
    }
    extras.sort_by_key(|e| e.0);
    let first_user = items.iter().position(|i| i.role == "user");
    let mut extras = extras.into_iter().peekable();
    let mut out = Vec::new();
    for (n, item) in items.into_iter().enumerate() {
        // The goal leads; an unstamped row is the live tail.
        if Some(n) != first_user && item.ts > 0 {
            while let Some((_, e)) = extras.next_if(|e| e.0 > 0 && e.0 < item.ts) {
                out.extend(e);
            }
        }
        out.push(item);
    }
    out.extend(extras.flat_map(|e| e.1));
    out
}

/// A chat's own choices; an empty workflow or policy is the machine's default.
fn pick_json(c: &WorkspaceChatSelection, tab: Option<&WorkspaceChatTab>, w: &Workspace) -> Value {
    let own = |tab: &str, ws: &str| {
        if tab.trim().is_empty() {
            ws.trim()
        } else {
            tab.trim()
        }
        .to_owned()
    };
    let (workflow, policy) = match tab {
        Some(t) => (own(&t.loop_id, &w.loop_id), own(&t.policy_id, &w.policy_id)),
        None => (own("", &w.loop_id), own("", &w.policy_id)),
    };
    json!({
        "mode": c.mode, "model": c.model, "flags": c.flags, "simplify": c.simplify,
        "workflow": workflow, "policy": policy,
    })
}

/// The findings the last turn of `items` filed.
fn filed(items: &[ChatItem], root: &str) -> Vec<Value> {
    let turn = items
        .iter()
        .rposition(|i| i.role == "user" || i.kind == "turn")
        .map_or(0, |at| at + 1);
    items[turn..]
        .iter()
        .filter(|i| i.kind == "tool")
        .filter_map(|i| Step::new(i, root).finding())
        .take(MAX_FINDINGS)
        .collect()
}

/// A stored row as the desktop reads it (`map_chat_items`); tools and a workflow's rows are
/// read as they are.
fn msg(i: &ChatItem) -> Option<AgentMsg> {
    match i.kind.as_str() {
        "tool" | "agent" | "fact" | "fanout" => None,
        _ => map_chat_items(std::slice::from_ref(i)).pop(),
    }
}

/// The items of `[start, end)` in the order the desktop shows them (`collapse_agent_error_dupes`):
/// an error drops the provider's echo of it and a repeat of the error before it, and goes ahead
/// of its turn's footer. Two items either side of the window catch a pair split across pages.
fn shown(items: &[ChatItem], start: usize, end: usize) -> Vec<usize> {
    let same = |a: &AgentMsg, b: &AgentMsg| {
        agent_error_detail(&a.body).to_lowercase() == agent_error_detail(&b.body).to_lowercase()
    };
    let mut out: Vec<(usize, Option<AgentMsg>)> = Vec::new();
    let from = start.saturating_sub(2);
    for (n, i) in items.iter().enumerate().take(end + 2).skip(from) {
        let m = msg(i);
        if m.is_none() && !matches!(i.kind.as_str(), "tool" | "agent" | "fact" | "fanout") {
            continue;
        }
        let Some(err) = m.as_ref().filter(|m| m.error) else {
            out.push((n, m));
            continue;
        };
        let footer = matches!(out.last(), Some((_, Some(l))) if l.turn_end);
        let footer = footer.then(|| out.pop()).flatten();
        if let Some((_, Some(last))) = out.last() {
            if last.error && same(last, err) {
                out.extend(footer);
                continue;
            }
            if !(last.me || last.thinking || last.turn_end || last.error || last.body.is_empty())
                && same(last, err)
            {
                out.pop();
            }
        }
        out.push((n, m));
        out.extend(footer);
    }
    out.into_iter()
        .map(|(n, _)| n)
        .filter(|n| (start..end).contains(n))
        .collect()
}

/// The markdown of an agent's reply.
fn reply(i: &ChatItem) -> Option<String> {
    msg(i)
        .filter(|m| {
            !(m.me
                || m.note
                || m.stopped
                || m.error
                || m.thinking
                || m.compact
                || m.fallback
                || m.turn_end
                || m.body.trim().is_empty())
        })
        .map(|m| m.body)
}

fn row(i: &ChatItem, root: &str, html: &mut impl Iterator<Item = String>) -> Option<Value> {
    match i.kind.as_str() {
        "tool" => {
            let step = Step::new(i, root);
            return (!step.launches_subagent()).then(|| step.row());
        }
        "agent" => {
            return Some(json!({
                "k": "agent",
                "name": i.text,
                "mode": specialist_mode(&i.description),
                "rows": i.children.iter().filter_map(|c| row(c, root, html)).collect::<Vec<_>>(),
            }));
        }
        "fact" => {
            return Some(json!({ "k": "fact", "html": markdown::sanitize(&i.text), "ts": i.ts }));
        }
        "fanout" => {
            return Some(json!({
                "k": "fanout",
                "wave": serde_json::from_str::<Value>(&i.input).ok().filter(|w| w["children"].is_array()),
                "html": markdown::sanitize(&i.text),
                "ts": i.ts,
            }));
        }
        _ => {}
    }
    let m = msg(i)?;
    Some(if m.me {
        let text = without_markers(&m.body);
        if text.trim_matches(['\u{2060}', ' ', '\n']).is_empty() && i.attachments.is_empty() {
            return None;
        }
        let images: Vec<_> = i
            .attachments
            .iter()
            .map(|a| json!({ "file": a.url.rsplit('/').next(), "name": a.name }))
            .collect();
        json!({ "k": "user", "text": text.trim(), "images": images, "ts": i.ts })
    } else if m.note {
        json!({ "k": "note", "label": m.note_label, "text": m.body })
    } else if m.stopped {
        json!({ "k": "stopped", "text": m.body })
    } else if m.error {
        let (title, detail) = (agent_error_title(&m.body), agent_error_detail(&m.body));
        json!({ "k": "error", "title": title, "text": if detail == title { "" } else { &detail } })
    } else if m.thinking {
        json!({ "k": "think", "text": clip(m.body.trim(), MAX_THINKING), "tokens": m.tokens })
    } else if m.compact {
        let was = (m.tokens > 0).then(|| format!("was {}", format_tokens(m.tokens)));
        json!({ "k": "compact", "label": "Context compacted", "meta": was })
    } else if m.fallback {
        let to = if m.body.is_empty() {
            "another model"
        } else {
            &m.body
        };
        let from = (!m.description.is_empty()).then(|| format!("from {}", m.description));
        json!({ "k": "fallback", "label": format!("Fell back to {to}"), "meta": from })
    } else if m.turn_end {
        json!({ "k": "turn", "ms": i.duration_ms, "id": i.message_id, "files": i.checkpoint })
    } else if m.body.trim().is_empty() {
        return None;
    } else {
        json!({ "k": "text", "html": html.next().unwrap_or_default(), "ts": i.ts })
    })
}

/// The text without its `⟦attachment:id⟧` markers.
fn without_markers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((head, tail)) = rest.split_once("⟦attachment:") {
        out.push_str(head);
        match tail.split_once('⟧') {
            Some((_, after)) => rest = after,
            None => return out,
        }
    }
    out + rest
}

async fn step(s: &Services, args: &Args) -> Result<Value> {
    let ws = args.str("workspace_id");
    let items = transcript(s, ws, args.str("code")).await?;
    let root = match ws {
        "" => String::new(),
        ws => s.workspaces.get_workspace(ws).await?.worktree_path,
    };
    let id = args.str("tool_id").to_owned();
    blocking(move || {
        (!id.is_empty())
            .then(|| steps::find(&items, &id))
            .flatten()
            .map(|i| Step::new(i, &root).detail())
    })
    .await?
    .ok_or_else(|| CallError::new(ErrorCode::Service, "this step is gone"))
}

/// The catalog's entry for `model`.
async fn offered(s: &Services, machine: &str, model: &str) -> Result<ModelChoice> {
    let groups = match machine {
        "" => s.settings.list_model_catalog().await?,
        key => s
            .machines
            .known(key)
            .map(|k| k.models.clone())
            .unwrap_or_default(),
    };
    groups
        .into_iter()
        .flat_map(|g| g.models)
        .find(|m| m.model_ref == model)
        .ok_or_else(|| bad("that machine does not offer this model"))
}

fn bad(e: &str) -> CallError {
    CallError::new(ErrorCode::BadArgs, e)
}

/// `model`'s flags: what `wanted` has for it, else what `chosen` has, else its defaults. A wanted
/// flag the model does not have is dropped; a value it does not offer is refused.
fn flags(model: &ModelChoice, chosen: &Flags, wanted: &Flags) -> Result<Flags> {
    let mut flags = Flags::new();
    for d in &model.flags {
        let offers = |v: &&String| d.options.iter().any(|o| &o.value == *v);
        let asked = wanted.get(&d.id);
        if asked.is_some_and(|v| !offers(&v)) {
            return Err(bad(&format!(
                "this model does not offer that {}",
                d.label.to_lowercase()
            )));
        }
        let value = match asked.or(chosen.get(&d.id).filter(offers)) {
            Some(v) => v,
            None => d.default_value(),
        };
        if !value.is_empty() {
            flags.insert(d.id.clone(), value.to_owned());
        }
    }
    Ok(flags)
}

/// The prompt actions of a workspace's machine that Settings leaves on.
async fn prompts(s: &Services, ws: &str) -> Result<Vec<PromptActionInfo>> {
    let (settings, list) = match s.machines.place(ws) {
        None => tokio::try_join!(s.settings.get_settings(), s.bundle.list_prompt_actions())?,
        Some(key) => {
            let known = s.machines.known(&key);
            let known = known.ok_or_else(|| bad("that machine has not said what it offers yet"))?;
            (known.settings.clone(), known.prompts.clone())
        }
    };
    Ok(list
        .into_iter()
        .filter(|p| prompt_enabled(&settings, &p.id))
        .collect())
}

/// The arg chips the desktop's `/` menu shows (`prompt_arg_specs`): the args' names, else "args".
fn slots(p: &PromptActionInfo) -> Vec<&str> {
    let named: Vec<&str> = p
        .args
        .iter()
        .map(|a| a.name.as_str())
        .filter(|n| !n.is_empty())
        .collect();
    match named.is_empty() && p.takes_args {
        true => vec!["args"],
        false => named,
    }
}

/// The composer's `/` menu: prompt actions, then the skills a person may invoke.
async fn commands(s: &Services, ws: &str) -> Result<Value> {
    let w = s.workspaces.get_workspace(ws).await?;
    let (prompts, skills) = tokio::try_join!(prompts(s, ws), async {
        Ok(s.code.list_all_skills(&w.project_id, ws).await?)
    })?;
    Ok(json!({
        "prompts": prompts.iter().map(|p| json!({
            "slash": p.slash,
            "name": p.name,
            "description": p.description,
            "complete": p.has_complete,
            "workflow": p.mode == CHAT_MODE_LOOP,
            // An action with a mode runs in the chat `route` picks, which may be another.
            "routes": !p.mode.is_empty(),
            "slots": slots(p),
        })).collect::<Vec<_>>(),
        "skills": skills.iter().filter(|k| k.user_invocable).map(|k| json!({
            "name": k.name,
            "description": k.description,
            "scope": k.scope,
        })).collect::<Vec<_>>(),
    }))
}

/// What a prompt action's complete script suggests for the args typed after it.
async fn complete(s: &Services, args: &Args) -> Result<Value> {
    let ws = args.str("workspace_id");
    let list = prompts(s, ws).await?;
    let p = list
        .iter()
        .find(|p| p.slash == args.str("slash") && p.has_complete)
        .ok_or_else(|| bad("no such prompt action completes its args"))?;
    // simplify: the args complete as the first slot's value, as every shipped action has one
    // slot; several would need the slot the caret is in (`prompt_args_query_at`).
    let req = PromptCompleteRequestDto {
        args: args.str("args").trim().to_owned(),
        workspace_id: ws.to_owned(),
        ..Default::default()
    };
    let res = s.bundle.run_prompt_complete(&p.id, &req).await?;
    Ok(json!({
        "hits": res.hits.unwrap_or_default().iter().take(MAX_HITS).map(|h| json!({
            "insert": if h.insert.is_empty() { &h.label } else { &h.insert },
            "label": h.label,
            "detail": h.detail,
            "badge": h.badge,
            // Settings are out of a phone's reach, so such a hit only says what is missing.
            "inert": !h.action.is_empty(),
        })).collect::<Vec<_>>(),
        "message": res.message,
    }))
}

/// The chat a prompt action runs in, its mode, and whether the chat is new: as on the desktop, an
/// idle chat in the action's mode (and group), else a new one. `None` keeps the chat it was typed
/// in.
async fn route(
    s: &Services,
    ws: &str,
    code: &str,
    text: &str,
    tabs: &[WorkspaceChatTab],
) -> Result<Option<(String, String, bool)>> {
    let Some((slash, args)) = parse_committed_prompt_line(text) else {
        return Ok(None);
    };
    let list = prompts(s, ws).await?;
    // As in the engine, text after an action that takes no args is a plain message.
    let Some(p) = list
        .iter()
        .find(|p| p.slash == slash && (args.is_empty() || p.takes_args || !p.args.is_empty()))
    else {
        return Ok(None);
    };
    if p.mode.is_empty() {
        return Ok(None);
    }
    let agents = s.agents.list_loop_agents(ws).await?;
    let group = p.tab_group.trim();
    let pick = pick_prompt_tab(&PromptTabQuery {
        tabs,
        active_code: code,
        mode: &p.mode,
        group,
        is_busy: &|c| busy(&agents, c),
        tab_mode: &|t| normalize_chat_mode(&t.mode).to_owned(),
        started: Some(&|t| chat_has_started(Some(&t.title), None)),
        drafted: None,
        // A chat that ran a workflow talks to its conductor, so it cannot start another.
        conductor_locked: Some(&|c| tabs.iter().any(|t| t.code == c && t.loop_started)),
    });
    let opened = pick == PromptTabPick::Create;
    let target = match pick {
        PromptTabPick::Current => code.to_owned(),
        PromptTabPick::Select(c) => c,
        PromptTabPick::Create => s.workspaces.create_workspace_chat(ws).await?.code,
    };
    if !group.is_empty() {
        s.workspaces
            .remember_workspace_chat_prompt_group(ws, &target, group)
            .await?;
    }
    Ok(Some((target, p.mode.clone(), opened)))
}

/// The asset fetch percent-decodes and splits on `?`, so only plain names make a URL.
fn plain(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('.')
        && s.chars().all(|c| c.is_alphanumeric() || "-_.".contains(c))
}

/// An image a user message carries, as a `data:` URL.
async fn image(s: &Services, ws: &str, file: &str) -> Result<Value> {
    let ws = match ws {
        "" => APP_CHAT_ATTACHMENTS_ID,
        ws => ws,
    };
    if !plain(ws) || !plain(file) {
        return Err(bad("no such image"));
    }
    let a = s
        .assets
        .fetch_asset(&format!("/workspaces/{ws}/attachments/{file}"))
        .await
        .map_err(|e| CallError::new(ErrorCode::Service, e.message))?;
    if !a.content_type.starts_with("image/") {
        return Err(bad("no such image"));
    }
    Ok(json!(format!(
        "data:{};base64,{}",
        a.content_type,
        STANDARD.encode(&a.body)
    )))
}

/// An artifact the way a phone can show it: an image, rendered Markdown, or text. Its path is
/// the host's, never the phone's.
async fn artifact(s: &Services, ws: &str, id: &str) -> Result<Value> {
    let list = s.artifacts.list_artifacts(ws).await?;
    let a = list
        .iter()
        .find(|a| a.id == id)
        .ok_or_else(|| bad("no such artifact"))?;
    // The stored path comes from the owning machine's disk: only this workspace's artifacts.
    let file = a
        .path
        .trim_start_matches('/')
        .strip_prefix(&format!("workspaces/{ws}/artifacts/"))
        .filter(|f| plain(ws) && plain(f))
        .ok_or_else(|| bad("no such artifact"))?;
    let body = s
        .assets
        .fetch_asset(&format!("/workspaces/{ws}/artifacts/{file}"))
        .await
        .map_err(|e| CallError::new(ErrorCode::Service, e.message))?
        .body;
    // HTML travels as text for the sandbox. Only sanitized Markdown goes into the page.
    let mime = match a.kind {
        ArtifactKind::Png => "image/png",
        ArtifactKind::Jpeg => "image/jpeg",
        ArtifactKind::Svg => "image/svg+xml",
        _ => "",
    };
    if !mime.is_empty() {
        let url = format!("data:{mime};base64,{}", STANDARD.encode(&body));
        return Ok(json!({ "image": url }));
    }
    let text = String::from_utf8_lossy(&body).into_owned();
    if a.kind == ArtifactKind::Md {
        return Ok(json!({ "html": render(vec![text]).await.pop() }));
    }
    Ok(json!({ "text": text }))
}

async fn send(s: &Services, args: &mut Args) -> Result<Value> {
    let images: Vec<ChatAttachment> = args.take::<Option<_>>("images")?.unwrap_or_default();
    let wanted: Flags = args.take::<Option<_>>("flags")?.unwrap_or_default();
    let (ws, code, text) = (args.str("workspace_id"), args.str("code"), args.str("text"));
    if text.trim().is_empty() && images.is_empty() {
        return Err(CallError::new(ErrorCode::BadArgs, "the message is empty"));
    }
    if ws.is_empty() {
        return send_app(s, code, text, args.str("model"), &wanted, &images).await;
    }
    let tabs = s.workspaces.list_workspace_chats(ws).await?;
    // The engine sends what it does not know to the first chat, whose mode was not looked at.
    if !tabs.iter().any(|t| t.code == code) {
        return Err(CallError::new(ErrorCode::Service, "this chat is gone"));
    }
    let routed = route(s, ws, code, text, &tabs).await?;
    let code = routed.as_ref().map_or(code, |r| r.0.as_str());
    let here = code == args.str("code");
    let chosen = s.workspaces.workspace_chat_selection(ws, code).await?;
    let walks = code == "MA" || tabs.iter().any(|t| t.code == code && t.loop_started);
    let (mode, model, wanted) = match &routed {
        // The phone's choices were for the chat it typed in.
        Some((_, mode, _)) if !here => (mode.as_str(), "", Flags::new()),
        Some((_, mode, _)) => (mode.as_str(), args.str("model"), wanted),
        None => (args.str("mode"), args.str("model"), wanted),
    };
    let autopilot = mode == CHAT_MODE_LOOP;
    if !mode.is_empty()
        && !(routed.is_some() && autopilot)
        && (walks || !(autopilot || MODES.contains(&mode)))
    {
        return Err(bad("a phone may not choose this mode here"));
    }
    let (workflow, policy) = (args.str("workflow"), args.str("policy"));
    if here && !walks && (!workflow.is_empty() || !policy.is_empty()) {
        let place = s.machines.place(ws).unwrap_or_default();
        let (_, _, loops, policies) = offers(s, &place).await?;
        if !workflow.is_empty() && !loops.iter().any(|l| l.id == workflow) {
            return Err(bad("that machine does not offer this workflow"));
        }
        if !policy.is_empty() && !policies.iter().any(|p| p.id == policy) {
            return Err(bad("that machine does not offer this policy"));
        }
        let tab = tabs.iter().find(|t| t.code == code);
        let mine = |chosen: &str, own: Option<&String>| match chosen {
            "" => own.cloned().unwrap_or_default(),
            c => c.to_owned(),
        };
        s.workspaces
            .remember_chat_loop_policy(
                ws,
                code,
                &mine(workflow, tab.map(|t| &t.loop_id)),
                &mine(policy, tab.map(|t| &t.policy_id)),
            )
            .await?;
    }
    let mut pick = (chosen.model.clone(), chosen.flags.clone());
    if !model.is_empty() || !wanted.is_empty() {
        let place = s.machines.place(ws).unwrap_or_default();
        let m = offered(
            s,
            &place,
            if model.is_empty() {
                &chosen.model
            } else {
                model
            },
        )
        .await?;
        pick = (m.model_ref.clone(), flags(&m, &chosen.flags, &wanted)?);
    }
    // A pair chat's session may not exist yet; only the selection creates it, as on the desktop.
    match args.0.get("simplify").and_then(Value::as_bool) {
        Some(on) if code == "MA" => {
            s.workspaces
                .remember_workspace_chat_simplify(ws, code, on)
                .await?
        }
        Some(on) => {
            // The engine drops a selection with no model and no mode; "" already means agent.
            let mode = [mode, &chosen.mode, CHAT_MODE_AGENT]
                .into_iter()
                .find(|m| !m.is_empty())
                .unwrap_or_default();
            s.workspaces
                .remember_workspace_chat_selection(ws, code, &pick.0, &pick.1, mode, Some(on))
                .await?
        }
        None => {}
    }
    let opened = routed.as_ref().is_some_and(|r| r.2);
    let (s2, ws2, code2, text2, mode2) = (
        s.clone(),
        ws.to_owned(),
        code.to_owned(),
        text.to_owned(),
        mode.to_owned(),
    );
    // The note, and whether the chat it opened is gone again.
    let sending = async move {
        let (s, ws, code) = (&s2, ws2.as_str(), code2.as_str());
        let reply = s
            .workspaces
            .send_workspace_message(
                ws, code, &text2, &pick.0, &pick.1, &images, &mode2, "", false,
            )
            .await;
        // The send ends with the turn, so a chat it opened that is still empty ran nothing: the
        // desktop leaves no chat then, and neither does a phone.
        let gone = opened
            && (reply.is_err()
                || s.workspaces
                    .workspace_chat_items(ws, code)
                    .await?
                    .is_empty());
        if gone {
            s.workspaces.close_workspace_chat(ws, code).await?;
        }
        let reply = reply?;
        let reply = reply.trim();
        let note = if reply.is_empty() || reply == INJECTED {
            Value::Null
        } else {
            said_elsewhere(&s.workspaces.workspace_chat_items(ws, code).await?, reply)
        };
        Ok::<_, CallError>((note, gone))
    };
    let answer = |(note, gone): (Value, bool)| match routed.is_some() && !gone {
        true => json!({ "code": code, "note": note }),
        false => note,
    };
    if here {
        return Ok(answer(sending.await?));
    }
    // As the desktop switches to the chat an action runs in, the phone follows it there once its
    // turn begins; an action that ends sooner (a script that failed or sent nothing) answers whole.
    let before = s.workspaces.workspace_chat_items(ws, code).await?.len();
    let mut task = tokio::spawn(sending);
    let mut tick = tokio::time::interval(STARTED_POLL);
    loop {
        tokio::select! {
            biased;
            done = &mut task => {
                let done = done.map_err(|e| CallError::new(ErrorCode::Service, e.to_string()))?;
                return Ok(answer(done?));
            }
            _ = tick.tick() => {
                if s.workspaces.workspace_chat_items(ws, code).await?.len() > before {
                    return Ok(json!({ "code": code, "note": Value::Null }));
                }
            }
        }
    }
}

/// A message to an Ask Recur tab, in a model and effort the catalog offers, else the tab's own.
async fn send_app(
    s: &Services,
    code: &str,
    text: &str,
    model: &str,
    wanted: &Flags,
    images: &[ChatAttachment],
) -> Result<Value> {
    if !s
        .briefing
        .list_app_chats()
        .await?
        .iter()
        .any(|t| t.code == code)
    {
        return Err(CallError::new(ErrorCode::Service, "this chat is gone"));
    }
    let chosen = s.briefing.app_chat_selection(code).await?;
    let mut pick = (chosen.model.clone(), chosen.flags.clone());
    if !model.is_empty() || !wanted.is_empty() {
        let model = if model.is_empty() {
            &chosen.model
        } else {
            model
        };
        let m = offered(s, "", model).await?;
        pick = (m.model_ref.clone(), flags(&m, &chosen.flags, wanted)?);
    }
    let reply = s
        .briefing
        .send_app_message(code, text, &pick.0, &pick.1, "", images)
        .await?;
    let reply = reply.trim();
    if reply.is_empty() {
        return Ok(Value::Null);
    }
    Ok(said_elsewhere(
        &s.briefing.app_chat_items(code).await?,
        reply,
    ))
}

/// A reply that is not in the transcript is the engine saying why no turn ran.
fn said_elsewhere(items: &[ChatItem], reply: &str) -> Value {
    let said = items
        .iter()
        .rev()
        .find(|i| i.role == "assistant" && i.kind == "text")
        .is_some_and(|i| i.text.trim().ends_with(reply) || reply.ends_with(i.text.trim()));
    if said {
        Value::Null
    } else {
        json!(clip(reply, MAX_THINKING))
    }
}

async fn create(s: &Services, args: &mut Args) -> Result<Value> {
    let images: Vec<ChatAttachment> = args.take::<Option<_>>("images")?.unwrap_or_default();
    let wanted: Flags = args.take::<Option<_>>("flags")?.unwrap_or_default();
    let (mode, model, prompt) = (args.str("mode"), args.str("model"), args.str("prompt"));
    let simplify = args.0.get("simplify").and_then(Value::as_bool);
    if !MODES.contains(&mode) {
        return Err(bad(
            "a phone may create Agent, Ask, Plan and Review workspaces",
        ));
    }
    if prompt.trim().is_empty() {
        return Err(bad("the message is empty"));
    }
    // Without a choice, where the project's row is.
    let project = args.str("project_id");
    let chosen_place = args.0.get("machine").and_then(Value::as_str);
    let place = match chosen_place {
        Some(key) => key.to_owned(),
        None => s.machines.place(project).unwrap_or_default(),
    };
    let profile = sandbox_of(&place).map(|(a, b)| (a.to_owned(), b.to_owned()));
    let place = match profile {
        // As the project's own machine has it.
        Some(_) => s.machines.place(project).unwrap_or_default(),
        None => place,
    };
    let mut chosen = Flags::new();
    if !model.is_empty() {
        let model = offered(s, &place, model).await?;
        chosen = flags(&model, &Flags::new(), &wanted)?;
    }
    if let Some((provider, profile)) = profile {
        let start = SandboxStart {
            provider,
            profile,
            start: WorkspaceStart {
                project_id: project.to_owned(),
                base_branch: args.str("base_branch").to_owned(),
                mode: mode.to_owned(),
                model: model.to_owned(),
                flags: chosen,
                simplify,
                text: prompt.to_owned(),
                attachments: images,
                ..WorkspaceStart::default()
            },
            ..SandboxStart::default()
        };
        let id = s.manager.start_sandbox(&start).await?;
        return Ok(json!({ "id": id, "code": "PA" }));
    }
    let mut project = project.to_owned();
    if chosen_place.is_some()
        && let Err(e) = s.at(&place, &project)
    {
        if e.kind != ErrorKind::NotThere {
            return Err(e.into());
        }
        project = s.manager.ensure_project(&place, &project).await?;
    }
    let there = match chosen_place {
        Some(_) => s.at(&place, &project)?,
        None => s.clone(),
    };
    let w = there
        .workspaces
        .create_workspace(&project, "", args.str("base_branch"), mode, "", "", None)
        .await?;
    const CODE: &str = "PA";
    // Lists to create PA, which the remember needs.
    let _ = s.workspaces.list_workspace_chats(&w.id).await;
    let _ = s
        .workspaces
        .remember_workspace_chat_selection(&w.id, CODE, model, &chosen, mode, simplify)
        .await;
    let _ = s
        .workspaces
        .apply_provisional_chat_titles(&w.id, CODE, prompt)
        .await;
    // simplify: a host restart during setup loses the message, as it does one the desktop holds.
    let (s, id) = (s.clone(), w.id.clone());
    let (mode, model, prompt) = (mode.to_owned(), model.to_owned(), prompt.to_owned());
    tokio::spawn(async move {
        if !tokio::time::timeout(SETUP_TIMEOUT, ready(&s, &id))
            .await
            .unwrap_or(false)
        {
            return;
        }
        let sent = s
            .workspaces
            .send_workspace_message(
                &id, CODE, &prompt, &model, &chosen, &images, &mode, "", false,
            )
            .await;
        if let Err(e) = sent {
            tracing::warn!("remote: the first message to {id}: {e}");
        }
    });
    Ok(json!({ "id": w.id, "code": CODE }))
}

/// Waits for the worktree; false when there will be none.
async fn ready(s: &Services, id: &str) -> bool {
    let mut events = s.subscribe();
    loop {
        match s.workspaces.get_workspace(id).await {
            Ok(w) if !setting_up(&w) => return !create_failed(&w),
            Ok(_) => {}
            Err(_) => return false,
        }
        let changed = async {
            while let Some(ev) = events.recv().await {
                if matches!(&ev, AppEvent::WorkspaceUpdated(u) if u.workspace_id == id) {
                    return;
                }
            }
        };
        let _ = tokio::time::timeout(SETUP_POLL, changed).await;
    }
}

fn pr_json(p: &Pr) -> Value {
    json!({
        "id": p.id,
        "project": p.project_id,
        "workspace": p.workspace_id,
        "number": p.number,
        "github": p.source == PrSource::GitHub,
        // The one address the page opens elsewhere.
        "url": (p.source == PrSource::GitHub && p.url.starts_with("https://")).then_some(&p.url),
        "title": p.title,
        "status": match lifecycle(p) {
            "draft" => "Draft",
            "queued" => "Queued",
            _ => p.state.trim(),
        },
        "life": lifecycle(p),
        "group": p.group,
        "branch": p.branch,
        "base": p.base,
        "when": p.when,
        "diff": p.diff,
        "files": p.file_count,
        "checks": checks(p),
        "why": pr_attention_labels(p).join(" · "),
        "author": p.author_login,
    })
}

/// The host's plan quotas, as the desktop's usage meter shows them.
// simplify: no Cursor Connect or model breakdown; the desktop's Settings does those.
async fn usage(s: &Services) -> Result<Value> {
    let (snap, set) = tokio::try_join!(s.settings.get_provider_usage(), s.settings.get_settings())?;
    let providers: Vec<_> = snap
        .providers
        .unwrap_or_default()
        .into_iter()
        .filter(|p| {
            !set.disabled_providers.contains(&p.id)
                && (!p.windows.is_empty() || !p.error.is_empty() && p.id != "cursor")
        })
        .collect();
    Ok(json!({ "stale": snap.stale, "providers": providers }))
}

async fn prs(s: &Services) -> Result<Value> {
    let (prs, projects) = tokio::try_join!(s.prs.list_prs(), s.projects.list_projects())?;
    let names: BTreeMap<&str, &str> = projects
        .iter()
        .map(|p| (p.id.as_str(), p.name.as_str()))
        .collect();
    Ok(json!({
        "projects": names,
        "prs": prs.iter().map(pr_json).collect::<Vec<_>>(),
    }))
}

async fn pr(s: &Services, id: &str) -> Result<Value> {
    let p = s.prs.get_pr(id).await?;
    blocking(move || pr_detail(&p)).await
}

fn check_json(kind: &str, c: &Check) -> Value {
    json!({ "name": c.name, "detail": c.detail, "kind": kind })
}

fn pr_detail(p: &Pr) -> Value {
    let mut out = pr_json(p);
    out["summary"] = p
        .summary
        .iter()
        .flatten()
        .map(|para| {
            let items: String = para.items.iter().map(|i| format!("<li>{i}</li>")).collect();
            markdown::sanitize(&match items.as_str() {
                "" => format!("<p>{}</p>", para.html),
                items => format!("<ul>{items}</ul>"),
            })
        })
        .collect::<Vec<_>>()
        .into();
    out["reviewers"] = pr_reviewers(p)
        .iter()
        .map(|r| {
            let name = if r.login.is_empty() {
                &r.name
            } else {
                &r.login
            };
            json!({ "name": name, "state": r.state, "label": review_state_label(&r.state) })
        })
        .collect();
    let list = p.checks.as_deref().unwrap_or_default();
    let g = group_checks(list);
    out["checkTitle"] = json!(checks_heading(list, None));
    out["checkList"] = [
        ("fail", &g.fail),
        ("pending", &g.pending),
        ("pass", &g.pass),
        ("skip", &g.skip),
    ]
    .into_iter()
    .flat_map(|(kind, list)| list.iter().map(move |c| check_json(kind, c)))
    .collect();
    // simplify: Fix checks, Resolve conflicts and Update with base start agent work in the
    // workspace; a phone asks for those in its chat.
    let act = pr_merge_action(Some(p), false);
    use MergeActionKind as K;
    if !matches!(act.kind, K::Hidden | K::Checks | K::Resolve | K::UpdateBase) {
        out["merge"] = json!({
            "kind": act.kind.as_str(), "label": act.label, "why": act.title, "off": act.disabled,
        });
    }
    out["approves"] = json!(p.can_approve_review());
    out["pendingNotes"] = json!(p.pending_comments.len());
    out["locked"] = json!(p.conversation_locked());
    out["comments"] = p
        .comments
        .iter()
        .flatten()
        .filter(|c| c.kind != "hidden")
        .map(|c| {
            let html = if c.body_md.is_empty() {
                markdown::sanitize(&c.body_html)
            } else {
                markdown::render(&c.body_md)
            };
            json!({ "author": c.author, "code": c.code, "avatar": c.avatar_css, "time": c.time, "verb": c.verb, "html": html })
        })
        .collect();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_markers_are_removed() {
        assert_eq!(without_markers("a ⟦attachment:1⟧b⟦attachment:2⟧"), "a b");
        assert_eq!(without_markers("a ⟦attachment:1"), "a ");
        assert_eq!(without_markers("⟦x⟧"), "⟦x⟧");
    }

    #[test]
    fn engine_notices_are_not_user_messages() {
        let item = |text: &str| ChatItem {
            role: "user".into(),
            kind: "text".into(),
            text: text.into(),
            ..Default::default()
        };
        let none = &mut std::iter::empty();
        assert!(row(&item("\u{2064}"), "", none).is_none());
        assert!(row(&item("\u{2060}"), "", none).is_none());
        assert_eq!(
            row(&item("\u{2064}Child finished"), "", none).unwrap()["k"],
            "note"
        );
        assert_eq!(row(&item("hi"), "", none).unwrap()["k"], "user");
    }

    #[test]
    fn rows_are_read_as_on_the_desktop() {
        let at = |role: &str, kind: &str, text: &str| ChatItem {
            role: role.into(),
            kind: kind.into(),
            text: text.into(),
            ..Default::default()
        };
        let k =
            |i: &ChatItem| row(i, "", &mut std::iter::once(String::new())).map(|r| r["k"].clone());
        assert_eq!(
            k(&at("assistant", "text", "Stopped by user")),
            Some(json!("stopped"))
        );
        let error = row(
            &at("assistant", "text", "Agent error: rate limit hit"),
            "",
            &mut std::iter::empty(),
        );
        assert_eq!(error.unwrap()["title"], "Rate limit");
        assert_eq!(
            k(&at("assistant", "compact", "summary")),
            Some(json!("compact"))
        );
        assert_eq!(
            k(&at("assistant", "fallback", "Sonnet")),
            Some(json!("fallback"))
        );
        assert_eq!(
            k(&at("user", "text", "Switched to Agent: continuing")),
            None
        );
        assert_eq!(reply(&at("assistant", "text", "Stopped by user")), None);
        let launch = ChatItem {
            tool: "mcp__recur__create_workspace".into(),
            result: "Created subagent".into(),
            ..at("assistant", "tool", "")
        };
        assert_eq!(k(&launch), None);
    }

    #[test]
    fn an_error_card_replaces_the_providers_echo_of_it() {
        let at = |role: &str, kind: &str, text: &str| ChatItem {
            role: role.into(),
            kind: kind.into(),
            text: text.into(),
            ..Default::default()
        };
        let limit = "You've hit your usage limit";
        let items = [
            at("user", "text", "hi"),
            at("assistant", "text", limit),
            at("assistant", "turn", ""),
            at("assistant", "text", &format!("Agent error: {limit}")),
            at("assistant", "text", &format!("Agent error: {limit}")),
        ];
        assert_eq!(shown(&items, 0, 5), [0, 3, 2]);
        assert_eq!(shown(&items, 0, 2), [0]);
        assert_eq!(shown(&items, 4, 5), Vec::<usize>::new());
        let tool = ChatItem {
            tool: "Bash".into(),
            ..at("assistant", "tool", "")
        };
        let kept = [at("assistant", "text", limit), tool, items[3].clone()];
        assert_eq!(shown(&kept, 0, 3), [0, 1, 2]);
    }

    #[test]
    fn a_workflow_chat_shows_its_specialists_and_milestones() {
        let at = |role: &str, kind: &str, text: &str, ts| ChatItem {
            role: role.into(),
            kind: kind.into(),
            text: text.into(),
            ts,
            ..Default::default()
        };
        let session = |code: &str, items| SessionView {
            code: code.into(),
            items: Some(items),
            ..Default::default()
        };
        let fact = |chat: &str, text: &str, ts| FeedItem {
            chat_code: chat.into(),
            text: text.into(),
            ts,
            ..Default::default()
        };
        let merged = cockpit(
            vec![at("user", "text", "Review & fix", 10)],
            vec![
                session(
                    "CO",
                    vec![
                        at("user", "text", "fix", 30),
                        at("assistant", "text", "fixed", 31),
                    ],
                ),
                session(
                    "RV",
                    vec![
                        at("user", "text", "review", 20),
                        at("assistant", "tool", "", 21),
                        at("assistant", "text", "found one", 22),
                        at("assistant", "turn", "", 0),
                    ],
                ),
            ],
            vec![
                fact("PA2", "Reviewing the diff (iteration 1).", 19),
                fact("PA3", "Another chat's", 25),
                fact("PA2", "Converged", 40),
            ],
            "PA2",
        );
        let got: Vec<_> = merged
            .iter()
            .map(|i| {
                let kids: Vec<_> = i.children.iter().map(|c| c.kind.as_str()).collect();
                format!("{} {} {}", i.kind, i.text, kids.join(","))
            })
            .collect();
        assert_eq!(
            got,
            [
                "text Review & fix ",
                "agent Reviewer tool,text",
                "agent Coder text",
                "fact Converged ",
            ]
        );
        let none = &mut std::iter::empty();
        let reviewer = row(&merged[1], "", &mut ["found one".to_owned()].into_iter()).unwrap();
        assert_eq!(reviewer["mode"], "review");
        assert_eq!(reviewer["rows"][1]["html"], "found one");
        let card = FeedItem {
            card: FEED_CARD_FAN_OUT.into(),
            data: r#"{"wave":1,"children":[{"id":"ws-2","title":"Stream replies"}]}"#.into(),
            ..fact("PA", "Subagent: 1 child workspace(s)", 50)
        };
        let merged = cockpit(
            vec![at("user", "text", "Split it", 10)],
            Vec::new(),
            vec![card],
            "PA",
        );
        let card = row(&merged[1], "", none).unwrap();
        assert_eq!(card["k"], "fanout");
        assert_eq!(card["wave"]["children"][0]["id"], "ws-2");
    }

    #[test]
    fn a_subagent_create_is_its_card() {
        let create = |input: &str, result: &str| ChatItem {
            role: "assistant".into(),
            kind: "tool".into(),
            tool: "mcp__recur__create_workspace".into(),
            input: input.into(),
            result: result.into(),
            ..Default::default()
        };
        let none = &mut std::iter::empty();
        assert!(row(&create("{}", "Created subagent ws-2"), "", none).is_none());
        assert!(row(&create(r#"{"standalone":true}"#, ""), "", none).is_some());
        assert!(
            row(
                &create("{}", "create_workspace: project \"x\" not found"),
                "",
                none
            )
            .is_some()
        );
    }
}
