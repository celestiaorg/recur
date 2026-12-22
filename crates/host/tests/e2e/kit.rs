//! The providers the scenarios run on: Recur's own harness, and with `RECUR_E2E_CLIS=1` the
//! installed Claude Code and Codex CLIs, the mock model behind them, temp logins and no way out of
//! the machine.

use std::path::Path;

use serde_json::{Value, json};

use crate::desk::Desk;
use crate::host::Host;
use crate::model::{Model, Say};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kit {
    Harness,
    Claude,
    Codex,
}

/// A host with one client and one project on it.
pub struct Stage {
    pub model: Model,
    pub host: Host,
    pub addr: String,
    pub desk: Desk,
    pub project: recur_domain::Project,
}

fn cli(name: &str) -> Option<std::path::PathBuf> {
    let home = std::env::home_dir()?;
    let mut dirs = vec![home.join(".local/bin"), "/opt/homebrew/bin".into()];
    dirs.extend(std::env::split_paths(&std::env::var_os("PATH")?));
    let path = dirs.iter().map(|d| d.join(name)).find(|p| p.exists())?;
    path.canonicalize().ok()
}

/// Nothing of the operator's reaches the CLIs: read back what the host's children get.
fn assert_clean(root: &Path, env: &[(String, String)]) {
    let out = crate::host::confined(root, "/usr/bin/env", env)
        .output()
        .expect("env");
    let vars = String::from_utf8_lossy(&out.stdout).into_owned();
    for line in vars.lines() {
        let (name, value) = line.split_once('=').unwrap_or((line, ""));
        let secret = ["KEY", "TOKEN", "SECRET", "AUTH", "PASSWORD"];
        let mock = value == "sk-mock" || name.starts_with("GIT_") || name.is_empty();
        assert!(
            mock || !secret.iter().any(|s| name.contains(s)),
            "{name} in the environment"
        );
        if let Some(home) = std::env::home_dir() {
            let home = home.display().to_string();
            assert!(
                home.len() < 2 || name == "RECUR_CODEX" || !value.contains(&home),
                "{name}={value}"
            );
        }
    }
    if cfg!(target_os = "macos")
        && let Some(home) = std::env::home_dir()
    {
        for private in [".claude", ".codex", ".ssh", "Library/Keychains"] {
            let path = home.join(private);
            let seen = crate::host::confined(root, "/bin/ls", env)
                .arg(&path)
                .output()
                .expect("ls");
            assert!(!seen.status.success(), "{} is readable", path.display());
        }
        let out = crate::host::confined(root, "/usr/bin/curl", env)
            .args(["-sS", "-m", "3", "--noproxy", "*", "https://1.1.1.1"])
            .output()
            .expect("curl");
        assert!(!out.status.success(), "the network is reachable");
    }
}

impl Kit {
    /// Whether to run on it: the CLIs only when asked for, since an update of theirs is nothing
    /// a change here broke, and only where the sandbox is.
    pub fn here(self) -> bool {
        let sandboxed = cfg!(target_os = "macos") && std::env::var_os("RECUR_E2E_CLIS").is_some();
        match self {
            Self::Harness => true,
            Self::Claude => sandboxed && cli("claude").is_some(),
            Self::Codex => sandboxed && cli("codex").is_some(),
        }
    }

    pub async fn stage(self, bypass: bool) -> Stage {
        let model = Model::start().await;
        let mut host = Host::start_with(|root| {
            let env = self.env(root, &model.url);
            assert_clean(root, &env);
            env
        });
        let addr = host.listen();
        let repo = host.repo("repo");
        let desk = Desk::pair(&host, &format!("ws://{addr}")).await;
        desk.use_model(&model, bypass).await;
        self.configure(&desk).await;
        let project = desk.project(&repo).await;
        Stage {
            model,
            host,
            addr,
            desk,
            project,
        }
    }

    pub fn env(self, root: &Path, url: &str) -> Vec<(String, String)> {
        let var = |k: &str, v: &str| (k.to_owned(), v.to_owned());
        match self {
            Self::Harness => Vec::new(),
            Self::Claude => {
                let bin = root.join("home/.local/bin");
                std::fs::create_dir_all(&bin).expect("bin");
                std::os::unix::fs::symlink(cli("claude").expect("claude"), bin.join("claude"))
                    .expect("link");
                // Recur allowlists Bash for Claude Code; an ask rule wins over that.
                let config = root.join("claude");
                std::fs::create_dir_all(&config).expect("config");
                let rules = r#"{"permissions":{"ask":["Bash(touch:*)"]}}"#;
                std::fs::write(config.join("settings.json"), rules).expect("settings");
                let config = config.display().to_string();
                vec![
                    var("ANTHROPIC_BASE_URL", url),
                    var("ANTHROPIC_API_KEY", "sk-mock"),
                    var("CLAUDE_CONFIG_DIR", &config),
                    var("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
                    var("DISABLE_AUTOUPDATER", "1"),
                ]
            }
            Self::Codex => {
                let home = root.join("data/codex-home");
                std::fs::create_dir_all(&home).expect("codex home");
                let config = format!(
                    "model_provider = \"mock\"\n\
                     check_for_update_on_startup = false\n\
                     [model_providers.mock]\nname = \"mock\"\nbase_url = \"{url}/v1\"\n\
                     wire_api = \"responses\"\nrequest_max_retries = 0\n\
                     [analytics]\nenabled = false\n"
                );
                std::fs::write(home.join("config.toml"), config).expect("config");
                let bin = cli("codex").expect("codex").display().to_string();
                vec![var("RECUR_CODEX", &bin)]
            }
        }
    }

    pub async fn configure(self, desk: &Desk) {
        let model = self.model();
        let s = desk.machine().settings;
        let mut set = s.get_settings().await.expect("settings");
        for m in [
            &mut set.model_agent,
            &mut set.model_plan,
            &mut set.model_review,
        ] {
            *m = model.into();
        }
        set.codex_api_key = "sk-mock".into();
        s.set_settings(&set).await.expect("saved");
    }

    pub fn model(self) -> &'static str {
        match self {
            Self::Harness => "mock/m1",
            Self::Claude => "claude-code/claude-sonnet-5-5",
            Self::Codex => "codex/gpt-5.5-codex",
        }
    }

    /// A shell command.
    pub fn bash(self, command: &str) -> Say {
        match self {
            // At its end a turn kills what Codex did not wait for.
            Self::Codex => Say::Call(
                "exec_command",
                json!({"cmd": command, "yield_time_ms": 30_000}),
            ),
            _ => Say::Call(
                "Bash",
                json!({"command": command, "description": "Run a command"}),
            ),
        }
    }

    /// A shell command that needs approval.
    pub fn asking(self, command: &str) -> Say {
        match self {
            Self::Codex => Say::Call(
                "exec_command",
                json!({"cmd": command, "sandbox_permissions": "require_escalated",
                    "justification": "Run it?"}),
            ),
            _ => self.bash(command),
        }
    }

    /// One of Recur's own tools.
    pub fn recur(self, tool: &'static str, args: Value) -> Say {
        let name = match self {
            Self::Harness => tool.to_owned(),
            Self::Claude => format!("mcp__recur__{tool}"),
            Self::Codex => format!("mcp__recur/{tool}"),
        };
        Say::Call(name.leak(), args)
    }
}

/// Runs `f` on every provider that is installed, and says which.
pub fn each(kits: &[Kit], f: impl AsyncFn(Kit)) {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    for kit in kits.iter().copied().filter(|k| k.here()) {
        println!("on {kit:?}");
        rt.block_on(f(kit));
    }
}
