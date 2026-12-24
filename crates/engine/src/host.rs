//! The engine's `recur_agent_tools::Host`: the single seam through which an
//! agent's tool call re-enters the engine as a typed signal. Callbacks arrive
//! from MCP request tasks concurrently with loop walks; the host keeps no state
//! of its own and routes to the running walk's control plane and the store.
//!
//! Each method lives with the engine area it drives: the loop-flow signals
//! here, the chat, artifact, rename, permission, plan, skill and terminal
//! tools with the turn pipeline, the conductor hands with `loops`,
//! switch_mode, create_workspace, the child tools and the Ask Recur briefing
//! tools with `chat`, and `open_pr` and `send_back` with `prs`.

pub mod backfill;
pub mod bundles;
pub mod chat;

use std::sync::{Arc, Weak};

use recur_agent_tools::{
    AskUserRequest, BackgroundRequest, CreateArtifactRequest, CreateWorkspaceRequest,
    EscalationRequest, Evidence, Finding, Host, HostError, NoopHost, PermissionAsk,
    PermissionVerdict, PlanSubmission, ReadTerminalRequest, ScheduleRequest, TerminalInfo,
    TodoUpdate,
};
use recur_domain::{AgentRole, AgentSkill, Artifact, BriefingSnapshot, WorkspaceContext};
use recur_domain::{
    CHAT_MODE_LOOP, CHAT_MODE_REVIEW, FINDING_ACTOR_CODER, FINDING_ACTOR_REVIEWER, FindingStatus,
    TestResult, finding_loc, normalize_chat_mode,
};
use tokio_util::sync::CancellationToken;

use crate::Engine;
use crate::bus::{EngineEvent, WorkspaceRef};
use crate::codes::{MAESTRO_AGENT_CODE, normalize_pair_chat_code};
use crate::roles::{role_spec, security_reviewer_role};
use crate::session_config::AgentConfig;

/// The engine's Host. Holds the engine weakly (the engine owns the MCP
/// server that owns this host).
pub struct EngineHost {
    eng: Weak<Engine>,
}

impl EngineHost {
    pub fn new(eng: Weak<Engine>) -> Self {
        Self { eng }
    }

    fn engine(&self) -> Option<Arc<Engine>> {
        self.eng.upgrade()
    }
}

impl Engine {
    /// A chat tab's persisted mode as the dock selection reads it:
    /// MA is always loop.
    pub fn chat_selection_mode(&self, workspace_id: &str, code: &str) -> String {
        let code = normalize_pair_chat_code(code);
        if code == MAESTRO_AGENT_CODE {
            return CHAT_MODE_LOOP.to_owned();
        }
        match self.store.session_for_loop_agent(workspace_id, &code) {
            Some(sess) => AgentConfig::parse(&sess.config_json).mode,
            None => String::new(),
        }
    }

