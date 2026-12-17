//! Moves between two engines on temp dirs, with a save store between them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use recur_agent::Provider;
use recur_domain::{
    ContentBlock, Escalation, FeedItem, Finding, IssueRef, Message, PendingLineComment, Place,
    Plan, PlanStep, Pr, PrSource, Project, Refusal, STREAM_STREAMING, SaveHave, SaveManifest,
    SavePart, UserQuestion, UserQuestionAnswer, Workspace, WorkspaceRelease, WorkspaceState,
};
use recur_store::{ChatWakeup, Store};
use serde_json::{Value, json};

use super::store::SaveStore;
use super::take::Tokens;
use crate::Engine;
use crate::bus::Bus;
use crate::chat::tests::test_support::{HoldInject, capture, eventually};
use crate::core::GitSetup;
use crate::loops::test_support::CaptureScript;
use crate::registry::{ForgeRegistry, ProviderRegistry, TrackerRegistry};
use crate::session_config::AgentConfig;
use crate::testing::{BusRecorder, git, git_out, init_repo};

mod hostile;

const SECRET: &str = "sk-hunter2-hunter2";

/// One machine.
struct Node {
    key: &'static str,
    dir: PathBuf,
    proj: String,
    repo: String,
    engine: Arc<Engine>,
    store: Arc<Store>,
    events: BusRecorder,
    provider: Arc<dyn Provider>,
    script: Option<Arc<CaptureScript>>,
    _tmp: Option<tempfile::TempDir>,
}

fn build(dir: &Path, store: Arc<Store>, provider: Arc<dyn Provider>) -> (Arc<Engine>, BusRecorder) {
    let wt = dir.join("worktrees");
    std::fs::create_dir_all(&wt).unwrap();
    let bus = Arc::new(Bus::new());
    let events = BusRecorder::attach(&bus);
    let engine = Engine::build(
        store,
        bus,
        GitSetup {
            worktree_root: wt.to_string_lossy().into_owned(),
            ..GitSetup::default()
        },
        recur_bundles::DiscoverRoots {
            user_dir: dir.join("ub").to_string_lossy().into_owned(),
            default_dir: dir.join("db").to_string_lossy().into_owned(),
        },
        None,
        ProviderRegistry::pinned(Some(provider)),
        ForgeRegistry::new(Vec::new()),
        TrackerRegistry::new(Vec::new()),
        dir.to_owned(),
        None,
    );
    engine.register_window();
    (engine, events)
}

impl Node {
    fn new(key: &'static str, proj: &str, repo_from: Option<&str>) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(tmp.path()).unwrap();
        let mut n = Self::at(key, proj, repo_from, dir, None);
        n._tmp = Some(tmp);
        n
    }

    fn at(
        key: &'static str,
        proj: &str,
        repo_from: Option<&str>,
        dir: PathBuf,
        provider: Option<Arc<dyn Provider>>,
    ) -> Self {
        let repo = dir.join("repo").to_string_lossy().into_owned();
        match repo_from {
            Some(url) => {
                git(&dir.to_string_lossy(), &["clone", "-q", url, &repo]);
            }
            None => {
                let seed = init_repo();
                git(
                    &dir.to_string_lossy(),
                    &["clone", "-q", "--no-local", &seed.path, &repo],
                );
                git(&repo, &["remote", "remove", "origin"]);
            }
        }
        git(&repo, &["config", "user.name", "t"]);
        git(&repo, &["config", "user.email", "t@e"]);
        let store = Arc::new(Store::open(&dir.join("recur.db")).unwrap());
        std::fs::create_dir_all(Path::new(&repo).join(".recur")).unwrap();
        std::fs::write(
            Path::new(&repo).join(".recur/project.toml"),
            format!("[env]\nAPI_KEY = \"{SECRET}\"\n"),
        )
        .unwrap();
        std::fs::write(Path::new(&repo).join(".git/info/exclude"), ".recur/\n").unwrap();
        store
            .add_project(Project {
                id: proj.into(),
                name: proj.into(),
                repo_path: repo.clone(),
                base_branch: "main".into(),
                ..Project::default()
            })
            .unwrap();
        let script = match provider {
            Some(_) => None,
            None => Some(capture("sess", "reply")),
        };
        let provider = provider.unwrap_or_else(|| script.as_ref().unwrap().provider());
        let (engine, events) = build(&dir, store.clone(), provider.clone());
        Self {
            key,
            dir,
            proj: proj.into(),
            repo,
            engine,
            store,
            events,
            provider,
            script,
            _tmp: None,
        }
    }

    /// The process ends and starts again.
    fn restart(&mut self) {
        self.store.close().unwrap();
        self.store = Arc::new(Store::open(&self.dir.join("recur.db")).unwrap());
        let (e, ev) = build(&self.dir, self.store.clone(), self.provider.clone());
        (self.engine, self.events) = (e, ev);
        self.engine.recover();
    }

    fn place(&self) -> Place {
        Place {
            machine: self.key.into(),
            name: format!("the {} box", self.key),
        }
    }

    async fn workspace(&self, name: &str) -> Workspace {
        let ws = self
            .engine
            .create_workspace(&self.proj, name, "")
            .await
            .unwrap();
        self.engine.make_workspace_permanent(&ws.id).await.unwrap()
    }

    fn ws(&self, id: &str) -> Workspace {
        self.store.workspace(id).expect("workspace")
    }

    /// Whether an agent may start here.
    fn runs(&self, id: &str) -> bool {
        self.store.workspace(id).is_some() && self.engine.agent_turn(id).is_ok()
    }

    async fn send(&self, id: &str, text: &str) -> String {
        self.engine
            .send_workspace_message(id, "PA", text, "sonnet", None, &[], "agent", "")
            .await
    }
}

async fn manager() -> (tempfile::TempDir, SaveStore) {
    let d = tempfile::tempdir().unwrap();
    let s = SaveStore::open(d.path()).unwrap();
    (d, s)
}

#[derive(Default)]
struct Sent {
    bytes: AtomicUsize,
    parts: AtomicUsize,
}

/// Takes a save and keeps it. Answers its manifest and number.
async fn pull(
    from: &Node,
    id: &str,
    store: &SaveStore,
    sent: &Sent,
) -> Result<SaveManifest, String> {
    let have = store.have(id, "proj").await.map_err(|e| e.0)?;
    let m = from.engine.take_save(id, &have).await.map_err(|e| e.0)?;
    for p in m.parts.iter().chain(&m.code.bundle) {
        if have.parts.contains(&p.sha256) {
            continue;
        }
        sent.parts.fetch_add(1, Ordering::SeqCst);
        let mut at = 0;
        loop {
            let piece = from
                .engine
                .read_save_part(id, &p.sha256, at)
                .await
                .map_err(|e| e.0)?;
            assert!(piece.len() < 256 * 1024);
            if piece.is_empty() && at > 0 {
                break;
            }
            sent.bytes.fetch_add(piece.len() * 3 / 4, Ordering::SeqCst);
            at = store.put_part(p, at, &piece).await.map_err(|e| e.0)?;
            if at >= p.size {
                break;
            }
        }
    }
    store.commit("proj", &m).await.map_err(|e| e.0)?;
    Ok(m)
}

/// Sends the newest save to `to` and prepares it there.
async fn push(to: &Node, id: &str, store: &SaveStore) -> Result<(), String> {
    let saved = store.newest(id).map_err(|e| e.0)?.ok_or("no save")?;
    let first = to
        .engine
        .begin_import(&to.proj, &saved.manifest)
        .await
        .map_err(|e| e.0)?;
    let m = store
        .for_import(&saved, &first.commits)
        .await
        .map_err(|e| e.0)?;
    let status = to
        .engine
        .begin_import(&to.proj, &m)
        .await
        .map_err(|e| e.0)?;
    for p in status.missing {
        let mut at = p.received;
        loop {
            let piece = store.read_part(&p.sha256, at).await.map_err(|e| e.0)?;
            let here = to
                .engine
                .put_save_part(id, &p.sha256, at, &piece)
                .await
                .map_err(|e| e.0)?;
            at = here;
            if at >= p.size {
                break;
            }
        }
    }
    let r = to.engine.prepare_import(id).await.map_err(|e| e.0);
    store.drop_bundle(&m);
    r.map(drop)
}

/// What came whole and was killed before it had its name is not taken for there, and is finished.
#[tokio::test]
async fn a_part_that_was_killed_at_its_end_is_finished() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    let (a, b) = two();
    let (_d, store) = manager().await;
    let ws = a.workspace("cut").await;
    a.send(&ws.id, "hello").await;
    let m = pull(&a, &ws.id, &store, &Sent::default()).await.unwrap();

    let part = m.parts.iter().find(|p| p.size > 1).unwrap();
    let whole = store.part(&part.sha256);
    std::fs::rename(&whole, whole.with_extension("part")).unwrap();
    let here = store.received(part);
    assert!(here < part.size);
    let rest = std::fs::read(whole.with_extension("part")).unwrap()[here as usize..].to_vec();
    let here = store.put_part(part, here, &STANDARD.encode(rest)).await;
    assert_eq!(here.unwrap(), part.size);
    assert!(whole.is_file());

    // The same at a destination.
    let saved = store.newest(&ws.id).unwrap().unwrap();
    let first = b.engine.begin_import(&b.proj, &saved.manifest);
    let commits = first.await.unwrap().commits;
    let to_send = store.for_import(&saved, &commits).await.unwrap();
    let left = b.engine.begin_import(&b.proj, &to_send).await.unwrap();
    let parts = b.dir.join("incoming").join(&ws.id).join("parts");
    for p in &left.missing {
        let mut all = Vec::new();
        while (all.len() as i64) < p.size {
            let piece = store.read_part(&p.sha256, all.len() as i64).await.unwrap();
            all.extend(STANDARD.decode(piece).unwrap());
        }
        std::fs::write(parts.join(format!("{}.part", p.sha256)), all).unwrap();
    }
    push(&b, &ws.id, &store).await.unwrap();
}

