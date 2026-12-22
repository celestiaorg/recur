//! What `container` and the Mac say, in a person's words: what failed, and after an empty line
//! what to do about it.

use crate::driver::Error;

pub(super) const HERE: &str = "this Mac";
const RELEASES: &str = "https://github.com/apple/container/releases";
/// What the driver was written against; older ones lack what it uses.
const OLDEST: (u32, u32) = (1, 7);

/// The Mac, as `sw_vers -productVersion`, `uname -m` and the chip's name say it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Mac {
    pub os: String,
    pub arch: String,
    pub chip: String,
}

impl Mac {
    pub fn parse(said: &str) -> Self {
        let mut lines = said.lines().map(str::trim);
        let mut next = || lines.next().unwrap_or_default().to_owned();
        Self {
            os: next(),
            arch: next(),
            chip: next(),
        }
    }

    /// Whether `container` runs on it.
    pub fn fits(&self, at: &str) -> Result<(), String> {
        if self.arch != "arm64" {
            let chip = match self.chip.is_empty() {
                true => "an Intel processor".to_owned(),
                false => self.chip.clone(),
            };
            return Err(format!(
                "{} has {chip}. Apple container only runs on Apple silicon.\n\nUse Docker on this Mac instead.",
                upper(at)
            ));
        }
        let major = self
            .os
            .split('.')
            .next()
            .and_then(|m| m.parse::<u32>().ok());
        if major.is_none_or(|m| m < 26) {
            return Err(format!(
                "{} runs macOS {}. Apple container needs macOS 26 or later.\n\nUpdate macOS there in System Settings > General > Software Update, or use Docker.",
                upper(at),
                self.os
            ));
        }
        Ok(())
    }
}

pub(super) fn version_fits(version: &str, at: &str) -> Result<(), String> {
    let mut parts = version.split('.').map(|p| p.parse::<u32>().ok());
    let (major, minor) = (parts.next().flatten(), parts.next().flatten());
    match (major, minor) {
        (Some(a), Some(b)) if (a, b) >= OLDEST => Ok(()),
        _ => Err(format!(
            "{} has Apple container {version}, but Recur needs {}.{} or later.\n\nRun `container system stop`, then `/usr/local/bin/update-container.sh`, then `container system start` there.",
            upper(at),
            OLDEST.0,
            OLDEST.1
        )),
    }
}

pub(super) fn not_installed(at: &str) -> String {
    format!(
        "Apple container isn't installed on {at}.\n\nInstall the signed package (container-<version>-installer-signed.pkg) from {RELEASES}, run `container system start --enable-kernel-install` there, then Check again."
    )
}

pub(super) fn not_running(at: &str) -> String {
    format!(
        "Apple container's system service isn't running on {at}.\n\nRun `container system start --enable-kernel-install` there (needed after every restart of that Mac), then Check again."
    )
}

pub(super) fn not_a_mac(at: &str) -> String {
    format!(
        "{} isn't a Mac. Apple container only runs on macOS.\n\nUse Docker there instead.",
        upper(at)
    )
}

/// How builds and gates resolve names: with `dns`, the Mac's own when `own`, because what
/// `container` gives its VMs answers (`works`) or not.
pub(super) fn names(at: &str, dns: &str, own: bool, works: bool) -> String {
    let given = match own {
        true => format!("the Mac's own DNS server, {dns}"),
        false => {
            format!("{dns} (Cloudflare), since {at} has no IPv4 DNS server a sandbox can reach")
        }
    };
    match works {
        false => format!(
            "Apple container's DNS server isn't responding on {at}, so image builds and sandbox gates use {given}."
        ),
        true => format!("Image builds and sandbox gates use {given}."),
    }
}

pub(super) fn not_allowed(at: &str) -> String {
    format!(
        "Apple container's helper doesn't have Local Network access on {at}, so sandboxes there are unreachable.\n\nIn System Settings > Privacy & Security > Local Network on {at}, turn on container-runtime-linux, then run `container system stop` and `container system start` there, and Check again."
    )
}

/// `at` to begin a sentence with: "This Mac", but a host's name as it is.
fn upper(at: &str) -> String {
    match at.strip_prefix("this ") {
        Some(rest) => format!("This {rest}"),
        None => at.to_owned(),
    }
}

/// What `container` said at `at`, as an error of the trait. It prints `Error: <kind>: "<message>"`.
pub(super) fn sort(said: &str, at: &str) -> Error {
    let said = said.trim();
    let has = |words: &[&str]| words.iter().any(|w| said.contains(w));
    if has(&["o space left", "no space"]) {
        Error::quota(format!(
            "{said}\n\n{} is out of disk space for Apple container. Free up space there, then try again.",
            upper(at)
        ))
    } else if has(&[
        "XPC connection error",
        "container system start",
        "apiserver is not running",
    ]) {
        Error::transient(format!("{said}\n\n{}", not_running(at)))
    } else if has(&[
        "not running",
        "timed out",
        "interrupted",
        "Connection reset",
        "Broken pipe",
        "in use",
        "is busy",
    ]) {
        Error::transient(said)
    } else if has(&["not found", "No such", "does not exist"]) {
        Error::NotFound(said.to_owned())
    } else {
        Error::Rejected(said.to_owned())
    }
}
