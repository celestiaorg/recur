//! The coding tools, plus Bash cancellation and WaitDelay.

use std::sync::Arc;
use std::time::{Duration, Instant};

use recur_agent_tools::coding::bash::BashTool;
use recur_agent_tools::{
    Block, Call, HostError, PermissionVerdict, Permitter, Registry, Tool, advertised_name,
};
use tokio_util::sync::CancellationToken;

fn registry() -> Registry {
    Registry::new(recur_agent_tools::coding_tools())
}

fn call(wt: &str, args: &str) -> Call {
    Call {
        worktree: wt.into(),
        args: args.into(),
        ..Default::default()
    }
}

/// As Claude's own: an existing file changes only after this session read it,
/// and only as it read it.
#[tokio::test]
async fn edit_and_write_need_a_fresh_read() {
    let wt = tempfile::tempdir().unwrap();
    let w = wt.path().to_str().unwrap();
    std::fs::write(wt.path().join("a.txt"), "one\n").unwrap();
    let reg = registry();
    let (read, edit, write) = (
        reg.get("Read").unwrap(),
        reg.get("Edit").unwrap(),
        reg.get("Write").unwrap(),
    );
    let at = |args: &str| Call {
        session_id: "s-fresh".into(),
        ..call(w, args)
    };
    let change = r#"{"file_path":"a.txt","old_string":"one","new_string":"two"}"#;
    let err = edit.execute(at(change)).await.unwrap_err();
    assert!(err.0.contains("has not been read"), "{err}");
    let put = r#"{"file_path":"a.txt","content":"x\n"}"#;
    assert!(write.execute(at(put)).await.is_err());
    read.execute(at(r#"{"file_path":"a.txt"}"#)).await.unwrap();
    edit.execute(at(change)).await.unwrap();
    let again = r#"{"file_path":"a.txt","old_string":"two","new_string":"three"}"#;
    edit.execute(at(again)).await.unwrap();
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(wt.path().join("a.txt"), "theirs\n").unwrap();
    let err = write.execute(at(put)).await.unwrap_err();
    assert!(err.0.contains("modified since read"), "{err}");
    let new = r#"{"file_path":"new.txt","content":"n\n"}"#;
    write.execute(at(new)).await.unwrap();
    assert!(
        edit.execute(call(w, change)).await.is_err(),
        "no session: no guard, the old text is gone"
    );
}

#[tokio::test]
async fn read_shows_an_image() {
    let wt = tempfile::tempdir().unwrap();
    let w = wt.path().to_str().unwrap();
    std::fs::write(wt.path().join("dot.png"), b"\x89PNG\r\n\x1a\n\0").unwrap();
    let read = registry().get("Read").unwrap();
    let got = read
        .execute_blocks(call(w, r#"{"file_path":"dot.png"}"#))
        .await
        .unwrap();
    assert_eq!(
        got,
        [Block::Image {
            mime: "image/png".into(),
            base64: "iVBORw0KGgoA".into()
        }]
    );
    std::fs::write(wt.path().join("t.txt"), "hi\n").unwrap();
    let text = read
        .execute_blocks(call(w, r#"{"file_path":"t.txt"}"#))
        .await
        .unwrap();
    assert_eq!(text, [Block::Text("1\thi\n".into())]);
}

/// A PDF of `pages` letter pages, each drawing `content`.
fn pdf(pages: usize, content: &str) -> Vec<u8> {
    let kids: Vec<String> = (0..pages).map(|i| format!("{} 0 R", 4 + i)).collect();
    let mut objs = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        format!(
            "<< /Type /Pages /Kids [{}] /Count {pages} >>",
            kids.join(" ")
        ),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
    ];
    objs.extend((0..pages).map(|_| {
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 3 0 R \
         /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >> >>"
            .to_string()
    }));
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, o) in objs.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n{o}\nendobj\n", i + 1).bytes());
    }
    let xref = out.len();
    let size = objs.len() + 1;
    out.extend(format!("xref\n0 {size}\n0000000000 65535 f \n").bytes());
    for off in offsets {
        out.extend(format!("{off:010} 00000 n \n").bytes());
    }
    out.extend(
        format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").bytes(),
    );
    out
}

#[tokio::test]
async fn read_shows_pdf_pages() {
    use base64::Engine as _;
    let wt = tempfile::tempdir().unwrap();
    let w = wt.path().to_str().unwrap();
    let hello = "BT /F1 24 Tf 72 720 Td (Hello world) Tj 0 -30 Td (Line two) Tj ET";
    std::fs::write(wt.path().join("one.bin"), pdf(1, hello)).unwrap();
    std::fs::write(wt.path().join("scan.pdf"), pdf(1, "")).unwrap();
    std::fs::write(wt.path().join("long.pdf"), pdf(12, hello)).unwrap();
    std::fs::write(wt.path().join("bad.pdf"), b"%PDF-1.4\nnot a pdf").unwrap();
    let read = registry().get("Read").unwrap();
    let run = |args: &'static str| read.execute_blocks(call(w, args));

    let got = run(r#"{"file_path":"one.bin"}"#).await.unwrap();
    assert_eq!(got[0], Block::Text("Page 1 of 1.".into()));
    assert_eq!(got[1], Block::Text("Page 1:\nHello world\nLine two".into()));
    let [_, _, Block::Image { mime, base64 }] = &got[..] else {
        panic!("{got:?}")
    };
    assert_eq!(mime, "image/png");
    let png = base64::engine::general_purpose::STANDARD
        .decode(base64)
        .unwrap();
    let dim = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
    let (pw, ph) = (dim(16), dim(20));
    assert!(ph <= 1568 && pw * ph <= 1_200_000 && pw > 600, "{pw}x{ph}");

    let got = run(r#"{"file_path":"scan.pdf"}"#).await.unwrap();
    assert!(
        matches!(&got[..], [Block::Text(_), Block::Image { .. }]),
        "{got:?}"
    );

    let err = run(r#"{"file_path":"long.pdf"}"#).await.unwrap_err();
    assert!(
        err.0.contains("12 pages") && err.0.contains("pages"),
        "{err}"
    );
    let got = run(r#"{"file_path":"long.pdf","pages":"11-14"}"#)
        .await
        .unwrap();
    assert_eq!(got.len(), 5);
    assert_eq!(got[0], Block::Text("Pages 11-12 of 12.".into()));
    assert!(matches!(&got[3], Block::Text(t) if t.starts_with("Page 12:\n")));
    let got = run(r#"{"file_path":"long.pdf","pages":"3"}"#)
        .await
        .unwrap();
    assert_eq!(got[0], Block::Text("Page 3 of 12.".into()));
    let err = run(r#"{"file_path":"long.pdf","pages":"1-21"}"#)
        .await
        .unwrap_err();
    assert!(err.0.contains("at most 20"), "{err}");
    let err = run(r#"{"file_path":"long.pdf","pages":"13"}"#)
        .await
        .unwrap_err();
    assert!(err.0.contains("past the end"), "{err}");
    assert!(
        run(r#"{"file_path":"long.pdf","pages":"2-1"}"#)
            .await
            .is_err()
    );
    assert!(run(r#"{"file_path":"bad.pdf"}"#).await.is_err());
}

#[tokio::test]
async fn read_edit_write_sandbox() {
    let wt = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let w = wt.path().to_str().unwrap();
    std::fs::write(wt.path().join("a.go"), "hello world\n").unwrap();
    let reg = registry();

    let read = reg.get("Read").unwrap();
    let got = read
        .execute(call(w, r#"{"file_path":"a.go"}"#))
        .await
        .unwrap();
    assert!(got.contains("hello world"), "{got}");
    let escape = format!(r#"{{"file_path":"{}/x"}}"#, outside.path().display());
    assert!(read.execute(call(w, &escape)).await.is_err());

    let edit = reg.get("Edit").unwrap();
    edit.execute(call(
        w,
        r#"{"file_path":"a.go","old_string":"hello","new_string":"hi"}"#,
    ))
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(wt.path().join("a.go")).unwrap(),
        "hi world\n"
    );
    std::fs::write(wt.path().join("dup.txt"), "aaa\n").unwrap();
    assert!(
        edit.execute(call(
            w,
            r#"{"file_path":"dup.txt","old_string":"a","new_string":"A"}"#
        ))
        .await
        .is_err()
    );

    let write = reg.get("Write").unwrap();
    write
        .execute(call(w, r#"{"file_path":"b.txt","content":"new"}"#))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(wt.path().join("b.txt")).unwrap(),
        "new"
    );
    assert!(
        write
            .execute(call(w, r#"{"file_path":"../nope.txt","content":"x"}"#))
            .await
            .is_err()
    );
    assert!(
        write
            .execute(call(w, r#"{"file_path":"wipe.go","contents":"x"}"#))
            .await
            .is_err(),
        "typo'd contents must not wipe the file"
    );
    write
        .execute(call(w, r#"{"file_path":"empty.txt","content":""}"#))
        .await
        .unwrap();
}

#[tokio::test]
async fn grep_and_glob() {
    let wt = tempfile::tempdir().unwrap();
    let w = wt.path().to_str().unwrap();
    std::fs::write(wt.path().join("a.go"), "func Alpha()\n").unwrap();
    std::fs::create_dir_all(wt.path().join("sub")).unwrap();
    std::fs::write(wt.path().join("sub/b.txt"), "func Alpha()\n").unwrap();
    let reg = registry();
    let got = reg
        .get("Grep")
        .unwrap()
        .execute(call(w, r#"{"pattern":"Alpha","glob":"*.go"}"#))
        .await
        .unwrap();
    assert!(got.contains("a.go:1:func Alpha()"), "{got}");
    let got = reg
        .get("Glob")
        .unwrap()
        .execute(call(w, r#"{"pattern":"*.go"}"#))
        .await
        .unwrap();
    assert!(got.contains("a.go"), "{got}");
}

#[tokio::test]
async fn grep_and_glob_ripgrep() {
    let Ok(_) = recur_code::rg::locate(&recur_store::paths::data_dir().unwrap_or_default()) else {
        eprintln!("rg not found");
        return;
    };
    let wt = tempfile::tempdir().unwrap();
    let w = wt.path().to_str().unwrap();
    let st = std::process::Command::new("git")
        .args(["init", "-q", w])
        .status()
        .unwrap();
    assert!(st.success());
    for (name, body) in [
        (".gitignore", "ignored.go\n"),
        ("ignored.go", "func Alpha()\n"),
        (".github/ci.yml", "Alpha: true\n"),
        ("sub/deep/b.go", "one\nfunc Alpha()\nthree\n"),
        ("sub/deep/notes.txt", "Alpha\n"),
        ("sub/deep/regexp.txt", "a(\n"),
    ] {
        let p = wt.path().join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
    let reg = registry();
    let grep = reg.get("Grep").unwrap();
    let run = |args: &'static str| {
        let grep = grep.clone();
        let w = w.to_string();
        async move { grep.execute(call(&w, args)).await.unwrap() }
    };
    let got = run(r#"{"pattern":"Alpha"}"#).await;
    assert!(
        got.contains(".github/ci.yml:1:Alpha: true") && !got.contains("ignored.go"),
        "{got}"
    );
    let got = run(r#"{"pattern":"Alpha","glob":"*.go"}"#).await;
    assert!(
        got.contains("sub/deep/b.go") && !got.contains("ignored.go"),
        "{got}"
    );
    assert_eq!(run(r#"{"pattern":"alpha"}"#).await, "No matches.");
    let got = run(r#"{"pattern":"alpha","-i":true,"path":"sub","glob":"deep/*.go"}"#).await;
    assert_eq!(got.trim(), "sub/deep/b.go:2:func Alpha()");
    let got = run(r#"{"pattern":"Alpha","path":"sub/deep/b.go","-C":1}"#).await;
    assert!(
        got.contains("sub/deep/b.go-1-one") && got.contains("sub/deep/b.go-3-three"),
        "{got}"
    );
    let got = run(r#"{"pattern":"Alpha","path":"sub","output_mode":"files_with_matches"}"#).await;
    assert!(
        got.contains("sub/deep/notes.txt") && !got.contains(':'),
        "{got}"
    );
    let err = grep
        .execute(call(w, r#"{"pattern":"a("}"#))
        .await
        .unwrap_err();
    assert!(err.0.contains("regex parse error"), "{err}");

    let glob = reg.get("Glob").unwrap();
    let got = glob
        .execute(call(w, r#"{"pattern":"*.go"}"#))
        .await
        .unwrap();
    assert!(
        got.contains("sub/deep/b.go") && !got.contains("ignored.go"),
        "{got}"
    );
    let got = glob
        .execute(call(w, r#"{"pattern":"deep/*.txt","path":"sub"}"#))
        .await
        .unwrap();
    assert!(got.contains("sub/deep/notes.txt"), "{got}");
}

struct DenyPermits;

#[async_trait::async_trait]
impl Permitter for DenyPermits {
    async fn request_permission(
        &self,
        _cancel: &CancellationToken,
        _ws: &str,
        _agent: &str,
        _tool: &str,
        _input: &str,
    ) -> Result<PermissionVerdict, HostError> {
        Ok(PermissionVerdict {
            allow: false,
            reason: "no".into(),
        })
    }
}

#[tokio::test]
async fn bash_and_todo() {
    let wt = tempfile::tempdir().unwrap();
    let w = wt.path().to_str().unwrap();
    let reg = registry();
    let bash = reg.get("Bash").unwrap();
    let got = bash
        .execute(Call {
            bypass_perms: true,
            ..call(w, r#"{"command":"echo hi"}"#)
        })
        .await
        .unwrap();
    assert!(got.contains("hi"), "{got}");
    assert!(
        bash.execute(Call {
            permitter: Some(Arc::new(DenyPermits)),
            ..call(w, r#"{"command":"echo x"}"#)
        })
        .await
        .is_err()
    );
}

#[tokio::test]
async fn bash_cancel_kills_the_process_group() {
    let wt = tempfile::tempdir().unwrap();
    let marker = wt.path().join("survived");
    let cancel = CancellationToken::new();
    let cmd = format!(
        r#"{{"command":"(sleep 2; touch {}) & sleep 30"}}"#,
        marker.display()
    );
    let c = Call {
        bypass_perms: true,
        cancel: cancel.clone(),
        ..call(wt.path().to_str().unwrap(), &cmd)
    };
    let started = Instant::now();
    let task = tokio::spawn(async move { BashTool.execute(c).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    cancel.cancel();
    let err = task.await.unwrap().unwrap_err();
    assert_eq!(err.0, "context canceled");
    assert!(started.elapsed() < Duration::from_secs(5));
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(!marker.exists(), "background child outlived the group kill");
}

#[tokio::test]
async fn bash_wait_delay_closes_pipes_held_by_a_detached_child() {
    let wt = tempfile::tempdir().unwrap();
    // A child in its own session keeps stdout open after bash exits.
    let c = Call {
        bypass_perms: true,
        ..call(
            wt.path().to_str().unwrap(),
            r#"{"command":"echo start; perl -e 'use POSIX; setsid(); sleep 5' &"}"#,
        )
    };
    let started = Instant::now();
    let got = BashTool.execute(c).await.unwrap();
    // Login profiles may add stderr between the two.
    assert!(got.starts_with("start\n"), "{got}");
    assert!(
        got.ends_with("\nexit: exec: WaitDelay expired before I/O complete"),
        "{got}"
    );
    let took = started.elapsed();
    assert!(
        took >= Duration::from_secs(2) && took < Duration::from_secs(4),
        "{took:?}"
    );
}

#[test]
fn registry_allowlist() {
    let reg = registry();
    let got = reg.list(Some(&[
        "Read".to_string(),
        "mcp__recur__ask_user".to_string(),
    ]));
    assert_eq!(got.iter().map(|t| t.name()).collect::<Vec<_>>(), ["Read"]);
    assert_eq!(
        advertised_name(got[0].as_ref(), &["Read".to_string()]),
        "Read"
    );
}

#[test]
fn registry_resolves_prefixed_names_and_advertises_them() {
    let reg = Registry::new(recur_agent_tools::host_tools());
    assert_eq!(reg.get("mcp__recur__ask_user").unwrap().name(), "ask_user");
    let allowed = ["mcp__recur__ask_user".to_string()];
    let listed = reg.list(Some(&allowed));
    assert_eq!(
        listed.iter().map(|t| t.name()).collect::<Vec<_>>(),
        ["ask_user"]
    );
    assert_eq!(
        advertised_name(listed[0].as_ref(), &allowed),
        "mcp__recur__ask_user"
    );
    assert_eq!(reg.list(None).len(), 54);
    assert!(recur_agent_tools::halt_after("mcp__recur__ask_user", ""));
    assert!(recur_agent_tools::halt_after(
        "switch_mode",
        "Switched; remounting"
    ));
    assert!(!recur_agent_tools::halt_after("switch_mode", "Refused"));
    assert!(!recur_agent_tools::halt_after("done", "remounting"));
}
