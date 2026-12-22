//! The persisted on/off setting and what `recur host` asks.

use std::sync::Arc;

use recur_platform::openipc::HostRequest;
use recur_remote::{PassThrough, RemoteHost};
use recur_services::AppEvent;
use recur_services::fake::{Fake, Overrides};

use crate::router::until_async;

#[tokio::test(flavor = "multi_thread")]
async fn the_listener_follows_the_setting() {
    let set = Arc::new(parking_lot::Mutex::new(recur_domain::Settings {
        remote_listen: "127.0.0.1:0".into(),
        remote_relay: "off".into(),
        ..Default::default()
    }));
    let read = Arc::clone(&set);
    let overrides = Overrides::default().get_settings(move |_, ()| Ok(read.lock().clone()));
    let services = Fake::fresh(overrides).services();
    let dir = tempfile::tempdir().unwrap();
    let host = RemoteHost::open(
        services.clone(),
        Arc::new(PassThrough(services.clone())),
        dir.path(),
    )
    .unwrap();
    let pair = || {
        host.request(HostRequest::Pair {
            kind: "phone".into(),
        })
    };
    let e = pair().await.unwrap_err();
    assert!(e.contains("remoteControl"), "off by default: {e}");
    tokio::spawn(Arc::clone(&host).follow_settings());

    let turn = |on: bool| {
        set.lock().remote_control = on;
        services.emit(AppEvent::SettingsUpdated);
    };
    for on in [true, false, true] {
        let mut on_now = !on;
        while on_now != on {
            turn(on);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let status = host.request(HostRequest::Status).await.unwrap();
            on_now = status["listen"].is_string();
        }
    }
    let paired = pair().await.unwrap();
    assert_eq!(paired["code"].as_str().unwrap().len(), 9);
    set.lock().remote_listen = "0.0.0.0:0".into();
    turn(true);
    until_async("an address that is not private is not served", || async {
        let status = host.request(HostRequest::Status).await.unwrap();
        status["listen"].is_null()
    })
    .await;
}
