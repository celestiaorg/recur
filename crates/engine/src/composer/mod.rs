//! The host-side composer expansion: a leading `/slash` prompt action through
//! the bundles, then `@file`, `/skill`, `@terminal` and `@artifact` wrapping
//! with raw regions masked, then `@workspace` / `@project` snapshots.

pub mod artifacts;
pub mod files;
pub mod raw;
pub mod skills;
pub mod terminals;

use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

use recur_bundles::{Catalog, PromptAction, PromptResult, PromptRunContext, RunCtx};
use recur_domain::Workspace;
use regex::Regex;
use tokio_util::sync::CancellationToken;

use crate::briefing::workspace_title;
use crate::terminals::TerminalSource;
use crate::text::truncate;
use crate::view::mentions::{RefKind, ref_at_hits};
use crate::view::prompts::{params_from_args, parse_committed_prompt_line, prompt_takes_args};
use crate::{Engine, EngineError};

/// `@workspace` / `@project` snapshots one message attaches.
const MAX_REF_SNAPSHOTS: usize = 3;

/// One snapshot's cap.
const REF_SNAPSHOT_MAX: usize = 6000;

/// A leading `/slash` action ran and produced no wire prompt. Loop turns
/// treat it as on_fail; PA*/Maestro sends treat it as a no-send success.
pub const ERR_EMPTY_PROMPT_ACTION: &str = "prompt action returned no prompt";

/// Options for [`Engine::expand_composer`].
#[derive(Default, Clone)]
pub struct ExpandOpts {
    pub worktree: String,
    pub workspace_id: String,
    /// Loop turns ignore the Settings disabled-prompt list.
    pub ignore_disabled: bool,
    /// The bundle catalog to look up actions in (discovered when `None`).
    pub catalog: Option<Catalog>,
}

/// The wire prompt after the slash action and the host wrap.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpandResult {
    pub prompt: String,
    pub display: String,
    pub ran_action: bool,
    pub fresh_session: bool,
}

/// A failed expansion: `result` keeps what was known (an action ran, its
/// display and fresh_session) for the caller's failure path.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{error}")]
pub struct ExpandError {
    pub error: EngineError,
    pub result: ExpandResult,
}

impl ExpandError {
    /// The action ran and returned nothing to send.
    pub fn is_empty_prompt_action(&self) -> bool {
        self.error.0 == ERR_EMPTY_PROMPT_ACTION
    }
}

/// A composer-leading `/name` with nothing but whitespace after it (the
/// composer's prompt-action query rule, `crate::view::prompts::prompt_action_query_at`).
static LEADING_SLASH_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^/([A-Za-z0-9][A-Za-z0-9_-]*)\s*$").expect("leading slash pattern")
});

/// The action token of a composer that is only `/name`.
pub fn leading_prompt_slash(text: &str) -> Option<String> {
    LEADING_SLASH_TOKEN
        .captures(text.trim())
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
}

/// `@file` and `/skill` wrapping only, raw regions skipped.
/// `enabled` filters skill activation.
pub fn wrap_composer_dialect(
    text: &str,
    worktree: &str,
    enabled: Option<&dyn Fn(&str) -> bool>,
) -> String {
    wrap_composer(text, worktree, "", Path::new(""), enabled, None)
}

/// The full host wrap: `@file`, `/skill`, then `@terminal` snapshots and
/// `@artifact` bodies (taken from the pre-wrap composer, so a SKILL.md that
/// documents `@terminal` cannot attach anything), raw regions restored.
pub fn wrap_composer(
    text: &str,
    worktree: &str,
    workspace_id: &str,
    data_dir: &Path,
    enabled: Option<&dyn Fn(&str) -> bool>,
    terms: Option<&dyn TerminalSource>,
) -> String {
    let (masked, regions) = raw::mask_raw_regions(text);
    // Restored raw bodies may legitimately quote the markers; only the
    // scannable text loses strays.
    let masked = raw::strip_stray_raw_markers(&masked);
    let mentions = terminals::collect_terminal_mentions(&masked);
    let mut arts = artifacts::collect_artifact_mentions(&masked);
    let mut art_list = Vec::new();
    if !workspace_id.is_empty() && masked.contains('@') {
        art_list = crate::artifacts::list_artifacts(data_dir, workspace_id).unwrap_or_default();
        arts.extend(artifacts::collect_loose_artifact_title_mentions(
            &masked, &art_list,
        ));
    }
    let out = files::wrap_attached_file_mentions(&masked, worktree);
    let out = skills::wrap_activated_skills(&out, worktree, enabled);
    let out = terminals::attach_terminal_mentions(&out, &mentions, workspace_id, terms);
    let out = artifacts::attach_artifact_mentions(&out, &arts, &art_list, data_dir);
    raw::unmask_raw_regions(&out, &regions)
}