    /// Maps an MCP caller to the persisted UpdatedBy actor: reviewer codes
    /// and Review-mode chats are the reviewer, everyone else the coder.
    pub fn finding_update_actor(&self, workspace_id: &str, agent_code: &str) -> &'static str {
        let code = agent_code.trim();
        if code == role_spec(&recur_domain::AgentRole::Reviewer).code
            || code == security_reviewer_role().code
        {
            return FINDING_ACTOR_REVIEWER;
        }
        if normalize_chat_mode(&self.chat_selection_mode(workspace_id, code)) == CHAT_MODE_REVIEW {
            return FINDING_ACTOR_REVIEWER;
        }
        FINDING_ACTOR_CODER
    }

    fn publish_findings_updated(&self, workspace_id: &str) {
        self.bus
            .publish(EngineEvent::FindingsUpdated(WorkspaceRef::new(
                workspace_id,
            )));
    }

    /// Host `report_finding`: stamps the live walk's review iteration (or
    /// the workspace's when no walk runs) and stores the finding.
    pub fn report_finding(&self, workspace_id: &str, f: Finding) -> recur_domain::Finding {
        let iter = match self.running_loop_by_id(workspace_id) {
            Some(lp) => lp.collect_finding(),
            // A chat-dispatched specialist over a settled loop: persist at the
            // workspace's iteration; there is no convergence count to feed.
            None => self
                .store
                .workspace(workspace_id)
                .map_or(1, |ws| if ws.iteration > 0 { ws.iteration } else { 1 }),
        };
        let stored = self.store.add_finding(recur_domain::Finding {
            workspace_id: workspace_id.to_owned(),
            iteration: iter,
            file: f.file,
            line: f.line,
            end_line: f.end_line,
            severity: f.severity,
            message: f.message,
            summary: f.summary.trim().to_owned(),
            status: FindingStatus::Open.as_str().to_owned(),
            ..recur_domain::Finding::default()
        });
        self.publish_findings_updated(workspace_id);
        stored
    }

    /// Host `done`: the first-party Coder may not finish while findings are
    /// open (the refusal lists them); the implementer's summary lands on the
    /// walk that owns the turn.
    pub fn done(
        &self,
        workspace_id: &str,
        agent_code: &str,
        summary: &str,
        notes: &str,
    ) -> Result<(), HostError> {
        if agent_code == role_spec(&AgentRole::Coder).code {
            let code = self
                .running_loop_for_done(workspace_id, agent_code)
                .map(|lp| lp.chat_code())
                .unwrap_or_default();
            let open = self.chat_open_findings(workspace_id, &code);
            if !open.is_empty() {
                let mut b = format!(
                    "cannot finish: {} open finding(s) remain. Address each, call mcp__recur__update_finding \
(resolved or invalid with reason), then call done again.\n",
                    open.len()
                );
                for (i, f) in open.iter().enumerate() {
                    b.push_str(&format!(
                        "{}. id={} [{}] {}: {}\n",
                        i + 1,
                        f.public_id(),
                        f.severity.as_str(),
                        finding_loc(&f.file, f.line, f.end_line),
                        f.message
                    ));
                    for n in &f.notes {
                        let body = n.body.trim();
                        if body.is_empty() {
                            continue;
                        }
                        b.push_str(&format!("   operator note: {body}\n"));
                    }
                }
                if let Some(lp) = self.running_loop_for_done(workspace_id, agent_code)
                    && lp.accepts_done_summary(agent_code)
                {
                    lp.note_done_notes(notes);
                }
                return Err(HostError(b.trim_end_matches('\n').to_owned()));
            }
        }
        if let Some(lp) = self.running_loop_for_done(workspace_id, agent_code)
            && lp.accepts_done_summary(agent_code)
        {
            lp.note_done_summary(summary, notes);
        }
        Ok(())
    }

    /// Host `update_finding`, attributed to the calling agent.
    pub fn update_finding(
        &self,
        workspace_id: &str,
        agent_code: &str,
        finding_id: &str,
        status: &str,
        reason: &str,
    ) -> Result<recur_domain::Finding, HostError> {
        let actor = self.finding_update_actor(workspace_id, agent_code);
        let f = self
            .store
            .update_finding_status(workspace_id, finding_id, status, reason, actor)
            .map_err(|e| HostError(e.to_string()))?;
        self.publish_findings_updated(workspace_id);
        Ok(f)
    }

    /// Host `report_result`: the Tester's pass/fail on the workspace.
    pub fn report_result(&self, workspace_id: &str, passed: bool, summary: &str) {
        self.store.update_workspace(workspace_id, |l| {
            l.test_result = Some(TestResult {
                passed,
                summary: summary.to_owned(),
                when: "now".into(),
            });
        });
    }

    /// Host `escalate`: recorded on the running walk, which blocks at its
    /// next checkpoint. Dropped when no walk runs.
    pub fn escalate(&self, workspace_id: &str, req: EscalationRequest) {
        if let Some(lp) = self.running_loop_by_id(workspace_id) {
            lp.request_escalation(req);
        }
    }

    /// Host `attach_evidence`: one verify step onto the running walk.
    pub fn attach_evidence(&self, workspace_id: &str, e: Evidence) {
        if let Some(lp) = self.running_loop_by_id(workspace_id) {
            lp.collect_evidence(e);
        }
    }
}

