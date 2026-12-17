//! The `create_workspace` tool: an Agent chat or Ask Recur starts a fresh
//! workspace (triage schedules, one workspace per issue). A different
//! `model` from the picker catalog wins (with its default flags); otherwise
//! model and flags follow Settings (the calling chat's pick, or the mode's
//! default); Simplify follows the calling chat. Idempotent on title, so a recurring schedule
//! cannot fan out the same issue twice. By default a workspace in the
//! caller's project is a merge-back child of the caller; Ask Recur (no
//! calling workspace) always creates standalone ones.

use std::sync::Arc;
use std::time::Duration;

use recur_agent::attach::sanitize_attachment_id;
use recur_agent::catalog::{ModelGroup, default_flags_from_dims};
use recur_agent_tools::CreateWorkspaceRequest;
use recur_domain::{
    CHAT_MODE_AGENT, CHAT_MODE_LOOP, CHILD_WORKSPACE_MODEL_AGENT, CHILD_WORKSPACE_MODEL_MODE,
    ChatAttachment, ChildFanOut, Settings, Workspace, normalize_chat_mode, parse_model_ref,
};

use crate::Engine;
use crate::app_chat::APP_CHAT_ATTACHMENTS_ID;
use crate::attachments::user_images_by_ids;
use crate::schedules::PromptLaunch;
use crate::text::equal_fold;

/// Whether the new workspace is a merge-back child of the caller. Yes by
/// default; standalone when asked, when the caller is a scheduled run (its
/// branch is scratch), when mode is loop (a loop ships its own PR), when
/// a base branch was named, or in another project. A child cannot create
/// workspaces; a child needs a caller with a branch and worktree in the same
/// project.
pub fn want_child(
    caller: &Workspace,
    req: &CreateWorkspaceRequest,
    mode: &str,
    project_id: &str,
) -> Result<bool, String> {
    if !caller.parent_id.trim().is_empty() {
        return Err("a child workspace cannot create workspaces".into());
    }
    let child = match req.standalone {
        Some(s) => !s,
        None => {
            caller.schedule_id.is_empty()
                && project_id == caller.project_id
                && mode != CHAT_MODE_LOOP
                && req.base_branch.trim().is_empty()
        }
    };
    if !child {
        return Ok(false);
    }
    if project_id != caller.project_id
        || caller.branch.trim().is_empty()
        || caller.worktree_path.trim().is_empty()
    {
        return Err("a child workspace needs a calling workspace with a branch and worktree in the same project; pass standalone=true".into());
    }
    Ok(true)
}

fn catalog_refs(groups: &[ModelGroup]) -> Vec<&str> {
    groups
        .iter()
        .flat_map(|g| &g.models)
        .map(|m| m.model_ref.as_str())
        .collect()
}

/// The list-time addendum to create_workspace's description: the `model`
/// values and when to pass one under the current setting.
pub fn create_workspace_model_note(
    set: &Settings,
    groups: &[ModelGroup],
    from_app: bool,
) -> String {
    let refs = catalog_refs(groups);
    let list = if refs.is_empty() {
        String::new()
    } else {
        format!("Available models: {}. ", refs.join(", "))
    };
    let how = if set.effective_child_workspace_model() != CHILD_WORKSPACE_MODEL_AGENT {
        "Set model only when the human named a model for this child; otherwise omit it and Settings decide."
    } else if from_app {
        "Choose the model that fits each workspace's task; omit to use that mode's default model."
    } else {
        "Choose the model that fits each child's task; omit to use this chat's model."
    };
    format!("{list}{how}")
}

impl Engine {
    /// Services push the model picker's catalog here whenever they build it.
    pub fn set_model_catalog(&self, groups: Vec<ModelGroup>) {
        *self.model_catalog.lock() = groups;
    }

    pub fn create_workspace_model_note(&self, caller_workspace_id: &str) -> String {
        create_workspace_model_note(
            &self.settings(),
            &self.model_catalog.lock(),
            caller_workspace_id.is_empty(),
        )
    }