impl Engine {
    /// The one host-side expand for PA*/Maestro sends and loop specialists:
    /// a leading `[[prompt]]` slash (when it matches an action) then the
    /// host wrap. The action's mode routing is inert here: the caller
    /// already picked the role.
    pub async fn expand_composer(
        &self,
        cancel: &CancellationToken,
        text: &str,
        opts: ExpandOpts,
    ) -> Result<ExpandResult, ExpandError> {
        let raw = text.to_owned();
        let mut text = text.to_owned();
        let mut res = ExpandResult::default();
        if let Some((slash, args)) = parse_committed_prompt_line(&text)
            && let Some(p) =
                self.lookup_prompt_action(&slash, opts.ignore_disabled, opts.catalog.as_ref())
            && (args.is_empty() || prompt_takes_args(Some(&p)))
        {
            res.ran_action = true;
            res.fresh_session = p.fresh_session;
            let out = self
                .run_prompt_action(cancel, &p, &opts, &args)
                .await
                .map_err(|e| ExpandError {
                    error: e,
                    result: res.clone(),
                })?;
            res.display = out.display;
            text = out.prompt;
            if text.trim().is_empty() {
                return Err(ExpandError {
                    error: EngineError(ERR_EMPTY_PROMPT_ACTION.into()),
                    result: res,
                });
            }
        }
        let ws = opts.workspace_id.clone();
        let enabled = |name: &str| self.skill_enabled_for_workspace(&ws, name);
        let out = wrap_composer(
            &text,
            &opts.worktree,
            &opts.workspace_id,
            &self.data_dir,
            Some(&enabled),
            self.terminals.as_deref(),
        );
        let out = self.attach_ref_mentions(&text, &out).await;
        res.prompt = crate::view::composer::expand_quotes(&out).into_owned();
        if res.display.is_empty() && res.prompt != raw {
            res.display = raw;
        }
        Ok(res)
    }

    /// Prepends what the `@workspace:<id>` / `@project:<id>` chips in `text`
    /// (raw regions skipped) point at to `out`: a workspace's live report, a
    /// project's id, base branch and open workspaces.
    pub(crate) async fn attach_ref_mentions(&self, text: &str, out: &str) -> String {
        let (masked, _) = raw::mask_raw_regions(text);
        let mut seen = HashSet::new();
        let refs: Vec<(RefKind, String)> = ref_at_hits(&masked)
            .into_iter()
            .map(|h| (h.kind, h.id.to_owned()))
            .filter(|r| seen.insert(r.clone()))
            .take(MAX_REF_SNAPSHOTS)
            .collect();
        if refs.is_empty() {
            return out.to_owned();
        }
        let mut b = String::from(
            "<system_instruction>\nThe user mentioned these Recur workspaces and projects; each snapshot is from when they sent this message. A workspace's worktree is not yours: do not edit it.\n",
        );
        for (kind, id) in refs {
            b.push_str(&format!(
                "\n### @{}:{}\n",
                kind.keyword(),
                terminals::scrub_instruction_text(&id)
            ));
            let body = match kind {
                RefKind::Workspace if self.store.workspace(&id).is_some() => {
                    self.read_workspace_from_app(&id, false).await
                }
                RefKind::Project => self.project_snapshot(&id),
                RefKind::Workspace => String::new(),
            };
            if body.is_empty() {
                b.push_str("(not found)\n");
            } else {
                b.push_str(&terminals::fence_snapshot(&truncate(
                    &body,
                    REF_SNAPSHOT_MAX,
                )));
            }
        }
        b.push_str("</system_instruction>\n\n");
        b.push_str(out);
        b
    }

    fn project_snapshot(&self, id: &str) -> String {
        let Some(p) = self.store.project(id) else {
            return String::new();
        };
        let mut b = format!(
            "Project {} (id {}), repo {}, base branch {}.",
            p.name, p.id, p.repo_path, p.base_branch
        );
        let open: Vec<_> = self
            .store
            .workspaces()
            .into_iter()
            .filter(|w| w.project_id == p.id && !w.archived)
            .collect();
        if !open.is_empty() {
            b.push_str("\nOpen workspaces:");
            for w in open {
                b.push_str(&format!(
                    "\n- {} {:?} ({})",
                    w.id,
                    workspace_title(&w),
                    w.state.as_str()
                ));
            }
        }
        b
    }

