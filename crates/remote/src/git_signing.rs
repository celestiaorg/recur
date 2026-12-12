//! Commits in a sandbox (`docs/places.md`, Sandboxes): the box's git commits as this machine's
//! git would, with its name and email, and signs as it would. Its signer sends what it signs
//! through the model tunnel to this machine, which signs it with its own git signing setup
//! (GPG or SSH, a key file or an agent), so no key goes into the box.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use recur_agent::{Credential, ModelLogin, Route, StandIn};
use tokio::io::AsyncWriteExt as _;

/// A name only this machine's proxy answers.
const HOST: &str = "sign.recur.internal";
const ROUTES: &[Route] = &[
    Route::served("POST", HOST, "/ssh"),
    Route::served("POST", HOST, "/openpgp"),
];
/// A key may ask a person first (a passphrase, a touch, 1Password).
const SIGN: Duration = Duration::from_secs(120);
const READ: Duration = Duration::from_secs(10);

/// git's SSH signer in a box: `-Y sign` goes to the Manager, everything else (verifying) is
/// `ssh-keygen`'s.
pub(crate) const SSH_SIGNER: &str = r#"#!/bin/sh
[ "$1 $2" = "-Y sign" ] || exec ssh-keygen "$@"
for f; do :; done
curl -sS --fail-with-body --cacert "$HOME/.recur-model-ca.pem" --data-binary "@$f" \
  -o "$f.sig" https://sign.recur.internal/ssh && exit 0
cat "$f.sig" >&2 2>/dev/null; rm -f "$f.sig"; exit 1
"#;

/// git's GPG signer in a box: the payload on stdin, the signature on stdout, and the status line
/// git looks for on stderr. Verifying needs gpg and the keys, which the box has not.
pub(crate) const GPG_SIGNER: &str = r#"#!/bin/sh
case " $* " in *" -bsau "*|*" -bsa "*) ;; *) echo "Recur signs in this sandbox, and does not verify." >&2; exit 2;; esac
out=$(mktemp)
if curl -sS --fail-with-body --cacert "$HOME/.recur-model-ca.pem" --data-binary @- \
  -o "$out" https://sign.recur.internal/openpgp; then
  cat "$out"; rm -f "$out"; printf '\n[GNUPG:] SIG_CREATED D 1 8 00 0 0\n' >&2; exit 0
fi
cat "$out" >&2; rm -f "$out"; exit 1
"#;

/// The signers, on the box's `PATH` from `~/.recur-bin` (git runs them by name: it does not
/// expand `~` there).
pub(crate) const SSH_SIGNER_NAME: &str = "recur-sign-ssh";
pub(crate) const GPG_SIGNER_NAME: &str = "recur-sign-gpg";

#[derive(Default)]
pub(crate) struct SigningLogin;

#[async_trait::async_trait]
impl ModelLogin for SigningLogin {
    fn provider(&self) -> &str {
        "git signing"
    }

    fn routes(&self) -> Vec<Route> {
        ROUTES.to_vec()
    }

    async fn credential(&self, _route: &Route, _stale: bool) -> Result<Credential, String> {
        Err("Signing is answered here.".into())
    }

    async fn stand_ins(&self) -> Result<Vec<StandIn>, String> {
        Ok(Vec::new())
    }

    async fn serve(&self, route: &Route, body: &[u8]) -> Result<Vec<u8>, String> {
        if !is_git_object(body) {
            return Err("Recur signs commits and tags only.".into());
        }
        let key = config("user.signingkey").await;
        let program = |keys: &'static [&'static str], default: &'static str| async move {
            for k in keys {
                let p = config(k).await;
                if !p.is_empty() {
                    return p;
                }
            }
            default.to_owned()
        };
        match &*route.path {
            "/ssh" => {
                sign_ssh(
                    body,
                    &key,
                    &program(&["gpg.ssh.program"], "ssh-keygen").await,
                )
                .await
            }
            _ => {
                let gpg = program(&["gpg.openpgp.program", "gpg.program"], "gpg").await;
                sign_gpg(body, &key, &gpg).await
            }
        }
    }
}

/// A commit or an annotated tag, as git hands it to its signer.
fn is_git_object(b: &[u8]) -> bool {
    let first = b.split(|c| *c == b'\n').next().unwrap_or_default();
    let Ok(first) = std::str::from_utf8(first) else {
        return false;
    };
    let oid = first
        .strip_prefix("tree ")
        .or_else(|| first.strip_prefix("object "));
    oid.is_some_and(|o| matches!(o.len(), 40 | 64) && o.bytes().all(|c| c.is_ascii_hexdigit()))
}

/// A value of this machine's git configuration, as git reads it outside a repository; empty
/// when it has none.
async fn config(key: &str) -> String {
    let home = std::env::home_dir().unwrap_or_else(std::env::temp_dir);
    config_in(&home, &["--get", key]).await
}

