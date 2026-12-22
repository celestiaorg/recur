//! A Firecrab written from what 0.4.4 answered in a machine without KVM (bodies, errors, fields)
//! and from its source for the rest. It holds what a box must look like to be isolated, and fails
//! the test when one does not. Scripts that set a VM up are recognized and not run; others run with
//! `/bin/sh` here, with the VM's paths in a folder of its own.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::{Host, Ran};
use crate::docker::Then;
use crate::driver::{Error, Result};

pub const VERSION: &str = "0.4.4";

#[derive(Debug, Default)]
pub struct World {
    pub vms: BTreeMap<String, Value>,
    pub networks: BTreeMap<String, Value>,
    pub groups: BTreeMap<String, Value>,
    pub images: BTreeMap<String, Value>,
    /// Imports by alias: its status.
    pub imports: BTreeMap<String, &'static str>,
    /// A VM's `/`, here, and what set-up scripts ran in it.
    pub dirs: BTreeMap<String, (PathBuf, Vec<&'static str>)>,
    /// Registries that builds serve, by the host port forwarded to them.
    pub served: BTreeSet<u64>,
    /// VMs whose ssh does not answer yet, once each.
    pub booting: BTreeSet<String>,
    pub kvm: bool,
    pub api_down: bool,
    pub version: String,
    /// A request that starts with the first (`POST /api/vms`) is answered with the second.
    pub faults: VecDeque<(String, (u16, Value))>,
    /// Every request: method and path.
    pub log: Vec<String>,
    next: u32,
}

pub struct Fake {
    pub world: Arc<Mutex<World>>,
    dir: tempfile::TempDir,
}

fn error(code: &str, message: &str) -> Value {
    json!({ "error": { "code": code, "message": message, "requestId": "00000000-0000-0000-0000-000000000000" } })
}

fn str_of(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

impl Fake {
    pub fn new() -> Arc<Self> {
        let world = World {
            kvm: true,
            version: VERSION.into(),
            ..World::default()
        };
        Arc::new(Self {
            world: Arc::new(Mutex::new(world)),
            dir: tempfile::tempdir().expect("a folder"),
        })
    }

    pub fn fail(&self, prefix: &str, code: u16, body: Value) {
        self.world
            .lock()
            .faults
            .push_back((prefix.into(), (code, body)));
    }

    pub fn count(&self, prefix: &str) -> usize {
        let w = self.world.lock();
        w.log.iter().filter(|l| l.starts_with(prefix)).count()
    }

    pub fn by_name(&self, name: &str) -> Option<Value> {
        let w = self.world.lock();
        w.vms.values().find(|v| v["name"] == *name).cloned()
    }

    pub fn up(&self, name: &str) -> Vec<&'static str> {
        let w = self.world.lock();
        let id = w
            .vms
            .values()
            .find(|v| v["name"] == *name)
            .map(|v| str_of(&v["id"]).to_owned());
        id.and_then(|id| w.dirs.get(&id).map(|d| d.1.clone()))
            .unwrap_or_default()
    }
}

impl World {
    fn id(&mut self) -> String {
        self.next += 1;
        format!("00000000-0000-4000-8000-{:012}", self.next)
    }

