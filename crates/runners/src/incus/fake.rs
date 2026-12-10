//! A server written from what `incus` 6.0.4 prints and refuses. It holds what a box must look like
//! to be isolated, and fails the test when one does not. Scripts that set a box up are recognized
//! and not run; others run with `/bin/sh` here, with the box's paths in a folder of its own.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::{Ran, Server};
use crate::docker::{Stdin, Then};
use crate::driver::Result;

pub const VERSION: &str = "6.0.4";

#[derive(Debug, Default)]
pub struct Instance {
    pub config: BTreeMap<String, String>,
    pub devices: BTreeMap<String, BTreeMap<String, String>>,
    pub running: bool,
    pub image: String,
    pub vm: bool,
    /// Its `/`, here.
    pub dir: PathBuf,
    /// What set-up scripts ran in it.
    pub up: Vec<&'static str>,
}

#[derive(Debug, Default)]
pub struct Image {
    pub alias: String,
    pub properties: BTreeMap<String, String>,
    pub vm: bool,
}

type Keys = BTreeMap<String, String>;

#[derive(Debug, Default)]
pub struct World {
    pub instances: BTreeMap<String, Instance>,
    pub networks: BTreeMap<String, BTreeMap<String, String>>,
    /// Config, then rules by way: `egress` and `ingress`.
    pub acls: BTreeMap<String, (Keys, BTreeMap<String, Vec<Keys>>)>,
    /// By fingerprint.
    pub images: BTreeMap<String, Image>,
    /// Ports something else listens on, on the server's loopback.
    pub taken: BTreeSet<u16>,
    pub kvm: bool,
    pub initialized: bool,
    /// A command that starts with the first is answered with the second as its error.
    pub faults: VecDeque<(String, String)>,
    /// Every command, joined by spaces.
    pub log: Vec<String>,
    next: u32,
}

pub struct Fake {
    pub world: Arc<Mutex<World>>,
    dir: tempfile::TempDir,
}

impl Fake {
    pub fn new() -> Arc<Self> {
        let world = World {
            initialized: true,
            ..World::default()
        };
        Arc::new(Self {
            world: Arc::new(Mutex::new(world)),
            dir: tempfile::tempdir().expect("a folder"),
        })
    }

    pub fn fail(&self, prefix: &str, said: &str) {
        let mut w = self.world.lock();
        w.faults.push_back((prefix.into(), said.into()));
    }

    pub fn count(&self, prefix: &str) -> usize {
        let w = self.world.lock();
        w.log.iter().filter(|l| l.starts_with(prefix)).count()
    }
}

fn no(said: impl Into<String>) -> Ran {
    Ran {
        out: String::new(),
        err: format!("Error: {}\n", said.into()),
        code: 1,
    }
}

fn ok(out: impl Into<String>) -> Ran {
    Ran {
        out: out.into(),
        err: String::new(),
        code: 0,
    }
}

fn pairs<'a>(args: impl Iterator<Item = &'a str>) -> BTreeMap<String, String> {
    args.filter_map(|a| a.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

/// What follows `flag` each time.
fn flags<'a>(args: &[&'a str], flag: &str) -> Vec<&'a str> {
    args.windows(2)
        .filter(|w| w[0] == flag)
        .map(|w| w[1])
        .collect()
}

impl World {
    fn instance_json(&self, name: &str) -> Option<Value> {
        let i = self.instances.get(name)?;
        Some(json!({
            "name": name,
            "status": if i.running { "Running" } else { "Stopped" },
            "type": if i.vm { "virtual-machine" } else { "container" },
            "config": i.config,
            "devices": i.devices,
        }))
    }

    fn image_of(&self, alias: &str) -> Option<(&String, &Image)> {
        self.images
            .iter()
            .find(|(fp, i)| i.alias == alias || *fp == alias)
    }

