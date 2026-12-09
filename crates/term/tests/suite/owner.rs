//! Terminals held by the PTY owner outlive the controller that started them.

use std::path::Path;
use std::time::{Duration, Instant};

use recur_term::{Manager, owner};

pub fn start_owner(dir: &Path) {
    let d = dir.to_path_buf();
    std::thread::spawn(move || owner::serve(&d));
    let sock = dir.join(format!("pty-v{}.sock", owner::PROTOCOL));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !sock.exists() {
        assert!(Instant::now() < deadline, "owner did not listen");
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn wait_for(m: &Manager, id: &str, pat: &regex::Regex) -> String {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let out = m.read_plain(id, 200).unwrap_or_default();
        if let Some(c) = pat.captures(&out) {
            return c[1].to_string();
        }
        assert!(Instant::now() < deadline, "no {pat} in {out:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_terminal_survives_its_controller_and_is_taken_over() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    start_owner(dir.path());

    let first = Manager::new(|_| {});
    assert_eq!(first.use_owner(dir.path(), None, Default::default()), 0);
    let info = first
        .open("ws", &cwd.path().to_string_lossy(), 80, 24, &[])
        .unwrap();
    first.write(&info.id, "echo before-$$\n").unwrap();
    let pid = wait_for(
        &first,
        &info.id,
        &regex::Regex::new(r"before-(\d+)").unwrap(),
    );
    first.close_all();
    drop(first);

    let second = Manager::new(|_| {});
    assert_eq!(second.use_owner(dir.path(), None, Default::default()), 1);
    let listed = second.list("ws");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, info.id);
    assert!(!listed[0].exited);
    // The earlier output is there before anything new is written.
    let again = format!("before-{pid}");
    assert!(second.read_plain(&info.id, 200).unwrap().contains(&again));
    second.write(&info.id, "echo after-$$\n").unwrap();
    let after = wait_for(
        &second,
        &info.id,
        &regex::Regex::new(r"after-(\d+)").unwrap(),
    );
    assert_eq!(after, pid, "the same shell answers");

    second.close(&info.id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let third = Manager::new(|_| {});
    while third.use_owner(dir.path(), None, Default::default()) > 0 {
        third.close_all();
        assert!(
            Instant::now() < deadline,
            "the owner kept a closed terminal"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_terminal_that_ends_while_nobody_controls_it_reports_its_exit() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    start_owner(dir.path());

    let first = Manager::new(|_| {});
    first.use_owner(dir.path(), None, Default::default());
    let info = first
        .open_with(
            "ws",
            &cwd.path().to_string_lossy(),
            80,
            24,
            &[],
            recur_term::OpenOptions {
                command: "sleep 0.5; echo done; exit 7".into(),
                ..Default::default()
            },
        )
        .unwrap();
    first.close_all();
    drop(first);
    std::thread::sleep(Duration::from_millis(1500));

    let second = Manager::new(|_| {});
    assert_eq!(second.use_owner(dir.path(), None, Default::default()), 1);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let l = second.list("ws");
        if l[0].exited {
            assert_eq!(l[0].exit_code, Some(7));
            break;
        }
        assert!(Instant::now() < deadline, "no exit reported");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(second.read_plain(&info.id, 20).unwrap().contains("done"));
}