    /// What Firecrab 0.4.4 answers, by method and path.
    fn api(
        &mut self,
        method: &str,
        path: &str,
        body: Option<Value>,
        dir: &std::path::Path,
    ) -> (u16, Value) {
        let line = format!("{method} {path}");
        if let Some(i) = self
            .faults
            .iter()
            .position(|(p, _)| line.starts_with(p.as_str()))
        {
            return self.faults.remove(i).unwrap().1;
        }
        self.log.push(line);
        let missing = || (404, error("not_found", "resource not found"));
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let parts: Vec<&str> = path.trim_start_matches("/api/").split('/').collect();
        let body = body.unwrap_or(Value::Null);
        match (method, &parts[..]) {
            ("GET", ["info"]) => (
                200,
                json!({ "version": self.version, "prefix": "/usr/local", "datadir": "/var/lib/firecrab",
                    "confdir": "/etc/firecrab", "unitdir": "/etc/systemd/system", "apiBase": "http://127.0.0.1:5523",
                    "firecrackerVersion": "v1.18.0", "apiService": "active", "netHelperService": "active",
                    "helperUnit": "firecrab-helper.service" }),
            ),
            ("GET", ["host"]) => (
                200,
                json!({ "loadAverage1m": 0.17, "memoryTotalMib": 16038, "memoryAvailableMib": 14131,
                    "diskTotalGib": 780, "diskAvailableGib": 686, "uptimeSeconds": 73652,
                    "platform": { "os": "linux", "name": "Ubuntu 24.04.5 LTS", "version": null,
                        "architecture": "arm64", "virtualization": null, "system": "Ubuntu 24.04.5 LTS",
                        "kernel": "6.8.0-88-generic" } }),
            ),
            ("GET", [what])
                if ["vms", "micro-networks", "security-groups", "images"].contains(what) =>
            {
                let all = match *what {
                    "vms" => &self.vms,
                    "micro-networks" => &self.networks,
                    "security-groups" => &self.groups,
                    _ => &self.images,
                };
                (200, json!(all.values().collect::<Vec<_>>()))
            }
            ("POST", ["micro-networks"]) => {
                let cidr = str_of(&body["subnetCidr"]).to_owned();
                if let Some(other) = self.networks.values().find(|n| n["subnetCidr"] == *cidr) {
                    let mut e = error("validation_failed", "request validation failed");
                    e["error"]["fields"] = json!({ "subnetCidr": format!("overlaps {}, which is already in use", str_of(&other["name"])) });
                    return (400, e);
                }
                let id = self.id();
                let gateway = cidr.replace(".0/24", ".1");
                let n = json!({ "id": id, "name": body["name"], "subnetCidr": cidr, "gateway": gateway,
                    "internetEnabled": body["internetEnabled"], "dnsMode": body.get("dnsMode").cloned().unwrap_or(json!("legacy_forward")),
                    "uplink": null, "ipv6Cidr": null, "ipv6Gateway": null, "ipv6AddressMode": null, "ipv6Egress": null });
                self.networks.insert(id, n.clone());
                (201, n)
            }
            ("POST", ["security-groups"]) => {
                let id = self.id();
                let g = json!({ "id": id, "name": body["name"], "microNetworkId": body["microNetworkId"], "rules": [] });
                self.groups.insert(id, g.clone());
                (201, g)
            }
            ("PUT", ["security-groups", id, "rules"]) => {
                let Some(g) = self.groups.get(*id).cloned() else {
                    return missing();
                };
                let active = self.vms.values().any(|v| {
                    v["securityGroupId"] == g["id"]
                        && v["state"] != "created"
                        && v["state"] != "stopped"
                });
                if active {
                    return (
                        409,
                        error("conflict", "stop VMs that use this security group first"),
                    );
                }
                let g = self.groups.get_mut(*id).unwrap();
                g["rules"] = body["rules"].clone();
                (200, g.clone())
            }
            ("DELETE", [what @ ("security-groups" | "micro-networks"), id]) => {
                let used = self
                    .vms
                    .values()
                    .any(|v| v["securityGroupId"] == **id || v["microNetworkId"] == **id)
                    || (*what == "micro-networks"
                        && self.groups.values().any(|g| g["microNetworkId"] == **id));
                if used {
                    return (409, error("conflict", "the resource is still referenced"));
                }
                let all = match *what {
                    "security-groups" => &mut self.groups,
                    _ => &mut self.networks,
                };
                match all.remove(*id) {
                    Some(_) => (204, Value::Null),
                    None => missing(),
                }
            }
            ("POST", ["vms"]) => {
                let alias = str_of(&body["template"]);
                if !self
                    .images
                    .get(alias)
                    .is_some_and(|i| i["installed"] == true)
                {
                    let mut e = error("validation_failed", "request validation failed");
                    e["error"]["fields"] = json!({ "template": "is not an installed image" });
                    return (400, e);
                }
                let ram = body["ram"].as_u64().unwrap_or(0);
                assert!(
                    ram.is_power_of_two() && (128..=32768).contains(&ram),
                    "ram {ram}"
                );
                let Some(net) = self.networks.get(str_of(&body["microNetworkId"])).cloned() else {
                    return (400, error("validation_failed", "unknown microNetworkId"));
                };
                if let Some(g) = body["securityGroupId"].as_str() {
                    assert_eq!(
                        self.groups[g]["microNetworkId"], net["id"],
                        "a group of another network"
                    );
                }
                let id = self.id();
                let used = self
                    .vms
                    .values()
                    .filter(|v| v["microNetworkId"] == net["id"])
                    .count();
                let ip = str_of(&net["gateway"]).replace(".1", &format!(".{}", used + 2));
                let mut vm = body.clone();
                for (k, v) in [
                    ("id", json!(id)),
                    ("purpose", json!("instance")),
                    ("state", json!("created")),
                    ("reconciliation", Value::Null),
                    ("ipv4", json!(ip)),
                    ("ipv6", Value::Null),
                    ("startupTimeline", json!([])),
                    ("portForwards", json!([])),
                    ("storageRoot", json!("default")),
                ] {
                    vm[k] = v;
                }
                if vm["env"].is_null() {
                    vm["env"] = json!({});
                }
                std::fs::create_dir_all(dir.join(&id)).unwrap();
                self.dirs.insert(id.clone(), (dir.join(&id), Vec::new()));
                self.vms.insert(id, vm.clone());
                (201, vm)
            }
            ("GET", ["vms", id]) => self.vms.get(*id).map_or_else(missing, |v| (200, v.clone())),
            ("DELETE", ["vms", id]) => match self.vms.get(*id) {
                None => missing(),
                Some(v) if !["created", "stopped", "error"].contains(&str_of(&v["state"])) => {
                    (409, error("conflict", "delete requires an inactive VM"))
                }
                Some(_) => {
                    self.vms.remove(*id);
                    self.dirs.remove(*id);
                    (204, Value::Null)
                }
            },
            ("PUT", ["vms", id, "port-forwards"]) => {
                let Some(v) = self.vms.get_mut(*id) else {
                    return missing();
                };
                v["portForwards"] = body["portForwards"].clone();
                (200, v.clone())
            }
            ("POST", ["vms", id, "start"]) => {
                let Some(v) = self.vms.get(*id).cloned() else {
                    return missing();
                };
                self.isolated(&v);
                let v = self.vms.get_mut(*id).unwrap();
                if !self.kvm {
                    v["state"] = json!("error");
                    v["startupTimeline"] = json!([
                        { "step": "preparingDisk", "outcome": "succeeded", "detail": null },
                        { "step": "generatingConfig", "outcome": "succeeded", "detail": null },
                        { "step": "startingProcess", "outcome": "failed", "detail": "the VM shim exited before it accepted a connection" },
                    ]);
                    return (200, v.clone());
                }
                v["state"] = json!("running");
                self.booting.insert(id.to_string());
                (200, v.clone())
            }
            ("POST", ["vms", id, "stop"]) => {
                let Some(v) = self.vms.get_mut(*id) else {
                    return missing();
                };
                v["state"] = json!("stopped");
                let _ = std::fs::remove_dir_all(self.dirs[*id].0.join("run"));
                self.dirs.get_mut(*id).unwrap().1.clear();
                (200, v.clone())
            }
            ("GET", ["images", alias]) => self
                .images
                .get(*alias)
                .map_or_else(missing, |i| (200, i.clone())),
            ("DELETE", ["images", alias]) => {
                if self.vms.values().any(|v| v["template"] == **alias) {
                    return (409, error("in_use", "image is in use"));
                }
                match self.images.remove(*alias) {
                    Some(_) => (204, Value::Null),
                    None => missing(),
                }
            }
            ("GET", ["oci", "inspect"]) => {
                let reference = url::form_urlencoded::parse(query.as_bytes())
                    .find(|(k, _)| k == "reference")
                    .map(|(_, v)| v.into_owned())
                    .unwrap_or_default();
                (
                    200,
                    json!({ "alias": alias(&reference), "architecture": "aarch64", "singlePlatform": true }),
                )
            }
            ("POST", ["oci", "import"]) => {
                let reference = str_of(&body["reference"]).to_owned();
                let a = alias(&reference);
                if let Some(port) = reference
                    .strip_prefix("127.0.0.1:")
                    .and_then(|r| r.split('/').next())
                {
                    let port: u64 = port.parse().unwrap();
                    if !self.served.contains(&port) {
                        self.imports.insert(a.clone(), "failed");
                        return (202, json!({ "alias": a, "status": "running" }));
                    }
                }
                self.images.insert(
                    a.clone(),
                    json!({ "alias": a, "version": "t", "minDiskGb": 3,
                    "installed": true, "hasGuestService": true }),
                );
                self.imports.insert(a.clone(), "succeeded");
                (
                    202,
                    json!({ "alias": a, "status": "running", "log": "[14:27:12] import started" }),
                )
            }
            ("GET", ["oci", "import", a]) => match self.imports.get(*a) {
                Some(s) => (
                    200,
                    json!({ "alias": a, "status": s, "log": format!("[14:27:16] import {s}") }),
                ),
                None => (200, json!({ "alias": a, "status": "idle" })),
            },
            _ => (404, error("not_found", "resource not found")),
        }
    }