/// A turn that goes on while it is saved moves its checkpoints, and so does a later save here.
#[tokio::test]
async fn a_checkpoint_that_moves_meanwhile_arrives_as_it_was() {
    let (a, b) = two();
    let (_d, store) = manager().await;
    let ws = a.workspace("moving").await;
    let id = ws.id.clone();
    let point = |n: usize| {
        std::fs::write(format!("{}/n.txt", ws.worktree_path), n.to_string()).unwrap();
        git(&ws.worktree_path, &["add", "n.txt"]);
        let tree = git_out(&ws.worktree_path, &["write-tree"]).unwrap();
        let made = git_out(
            &ws.worktree_path,
            &["commit-tree", tree.trim(), "-m", &n.to_string()],
        );
        let name = format!("refs/recur/checkpoints/{id}/msg/start");
        let made = made.unwrap();
        git(&ws.worktree_path, &["update-ref", &name, made.trim()]);
        made.trim().to_owned()
    };
    let first = point(1);
    let moved = Arc::new(AtomicUsize::new(0));
    a.engine.set_fault_hook({
        let (tree, name, moved) = (
            ws.worktree_path.clone(),
            format!("refs/recur/checkpoints/{id}/msg/start"),
            moved.clone(),
        );
        move |p| {
            if p == "take:listed" && moved.fetch_add(1, Ordering::SeqCst) == 0 {
                git(&tree, &["update-ref", &name, "HEAD"]);
            }
            false
        }
    });
    pull(&a, &id, &store, &Sent::default()).await.unwrap();
    assert_eq!(moved.load(Ordering::SeqCst), 1);
    let saved = store.newest(&id).unwrap().unwrap();
    // A later save has another, and the one before is what is sent.
    point(2);
    pull(&a, &id, &store, &Sent::default()).await.unwrap();
    let begun = b.engine.begin_import(&b.proj, &saved.manifest).await;
    let m = store
        .for_import(&saved, &begun.unwrap().commits)
        .await
        .unwrap();
    let left = b.engine.begin_import(&b.proj, &m).await.unwrap();
    for p in left.missing {
        let mut at = 0;
        while at < p.size {
            let piece = store.read_part(&p.sha256, at).await.unwrap();
            let put = b.engine.put_save_part(&id, &p.sha256, at, &piece);
            at = put.await.unwrap();
        }
    }
    b.engine.prepare_import(&id).await.unwrap();
    git(&b.repo, &["cat-file", "-e", &first]);
}

async fn hold(from: &Node, id: &str) -> Result<(), String> {
    from.engine
        .quiesce_workspace(id, false, Duration::from_secs(10), Duration::from_secs(60))
        .await
        .map_err(|e| e.0)
}

/// The move, as a Manager runs it.
async fn move_to(
    from: &Node,
    to: &Node,
    id: &str,
    store: &SaveStore,
    sent: &Sent,
) -> Result<Workspace, String> {
    pull(from, id, store, sent).await?;
    push(to, id, store).await?;
    hold(from, id).await?;
    let m = pull(from, id, store, sent).await?;
    push(to, id, store).await?;
    let r = from
        .engine
        .release_workspace(id, &to.place(), m.generation + 1, &m.digest)
        .await
        .map_err(|e| e.0)?;
    let ws = to.engine.activate_workspace(&r).await.map_err(|e| e.0)?;
    from.engine
        .discard_copy(id, r.generation, false, false)
        .await
        .map_err(|e| e.0)?;
    Ok(ws)
}

/// Writes something of every kind a workspace has.
async fn furnish(n: &Node, id: &str) {
    let ws = n.ws(id);
    let wt = ws.worktree_path.clone();
    n.send(id, "hello").await;
    let sess = n.store.session_for_loop_agent(id, "PA").unwrap();
    n.store
        .append_message(
            &sess.id,
            Message {
                role: "assistant".into(),
                stream_status: "complete".into(),
                duration_ms: 5,
                content: Some(vec![
                    ContentBlock::thinking(&format!("look at {wt}/x"), "sig", 0),
                    ContentBlock::tool_use(
                        "int-1",
                        "prov-1",
                        "Read",
                        &json!({"file_path": format!("{wt}/src/a.rs"), "other": format!("{wt}-2/b")})
                            .to_string(),
                    ),
                ]),
                ..Message::default()
            },
        )
        .unwrap();
    n.store
        .append_message(
            &sess.id,
            Message {
                role: "user".into(),
                provider: "claude-code".into(),
                stream_status: "complete".into(),
                content: Some(vec![ContentBlock::tool_result(
                    "int-1",
                    &format!("read {wt}/src/a.rs"),
                    false,
                )]),
                ..Message::default()
            },
        )
        .unwrap();
    let data = n.dir.join("workspaces").join(id);
    std::fs::create_dir_all(data.join("attachments")).unwrap();
    std::fs::write(data.join("attachments/p.png"), b"png bytes").unwrap();
    n.store
        .append_message(
            &sess.id,
            Message {
                role: "user".into(),
                stream_status: "complete".into(),
                content: Some(vec![
                    ContentBlock::text(&format!("see {}/attachments/p.png", data.display())),
                    ContentBlock::image(
                        "p",
                        "p.png",
                        "image/png",
                        &format!("workspaces/{id}/attachments/p.png"),
                    ),
                ]),
                ..Message::default()
            },
        )
        .unwrap();
    let f = n.store.add_finding(Finding {
        workspace_id: id.into(),
        file: "src/a.rs".into(),
        line: 3,
        message: "off by one".into(),
        ..Finding::default()
    });
    n.store
        .add_finding_note(id, &f.id, "agreed", "human")
        .unwrap();
    n.store.prepend_feed(
        id,
        FeedItem {
            id: "f1".into(),
            text: "older".into(),
            ..FeedItem::default()
        },
    );
    n.store.prepend_feed(
        id,
        FeedItem {
            id: "f2".into(),
            text: "newer".into(),
            ..FeedItem::default()
        },
    );
    n.store.add_escalation(Escalation {
        id: "e1".into(),
        workspace_id: id.into(),
        agent_code: "PA".into(),
        question: "which one?".into(),
        status: "open".into(),
        ..Escalation::default()
    });
    n.store
        .save_chat_wakeup(&ChatWakeup {
            workspace_id: id.into(),
            chat: "PA".into(),
            due_at: 4_102_444_800_000,
            reason: "look again".into(),
        })
        .unwrap();
    n.store
        .add_pr(Pr {
            id: "41".into(),
            number: 41,
            source: PrSource::Local,
            workspace_id: id.into(),
            project_id: n.proj.clone(),
            title: "local".into(),
            pending_comments: vec![PendingLineComment {
                id: "c1".into(),
                file: "src/a.rs".into(),
                body: "unsent".into(),
                ..PendingLineComment::default()
            }],
            ..Pr::default()
        })
        .unwrap();
    n.store.update_workspace(id, |w| {
        w.issue = Some(IssueRef {
            source: "linear".into(),
            id: "uuid".into(),
            key: "BOTFUN-1".into(),
        });
        w.plan = Some(Plan {
            summary: "the plan".into(),
            steps: vec![PlanStep {
                id: "s1".into(),
                title: "do it".into(),
                ..PlanStep::default()
            }],
            ..Plan::default()
        });
        w.parent_id = "elsewhere.parent-0123456789abcdef0123456789abcdef".into();
        w.schedule_id = "sched-1".into();
    });
    n.engine.ask_user_broker().park(
        UserQuestion {
            workspace_id: id.into(),
            agent_code: "PA".into(),
            question: "tabs or spaces?".into(),
            ..UserQuestion::default()
        },
        None,
    );
    std::fs::create_dir_all(data.join("artifacts")).unwrap();
    std::fs::write(data.join("artifacts/report.md"), format!("at {wt}")).unwrap();
    let editor = json!({
        "openFiles": ["src/a.rs", ".env", format!("{wt}/abs.rs")],
        "selectedPath": "src/a.rs",
        "buffers": {"src/a.rs": {"doc": "draft"}, ".env": {"doc": format!("K={SECRET}")}},
    });
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    std::io::Write::write_all(&mut gz, editor.to_string().as_bytes()).unwrap();
    std::fs::write(data.join("editor-session.json.gz"), gz.finish().unwrap()).unwrap();
    std::fs::write(data.join("terminals.json.gz"), SECRET).unwrap();
    std::fs::create_dir_all(format!("{wt}/src")).unwrap();
    std::fs::write(format!("{wt}/src/a.rs"), "one\n").unwrap();
    std::fs::write(format!("{wt}/.gitignore"), "target\n.env\n").unwrap();
    git(&wt, &["add", "-A"]);
    git(&wt, &["commit", "-qm", "work"]);
    std::fs::write(format!("{wt}/src/a.rs"), "two\n").unwrap();
    git(&wt, &["add", "-A"]);
    std::fs::write(format!("{wt}/src/a.rs"), "three\n").unwrap();
    std::fs::write(format!("{wt}/new"), "untracked\n").unwrap();
    std::fs::create_dir_all(format!("{wt}/target")).unwrap();
    std::fs::write(format!("{wt}/target/big"), "ignored\n").unwrap();
    std::fs::write(format!("{wt}/.env"), format!("K={SECRET}\n")).unwrap();
}

fn files(dir: &Path, rel: &str, out: &mut BTreeMap<String, Vec<u8>>) {
    for e in std::fs::read_dir(dir.join(rel))
        .into_iter()
        .flatten()
        .flatten()
    {
        let at = format!("{rel}/{}", e.file_name().to_string_lossy());
        if e.path().is_dir() {
            files(dir, &at, out);
        } else {
            out.insert(at, std::fs::read(e.path()).unwrap());
        }
    }
}