    /// The prompt action for a slash token, unless disabled in Settings.
    pub fn lookup_prompt_action(
        &self,
        slash: &str,
        ignore_disabled: bool,
        cat: Option<&Catalog>,
    ) -> Option<PromptAction> {
        let discovered;
        let cat = match cat {
            Some(c) => c,
            None => {
                discovered = self.discover_loop_catalog().ok()?;
                &discovered
            }
        };
        let p = recur_bundles::find_prompt_by_slash(&cat.prompts, slash)?;
        if !ignore_disabled && self.settings().disabled_bundle_prompts.contains(&p.id) {
            return None;
        }
        Some(p.clone())
    }

    pub(crate) async fn run_prompt_action(
        &self,
        cancel: &CancellationToken,
        p: &PromptAction,
        opts: &ExpandOpts,
        args: &str,
    ) -> Result<PromptResult, EngineError> {
        let cache = self.data_dir.join("BundleCache");
        std::fs::create_dir_all(&cache).map_err(|e| EngineError(e.to_string()))?;
        let mut rc = self.prompt_run_context(&opts.workspace_id, &opts.worktree, p);
        rc.args = args.to_owned();
        rc.params = params_from_args(Some(p), args);
        let discovered;
        let cat = match &opts.catalog {
            Some(c) => Some(c),
            None => {
                discovered = self.discover_loop_catalog().ok();
                discovered.as_ref()
            }
        };
        if let Some(cat) = cat {
            rc.bundle_settings =
                recur_bundles::bundle_setting_values(&cat.settings, &p.bundle_id, self.settings());
        }
        recur_bundles::run_prompt(
            &RunCtx::with_cancel(cancel.clone()),
            &cache.to_string_lossy(),
            p,
            rc,
        )
        .await
        .map_err(|e| EngineError(e.to_string()))
    }

    /// The run context of a `[[prompt]]` action in a workspace.
    pub fn prompt_run_context(
        &self,
        workspace_id: &str,
        worktree: &str,
        prompt: &PromptAction,
    ) -> PromptRunContext {
        let mut rc = PromptRunContext {
            workspace_id: workspace_id.to_owned(),
            worktree: worktree.to_owned(),
            work_dir: worktree.to_owned(),
            bundle_support: prompt.bundle_dir.clone(),
            tab_size: 4,
            soft_tabs: true,
            ..PromptRunContext::default()
        };
        if let Some(ws) = self.store.workspace(workspace_id) {
            rc.project_id = ws.project_id.clone();
            rc.port = ws.port;
            rc.base_branch = ws.base_branch.trim().to_owned();
            if let Some(proj) = self.store.project(&ws.project_id) {
                if rc.base_branch.is_empty() {
                    rc.base_branch = proj.base_branch.trim().to_owned();
                }
                rc.update_base_method =
                    recur_domain::effective_update_base_method(&proj, &self.settings())
                        .as_str()
                        .to_owned();
                rc.conventional_commits =
                    recur_domain::effective_conventional_commits(&proj, &self.settings());
            }
            self.fill_prompt_pr(&mut rc, &ws);
        }
        rc
    }

    /// Stamps the workspace's open PR (a PR chat host's PR) on a prompt run,
    /// so `/fix-checks`, `/address-review` and `/open-pr` need not guess and
    /// `/review` reviews the PR's diff, not the checkout's.
    pub fn fill_prompt_pr(&self, rc: &mut PromptRunContext, ws: &Workspace) {
        let pr = if ws.is_pr_chat_host() {
            rc.pr_host = true;
            rc.surface = "github_pr".into();
            self.store.pr(ws.host_pr_id.trim())
        } else {
            self.store
                .pr_by_workspace(&ws.id)
                .filter(|p| p.state != "Merged" && p.group != "merged")
        };
        let Some(pr) = pr else {
            return;
        };
        rc.pr_source = pr.source.as_str().to_owned();
        rc.pr_url = pr.url;
        rc.pr_title = pr.title;
        rc.pr_base = pr.base.trim().to_owned();
        rc.pr_branch = pr.branch.trim().to_owned();
        // A Local fallback (the forge create failed) leaves /open-pr
        // runnable so the agent can retry.
        if crate::prs::is_forge_source(&pr.source) {
            rc.pr_id = pr.id;
        }
        rc.pr_number = pr.number;
    }
}

#[cfg(test)]
mod tests;
