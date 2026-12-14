//! `TerminalService`: the Observatory's terminal dock over
//! `recur_term::Manager`. It resolves a workspace to a directory and otherwise
//! forwards; coalescing, flow control and replay live in the term crate.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use recur_term::{Info as TermInfo, OpenOptions};

use super::rt::{own, rt};
use super::terminal_persist::Chrome;
use super::{AppServices, ClientId, err};
use crate::api::{GLOBAL_TERMINALS, TerminalDockChrome, TerminalService, WorkspacePort};
use crate::{Error, Result};

/// How long a look at the ports stands: many connections may ask at once.
const PORTS_AGE: Duration = Duration::from_secs(1);

/// The ports last seen, by workspace.
pub(crate) type Ports = tokio::sync::Mutex<HashMap<String, (Instant, Vec<WorkspacePort>)>>;

/// Whether something answers at a loopback port.
async fn answers(port: u16) -> bool {
    for ip in [
        IpAddr::from(Ipv4Addr::LOCALHOST),
        Ipv6Addr::LOCALHOST.into(),
    ] {
        let dial = tokio::net::TcpStream::connect((ip, port));
        if matches!(tokio::time::timeout(PORTS_AGE, dial).await, Ok(Ok(_))) {
            return true;
        }
    }
    false
}

fn dir_exists(p: &str) -> bool {
    !p.is_empty() && std::fs::metadata(p).is_ok_and(|m| m.is_dir())
}

impl AppServices {
    /// Terminals run in a PTY owner from now on and outlive this process; the ones it already
    /// has are taken over. `exe` is the binary started as the owner when none runs. On Linux
    /// each gets the memory cap the environment sets (`recur_term::memory`).
    pub fn keep_terminals(&self, exe: Option<std::path::PathBuf>) {
        let memory = recur_term::memory::Limits::from_env().unwrap_or_else(|e| {
            tracing::warn!("terminal: {e}; terminals get no memory cap");
            recur_term::memory::Limits::default()
        });
        let n = self.term.use_owner(self.data_dir(), exe, memory);
        if n > 0 {
            tracing::info!("terminal: took over {n} terminals");
        }
    }

    /// The directory a workspace's shells start in: the same
    /// worktree-then-repo precedence as the code browser. A recorded
    /// worktree that is gone is an error, never the project checkout.
    pub(crate) fn terminal_cwd(&self, workspace_id: &str) -> Result<String> {
        if workspace_id == GLOBAL_TERMINALS {
            return std::env::var("HOME").map_err(|_| Error::new("terminal: HOME is not set"));
        }
        let Some(ws) = self.store().workspace(workspace_id) else {
            return Err(Error::new(format!(
                "workspace {:?} not found",
                workspace_id
            )));
        };
        let repo = self
            .store()
            .project(&ws.project_id)
            .map(|p| p.repo_path)
            .unwrap_or_default();
        match recur_code::resolve_root(&repo, &ws.worktree_path) {
            Ok(root) => Ok(root.to_string_lossy().into_owned()),
            Err(e @ recur_code::Error::WorktreeMissing(_)) => Err(Error::new(format!(
                "this workspace's folder no longer exists: {e}"
            ))),
            Err(e) => Err(Error::new(format!(
                "terminal: no directory for workspace {:?}: {e}",
                workspace_id
            ))),
        }
    }

    /// The workspace's `RECUR_*` vars plus the project's env, over the host
    /// environment.
    pub(crate) fn terminal_env(&self, workspace_id: &str) -> Vec<String> {
        let Some(mut ws) = self.store().workspace(workspace_id) else {
            return Vec::new();
        };
        let proj = self.store().project(&ws.project_id).unwrap_or_default();
        if ws.worktree_path.is_empty() {
            ws.worktree_path = self.terminal_cwd(workspace_id).unwrap_or_default();
        }
        recur_project::wsenv::Vars::from_workspace(&ws, &proj).environ(None)
    }