/// All of a workspace, as it reads on any machine.
fn picture(n: &Node, id: &str) -> Value {
    let ws = n.ws(id);
    let t = Tokens::new(&n.dir, &ws.worktree_path, id, false);
    let clean = |v: Value| -> Value { serde_json::from_str(&t.out(&v.to_string())).unwrap() };
    let mut w = ws.clone();
    (w.worktree_path, w.project_id, w.schedule_id) = Default::default();
    (w.port, w.generation, w.last_activity_at) = (0, 0, 0);
    w.diff = Default::default();
    let agents: Vec<_> = n
        .store
        .agents(id)
        .into_iter()
        .map(|mut a| {
            a.session_id.clear();
            a
        })
        .collect();
    let sessions = n.store.sessions_for_loop(id).unwrap_or_default();
    let chats: Vec<Value> = sessions
        .iter()
        .map(|s| {
            let cfg = AgentConfig {
                fork_inject: false,
                ..AgentConfig::parse(&s.config_json)
            };
            let mut messages = n
                .store
                .session_transcript(&s.id)
                .unwrap()
                .unwrap_or_default();
            for b in messages
                .iter_mut()
                .flat_map(|m| m.content.iter_mut().flatten())
            {
                if b.r#type == "thinking" {
                    // As it was signed, wherever it is read.
                    b.content_json = json!(b.content_json.replace('/', "|")).to_string();
                }
            }
            json!({
                "id": s.id, "kind": s.kind, "created": s.created_at, "cfg": cfg,
                "messages": messages,
            })
        })
        .collect();
    let prs: Vec<_> = n
        .store
        .prs()
        .into_iter()
        .filter(|p| p.workspace_id == id)
        .map(|p| json!({"t": p.title, "pending": p.pending_comments, "n": p.number}))
        .collect();
    let mut disk = BTreeMap::new();
    for f in ["artifacts", "attachments"] {
        files(&n.dir.join("workspaces").join(id), f, &mut disk);
    }
    let g = |args: &[&str]| git_out(&ws.worktree_path, args).unwrap_or_default();
    let mut code = BTreeMap::new();
    for e in g(&["ls-files", "-co", "--exclude-standard"]).lines() {
        let p = Path::new(&ws.worktree_path).join(e);
        code.insert(e.to_owned(), std::fs::read(p).ok());
    }
    let questions: Vec<String> = n
        .engine
        .pending_ask_users()
        .into_iter()
        .filter(|q| q.workspace_id == id)
        .map(|q| q.question)
        .collect();
    clean(json!({
        "workspace": w,
        "agents": agents,
        "chats": chats,
        "feed": n.store.feed(id),
        "findings": n.store.findings(id),
        "escalation": n.store.escalation(&format!("{id}\u{1e}PA")),
        "prs": prs,
        "questions": questions,
        "disk": disk,
        "code": code,
        "status": g(&["status", "--porcelain=v2", "--untracked-files=all"]),
        "staged": g(&["diff", "--cached"]),
        "log": g(&["log", "--format=%H %s"]),
        "branch": g(&["symbolic-ref", "HEAD"]),
        "checkpoints": g(&["for-each-ref", &format!("refs/recur/checkpoints/{id}/")]),
    }))
}

/// Compares by part, so that a difference says where.
fn assert_same(a: &Value, b: &Value, what: &str) {
    for (k, v) in a.as_object().unwrap() {
        assert_eq!(v, &b[k], "{what}: {k}");
    }
}

fn two() -> (Node, Node) {
    let a = Node::new("ma", "proj", None);
    let b = Node::new("mb", "elsewhere", Some(&a.repo));
    (a, b)
}

#[tokio::test]
async fn a_box_carries_its_cli_sessions_to_a_box_made_again() {
    let (_d, store) = manager().await;
    let sent = Sent::default();
    let (ta, tb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let da = std::fs::canonicalize(ta.path()).unwrap();
    let db = std::fs::canonicalize(tb.path()).unwrap();
    let pa = capture("sess", "reply").provider_with_sessions(&da.join("projects"));
    let a = Node::at("ma", "proj", None, da.clone(), Some(pa));
    let cb = capture("sess", "reply");
    let pb = cb.provider_with_sessions(&db.join("projects"));
    let b = Node::at("mb", "elsewhere", Some(&a.repo), db.clone(), Some(pb));
    let ws = a.workspace("boxed").await;
    let id = ws.id.as_str();
    a.send(id, "hello").await;
    let handle = a
        .store
        .session_for_loop_agent(id, "PA")
        .unwrap()
        .provider_session_ref;
    assert!(!handle.is_empty());
    let project = Path::new("projects/-home-recur-wt");
    let file = project.join(format!("{handle}.jsonl"));
    let side = project.join(&handle).join("subagents/agent-1.jsonl");
    for (f, text) in [(&file, "history"), (&side, "side")] {
        std::fs::create_dir_all(da.join(f).parent().unwrap()).unwrap();
        std::fs::write(da.join(f), text).unwrap();
    }
    a.engine.in_sandbox(Arc::new(|| None));
    b.engine.in_sandbox(Arc::new(|| None));

    move_to(&a, &b, id, &store, &sent).await.unwrap();
    assert_eq!(std::fs::read_to_string(db.join(&file)).unwrap(), "history");
    assert_eq!(std::fs::read_to_string(db.join(&side)).unwrap(), "side");
    let sess = b.store.session_for_loop_agent(id, "PA").unwrap();
    assert_eq!(sess.provider_session_ref, handle);
    assert!(!AgentConfig::parse(&sess.config_json).fork_inject);
    b.engine
        .send_maestro_message_to(id, "PA", "loop on", &[], "")
        .await;
    let req = cb.specs.lock().last().cloned().unwrap();
    assert_eq!(req.resume_session, handle, "a Loop turn resumes");
    b.send(id, "and now?").await;
    let req = cb.specs.lock().last().cloned().unwrap();
    assert_eq!(req.resume_session, handle, "it resumes");
}

#[tokio::test]
async fn everything_moves_and_comes_back() {
    let (a, b) = two();
    let (_d, store) = manager().await;
    let sent = Sent::default();
    let ws = a.workspace("moving").await;
    let id = ws.id.as_str();
    furnish(&a, id).await;
    a.store.update_workspace(id, |w| w.schedule_id.clear());
    let before = picture(&a, id);
    let moved = move_to(&a, &b, id, &store, &sent).await.unwrap();
    assert_eq!(moved.generation, 1);
    assert_same(&before, &picture(&b, id), "at b");
    assert!(moved.worktree_path.starts_with(&*b.dir.to_string_lossy()));
    assert_ne!(moved.port, 0);
    assert_eq!(moved.project_id, "elsewhere");
    assert!(!Path::new(&ws.worktree_path).exists(), "discarded");
    assert!(a.store.workspace(id).is_none());
    assert!(!Path::new(&moved.worktree_path).join("target").exists());
    assert!(!Path::new(&moved.worktree_path).join(".env").exists());
    // What came in has this machine's paths, and its thinking as it was signed.
    let sess = b.store.session_for_loop_agent(id, "PA").unwrap();
    let chat = serde_json::to_string(&b.store.session_transcript(&sess.id).unwrap()).unwrap();
    assert!(chat.contains(&format!("{}/src/a.rs", moved.worktree_path)));
    assert!(chat.contains(&format!("look at {}/x", ws.worktree_path)));
    assert!(!chat.contains('\u{fdd0}'));
    assert_eq!(sess.provider_session_ref, "");
    assert!(AgentConfig::parse(&sess.config_json).fork_inject);
    // Its next turn knows the chat.
    b.send(id, "and now?").await;
    let req = b
        .script
        .as_ref()
        .unwrap()
        .specs
        .lock()
        .last()
        .cloned()
        .unwrap();
    assert!(req.prompt.contains("hello") && req.prompt.contains("and now?"));
    assert_eq!(req.resume_session, "");

    move_to(&b, &a, id, &store, &sent).await.unwrap();
    assert_eq!(a.ws(id).generation, 2);
    assert!(a.runs(id) && !b.runs(id));
}

#[tokio::test]
async fn twenty_moves_with_chats_between() {
    let (a, b) = two();
    let (_d, store) = manager().await;
    let sent = Sent::default();
    let ws = a.workspace("pingpong").await;
    let id = ws.id.clone();
    furnish(&a, &id).await;
    let nodes = [&a, &b];
    let seed: usize = 7;
    for i in 0..20 {
        let (from, to) = (nodes[i % 2], nodes[(i + 1) % 2]);
        let wt = from.ws(&id).worktree_path;
        from.send(&id, &format!("message {i}")).await;
        std::fs::write(format!("{wt}/f{}", (i * seed) % 5), format!("{i}\n")).unwrap();
        match i % 4 {
            0 => git(&wt, &["add", "-A"]),
            1 => git(&wt, &["commit", "-qam", &format!("c{i}"), "--allow-empty"]),
            2 => {
                let _ = std::fs::remove_file(format!("{wt}/new"));
            }
            _ => git(&wt, &["commit", "-q", "--amend", "-m", &format!("r{i}")]),
        }
        from.store.update_workspace(&id, |w| w.schedule_id.clear());
        let before = picture(from, &id);
        move_to(from, to, &id, &store, &sent)
            .await
            .unwrap_or_else(|e| panic!("move {i}: {e}"));
        assert_same(&before, &picture(to, &id), &format!("move {i}"));
        assert!(!from.runs(&id) && to.runs(&id));
        store.prune(i64::MAX / 2).await.unwrap();
    }
    assert_eq!(a.ws(&id).generation, 20);
    let msgs = a
        .store
        .session_transcript(&a.store.session_for_loop_agent(&id, "PA").unwrap().id)
        .unwrap()
        .unwrap();
    for i in 0..20 {
        assert!(
            msgs.iter().any(|m| serde_json::to_string(m)
                .unwrap()
                .contains(&format!("message {i}\""))),
            "message {i}"
        );
    }
    assert_eq!(store.list(&id).unwrap().len(), super::store::KEEP_LAST);
}

/// Points of the code a process may die at, and the Manager's own steps.
const FAULTS: [&str; 14] = [
    "manager:pulled",
    "manager:pushed",
    "prepare:restore",
    "prepare:restored",
    "prepare:done",
    "manager:held",
    "take:rows",
    "release:checked",
    "release:before",
    "release:after",
    "manager:released",
    "activate:before",
    "activate:after",
    "discard:rows",
];

/// Where everything stops, at the `nth` time the point is reached.
#[derive(Clone)]
struct Fault {
    point: &'static str,
    nth: usize,
    seen: Arc<AtomicUsize>,
    hit: Arc<tokio::sync::Notify>,
}

impl Fault {
    fn here(&self, p: &str) -> bool {
        let hit = p == self.point && self.seen.fetch_add(1, Ordering::SeqCst) + 1 == self.nth;
        if hit {
            self.hit.notify_one();
        }
        hit
    }

    async fn manager(&self, p: &str) {
        if self.here(p) {
            std::future::pending::<()>().await;
        }
    }
}

/// What the Manager writes before each step.
#[derive(Default, Clone)]
struct Journal {
    released: Option<WorkspaceRelease>,
    digest: String,
    generation: i64,
    moving: bool,
}

async fn journaled(
    from: &Node,
    to: &Node,
    id: &str,
    store: &SaveStore,
    j: &Mutex<Journal>,
    f: &Fault,
) -> Result<(), String> {
    let sent = Sent::default();
    pull(from, id, store, &sent).await?;
    f.manager("manager:pulled").await;
    push(to, id, store).await?;
    f.manager("manager:pushed").await;
    hold(from, id).await?;
    f.manager("manager:held").await;
    let m = pull(from, id, store, &sent).await?;
    push(to, id, store).await?;
    *j.lock() = Journal {
        moving: true,
        digest: m.digest.clone(),
        generation: m.generation + 1,
        released: None,
    };
    let r = from
        .engine
        .release_workspace(id, &to.place(), m.generation + 1, &m.digest)
        .await
        .map_err(|e| e.0)?;
    j.lock().released = Some(r.clone());
    f.manager("manager:released").await;
    to.engine.activate_workspace(&r).await.map_err(|e| e.0)?;
    from.engine
        .discard_copy(id, r.generation, false, false)
        .await
        .map_err(|e| e.0)?;
    Ok(())
}

/// What a Manager does with an unfinished move when it starts: asks the source, which is the
/// one that knows, and goes on or back.
async fn finish(from: &Node, to: &Node, id: &str, j: &Journal) -> Result<bool, String> {
    let mut release = j.released.clone();
    if release.is_none() && j.moving {
        // Asking again answers what was decided. Without a hold it decides nothing.
        release = from
            .engine
            .release_workspace(id, &to.place(), j.generation, &j.digest)
            .await
            .ok();
    }
    let Some(r) = release else {
        to.engine.drop_import(id).await.map_err(|e| e.0)?;
        from.engine.unquiesce_workspace(id).await;
        return Ok(false);
    };
    to.engine.activate_workspace(&r).await.map_err(|e| e.0)?;
    to.engine.activate_workspace(&r).await.map_err(|e| e.0)?;
    from.engine
        .discard_copy(id, r.generation, false, false)
        .await
        .map_err(|e| e.0)?;
    from.engine
        .discard_copy(id, r.generation, false, false)
        .await
        .map_err(|e| e.0)?;
    Ok(true)
}

/// Kills the source, the destination or both at every point: never can an agent run on both
/// sides, afterwards it can on exactly one, and that one has everything.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn killed_at_every_step() {
    // `RECUR_SAVE_FAULTS=all` kills each side alone too.
    let all = std::env::var("RECUR_SAVE_FAULTS").is_ok();
    let sides: &[&str] = if all {
        &["source", "destination", "both", "manager"]
    } else {
        &["both"]
    };
    let mut runs = tokio::task::JoinSet::new();
    for point in FAULTS {
        for nth in 1..=2 {
            for dead in sides {
                if runs.len() >= 6 {
                    runs.join_next().await.unwrap().unwrap();
                }
                runs.spawn(killed(point, nth, dead));
            }
        }
    }
    while let Some(r) = runs.join_next().await {
        r.unwrap();
    }
}