    fn query(&self, path: &str) -> Ran {
        let parts: Vec<&str> = path.trim_start_matches("/1.0").split('/').collect();
        let found = match &parts[..] {
            [""] => Some(json!({
                "auth": "trusted",
                "environment": {
                    "server_version": VERSION,
                    "server_name": "fake",
                    "kernel_architecture": "x86_64",
                    "driver": if self.kvm { "lxc | qemu" } else { "lxc" },
                    "project": "default",
                },
            })),
            ["", "profiles", "default"] => Some(match self.initialized {
                true => json!({ "name": "default", "devices": {
                    "eth0": { "name": "eth0", "network": "incusbr0", "type": "nic" },
                    "root": { "path": "/", "pool": "default", "type": "disk" },
                } }),
                false => json!({ "name": "default", "devices": {} }),
            }),
            ["", "storage-pools", "default", "resources"] if self.initialized => {
                Some(json!({ "space": { "total": 100u64 << 30, "used": 40u64 << 30 } }))
            }
            ["", "instances", name] => self.instance_json(name),
            ["", "networks", name] => self
                .networks
                .get(*name)
                .map(|c| json!({ "name": name, "config": c, "type": "bridge", "managed": true })),
            ["", "network-acls", name] => self
                .acls
                .get(*name)
                .map(|(c, r)| json!({ "name": name, "config": c, "egress": way(r, "egress"), "ingress": way(r, "ingress") })),
            ["", "images", "aliases", alias] => self
                .images
                .iter()
                .find(|(_, i)| i.alias == *alias)
                .map(|(fp, _)| json!({ "name": alias, "target": fp, "type": "container" })),
            ["", "images", fp] => self
                .images
                .get(*fp)
                .map(|i| json!({ "fingerprint": fp, "properties": i.properties })),
            _ => None,
        };
        match found {
            Some(v) => ok(v.to_string()),
            None if parts.get(1) == Some(&"instances") => no(format!(
                "Failed to fetch instance {:?} in project \"default\": Instance not found",
                parts.last().unwrap_or(&"")
            )),
            None if parts.get(1) == Some(&"networks") => no("Network not found"),
            None if parts.get(1) == Some(&"network-acls") => no("Network ACL not found"),
            None => no("not found"),
        }
    }

    fn create(&mut self, args: &[&str], dir: &Path, launch: bool) -> Ran {
        let (image, name) = (args[1], args[2]);
        if self.instances.contains_key(name) {
            return no(
                "Failed instance creation: Failed creating instance record: Add instance info to the database: Failed to create \"instances\" entry: UNIQUE constraint failed: instances.project_id, instances.name",
            );
        }
        let vm = args.contains(&"--vm");
        let from = match self.image_of(image) {
            Some((_, i)) => Some(i.vm),
            None => image.starts_with("images:").then_some(vm),
        };
        match from {
            None => return no(format!("Image {image:?} not found")),
            Some(v) if v != vm => return no("Requested image's type doesn't match instance type"),
            Some(_) => {}
        }
        if vm && !self.kvm {
            return no(
                "Instance type \"virtual-machine\" is not supported on this server: KVM support is missing",
            );
        }
        let net = flags(args, "--network");
        let net = net.first().copied().unwrap_or("incusbr0");
        if net != "incusbr0" && !self.networks.contains_key(net) {
            return no(format!("Failed loading network {net:?}: Network not found"));
        }
        let mut eth0 = BTreeMap::from([
            ("name".to_owned(), "eth0".to_owned()),
            ("network".to_owned(), net.to_owned()),
            ("type".to_owned(), "nic".to_owned()),
        ]);
        for d in flags(args, "-d") {
            let (dev, kv) = d.split_once(',').unwrap_or_default();
            assert_eq!(dev, "eth0", "only eth0 is overridden");
            eth0.extend(pairs([kv].into_iter()));
        }
        self.next += 1;
        let i = Instance {
            config: pairs(flags(args, "-c").into_iter()),
            devices: BTreeMap::from([("eth0".to_owned(), eth0)]),
            running: false,
            image: image.to_owned(),
            vm,
            dir: dir.join(format!("{name}-{}", self.next)),
            up: Vec::new(),
        };
        std::fs::create_dir_all(i.dir.join("home/recur")).unwrap();
        std::fs::create_dir_all(i.dir.join("root")).unwrap();
        self.instances.insert(name.to_owned(), i);
        if launch {
            return self.start(name);
        }
        ok("")
    }