#[async_trait::async_trait]
impl Host for EngineHost {
    fn report_finding(&self, ws: &str, _agent: &str, f: Finding) -> recur_domain::Finding {
        match self.engine() {
            Some(e) => e.report_finding(ws, f),
            None => recur_domain::Finding::default(),
        }
    }

    fn done(&self, ws: &str, agent: &str, summary: &str, notes: &str) -> Result<(), HostError> {
        match self.engine() {
            Some(e) => e.done(ws, agent, summary, notes),
            None => Ok(()),
        }
    }

    fn list_findings(
        &self,
        ws: &str,
        agent: &str,
        status: &str,
    ) -> Result<Vec<recur_domain::Finding>, HostError> {
        let Some(e) = self.engine() else {
            return Ok(Vec::new());
        };
        if status == FindingStatus::Open.as_str() && agent == role_spec(&AgentRole::Coder).code {
            let code = e
                .running_loop_for_done(ws, agent)
                .map(|lp| lp.chat_code())
                .unwrap_or_default();
            return Ok(e.chat_open_findings(ws, &code));
        }
        Ok(e.store.findings_by_status(ws, status).unwrap_or_default())
    }

    fn update_finding(
        &self,
        ws: &str,
        agent: &str,
        finding_id: &str,
        status: &str,
        reason: &str,
    ) -> Result<recur_domain::Finding, HostError> {
        match self.engine() {
            Some(e) => e.update_finding(ws, agent, finding_id, status, reason),
            None => Ok(recur_domain::Finding::default()),
        }
    }

    fn report_result(&self, ws: &str, _agent: &str, passed: bool, summary: &str) {
        if let Some(e) = self.engine() {
            e.report_result(ws, passed, summary);
        }
    }

    fn escalate(&self, ws: &str, _agent: &str, req: EscalationRequest) {
        if let Some(e) = self.engine() {
            e.escalate(ws, req);
        }
    }

    fn attach_evidence(&self, ws: &str, _agent: &str, ev: Evidence) {
        if let Some(e) = self.engine() {
            e.attach_evidence(ws, ev);
        }
    }

    fn note_tool_args(&self, ws: &str, agent: &str, tool: &str, args: &str) {
        if let Some(e) = self.engine() {
            e.note_mcp_tool_args(ws, agent, tool, args);
        }
    }

    async fn ask_user(&self, ws: &str, agent: &str, req: AskUserRequest) -> String {
        match self.engine() {
            Some(e) => e.ask_user(ws, agent, req),
            None => "ask_user unavailable".into(),
        }
    }

    async fn create_artifact(
        &self,
        ws: &str,
        agent: &str,
        req: CreateArtifactRequest,
    ) -> Result<Artifact, HostError> {
        let e = self
            .engine()
            .ok_or_else(|| HostError::new("no artifacts"))?;
        e.create_artifact(ws, agent, req)
            .map_err(|err| HostError(err.0))
    }

    async fn list_artifacts(&self, ws: &str, _agent: &str) -> Result<Vec<Artifact>, HostError> {
        match self.engine() {
            Some(e) => e.list_artifacts(ws).map_err(|err| HostError(err.0)),
            None => Ok(Vec::new()),
        }
    }

    async fn read_artifact(
        &self,
        ws: &str,
        _agent: &str,
        artifact_id: &str,
    ) -> Result<String, HostError> {
        let e = self
            .engine()
            .ok_or_else(|| HostError::new("no artifacts"))?;
        e.read_artifact(ws, artifact_id)
            .map_err(|err| HostError(err.0))
    }

    async fn present_artifact(&self, ws: &str, _agent: &str, artifact_id: &str) -> String {
        match self.engine() {
            Some(e) => e.present_artifact(ws, artifact_id),
            None => "ignored".into(),
        }
    }

    async fn rename_session(&self, ws: &str, agent: &str, owner_chat: &str, title: &str) -> String {
        match self.engine() {
            Some(e) => e.rename_chat_session_owned(ws, agent, owner_chat, title),
            None => "ignored".into(),
        }
    }

    async fn rename_workspace(&self, ws: &str, _agent: &str, title: &str) -> String {
        match self.engine() {
            Some(e) => e.rename_workspace(ws, title),
            None => "ignored".into(),
        }
    }

