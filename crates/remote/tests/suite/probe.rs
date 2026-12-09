//! Every method of every service, called through the client with filled-in arguments over a real
//! socket: the host must receive exactly those arguments and the client exactly the host's
//! result.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures::future::BoxFuture;
use parking_lot::Mutex;
use recur_remote::{Args, CallError, DeviceKind, METHODS, REDACTED, Scope};
use recur_services::{EventHub, Services};
use serde::Serialize;
use serde_json::Value;

use crate::sample::{sample, sample_arg, sample_named, sample_return};
use crate::support::Host;

pub struct Driven {
    pub method: &'static str,
    pub want: Value,
    pub run: BoxFuture<'static, Result<(Args, Value), CallError>>,
}

pub fn json<T: Serialize>(v: &T) -> Value {
    serde_json::to_value(v).expect("serializes")
}

#[derive(Default)]
pub struct Probe {
    pub got: Mutex<BTreeMap<String, Args>>,
    /// Answer with samples that name their fields: `named`, or `named+` with permanent ids.
    pub named: &'static str,
}

impl Probe {
    fn record(&self, method: &str, args: Args) {
        self.got.lock().insert(method.to_owned(), args);
    }

    fn answer<T: serde::de::DeserializeOwned>(&self, method: &'static str) -> T {
        sample_return(self.named, method)
    }
}

include!(concat!(env!("OUT_DIR"), "/probe.rs"));

fn probe() -> (Arc<Probe>, Services) {
    let probe = Arc::new(Probe::default());
    (Arc::clone(&probe), Services::new(probe, EventHub::new()))
}

/// Credentials are replaced on the way out, so the settings methods are compared apart
/// (`credentials_are_written_never_read`).
fn redacts(method: &str) -> bool {
    matches!(
        method,
        "settings.get_settings"
            | "settings.set_settings"
            | "settings.test_compatible_provider"
            | "settings.test_codex_key"
            | "settings.test_cursor_key"
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn every_method_round_trips() {
    let (probe, services) = probe();
    let host = Host::start(services).await;
    let client = host.client(DeviceKind::Desktop).await;
    let driven = drive_all(&client.services(), "");
    assert_eq!(driven.len(), METHODS.len());
    for (d, m) in driven.into_iter().zip(METHODS) {
        assert_eq!(d.method, m.name);
        let result = d.run.await;
        // A client of one machine does not manage others.
        if m.scope == Scope::None || m.name.starts_with("manager.") {
            let e = result.expect_err(m.name);
            assert!(
                e.message.contains("may not call") || e.message.contains("as its Manager"),
                "{}: {}",
                m.name,
                e.message
            );
            assert!(!probe.got.lock().contains_key(m.name), "{} ran", m.name);
            continue;
        }
        let (sent, got) = result.unwrap_or_else(|e| panic!("{}: {}", m.name, e.message));
        if redacts(m.name) {
            continue;
        }
        assert_eq!(probe.got.lock().get(m.name), Some(&sent), "{} args", m.name);
        assert_eq!(got, d.want, "{} result", m.name);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_may_call_only_the_allowlist() {
    let (probe, services) = probe();
    let host = Host::start(services).await;
    let client = host.client(DeviceKind::Phone).await;
    // Their sample arguments set what a phone may not (`phone::a_phone_may_not_widen_an_answer`).
    let narrowed = [
        "permissions.answer_permission",
        "questions.answer_question",
        "prs.add_pr_comment",
        "prs.merge_pr",
        "prs.submit_review",
    ];
    for (d, m) in drive_all(&client.services(), "").into_iter().zip(METHODS) {
        let ok = d.run.await;
        let ran = probe.got.lock().contains_key(m.name);
        let may = m.scope == Scope::Phone && !narrowed.contains(&m.name);
        assert_eq!(ok.is_ok(), may, "{}", m.name);
        assert_eq!(ran, may, "{}", m.name);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn credentials_are_written_never_read() {
    use recur_domain::Settings;
    let (probe, services) = probe();
    let host = Host::start(services).await;
    let client = host.client(DeviceKind::Desktop).await.services();
    let stored: Settings = sample();
    let mut read = client.settings.get_settings().await.unwrap();
    assert_eq!(read.codex_api_key, REDACTED);
    assert_eq!(read.compatible_providers[0].api_key, REDACTED);
    assert_eq!(read.model_agent, stored.model_agent);
    read.cursor_api_key = "written".into();
    let saved = client.settings.set_settings(&read).await.unwrap();
    assert_eq!(saved.codex_api_key, REDACTED);
    let got = probe.got.lock().get("settings.set_settings").cloned();
    let set: Settings = got.unwrap().take("set").unwrap();
    assert_eq!(
        set,
        Settings {
            cursor_api_key: "written".into(),
            ..stored.clone()
        }
    );
    client
        .settings
        .test_compatible_provider(&read.compatible_providers[0])
        .await
        .unwrap();
    let got = probe.got.lock()["settings.test_compatible_provider"].clone();
    assert_eq!(got.0["p"], json(&stored.compatible_providers[0]));
    client
        .settings
        .test_codex_key(REDACTED, false)
        .await
        .unwrap();
    let got = probe.got.lock()["settings.test_codex_key"].clone();
    assert_eq!(got.str("api_key"), stored.codex_api_key);
}
