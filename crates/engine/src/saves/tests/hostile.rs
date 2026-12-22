//! What a save of another machine must not do, and what a move must not lose.

use super::*;

/// Sends `m` to `to`, with the content of `change`'s parts instead of what the store has.
async fn deliver(
    to: &Node,
    store: &SaveStore,
    m: &mut SaveManifest,
    change: &[(&str, Vec<u8>)],
) -> Result<(), String> {
    use base64::Engine as _;
    use sha2::Digest as _;
    let mut own = BTreeMap::new();
    for (name, bytes) in change {
        let part = SavePart {
            name: (*name).into(),
            sha256: recur_base::hex(sha2::Sha256::digest(bytes)),
            size: bytes.len() as i64,
        };
        own.insert(part.sha256.clone(), bytes.clone());
        m.parts.retain(|p| p.name != *name);
        m.parts.push(part);
    }
    let first = to.engine.begin_import(&to.proj, m).await.map_err(|e| e.0)?;
    let saved = store.newest(&m.workspace_id).ok().flatten();
    if let Some(saved) = saved {
        m.code.bundle = store
            .for_import(&saved, &first.commits)
            .await
            .map_err(|e| e.0)?
            .code
            .bundle;
    }
    let status = to.engine.begin_import(&to.proj, m).await.map_err(|e| e.0)?;
    for p in status.missing {
        let mut at = 0;
        while at < p.size {
            let piece = match own.get(&p.sha256) {
                Some(b) => base64::engine::general_purpose::STANDARD.encode(&b[at as usize..]),
                None => store.read_part(&p.sha256, at).await.map_err(|e| e.0)?,
            };
            at = to
                .engine
                .put_save_part(&m.workspace_id, &p.sha256, at, &piece)
                .await
                .map_err(|e| e.0)?;
        }
    }
    to.engine
        .prepare_import(&m.workspace_id)
        .await
        .map(drop)
        .map_err(|e| e.0)
}

fn gz(text: &str) -> Vec<u8> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    std::io::Write::write_all(&mut gz, text.as_bytes()).unwrap();
    gz.finish().unwrap()
}

/// The rows of a part of the newest save, each changed by `f`.
fn changed(
    store: &SaveStore,
    dir: &Path,
    id: &str,
    name: &str,
    f: impl Fn(&mut Value),
) -> (String, Vec<u8>) {
    let m = store.newest(id).unwrap().unwrap().manifest;
    let p = m.parts.iter().find(|p| p.name.starts_with(name)).unwrap();
    let raw = std::fs::read(dir.join("saves/parts").join(&p.sha256[..2]).join(&p.sha256)).unwrap();
    let mut text = String::new();
    std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(raw.as_slice()), &mut text)
        .unwrap();
    let mut out = String::new();
    for l in text.lines() {
        let mut v: Value = serde_json::from_str(l).unwrap();
        f(&mut v);
        out.push_str(&format!("{v}\n"));
    }
    (p.name.clone(), gz(&out))
}

fn release(m: &SaveManifest, to: &Node) -> WorkspaceRelease {
    WorkspaceRelease {
        workspace_id: m.workspace_id.clone(),
        generation: m.generation + 1,
        to: to.place(),
        digest: m.digest.clone(),
        recovered: false,
    }
}