    async fn rename_branch(&self, ws: &str, _agent: &str, name: &str) -> String {
        match self.engine() {
            Some(e) => e.rename_workspace_branch(ws, name).await,
            None => "ignored".into(),
        }
    }

    async fn request_permission(
        &self,
        cancel: &CancellationToken,
        ws: &str,
        agent: &str,
        ask: PermissionAsk,
    ) -> Result<PermissionVerdict, HostError> {
        match self.engine() {
            Some(e) => e.request_permission(cancel, ws, agent, ask).await,
            None => Ok(PermissionVerdict {
                allow: false,
                reason: "no permission broker is attached".into(),
            }),
        }
    }

    async fn open_pr(
        &self,
        ws: &str,
        _agent: &str,
        title: &str,
        body: &str,
        draft: bool,
    ) -> String {
        match self.engine() {
            Some(e) => e.open_pr_from_agent(ws, title, body, draft).await,
            None => "ignored".into(),
        }
    }

    async fn send_back(&self, ws: &str, _agent: &str, instruction: &str) -> String {
        match self.engine() {
            Some(e) => e.maestro_send_back(ws, instruction).await,
            None => "ignored".into(),
        }
    }

    fn plan(&self, ws: &str, agent: &str, summary: &str) {
        if let Some(e) = self.engine() {
            e.apply_maestro_steer(ws, agent, summary);
        }
    }

    async fn edit_plan(&self, ws: &str, _agent: &str, plan: &str) -> String {
        match self.engine() {
            Some(e) => e.edit_plan(ws, plan),
            None => "ignored".into(),
        }
    }

    async fn rerun_review(&self, ws: &str, _agent: &str) -> String {
        match self.engine() {
            Some(e) => e.dispatch_specialist_turn(
                ws,
                "reviewer",
                crate::loops::hands::RERUN_REVIEW_INSTRUCTION,
            ),
            None => "ignored".into(),
        }
    }

    async fn dispatch_specialist(
        &self,
        ws: &str,
        _agent: &str,
        role: &str,
        instruction: &str,
    ) -> String {
        match self.engine() {
            Some(e) => e.dispatch_specialist_turn(ws, role, instruction),
            None => "ignored".into(),
        }
    }

    async fn extend_iterations(&self, ws: &str, agent: &str, n: i64) -> String {
        match self.engine() {
            Some(e) => e.extend_loop_iterations(ws, agent, n),
            None => "ignored".into(),
        }
    }

    async fn extend_rounds(&self, ws: &str, agent: &str, n: i64) -> String {
        match self.engine() {
            Some(e) => e.extend_loop_rounds(ws, agent, n).await,
            None => "ignored".into(),
        }
    }

    async fn reenter_phase(&self, ws: &str, agent: &str, phase_id: &str) -> String {
        match self.engine() {
            Some(e) => e.reenter_phase(ws, agent, phase_id).await,
            None => "ignored".into(),
        }
    }

    async fn run_phase(&self, ws: &str, agent: &str, phase_id: &str) -> String {
        match self.engine() {
            Some(e) => e.run_on_demand_phase(ws, agent, phase_id).await,
            None => "ignored".into(),
        }
    }

    async fn resume_loop(&self, ws: &str, agent: &str) -> String {
        match self.engine() {
            Some(e) => e.resume_loop_hand(ws, agent).await,
            None => "ignored".into(),
        }
    }

    async fn submit_plan(&self, ws: &str, agent: &str, p: PlanSubmission) -> String {
        match self.engine() {
            Some(e) => e.apply_submitted_plan(ws, agent, p),
            None => "ignored".into(),
        }
    }

    async fn update_todos(
        &self,
        ws: &str,
        agent: &str,
        items: Vec<TodoUpdate>,
    ) -> Result<String, HostError> {
        match self.engine() {
            Some(e) => e.apply_todos(ws, agent, &items),
            None => Ok("ignored".into()),
        }
    }

    async fn list_skills(&self, ws: &str, _agent: &str) -> Result<Vec<AgentSkill>, HostError> {
        match self.engine() {
            Some(e) => e.list_agent_skills(ws),
            None => Ok(Vec::new()),
        }
    }

