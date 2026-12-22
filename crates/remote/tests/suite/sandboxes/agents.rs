//! A box's agents run in the box and reach their models through the Manager (`docs/places.md`,
//! Sandboxes).

use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::*;

/// A model host that answers each request with what authorized it.
fn model_host() -> (std::net::SocketAddr, Arc<parking_lot::Mutex<Vec<String>>>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let seen: Arc<parking_lot::Mutex<Vec<String>>> = Arc::default();
    let s = Arc::clone(&seen);
    std::thread::spawn(move || {
        for tcp in l.incoming() {
            let mut tcp = tcp.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut b = [0; 1];
                tcp.read_exact(&mut b).unwrap();
                head.push(b[0]);
            }
            let head = String::from_utf8(head).unwrap();
            let len = head
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length: ")
                        .map(str::to_owned)
                })
                .map_or(0, |n| n.trim().parse().unwrap());
            let mut body = vec![0; len];
            tcp.read_exact(&mut body).unwrap();
            s.lock().push(head);
            let ok = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";
            tcp.write_all(ok.as_bytes()).unwrap();
        }
    });
    (addr, seen)
}

#[test]
fn a_native_cli_in_the_box_reaches_its_model_through_the_manager() {
    use crate::moves::world::MODEL_HOST;
    let (host, seen) = model_host();
    let mut w = World::new();
    w.cloud.agents.store(true, Ordering::Relaxed);
    w.cloud.native.store(true, Ordering::Relaxed);
    w.m.kill();
    w.m.agents = true;
    w.m.native = true;
    w.m.boot();
    w.m.router().set_model_upstream(&format!("http://{host}"));
    *w.cloud.pace.lock() = Duration::from_secs(600);
    let id = w.start("do the work");
    // The turn runs in the box.
    until("a turn in the box", || {
        w.turns.lock().iter().any(|(who, _)| who == "box")
    });

    // It was signed in with stand-ins and the proxy's certificate, and nothing real.
    let (port, files) = {
        let boxes = w.cloud.boxes.lock();
        let b = boxes.values().next().unwrap();
        (b.node.as_ref().unwrap().model_port(), b.files.clone())
    };
    let ca = std::fs::read(w.m.dir.join("data/model-proxy/ca.pem")).unwrap();
    assert_eq!(files[".recur-model-ca.pem"], ca);
    let stand_in = String::from_utf8(files[".fake/credentials.json"].clone()).unwrap();
    assert!(stand_in.contains(recur_agent::testing::FAKE_STAND_IN));
    assert!(
        files
            .values()
            .all(|f| !String::from_utf8_lossy(f).contains("real-token"))
    );

    // A CLI there connects through its proxy, trusting that certificate.
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.write_all(
        format!("CONNECT {MODEL_HOST}:443 HTTP/1.1\r\nHost: {MODEL_HOST}:443\r\n\r\n").as_bytes(),
    )
    .unwrap();
    let mut said = Vec::new();
    while !said.ends_with(b"\r\n\r\n") {
        let mut b = [0; 1];
        tcp.read_exact(&mut b).unwrap();
        said.push(b[0]);
    }
    assert!(
        said.starts_with(b"HTTP/1.1 200"),
        "{}",
        String::from_utf8_lossy(&said)
    );
    let mut roots = rustls::RootCertStore::empty();
    use rustls::pki_types::pem::PemObject as _;
    roots
        .add(rustls::pki_types::CertificateDer::from_pem_slice(&ca).unwrap())
        .unwrap();
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(MODEL_HOST).unwrap();
    let conn = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    let body = "{}";
    let req = format!(
        "POST /v1/messages?beta=true HTTP/1.1\r\nHost: {MODEL_HOST}\r\nAuthorization: Bearer {}\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        recur_agent::testing::FAKE_STAND_IN,
        body.len()
    );
    tls.write_all(req.as_bytes()).unwrap();
    let mut out = String::new();
    let _ = tls.read_to_string(&mut out);
    assert!(
        out.starts_with("HTTP/1.1 200") && out.ends_with("ok"),
        "{out}"
    );
    let seen = seen.lock().clone();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].starts_with("POST /v1/messages?beta=true"),
        "{}",
        seen[0]
    );
    assert!(
        seen[0].contains("authorization: Bearer real-token-1"),
        "{}",
        seen[0]
    );

    *w.cloud.pace.lock() = Duration::ZERO;
    w.did("do the work");
    w.is(&id, SandboxState::Finished);
    let turns = w.turns.lock().clone();
    assert!(turns.iter().all(|(who, _)| who == "box"), "{turns:?}");
}