    /// What Recur promises of a box, checked when it starts.
    fn isolated(&self, v: &Value) {
        let env = &v["env"];
        if env["RECUR_SANDBOX"].is_null() {
            return;
        }
        assert_eq!(v["egressPolicy"], "isolated", "a box reaches the internet");
        let net = &self.networks[str_of(&v["microNetworkId"])];
        assert_eq!(
            net["dnsMode"], "private_only",
            "a box resolves names outside"
        );
        let members = self
            .vms
            .values()
            .filter(|o| o["microNetworkId"] == net["id"])
            .count();
        assert_eq!(members, 2, "a box's network has its gate and nothing else");
        let gate = self
            .vms
            .values()
            .find(|o| o["microNetworkId"] == net["id"] && o["id"] != v["id"])
            .unwrap();
        let rules = &self.groups[str_of(&v["securityGroupId"])]["rules"];
        let (box_ip, gate_ip) = (str_of(&v["ipv4"]), str_of(&gate["ipv4"]));
        assert_eq!(
            rules,
            &json!([
                { "direction": "egress", "protocol": "tcp", "portFrom": 3128, "portTo": 3128, "peerCidr": format!("{gate_ip}/32") },
                { "direction": "ingress", "protocol": "tcp", "portFrom": 7391, "portTo": 7391, "peerCidr": format!("{}/32", str_of(&net["gateway"])) },
            ]),
            "a box's group"
        );
        let gate_rules = self.groups[str_of(&gate["securityGroupId"])]["rules"]
            .as_array()
            .unwrap()
            .clone();
        let ingress: Vec<&Value> = gate_rules
            .iter()
            .filter(|r| r["direction"] == "ingress")
            .collect();
        assert_eq!(ingress.len(), 1);
        assert_eq!(ingress[0]["peerCidr"], format!("{box_ip}/32"));
        assert_eq!(ingress[0]["portFrom"], 3128);
        for r in gate_rules.iter().filter(|r| r["direction"] == "egress") {
            let cidr = str_of(&r["peerCidr"]);
            for private in [
                "10.", "192.168.", "127.", "169.254.", "172.16.", "100.64.", "0.",
            ] {
                assert!(!cidr.starts_with(private), "a gate reaches {cidr}");
            }
        }
        let forwards = v["portForwards"].as_array().unwrap();
        assert_eq!(forwards.len(), 1);
        assert_eq!(forwards[0]["guestPort"], 7391);
    }

