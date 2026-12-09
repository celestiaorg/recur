//! What Recur's own loop (compatible endpoints and ChatGPT) is told of its workspace. Its tools
//! run in process, in the worktree; every other provider is a CLI that runs in the worktree with
//! its own tools and reads the workspace itself (`docs/places.md`, "Native agents").

use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

use recur_agent::{Provider, ToolTransport, TurnRequest};

use super::tools::tools_disabled;
use crate::Engine;

/// What a repo's instruction file gives the prompt at most.
const MAX_INSTRUCTIONS: u64 = 32 << 10;
const MAX_STATUS_LINES: usize = 40;

impl Engine {
    /// Describes the workspace for a provider whose tools run in process.
    pub(super) async fn workspace_turn(&self, req: &mut TurnRequest, p: &dyn Provider) {
        let in_process = p.caps().tool_transport == ToolTransport::InProcess;
        if !in_process || req.worktree.as_os_str().is_empty() || tools_disabled(req) {
            return;
        }
        req.workspace_context = workspace_context(&req.worktree);
        let git = git_state(&req.worktree).await;
        req.turn_append_prompt = [req.turn_append_prompt.trim(), &git]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
    }
}

/// What the model is told of the workspace its tools run in: where, what system, and the repo's
/// instruction files. It holds still for a session; [`git_state`] changes every turn.
pub fn workspace_context(worktree: &Path) -> String {
    let wt = worktree.to_string_lossy();
    let os = std::fs::read_to_string("/etc/os-release").ok();
    let pretty = os.as_deref().and_then(|s| {
        let line = s.lines().find_map(|l| l.strip_prefix("PRETTY_NAME="))?;
        Some(format!(" ({})", line.trim_matches('"')))
    });
    let mut out = format!(
        "## Workspace\n\
         Your Read, Edit, Write, Glob, Grep and Bash tools run in this worktree; use its \
         absolute paths.\n\
         Worktree: {wt}\n\
         Platform: {}/{}{}\n\
         Shell: bash; each Bash call is a fresh shell in the worktree\n\
         Today's date: {}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        pretty.unwrap_or_default(),
        chrono::Local::now().format("%Y-%m-%d"),
    );
    for name in ["CLAUDE.md", "CLAUDE.local.md", "AGENTS.md"] {
        let body = instructions(&worktree.join(name));
        if !body.is_empty() {
            out += &format!("\n\n## Repo instructions ({name})\n{body}");
        }
    }
    out
}

/// The worktree's branch and changes now, sent with every turn.
pub async fn git_state(worktree: &Path) -> String {
    let status = git_status(worktree).await;
    let mut lines = status.lines();
    let Some(branch) = lines.next().and_then(|l| l.strip_prefix("## ")) else {
        return String::new();
    };
    let mut out = format!("## Git\nBranch: {branch}");
    let changes: Vec<&str> = lines.collect();
    if !changes.is_empty() {
        let shown = changes.len().min(MAX_STATUS_LINES);
        out += &format!("\nStatus:\n{}", changes[..shown].join("\n"));
        if changes.len() > shown {
            out += &format!("\n… and {} more", changes.len() - shown);
        }
    }
    out
}

async fn git_status(worktree: &Path) -> String {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C")
        .arg(worktree)
        .args(["status", "--short", "--branch"])
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(5), cmd.output()).await;
    match out {
        Ok(Ok(o)) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => String::new(),
    }
}

/// A regular file's text, up to [`MAX_INSTRUCTIONS`]: a symlink could point at a secret.
fn instructions(path: &Path) -> String {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => {}
        _ => return String::new(),
    }
    let mut b = Vec::new();
    if let Ok(f) = std::fs::File::open(path) {
        let _ = f.take(MAX_INSTRUCTIONS).read_to_end(&mut b);
    }
    String::from_utf8_lossy(&b).trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_a_provider_whose_tools_run_in_process_is_told_of_the_workspace() {
        let repo = crate::testing::init_repo();
        std::fs::write(Path::new(&repo.path).join("AGENTS.md"), "Use tabs.").unwrap();
        let te = crate::testing::TestEngine::new(None);
        let turn = || TurnRequest {
            worktree: repo.path.clone().into(),
            ..TurnRequest::default()
        };
        let mut cli = turn();
        let scripted = recur_agent::testing::ScriptedProvider::new(vec![]);
        te.engine.workspace_turn(&mut cli, &scripted).await;
        assert_eq!(cli, turn());

        let compatible = recur_provider_compatible::CompatibleProvider::new(Default::default());
        let mut req = turn();
        te.engine.workspace_turn(&mut req, &compatible).await;
        assert_eq!(req.worktree, Path::new(&repo.path));
        assert!(
            req.workspace_context
                .contains(&format!("Worktree: {}", repo.path))
                && req.workspace_context.contains("Use tabs."),
            "{}",
            req.workspace_context
        );
        assert!(
            req.turn_append_prompt.starts_with("## Git\nBranch: main")
                && req.turn_append_prompt.contains("?? AGENTS.md"),
            "the changing part rides with the turn: {}",
            req.turn_append_prompt
        );
    }

    #[tokio::test]
    async fn the_workspace_is_described_with_its_instructions() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "Use tabs.").unwrap();
        std::fs::write(dir.path().join("CLAUDE.md"), "Be brief.").unwrap();
        let text = workspace_context(dir.path());
        assert!(text.contains(&format!("Worktree: {}", dir.path().display())));
        assert!(text.contains("Platform: "));
        assert!(text.contains("## Repo instructions (AGENTS.md)\nUse tabs."));
        assert!(text.contains("## Repo instructions (CLAUDE.md)\nBe brief."));
        assert!(!text.contains("CLAUDE.local.md"));
    }
}
