//! `ssh://` through a stand-in `ssh` that checks its arguments. Its own binary: it changes PATH.

use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;

use recur_remote::{
    ConnState, DeviceKind, Devices, Limits, Options, PairRequest, PassThrough, RemoteClient,
    Server, Target, pair,
};
use recur_services::fake::{Fake, Overrides};

const SSH: &str = r#"#!/bin/bash
case "$*" in *"-o BatchMode=yes"*"-- "*) ;; *) echo "bad arguments: $*" >&2; exit 2 ;; esac
host="${!#}"
[ "$host" = denied ] && { echo "denied: Permission denied (publickey)." >&2; exit 255; }
while [ "$1" != -W ]; do shift; done
exec 3<>"/dev/tcp/${2/://}"
cat <&3 &
cat >&3
kill $!
"#;

#[test]
#[allow(unsafe_code)]
fn a_host_is_reached_through_the_system_ssh() {
    let bin = tempfile::tempdir().unwrap();
    let ssh = bin.path().join("ssh");
    recur_exec::write_executable(&ssh, SSH.as_bytes(), 0o755).unwrap();
    assert_eq!(
        std::fs::metadata(&ssh).unwrap().permissions().mode() & 0o111,
        0o111
    );
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap()
    );
    // SAFETY: the only test of this binary, before any thread of its own.
    unsafe { std::env::set_var("PATH", path) };

    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let services = Fake::fresh(Overrides::default()).services();
        let devices = Arc::new(Devices::open(dir.path()).unwrap());
        let server = Server::start(
            services.clone(),
            Arc::clone(&devices),
            Arc::new(PassThrough(services)),
            Options {
                listen: Some("127.0.0.1:0".parse().unwrap()),
                router: None,
                agents: None,
                relay: None,
                allow_unencrypted: false,
                name: "host".into(),
                app: "1.2.3".into(),
                data_dir: dir.path().to_owned(),
                limits: Limits::default(),
            },
        )
        .await
        .unwrap();
        let target = |host: &str| {
            Target::parse(&format!("ssh://me@{host}?port={}", server.addr().port())).unwrap()
        };
        let req = PairRequest {
            code: devices.new_code(DeviceKind::Desktop).unwrap(),
            name: "Laptop".into(),
            kind: "desktop".into(),
        };
        let paired = pair(&target("mini"), &req).await.unwrap();
        let handle = tokio::runtime::Handle::current();
        let client = RemoteClient::connect(&handle, target("mini"), paired.token.clone());
        client.connected().await.unwrap();
        assert!(
            !client
                .services()
                .projects
                .list_projects()
                .await
                .unwrap()
                .is_empty()
        );

        let e = pair(&target("denied"), &req).await.unwrap_err();
        assert_eq!(e.message, "denied: Permission denied (publickey).");
        let client = RemoteClient::connect(&handle, target("denied"), paired.token);
        let mut status = client.status();
        let s = status
            .wait_for(|s| matches!(s.state, ConnState::Offline(_)))
            .await
            .unwrap();
        assert_eq!(
            s.state,
            ConnState::Offline("denied: Permission denied (publickey).".into())
        );
    });
}
