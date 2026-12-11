//! A memory cap per terminal on Linux: the PTY owner starts each terminal in a systemd user scope
//! of its own with `MemoryMax` and `MemorySwapMax`, so one runaway job is killed in its scope
//! instead of pushing the machine into the kernel's OOM killer. Off unless set on the host.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const MEMORY_MAX_VAR: &str = "RECUR_TERMINAL_MEMORY_MAX";
pub const SWAP_MAX_VAR: &str = "RECUR_TERMINAL_MEMORY_SWAP_MAX";
pub const MIN: u64 = 256 << 20;

/// Byte limits for each terminal's scope; `None` leaves that one unset.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Limits {
    pub memory_max: Option<u64>,
    pub swap_max: Option<u64>,
}

impl Limits {
    pub fn is_set(&self) -> bool {
        self.memory_max.is_some() || self.swap_max.is_some()
    }

    /// Values like `16G`, `512M` or bytes, at least 256M. A swap limit may also be `0`, no swap.
    pub fn parse(memory_max: Option<&str>, swap_max: Option<&str>) -> Result<Self, String> {
        let one = |name: &str, v: Option<&str>, zero_ok: bool| -> Result<Option<u64>, String> {
            let Some(v) = v.map(str::trim).filter(|v| !v.is_empty()) else {
                return Ok(None);
            };
            let n = size(v).ok_or_else(|| {
                format!("{name}={v:?} is not a size like 16G, 512M or a number of bytes")
            })?;
            if n < MIN && !(zero_ok && n == 0) {
                return Err(format!("{name}={v:?} is under the minimum of 256M"));
            }
            Ok(Some(n))
        };
        Ok(Self {
            memory_max: one(MEMORY_MAX_VAR, memory_max, false)?,
            swap_max: one(SWAP_MAX_VAR, swap_max, true)?,
        })
    }

    /// From [`MEMORY_MAX_VAR`] and [`SWAP_MAX_VAR`].
    pub fn from_env() -> Result<Self, String> {
        let max = std::env::var(MEMORY_MAX_VAR).ok();
        let swap = std::env::var(SWAP_MAX_VAR).ok();
        Self::parse(max.as_deref(), swap.as_deref())
    }
}

/// `16G` = 16 GiB, as systemd reads it.
fn size(v: &str) -> Option<u64> {
    let split = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
    let (num, unit) = v.split_at(split);
    let shift = match unit.to_ascii_uppercase().as_str() {
        "" => 0,
        "K" => 10,
        "M" => 20,
        "G" => 30,
        "T" => 40,
        _ => return None,
    };
    num.parse::<u64>().ok()?.checked_mul(1 << shift)
}

/// `argv` in a scope with `limits` when there are limits and `systemd` (the path of
/// `systemd-run`, else why not) allows it. The second value says why the cap was skipped.
pub fn wrap(
    argv: Vec<String>,
    limits: &Limits,
    systemd: impl FnOnce() -> Result<PathBuf, String>,
) -> (Vec<String>, Option<String>) {
    if !limits.is_set() {
        return (argv, None);
    }
    let run = match systemd() {
        Ok(run) => run,
        Err(why) => return (argv, Some(why)),
    };
    let mut out = vec![
        run.to_string_lossy().into_owned(),
        "--user".into(),
        "--scope".into(),
        "--quiet".into(),
        "--collect".into(),
    ];
    for (key, v) in [
        ("MemoryMax", limits.memory_max),
        ("MemorySwapMax", limits.swap_max),
    ] {
        if let Some(v) = v {
            out.extend(["-p".into(), format!("{key}={v}")]);
        }
    }
    out.push("--".into());
    out.extend(argv);
    (out, None)
}