async fn killed(point: &'static str, nth: usize, dead: &'static str) {
    let what = format!("{point} #{nth}, {dead}");
    let (mut a, mut b) = two();
    let (_d, store) = manager().await;
    let ws = a.workspace("killed").await;
    let id = ws.id.clone();
    furnish(&a, &id).await;
    a.store.update_workspace(&id, |w| w.schedule_id.clear());
    let mut before = picture(&a, &id);
    let j = Mutex::new(Journal::default());
    let f = Fault {
        point,
        nth,
        seen: Arc::default(),
        hit: Arc::default(),
    };
    for n in [&a, &b] {
        let f = f.clone();
        n.engine.set_fault_hook(move |p| f.here(p));
    }
    let reached = tokio::select! {
        r = journaled(&a, &b, &id, &store, &j, &f) => {
            r.unwrap_or_else(|e| panic!("{what}: {e}"));
            false
        }
        _ = f.hit.notified() => true,
    };
    assert!(reached || nth > 1, "{what}: never reached");
    if !reached {
        return;
    }
    assert!(!(a.runs(&id) && b.runs(&id)), "{what}: both run");
    // A question waits in memory: it does not outlive the process that has it.
    let a_had = a.store.owner(&id).is_none_or(|o| o.released.is_none());
    if matches!(dead, "source" | "both") {
        a.restart();
    } else {
        a.engine.set_fault_hook(|_| false);
    }
    if matches!(dead, "destination" | "both") {
        b.restart();
    } else {
        b.engine.set_fault_hook(|_| false);
    }
    assert!(!(a.runs(&id) && b.runs(&id)), "{what}: both run after");
    let journal = j.lock().clone();
    let done = finish(&a, &b, &id, &journal)
        .await
        .unwrap_or_else(|e| panic!("{what}: {e}"));
    let (here, gone) = if done { (&b, &a) } else { (&a, &b) };
    assert!(here.runs(&id), "{what}: owner cannot run");
    assert!(!gone.runs(&id), "{what}: the other can");
    let mut after = picture(here, &id);
    let restarted = match done {
        true => point == "discard:rows" && matches!(dead, "destination" | "both"),
        false => a_had && matches!(dead, "source" | "both"),
    };
    if restarted {
        for p in [&mut before, &mut after] {
            p["questions"] = Value::Null;
            p["workspace"]["phase"] = Value::Null;
        }
    }
    assert_same(&before, &after, &what);
    if !done {
        // Nothing of the try is left, and another one works.
        assert!(b.store.workspace(&id).is_none());
        assert!(!b.dir.join("incoming").join(&id).exists());
        let left = git_out(&b.repo, &["worktree", "list"]).unwrap();
        assert_eq!(left.lines().count(), 1, "{what}: {left}");
        move_to(&a, &b, &id, &store, &Sent::default())
            .await
            .unwrap_or_else(|e| panic!("{what}: again: {e}"));
    }
    assert!(b.runs(&id) && !a.runs(&id), "{what}");
}

#[tokio::test]
async fn steps_repeated_late_or_out_of_order() {
    let (a, b) = two();
    let (_d, store) = manager().await;
    let sent = Sent::default();
    let ws = a.workspace("order").await;
    let id = ws.id.as_str();
    let r = |g: i64, digest: &str| WorkspaceRelease {
        workspace_id: id.into(),
        generation: g,
        to: b.place(),
        digest: digest.into(),
        recovered: false,
    };
    // Nothing is released that is not held, and nothing activates that is not prepared.
    let m = pull(&a, id, &store, &sent).await.unwrap();
    let e = a
        .engine
        .release_workspace(id, &b.place(), 1, &m.digest)
        .await
        .unwrap_err();
    assert!(e.0.contains("not held"), "{e}");
    assert!(b.engine.activate_workspace(&r(1, &m.digest)).await.is_err());
    push(&b, id, &store).await.unwrap();
    assert!(b.store.workspace(id).is_none(), "hidden");
    assert!(b.engine.list_save_marks().is_empty());
    // A release of something else, of another generation.
    hold(&a, id).await.unwrap();
    assert!(
        a.engine
            .release_workspace(id, &b.place(), 2, &m.digest)
            .await
            .is_err()
    );
    assert!(
        a.engine
            .release_workspace(id, &b.place(), 1, "other")
            .await
            .is_err()
    );
    let e = b
        .engine
        .activate_workspace(&r(1, "other"))
        .await
        .unwrap_err();
    assert!(e.0.contains("not the save"), "{e}");
    assert!(b.engine.activate_workspace(&r(2, &m.digest)).await.is_err());
    // Released: the same again, not to another place.
    let rel = a
        .engine
        .release_workspace(id, &b.place(), 1, &m.digest)
        .await
        .unwrap();
    let again = a
        .engine
        .release_workspace(id, &b.place(), 1, &m.digest)
        .await
        .unwrap();
    assert_eq!(rel, again);
    let e = a
        .engine
        .release_workspace(
            id,
            &Place {
                machine: "mc".into(),
                ..Place::default()
            },
            1,
            &m.digest,
        )
        .await
        .unwrap_err();
    assert_eq!(Refusal::place(&e.0), Some("the mb box"));
    assert!(
        a.engine
            .quiesce_workspace(id, false, Duration::ZERO, Duration::ZERO)
            .await
            .is_err()
    );
    assert!(a.engine.take_save(id, &SaveHave::default()).await.is_err());
    a.engine.unquiesce_workspace(id).await;
    assert!(!a.runs(id) && !b.runs(id));
    b.engine.activate_workspace(&rel).await.unwrap();
    b.engine.activate_workspace(&rel).await.unwrap();
    assert!(
        b.engine.begin_import(&b.proj, &m).await.is_err(),
        "already here"
    );
    b.engine.drop_import(id).await.unwrap();
    assert!(b.runs(id), "a late drop leaves the workspace");
    // It moves back; late steps of the first move change nothing.
    let e = push(&a, id, &store).await.unwrap_err();
    assert!(e.contains("discard it first"), "{e}");
    a.engine.discard_copy(id, 1, false, false).await.unwrap();
    // A save of the owner before may be imported, and not with that owner's release.
    push(&a, id, &store).await.unwrap();
    let e = a.engine.activate_workspace(&rel).await.unwrap_err();
    assert!(e.0.contains("is over"), "{e}");
    a.engine.drop_import(id).await.unwrap();
    move_to(&b, &a, id, &store, &sent).await.unwrap();
    assert!(
        a.engine
            .release_workspace(id, &b.place(), 1, &m.digest)
            .await
            .is_err()
    );
    assert!(a.engine.discard_copy(id, 1, false, false).await.is_err());
    assert!(b.engine.activate_workspace(&rel).await.is_err());
    assert!(
        !a.engine
            .supersede_workspace(id, &b.place(), 1)
            .await
            .unwrap()
    );
    assert!(a.runs(id) && !b.runs(id));
}

#[tokio::test]
async fn a_released_workspace_refuses_and_still_reads() {
    let (a, b) = two();
    let (_d, store) = manager().await;
    let ws = a.workspace("released").await;
    let id = ws.id.as_str();
    furnish(&a, id).await;
    let sent = Sent::default();
    let m = pull(&a, id, &store, &sent).await.unwrap();
    hold(&a, id).await.unwrap();
    let said = a.send(id, "while held").await;
    assert_eq!(said, Refusal::Moving.to_string());
    a.engine
        .release_workspace(id, &b.place(), 1, &m.digest)
        .await
        .unwrap();
    let w = a.ws(id);
    assert_eq!(w.released.as_ref().unwrap().to.name, "the mb box");
    let e = &a.engine;
    let moved = |r: std::result::Result<(), String>| {
        let text = r.expect_err("refused");
        assert_eq!(Refusal::place(&text), Some("the mb box"), "{text}");
    };
    moved(Err(a.send(id, "hi").await));
    moved(e.change(id).map(drop).map_err(|e| e.0));
    moved(e.agent_turn(id).map(drop).map_err(|e| e.to_string()));
    moved(e.dispatch(w.clone()).await.map_err(|e| e.0));
    moved(e.remove_workspace(id).await.map(drop).map_err(|e| e.0));
    moved(e.delete_workspace(id).await.map_err(|e| e.0));
    assert!(e.register_chat_turn(id, "PA", Default::default()).is_none());
    assert!(
        e.register_chat_turn_if_idle(id, "PA", Default::default())
            .is_none()
    );
    assert!(!e.lock_chat_life(id, "PA").await.1);
    a.store.update_workspace(id, |w| {
        w.state = WorkspaceState::Paused;
        w.phase = crate::lifecycle::PHASE_INTERRUPTED.into();
        w.checkpoint = Some(Default::default());
        w.released = None;
        w.generation = 9;
    });
    assert!(a.ws(id).released.is_some(), "no row write undoes it");
    assert!(e.workspaces_pending_loop_auto_resume().is_empty());
    e.resume(id).await;
    e.auto_resume().await;
    assert!(e.running_loops_on(id).is_empty());
    // A due wakeup stays with the copy.
    e.fire_due_wakeups(chrono::DateTime::<chrono::Utc>::MAX_UTC);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        a.script.as_ref().unwrap().specs.lock().len(),
        1,
        "only the first send ran"
    );
    assert!(!e.workspace_chat_items(id, "PA").await.is_empty());
    assert!(!a.store.findings(id).is_empty());
    assert!(e.pending_ask_users().is_empty());
}

