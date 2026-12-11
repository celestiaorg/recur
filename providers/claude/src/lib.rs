//! Claude Code provider (headless `claude -p` stream-json).
//!
//! The allowlist translation is documented on [`args`].

pub mod args;
pub mod flags;
#[cfg(test)]
mod go_golden;
pub mod input;
mod proc;
mod runner;
mod sandbox;
pub mod status;
pub mod stream;
#[cfg(feature = "testing")]
pub mod testing;

use std::path::PathBuf;
use std::sync::Arc;

use recur_agent::display::canonical_claude_tool;
use recur_agent::{
    Availability, Flags, HistoryMode, McpTransports, ModelChoice, ModelLogin, PermissionRoute,
    Provider, ProviderCaps, ProviderError, ProviderStatus, SteerSupport, ToolDisplay,
    ToolTransport, TurnContext, TurnRequest, TurnResult,
};
use recur_domain::{PROVIDER_CLAUDE_CODE, Settings, provider_label};

/// How the provider launches `claude`.
#[derive(Debug, Clone)]
pub struct ClaudeConfig {
    /// The executable; empty = `claude` on `PATH`.
    pub bin: String,
    /// Where each running turn records its pid, so the next launch can kill
    /// what a crashed Recur left running; empty = untracked.
    pub turn_pid_dir: PathBuf,
    /// Claude Code's `projects` dir, holding each session's `<id>.jsonl`.
    /// Claude prunes old transcripts (`cleanupPeriodDays`), so a handle
    /// whose file is gone cannot `--resume`; empty = unchecked.
    pub projects_dir: PathBuf,
}

impl Default for ClaudeConfig {
    fn default() -> Self {
        Self {
            bin: String::new(),
            turn_pid_dir: PathBuf::new(),
            projects_dir: PathBuf::new(),
        }
    }
}

/// The production Claude Code provider.
pub struct ClaudeProvider {
    cfg: ClaudeConfig,
    /// The catalog from the last probe that reported models, so
    /// account-only models do not flicker out when a probe fails.
    probed: parking_lot::Mutex<Option<Vec<ModelChoice>>>,
    /// One refresh of the login at a time, for a sandbox's requests.
    refreshing: Arc<tokio::sync::Mutex<()>>,
}

const CAPS: ProviderCaps = ProviderCaps {
    permission: PermissionRoute::McpPromptTool,
    steer: SteerSupport::Live,
    history: HistoryMode::Native,
    tool_transport: ToolTransport::Mcp,
    native_fork: true,
    images: true,
    can_disable_tools: true,
    max_turns: true,
    partials: true,
    user_mcp: McpTransports {
        http: true,
        stdio: true,
    },
    mcp_call_hold: None,
};

impl ClaudeProvider {
    pub fn new(cfg: ClaudeConfig) -> Self {
        Self {
            cfg,
            probed: parking_lot::Mutex::default(),
            refreshing: Arc::default(),
        }
    }

    /// The last good probed catalog, probing only until one succeeds
    /// (schedule validation runs on every save).
    pub async fn known_models(&self, settings: &Settings) -> Vec<ModelChoice> {
        if let Some(last) = self.probed.lock().clone() {
            return last;
        }
        self.models(settings).await.unwrap_or_default()
    }

    /// Kills the turns a crashed Recur left running. Run before any turn: an
    /// orphan keeps appending to the session transcript, and the next
    /// `--resume` follows its stale branch.
    pub async fn reap_stale_turns(&self) {
        proc::reap_stale_turns(&self.cfg.turn_pid_dir).await;
    }

    fn bin(&self) -> &str {
        if self.cfg.bin.is_empty() {
            "claude"
        } else {
            &self.cfg.bin
        }
    }
}

#[async_trait::async_trait]
impl Provider for ClaudeProvider {
    fn id(&self) -> &str {
        PROVIDER_CLAUDE_CODE
    }

    fn label(&self) -> &str {
        provider_label(PROVIDER_CLAUDE_CODE)
    }

    fn caps(&self) -> &ProviderCaps {
        &CAPS
    }

    fn availability(&self, settings: &Settings) -> Availability {
        if settings.provider_enabled(PROVIDER_CLAUDE_CODE) {
            Availability::Ready
        } else {
            Availability::Unavailable("Claude Code is turned off in Settings → Providers".into())
        }
    }

    async fn status(&self, _settings: &Settings) -> ProviderStatus {
        status::probe(self.bin()).await
    }

    /// The pinned list plus any extra models the local CLI reports for the
    /// account.
    async fn models(&self, settings: &Settings) -> Result<Vec<ModelChoice>, ProviderError> {
        let probed = status::probe_models(self.bin()).await;
        if probed.is_empty() {
            return Ok(self.cached_models(settings));
        }
        let models = flags::with_probed(&probed);
        *self.probed.lock() = Some(models.clone());
        Ok(models)
    }