    async fn activate_skill(
        &self,
        ws: &str,
        _agent: &str,
        name: &str,
    ) -> Result<String, HostError> {
        let e = self
            .engine()
            .ok_or_else(|| HostError::new("workspace not found"))?;
        e.activate_agent_skill(ws, name)
    }

    async fn list_terminals(&self, ws: &str, _agent: &str) -> Option<Vec<TerminalInfo>> {
        self.engine().and_then(|e| e.list_agent_terminals(ws))
    }

    async fn read_terminal(
        &self,
        cancel: &CancellationToken,
        ws: &str,
        _agent: &str,
        req: ReadTerminalRequest,
    ) -> Result<String, HostError> {
        let e = self
            .engine()
            .ok_or_else(|| HostError::new("no Observatory terminals in this session"))?;
        e.read_agent_terminal(cancel, ws, req).await
    }

    async fn run_background(
        &self,
        cancel: &CancellationToken,
        ws: &str,
        agent: &str,
        req: BackgroundRequest,
    ) -> Result<String, HostError> {
        let e = self
            .engine()
            .ok_or_else(|| HostError::new("no Observatory terminals in this session"))?;
        e.run_background_from_chat(cancel, ws, agent, req).await
    }

    async fn install_bundle(
        &self,
        cancel: &CancellationToken,
        ws: &str,
        agent: &str,
        path: &str,
    ) -> Result<String, HostError> {
        let e = self
            .engine()
            .ok_or_else(|| HostError::new("workspace not found"))?;
        e.install_bundle_from_chat(cancel, ws, agent, path).await
    }

    async fn reload_bundles(&self, _ws: &str, _agent: &str) -> Result<String, HostError> {
        let e = self
            .engine()
            .ok_or_else(|| HostError::new("workspace not found"))?;
        e.reload_bundles_from_chat()
    }

    async fn stop_terminal(&self, ws: &str, _agent: &str, id: &str) -> Result<String, HostError> {
        let e = self
            .engine()
            .ok_or_else(|| HostError::new("no Observatory terminals in this session"))?;
        e.stop_terminal_from_chat(ws, id)
    }

    async fn browser_screenshot(
        &self,
        ws: &str,
        _agent: &str,
        url: &str,
        widths: &[u32],
    ) -> Result<recur_agent_tools::BrowserShots, HostError> {
        let e = self
            .engine()
            .ok_or_else(|| HostError::new(recur_agent_tools::BROWSER_UNAVAILABLE))?;
        e.browser_screenshot(ws, url, widths).await
    }

    async fn schedule_wakeup(
        &self,
        ws: &str,
        agent: &str,
        delay_secs: i64,
        reason: &str,
    ) -> Result<String, HostError> {
        let e = self
            .engine()
            .ok_or_else(|| HostError::new("engine is shutting down"))?;
        e.schedule_wakeup_from_chat(ws, agent, delay_secs, reason)
    }

    async fn create_schedule(
        &self,
        cancel: &CancellationToken,
        ws: &str,
        agent: &str,
        req: ScheduleRequest,
    ) -> Result<String, HostError> {
        let e = self
            .engine()
            .ok_or_else(|| HostError::new("engine is shutting down"))?;
        e.create_schedule_from_chat(cancel, ws, agent, req).await
    }

    async fn list_schedules(&self, ws: &str, _agent: &str) -> Result<String, HostError> {
        let e = self
            .engine()
            .ok_or_else(|| HostError::new("engine is shutting down"))?;
        e.list_schedules_from_chat(ws)
    }

    async fn delete_schedule(
        &self,
        cancel: &CancellationToken,
        ws: &str,
        agent: &str,
        id: &str,
    ) -> Result<String, HostError> {
        let e = self
            .engine()
            .ok_or_else(|| HostError::new("engine is shutting down"))?;
        e.delete_schedule_from_chat(cancel, ws, agent, id).await
    }

    async fn switch_mode(&self, ws: &str, agent: &str, mode: &str) -> String {
        match self.engine() {
            Some(e) => e.switch_chat_mode(ws, agent, mode).await,
            None => NoopHost.switch_mode(ws, agent, mode).await,
        }
    }

