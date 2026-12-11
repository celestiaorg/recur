//! The park-and-return `ask_user` broker.
//!
//! Parking returns immediately: the asking chat turn is stopped quietly so
//! the tab goes idle, and the human's answer later starts a resumed turn with
//! the answer as user input (MCP clients time out a blocked POST). The resume
//! send itself is [`Engine::send_ask_user_resume`] in `chat::ask_resume`.
//!
//! A permission request whose CLI cannot wait parks the same way, as a
//! question that remembers the call ([`Engine::ask_user_approval`]); approving
//! it lets that exact call through once.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use recur_agent_tools::{AskUserRequest, PermissionAsk};
use recur_domain::{
    ChatAttachment, EscalationOption, Group, InboxItem, UserQuestion, UserQuestionAnswer,
};

use recur_store::ParkedQuestion;

use crate::Engine;
use crate::bus::{EngineEvent, QuestionAnswered, QuestionAsked};
use crate::chatlife::ChatTurn;
use crate::codes::MAESTRO_AGENT_CODE;
use crate::text::{html_escape, truncate, unix_nanos};

/// The tool result a parked question returns at once.
pub const ASK_USER_PARK_RESULT: &str = "Question delivered to the user. Stop now and wait: their answer will arrive as a later message. Do not invent an answer or continue working.";

/// Lets the MCP response flush to the agent before the turn is parked.
pub(crate) const ASK_USER_PARK_DELAY: Duration = Duration::from_millis(150);

/// Between answering and starting the resumed turn.
const ASK_USER_RESUME_DELAY: Duration = Duration::from_millis(50);

type Notify = Arc<dyn Fn(&UserQuestion) + Send + Sync>;
type Resolved = Arc<dyn Fn(&str, &UserQuestionAnswer) + Send + Sync>;

/// The answer that approves a parked call; any other one denies it.
pub const APPROVE_CHOICE: &str = "Approve";
pub const DENY_CHOICE: &str = "Deny";

/// A one-time approval: workspace, agent, tool, input.
type Grant = (String, String, String, String);

struct Pending {
    req: UserQuestion,
    /// The asking turn: park and answer only cancel it while it is live.
    turn: Option<Arc<ChatTurn>>,
}

#[derive(Default)]
struct State {
    pending: HashMap<String, Pending>,
    /// Answered; the resumed turn is not registered yet.
    resuming: HashMap<String, UserQuestion>,
    /// The call a question asks to approve, by question id.
    approvals: HashMap<String, PermissionAsk>,
    grants: Vec<Grant>,
    seq: u64,
}

/// Parked questions and the answer-to-resume gap.
#[derive(Default)]
pub struct AskUserBroker {
    state: Mutex<State>,
    notify: Mutex<Option<Notify>>,
    resolved: Mutex<Option<Resolved>>,
}