/// As git reads its configuration in `dir` (`args` after `git config`).
async fn config_in(dir: &Path, args: &[&str]) -> String {
    let get = recur_git::command(["config"].iter().chain(args)).current_dir(dir);
    match tokio::time::timeout(READ, get.output()).await {
        Ok(Ok(out)) => String::from_utf8_lossy(&out).trim().to_owned(),
        _ => String::new(),
    }
}

/// As git signs with `gpg.format = ssh`: `ssh-keygen -Y sign`, a literal key through the agent.
async fn sign_ssh(payload: &[u8], key: &str, program: &str) -> Result<Vec<u8>, String> {
    if key.is_empty() {
        return Err("git has no user.signingkey on the machine that runs this sandbox.".into());
    }
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let file = dir.path().join("payload");
    std::fs::write(&file, payload).map_err(|e| e.to_string())?;
    let mut args: Vec<String> = vec!["-Y".into(), "sign".into(), "-n".into(), "git".into()];
    let literal = key
        .strip_prefix("key::")
        .or(key.starts_with("ssh-").then_some(key));
    match literal {
        Some(k) => {
            let public = dir.path().join("key.pub");
            std::fs::write(&public, k).map_err(|e| e.to_string())?;
            args.extend(["-f".into(), path_str(&public), "-U".into()]);
        }
        None => args.extend(["-f".into(), path_str(&expand(key))]),
    }
    args.push(path_str(&file));
    let (ok, _, err) = run(program, &args, None).await?;
    if !ok {
        return Err(failed(&err));
    }
    std::fs::read(dir.path().join("payload.sig")).map_err(|e| e.to_string())
}

/// As git signs with `gpg.format = openpgp`: `gpg -bsau <key>`, the default key without one.
async fn sign_gpg(payload: &[u8], key: &str, program: &str) -> Result<Vec<u8>, String> {
    let mut args = vec!["--status-fd=2".to_owned()];
    match key {
        "" => args.push("-bsa".into()),
        k => args.extend(["-bsau".into(), k.into()]),
    }
    let (ok, out, err) = run(program, &args, Some(payload)).await?;
    if !ok || !String::from_utf8_lossy(&err).contains("[GNUPG:] SIG_CREATED ") {
        return Err(failed(&err));
    }
    Ok(out)
}

async fn run(
    program: &str,
    args: &[String],
    stdin: Option<&[u8]>,
) -> Result<(bool, Vec<u8>, Vec<u8>), String> {
    let mut cmd = tokio::process::Command::new(expand(program));
    cmd.args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Running {program} to sign: {e}"))?;
    if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(input).await.map_err(|e| e.to_string())?;
    }
    match tokio::time::timeout(SIGN, child.wait_with_output()).await {
        Ok(Ok(o)) => Ok((o.status.success(), o.stdout, o.stderr)),
        Ok(Err(e)) => Err(format!("Running {program} to sign: {e}")),
        Err(_) => Err(format!("{program} took too long to sign.")),
    }
}

fn failed(stderr: &[u8]) -> String {
    let said = String::from_utf8_lossy(stderr);
    let said = said
        .lines()
        .filter(|l| !l.starts_with("[GNUPG:]"))
        .collect::<Vec<_>>();
    format!(
        "The machine that runs this sandbox could not sign: {}",
        said.join(" ").trim()
    )
}

