//! systemd user scopes on Linux: `systemd-run --user --scope` puts a process in a cgroup of its
//! own, out of recur-host's service.

use std::path::{Path, PathBuf};

/// `Ok` when `systemd-run --user` can reach this user's manager; else why not.
pub(crate) fn user_manager() -> Result<PathBuf, String> {
    if !cfg!(target_os = "linux") {
        return Err("systemd is Linux only".into());
    }
    let run = on_path("systemd-run").ok_or("systemd-run is not installed")?;
    let rt = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .ok_or("XDG_RUNTIME_DIR is not set, so there is no systemd user manager to reach")?;
    if !Path::new(&rt).join("systemd/private").exists() {
        return Err("no systemd user manager runs for this user".into());
    }
    Ok(run)
}

/// [`user_manager`] on cgroup v2, where a scope can be given memory limits.
pub(crate) fn memory_scope() -> Result<PathBuf, String> {
    let run = user_manager()?;
    if !Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
        return Err("the machine does not use cgroup v2".into());
    }
    Ok(run)
}

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}