impl AskUserBroker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_notify(&self, f: impl Fn(&UserQuestion) + Send + Sync + 'static) {
        *self.notify.lock() = Some(Arc::new(f));
    }

    pub fn set_resolved(&self, f: impl Fn(&str, &UserQuestionAnswer) + Send + Sync + 'static) {
        *self.resolved.lock() = Some(Arc::new(f));
    }

    /// Stores a question (assigning its id) and notifies; never blocks.
    pub fn park(&self, req: UserQuestion, turn: Option<Arc<ChatTurn>>) -> UserQuestion {
        self.park_call(req, turn, None)
    }

    /// [`Self::park`] for a question that approves a call.
    fn park_call(
        &self,
        mut req: UserQuestion,
        turn: Option<Arc<ChatTurn>>,
        call: Option<PermissionAsk>,
    ) -> UserQuestion {
        {
            let mut st = self.state.lock();
            st.seq += 1;
            req.id = format!("ask-{}-{}", unix_nanos(), st.seq);
            if req.asked_ago.is_empty() {
                req.asked_ago = "now".into();
            }
            st.pending.insert(
                req.id.clone(),
                Pending {
                    req: req.clone(),
                    turn,
                },
            );
            if let Some(call) = call {
                st.approvals.insert(req.id.clone(), call);
            }
        }
        let notify = self.notify.lock().clone();
        if let Some(f) = notify {
            f(&req);
        }
        req
    }

    /// Takes a pending question into the resume gap. `None` when unknown.
    pub fn answer(
        &self,
        id: &str,
        ans: &UserQuestionAnswer,
    ) -> Option<(UserQuestion, Option<Arc<ChatTurn>>)> {
        let p = {
            let mut st = self.state.lock();
            let p = st.pending.remove(id)?;
            st.resuming.insert(p.req.id.clone(), p.req.clone());
            p
        };
        self.publish_resolved(id, ans);
        Some((p.req, p.turn))
    }

    /// A question of an earlier process waits again.
    fn restore(&self, req: UserQuestion, call: Option<PermissionAsk>) {
        let mut st = self.state.lock();
        if let Some(call) = call {
            st.approvals.insert(req.id.clone(), call);
        }
        let id = req.id.clone();
        st.pending.insert(id, Pending { req, turn: None });
    }

    fn take_approval(&self, id: &str) -> Option<PermissionAsk> {
        self.state.lock().approvals.remove(id)
    }

    /// Lets the agent make an approved call once without asking again.
    fn grant(&self, g: Grant) {
        self.state.lock().grants.push(g);
    }

    fn revoke(&self, g: &Grant) {
        let mut st = self.state.lock();
        if let Some(i) = st.grants.iter().position(|x| x == g) {
            st.grants.remove(i);
        }
    }

    /// Uses up a grant for exactly this call.
    pub(crate) fn take_grant(&self, ws: &str, agent: &str, tool: &str, input: &str) -> bool {
        let mut st = self.state.lock();
        let found = st
            .grants
            .iter()
            .position(|g| g.0 == ws && g.1 == agent && g.2 == tool && g.3 == input);
        if let Some(i) = found {
            st.grants.remove(i);
        }
        found.is_some()
    }

    /// Unanswered questions ordered by id.
    pub fn pending(&self) -> Vec<UserQuestion> {
        let mut out: Vec<UserQuestion> = self
            .state
            .lock()
            .pending
            .values()
            .map(|p| p.req.clone())
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// A workspace's parked questions that are no approval of a call: an approval is for the very
    /// process that asked.
    pub(crate) fn questions_of(&self, workspace_id: &str) -> Vec<UserQuestion> {
        let approvals: Vec<String> = self.state.lock().approvals.keys().cloned().collect();
        let mut out = self.pending();
        out.retain(|q| q.workspace_id == workspace_id && !approvals.contains(&q.id));
        out
    }

    /// Drops a workspace's pending questions and resume gaps; returns the
    /// dropped pending ids, sorted.
    pub fn drop_workspace(&self, workspace_id: &str) -> Vec<String> {
        let workspace_id = workspace_id.trim();
        if workspace_id.is_empty() {
            return Vec::new();
        }
        let mut st = self.state.lock();
        let mut ids: Vec<String> = st
            .pending
            .iter()
            .filter(|(_, p)| p.req.workspace_id == workspace_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ids {
            st.pending.remove(id);
            st.approvals.remove(id);
        }
        st.resuming.retain(|_, q| q.workspace_id != workspace_id);
        ids.sort();
        ids
    }

    pub fn drop_resume(&self, id: &str) {
        self.state.lock().resuming.remove(id);
    }

    /// A parked question or an answer-resume gap still belongs to this
    /// workspace (hoist and child archive must wait).
    pub fn workspace_busy(&self, workspace_id: &str) -> bool {
        if workspace_id.is_empty() {
            return false;
        }
        let st = self.state.lock();
        st.pending
            .values()
            .any(|p| p.req.workspace_id == workspace_id)
            || st.resuming.values().any(|q| q.workspace_id == workspace_id)
    }

    /// A parked or resuming question on this tab.
    pub fn pending_for(&self, workspace_id: &str, code: &str) -> bool {
        let st = self.state.lock();
        st.pending
            .values()
            .any(|p| p.req.workspace_id == workspace_id && p.req.agent_code == code)
            || st
                .resuming
                .values()
                .any(|q| q.workspace_id == workspace_id && q.agent_code == code)
    }

    /// An unanswered question on this tab.
    fn parked_for(&self, workspace_id: &str, code: &str) -> bool {
        self.state
            .lock()
            .pending
            .values()
            .any(|p| p.req.workspace_id == workspace_id && p.req.agent_code == code)
    }

    fn publish_resolved(&self, id: &str, ans: &UserQuestionAnswer) {
        let f = self.resolved.lock().clone();
        if let Some(f) = f {
            f(id, ans);
        }
    }
}

/// The resumed turn's wire prompt: the full question and answer for
/// provider replay.
pub fn format_ask_user_resume_prompt(q: &UserQuestion, ans: &UserQuestionAnswer) -> String {
    resume_prompt(
        q,
        ans,
        "Continue with this answer. Do not re-ask the same question unless you still need clarification.",
    )
}

fn resume_prompt(q: &UserQuestion, ans: &UserQuestionAnswer, close: &str) -> String {
    let mut b = String::from("The user answered your earlier ask_user question.\n\n");
    b.push_str("Question: ");
    b.push_str(q.question.trim());
    b.push('\n');
    let ctx = q.context.trim();
    if !ctx.is_empty() {
        b.push_str("Context: ");
        b.push_str(ctx);
        b.push('\n');
    }
    let choice = ans.choice.trim();
    let free = ans.free_text.trim();
    match (choice.is_empty(), free.is_empty()) {
        (false, false) => {
            b.push_str("Answer: ");
            b.push_str(choice);
            b.push_str("\nDetails: ");
            b.push_str(free);
        }
        (false, true) => {
            b.push_str("Answer: ");
            b.push_str(choice);
        }
        (true, false) => {
            b.push_str("Answer: ");
            b.push_str(free);
        }
        (true, true) => b.push_str("Answer: (empty)"),
    }
    b.push_str("\n\n");
    b.push_str(close);
    b
}

/// The close of the resume prompt for a parked permission request.
fn approval_close(call: &PermissionAsk, ans: &UserQuestionAnswer) -> String {
    let tool = &call.tool;
    if ans.choice.trim() == APPROVE_CHOICE {
        format!(
            "Continue with this answer: the user approved this call to {tool}, with the input above. It has not run yet: make exactly this call again now and it will run without asking. A call with any other input needs its own approval."
        )
    } else {
        format!(
            "Continue with this answer: the user denied this call to {tool}, with the input above. It did not run. Do not make it again: continue without it, or stop if you cannot."
        )
    }
}

fn answer_prompt(
    q: &UserQuestion,
    ans: &UserQuestionAnswer,
    call: Option<&PermissionAsk>,
) -> String {
    match call {
        Some(call) => resume_prompt(q, ans, &approval_close(call, ans)),
        None => format_ask_user_resume_prompt(q, ans),
    }
}

/// `s` as it is inside a JSON string.
fn json_inner(s: &str) -> String {
    let quoted = serde_json::to_string(s).unwrap_or_default();
    quoted[1..quoted.len().saturating_sub(1).max(1)].to_owned()
}

/// The short chat-bubble label for an answer.
pub fn format_ask_user_display(ans: &UserQuestionAnswer) -> String {
    let choice = ans.choice.trim();
    let free = ans.free_text.trim();
    match (choice.is_empty(), free.is_empty()) {
        (false, false) => format!("{choice}: {free}"),
        (false, true) => choice.to_owned(),
        (true, false) => free.to_owned(),
        (true, true) => "(empty)".to_owned(),
    }
}

impl Engine {
    /// Host `ask_user`: parks the question and returns at once; the asking
    /// turn is then park-stopped (only that turn) after the tool result has
    /// flushed.
    pub fn ask_user(&self, workspace_id: &str, agent_code: &str, req: AskUserRequest) -> String {
        self.park_question(workspace_id, agent_code, req, None);
        ASK_USER_PARK_RESULT.to_owned()
    }

    /// Parks a permission request as a question and returns its id.
    pub(crate) fn ask_user_approval(
        &self,
        workspace_id: &str,
        agent_code: &str,
        call: PermissionAsk,
    ) -> String {
        let option = |text: &str| recur_agent_tools::EscalationOption {
            text: text.into(),
            ..Default::default()
        };
        let req = AskUserRequest {
            question: format!(
                "Approve {}?",
                recur_agent::permission::tool_label(&call.tool)
            ),
            // Shown as markdown, which could hide part of what runs.
            context: crate::composer::terminals::fence_snapshot(&call.input),
            options: vec![option(APPROVE_CHOICE), option(DENY_CHOICE)],
        };
        self.park_question(workspace_id, agent_code, req, Some(call))
    }

    fn park_question(
        &self,
        workspace_id: &str,
        agent_code: &str,
        req: AskUserRequest,
        call: Option<PermissionAsk>,
    ) -> String {
        let mut q = UserQuestion {
            workspace_id: workspace_id.to_owned(),
            agent_code: agent_code.to_owned(),
            question: req.question,
            context: req.context,
            ..UserQuestion::default()
        };
        if let Some(a) = self.store.agent(workspace_id, agent_code) {
            q.session_id = a.session_id;
        }
        q.options = req
            .options
            .into_iter()
            .map(|o| EscalationOption {
                text: o.text,
                tag: o.tag,
                desc: o.desc,
            })
            .collect();
        let turn = self.live_chat_turn(workspace_id, agent_code);
        let q = self.ask_users.park_call(q, turn.clone(), call.clone());
        self.keep_question(&q, call.as_ref());
        let id = q.id;
        let eng = self.arc();
        let (ws, code) = (workspace_id.to_owned(), agent_code.to_owned());
        tokio::spawn(async move {
            tokio::time::sleep(ASK_USER_PARK_DELAY).await;
            eng.park_chat_turn_if(&ws, &code, turn.as_ref());
        });
        id
    }

    /// Delivers the human's answer and starts the resumed turn (quiet-stops
    /// the asking turn only, never a newer send on the tab). False when the
    /// question is gone.
    pub fn answer_ask_user(
        &self,
        id: &str,
        choice: &str,
        free_text: &str,
        attachments: Vec<ChatAttachment>,
    ) -> bool {
        let ans = UserQuestionAnswer {
            choice: choice.to_owned(),
            free_text: free_text.to_owned(),
        };
        // Answering starts a turn.
        if let Some(q) = self.ask_users.pending().iter().find(|q| q.id == id)
            && self.refusal(&q.workspace_id).is_some()
        {
            return false;
        }
        let Some((q, turn)) = self.ask_users.answer(id, &ans) else {
            return false;
        };
        if let Err(e) = self.store.answer_parked(id, &ans) {
            tracing::error!("answer to {id}: {e}");
        }
        self.park_chat_turn_if(&q.workspace_id, &q.agent_code, turn.as_ref());
        let eng = self.arc();
        tokio::spawn(async move {
            tokio::time::sleep(ASK_USER_RESUME_DELAY).await;
            eng.resume_after_ask_user(q, ans, attachments).await;
        });
        true
    }

    /// Runs the resumed turn, then closes the answer-resume gap.
    pub async fn resume_after_ask_user(
        &self,
        q: UserQuestion,
        ans: UserQuestionAnswer,
        attachments: Vec<ChatAttachment>,
    ) {
        let call = self.ask_users.take_approval(&q.id);
        let prompt = answer_prompt(&q, &ans, call.as_ref());
        let display = format_ask_user_display(&ans);
        let grant = call
            .filter(|_| ans.choice.trim() == APPROVE_CHOICE)
            .map(|c| {
                (
                    q.workspace_id.clone(),
                    q.agent_code.clone(),
                    c.tool,
                    c.input,
                )
            });
        if let Some(g) = &grant {
            self.ask_users.grant(g.clone());
        }
        self.send_ask_user_resume(&q, &prompt, &display, attachments)
            .await;
        if let Some(g) = &grant {
            self.ask_users.revoke(g);
        }
        self.ask_users.drop_resume(&q.id);
        if !self.is_shutting_down() || self.heard(&q, &prompt) {
            self.forget_question(&q.id);
        }
        self.maybe_archive_linked_pr_chat_host(&q.workspace_id);
    }

    fn keep_question(&self, q: &UserQuestion, call: Option<&PermissionAsk>) {
        let kept = self.store.keep_parked(&ParkedQuestion {
            question: q.clone(),
            call: call.map(|c| (c.tool.clone(), c.input.clone(), c.tool_use_id.clone())),
            answer: None,
        });
        if let Err(e) = kept {
            tracing::error!("question {}: {e}", q.id);
        }
    }

    fn forget_question(&self, id: &str) {
        if let Err(e) = self.store.drop_parked(id) {
            tracing::error!("question {id}: {e}");
        }
    }

    /// Asks again what came in with a workspace.
    pub(crate) fn park_imported(&self, q: UserQuestion) {
        let q = self.ask_users.park(q, None);
        self.keep_question(&q, None);
    }

    /// The chat has the answer's prompt already.
    fn heard(&self, q: &UserQuestion, prompt: &str) -> bool {
        let code = match q.agent_code.trim() {
            "" => MAESTRO_AGENT_CODE,
            code => code,
        };
        let session = self.store.session_for_loop_agent(&q.workspace_id, code);
        let said = session.and_then(|s| self.store.session_transcript(&s.id).ok().flatten());
        let has = |m: &recur_domain::Message| {
            let text = serde_json::to_string(m.blocks()).unwrap_or_default();
            m.role == "user" && text.contains(json_inner(prompt).as_str())
        };
        said.is_some_and(|m| m.iter().any(has))
    }

    /// The questions of an earlier process wait again; what else it asked went with it.
    pub fn recover_questions(&self) {
        let parked = self.store.parked_questions().unwrap_or_else(|e| {
            tracing::error!("parked questions: {e}");
            Vec::new()
        });
        for p in parked {
            let id = p.question.id.clone();
            let here = self.store.workspace(&p.question.workspace_id);
            if here.is_none_or(|w| w.archived || w.released.is_some()) {
                self.store.remove_inbox_item(&format!("ib-ask-{id}"));
                self.forget_question(&id);
                continue;
            }
            if p.answer.is_some() {
                self.answered.lock().push(p);
                continue;
            }
            let call = p.call.map(|(tool, input, tool_use_id)| PermissionAsk {
                tool,
                input,
                tool_use_id,
            });
            self.ask_users.restore(p.question, call);
        }
    }

    /// Goes on with what a person answered just before the last process ended.
    pub(crate) fn resume_answered(&self) {
        for p in std::mem::take(&mut *self.answered.lock()) {
            let Some(ans) = p.answer else { continue };
            let call = p.call.map(|(tool, input, tool_use_id)| PermissionAsk {
                tool,
                input,
                tool_use_id,
            });
            let prompt = answer_prompt(&p.question, &ans, call.as_ref());
            if self.heard(&p.question, &prompt) {
                self.forget_question(&p.question.id);
                continue;
            }
            if let Some(call) = call {
                let mut st = self.ask_users.state.lock();
                st.approvals.insert(p.question.id.clone(), call);
            }
            let eng = self.arc();
            tokio::spawn(async move {
                eng.resume_after_ask_user(p.question, ans, Vec::new()).await;
            });
        }
    }

    /// Unanswered ask_user prompts.
    pub fn pending_ask_users(&self) -> Vec<UserQuestion> {
        self.ask_users.pending()
    }

    /// The broker (tests park questions directly).
    pub fn ask_user_broker(&self) -> &AskUserBroker {
        &self.ask_users
    }

    /// A parked question or answer-resume gap still holds the workspace.
    pub fn ask_user_workspace_busy(&self, workspace_id: &str) -> bool {
        self.ask_users.workspace_busy(workspace_id)
    }

    /// Something is working on the workspace. A parked question counts as
    /// waiting on the human, not working; the answer-resume gap still works.
    pub fn workspace_working(&self, workspace_id: &str) -> bool {
        !self.child_settled_for_chat(workspace_id)
            && !self
                .pending_ask_users()
                .iter()
                .any(|q| q.workspace_id == workspace_id)
    }

    /// A parked or resuming question on this tab.
    pub(crate) fn ask_user_pending_for(&self, workspace_id: &str, code: &str) -> bool {
        self.ask_users.pending_for(workspace_id, code)
    }

    /// The tab's idle turn ended on a question, not a reply: the question is
    /// unanswered, or the asking turn is still unwinding after the answer. The
    /// resumed turn's own reply is neither.
    pub(crate) fn idle_on_question(&self, workspace_id: &str, code: &str) -> bool {
        self.ask_users.parked_for(workspace_id, code)
            || (self.ask_user_pending_for(workspace_id, code)
                && self.chat_turn_was_parked(workspace_id, code))
    }

    /// Drops a workspace's parked questions and their inbox rows
    /// (delete/archive).
    pub(crate) fn clear_ask_users_for_workspace(&self, workspace_id: &str) {
        let ids = self.ask_users.drop_workspace(workspace_id);
        if ids.is_empty() {
            return;
        }
        for id in ids {
            self.forget_question(&id);
            self.store.remove_inbox_item(&format!("ib-ask-{id}"));
            self.bus
                .publish(EngineEvent::QuestionAnswered(QuestionAnswered {
                    answer: UserQuestionAnswer::default(),
                    id,
                }));
        }
        self.publish_inbox_updated();
    }

    pub(crate) fn publish_ask_user_requested(&self, q: &UserQuestion) {
        self.mark_save(&q.workspace_id, "waiting");
        let short = self
            .store
            .workspace(&q.workspace_id)
            .map(|w| w.short)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| q.workspace_id.clone());
        self.store.add_inbox_item(InboxItem {
            id: format!("ib-ask-{}", q.id),
            group: Group::Needs.as_str().to_owned(),
            unread: true,
            kind: "pause".into(),
            color: "var(--amber)".into(),
            title: format!("<b>{}</b> asked a question", html_escape(&q.agent_code)),
            sub: format!(
                "{} · {}",
                html_escape(&truncate(&short, 64)),
                html_escape(&truncate(&q.question, 64))
            ),
            time: "now".into(),
            action: "Answer".into(),
            action_class: "urgent".into(),
            target: format!("question:{}", q.id),
            workspace_id: q.workspace_id.clone(),
        });
        self.publish_inbox_updated();
        self.bus.publish(EngineEvent::QuestionAsked(QuestionAsked {
            question: q.clone(),
            workspace_id: q.workspace_id.clone(),
        }));
        self.publish_notify(
            "An agent has a question",
            &truncate(&q.question, 120),
            &format!("question:{}", q.id),
        );
    }

    pub(crate) fn publish_ask_user_resolved(&self, id: &str, ans: &UserQuestionAnswer) {
        self.store.remove_inbox_item(&format!("ib-ask-{id}"));
        self.publish_inbox_updated();
        self.bus
            .publish(EngineEvent::QuestionAnswered(QuestionAnswered {
                answer: ans.clone(),
                id: id.to_owned(),
            }));
    }
}

#[cfg(test)]
mod tests;
