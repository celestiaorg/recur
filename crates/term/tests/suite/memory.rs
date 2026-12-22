//! The memory cap per terminal: its values, and terminals start without it where systemd is not.

use std::path::PathBuf;

use recur_term::memory::{Limits, wrap};

#[test]
fn sizes_parse_like_systemd_and_have_a_floor() {
    let p = |max: &str, swap: &str| Limits::parse(Some(max), Some(swap));
    assert_eq!(
        p("16G", "512m"),
        Ok(Limits {
            memory_max: Some(16 << 30),
            swap_max: Some(512 << 20),
        })
    );
    assert_eq!(p("256M", "0").unwrap().swap_max, Some(0), "no swap");
    assert_eq!(p("1t", "").unwrap().memory_max, Some(1 << 40));
    assert_eq!(p("268435456", "").unwrap().memory_max, Some(256 << 20));
    assert_eq!(Limits::parse(None, None), Ok(Limits::default()));
    assert_eq!(p(" ", ""), Ok(Limits::default()));
    for bad in [
        "255M",
        "0",
        "16X",
        "G",
        "-1G",
        "1.5G",
        "16 G",
        "99999999999T",
    ] {
        let e = p(bad, "").expect_err(bad);
        assert!(e.contains("RECUR_TERMINAL_MEMORY_MAX"), "{e}");
    }
    assert!(p("1G", "100M").unwrap_err().contains("minimum"));
}

#[test]
fn a_cap_wraps_the_command_in_a_scope() {
    let argv = vec!["/bin/zsh".to_string(), "-l".to_string()];
    let limits = Limits::parse(Some("16G"), Some("0")).unwrap();
    let (out, note) = wrap(argv.clone(), &limits, || {
        Ok(PathBuf::from("/usr/bin/systemd-run"))
    });
    assert_eq!(note, None);
    assert_eq!(
        out,
        [
            "/usr/bin/systemd-run",
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "-p",
            "MemoryMax=17179869184",
            "-p",
            "MemorySwapMax=0",
            "--",
            "/bin/zsh",
            "-l",
        ]
    );

    let (out, note) = wrap(argv.clone(), &limits, || Err("no user manager".into()));
    assert_eq!(out, argv, "starts without the cap");
    assert_eq!(note.as_deref(), Some("no user manager"));

    let (out, note) = wrap(argv.clone(), &Limits::default(), || {
        panic!("systemd is not looked for without a cap")
    });
    assert_eq!((out, note), (argv, None));
}

#[test]
fn a_terminal_with_a_cap_starts_with_or_without_systemd() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    crate::owner::start_owner(dir.path());
    let m = recur_term::Manager::new(|_| {});
    let limits = Limits::parse(Some("1G"), None).unwrap();
    m.use_owner(dir.path(), None, limits);
    let info = m
        .open("ws", &cwd.path().to_string_lossy(), 80, 24, &[])
        .unwrap();
    m.write(&info.id, "echo capped-$((6*7))\n").unwrap();
    crate::owner::wait_for(&m, &info.id, &regex::Regex::new(r"capped-(42)").unwrap());
    m.close(&info.id).unwrap();
}
