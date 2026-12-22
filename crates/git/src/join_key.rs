//! What names a repository on every machine: its remote, however each machine spells it.

use crate::{Manager, command, expand_home};

/// `host/owner/name` of a remote URL: no protocol, user, port or `.git`, the host in lower case.
/// `None` for a path, which means nothing elsewhere.
pub fn join_key(url: &str) -> Option<String> {
    let url = url.trim();
    let (host, path) = match url.split_once("://") {
        Some(("file", _)) => return None,
        Some((_, rest)) => {
            let (authority, path) = rest.split_once('/')?;
            let host = authority.rsplit('@').next()?;
            (host.split(':').next()?, path)
        }
        // `user@host:path`; a colon after a slash is part of a path.
        None => {
            let (host, path) = url.split_once(':')?;
            (host.rsplit('@').next()?, path)
        }
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let name = !path.is_empty() && !path.starts_with('~');
    (name && !host.is_empty() && !host.contains('/'))
        .then(|| format!("{}/{path}", host.to_lowercase()))
}

/// The [`join_key`] of a checkout's `origin`, else of its first remote; empty without one.
pub async fn checkout_join_key(repo_path: &str) -> String {
    let url = checkout_url(repo_path).await;
    url.and_then(|u| join_key(&u)).unwrap_or_default()
}

/// The URL of a checkout's `origin`, else of its first remote.
async fn checkout_url(repo_path: &str) -> Option<String> {
    let path = expand_home(repo_path);
    let mut remotes = Manager::new(&path, "").remotes().await.unwrap_or_default();
    remotes.sort_by_key(|r| (r != "origin", r.clone()));
    let remote = remotes.first()?;
    let url = command(["-C", &path, "remote", "get-url", remote])
        .output()
        .await;
    Some(String::from_utf8_lossy(&url.ok()?).trim().to_owned())
}

/// The URL another machine can clone a checkout from: one that names a host, without a password
/// or token.
pub async fn shared_url(repo_path: &str) -> Option<String> {
    let url = checkout_url(repo_path).await?;
    join_key(&url)?;
    without_secrets(&url)
}

/// `None` for a URL whose user cannot be told from a secret.
fn without_secrets(url: &str) -> Option<String> {
    let Some((scheme, rest)) = url.split_once("://") else {
        return Some(url.to_owned());
    };
    let (authority, path) = rest.split_once('/')?;
    let Some((user, host)) = authority.rsplit_once('@') else {
        return Some(url.to_owned());
    };
    match (scheme, user.split_once(':')) {
        ("ssh", None) => Some(url.to_owned()),
        ("ssh", Some((user, _))) => Some(format!("ssh://{user}@{host}/{path}")),
        // A token may be the user of an https URL.
        ("https" | "http", _) => Some(format!("{scheme}://{host}/{path}")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_url_has_no_secret() {
        for (url, want) in [
            ("git@github.com:acme/app.git", "git@github.com:acme/app.git"),
            ("https://github.com/acme/app", "https://github.com/acme/app"),
            (
                "https://me:tok@github.com/acme/app",
                "https://github.com/acme/app",
            ),
            (
                "https://ghp_x@github.com/acme/app",
                "https://github.com/acme/app",
            ),
            ("ssh://git@host:22/acme/app", "ssh://git@host:22/acme/app"),
            (
                "ssh://git:pw@host:22/acme/app",
                "ssh://git@host:22/acme/app",
            ),
        ] {
            assert_eq!(without_secrets(url).as_deref(), Some(want));
        }
    }

    #[test]
    fn spellings_of_one_remote_have_one_key() {
        for url in [
            "git@github.com:acme/App.git",
            "github.com:acme/App",
            "https://github.com/acme/App.git",
            "https://user:token@GitHub.com/acme/App/",
            "ssh://git@github.com:22/acme/App.git",
            "git://github.com/acme/App",
            " git@github.com:/acme/App.git\n",
        ] {
            assert_eq!(
                join_key(url).as_deref(),
                Some("github.com/acme/App"),
                "{url}"
            );
        }
        assert_eq!(
            join_key("git@gitlab.com:group/sub/app.git").as_deref(),
            Some("gitlab.com/group/sub/app")
        );
        for url in [
            "",
            "/srv/git/app.git",
            "../app",
            "./a:b",
            "file:///srv/git/app.git",
            "https://github.com",
            "https://github.com/",
            "host:",
            "host:~/app",
        ] {
            assert_eq!(join_key(url), None, "{url}");
        }
    }

    #[tokio::test]
    async fn a_checkout_is_named_by_its_origin() {
        let repo = crate::testutil::init_repo();
        let git = |args: &[&str]| {
            let mut all = vec!["-C", &repo.path];
            all.extend(args);
            let ok = std::process::Command::new("git").args(all).status();
            assert!(ok.unwrap().success());
        };
        assert_eq!(checkout_join_key(&repo.path).await, "");
        git(&["remote", "add", "fork", "git@github.com:me/app.git"]);
        assert_eq!(checkout_join_key(&repo.path).await, "github.com/me/app");
        git(&["remote", "add", "origin", "https://github.com/acme/app"]);
        assert_eq!(checkout_join_key(&repo.path).await, "github.com/acme/app");
    }
}