    fn tool_description_note(&self, ws: &str, tool: &str) -> String {
        match self.engine() {
            Some(e) if tool == recur_agent_tools::names::CREATE_WORKSPACE => {
                e.create_workspace_model_note(ws)
            }
            _ => String::new(),
        }
    }

    async fn create_workspace(&self, ws: &str, agent: &str, req: CreateWorkspaceRequest) -> String {
        match self.engine() {
            Some(e) => e.create_workspace_from_chat(ws, agent, req).await,
            None => NoopHost.create_workspace(ws, agent, req).await,
        }
    }

    async fn create_project(&self, req: recur_agent_tools::CreateProjectRequest) -> String {
        match self.engine() {
            Some(e) => e.create_project_from_app(req).await,
            None => NoopHost.create_project(req).await,
        }
    }

    async fn merge_child(&self, ws: &str, agent: &str, child_id: &str) -> String {
        match self.engine() {
            Some(e) => e.merge_child_from_chat(ws, child_id).await,
            None => NoopHost.merge_child(ws, agent, child_id).await,
        }
    }

    async fn read_child(&self, ws: &str, agent: &str, child_id: &str) -> String {
        match self.engine() {
            Some(e) => e.read_child_from_chat(ws, child_id).await,
            None => NoopHost.read_child(ws, agent, child_id).await,
        }
    }

    async fn archive_child(&self, ws: &str, agent: &str, child_id: &str) -> String {
        match self.engine() {
            Some(e) => e.archive_child_from_chat(ws, child_id).await,
            None => NoopHost.archive_child(ws, agent, child_id).await,
        }
    }

    async fn message_child(&self, ws: &str, agent: &str, child_id: &str, message: &str) -> String {
        match self.engine() {
            Some(e) => e.message_child_from_chat(ws, child_id, message).await,
            None => NoopHost.message_child(ws, agent, child_id, message).await,
        }
    }

    async fn read_child_artifact(
        &self,
        ws: &str,
        agent: &str,
        child_id: &str,
        artifact_id: &str,
    ) -> Result<String, HostError> {
        match self.engine() {
            Some(e) => e
                .read_child_artifact_from_chat(ws, child_id, artifact_id)
                .map_err(|err| HostError(err.0)),
            None => {
                NoopHost
                    .read_child_artifact(ws, agent, child_id, artifact_id)
                    .await
            }
        }
    }

    async fn list_workspace_briefs(&self) -> BriefingSnapshot {
        match self.engine() {
            Some(e) => e.coordinator_snapshot(),
            None => NoopHost.list_workspace_briefs().await,
        }
    }

    async fn workspace_context(&self, id: &str) -> Result<WorkspaceContext, HostError> {
        match self.engine() {
            Some(e) => e.workspace_context(id).map_err(|err| HostError(err.0)),
            None => NoopHost.workspace_context(id).await,
        }
    }

    async fn present_workspace(&self, target: &str) -> String {
        match self.engine() {
            Some(e) => e.present_workspace(target),
            None => NoopHost.present_workspace(target).await,
        }
    }

    async fn read_workspace(&self, id: &str, with_diff: bool) -> String {
        match self.engine() {
            Some(e) => e.read_workspace_from_app(id, with_diff).await,
            None => NoopHost.read_workspace(id, with_diff).await,
        }
    }

    async fn message_workspace(
        &self,
        agent: &str,
        id: &str,
        message: &str,
        mode: &str,
        attachments: &[String],
    ) -> String {
        match self.engine() {
            Some(e) => {
                e.message_workspace_from_app(agent, id, message, mode, attachments)
                    .await
            }
            None => {
                NoopHost
                    .message_workspace(agent, id, message, mode, attachments)
                    .await
            }
        }
    }

    async fn answer_question(&self, question_id: &str, answer: &str) -> String {
        match self.engine() {
            Some(e) if e.answer_ask_user(question_id, "", answer, Vec::new()) => {
                "Answered; the asking agent resumes with it.".into()
            }
            Some(_) => format!("answer_question: no pending question {question_id}"),
            None => NoopHost.answer_question(question_id, answer).await,
        }
    }
}

#[cfg(test)]
mod tests;