    fn vm(&mut self, id: &str, ip: &str, script: &str, root: bool, input: Vec<u8>) -> Ran {
        let no = |err: &str, code: i32| Ran {
            out: String::new(),
            err: err.into(),
            code,
        };
        let Some(v) = self.vms.get(id).cloned() else {
            return no("Firecrab gave no key for the VM", 125);
        };
        assert_eq!(v["ipv4"], ip);
        if v["state"] != "running" {
            return no(
                &format!("ssh: connect to host {ip} port 22: No route to host"),
                255,
            );
        }
        if self.booting.remove(id) {
            return no(
                &format!("ssh: connect to host {ip} port 22: Connection refused"),
                255,
            );
        }
        let (d, up) = self.dirs.get_mut(id).unwrap();
        let d = d.clone();
        if script.contains("mmdebstrap") {
            let net = &self.networks[str_of(&v["microNetworkId"])];
            assert!(
                root && v["egressPolicy"] == "internet" && net["internetEnabled"] == true,
                "a build reaches the internet"
            );
            assert!(String::from_utf8_lossy(&input).contains("npm install -g"));
            assert!(
                std::fs::metadata(d.join("tmp/host.tar.gz")).is_ok(),
                "the host is there first"
            );
            let port = v["portForwards"][0]["hostPort"].as_u64().unwrap();
            assert_eq!(v["portForwards"][0]["guestPort"], 5000);
            self.served.insert(port);
            up.push("build");
            return Ran::default();
        }
        if script.contains("/opt/recur/box.sh.new") {
            assert!(root);
            assert_eq!(input, include_bytes!("../../image/box.sh"));
            if !up.contains(&"box") {
                up.push("box");
            }
            until(&d, 300);
            return Ran::default();
        }
        if script.contains("gate.mjs") {
            assert!(
                root && script.contains("box='10.") && script.contains("dns='1.1.1.1'"),
                "{script}"
            );
            if !up.contains(&"gate") {
                up.push("gate");
            }
            std::fs::create_dir_all(d.join("gate")).unwrap();
            return Ran::default();
        }
        let ds = d.display().to_string();
        let mut script = script.to_owned();
        // In one pass: the temp dir may itself be under one of these.
        for at in ["/run/recur/", "/gate/", "/tmp/", "/opt/"] {
            script = script.replace(at, &format!("\0{at}"));
            std::fs::create_dir_all(format!("{ds}{at}")).unwrap();
        }
        let script = script.replace('\0', &ds);
        let home = match root {
            true => d.join("root"),
            false => d.join("home/recur"),
        };
        std::fs::create_dir_all(&home).unwrap();
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(format!("{{ {script}\n}} 2>&1"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &home)
            .current_dir(&home)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if !root {
            for (k, val) in v["env"].as_object().into_iter().flatten() {
                cmd.env(k, str_of(val));
            }
        }
        let mut child = cmd.spawn().unwrap();
        let mut to = child.stdin.take().unwrap();
        let feed = std::thread::spawn(move || {
            use std::io::Write as _;
            let _ = to.write_all(&input);
        });
        let out = child.wait_with_output().unwrap();
        feed.join().unwrap();
        Ran {
            out: String::from_utf8_lossy(&out.stdout).into_owned(),
            err: String::from_utf8_lossy(&out.stderr).into_owned(),
            code: out.status.code().unwrap_or(-1),
        }
    }
}

/// How Firecrab names an import: `127.0.0.1:5099/recur-box:t1` is `127.0.0.1-5099-recur-box-t1`.
fn alias(reference: &str) -> String {
    let r = reference
        .strip_prefix("docker.io/library/")
        .unwrap_or(reference);
    r.replace([':', '/'], "-")
}

/// What box.sh does when it starts.
fn until(dir: &std::path::Path, secs: u64) {
    let t = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + secs;
    std::fs::create_dir_all(dir.join("run/recur")).unwrap();
    std::fs::write(dir.join("run/recur/until"), format!("{t}\n")).unwrap();
}

#[async_trait]
impl Host for Fake {
    async fn api(&self, method: &str, path: &str, body: Option<&str>) -> Result<(u16, String)> {
        let mut w = self.world.lock();
        if w.api_down {
            return Err(Error::transient(
                "curl: (7) Failed to connect to 127.0.0.1 port 5523 after 0 ms: Couldn't connect to server\n\nFirecrab's API does not answer at 127.0.0.1:5523 on me@fake.",
            ));
        }
        let body = body.map(|b| serde_json::from_str(b).expect("a JSON body"));
        let (code, v) = w.api(method, path, body, self.dir.path());
        Ok((
            code,
            if v.is_null() {
                String::new()
            } else {
                v.to_string()
            },
        ))
    }

    async fn vm(
        &self,
        vm: &str,
        ip: &str,
        script: &str,
        root: bool,
        then: Then<'_>,
        _limit: Duration,
    ) -> Result<Ran> {
        let input = match then {
            Then::Bytes(b) => b.to_vec(),
            Then::File(p) => std::fs::read(p).unwrap(),
        };
        let ran = self.world.lock().vm(vm, ip, script, root, input);
        match ran.code {
            255 | 125 => Err(Error::transient(format!(
                "the VM does not answer ssh yet: {}",
                ran.err
            ))),
            _ => Ok(ran),
        }
    }

    fn address(&self, port: u16) -> Result<String> {
        Ok(format!("ssh://me@fake?port={port}"))
    }

    fn name(&self) -> String {
        "me@fake".into()
    }
}