    async fn workspace_ports(&self, workspace_id: &str) -> Result<Vec<WorkspacePort>> {
        let ws = self.store().workspace(workspace_id);
        let ws = ws.ok_or_else(|| Error::new(format!("workspace {workspace_id:?} not found")))?;
        self.engine.check_not_released(workspace_id).map_err(err)?;
        // One look serves everyone who waits for it.
        let mut seen = self.ports.lock().await;
        seen.retain(|_, (at, _)| at.elapsed() < PORTS_AGE);
        if let Some((_, ports)) = seen.get(workspace_id) {
            return Ok(ports.clone());
        }
        let (term, id) = (self.term.clone(), workspace_id.to_owned());
        let found = super::rt::blocking(move || Ok(term.listeners(&id))).await?;
        let mut ports: Vec<WorkspacePort> = found
            .into_iter()
            .map(|l| WorkspacePort {
                port: l.port,
                process: l.process,
                listening: true,
                ..WorkspacePort::default()
            })
            .collect();
        if let Ok(port) = u16::try_from(ws.port)
            && port > 0
        {
            let project = self.store().project(&ws.project_id).unwrap_or_default();
            let url =
                recur_project::runconfig::substitute_port(&project.app_url, &port.to_string());
            match ports.iter().position(|p| p.port == port) {
                Some(i) => (ports[i].own, ports[i].url) = (true, url),
                None => ports.push(WorkspacePort {
                    port,
                    url,
                    own: true,
                    listening: answers(port).await,
                    ..WorkspacePort::default()
                }),
            }
        }
        ports.sort_by_key(|p| (!p.own, p.port));
        seen.insert(workspace_id.to_owned(), (Instant::now(), ports.clone()));
        Ok(ports)
    }

    fn open_terminal_sync(&self, workspace_id: &str, cols: i64, rows: i64) -> Result<TermInfo> {
        self.term_persist.mark_restored(workspace_id);
        let cwd = self.terminal_cwd(workspace_id)?;
        let env = self.terminal_env(workspace_id);
        self.term
            .open(workspace_id, &cwd, cols as i32, rows as i32, &env)
            .map_err(err)
    }

    async fn restore_terminals(
        &self,
        workspace_id: &str,
        cols: i64,
        rows: i64,
    ) -> Result<Vec<TermInfo>> {
        let _guard = self.restore_mu.lock().await;
        self.term_persist.mark_restored(workspace_id);
        let live = self.term.list(workspace_id);
        if live.iter().any(|i| !i.background) {
            return Ok(live);
        }
        let Some(snap) = self.read_terminal_snapshot(workspace_id) else {
            return Ok(Vec::new());
        };
        let tabs = snap.tabs.unwrap_or_default();
        if tabs.is_empty() {
            return Ok(Vec::new());
        }
        // The workspace folder is resolved only for tabs whose own cwd is
        // gone: a missing worktree must not abort tabs that `cd`'d elsewhere.
        let mut fallback: Option<Result<String>> = None;
        let env = self.terminal_env(workspace_id);
        let mut out: Vec<TermInfo> = Vec::with_capacity(tabs.len());
        let mut active_id = String::new();
        for (i, tab) in tabs.into_iter().enumerate() {
            let cwd = if dir_exists(&tab.cwd) {
                tab.cwd
            } else {
                match fallback
                    .get_or_insert_with(|| self.terminal_cwd(workspace_id))
                    .clone()
                {
                    Ok(dir) => dir,
                    Err(e) => {
                        tracing::warn!("terminal: restore {workspace_id} tab {:?}: {e}", tab.title);
                        continue;
                    }
                }
            };
            let title = tab.title.clone();
            match self.term.open_with(
                workspace_id,
                &cwd,
                cols as i32,
                rows as i32,
                &env,
                OpenOptions {
                    title: tab.title,
                    replay: tab.replay,
                    ..OpenOptions::default()
                },
            ) {
                Ok(info) => {
                    if i as i64 == snap.active {
                        active_id.clone_from(&info.id);
                    }
                    out.push(info);
                }
                Err(e) => tracing::warn!("terminal: restore {workspace_id} tab {title:?}: {e}"),
            }
        }
        if out.is_empty() {
            return Ok(Vec::new());
        }
        if active_id.is_empty() {
            active_id.clone_from(&out[0].id);
        }
        self.term.set_active(workspace_id, &active_id);
        for info in &mut out {
            info.active = info.id == active_id;
        }
        Ok(out)
    }

    fn list_dock_chrome(&self) -> Vec<TerminalDockChrome> {
        self.store()
            .workspaces()
            .into_iter()
            .filter(|ws| !ws.archived && !ws.is_pr_chat_host())
            .filter_map(|ws| {
                let c = self.terminal_chrome(&ws.id).clamped();
                (!c.idle()).then_some(TerminalDockChrome {
                    workspace_id: ws.id,
                    open: c.open,
                    maximized: c.maximized,
                    editor_hidden: c.editor_hidden,
                    beside: c.beside,
                    beside_pct: c.beside_pct,
                    placement: c.placement,
                })
            })
            .collect()
    }
}