    /// What every box and gate looks like when it starts.
    fn isolated(&self, name: &str) {
        let i = &self.instances[name];
        assert_ne!(
            i.config.get("security.privileged").map(String::as_str),
            Some("true")
        );
        let net = |n: &BTreeMap<String, String>| &self.networks[&n["network"]];
        let acl = |c: &BTreeMap<String, String>| &self.acls[&c["security.acls"]];
        let nics: Vec<_> = i.devices.values().filter(|d| d["type"] == "nic").collect();
        for d in i.devices.values().filter(|d| d["type"] == "proxy") {
            assert!(
                d["listen"].starts_with("tcp:127.0.0.1:"),
                "published beyond loopback: {d:?}"
            );
        }
        if i.config.contains_key("user.recur.sandbox") {
            assert_eq!(nics.len(), 1, "{name} is on one network only");
            let n = net(nics[0]);
            assert_eq!(n["ipv4.nat"], "false");
            assert_eq!(n["ipv6.address"], "none");
            assert_eq!(
                n["raw.dnsmasq"], "port=0\ndhcp-option=3",
                "no DNS, no route"
            );
            // Its gate's proxy port and the gate's way in, from one address to the other.
            let subnet = n["ipv4.address"].trim_end_matches(".1/24");
            for r in acl(n).1.values().flatten() {
                assert_eq!((&*r["action"], &*r["protocol"]), ("allow", "tcp"), "{r:?}");
                let one =
                    |k: &str| r[k].starts_with(&format!("{subnet}.")) && !r[k].contains(['/', ',']);
                assert!(one("source") && one("destination"), "{r:?}");
                assert!(["3128", "7391"].contains(&&*r["destination_port"]), "{r:?}");
            }
            assert_eq!(nics[0]["security.ipv4_filtering"], "true");
            assert!(!i.devices.values().any(|d| d["type"] == "proxy"));
        } else if name.ends_with("-gate") {
            assert_eq!(nics.len(), 2);
            let out = net(&i.devices["eth0"]);
            assert_eq!(i.devices["eth0"]["security.port_isolation"], "true");
            let first = &acl(out).1["egress"][0];
            assert!(first["action"] == "reject" && first["destination"].contains("192.168.0.0/16"));
            assert!(acl(net(&i.devices["eth1"])).1["egress"].len() <= 2);
        }
    }

    fn start(&mut self, name: &str) -> Ran {
        let Some(i) = self.instances.get(name) else {
            return no("Instance not found");
        };
        if i.running {
            return no("The instance is already running");
        }
        for d in i.devices.values().filter(|d| d["type"] == "proxy") {
            let port = d["listen"].rsplit(':').next().unwrap().parse().unwrap();
            if self.taken.contains(&port) {
                return no(format!(
                    "Failed to start device \"port\": Error occurred when starting proxy device: Error: Failed to listen on 127.0.0.1:{port}: listen tcp 127.0.0.1:{port}: bind: address already in use"
                ));
            }
        }
        self.isolated(name);
        let i = self.instances.get_mut(name).unwrap();
        i.running = true;
        self.taken.extend(ports(&i.devices));
        if i.up.contains(&"box") {
            until(&i.dir, 300);
        }
        ok("")
    }