    /// Host `create_workspace`.
    pub async fn create_workspace_from_chat(
        &self,
        caller_workspace_id: &str,
        caller_code: &str,
        req: CreateWorkspaceRequest,
    ) -> String {
        if self.is_shutting_down() {
            return "create_workspace: Recur is closing".into();
        }
        let title = req.title.trim().to_owned();
        let prompt = req.prompt.trim().to_owned();
        if title.is_empty() || prompt.is_empty() {
            return "create_workspace: title and prompt are required".into();
        }
        let caller = match caller_workspace_id {
            "" => None,
            id => match self.store.workspace(id) {
                Some(w) => Some(w),
                None => return "create_workspace: calling workspace not found".into(),
            },
        };
        let want = match (req.project_id.trim(), &caller) {
            ("", Some(c)) => c.project_id.as_str(),
            (p, _) => p,
        };
        let projects = self.store.projects().unwrap_or_default();
        let Some(proj) = projects
            .iter()
            .find(|p| !want.is_empty() && (p.id == want || equal_fold(&p.name, want)))
            .cloned()
        else {
            let known: Vec<String> = projects
                .iter()
                .map(|p| format!("{} ({})", p.name, p.id))
                .collect();
            return format!(
                "create_workspace: project {want:?} not found; projects: {}",
                known.join(", ")
            );
        };
        let project_id = proj.id.clone();
        let source = match caller_workspace_id {
            "" => APP_CHAT_ATTACHMENTS_ID,
            id => id,
        };
        let imgs = user_images_by_ids(&self.data_dir, source, &req.attachments);
        if let Some(id) = req
            .attachments
            .iter()
            .find(|id| !imgs.iter().any(|i| i.id == sanitize_attachment_id(id)))
        {
            return format!("create_workspace: no attached image {id} in this chat");
        }
        let mode = match normalize_chat_mode(&req.mode) {
            "" => CHAT_MODE_AGENT,
            m => m,
        };
        let mut l = PromptLaunch {
            project_id: project_id.clone(),
            name: title.clone(),
            prompt,
            mode: mode.to_owned(),
            base_branch: req.base_branch.trim().to_owned(),
            attachments: imgs
                .into_iter()
                .map(|i| ChatAttachment {
                    id: i.id,
                    name: i.name,
                    mime: i.mime,
                    data: i.data,
                })
                .collect(),
            ..PromptLaunch::default()
        };
        let child = match caller
            .as_ref()
            .map(|c| want_child(c, &req, mode, &project_id))
        {
            None => false,
            Some(Ok(c)) => c,
            Some(Err(reason)) => return format!("create_workspace: {reason}"),
        };
        if let Some(c) = caller.as_ref().filter(|_| child) {
            l.base_branch = c.branch.clone();
        }
        if l.base_branch.is_empty() {
            l.base_branch = proj.base_branch.clone();
        }
        let exists = tokio::time::timeout(
            Duration::from_secs(5),
            self.git_manager(&proj.repo_path)
                .base_branch_exists(&l.base_branch),
        )
        .await
        .unwrap_or(false);
        if !exists {
            return format!(
                "create_workspace: base branch {:?} not found in {}",
                l.base_branch, proj.name
            );
        }
        if mode == CHAT_MODE_LOOP {
            match self.resolve_guard(&req.loop_id, &req.policy_id, &self.store.policy().autonomy) {
                Ok(g) => {
                    l.loop_id = g.loop_def.id;
                    l.policy_id = g.policy.id;
                }
                Err(reason) => return format!("create_workspace: {reason}"),
            }
        }
        let set = self.settings();
        if caller.is_none() || set.effective_child_workspace_model() == CHILD_WORKSPACE_MODEL_MODE {
            (l.model, l.flags) = set.model_for_chat_mode(mode);
        } else {
            (l.model, l.flags, _) = self.workspace_chat_selection(caller_workspace_id, caller_code);
        }
        if !req.model.is_empty() && req.model != parse_model_ref(&l.model).to_string() {
            let groups = self.model_catalog.lock();
            match groups
                .iter()
                .flat_map(|g| &g.models)
                .find(|m| m.model_ref == req.model)
            {
                Some(m) => {
                    (l.model, l.flags) = (m.model_ref.clone(), default_flags_from_dims(&m.flags))
                }
                // simplify: before the first catalog build, Settings vet the provider only.
                None if groups.is_empty() && !set.model_ref_unavailable(&req.model, false) => {
                    (l.model, l.flags) = (req.model.clone(), Default::default())
                }
                None => {
                    return format!(
                        "create_workspace: model {:?} is not available; use one of: {}",
                        req.model,
                        catalog_refs(&groups).join(", ")
                    );
                }
            }
        }
        l.simplify = self.chat_simplify(caller_workspace_id, caller_code);
        let _sched = self.schedule.lock().await;
        if self.is_shutting_down() {
            return "create_workspace: Recur is closing".into();
        }
        for w in self.store.workspaces() {
            if w.project_id == project_id
                && !w.archived
                && !w.is_main
                && equal_fold(w.goal.trim(), &title)
            {
                return format!(
                    "Workspace {} already exists for {:?}; not creating a duplicate.",
                    w.id, title
                );
            }
        }
        let wave = if child {
            self.chat_child_wave(caller_workspace_id, caller_code)
        } else {
            0
        };
        let base = l.base_branch.clone();
        let from_app = caller.is_none();
        let link: Option<crate::schedules::LinkFn<'_>> = (child || from_app).then(|| {
            let (store, parent, code, mode) = (
                Arc::clone(&self.store),
                caller_workspace_id.to_owned(),
                caller_code.to_owned(),
                mode.to_owned(),
            );
            Box::new(move |ws_id: &str| {
                store.update_workspace(ws_id, |w| {
                    w.parent_id.clone_from(&parent);
                    w.fan_out = Some(ChildFanOut {
                        chat: code.clone(),
                        mode: mode.clone(),
                        wave,
                        ..ChildFanOut::default()
                    });
                });
                Ok(())
            }) as crate::schedules::LinkFn<'_>
        });
        let (log_title, log_caller) = (title.clone(), caller_workspace_id.to_owned());
        let id = match self
            .launch_prompt_workspace(
                l,
                link,
                Arc::new(move |status: &str, detail: &str| {
                    tracing::info!(
                        "recur: create_workspace {log_title} from {log_caller}: {status} {detail}"
                    );
                }),
            )
            .await
        {
            Ok(id) => id,
            Err(e) => return format!("create_workspace: {e}"),
        };
        if child {
            if let Some(ws) = self.store.workspace(&id) {
                self.emit_child_card(caller_workspace_id, &ws);
            }
            self.spawn_chat_child_watcher(caller_workspace_id, &id);
            return format!(
                "Created subagent {id} ({:?}) as a child workspace off {base}; its {mode} chat is running the prompt. This turn does not wait: when it finishes you get a new turn here with its report, then read_child, merge_child, or archive_child it.",
                title
            );
        }
        if from_app {
            self.spawn_app_report_watcher(&id);
            return format!(
                "Created workspace {id} ({:?}) in {} from {base}; its {mode} chat is running the prompt. This turn does not wait: when it finishes you get a new turn here with its report.",
                title, proj.name
            );
        }
        format!(
            "Created workspace {id} ({:?}) in {} from {base}; its {mode} chat is running the prompt. It appears in the sidebar as it allocates.",
            title, proj.name
        )
    }
}