    fn cached_models(&self, _settings: &Settings) -> Vec<ModelChoice> {
        self.probed.lock().clone().unwrap_or_else(flags::catalog)
    }

    fn resolve_model(&self, model: &str, flags: &Flags) -> String {
        flags::resolve_model(model, flags)
    }

    fn context_window(&self, model: &str, flags: &Flags) -> i64 {
        flags::context_window(model, flags)
    }

    fn model_label(&self, model: &str) -> String {
        flags::model_label(model)
    }

    fn oneshot_flags(&self, _model: &str) -> Flags {
        Flags::from([("effort".to_owned(), "low".to_owned())])
    }

    async fn run_turn(
        &self,
        req: TurnRequest,
        cx: TurnContext,
    ) -> Result<TurnResult, ProviderError> {
        runner::run(&self.cfg, req, cx).await
    }

    fn defers_prompt(&self) -> bool {
        true
    }

    /// `<projects>/<project>/<id>.jsonl` and its `<id>/` folder (subagents, tool results).
    fn session_files(&self, handle: &str) -> Option<(PathBuf, Vec<PathBuf>)> {
        let root = &self.cfg.projects_dir;
        if root.as_os_str().is_empty() || handle.contains(['/', '\\', '.']) {
            return None;
        }
        let mut files = Vec::new();
        let projects = std::fs::read_dir(root).into_iter().flatten().flatten();
        for p in projects.filter(|_| !handle.is_empty()) {
            let file = p.path().join(format!("{handle}.jsonl"));
            if file.is_file() {
                files.push(file);
                files.extend(recur_agent::login::files_below(&p.path().join(handle)));
            }
        }
        Some((root.clone(), files))
    }

    /// This machine's Claude Code login, which signs a sandbox's model requests.
    fn login(&self) -> Option<Arc<dyn ModelLogin>> {
        Some(Arc::new(sandbox::ClaudeLogin {
            bin: self.bin().to_owned(),
            refreshing: Arc::clone(&self.refreshing),
        }))
    }

    /// Claude and Codex both persist UUIDs; only Cursor's `agent-` ids are
    /// foreign. A Claude↔Codex switch is caught upstream by the dock-switch
    /// rule (old provider ≠ new provider drops the handle). A handle whose
    /// transcript Claude pruned no longer fits either.
    fn resume_handle_fits(&self, handle: &str) -> bool {
        let h = handle.trim();
        h.is_empty() || (!h.starts_with("agent-") && transcript_kept(&self.cfg.projects_dir, h))
    }

    /// Claude defined most of the common vocabulary; only `Agent` (renamed
    /// from `Task` in v2.1.63) maps back to the subagent card's `Task`.
    fn display_tool(&self, name: &str, input: &str) -> ToolDisplay {
        ToolDisplay {
            name: canonical_claude_tool(name).to_owned(),
            input: input.to_owned(),
        }
    }
}

/// Whether any project under `projects_dir` still holds `<id>.jsonl`. True
/// when the dir is unset or unreadable: only a confirmed miss drops a handle.
fn transcript_kept(projects_dir: &std::path::Path, id: &str) -> bool {
    if projects_dir.as_os_str().is_empty() || id.contains(['/', '\\']) {
        return true;
    }
    let Ok(dirs) = std::fs::read_dir(projects_dir) else {
        return true;
    };
    let file = format!("{id}.jsonl");
    dirs.flatten().any(|d| d.path().join(&file).is_file())
}