    fn exec(&mut self, args: &[&str], stdin: Option<Stdin<'_>>) -> Ran {
        let name = args[2];
        let Some(i) = self.instances.get_mut(name) else {
            return no("Instance not found");
        };
        if !i.running {
            return no("Instance is not running");
        }
        let root = !args.contains(&"--user");
        let stdin = stdin.expect("a script");
        let script = String::from_utf8_lossy(stdin.head).into_owned();
        let input: Vec<u8> = match stdin.then {
            Then::Bytes(b) => b.to_vec(),
            Then::File(p) => std::fs::read(p).unwrap(),
        };
        if script.contains("npm install -g") {
            assert!(
                root && i.devices["eth0"]["network"].starts_with("ro-"),
                "a build reaches the internet"
            );
            i.up.push("build");
            return ok("");
        }
        if script.contains("recur-box.service") {
            assert!(root);
            assert_eq!(input, include_bytes!("../../image/box.sh"));
            if !i.up.contains(&"box") {
                i.up.push("box");
            }
            until(&i.dir, 300);
            return ok("");
        }
        if script.contains("recur-gate.service") {
            assert!(root && script.contains("box='10."), "{script}");
            if !i.up.contains(&"gate") {
                i.up.push("gate");
            }
            std::fs::create_dir_all(i.dir.join("gate")).unwrap();
            return ok("");
        }
        let d = i.dir.display().to_string();
        let mut script = script;
        // In one pass: the temp dir may itself be under one of these.
        for at in ["/run/recur/", "/gate/", "/tmp/", "/opt/"] {
            script = script.replace(at, &format!("\0{at}"));
            std::fs::create_dir_all(format!("{d}{at}")).unwrap();
        }
        let script = script.replace('\0', &d);
        let home = match root {
            true => i.dir.join("root"),
            false => i.dir.join("home/recur"),
        };
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(script)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &home)
            .current_dir(&home)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        for (k, v) in &i.config {
            if let Some(k) = k.strip_prefix("environment.") {
                cmd.env(k, v);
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

    fn run(&mut self, args: &[&str], stdin: Option<Stdin<'_>>, dir: &Path) -> Ran {
        let line = args.join(" ");
        if let Some(i) = self
            .faults
            .iter()
            .position(|(p, _)| line.starts_with(p.as_str()))
        {
            let (_, said) = self.faults.remove(i).unwrap();
            return no(said);
        }
        self.log.push(line);
        let used_by = |w: &World, net: &str| {
            w.instances.values().any(|i| {
                i.devices
                    .values()
                    .any(|d| d.get("network").map(String::as_str) == Some(net))
            })
        };
        match args {
            ["query", path] => self.query(path),
            ["network", "acl", "create", name, rest @ ..] => {
                if self.acls.contains_key(*name) {
                    return no("The network ACL already exists");
                }
                self.acls.insert(
                    (*name).into(),
                    (pairs(rest.iter().copied()), BTreeMap::new()),
                );
                ok("")
            }
            [
                "network",
                "acl",
                "rule",
                "add",
                name,
                way @ ("egress" | "ingress"),
                rule @ ..,
            ] => match self.acls.get_mut(*name) {
                Some((_, r)) => {
                    r.entry((*way).to_owned())
                        .or_default()
                        .push(pairs(rule.iter().copied()));
                    ok("")
                }
                None => no("Network ACL not found"),
            },
            ["network", "acl", "list", "-f", "json"] => ok(json!(
                self.acls
                    .iter()
                    .map(
                        |(n, (c, r))| json!({ "name": n, "config": c, "egress": way(r, "egress") })
                    )
                    .collect::<Vec<_>>()
            )
            .to_string()),
            ["network", "acl", "delete", name] => {
                let used = self
                    .networks
                    .values()
                    .any(|c| c.get("security.acls").map(String::as_str) == Some(*name));
                if used {
                    return no("Cannot delete an ACL that is in use");
                }
                match self.acls.remove(*name) {
                    Some(_) => ok(""),
                    None => no("Network ACL not found"),
                }
            }
            ["network", "create", name, rest @ ..] => {
                if self.networks.contains_key(*name) {
                    return no(format!("Network {name:?} already exists"));
                }
                assert!(name.len() <= 15, "a bridge's name is 15 at most: {name}");
                let mut c = pairs(rest.iter().copied());
                if let Some(acl) = c.get("security.acls")
                    && !self.acls.contains_key(acl)
                {
                    return no("Failed loading network ACL: Network ACL not found");
                }
                if c.get("ipv4.address").map(String::as_str) == Some("auto") {
                    self.next += 1;
                    c.insert("ipv4.address".into(), format!("10.{}.0.1/24", self.next));
                }
                self.networks.insert((*name).into(), c);
                ok("")
            }
            ["network", "list", "-f", "json"] => ok(json!(
                self.networks
                    .iter()
                    .map(|(n, c)| json!({ "name": n, "config": c, "managed": true }))
                    .collect::<Vec<_>>()
            )
            .to_string()),
            ["network", "delete", name] => {
                if used_by(self, name) {
                    return no("The network is currently in use");
                }
                match self.networks.remove(*name) {
                    Some(_) => ok(""),
                    None => no("Network not found"),
                }
            }
            ["init", ..] => self.create(args, dir, false),
            ["launch", ..] => self.create(args, dir, true),
            ["start", name] => self.start(name),
            ["stop", name, ..] => match self.instances.get_mut(*name) {
                None => no("Instance not found"),
                Some(i) if !i.running => no("The instance is already stopped"),
                Some(i) => {
                    i.running = false;
                    for p in ports(&i.devices) {
                        self.taken.remove(&p);
                    }
                    ok("")
                }
            },
            ["delete", "-f", name] => match self.instances.remove(*name) {
                Some(i) => {
                    for p in ports(&i.devices).filter(|_| i.running) {
                        self.taken.remove(&p);
                    }
                    ok("")
                }
                None => no(format!(
                    "Failed checking instance exists \"local:{name}\": Instance not found"
                )),
            },
            ["list", "-f", "json", filter] => {
                let (k, v) = filter.split_once('=').unwrap();
                let all: Vec<Value> = self
                    .instances
                    .iter()
                    .filter(|(_, i)| i.config.get(k).map(String::as_str) == Some(v))
                    .filter_map(|(n, _)| self.instance_json(n))
                    .collect();
                ok(json!(all).to_string())
            }
            ["config", "device", "add", name, dev, kind, rest @ ..] => {
                let running = match self.instances.get(*name) {
                    None => return no("Instance not found"),
                    Some(i) if i.devices.contains_key(*dev) => {
                        return no("The device already exists");
                    }
                    Some(i) => i.running,
                };
                let mut d = pairs(rest.iter().copied());
                d.insert("type".into(), (*kind).into());
                if *kind == "proxy" && running {
                    let port = d["listen"].rsplit(':').next().unwrap().parse().unwrap();
                    if !self.taken.insert(port) {
                        return no(format!(
                            "Failed to start device \"{dev}\": Error occurred when starting proxy device: Error: Failed to listen on 127.0.0.1:{port}: listen tcp 127.0.0.1:{port}: bind: address already in use"
                        ));
                    }
                }
                let i = self.instances.get_mut(*name).unwrap();
                i.devices.insert((*dev).into(), d);
                ok("")
            }
            ["config", "device", "remove", name, dev] => {
                let Some(i) = self.instances.get_mut(*name) else {
                    return no("Instance not found");
                };
                match i.devices.remove(*dev) {
                    Some(d) => {
                        if let Some(l) = d.get("listen") {
                            let port: u16 = l.rsplit(':').next().unwrap().parse().unwrap();
                            self.taken.remove(&port);
                        }
                        ok("")
                    }
                    None => no("Device doesn't exist"),
                }
            }
            ["exec", ..] => self.exec(args, stdin),
            [
                "publish",
                name,
                "--alias",
                alias,
                "--compression",
                "none",
                "-q",
                props @ ..,
            ] => {
                let Some(i) = self.instances.get(*name) else {
                    return no("Instance not found");
                };
                if i.running {
                    return no("The instance is running, please stop it first.");
                }
                if self.image_of(alias).is_some() {
                    return no("Alias already exists");
                }
                let vm = i.vm;
                self.next += 1;
                let fp = format!("{:064x}", self.next);
                let properties = pairs(props.iter().copied());
                let alias = (*alias).to_owned();
                self.images.insert(
                    fp,
                    Image {
                        alias,
                        properties,
                        vm,
                    },
                );
                ok("")
            }
            ["image", "list", "-f", "json"] => ok(json!(
                self.images
                    .iter()
                    .map(|(fp, i)| json!({
                        "fingerprint": fp,
                        "aliases": [{ "name": i.alias, "description": "" }],
                        "properties": i.properties,
                        "type": if i.vm { "virtual-machine" } else { "container" },
                    }))
                    .collect::<Vec<_>>()
            )
            .to_string()),
            ["image", "delete", which] => {
                let fp = self.image_of(which).map(|(fp, _)| fp.clone());
                match fp {
                    Some(fp) => {
                        self.images.remove(&fp);
                        ok("")
                    }
                    None => no(format!("Image {which:?} not found")),
                }
            }
            _ => panic!(
                "the fake does not know: incus {line}",
                line = args.join(" ")
            ),
        }
    }
}

fn way(rules: &BTreeMap<String, Vec<BTreeMap<String, String>>>, way: &str) -> Value {
    json!(rules.get(way).cloned().unwrap_or_default())
}

fn ports(devices: &BTreeMap<String, BTreeMap<String, String>>) -> impl Iterator<Item = u16> {
    let listen = devices.values().filter_map(|d| d.get("listen"));
    let ports: Vec<u16> = listen
        .filter_map(|l| l.rsplit(':').next()?.parse().ok())
        .collect();
    ports.into_iter()
}

/// What box.sh does when it starts.
fn until(dir: &Path, secs: u64) {
    let t = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + secs;
    std::fs::create_dir_all(dir.join("run/recur")).unwrap();
    std::fs::write(dir.join("run/recur/until"), format!("{t}\n")).unwrap();
}

#[async_trait]
impl Server for Fake {
    async fn incus(
        &self,
        args: &[&str],
        stdin: Option<Stdin<'_>>,
        _limit: Duration,
    ) -> Result<Ran> {
        Ok(self.world.lock().run(args, stdin, self.dir.path()))
    }

    fn address(&self, port: u16) -> Result<String> {
        Ok(format!("ssh://me@fake?port={port}"))
    }

    fn name(&self) -> String {
        "me@fake".into()
    }
}
