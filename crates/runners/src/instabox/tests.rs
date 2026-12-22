//! Against a small server of the API's documented answers, whose machines' commands run in this
//! machine's shell.

use std::io::Write as _;
use std::process::{Command, Stdio};
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;

use super::*;
use crate::driver::DEFAULT_DOMAINS;

const KEY: &str = "ibk_secret";
const M: &str = "m_aaaaaaaaaaaaaaaaaaaaaaaaaa";

#[derive(Default)]
struct Cloud {
    at: String,
    free: bool,
    machine: Value,
    files: Vec<(String, Vec<u8>)>,
    port: Value,
    published: u32,
    snapshot_looks: u32,
    /// How long `PUT /files` takes to answer.
    slow: Duration,
    /// `METHOD path`, in the order they came.
    log: Vec<String>,
    /// Answered to the next `POST /v1/machines` instead.
    refuse: Option<(u16, Value)>,
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn shell_of(body: &Value) -> Value {
    let mut child = Command::new("bash")
        .args(["-c", body["cmd"].as_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdin = body["stdin"].as_str().unwrap_or_default();
    let mut pipe = child.stdin.take().unwrap();
    pipe.write_all(stdin.as_bytes()).unwrap();
    drop(pipe);
    let out = child.wait_with_output().unwrap();
    json!({
        "stdout": String::from_utf8_lossy(&out.stdout), "stderr": "",
        "exitCode": out.status.code(), "timedOut": false, "truncated": false,
    })
}

async fn handle(state: Arc<Mutex<Cloud>>, req: Request<Incoming>) -> (u16, Value) {
    let (method, path) = (req.method().to_string(), req.uri().path().to_owned());
    let query: Vec<(String, String)> =
        url::form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let header = |k: &str| {
        let v = req.headers().get(k);
        v.map(|v| v.to_str().unwrap().to_owned())
    };
    let (key, auth) = (header("x-api-key"), header("authorization"));
    let (once, confirm) = (header("idempotency-key"), header("x-confirm-delete"));
    let bytes = req.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    if method == "PUT" {
        let slow = state.lock().slow;
        tokio::time::sleep(slow).await;
    }
    let mut s = state.lock();
    let refusal = |status, code: &str| {
        let e = json!({ "code": code, "message": code, "retryable": false });
        (status, json!({ "error": e }))
    };
    // The private port of the machine.
    if path == "/health" {
        let token = format!("Bearer {}", s.port["token"].as_str().unwrap());
        return match auth == Some(token) {
            true => (200, json!({ "product": "recur" })),
            false => refusal(401, "unauthenticated"),
        };
    }
    if key.as_deref() != Some(KEY) {
        return refusal(401, "invalid_key");
    }
    s.log.push(format!("{method} {path}"));
    let op = json!({ "id": "op_1", "machineId": M, "state": "running" });
    let rest = path.strip_prefix(&format!("/v1/machines/{M}"));
    let takes_key = method == "PATCH"
        || method == "DELETE"
        || path == "/v1/machines" && method == "POST"
        || matches!(rest, Some("/start" | "/suspend" | "/snapshots"));
    assert_eq!(once.is_some(), takes_key, "{method} {path}");
    let state = s.machine["state"].as_str().unwrap_or_default().to_owned();
    match (method.as_str(), path.as_str(), rest) {
        ("GET", "/v1/orgs", _) => {
            let mut sizes = vec![json!({ "vcpus": 4, "memMiB": 8192 })];
            if !s.free {
                sizes.push(json!({ "vcpus": 2, "memMiB": 4096 }));
                sizes.push(json!({ "vcpus": 8, "memMiB": 16384 }));
            }
            let tier = if s.free { "free" } else { "pro" };
            let limits = json!({ "freeSandboxes": 1, "maxRunning": 100 });
            let org = json!({
                "id": "org_1", "name": "acme", "tier": tier, "limits": limits,
                "allowedSpecs": sizes,
            });
            (200, json!({ "orgs": [org] }))
        }
        ("GET", "/v1/operations/op_1", _) => (200, json!({ "id": "op_1", "state": "succeeded" })),
        ("GET", "/v1/machines", _) => {
            let fits = query.iter().filter(|(k, _)| k == "metadata").all(|(_, t)| {
                let (k, v) = t.split_once(':').unwrap();
                s.machine["metadata"][k] == v
            });
            let all: Vec<&Value> = Some(&s.machine)
                .filter(|m| m.is_object() && fits)
                .into_iter()
                .collect();
            (200, json!({ "machines": all, "nextCursor": null }))
        }
        ("POST", "/v1/machines", _) => {
            if let Some(r) = s.refuse.take() {
                return r;
            }
            let mut m = body.clone();
            m["id"] = M.into();
            m["state"] = "running".into();
            m["runtime"] = json!({ "ready": true });
            m["free"] = s.free.into();
            m["runStartedAt"] = now().into();
            m["maxRunMinutes"] = if s.free { 120 } else { -1 }.into();
            s.machine = m;
            (202, op)
        }
        ("PATCH", _, Some("")) => {
            for (k, v) in body.as_object().unwrap() {
                assert!(["maxRunMinutes", "networkPolicy"].contains(&k.as_str()));
                if k == "maxRunMinutes" && s.free {
                    return refusal(403, "permission_denied");
                }
                s.machine[k] = v.clone();
            }
            (200, s.machine.clone())
        }
        ("DELETE", _, Some("")) => {
            assert_eq!(confirm.as_deref(), Some(M));
            s.machine = Value::Null;
            (202, op)
        }
        ("POST", _, Some("/suspend")) => {
            s.machine["state"] = "suspended".into();
            (202, op)
        }
        ("POST", _, Some("/start")) => {
            assert_ne!(state, "running");
            s.machine["state"] = "running".into();
            s.machine["runStartedAt"] = now().into();
            (202, op)
        }
        _ if state != "running" => refusal(409, "machine_not_running"),
        ("POST", _, Some("/exec")) => (200, shell_of(&body)),
        ("PUT", _, Some("/files")) => {
            let get = |k: &str| query.iter().find(|q| q.0 == k).unwrap().1.clone();
            assert_eq!(get("mode"), "0600");
            s.files.push((get("path"), bytes.to_vec()));
            (201, json!({}))
        }
        ("GET", _, Some("/ports")) => {
            let mut p = s.port.clone();
            p.as_object_mut().map(|p| p.remove("token"));
            let all: Vec<Value> = Some(p).filter(Value::is_object).into_iter().collect();
            (200, json!({ "enabled": true, "ports": all }))
        }
        ("POST", _, Some("/ports")) => {
            assert_eq!(
                (&body["port"], &body["access"]),
                (&json!(PORT), &json!("private"))
            );
            s.published += 1;
            let n = s.published;
            s.port = json!({
                "id": format!("pp_{n}"), "port": PORT, "access": "private",
                "url": format!("http://{}", s.at), "token": format!("ibp_{n}"),
            });
            (201, s.port.clone())
        }
        ("POST", _, Some("/snapshots")) => (202, json!({ "id": "sn_1", "status": "pending" })),
        ("GET", "/v1/snapshots/sn_1", _) => {
            s.snapshot_looks += 1;
            let status = if s.snapshot_looks > 1 {
                "ready"
            } else {
                "pending"
            };
            (200, json!({ "id": "sn_1", "status": status }))
        }
        ("DELETE", "/v1/snapshots/sn_1", _) => {
            assert_eq!(confirm.as_deref(), Some("sn_1"));
            (204, Value::Null)
        }
        _ => panic!("{method} {path}"),
    }
}

async fn start(free: bool) -> (Instabox, Arc<Mutex<Cloud>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap().to_string();
    let state = Arc::new(Mutex::new(Cloud {
        at: at.clone(),
        free,
        ..Cloud::default()
    }));
    let shared = Arc::clone(&state);
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let state = Arc::clone(&shared);
            tokio::spawn(async move {
                let serve = hyper::service::service_fn(move |req| {
                    let state = Arc::clone(&state);
                    async move {
                        let (code, body) = handle(state, req).await;
                        let body = match body {
                            Value::Null => String::new(),
                            // As the keepalive of a command begins.
                            b => format!("\n{b}"),
                        };
                        Response::builder()
                            .status(code)
                            .body(Full::new(Bytes::from(body)))
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(tcp), serve)
                    .await;
            });
        }
    });
    let mut d = Instabox::new(Secret::new(KEY), "mgr1").unwrap();
    d.base = format!("http://{at}");
    d.poll = Duration::from_millis(10);
    (d, state)
}

fn spec() -> Spec {
    Spec {
        name: "s-1".into(),
        source: Source::Default,
        size: Size {
            cpus: 2,
            memory_mb: 4096,
        },
        vm: false,
        max_run: Duration::from_secs(3600),
        region: None,
        network: Network::only(DEFAULT_DOMAINS),
        env: vec![("RECUR_SANDBOX_IDLE".into(), "300".into())],
        files: Vec::new(),
        labels: vec![("workspace".into(), "w1".into())],
    }
}

fn left(end: Option<SystemTime>) -> u64 {
    let left = end.unwrap().duration_since(SystemTime::now()).unwrap();
    left.as_secs()
}

async fn health(d: &Dial) -> u16 {
    let url = d.address.replace("ws://", "http://");
    let res = reqwest::get(format!("{url}/health")).await.unwrap();
    res.status().as_u16()
}

#[tokio::test]
async fn a_machine_from_nothing_to_deleted() {
    let (d, cloud) = start(false).await;
    let made = d.create(&spec()).await.unwrap();
    assert_eq!((made.state, &made.labels), (State::Running, &spec().labels));
    assert!((3500..3700).contains(&left(made.expires)));
    {
        let c = cloud.lock();
        let m = &c.machine;
        assert_eq!((&m["vcpus"], &m["memMiB"]), (&json!(2), &json!(4096)));
        assert_eq!(m["vault"], false);
        assert_eq!(m["env"]["RECUR_SANDBOX_IDLE"], "300");
        assert_eq!(m["networkPolicy"]["outbound"], "restricted");
        let domains = m["networkPolicy"]["allowDomains"].as_array().unwrap();
        assert!(domains.contains(&json!("github.com")) && domains.len() <= 100);
    }
    // Again: the same one.
    d.create(&spec()).await.unwrap();
    let creates = |c: &Cloud| c.log.iter().filter(|l| *l == "POST /v1/machines").count();
    assert_eq!(creates(&cloud.lock()), 1);

    // An end moves later only.
    let end = d.extend("s-1", Duration::from_secs(60)).await.unwrap();
    assert!(left(Some(end)) > 3500);
    let end = d.extend("s-1", Duration::from_secs(7200)).await.unwrap();
    assert!((7100..7300).contains(&left(Some(end))));

    let script = "printf '%s' \"it's $((1 + 1))\"; echo no >&2; exit 3";
    let exec = Exec {
        script,
        root: false,
        limit: Duration::from_secs(900),
    };
    let out = d.exec("s-1", exec).await.unwrap();
    assert_eq!((out.code, &*out.text), (3, "it's 2no\n"));

    let file = |path: &str| File {
        path: path.into(),
        content: b"x".to_vec(),
        mode: 0o600,
    };
    d.put("s-1", &[file(".recur-env"), file("/etc/x")])
        .await
        .unwrap();
    let at: Vec<String> = cloud.lock().files.iter().map(|f| f.0.clone()).collect();
    assert_eq!(at, ["/data/home/.recur-env", "/etc/x"]);

    // The host is reached with the port's token, which is asked for once, and again when the
    // port was published anew.
    let dial = d.connect("s-1").await.unwrap();
    assert_eq!(health(&dial).await, 200);
    assert_eq!(d.connect("s-1").await.unwrap(), dial);
    assert_eq!(cloud.lock().published, 1);
    {
        let port = &mut cloud.lock().port;
        (port["id"], port["token"]) = (json!("pp_other"), json!("ibp_other"));
    }
    assert_eq!(health(&dial).await, 401);
    assert_eq!(d.connect("s-1").await.unwrap(), dial);
    assert_eq!(health(&dial).await, 200);

    d.set_network(
        "s-1",
        &Network {
            access: Access::Open,
        },
    )
    .await
    .unwrap();
    let rule = cloud.lock().machine["networkPolicy"].clone();
    assert_eq!(rule, json!({ "outbound": "open" }));

    assert_eq!(d.snapshot("s-1").await.unwrap(), "sn_1");
    d.delete_snapshot("sn_1").await.unwrap();

    d.sleep("s-1").await.unwrap();
    d.sleep("s-1").await.unwrap();
    let all = d.list().await.unwrap();
    assert_eq!((all.len(), all[0].state), (1, State::Asleep));
    assert_eq!(all[0].expires, None);
    assert!(d.connect("s-1").await.is_err());
    // For as long as it is woken for, whatever it had before.
    let woken = d.wake("s-1", Duration::from_secs(600)).await.unwrap();
    assert!((500..700).contains(&left(woken.expires)));

    d.delete("s-1").await.unwrap();
    d.delete("s-1").await.unwrap();
    assert!(matches!(d.describe("s-1").await, Err(Error::NotFound(_))));
}

#[tokio::test]
async fn the_free_plan_has_one_size_and_its_own_end() {
    let (d, cloud) = start(true).await;
    let a = d.check().await.unwrap();
    assert_eq!(a.name, "InstaBox workspace acme (free plan)");
    assert_eq!((a.max_running, a.prices.len()), (Some(1), 0));
    let made = d.create(&spec()).await.unwrap();
    assert!(left(made.expires) > 7000);
    assert_eq!(cloud.lock().machine["vcpus"], 4);
    let end = d.extend("s-1", Duration::from_secs(36000)).await.unwrap();
    assert!(left(Some(end)) <= 7200);
}

#[tokio::test]
async fn a_snapshot_keeps_its_size() {
    let (d, cloud) = start(false).await;
    let mut s = spec();
    s.source = Source::Image("sn_mine".into());
    d.create(&s).await.unwrap();
    let m = cloud.lock().machine.clone();
    assert_eq!(m["snapshotId"], "sn_mine");
    assert!(m["vcpus"].is_null() && m["templateId"].is_null());
}

#[tokio::test]
async fn a_snapshot_has_the_time_to_be_saved() {
    let (d, cloud) = start(false).await;
    let mut s = spec();
    s.max_run = Duration::from_secs(60);
    d.create(&s).await.unwrap();
    d.snapshot("s-1").await.unwrap();
    let end = d.describe("s-1").await.unwrap().expires;
    assert!(left(end) + 5 > SAVING.as_secs());
    let log = cloud.lock().log.clone();
    let at = |what: &str| log.iter().rposition(|l| l.starts_with(what)).unwrap();
    assert!(at("PATCH") < at(&format!("POST /v1/machines/{M}/snapshots")));
}

#[tokio::test]
async fn a_file_may_take_longer_than_the_read_timeout() {
    let (mut d, cloud) = start(false).await;
    d.create(&spec()).await.unwrap();
    d.client = reqwest::Client::builder()
        .read_timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    cloud.lock().slow = Duration::from_secs(2);
    let from = tempfile::NamedTempFile::new().unwrap();
    d.upload("s-1", from.path(), "host").await.unwrap();
    assert_eq!(cloud.lock().files.len(), 1);
}

#[tokio::test]
async fn what_is_refused_is_said_with_what_to_do() {
    let (mut d, cloud) = start(false).await;
    let refuse = async |status: u16, e: Value| {
        cloud.lock().refuse = Some((status, json!({ "error": e })));
        d.create(&spec()).await.unwrap_err()
    };
    let e = refuse(
        429,
        json!({ "code": "quota_exceeded", "message": "sandbox limit reached (1 of 1)" }),
    )
    .await;
    assert!(e.to_string().contains("Delete some, or upgrade"), "{e}");
    assert_eq!(e.retry(0), None);
    let e = refuse(
        429,
        json!({ "code": "rate_limited", "retryable": true, "retryAfterSeconds": 20 }),
    )
    .await;
    assert_eq!(e.retry(0), Some(Duration::from_secs(20)));
    // Not waited out: it can be hours.
    let e = refuse(
        409,
        json!({ "code": "machine_cooldown", "retryable": true, "retryAfterSeconds": 900 }),
    )
    .await;
    assert_eq!(e.retry(0), None);
    let e = refuse(503, json!({ "code": "no_capacity", "retryable": true })).await;
    assert!(matches!(e, Error::Transient { .. }), "{e:?}");
    let e = refuse(
        402,
        json!({ "code": "spend_limit_reached", "message": "x" }),
    )
    .await;
    assert!(e.to_string().contains("Billing"), "{e}");

    d.key = Secret::new("ibk_other");
    assert!(matches!(d.check().await, Err(Error::Auth(_))));
}

#[test]
fn a_size_is_the_next_one_there_is() {
    let of = |cpus, gb: u32| {
        let g = given(Size {
            cpus,
            memory_mb: gb << 10,
        });
        (g.cpus, g.memory_mb >> 10)
    };
    assert_eq!(of(1, 2), (2, 4));
    assert_eq!(of(2, 8), (4, 8));
    assert_eq!(of(3, 4), (4, 8));
    assert_eq!(of(32, 128), (32, 64));
}