/// Moves session `id` (`<id>.jsonl` and its `<id>/` side dir) into the project
/// of `cwd`, where `--resume` looks for it: a chat begun in another directory
/// (the empty agent directory turns once ran in, a worktree that moved)
/// resumes where it runs now.
pub(crate) fn move_transcript(projects_dir: &std::path::Path, cwd: &std::path::Path, id: &str) {
    if projects_dir.as_os_str().is_empty() || id.is_empty() || id.contains(['/', '\\', '.']) {
        return;
    }
    let Ok(real) = std::fs::canonicalize(cwd) else {
        return;
    };
    // simplify: Claude hashes project names over 200 characters; agent dirs
    // stay far shorter, so those are not handled.
    let key: String = real
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let here = projects_dir.join(key);
    let file = format!("{id}.jsonl");
    if here.join(&file).is_file() {
        return;
    }
    let Ok(dirs) = std::fs::read_dir(projects_dir) else {
        return;
    };
    let Some(from) = dirs
        .flatten()
        .map(|d| d.path())
        .find(|d| d.join(&file).is_file())
    else {
        return;
    };
    // Best effort: a session that stays put fails `--resume` with Claude's own error.
    let _ = std::fs::create_dir_all(&here);
    for name in [file, id.to_owned()] {
        let _ = std::fs::rename(from.join(&name), here.join(&name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_moves_to_the_directory_it_resumes_in() {
        let tmp = tempfile::tempdir().unwrap();
        let projects = tmp.path().join("projects");
        let old = projects.join("-Users-me-repo");
        std::fs::create_dir_all(old.join("s1/subagents")).unwrap();
        std::fs::write(old.join("s1.jsonl"), "history").unwrap();
        let cwd = tmp.path().join("agent-cwd/w1");
        std::fs::create_dir_all(&cwd).unwrap();
        move_transcript(&projects, &cwd, "s1");
        let real = std::fs::canonicalize(&cwd).unwrap();
        let key: String = real
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let here = projects.join(key);
        assert_eq!(
            std::fs::read_to_string(here.join("s1.jsonl")).unwrap(),
            "history"
        );
        assert!(here.join("s1/subagents").is_dir());
        assert!(!old.join("s1.jsonl").exists());
        move_transcript(&projects, &cwd, "s1");
        assert!(here.join("s1.jsonl").is_file(), "already there stays");
        let p = ClaudeProvider::new(ClaudeConfig {
            projects_dir: projects.clone(),
            ..Default::default()
        });
        assert!(p.resume_handle_fits("s1"));
    }

    fn script(dir: &std::path::Path, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("claude");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    /// A failed probe keeps the last good list; `known_models` spawns
    /// claude only until a probe succeeds.
    #[tokio::test]
    async fn probed_models_survive_failures_and_cache() {
        let dir = tempfile::tempdir().unwrap();
        let ran = dir.path().join("ran");
        let reply = r#"{"type":"control_response","response":{"request_id":"models","response":{"models":[{"value":"claude-mythos-5-1","displayName":"Mythos 5.1"}]}}}"#;
        let bin = script(
            dir.path(),
            &format!(
                "touch '{}'\n[ -f '{}.off' ] || echo '{reply}'",
                ran.display(),
                ran.display()
            ),
        );
        let p = ClaudeProvider::new(ClaudeConfig {
            bin,
            ..Default::default()
        });
        let set = Settings::default();
        let mythos = |m: &[ModelChoice]| m.iter().any(|m| m.label == "Mythos 5.1");

        assert!(mythos(&p.known_models(&set).await));
        assert!(ran.exists());

        std::fs::remove_file(&ran).unwrap();
        assert!(mythos(&p.known_models(&set).await));
        assert!(!ran.exists(), "spawned despite a cached probe");

        std::fs::write(ran.with_extension("off"), "").unwrap();
        assert!(mythos(&p.models(&set).await.unwrap()));
        assert!(ran.exists());
        assert!(mythos(&p.cached_models(&set)));
    }

    #[test]
    fn availability_and_identity() {
        let p = ClaudeProvider::new(ClaudeConfig::default());
        assert_eq!((p.id(), p.label()), ("claude-code", "Claude Code"));
        assert_eq!(p.availability(&Settings::default()), Availability::Ready);
        let off = Settings {
            disabled_providers: vec!["claude-code".into()],
            ..Default::default()
        };
        assert_eq!(
            p.availability(&off),
            Availability::Unavailable("Claude Code is turned off in Settings → Providers".into())
        );
        assert_eq!(p.caps().permission, PermissionRoute::McpPromptTool);
        assert_eq!(p.oneshot_flags("haiku")["effort"], "low");
    }

    #[test]
    fn resume_handles() {
        let p = ClaudeProvider::new(ClaudeConfig::default());
        assert!(p.resume_handle_fits(""));
        assert!(p.resume_handle_fits("7f0c2c0e-uuid"));
        assert!(!p.resume_handle_fits("agent-123"));
    }

    #[test]
    fn a_pruned_transcript_does_not_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("-Users-me-repo");
        std::fs::create_dir(&proj).unwrap();
        std::fs::write(proj.join("kept.jsonl"), "").unwrap();
        let p = ClaudeProvider::new(ClaudeConfig {
            projects_dir: tmp.path().into(),
            ..Default::default()
        });
        assert!(p.resume_handle_fits("kept"));
        assert!(!p.resume_handle_fits("pruned"));
        let unread = ClaudeProvider::new(ClaudeConfig {
            projects_dir: tmp.path().join("missing"),
            ..Default::default()
        });
        assert!(unread.resume_handle_fits("pruned"));
    }

    #[test]
    fn display_maps_agent_to_task() {
        let p = ClaudeProvider::new(ClaudeConfig::default());
        let d = p.display_tool("Agent", r#"{"x":1}"#);
        assert_eq!((d.name.as_str(), d.input.as_str()), ("Task", r#"{"x":1}"#));
        assert_eq!(p.display_tool("Bash", "{}").name, "Bash");
        assert_eq!(p.display_tool("mcp__recur__Edit", "{}").name, "Edit");
        assert_eq!(
            p.display_tool("mcp__recur__done", "{}").name,
            "mcp__recur__done"
        );
    }
}