/// One model request through the box's proxy, as a CLI there makes it.
fn ask_model(port: u16, ca: &[u8]) -> std::io::Result<String> {
    use crate::moves::world::MODEL_HOST;
    use rustls::pki_types::pem::PemObject as _;
    let mut tcp = TcpStream::connect(("127.0.0.1", port))?;
    tcp.set_read_timeout(Some(Duration::from_secs(40)))?;
    tcp.write_all(
        format!("CONNECT {MODEL_HOST}:443 HTTP/1.1\r\nHost: {MODEL_HOST}:443\r\n\r\n").as_bytes(),
    )?;
    let mut said = Vec::new();
    while !said.ends_with(b"\r\n\r\n") {
        let mut b = [0; 1];
        tcp.read_exact(&mut b)?;
        said.push(b[0]);
    }
    if !said.starts_with(b"HTTP/1.1 200") {
        return Ok(String::from_utf8_lossy(&said).into_owned());
    }
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from_pem_slice(ca).unwrap())
        .unwrap();
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(MODEL_HOST).unwrap();
    let conn = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    let req = format!(
        "POST /v1/messages?beta=true HTTP/1.1\r\nHost: {MODEL_HOST}\r\nAuthorization: Bearer {}\r\n\
         Content-Length: 2\r\nConnection: close\r\n\r\n{{}}",
        recur_agent::testing::FAKE_STAND_IN,
    );
    tls.write_all(req.as_bytes())?;
    let mut out = String::new();
    let _ = tls.read_to_string(&mut out);
    Ok(out)
}

#[test]
fn a_burst_of_model_connections_leaves_the_box_its_streams() {
    let (host, _seen) = model_host();
    let mut w = World::new();
    w.cloud.agents.store(true, Ordering::Relaxed);
    w.cloud.native.store(true, Ordering::Relaxed);
    w.m.kill();
    w.m.agents = true;
    w.m.native = true;
    w.m.boot();
    w.m.router().set_model_upstream(&format!("http://{host}"));
    *w.cloud.pace.lock() = Duration::from_secs(600);
    let id = w.start("do the work");
    until("a turn in the box", || {
        w.turns.lock().iter().any(|(who, _)| who == "box")
    });
    let port = {
        let boxes = w.cloud.boxes.lock();
        boxes
            .values()
            .next()
            .unwrap()
            .node
            .as_ref()
            .unwrap()
            .model_port()
    };
    let ca = std::fs::read(w.m.dir.join("data/model-proxy/ca.pem")).unwrap();

    // A CLI starting up: many at once, some of which give up while they wait.
    let burst: Vec<_> = (0..20)
        .map(|i| {
            let ca = ca.clone();
            std::thread::spawn(move || {
                if i % 3 == 0 {
                    let mut tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
                    let host = crate::moves::world::MODEL_HOST;
                    let _ =
                        tcp.write_all(format!("CONNECT {host}:443 HTTP/1.1\r\n\r\n").as_bytes());
                    return String::new();
                }
                ask_model(port, &ca).unwrap_or_else(|e| e.to_string())
            })
        })
        .collect();
    for b in burst {
        let out = b.join().unwrap();
        assert!(out.is_empty() || out.ends_with("ok"), "{out}");
    }
    // Then one after another, as its turn goes on.
    for _ in 0..5 {
        let out = ask_model(port, &ca).unwrap_or_else(|e| e.to_string());
        assert!(out.ends_with("ok"), "{out}");
    }

    *w.cloud.pace.lock() = Duration::ZERO;
    w.did("do the work");
    w.is(&id, SandboxState::Finished);
}