fn expand(p: &str) -> PathBuf {
    PathBuf::from(recur_git::expand_home(p))
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// A box's `~/.gitconfig`: this machine's name and email for the project (its checkout here when
/// it has one, `repo`), and its signing, done by the signers above. No credential is in it.
pub(crate) async fn box_gitconfig(repo: Option<&str>) -> String {
    let dir = repo
        .map(PathBuf::from)
        .or_else(std::env::home_dir)
        .unwrap_or_else(std::env::temp_dir);
    let mut user = Vec::new();
    if let Ok((name, email)) = recur_git::identity(&path_str(&dir)).await {
        user.push(format!("name = {}", quoted(&name)));
        user.push(format!("email = {}", quoted(&email)));
    }
    let format = config_in(&dir, &["--get", "gpg.format"]).await;
    let key = config_in(&dir, &["--get", "user.signingkey"]).await;
    let on = async |key: &str| config_in(&dir, &["--type=bool", "--get", key]).await == "true";
    let (commits, tags) = (on("commit.gpgsign").await, on("tag.gpgsign").await);
    let signs = format == "ssh" || !key.is_empty() || commits || tags;
    if signs && format == "ssh" {
        // git wants a key named; the Manager signs with its own.
        user.push("signingkey = recur".into());
    }
    let mut out = String::new();
    if !user.is_empty() {
        out.push_str("[user]\n");
        user.iter().for_each(|l| out.push_str(&format!("\t{l}\n")));
    }
    if signs {
        let format = if format.is_empty() {
            "openpgp"
        } else {
            &format
        };
        out.push_str(&format!(
            "[gpg]\n\tformat = {format}\n\tprogram = {GPG_SIGNER_NAME}\n"
        ));
        out.push_str(&format!("[gpg \"ssh\"]\n\tprogram = {SSH_SIGNER_NAME}\n"));
        out.push_str(&format!(
            "[commit]\n\tgpgsign = {commits}\n[tag]\n\tgpgsign = {tags}\n"
        ));
    }
    out
}

/// A value git reads back as it is.
fn quoted(v: &str) -> String {
    let v = v.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{v}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_commits_and_tags_are_signed() {
        let tree = format!("tree {}\nauthor a <a@b> 1 +0000\n\nmsg\n", "a".repeat(40));
        assert!(is_git_object(tree.as_bytes()));
        let tag = format!("object {}\ntype commit\ntag v1\n", "0".repeat(64));
        assert!(is_git_object(tag.as_bytes()));
        assert!(!is_git_object(b"tree xyz\n"));
        assert!(!is_git_object(b"ssh-ed25519 AAAA challenge"));
        assert!(!is_git_object(b""));
    }

    /// git in a box commits through [`SSH_SIGNER`], whose `curl` is a stand-in that signs what
    /// it would post as the Manager's `ssh-keygen` does, and `git verify-commit` accepts it.
    #[test]
    fn a_commit_signed_through_the_box_signer_verifies() {
        let have = |p: &str| {
            std::process::Command::new(p)
                .arg("--version")
                .output()
                .is_ok()
        };
        if !have("git")
            || std::process::Command::new("ssh-keygen")
                .arg("-?")
                .output()
                .is_err()
        {
            eprintln!("git or ssh-keygen missing; skipping");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let path = format!(
            "{}:{}",
            d.join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        let sh = |cmd: &str| {
            let out = std::process::Command::new("sh")
                .args(["-c", cmd])
                .current_dir(d)
                .env("HOME", d)
                .env("PATH", &path)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{cmd}: {err}");
        };
        sh("ssh-keygen -q -t ed25519 -N '' -f key && mkdir bin");
        let curl = r#"#!/bin/sh
while [ $# -gt 0 ]; do case "$1" in --data-binary) in=${2#@};; -o) out=$2;; esac; shift; done
cp "$in" "$HOME/payload" && ssh-keygen -q -Y sign -n git -f "$HOME/key" "$HOME/payload" && mv "$HOME/payload.sig" "$out"
"#;
        std::fs::write(d.join("bin/curl"), curl).unwrap();
        std::fs::write(d.join("bin").join(SSH_SIGNER_NAME), SSH_SIGNER).unwrap();
        let config = format!(
            "[user]\n\tname = Box\n\temail = box@example.com\n\tsigningkey = recur\n[gpg]\n\tformat = ssh\n[gpg \"ssh\"]\n\tprogram = {SSH_SIGNER_NAME}\n\tallowedSignersFile = ~/allowed\n[commit]\n\tgpgsign = true\n"
        );
        std::fs::write(d.join(".gitconfig"), config).unwrap();
        sh(&format!("chmod +x bin/curl bin/{SSH_SIGNER_NAME}"));
        sh("printf 'box@example.com %s\\n' \"$(cat key.pub)\" > allowed");
        sh(
            "git init -q r && cd r && git commit --allow-empty -qm 'signed in a box' && git verify-commit HEAD",
        );
        assert!(is_git_object(&std::fs::read(d.join("payload")).unwrap()));
    }

    #[tokio::test]
    async fn the_box_gitconfig_is_one_git_reads() {
        let config = box_gitconfig(None).await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("gitconfig");
        std::fs::write(&file, &config).unwrap();
        let read = std::process::Command::new("git")
            .args(["config", "--list", "-f"])
            .arg(&file)
            .output();
        if let Ok(read) = read {
            assert!(read.status.success(), "{config}");
        }
        assert!(!config.to_lowercase().contains("credential"));
    }

    #[tokio::test]
    async fn the_box_signs_as_the_projects_checkout_says() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
        };
        if git(&["init", "-q"]).is_err() {
            return;
        }
        git(&["config", "gpg.format", "ssh"]).unwrap();
        git(&["config", "commit.gpgsign", "yes"]).unwrap();
        let config = box_gitconfig(dir.path().to_str()).await;
        assert!(config.contains("format = ssh"), "{config}");
        assert!(config.contains("[commit]\n\tgpgsign = true"), "{config}");
    }

    #[tokio::test]
    async fn ssh_signing_runs_ssh_keygen_as_git_does() {
        if std::process::Command::new("ssh-keygen")
            .arg("-?")
            .output()
            .is_err()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("id");
        let made = std::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&key)
            .status()
            .unwrap();
        assert!(made.success());
        let payload = format!("tree {}\n", "0".repeat(40));
        let sig = sign_ssh(payload.as_bytes(), &path_str(&key), "ssh-keygen").await;
        assert!(String::from_utf8_lossy(&sig.unwrap()).contains("BEGIN SSH SIGNATURE"));
        let missing = sign_ssh(payload.as_bytes(), "/nonexistent/key", "ssh-keygen").await;
        assert!(
            missing
                .unwrap_err()
                .starts_with("The machine that runs this sandbox could not sign")
        );
    }
}