/// The person switches to a branch that is also one of the destination's, between the two saves
/// of a move.
#[tokio::test]
async fn a_branch_switched_to_in_mid_move_overwrites_none() {
    let (a, b) = two();
    let (_d, store) = manager().await;
    let sent = Sent::default();
    let ws = a.workspace("switching").await;
    let (id, wt) = (ws.id.as_str(), ws.worktree_path.as_str());
    let heads = git_out(&b.repo, &["for-each-ref", "refs/heads"]).unwrap();
    git(&b.repo, &["checkout", "-q", "-b", "feature"]);
    std::fs::write(format!("{}/mine", b.repo), "not pushed").unwrap();
    git(&b.repo, &["add", "mine"]);
    git(&b.repo, &["commit", "-qm", "mine"]);
    let mine = git_out(&b.repo, &["rev-parse", "feature"]).unwrap();

    for checked_out in [true, false] {
        if !checked_out {
            git(&b.repo, &["checkout", "-q", "main"]);
        }
        git(wt, &["checkout", "-q", &ws.branch]);
        pull(&a, id, &store, &sent).await.unwrap();
        push(&b, id, &store).await.unwrap();
        let _ = git_out(wt, &["branch", "-D", "feature"]);
        git(wt, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(format!("{wt}/theirs"), "x").unwrap();
        git(wt, &["add", "theirs"]);
        git(wt, &["commit", "-qm", "theirs"]);
        pull(&a, id, &store, &sent).await.unwrap();
        let e = push(&b, id, &store).await.unwrap_err();
        assert!(e.contains("\"feature\""), "{e}");
        assert_eq!(git_out(&b.repo, &["rev-parse", "feature"]).unwrap(), mine);
        b.engine.drop_import(id).await.unwrap();
        assert_eq!(git_out(&b.repo, &["rev-parse", "feature"]).unwrap(), mine);
    }
    // And what it can have, it gets, without the branch it had before.
    git(wt, &["checkout", "-q", &ws.branch]);
    pull(&a, id, &store, &sent).await.unwrap();
    push(&b, id, &store).await.unwrap();
    git(wt, &["checkout", "-q", "-b", "free"]);
    let m = pull(&a, id, &store, &sent).await.unwrap();
    push(&b, id, &store).await.unwrap();
    b.engine.drop_import(id).await.unwrap();
    git(&b.repo, &["branch", "-D", "feature"]);
    assert_eq!(
        git_out(&b.repo, &["for-each-ref", "refs/heads"]).unwrap(),
        heads
    );
    push(&b, id, &store).await.unwrap();
    let got = b.engine.activate_workspace(&release(&m, &b)).await.unwrap();
    let branch = git_out(&got.worktree_path, &["branch", "--show-current"]).unwrap();
    assert_eq!(branch.trim(), "free");
}

/// Two workspaces with one name, and a folder that nobody here knows.
#[tokio::test]
async fn an_import_takes_no_folder_that_is_there() {
    let (a, b) = two();
    let (_d, store) = manager().await;
    let sent = Sent::default();
    let one = a.workspace("one").await;
    let two = a.workspace("two").await;
    let other = recur_domain::new_workspace_id("proj", "same-name").unwrap();
    let another = recur_domain::new_workspace_id("proj", "same-name").unwrap();
    a.engine.rename_workspace_id(&one.id, &other).await.unwrap();
    a.engine
        .rename_workspace_id(&two.id, &another)
        .await
        .unwrap();
    std::fs::write(format!("{}/of-one", one.worktree_path), "1").unwrap();
    std::fs::write(format!("{}/of-two", two.worktree_path), "2").unwrap();
    let theirs = b.dir.join("worktrees/proj/same-name");
    std::fs::create_dir_all(&theirs).unwrap();
    std::fs::write(theirs.join("by-hand"), "x").unwrap();
    for id in [&other, &another] {
        pull(&a, id, &store, &sent).await.unwrap();
        push(&b, id, &store).await.unwrap();
    }
    for (id, file) in [(&other, "of-one"), (&another, "of-two")] {
        let m = store.newest(id).unwrap().unwrap().manifest;
        let ws = b.engine.activate_workspace(&release(&m, &b)).await.unwrap();
        assert!(Path::new(&ws.worktree_path).join(file).exists(), "{id}");
    }
    assert!(theirs.join("by-hand").exists());
}

/// A checkpoint of a turn has every file git does not ignore.
#[tokio::test]
async fn a_checkpoint_with_a_secret_stays() {
    let (a, b) = two();
    let (d, store) = manager().await;
    let ws = a.workspace("checkpoints").await;
    let wt = &ws.worktree_path;
    let idx = a.dir.join("idx");
    let name = |n: &str| format!("{}{}/{n}", recur_git::CHECKPOINT_REF_PREFIX, ws.id);
    let point = async |n: &str| {
        recur_git::checkpoint(wt, &idx.to_string_lossy(), &name(n))
            .await
            .unwrap()
    };
    std::fs::write(format!("{wt}/fine"), "fine").unwrap();
    point("m1-pre").await;
    std::fs::write(format!("{wt}/.env"), format!("K={SECRET}\n")).unwrap();
    point("m1-post").await;
    std::fs::remove_file(format!("{wt}/.env")).unwrap();
    let m = pull(&a, &ws.id, &store, &Sent::default()).await.unwrap();
    assert_eq!(m.skipped, []);
    let repo = std::fs::read_dir(d.path().join("saves/repos")).unwrap();
    let repo = repo.map(|e| e.unwrap().path()).next().unwrap();
    let objects = git_out(
        &repo.to_string_lossy(),
        &["cat-file", "--batch-all-objects", "--batch"],
    )
    .unwrap();
    assert!(objects.contains("fine") && !objects.contains(SECRET));
    push(&b, &ws.id, &store).await.unwrap();
    let there = git_out(&b.repo, &["for-each-ref", "--format=%(refname)", &name("")]).unwrap();
    assert_eq!(there.trim(), name("m1-pre"));
    assert!(git_out(&a.repo, &["rev-parse", &name("m1-post")]).is_ok());
}

/// What another machine's rows claim is nothing beyond their own workspace.
#[tokio::test]
async fn rows_claim_only_their_own_workspace() {
    let (a, b) = two();
    let (d, store) = manager().await;
    let ws = a.workspace("claims").await;
    let id = ws.id.as_str();
    furnish(&a, id).await;
    let mine = b.workspace("victim").await;
    b.send(&mine.id, "hello").await;
    let sess = b.store.session_for_loop_agent(&mine.id, "PA").unwrap();
    let finding = b.store.add_finding(Finding {
        workspace_id: mine.id.clone(),
        message: "mine".into(),
        ..Finding::default()
    });
    b.store.add_inbox_item(recur_domain::InboxItem {
        id: "ib-mine".into(),
        target: format!("workspace:{}", mine.id),
        title: "mine".into(),
        ..Default::default()
    });
    b.store
        .add_pr(Pr {
            id: "gh-elsewhere-7".into(),
            number: 7,
            source: PrSource::GitHub,
            workspace_id: mine.id.clone(),
            project_id: b.proj.clone(),
            title: "mine".into(),
            ..Pr::default()
        })
        .unwrap();
    pull(&a, id, &store, &Sent::default()).await.unwrap();
    let part = |name: &str, f: &dyn Fn(&mut Value)| changed(&store, d.path(), id, name, f);
    let line = |v: Value| gz(&format!("{v}\n"));
    let parts = [
        part("workspace/", &|w| {
            w["isMain"] = true.into();
            w["hostPrId"] = "gh-elsewhere-7".into();
            w["archived"] = true.into();
            w["scheduleId"] = "theirs".into();
            w["scheduledPromptPending"] = true.into();
        }),
        part("agents/", &|a| a["session_id"] = "theirs".into()),
        part("sessions/", &|s| {
            s["provider_session_ref"] = "theirs".into()
        }),
        part("questions/", &|q| q["workspaceId"] = mine.id.clone().into()),
        part("prs/", &|p| {
            p["source"] = "github".into();
            p["id"] = "gh-elsewhere-7".into();
            p["number"] = 8.into();
        }),
        (
            "inbox/000000".into(),
            line(
                json!({"id": "ib-mine", "target": format!("workspace:{}", mine.id), "title": "theirs"}),
            ),
        ),
        (
            "finding_notes/000000".into(),
            line(
                json!({"id": "n-1", "finding_id": finding.id, "author": "human",
                "body": "theirs", "created_at": "2026-01-01T00:00:00Z", "sort": 0}),
            ),
        ),
        (
            "session_context/000000".into(),
            line(
                json!({"id": "c-1", "session_id": sess.id, "summary": "theirs",
                "last_compacted_message_id": "m", "created_at": 1}),
            ),
        ),
    ];
    let parts: Vec<(&str, Vec<u8>)> = parts.iter().map(|(n, b)| (n.as_str(), b.clone())).collect();
    let mut m = store.newest(id).unwrap().unwrap().manifest;
    deliver(&b, &store, &mut m, &parts).await.unwrap();
    let got = b.engine.activate_workspace(&release(&m, &b)).await.unwrap();
    assert!(!got.is_main && !got.archived && got.host_pr_id.is_empty());
    assert!(got.schedule_id.is_empty() && !got.scheduled_prompt_pending);
    assert!(b.store.agents(id).iter().all(|a| a.session_id.is_empty()));
    for s in b.store.sessions_for_loop(id).unwrap() {
        assert_eq!(s.provider_session_ref, "");
    }
    let asked = b.engine.pending_ask_users();
    assert!(!asked.is_empty() && asked.iter().all(|q| q.workspace_id == id));
    let inbox = b.store.inbox().unwrap();
    let item = inbox.iter().find(|i| i.id == "ib-mine").unwrap();
    assert_eq!(item.title, "mine");
    let pr = b.store.pr("gh-elsewhere-7").unwrap();
    assert_eq!(
        (pr.title.as_str(), pr.workspace_id.as_str()),
        ("mine", &*mine.id)
    );
    assert!(b.store.findings(&mine.id)[0].notes.is_empty());
    assert!(b.store.active_session_context(&sess.id).is_none());
}

/// What cannot be activated is refused while its source still owns it.
#[tokio::test]
async fn rows_that_do_not_fit_are_found_before_the_release() {
    let (a, b) = two();
    let (d, store) = manager().await;
    let ws = a.workspace("misfit").await;
    let id = ws.id.as_str();
    furnish(&a, id).await;
    pull(&a, id, &store, &Sent::default()).await.unwrap();
    let (name, rows) = changed(&store, d.path(), id, "sessions/", |s| {
        s["kind"] = Value::Null
    });
    let mut m = store.newest(id).unwrap().unwrap().manifest;
    let e = deliver(&b, &store, &mut m, &[(&name, rows)])
        .await
        .unwrap_err();
    assert!(e.contains("NOT NULL"), "{e}");
    assert!(
        b.store.workspace(id).is_none()
            && b.store.sessions_for_loop(id).is_none_or(|l| l.is_empty())
    );
    // Nor what a start would stumble over.
    let (name, rows) = changed(&store, d.path(), id, "findings/", |f| {
        f["line"] = "x".into()
    });
    let mut m = store.newest(id).unwrap().unwrap().manifest;
    let e = deliver(&b, &store, &mut m, &[(&name, rows)])
        .await
        .unwrap_err();
    assert!(e.contains("does not fit"), "{e}");
    // A bomb is not unpacked.
    let zeros = {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        let block = vec![b' '; 1 << 20];
        for _ in 0..300 {
            std::io::Write::write_all(&mut gz, &block).unwrap();
        }
        gz.finish().unwrap()
    };
    let mut m = store.newest(id).unwrap().unwrap().manifest;
    let e = deliver(&b, &store, &mut m, &[(&name, zeros)])
        .await
        .unwrap_err();
    assert!(e.contains("too large"), "{e}");
    // As it was, it fits.
    push(&b, id, &store).await.unwrap();
}

/// Ids and names become refs, paths and lines of git's input.
#[tokio::test]
async fn a_manifest_is_what_it_says_and_no_more() {
    let (a, b) = two();
    let (d, store) = manager().await;
    let ws = a.workspace("names").await;
    let id = ws.id.as_str();
    let good = pull(&a, id, &store, &Sent::default()).await.unwrap();
    let here = b.workspace("here").await;
    let tip = git_out(&b.repo, &["rev-parse", "main"]).unwrap();
    for bad in [
        "a\nupdate HEAD x",
        "a b",
        "-x",
        ".x",
        "a..b",
        "a~b",
        &here.id.replacen("elsewhere", "ELSEWHERE", 1),
    ] {
        let m = SaveManifest {
            workspace_id: bad.into(),
            ..good.clone()
        };
        assert!(b.engine.begin_import(&b.proj, &m).await.is_err(), "{bad:?}");
        if !recur_domain::is_permanent(bad) {
            assert!(store.commit("proj", &m).await.is_err(), "{bad:?}");
        }
    }
    let oid = &good.code.worktree;
    let fields: [fn(&mut recur_domain::SaveCode, &str); 3] = [
        |c, s| c.worktree = s.into(),
        |c, s| c.base = s.into(),
        |c, s| c.head = s.into(),
    ];
    for f in fields {
        for bad in [
            "HEAD",
            "--all",
            "refs/heads/main",
            &format!("{oid}\nupdate refs/heads/x {oid}"),
        ] {
            let mut m = good.clone();
            f(&mut m.code, bad);
            m.generation += 1;
            assert!(store.commit("proj", &m).await.is_err(), "{bad:?}");
            assert!(b.engine.begin_import(&b.proj, &m).await.is_err(), "{bad:?}");
        }
    }
    // A name of something here is not an object of the save.
    let secret = {
        git(&b.repo, &["checkout", "-q", "-b", "private"]);
        std::fs::write(format!("{}/p", b.repo), "private").unwrap();
        git(&b.repo, &["add", "p"]);
        git(&b.repo, &["commit", "-qm", "private"]);
        git(&b.repo, &["checkout", "-q", "main"]);
        git_out(&b.repo, &["rev-parse", "private"]).unwrap()
    };
    let empty = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let missing = "0123456789012345678901234567890123456789";
    for point in [
        "refs/heads/private m1-pre".to_owned(),
        format!("{oid} m1-pre {empty}"),
        format!("{oid} ../../heads/x"),
        format!("{missing} m1-pre"),
    ] {
        let mut m = good.clone();
        let rows = gz(&format!("{point}\n"));
        let e = deliver(&b, &store, &mut m, &[("checkpoints/000000", rows)]).await;
        assert!(e.is_err(), "{point}: {e:?}");
    }
    let refs = git_out(&b.repo, &["for-each-ref", "refs/recur"]).unwrap();
    assert!(!refs.contains(secret.trim()), "{refs}");
    assert_eq!(git_out(&b.repo, &["rev-parse", "main"]).unwrap(), tip);
    drop(d);
}

/// What a save leaves behind, made after the release, is in no digest.
#[tokio::test]
async fn a_copy_with_what_no_save_has_is_not_removed() {
    let (a, b) = two();
    let (_d, store) = manager().await;
    for (name, file) in [("env", ".env"), ("nested", "clone/x")] {
        let ws = a.workspace(name).await;
        let id = ws.id.as_str();
        let m = pull(&a, id, &store, &Sent::default()).await.unwrap();
        push(&b, id, &store).await.unwrap();
        hold(&a, id).await.unwrap();
        let rel = a
            .engine
            .release_workspace(id, &b.place(), 1, &m.digest)
            .await
            .unwrap();
        b.engine.activate_workspace(&rel).await.unwrap();
        let path = Path::new(&ws.worktree_path).join(file);
        if file.contains('/') {
            let dir = path.parent().unwrap().to_string_lossy().into_owned();
            std::fs::create_dir_all(&dir).unwrap();
            git(&dir, &["init", "-q"]);
        }
        std::fs::write(&path, "K=1\n").unwrap();
        let e = a
            .engine
            .discard_copy(id, 1, false, false)
            .await
            .unwrap_err();
        assert!(e.0.contains("changed after"), "{e}");
        assert!(path.exists());
        a.engine.discard_copy(id, 1, false, true).await.unwrap();
    }
}
