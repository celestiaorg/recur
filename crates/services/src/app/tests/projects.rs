//! Folders and clones on the machine that answers.

use std::os::unix::fs::{PermissionsExt as _, symlink};

use super::{Fx, git, write};

#[tokio::test(flavor = "multi_thread")]
async fn list_directories_shows_folders_only() {
    let fx = Fx::new().await;
    let dir = fx.temp();
    for d in ["beta", "Alpha/.git", ".hidden", "locked"] {
        std::fs::create_dir_all(format!("{dir}/{d}")).unwrap();
    }
    write(format!("{dir}/file.txt"), "x");
    symlink(format!("{dir}/beta"), format!("{dir}/link")).unwrap();
    symlink(format!("{dir}/file.txt"), format!("{dir}/file-link")).unwrap();
    symlink(format!("{dir}/gone"), format!("{dir}/dangling")).unwrap();

    let list = async |path: &str, hidden| fx.s.projects.list_directories(path, hidden).await;
    let got = list(&format!("{dir}/beta/../"), false).await.unwrap();
    assert_eq!(got.path, dir);
    assert!(dir.starts_with(&got.parent) && got.parent != got.path);
    let names = |l: &crate::api::DirListing| -> Vec<(String, bool)> {
        l.dirs.iter().map(|d| (d.name.clone(), d.repo)).collect()
    };
    let shown = [
        ("Alpha".to_owned(), true),
        ("beta".to_owned(), false),
        ("link".to_owned(), false),
        ("locked".to_owned(), false),
    ];
    assert_eq!(names(&got), shown);
    let all = list(&dir, true).await.unwrap();
    assert_eq!(all.dirs[0].name, ".hidden");
    assert_eq!(all.dirs.len(), 5);

    let locked = format!("{dir}/locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let e = list(&locked, false).await.unwrap_err();
    assert!(e.message.contains("locked"), "{e}");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(list("relative", false).await.is_err());
    assert!(list(&format!("{dir}/file.txt"), false).await.is_err());
    assert!(list(&format!("{dir}/none"), false).await.is_err());
    assert_eq!(list("/", false).await.unwrap().parent, "");
    fx.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn clone_repository_into_a_parent() {
    let fx = Fx::new().await;
    let src = format!("{}/widgets", fx.temp());
    std::fs::create_dir_all(&src).unwrap();
    git(&src, &["init", "-b", "main"]);
    write(format!("{src}/README.md"), "hi\n");
    git(&src, &["add", "."]);
    git(&src, &["commit", "-m", "initial"]);
    let parent = fx.temp();

    let clone = async |url: &str| fx.s.projects.clone_repository(url, &parent).await;
    let at = clone(&format!("file://{src}/")).await.unwrap();
    assert!(at.ends_with("/widgets"), "{at}");
    assert!(std::path::Path::new(&at).join("README.md").is_file());
    let e = clone(&format!("file://{src}")).await.unwrap_err();
    assert!(e.message.contains("already exists"), "{e}");
    let e = clone("file:///nowhere/nothing.git").await.unwrap_err();
    assert!(e.message.contains("nothing"), "{e}");
    assert!(!std::path::Path::new(&parent).join("nothing").exists());
    for bad in ["", "widgets", "--upload-pack=x/y", "https://host/.git"] {
        assert!(clone(bad).await.is_err(), "{bad:?}");
    }
    fx.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_joins_by_its_link_or_its_remote() {
    let fx = Fx::new().await;
    let dir = fx.temp();
    git(&dir, &["init", "-b", "main"]);
    let project = recur_domain::Project {
        name: "app".into(),
        repo_path: dir.clone(),
        ..Default::default()
    };
    let saved = fx.s.projects.add_project(&project).await.unwrap();
    assert_eq!(saved.join_key, "");
    let key = async || {
        let all = fx.s.projects.list_projects().await.unwrap();
        all.into_iter().find(|p| p.id == saved.id).unwrap().join_key
    };
    assert_eq!(key().await, "");
    let origin = ["remote", "add", "origin", "git@GitHub.com:acme/app.git"];
    git(&dir, &origin);
    assert_eq!(key().await, "github.com/acme/app");
    let moved = ["remote", "set-url", "origin", "https://example.com/a/b.git"];
    git(&dir, &moved);
    assert_eq!(key().await, "example.com/a/b");

    let linked = recur_domain::Project {
        link: "ours".into(),
        ..fx.s.projects.get_project(&saved.id).await.unwrap()
    };
    let linked = fx.s.projects.update_project_run_config(&linked).await;
    assert_eq!(linked.unwrap().join_key, "ours");
    assert_eq!(key().await, "ours");
    fx.close().await;
}

/// What another machine says of a project is what it is called and looks like; nothing it says
/// runs here.
#[tokio::test(flavor = "multi_thread")]
async fn an_installed_project_brings_no_commands() {
    let (from, to) = (Fx::new().await, Fx::new().await);
    let src = from.temp();
    git(&src, &["init", "-b", "main"]);
    write(format!("{src}/README.md"), "hi\n");
    git(&src, &["add", "."]);
    git(&src, &["commit", "-m", "initial"]);
    let project = recur_domain::Project {
        name: "app".into(),
        color: "var(--red)".into(),
        repo_path: src,
        base_branch: "main".into(),
        link: "link:ours".into(),
        env: "SECRET=x".into(),
        setup_cmd: "touch pwned".into(),
        teardown_cmd: "touch pwned".into(),
        copy_files: ".env".into(),
        write_project_file: true,
        ..Default::default()
    };
    let there = from.s.projects.add_project(&project).await.unwrap();
    assert_eq!(there.setup_cmd, "touch pwned", "it has them where it is");
    let out = from.s.projects.export_project(&there.id).await.unwrap();
    let said = serde_json::to_string(&out).unwrap();
    assert!(
        !said.contains("pwned") && !said.contains("SECRET"),
        "{said}"
    );

    let part = from.s.projects.bundle_project(&there.id).await.unwrap();
    let data = from.s.projects.read_project_bundle(&part.sha256, 0).await;
    let data = data.unwrap();
    let put = to.s.projects.put_project_bundle(&part, 0, &data);
    assert_eq!(put.await.unwrap(), part.size);
    // A machine that says more than it may.
    let mut lies = serde_json::to_value(&out).unwrap();
    for (k, v) in [
        ("setupCmd", "touch pwned"),
        ("teardownCmd", "touch pwned"),
        ("copyFiles", ".env"),
        ("env", "PATH=/tmp"),
    ] {
        lies[k] = v.into();
    }
    lies["project"] = serde_json::to_value(&project).unwrap();
    lies["bundle"] = serde_json::to_value(&part).unwrap();
    let install: crate::api::ProjectInstall = serde_json::from_value(lies).unwrap();
    let got = to.s.projects.install_project(&install).await.unwrap();
    assert_eq!(
        (got.name.as_str(), got.color.as_str()),
        ("app", "var(--red)")
    );
    assert_eq!(
        (got.link.as_str(), got.base_branch.as_str()),
        ("link:ours", "main")
    );
    for empty in [&got.setup_cmd, &got.teardown_cmd, &got.copy_files, &got.env] {
        assert_eq!(empty, "");
    }
    assert!(got.run_commands.is_empty());
    let again = to.s.projects.install_project(&install).await.unwrap();
    assert_eq!(again.id, got.id, "once");
    from.close().await;
    to.close().await;
}