#[async_trait]
impl TerminalService for AppServices {
    async fn ack_terminal(&self, id: &str, n: i64) -> Result<()> {
        rt!(self, id, n => |s| s.clients().ack_terminal(ClientId::IN_PROCESS, &id, n))
    }

    async fn attach_terminal(&self, id: &str) -> Result<String> {
        rt!(self, id => |s| s.clients().attach_terminal(ClientId::IN_PROCESS, &id))
    }

    async fn clear_terminal(&self, id: &str) -> Result<()> {
        rt!(self, id => |s| s.term.clear_replay(&id).map_err(err))
    }

    async fn close_terminal(&self, id: &str) -> Result<()> {
        rt!(self, id => |s| s.term.close(&id).map_err(err))
    }

    async fn detach_terminal(&self, id: &str) -> Result<()> {
        rt!(self, id => |s| s.clients().detach_terminal(ClientId::IN_PROCESS, &id))
    }

    async fn hide_terminal(&self, id: &str) -> Result<()> {
        rt!(self, id => |s| s.term.hide(&id).map_err(err))
    }

    async fn interrupt_terminal(&self, id: &str) -> Result<()> {
        rt!(self, id => |s| s.term.interrupt(&id).map_err(err))
    }

    async fn list_terminal_dock_chrome(&self) -> Result<Vec<TerminalDockChrome>> {
        rt!(self, => |s| {
            super::rt::blocking(move || Ok(s.list_dock_chrome())).await
        })
    }

    async fn list_ports(&self, workspace_id: &str) -> Result<Vec<WorkspacePort>> {
        rt!(self, workspace_id => |s| s.workspace_ports(&workspace_id).await)
    }

    async fn list_terminals(&self, workspace_id: &str) -> Result<Vec<TermInfo>> {
        rt!(self, workspace_id => |s| Ok(s.term.list(&workspace_id)))
    }

    async fn open_terminal(&self, workspace_id: &str, cols: i64, rows: i64) -> Result<TermInfo> {
        own!(self[workspace_id], workspace_id, cols, rows => |s| s.open_terminal_sync(&workspace_id, cols, rows))
    }

    async fn read_terminal(&self, id: &str, tail_lines: i64) -> Result<String> {
        let n = usize::try_from(tail_lines).unwrap_or(0);
        rt!(self, id => |s| s.term.read_plain(&id, n).map_err(err))
    }

    async fn reorder_terminals(&self, workspace_id: &str, ids: &[String]) -> Result<()> {
        rt!(self, workspace_id, ids => |s| s.term.reorder(&workspace_id, &ids).map_err(err))
    }

    async fn resize_terminal(&self, id: &str, cols: i64, rows: i64) -> Result<()> {
        rt!(self, id, cols, rows => |s| s.term.resize(&id, cols as i32, rows as i32).map_err(err))
    }

    async fn restore_workspace_terminals(
        &self,
        workspace_id: &str,
        cols: i64,
        rows: i64,
    ) -> Result<Vec<TermInfo>> {
        own!(self[workspace_id], workspace_id, cols, rows => |s| {
            s.restore_terminals(&workspace_id, cols, rows).await
        })
    }

    async fn set_active_terminal(&self, workspace_id: &str, id: &str) -> Result<()> {
        rt!(self, workspace_id, id => |s| {
            s.term.set_active(&workspace_id, &id);
            Ok(())
        })
    }

    async fn set_terminal_dock_chrome(
        &self,
        workspace_id: &str,
        chrome: &TerminalDockChrome,
    ) -> Result<()> {
        rt!(self, workspace_id, chrome => |s| {
            if !workspace_id.is_empty() {
                s.set_terminal_chrome(&workspace_id, Chrome::from(&chrome));
            }
            Ok(())
        })
    }

    async fn set_terminal_title(&self, id: &str, title: &str) -> Result<()> {
        rt!(self, id, title => |s| s.term.set_title(&id, &title).map_err(err))
    }

    async fn write_terminal(&self, id: &str, data: &str) -> Result<()> {
        rt!(self, id, data => |s| s.term.write(&id, data.as_bytes()).map_err(err))
    }
}