#[tokio::test]
async fn it_stays_released_after_a_restart() {
    let (mut a, b) = two();
    let (_d, store) = manager().await;
    let ws = a.workspace("again").await;
    let id = ws.id.clone();
    let sess_id = {
        a.send(&id, "hello").await;
        a.store.session_for_loop_agent(&id, "PA").unwrap().id
    };
    let m = pull(&a, &id, &store, &Sent::default()).await.unwrap();
    hold(&a, &id).await.unwrap();
    a.engine
        .release_workspace(&id, &b.place(), 1, &m.digest)
        .await
        .unwrap();
    a.store
        .update_agent(&id, "PA", |g| g.status = "working".into());
    a.store.set_session_status(&sess_id, "streaming").unwrap();
    a.restart();
    assert!(!a.runs(&id));
    assert!(a.engine.interrupted_chats.lock().is_empty());
    assert_eq!(a.ws(&id).generation, 1);
}

#[tokio::test]
async fn quiesce_waits_times_out_and_lets_go() {
    let hold_turn = HoldInject::new();
    let tmp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(tmp.path()).unwrap();
    let a = Node::at("ma", "proj", None, dir, Some(hold_turn.provider()));
    let ws = a.workspace("busy").await;
    let id = ws.id.clone();
    let (e, id2) = (a.engine.clone(), id.clone());
    let turn = tokio::spawn(async move {
        e.send_workspace_message(&id2, "PA", "work", "sonnet", None, &[], "agent", "")
            .await
    });
    hold_turn.started.cancelled().await;
    let e = a
        .engine
        .quiesce_workspace(
            &id,
            false,
            Duration::from_millis(100),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert_eq!(e.0, recur_domain::HOLD_WAITS);
    assert!(a.engine.check_owner(&id).is_err(), "still held");
    a.engine.unquiesce_workspace(&id).await;
    assert!(a.engine.check_owner(&id).is_ok(), "as before");
    // A save in mid-turn says what the chat has so far.
    let m = a.engine.take_save(&id, &SaveHave::default()).await.unwrap();
    assert!(m.parts.iter().any(|p| p.name.starts_with("chat/")));
    // It waits for the turn, and refuses another meanwhile.
    let (e, id2) = (a.engine.clone(), id.clone());
    let q = tokio::spawn(async move {
        e.quiesce_workspace(
            &id2,
            false,
            Duration::from_secs(20),
            Duration::from_millis(300),
        )
        .await
    });
    let held = || a.engine.check_owner(&id).is_err();
    assert!(eventually(Duration::from_secs(5), held).await);
    let said = a
        .engine
        .send_workspace_message(&id, "PA2", "other", "sonnet", None, &[], "agent", "")
        .await;
    assert_eq!(said, Refusal::Moving.to_string());
    assert!(!q.is_finished());
    // A person goes on editing while it waits.
    assert!(a.engine.edit(&id).is_ok() && a.engine.change(&id).is_err());
    hold_turn.release.cancel();
    q.await.unwrap().unwrap();
    assert_eq!(turn.await.unwrap(), "done");
    assert!(held() && a.engine.edit(&id).is_err());
    a.engine.unquiesce_workspace(&id).await;
    assert!(!held());
    // A Manager that dies leaves a hold that ends.
    a.engine
        .quiesce_workspace(&id, false, Duration::ZERO, Duration::from_secs(2))
        .await
        .unwrap();
    assert!(held());
    assert!(eventually(Duration::from_secs(30), || !held()).await);
    // Deleting it meanwhile calls the move off, and a held one is not deleted.
    a.engine
        .quiesce_workspace(&id, false, Duration::ZERO, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(a.engine.delete_workspace(&id).await.is_err());
    a.engine.unquiesce_workspace(&id).await;
    a.engine.delete_workspace(&id).await.unwrap();
    assert!(hold(&a, &id).await.is_err());
}

/// "Stop and move" ends what runs as a person does, and nothing starts after it.
#[tokio::test]
async fn quiesce_stops_a_turn() {
    let hold_turn = HoldInject::new();
    let tmp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(tmp.path()).unwrap();
    let a = Node::at("ma", "proj", None, dir, Some(hold_turn.provider()));
    let id = a.workspace("stopped").await.id;
    let (e, id2) = (a.engine.clone(), id.clone());
    let turn = tokio::spawn(async move {
        e.send_workspace_message(&id2, "PA", "work", "sonnet", None, &[], "agent", "")
            .await
    });
    hold_turn.started.cancelled().await;
    a.engine
        .quiesce_workspace(&id, true, Duration::from_secs(10), Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(
        turn.await.unwrap(),
        crate::turn::finalize::CHAT_STOPPED_REPLY
    );
    assert_eq!(a.send(&id, "next").await, Refusal::Moving.to_string());
}

#[tokio::test]
async fn refused_moves() {
    let (a, b) = two();
    let (_d, store) = manager().await;
    let sent = Sent::default();
    let ws = a.workspace("refused").await;
    let id = ws.id.as_str();
    let wt = ws.worktree_path.as_str();
    let main = a.engine.open_main_workspace(&a.proj).await.unwrap();
    assert!(
        a.engine
            .take_save(&main.id, &SaveHave::default())
            .await
            .is_err()
    );
    // Code in the middle of something.
    std::fs::write(Path::new(&a.repo).join("README.md"), "theirs\n").unwrap();
    git(&a.repo, &["commit", "-qam", "theirs"]);
    std::fs::write(format!("{wt}/README.md"), "ours\n").unwrap();
    git(wt, &["commit", "-qam", "ours"]);
    let _ = git_out(wt, &["merge", "main"]);
    let e = pull(&a, id, &store, &sent).await.unwrap_err();
    assert!(e.contains("a merge is in progress"), "{e}");
    git(wt, &["merge", "--abort"]);
    // What cannot be carried is named, saved without, and not moved.
    std::fs::write(format!("{wt}/server.pem"), SECRET).unwrap();
    let m = pull(&a, id, &store, &sent).await.unwrap();
    assert_eq!(m.skipped[0].path, "server.pem");
    hold(&a, id).await.unwrap();
    let e = a
        .engine
        .release_workspace(id, &b.place(), 1, &m.digest)
        .await
        .unwrap_err();
    assert!(e.0.contains("server.pem"), "{e}");
    assert!(a.engine.check_owner(id).is_err(), "still held");
    a.engine.unquiesce_workspace(id).await;
    assert!(a.runs(id));
    std::fs::remove_file(format!("{wt}/server.pem")).unwrap();
    // A change after the save.
    let m = pull(&a, id, &store, &sent).await.unwrap();
    push(&b, id, &store).await.unwrap();
    hold(&a, id).await.unwrap();
    std::fs::write(format!("{wt}/late"), "x").unwrap();
    let e = a
        .engine
        .release_workspace(id, &b.place(), 1, &m.digest)
        .await
        .unwrap_err();
    assert!(e.0.contains("changed since"), "{e}");
    a.engine.unquiesce_workspace(id).await;
    b.engine.drop_import(id).await.unwrap();
    // A branch of the destination that has something else.
    git(&b.repo, &["checkout", "-q", "-b", &ws.branch]);
    let e = push(&b, id, &store).await.unwrap_err();
    assert!(e.contains("checked out"), "{e}");
    git(&b.repo, &["checkout", "-q", "main"]);
    git(&b.repo, &["branch", "-D", &ws.branch]);
    // A setup that fails says so, and the workspace is usable where it was.
    b.engine.drop_import(id).await.unwrap();
    let toml = Path::new(&b.repo).join(".recur/project.toml");
    std::fs::write(&toml, "[scripts]\nsetup = \"exit 3\"\n").unwrap();
    let p = b.store.project(&b.proj).unwrap();
    if !p.setup_cmd.is_empty() {
        let e = push(&b, id, &store).await.unwrap_err();
        assert!(e.contains("setup command failed"), "{e}");
    }
    assert!(a.runs(id));
    // A newer Recur's save.
    let newer = SaveManifest {
        format: 99,
        ..m.clone()
    };
    let e = b.engine.begin_import(&b.proj, &newer).await.unwrap_err();
    assert!(e.0.contains("update Recur"), "{e}");
    let newer = SaveManifest {
        schema: 9999,
        ..m.clone()
    };
    assert!(b.engine.begin_import(&b.proj, &newer).await.is_err());
    for name in ["file/../x", "file/artifacts/../../x", "file/other/x"] {
        let mut bad = m.clone();
        bad.parts.push(SavePart {
            name: name.into(),
            sha256: "0".repeat(64),
            size: 1,
        });
        assert!(
            b.engine.begin_import(&b.proj, &bad).await.is_err(),
            "{name}"
        );
    }
    let mut bad = m.clone();
    bad.workspace_id = "../x".into();
    assert!(b.engine.begin_import(&b.proj, &bad).await.is_err());
}

#[tokio::test]
async fn damaged_parts_and_half_imports() {
    let (a, mut b) = two();
    let (_d, store) = manager().await;
    let ws = a.workspace("parts").await;
    let id = ws.id.clone();
    furnish(&a, &id).await;
    pull(&a, &id, &store, &Sent::default()).await.unwrap();
    let saved = store.newest(&id).unwrap().unwrap();
    let m = store.for_import(&saved, &[]).await.unwrap();
    let st = b.engine.begin_import(&b.proj, &m).await.unwrap();
    let p = st.missing[0].clone();
    let good = store.read_part(&p.sha256, 0).await.unwrap();
    let flip: String = good.chars().rev().collect::<String>().replace('=', "A");
    let bad = flip[..good.len() / 4 * 4].to_owned();
    let r = b.engine.put_save_part(&id, &p.sha256, 0, &bad).await;
    assert!(r.is_err(), "{r:?}");
    assert!(
        b.engine
            .prepare_import(&id)
            .await
            .unwrap_err()
            .0
            .contains("missing")
    );
    // Pieces may come twice, late, or after a restart.
    assert_eq!(
        b.engine
            .put_save_part(&id, &p.sha256, 7, &good)
            .await
            .unwrap(),
        0
    );
    b.engine
        .put_save_part(&id, &p.sha256, 0, &good)
        .await
        .unwrap();
    assert_eq!(
        b.engine
            .put_save_part(&id, &p.sha256, 0, &good)
            .await
            .unwrap(),
        p.size
    );
    b.restart();
    assert_eq!(b.engine.list_imports().await.unwrap().len(), 1);
    push(&b, &id, &store).await.unwrap();
    // A part that rots after it was checked is not imported.
    let parts = b.dir.join("incoming").join(&id).join("parts");
    let rows = &m
        .parts
        .iter()
        .find(|p| p.name.starts_with("chat/"))
        .unwrap()
        .sha256;
    let whole = std::fs::read(parts.join(rows)).unwrap();
    std::fs::write(parts.join(rows), &whole[..whole.len() - 1]).unwrap();
    hold(&a, &id).await.unwrap();
    let rel = a
        .engine
        .release_workspace(&id, &b.place(), 1, &m.digest)
        .await
        .unwrap();
    let e = b.engine.activate_workspace(&rel).await.unwrap_err();
    assert!(e.0.contains("damaged"), "{e}");
    assert!(b.store.workspace(&id).is_none());
    assert!(
        b.store
            .sessions_for_loop(&id)
            .unwrap_or_default()
            .is_empty()
    );
    std::fs::write(parts.join(rows), whole).unwrap();
    b.engine.activate_workspace(&rel).await.unwrap();
    assert!(b.runs(&id) && !a.runs(&id));
}

#[tokio::test]
async fn no_secret_is_in_a_save() {
    let (a, _b) = two();
    let (d, store) = manager().await;
    let ws = a.workspace("secrets").await;
    furnish(&a, &ws.id).await;
    let mut set = a.store.settings();
    set.linear_api_key = SECRET.into();
    a.store.set_settings(set);
    std::fs::write(format!("{}/id_ed25519", ws.worktree_path), SECRET).unwrap();
    std::fs::write(format!("{}/.env.production", ws.worktree_path), SECRET).unwrap();
    git(&ws.worktree_path, &["add", "-f", ".env.production"]);
    let m = pull(&a, &ws.id, &store, &Sent::default()).await.unwrap();
    let mut names: Vec<&str> = m.skipped.iter().map(|s| s.path.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, [".env.production", "id_ed25519"]);
    for p in &m.parts {
        let raw = std::fs::read(
            d.path()
                .join("saves/parts")
                .join(&p.sha256[..2])
                .join(&p.sha256),
        )
        .unwrap();
        let mut text = Vec::new();
        if std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(raw.as_slice()), &mut text)
            .is_err()
        {
            text = raw;
        }
        let text = String::from_utf8_lossy(&text);
        assert!(!text.contains(SECRET), "{}: {text}", p.name);
        let home = a.dir.to_string_lossy();
        if !p.name.starts_with("file/") && !p.name.starts_with("chat/") {
            assert!(
                !text.contains(&*home),
                "{} has a path of this machine: {text}",
                p.name
            );
        }
    }
    let repo = std::fs::read_dir(d.path().join("saves/repos"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let repo = repo.path().to_string_lossy().into_owned();
    let objects = git_out(&repo, &["cat-file", "--batch-all-objects", "--batch"]).unwrap();
    assert!(objects.contains("untracked") && !objects.contains(SECRET));
    use std::os::unix::fs::PermissionsExt as _;
    for p in ["saves", "saves/parts", "saves/repos", "saves/workspaces"] {
        let mode = std::fs::metadata(d.path().join(p))
            .unwrap()
            .permissions()
            .mode();
        if p != "saves" {
            assert_eq!(mode & 0o077, 0, "{p}");
        }
    }
}

/// The newest save goes on elsewhere; the machine that was away comes back to a copy.
#[tokio::test]
async fn recovered_in_mid_turn_and_the_old_owner_returns() {
    let hold_turn = HoldInject::new();
    let tmp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(tmp.path()).unwrap();
    let a = Node::at("ma", "proj", None, dir, Some(hold_turn.provider()));
    let b = Node::new("mb", "elsewhere", Some(&a.repo));
    let (_d, store) = manager().await;
    let ws = a.workspace("lost").await;
    let id = ws.id.clone();
    let (e, id2) = (a.engine.clone(), id.clone());
    let turn = tokio::spawn(async move {
        e.send_workspace_message(&id2, "PA", "long work", "sonnet", None, &[], "agent", "")
            .await
    });
    hold_turn.started.cancelled().await;
    let sess = a.store.session_for_loop_agent(&id, "PA").unwrap();
    a.store
        .append_message(
            &sess.id,
            Message {
                role: "assistant".into(),
                stream_status: STREAM_STREAMING.into(),
                content: Some(vec![
                    ContentBlock::text("so far"),
                    ContentBlock::tool_use("t-open", "p", "Bash", "{}"),
                ]),
                ..Message::default()
            },
        )
        .unwrap();
    std::fs::write(format!("{}/half", ws.worktree_path), "half\n").unwrap();
    pull(&a, &id, &store, &Sent::default()).await.unwrap();
    // After the save, and then the machine is gone.
    std::fs::write(format!("{}/late", ws.worktree_path), "late\n").unwrap();

    push(&b, &id, &store).await.unwrap();
    let saved = store.newest(&id).unwrap().unwrap();
    let recover = WorkspaceRelease {
        workspace_id: id.clone(),
        generation: saved.manifest.generation + 1,
        to: b.place(),
        digest: saved.manifest.digest.clone(),
        recovered: true,
    };
    let there = b.engine.activate_workspace(&recover).await.unwrap();
    assert_eq!(there.generation, 1);
    let wt = there.worktree_path.clone();
    assert_eq!(
        std::fs::read_to_string(format!("{wt}/half")).unwrap(),
        "half\n"
    );
    assert!(!Path::new(&wt).join("late").exists());
    // The turn that was cut goes on, with the chat it had.
    let script = b.script.clone().unwrap();
    assert!(eventually(Duration::from_secs(10), || !script.specs.lock().is_empty()).await);
    let req = script.specs.lock()[0].clone();
    assert!(req.prompt.contains("long work"), "{}", req.prompt);
    let busy = || {
        b.store
            .agent(&id, "PA")
            .is_some_and(|g| g.status == "working")
    };
    assert!(eventually(Duration::from_secs(10), || !busy()).await);
    let chat = b
        .store
        .session_transcript(&b.store.session_for_loop_agent(&id, "PA").unwrap().id);
    let chat = serde_json::to_string(&chat.unwrap()).unwrap();
    assert!(chat.contains("so far") && chat.contains("t-open"));

    // The old owner returns: its turn ends, its copy is read-only.
    assert!(
        a.engine
            .supersede_workspace(&id, &b.place(), 1)
            .await
            .unwrap()
    );
    assert!(
        a.engine
            .supersede_workspace(&id, &b.place(), 1)
            .await
            .unwrap()
    );
    turn.await.unwrap();
    assert!(!a.runs(&id) && b.runs(&id));
    let lost = a.ws(&id).released.unwrap();
    assert!(lost.lost && lost.to.name == "the mb box");
    let e = a
        .engine
        .discard_copy(&id, 1, false, false)
        .await
        .unwrap_err();
    assert!(e.0.contains("may have work"), "{e}");
    // Its saves are of an owner before the last.
    pull(&b, &id, &store, &Sent::default()).await.unwrap();
    assert!(a.engine.take_save(&id, &SaveHave::default()).await.is_err());

    // What differs becomes a workspace of its own.
    let copy = a
        .engine
        .discard_copy(&id, 1, true, false)
        .await
        .unwrap()
        .unwrap();
    assert!(copy.id != id && copy.released.is_none() && copy.generation == 0);
    assert!(a.runs(&copy.id) && !a.runs(&id));
    assert!(Path::new(&copy.worktree_path).join("late").exists());
    assert!(a.store.workspace(&id).is_none());
    assert_eq!(a.store.owner(&id).unwrap().generation, 1);
    let sess = a.store.session_for_loop_agent(&copy.id, "PA").unwrap();
    let text = serde_json::to_string(&a.store.session_transcript(&sess.id).unwrap()).unwrap();
    assert!(text.contains("long work"));
    // And the workspace may still come back here, beside it.
    move_to(&b, &a, &id, &store, &Sent::default())
        .await
        .unwrap();
    assert!(a.runs(&id) && a.runs(&copy.id));
    assert_ne!(a.ws(&id).worktree_path, copy.worktree_path);
}

#[tokio::test]
async fn a_copy_that_changed_is_not_removed() {
    let (a, b) = two();
    let (_d, store) = manager().await;
    let ws = a.workspace("changed").await;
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
    std::fs::write(format!("{}/by-hand", ws.worktree_path), "x").unwrap();
    let e = a
        .engine
        .discard_copy(id, 1, false, false)
        .await
        .unwrap_err();
    assert!(e.0.contains("changed after"), "{e}");
    assert!(Path::new(&ws.worktree_path).join("by-hand").exists());
    let copy = a
        .engine
        .discard_copy(id, 1, true, false)
        .await
        .unwrap()
        .unwrap();
    assert!(copy.branch.ends_with("-copy"));
    assert!(Path::new(&copy.worktree_path).join("by-hand").exists());
}

#[tokio::test]
async fn an_old_id_becomes_permanent() {
    let a = Node::new("ma", "proj", None);
    let old = a.engine.create_workspace(&a.proj, "old", "").await.unwrap();
    let legacy = recur_domain::readable_workspace_id(&old.id).to_owned();
    let old = a
        .engine
        .rename_workspace_id(&old.id, &legacy)
        .await
        .unwrap();
    let child = a
        .engine
        .create_workspace(&a.proj, "child", "")
        .await
        .unwrap();
    a.store
        .update_workspace(&child.id, |w| w.parent_id = old.id.clone());
    furnish(&a, &old.id).await;
    a.store.update_workspace(&old.id, |w| w.schedule_id.clear());
    let mut before = picture(&a, &old.id);
    let ws = a.engine.make_workspace_permanent(&old.id).await.unwrap();
    assert!(recur_domain::is_permanent(&ws.id), "{}", ws.id);
    assert_eq!(recur_domain::readable_workspace_id(&ws.id), old.id);
    assert_eq!(
        a.engine.make_workspace_permanent(&ws.id).await.unwrap().id,
        ws.id
    );
    let text = before.to_string().replace(&old.id, &ws.id);
    before = serde_json::from_str(&text).unwrap();
    let mut after = picture(&a, &ws.id);
    for p in [&mut before, &mut after] {
        // Memory of the process, keyed by the old id.
        p["questions"] = Value::Null;
    }
    assert_same(&before, &after, "renamed");
    assert!(a.store.workspace(&old.id).is_none());
    assert!(a.store.agents(&old.id).is_empty());
    assert_eq!(a.ws(&child.id).parent_id, ws.id);
    let hoisted = a.events.all().into_iter().any(|e| {
        matches!(e, crate::bus::EngineEvent::WorkspaceHoisted(h)
            if h.from_workspace_id == old.id && h.workspace_id == ws.id)
    });
    assert!(hoisted);
    // A send that still names it follows.
    a.send(&old.id, "still here").await;
    let items = a.engine.workspace_chat_items(&ws.id, "PA").await;
    assert!(
        serde_json::to_string(&items)
            .unwrap()
            .contains("still here")
    );
}

#[tokio::test]
async fn the_store_keeps_the_newest_and_what_it_names() {
    let a = Node::new("ma", "proj", None);
    let (d, store) = manager().await;
    let ws = a.workspace("kept").await;
    let other = a.workspace("other").await;
    furnish(&a, &ws.id).await;
    for i in 0..9 {
        a.send(&ws.id, &format!("n{i}")).await;
        std::fs::write(format!("{}/n", ws.worktree_path), format!("{i}")).unwrap();
        pull(&a, &ws.id, &store, &Sent::default()).await.unwrap();
    }
    pull(&a, &other.id, &store, &Sent::default()).await.unwrap();
    // Everything no save names is old enough to go.
    for p in super::store::files_below(&d.path().join("saves/parts")) {
        let old = std::time::SystemTime::now() - Duration::from_secs(200_000);
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    let (full, _) = store.sizes().unwrap();
    store.prune(i64::MAX / 2).await.unwrap();
    let numbers: Vec<i64> = store
        .list(&ws.id)
        .unwrap()
        .iter()
        .map(|s| s.number)
        .collect();
    assert_eq!(numbers, [5, 6, 7, 8, 9]);
    let (less, each) = store.sizes().unwrap();
    assert!(less < full && each.contains_key(&ws.id));
    for id in [&ws.id, &other.id] {
        let b = Node::new("mb", "elsewhere", Some(&a.repo));
        push(&b, id, &store).await.unwrap();
    }
    store.delete(&ws.id).await.unwrap();
    assert!(store.newest(&ws.id).unwrap().is_none());
    let b = Node::new("mb", "elsewhere", Some(&a.repo));
    push(&b, &other.id, &store).await.unwrap();
}

#[test]
fn paths_are_taken_out_whole() {
    let t = Tokens::new(Path::new("/data"), "/w/app", "app.x", true);
    for (text, same) in [
        (r#""/w/app/src""#, false),
        (r#""/w/app""#, false),
        (r#""cd /w/app && ls""#, false),
        (r#""see /w/app.""#, false),
        (r#""/w/app-2/src""#, true),
        (r#""/w/app.old/src""#, true),
        (r#""/w/apple""#, true),
        (r#""/data/workspaces/app.x/artifacts/a""#, false),
        (r#""workspaces/app.x/attachments/a""#, false),
        (r#""chat:app.x:PA""#, false),
        (r#""app.x-2""#, true),
        (r#""my.app.x""#, true),
    ] {
        let out = t.out(text);
        assert_eq!(out == text, same, "{text} -> {out}");
        assert_eq!(t.back(&out), text);
    }
    let there = Tokens::new(Path::new("/else"), "/v/app", "app.x", true);
    assert_eq!(
        there.back(&t.out(r#""/w/app/a /data/workspaces/app.x/b""#)),
        r#""/v/app/a /else/workspaces/app.x/b""#
    );
}

#[tokio::test]
async fn marks_say_when_to_save() {
    let a = Node::new("ma", "proj", None);
    let ws = a.workspace("marks").await;
    let mark = |e: &Engine| e.list_save_marks()[0].mark.clone();
    let m0 = mark(&a.engine);
    a.send(&ws.id, "hello").await;
    assert!(a.events.has("save.due"));
    let m1 = mark(&a.engine);
    assert_ne!(m0, m1);
    let taken = a
        .engine
        .take_save(&ws.id, &SaveHave::default())
        .await
        .unwrap();
    assert_eq!(taken.mark, m1);
    drop(a.engine.change(&ws.id).unwrap());
    assert_ne!(mark(&a.engine), m1);
    let n = a.events.count("save.due");
    a.engine.ask_user_broker().park(
        UserQuestion {
            workspace_id: ws.id.clone(),
            agent_code: "PA".into(),
            ..UserQuestion::default()
        },
        None,
    );
    assert_eq!(a.events.count("save.due"), n + 1);
    let _ = UserQuestionAnswer::default();
}

/// Released to a machine that died before it was the owner's: the newest save goes on where it
/// was released.
#[tokio::test]
async fn recovered_where_it_was_released() {
    let (a, b) = two();
    let (_d, store) = manager().await;
    let ws = a.workspace("boomerang").await;
    let id = ws.id.as_str();
    furnish(&a, id).await;
    a.store.update_workspace(id, |w| w.schedule_id.clear());
    let before = picture(&a, id);
    let m = pull(&a, id, &store, &Sent::default()).await.unwrap();
    hold(&a, id).await.unwrap();
    a.engine
        .release_workspace(id, &b.place(), 1, &m.digest)
        .await
        .unwrap();
    drop(b);
    a.engine.discard_copy(id, 1, false, false).await.unwrap();
    push(&a, id, &store).await.unwrap();
    let mut r = WorkspaceRelease {
        workspace_id: id.into(),
        generation: 1,
        to: a.place(),
        digest: m.digest.clone(),
        recovered: true,
    };
    assert!(a.engine.activate_workspace(&r).await.is_err());
    r.generation = 2;
    a.engine.activate_workspace(&r).await.unwrap();
    assert_same(&before, &picture(&a, id), "recovered");
    assert!(a.runs(id));
}

/// A workflow pauses for the move and goes on by itself where it goes, or here when it is called
/// off.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workflow_moves_with_its_workspace() {
    let gate = tokio_util::sync::CancellationToken::new();
    let tmp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(tmp.path()).unwrap();
    let runner = crate::loops::test_support::blocking_runner(gate.clone(), &[("p.txt", "x\n")]);
    let a = Node::at("ma", "proj", None, dir, Some(runner.clone()));
    let tmp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(tmp.path()).unwrap();
    let b = Node::at("mb", "elsewhere", Some(&a.repo), dir, Some(runner));
    let (_d, store) = manager().await;
    let ws = a.workspace("flow").await;
    let id = ws.id.clone();
    a.engine
        .start_run_on_workspace(&id, "do the thing")
        .await
        .unwrap();
    let agents = |n: &Node| n.engine.governor().agents_running();
    assert!(eventually(Duration::from_secs(5), || agents(&a) == 1).await);
    let e = a
        .engine
        .quiesce_workspace(
            &id,
            false,
            Duration::from_millis(50),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert_eq!(e.0, recur_domain::HOLD_WAITS);
    a.engine.unquiesce_workspace(&id).await;
    pull(&a, &id, &store, &Sent::default()).await.unwrap();
    let (e2, id2) = (a.engine.clone(), id.clone());
    let held = tokio::spawn(async move {
        e2.quiesce_workspace(
            &id2,
            false,
            Duration::from_secs(20),
            Duration::from_secs(60),
        )
        .await
    });
    assert!(
        eventually(Duration::from_secs(5), || a
            .engine
            .check_owner(&id)
            .is_err())
        .await
    );
    gate.cancel();
    held.await.unwrap().unwrap();
    assert_eq!(a.ws(&id).state, WorkspaceState::Paused);
    // Called off: it goes on here.
    a.engine.unquiesce_workspace(&id).await;
    let moving_on = || a.ws(&id).state != WorkspaceState::Paused;
    assert!(eventually(Duration::from_secs(10), moving_on).await);
    let settled = |n: &Node| n.ws(&id).state == WorkspaceState::PrOpen;
    assert!(eventually(Duration::from_secs(20), || settled(&a)).await);

    // Again, and this time it moves.
    let ws = a.workspace("flow2").await;
    let id = ws.id.clone();
    let gate = tokio_util::sync::CancellationToken::new();
    let runner = crate::loops::test_support::blocking_runner(gate.clone(), &[("q.txt", "x\n")]);
    a.engine.providers().pin(Some(runner.clone()));
    b.engine.providers().pin(Some(runner));
    a.engine
        .start_run_on_workspace(&id, "do the other thing")
        .await
        .unwrap();
    assert!(eventually(Duration::from_secs(5), || agents(&a) == 1).await);
    let (e2, id2) = (a.engine.clone(), id.clone());
    let held = tokio::spawn(async move {
        e2.quiesce_workspace(
            &id2,
            false,
            Duration::from_secs(20),
            Duration::from_secs(60),
        )
        .await
    });
    assert!(
        eventually(Duration::from_secs(5), || a
            .engine
            .check_owner(&id)
            .is_err())
        .await
    );
    gate.cancel();
    held.await.unwrap().unwrap();
    let m = pull(&a, &id, &store, &Sent::default()).await.unwrap();
    push(&b, &id, &store).await.unwrap();
    let rel = a
        .engine
        .release_workspace(&id, &b.place(), 1, &m.digest)
        .await
        .unwrap();
    assert!(
        eventually(Duration::from_secs(5), || a
            .engine
            .running_loops_on(&id)
            .is_empty())
        .await
    );
    assert_eq!(a.ws(&id).state, WorkspaceState::Paused, "left as saved");
    b.engine.activate_workspace(&rel).await.unwrap();
    a.engine.discard_copy(&id, 1, false, false).await.unwrap();
    let settled = || b.ws(&id).state == WorkspaceState::PrOpen;
    assert!(
        eventually(Duration::from_secs(20), settled).await,
        "{:?}",
        b.ws(&id).state
    );
}

fn rss() -> u64 {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0)
        / 1024
}

/// `cargo nextest run --release -p recur-engine --run-ignored only --no-capture -E 'test(numbers)'`
#[tokio::test(flavor = "multi_thread")]
#[ignore = "prints numbers"]
async fn numbers() {
    let (a, b) = two();
    let (_d, store) = manager().await;
    let ws = a.workspace("long").await;
    let id = ws.id.as_str();
    a.send(id, "hello").await;
    let sess = a.store.session_for_loop_agent(id, "PA").unwrap();
    let mut rng: u64 = 7;
    let mut word = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        format!("{rng:x} ")
    };
    for i in 0..5000 {
        let text: String = (0..60).map(|_| word()).collect();
        let call = format!("call-{i}");
        let (role, blocks) = if i % 2 == 0 {
            (
                "assistant",
                vec![
                    ContentBlock::text(&text),
                    ContentBlock::tool_use(
                        &call,
                        &call,
                        "Read",
                        &json!({"file_path": format!("{}/src/{i}.rs", ws.worktree_path)})
                            .to_string(),
                    ),
                ],
            )
        } else {
            let call = format!("call-{}", i - 1);
            (
                "user",
                vec![ContentBlock::tool_result(&call, &text.repeat(3), false)],
            )
        };
        a.store
            .append_message(
                &sess.id,
                Message {
                    role: role.into(),
                    provider: "claude-code".into(),
                    stream_status: "complete".into(),
                    content: Some(blocks),
                    ..Message::default()
                },
            )
            .unwrap();
    }
    let db = std::fs::metadata(a.dir.join("recur.db")).unwrap().len() >> 20;
    println!("5,000 messages, recur.db {db} MB, rss {} MB", rss());
    for what in ["first", "nothing new", "one message", "one message"] {
        if what == "one message" {
            a.store
                .append_message(
                    &sess.id,
                    Message {
                        role: "user".into(),
                        content: Some(vec![ContentBlock::text("more")]),
                        ..Message::default()
                    },
                )
                .unwrap();
        }
        // The owner writes on while the save is taken.
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (s2, st) = (stop.clone(), a.store.clone());
        let other = a.store.workspaces()[0].id.clone();
        let writer = std::thread::spawn(move || {
            let mut worst = Duration::ZERO;
            while !s2.load(Ordering::Relaxed) {
                let t = std::time::Instant::now();
                st.update_workspace(&other, |w| w.last_viewed_at += 1);
                worst = worst.max(t.elapsed());
                std::thread::sleep(Duration::from_micros(200));
            }
            worst
        });
        let sent = Sent::default();
        let t = std::time::Instant::now();
        let m = pull(&a, id, &store, &sent).await.unwrap();
        let took = t.elapsed();
        stop.store(true, Ordering::Relaxed);
        let worst = writer.join().unwrap();
        let total: i64 = m.parts.iter().map(|p| p.size).sum();
        println!(
            "save, {what}: {took:?}, sent {} KB in {} parts of {} ({} KB); worst write beside it {worst:?}; rss {} MB",
            sent.bytes.load(Ordering::SeqCst) / 1024,
            sent.parts.load(Ordering::SeqCst),
            m.parts.len(),
            total / 1024,
            rss()
        );
    }
    let t = std::time::Instant::now();
    push(&b, id, &store).await.unwrap();
    println!("import and prepare: {:?}", t.elapsed());
    hold(&a, id).await.unwrap();
    let sent = Sent::default();
    let t = std::time::Instant::now();
    let m = pull(&a, id, &store, &sent).await.unwrap();
    push(&b, id, &store).await.unwrap();
    println!(
        "held: final save and import {:?}, sent {} KB",
        t.elapsed(),
        sent.bytes.load(Ordering::SeqCst) / 1024
    );
    let t = std::time::Instant::now();
    let r = a
        .engine
        .release_workspace(id, &b.place(), 1, &m.digest)
        .await
        .unwrap();
    println!("release {:?}", t.elapsed());
    let t = std::time::Instant::now();
    b.engine.activate_workspace(&r).await.unwrap();
    println!("activate {:?}, rss {} MB", t.elapsed(), rss());
    move_to(&b, &a, id, &store, &sent).await.unwrap_err();
    a.engine.discard_copy(id, 1, false, false).await.unwrap();
    let sent = Sent::default();
    let t = std::time::Instant::now();
    move_to(&b, &a, id, &store, &sent).await.unwrap();
    println!(
        "back again, all of it {:?}, sent {} KB",
        t.elapsed(),
        sent.bytes.load(Ordering::SeqCst) / 1024
    );

    // A repository of 200 MB that does not compress.
    let a = Node::new("ma", "proj", None);
    let mut data = vec![0u8; 1 << 20];
    for i in 0..200 {
        for c in data.chunks_mut(16) {
            let w = word();
            for (d, s) in c.iter_mut().zip(w.bytes().cycle()) {
                *d = s.wrapping_mul(31) ^ (i as u8);
            }
        }
        getrandom::fill(&mut data).unwrap();
        std::fs::write(Path::new(&a.repo).join(format!("blob{i}")), &data).unwrap();
    }
    git(&a.repo, &["add", "-A"]);
    git(&a.repo, &["commit", "-qm", "big"]);
    let ws = a.workspace("big").await;
    let id = ws.id.as_str();
    let before = rss();
    for what in ["first", "nothing new", "one line"] {
        if what == "one line" {
            std::fs::write(format!("{}/line", ws.worktree_path), "x\n").unwrap();
        }
        let sent = Sent::default();
        let t = std::time::Instant::now();
        pull(&a, id, &store, &sent).await.unwrap();
        println!(
            "200 MB repository, save, {what}: {:?}, sent {} KB; rss {before} -> {} MB",
            t.elapsed(),
            sent.bytes.load(Ordering::SeqCst) / 1024,
            rss()
        );
    }
    let b = Node::new("mb", "elsewhere", Some(&a.repo));
    let t = std::time::Instant::now();
    push(&b, id, &store).await.unwrap();
    println!("import where the base is: {:?}", t.elapsed());
    let c = Node::new("mc", "elsewhere", None);
    let t = std::time::Instant::now();
    push(&c, id, &store).await.unwrap();
    println!(
        "import where nothing is: {:?}, rss {} MB",
        t.elapsed(),
        rss()
    );
}

/// A volume of its own that fills up: what fails says so, nothing is half there, and with room
/// again the same calls work.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "attaches a disk image"]
async fn disk_full() {
    let tmp = tempfile::tempdir().unwrap();
    let (img, mnt) = (tmp.path().join("d.dmg"), tmp.path().join("mnt"));
    std::fs::create_dir(&mnt).unwrap();
    let run = |cmd: &str, args: &[&str]| {
        let out = std::process::Command::new(cmd).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{cmd}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(
        "hdiutil",
        &[
            "create",
            "-size",
            "40m",
            "-fs",
            "HFS+",
            "-volname",
            "d",
            img.to_str().unwrap(),
        ],
    );
    run(
        "hdiutil",
        &[
            "attach",
            "-nobrowse",
            "-mountpoint",
            mnt.to_str().unwrap(),
            img.to_str().unwrap(),
        ],
    );
    struct Detach(PathBuf);
    impl Drop for Detach {
        fn drop(&mut self) {
            let _ = std::process::Command::new("hdiutil")
                .args(["detach", "-force", self.0.to_str().unwrap()])
                .output();
        }
    }
    let _detach = Detach(mnt.clone());
    let a = Node::new("ma", "proj", None);
    let dir = std::fs::canonicalize(&mnt).unwrap();
    let b = Node::at("mb", "elsewhere", Some(&a.repo), dir.clone(), None);
    let (_d, store) = manager().await;
    let ws = a.workspace("full").await;
    let id = ws.id.as_str();
    furnish(&a, id).await;
    a.store.update_workspace(id, |w| w.schedule_id.clear());
    let mut noise = vec![0u8; 6 << 20];
    getrandom::fill(&mut noise).unwrap();
    std::fs::write(
        a.dir.join("workspaces").join(id).join("artifacts/big.bin"),
        &noise,
    )
    .unwrap();
    getrandom::fill(&mut noise).unwrap();
    std::fs::write(format!("{}/big", ws.worktree_path), &noise).unwrap();
    let before = picture(&a, id);
    pull(&a, id, &store, &Sent::default()).await.unwrap();
    let filler = dir.join("filler");
    let mut failed = 0;
    let mut room = 1u64 << 20;
    // A little more room each time, until it all fits.
    loop {
        let _ = std::fs::remove_file(&filler);
        let free = free_bytes(&dir);
        if free > room {
            let f = std::fs::File::create(&filler).unwrap();
            let mut left = free - room;
            let block = vec![1u8; 1 << 20];
            while left > 0 {
                let n = left.min(1 << 20) as usize;
                if std::io::Write::write_all(&mut &f, &block[..n]).is_err() {
                    break;
                }
                left -= n as u64;
            }
        }
        match push(&b, id, &store).await {
            Ok(()) => break,
            Err(e) => {
                failed += 1;
                println!("{} KB free: {e}", room >> 10);
                assert!(b.store.workspace(id).is_none());
                assert!(b.engine.list_imports().await.is_ok());
            }
        }
        room += 1500 << 10;
        assert!(room < 60 << 20, "never fits");
    }
    assert!(failed > 2, "{failed}");
    // Full again for the last step.
    hold(&a, id).await.unwrap();
    let m = store.newest(id).unwrap().unwrap().manifest;
    let rel = a
        .engine
        .release_workspace(id, &b.place(), 1, &m.digest)
        .await
        .unwrap();
    let block = vec![2u8; 4096];
    {
        let f = std::fs::File::create(dir.join("filler2")).unwrap();
        while std::io::Write::write_all(&mut &f, &block).is_ok() {}
    }
    let e = b.engine.activate_workspace(&rel).await;
    println!("activate on a full disk: {:?}", e.as_ref().map(|w| &w.id));
    if e.is_err() {
        assert!(!b.runs(id) && !a.runs(id));
        assert!(b.store.workspace(id).is_none());
    }
    std::fs::remove_file(dir.join("filler2")).unwrap();
    let _ = std::fs::remove_file(&filler);
    b.engine.activate_workspace(&rel).await.unwrap();
    assert_same(&before, &picture(&b, id), "after a full disk");
    assert!(b.runs(id) && !a.runs(id));
}

#[cfg(target_os = "macos")]
fn free_bytes(dir: &Path) -> u64 {
    let out = std::process::Command::new("df")
        .arg("-k")
        .arg(dir)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let line = text.lines().last().unwrap();
    line.split_whitespace()
        .nth(3)
        .unwrap()
        .parse::<u64>()
        .unwrap()
        * 1024
}
