//! `container` 1.7.1 in this process, from its command reference and the Codable types of its
//! source: options are parsed as it parses them (one it lacks is an error), what `inspect` and
//! `list --format json` print has its shape, a host-only network and a NAT one are told apart, and
//! an address is another at each start (apple/container#1740). What would run in a container runs
//! in a shell here, in folders that stand for its volumes and its root, with `nft` and `chown`
//! stubbed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::docker::{Stdin, Then};
use crate::driver::Result;

type Ran = (String, String, i32);
/// Options with their values, and the words after them.
type Parsed<'a> = (Vec<(&'a str, &'a str)>, Vec<&'a str>);

pub struct Fake {
    pub state: Mutex<State>,
    dir: tempfile::TempDir,
}

pub struct State {
    pub installed: bool,
    pub service: bool,
    /// `sw_vers -productVersion`, `uname -m` and the chip.
    pub mac: [&'static str; 3],
    pub version: &'static str,
    /// By name: whether it has what a box runs.
    pub images: BTreeMap<String, bool>,
    pub networks: BTreeMap<String, Value>,
    pub volumes: BTreeMap<String, Value>,
    pub containers: BTreeMap<String, Container>,
    /// Loopback ports something else of the Mac listens on.
    pub taken: BTreeSet<u16>,
    /// What `scutil --dns` lists.
    pub resolvers: Vec<&'static str>,
    /// Whether the name server `container` gives its VMs answers.
    pub vm_dns: bool,
    /// Whether Apple's helper may reach containers, which published ports need.
    pub forwards: bool,
    /// Every `container` command, its words joined.
    pub calls: Vec<String>,
    serial: u32,
}

pub struct Container {
    pub config: Value,
    pub running: bool,
    /// Network and address, while it runs.
    pub addresses: Vec<(String, String)>,
}

const VALUES: &[&str] = &[
    "-e",
    "--env",
    "--env-file",
    "--gid",
    "-u",
    "--user",
    "--uid",
    "--ulimit",
    "-w",
    "--workdir",
    "--cwd",
    "-c",
    "--cpus",
    "-m",
    "--memory",
    "-a",
    "--arch",
    "--cap-add",
    "--cap-drop",
    "--cidfile",
    "--dns",
    "--dns-domain",
    "--dns-option",
    "--dns-search",
    "--entrypoint",
    "--init-image",
    "-k",
    "--kernel",
    "--kernel-arg",
    "-l",
    "--label",
    "--masked-path",
    "--mount",
    "--name",
    "--network",
    "--os",
    "-p",
    "--publish",
    "--platform",
    "--publish-socket",
    "--read-only-path",
    "--runtime",
    "--shm-size",
    "--tmpfs",
    "-v",
    "--volume",
    "--scheme",
    "--progress",
    "--max-concurrent-downloads",
];
const SWITCHES: &[&str] = &[
    "-i",
    "--interactive",
    "-t",
    "--tty",
    "-d",
    "--detach",
    "--init",
    "--no-dns",
    "--read-only",
    "--rm",
    "--remove",
    "--rosetta",
    "--ssh",
    "--virtualization",
];

fn error(kind: &str, message: &str) -> Ran {
    (String::new(), format!("Error: {kind}: \"{message}\""), 1)
}

fn unknown(option: &str) -> Ran {
    (
        String::new(),
        format!("Error: Unknown option '{option}'\nUsage: container"),
        64,
    )
}

fn ok(out: impl Into<String>) -> Ran {
    (out.into(), String::new(), 0)
}

fn pretty(v: &Value) -> Ran {
    ok(serde_json::to_string_pretty(v).unwrap())
}

/// Options and the words after them, as ArgumentParser reads `args` for a command whose options
/// are `values` and `switches`.
fn parse<'a>(
    args: &[&'a str],
    values: &[&str],
    switches: &[&str],
) -> std::result::Result<Parsed<'a>, Ran> {
    let (mut opts, mut rest) = (Vec::new(), Vec::new());
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if !rest.is_empty() || !a.starts_with('-') {
            rest.push(a);
        } else if values.contains(&a) {
            i += 1;
            let v = args.get(i).ok_or_else(|| unknown(a))?;
            opts.push((a, *v));
        } else if switches.contains(&a) {
            opts.push((a, ""));
        } else {
            return Err(unknown(a));
        }
        i += 1;
    }
    Ok((opts, rest))
}

fn all<'a>(opts: &[(&str, &'a str)], names: &[&str]) -> Vec<&'a str> {
    opts.iter()
        .filter(|(k, _)| names.contains(k))
        .map(|(_, v)| *v)
        .collect()
}

fn has(opts: &[(&str, &str)], names: &[&str]) -> bool {
    opts.iter().any(|(k, _)| names.contains(k))
}

/// `ResourceLabels`: Docker's or OCI's form of a key.
fn labels(given: &[&str]) -> std::result::Result<Value, Ran> {
    let mut out = serde_json::Map::new();
    for l in given {
        let (k, v) = l.split_once('=').unwrap_or((l, ""));
        let part = |p: &str| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && !p.starts_with('-')
                && !p.ends_with('-')
        };
        if k.len() > 128 || !k.split('.').all(part) {
            return Err(error("invalidArgument", &format!("invalid label key {k}")));
        }
        out.insert(k.into(), v.into());
    }
    Ok(Value::Object(out))
}

impl Fake {
    pub fn new() -> std::sync::Arc<Self> {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for (name, text) in [
            ("nft", "cat >> \"$FAKE_ROOT/nft\"\n"),
            ("chown", "exit 0\n"),
            (
                "id",
                "grep -q '^recur:' \"$FAKE_ROOT/etc/passwd\" && echo 1000\n",
            ),
        ] {
            let path = bin.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{text}")).unwrap();
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
        }
        let fake = std::sync::Arc::new(Self {
            state: Mutex::new(State {
                installed: true,
                service: true,
                mac: ["26.3.1", "arm64", "Apple M2 Pro"],
                version: "1.7.1",
                images: BTreeMap::new(),
                networks: BTreeMap::from([(
                    "default".to_owned(),
                    json!({ "id": "default", "configuration": { "name": "default", "mode": "nat", "labels": { "com.apple.container.resource.role": "builtin" }, "plugin": "container-network-vmnet", "options": {}, "creationDate": "2026-12-03T00:00:00Z" }, "status": { "ipv4Gateway": "192.168.64.1", "ipv4Subnet": "192.168.64.0/24" } }),
                )]),
                volumes: BTreeMap::new(),
                containers: BTreeMap::new(),
                taken: BTreeSet::new(),
                resolvers: vec!["2600:4040:3044:ef00::1", "192.168.1.1"],
                vm_dns: false,
                forwards: true,
                calls: Vec::new(),
                serial: 0,
            }),
            dir,
        });
        // Pulled by `run` where it is not there.
        fake.add_image("alpine:3.22", false);
        fake
    }

    pub fn driver(self: &std::sync::Arc<Self>, manager: &str) -> super::Apple {
        super::Apple::with(super::Host::Fake(self.clone()), manager).unwrap()
    }

    /// What stands for the root of a container, or of an image.
    pub fn root(&self, what: &str) -> PathBuf {
        self.dir.path().join("roots").join(what)
    }

    pub fn volume(&self, name: &str) -> PathBuf {
        self.dir.path().join("volumes").join(name)
    }

    /// An image there is, `fit` when it has what a box runs.
    pub fn add_image(&self, name: &str, fit: bool) {
        let root = self.root(name);
        std::fs::create_dir_all(root.join("home/recur")).unwrap();
        std::fs::create_dir_all(root.join("etc")).unwrap();
        std::fs::write(root.join("home/recur/.profile"), "# recur\n").unwrap();
        if fit {
            std::fs::write(
                root.join("etc/passwd"),
                "recur:x:1000:1000::/home/recur:/bin/bash\n",
            )
            .unwrap();
            std::fs::create_dir_all(root.join("opt/recur")).unwrap();
            std::fs::write(root.join("opt/recur/fence.sh"), "").unwrap();
            let host = root.join("opt/recur/recur-host");
            std::fs::write(&host, "").unwrap();
            std::fs::set_permissions(&host, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
        } else {
            std::fs::write(root.join("etc/passwd"), "").unwrap();
        }
        self.state.lock().images.insert(name.to_owned(), fit);
    }

    pub async fn run(&self, program: &str, args: &[&str], stdin: Option<Stdin<'_>>) -> Result<Ran> {
        let mut input = Vec::new();
        if let Some(s) = stdin {
            input.extend_from_slice(s.head);
            match s.then {
                Then::Bytes(b) => input.extend_from_slice(b),
                Then::File(p) => input.extend(std::fs::read(p).unwrap()),
            }
        }
        let ran = match program {
            "/bin/sh" => self.shell(args, &input).await,
            _ => {
                let (installed, service) = {
                    let mut st = self.state.lock();
                    st.calls.push(args.join(" "));
                    (st.installed, st.service)
                };
                if !installed {
                    return Ok((
                        String::new(),
                        "sh: container: command not found".into(),
                        127,
                    ));
                }
                if !service && args.first() != Some(&"system") {
                    return Ok((
                        String::new(),
                        "Error: interrupted: \"XPC connection error: Connection invalid\"\nEnsure container system service has been started with `container system start`.".into(),
                        1,
                    ));
                }
                self.container(args, &input).await
            }
        };
        Ok(ran)
    }

    async fn shell(&self, args: &[&str], input: &[u8]) -> Ran {
        let script = args.get(1).copied().unwrap_or_default();
        if script.contains("sw_vers") {
            let st = self.state.lock();
            return ok(st.mac.join("\n"));
        }
        if script.contains("scutil --dns") {
            return ok(self.state.lock().resolvers.join("\n"));
        }
        if script.contains("container build") {
            if !self.state.lock().service {
                return error("interrupted", "XPC connection error: Connection invalid");
            }
            // 1.7.1's `build -q` never ends; without a name server of its own the builder resolves
            // nothing here.
            if script.contains(" -q") {
                return error(
                    "unsupported",
                    "the fake does not wait for `build -q`, which never ends",
                );
            }
            let dns = args.get(4).copied().unwrap_or_default();
            if !script.contains(r#"--dns "$2""#) || dns.parse::<std::net::Ipv4Addr>().is_err() {
                return (
                    String::new(),
                    "E: Temporary failure resolving 'deb.debian.org'".into(),
                    1,
                );
            }
            let tar = self.dir.path().join("context.tar");
            std::fs::write(&tar, input).unwrap();
            let listed = std::process::Command::new("tar")
                .arg("-tf")
                .arg(&tar)
                .output()
                .unwrap();
            let listed = String::from_utf8_lossy(&listed.stdout);
            for f in [
                "Dockerfile",
                "fence.sh",
                "box.sh",
                "gate.mjs",
                "host.tar.gz",
            ] {
                if !listed.lines().any(|l| l.trim_start_matches("./") == f) {
                    return error("internalError", &format!("{f} is not in the context"));
                }
            }
            self.add_image(args[3], true);
            return ok("");
        }
        error("unsupported", "the fake runs no other script")
    }

    async fn container(&self, args: &[&str], input: &[u8]) -> Ran {
        let (cmd, rest) = args.split_first().map_or(("", &[][..]), |(c, r)| (*c, r));
        match cmd {
            "system" => self.system(rest),
            "image" => self.image(rest),
            "network" => self.network(rest),
            "volume" => self.volume_cmd(rest),
            "create" => self.create(rest),
            "run" if rest.contains(&"-d") => match self.create(rest) {
                (id, _, 0) => self.start(&[id.trim()]),
                failed => failed,
            },
            "run" => self.run_once(rest).await,
            "start" => self.start(rest),
            "stop" => self.stop(rest),
            "delete" | "rm" => self.delete(rest),
            "inspect" => self.inspect(rest),
            "list" | "ls" => self.list(rest),
            "exec" => self.exec(rest, input).await,
            c => error("invalidArgument", &format!("no command {c}")),
        }
    }

    fn system(&self, args: &[&str]) -> Ran {
        let st = self.state.lock();
        let client = json!({ "appName": "container", "version": st.version, "buildType": "release", "commit": "abc1234" });
        match args {
            ["version", "--format", "json"] => {
                let mut all = vec![client];
                if st.service {
                    all.push(json!({ "appName": "container-apiserver", "version": format!("container-apiserver version {}", st.version), "buildType": "release", "commit": "abc1234" }));
                }
                pretty(&json!(all))
            }
            ["status", "--format", "json"] if st.service => pretty(&json!({
                "status": "running",
                "client": client,
                "host": { "architecture": st.mac[1], "operatingSystem": format!("Version {} (Build 25D2128)", st.mac[0]), "cpus": 12 },
            })),
            ["status", "--format", "json"] => {
                let (out, _, _) = pretty(&json!({ "status": "not running" }));
                (out, String::new(), 1)
            }
            _ => unknown(args.first().copied().unwrap_or_default()),
        }
    }

    fn image(&self, args: &[&str]) -> Ran {
        let mut st = self.state.lock();
        let resource = |name: &str| json!({ "id": format!("sha256:{name}"), "configuration": { "name": name, "creationDate": "2026-12-03T00:00:00Z" }, "variants": [] });
        match args {
            ["list", "--format", "json"] => pretty(&json!(
                st.images.keys().map(|n| resource(n)).collect::<Vec<_>>()
            )),
            ["inspect", name] if st.images.contains_key(*name) => pretty(&json!([resource(name)])),
            ["inspect", name] => error("notFound", &format!("image not found: {name}")),
            ["delete", name] => {
                let used = st
                    .containers
                    .values()
                    .any(|c| c.config["image"]["reference"] == *name);
                if used {
                    return error(
                        "invalidState",
                        &format!("image {name} is in use by a container"),
                    );
                }
                st.images.remove(*name);
                ok(*name)
            }
            _ => unknown(args.first().copied().unwrap_or_default()),
        }
    }

    fn network(&self, args: &[&str]) -> Ran {
        let mut st = self.state.lock();
        match args.split_first() {
            Some((&"create", rest)) => {
                let (opts, names) = match parse(
                    rest,
                    &["--label", "--option", "--plugin", "--subnet", "--subnet-v6"],
                    &["--internal"],
                ) {
                    Ok(p) => p,
                    Err(e) => return e,
                };
                let [name] = names[..] else {
                    return unknown("");
                };
                if st.networks.contains_key(name) {
                    return error("exists", &format!("network {name} already exists"));
                }
                let labels = match labels(&all(&opts, &["--label"])) {
                    Ok(l) => l,
                    Err(e) => return e,
                };
                let mode = if has(&opts, &["--internal"]) {
                    "hostOnly"
                } else {
                    "nat"
                };
                let n = 64 + st.networks.len();
                st.networks.insert(
                    name.into(),
                    json!({ "id": name, "configuration": { "name": name, "mode": mode, "labels": labels, "plugin": "container-network-vmnet", "options": {}, "creationDate": "2026-12-03T00:00:00Z" }, "status": { "ipv4Gateway": format!("192.168.{n}.1"), "ipv4Subnet": format!("192.168.{n}.0/24") } }),
                );
                ok(name)
            }
            Some((&"inspect", [name])) => match st.networks.get(*name) {
                Some(n) => pretty(&json!([n])),
                None => error("notFound", &format!("network not found: {name}")),
            },
            Some((&"delete", [name])) => {
                let on = |c: &Container| {
                    c.config["networks"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|n| n["network"] == *name)
                };
                if let Some((id, _)) = st.containers.iter().find(|(_, c)| on(c)) {
                    return error(
                        "invalidState",
                        &format!("cannot delete network {name}: in use by container {id}"),
                    );
                }
                match st.networks.remove(*name) {
                    Some(_) => ok(*name),
                    None => error("notFound", &format!("network not found: {name}")),
                }
            }
            _ => unknown(args.first().copied().unwrap_or_default()),
        }
    }

    fn volume_cmd(&self, args: &[&str]) -> Ran {
        let mut st = self.state.lock();
        match args.split_first() {
            Some((&"create", rest)) => {
                let (opts, names) = match parse(rest, &["--label", "--opt", "-s"], &[]) {
                    Ok(p) => p,
                    Err(e) => return e,
                };
                let [name] = names[..] else {
                    return unknown("");
                };
                if st.volumes.contains_key(name) {
                    return error("exists", &format!("volume {name} already exists"));
                }
                let labels = match labels(&all(&opts, &["--label"])) {
                    Ok(l) => l,
                    Err(e) => return e,
                };
                std::fs::create_dir_all(self.volume(name)).unwrap();
                st.volumes.insert(
                    name.into(),
                    json!({ "id": name, "configuration": { "name": name, "labels": labels, "driver": "local", "format": "ext4", "options": {}, "sizeInBytes": 549755813888u64, "creationDate": "2026-12-03T00:00:00Z" } }),
                );
                ok(name)
            }
            Some((&"inspect", [name])) => match st.volumes.get(*name) {
                Some(v) => pretty(&json!([v])),
                None => error("notFound", &format!("volume not found: {name}")),
            },
            Some((&"list", ["--format", "json"])) => {
                pretty(&json!(st.volumes.values().collect::<Vec<_>>()))
            }
            Some((&"delete", [name])) => {
                let used = st.containers.values().any(|c| {
                    c.config["mounts"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|m| m["source"] == *name)
                });
                if used {
                    return error("invalidState", &format!("volume {name} is in use"));
                }
                match st.volumes.remove(*name) {
                    Some(_) => {
                        let _ = std::fs::remove_dir_all(self.volume(name));
                        ok(*name)
                    }
                    None => error("notFound", &format!("volume not found: {name}")),
                }
            }
            _ => unknown(args.first().copied().unwrap_or_default()),
        }
    }

    /// The configuration `create` and `run` make of their options, as `inspect` shows it.
    fn configure(
        &self,
        st: &State,
        args: &[&str],
    ) -> std::result::Result<(Value, Vec<String>), Ran> {
        let (opts, rest) = parse(args, VALUES, SWITCHES)?;
        let Some((image, command)) = rest.split_first() else {
            return Err(unknown(""));
        };
        if !st.images.contains_key(*image) {
            return Err(error("notFound", &format!("image not found: {image}")));
        }
        let name = all(&opts, &["--name"]).pop().unwrap_or("generated");
        let valid = name.len() <= 63
            && name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b));
        if !valid {
            return Err(error(
                "invalidArgument",
                &format!("invalid container name {name}"),
            ));
        }
        let mut mounts = Vec::new();
        for v in all(&opts, &["-v", "--volume"]) {
            let mut parts = v.split(':');
            let (source, target) = (parts.next().unwrap(), parts.next().unwrap_or_default());
            if !st.volumes.contains_key(source) {
                return Err(error("notFound", &format!("volume not found: {source}")));
            }
            mounts.push(json!({ "source": source, "destination": target, "readonly": parts.next() == Some("ro") }));
        }
        let mut networks = Vec::new();
        for n in all(&opts, &["--network"]) {
            if n != "none" && !st.networks.contains_key(n) {
                return Err(error("notFound", &format!("network not found: {n}")));
            }
            if n != "none" {
                networks.push(json!({ "network": n }));
            }
        }
        let mut published = Vec::new();
        for p in all(&opts, &["-p", "--publish"]) {
            let parts: Vec<&str> = p.split(':').collect();
            let [address, host, inside] = parts[..] else {
                return Err(error(
                    "invalidArgument",
                    &format!("invalid publish spec {p}"),
                ));
            };
            let (Ok(host), Ok(inside)) = (host.parse::<u16>(), inside.parse::<u16>()) else {
                return Err(error(
                    "invalidArgument",
                    &format!("invalid publish spec {p}"),
                ));
            };
            published.push(json!({ "hostAddress": address, "hostPort": host, "containerPort": inside, "proto": "tcp", "count": 1 }));
        }
        let memory = all(&opts, &["-m", "--memory"]).pop().unwrap_or("1024M");
        let Some(mib) = memory.strip_suffix('M').and_then(|m| m.parse::<u64>().ok()) else {
            return Err(error(
                "invalidArgument",
                &format!("invalid memory {memory}"),
            ));
        };
        let cpus = all(&opts, &["-c", "--cpus"]).pop().unwrap_or("4");
        let Ok(cpus) = cpus.parse::<u32>() else {
            return Err(error("invalidArgument", &format!("invalid cpus {cpus}")));
        };
        let config = json!({
            "id": name,
            "image": { "reference": image },
            "mounts": mounts,
            "publishedPorts": published,
            "labels": labels(&all(&opts, &["-l", "--label"]))?,
            "networks": networks,
            "dns": if has(&opts, &["--no-dns"]) { Value::Null } else { json!({ "nameservers": all(&opts, &["--dns"]) }) },
            "initProcess": {
                "executable": command.first(),
                "arguments": command.get(1..).unwrap_or_default(),
                "environment": all(&opts, &["-e", "--env"]),
                "user": all(&opts, &["-u", "--user"]).pop().unwrap_or("root"),
                // The image's WORKDIR.
                "workingDirectory": all(&opts, &["-w", "--workdir", "--cwd"]).pop().unwrap_or("/home/recur"),
            },
            "resources": { "cpus": cpus, "memoryInBytes": mib << 20 },
            "readOnly": has(&opts, &["--read-only"]),
            "useInit": has(&opts, &["--init"]),
            "capAdd": all(&opts, &["--cap-add"]),
            "capDrop": all(&opts, &["--cap-drop"]),
        });
        Ok((config, command.iter().map(|s| (*s).to_owned()).collect()))
    }

    fn create(&self, args: &[&str]) -> Ran {
        let mut st = self.state.lock();
        let (config, _) = match self.configure(&st, args) {
            Ok(c) => c,
            Err(e) => return e,
        };
        let id = config["id"].as_str().unwrap().to_owned();
        if st.containers.contains_key(&id) {
            return error("exists", &format!("container with id {id} already exists"));
        }
        std::fs::create_dir_all(self.root(&id).join("etc")).unwrap();
        st.containers.insert(
            id.clone(),
            Container {
                config,
                running: false,
                addresses: Vec::new(),
            },
        );
        ok(id)
    }

    /// `run --rm`: the command once, in a shell here, as the driver's helpers run it.
    async fn run_once(&self, args: &[&str]) -> Ran {
        let (config, command) = {
            let st = self.state.lock();
            match self.configure(&st, args) {
                Ok(c) => c,
                Err(e) => return e,
            }
        };
        if !(command.len() == 3 && command[0] == "sh" && command[1] == "-c") {
            return error("unsupported", "the fake runs `sh -c` only");
        }
        let init = &config["initProcess"];
        let (user, dir) = (
            init["user"].as_str().unwrap(),
            init["workingDirectory"].as_str().unwrap(),
        );
        if let Some(e) = denied(&config, user, dir) {
            return e;
        }
        if command[2].starts_with("nslookup") {
            let given = config["dns"]["nameservers"]
                .as_array()
                .is_some_and(|n| !n.is_empty());
            let answers = given || self.state.lock().vm_dns;
            return (String::new(), String::new(), if answers { 0 } else { 2 });
        }
        let image = config["image"]["reference"].as_str().unwrap();
        let mut paths = self.mounts(&config);
        let root = self.root(image);
        for p in ["/home/recur", "/opt/recur"] {
            paths.push((p.into(), root.join(&p[1..])));
        }
        let script = rewrite(&command[2], &paths);
        self.sh(&script, b"", &root, &root).await
    }

    fn mounts(&self, config: &Value) -> Vec<(String, PathBuf)> {
        let mounts = config["mounts"].as_array().unwrap();
        mounts
            .iter()
            .map(|m| {
                let target = m["destination"].as_str().unwrap().to_owned();
                (target, self.volume(m["source"].as_str().unwrap()))
            })
            .collect()
    }

    fn start(&self, args: &[&str]) -> Ran {
        let [id] = args[..] else { return unknown("") };
        let mut st = self.state.lock();
        let State {
            containers,
            taken,
            networks,
            serial,
            ..
        } = &mut *st;
        let Some(c) = containers.get(id) else {
            return error("notFound", &format!("container with ID {id} not found"));
        };
        if c.running {
            return ok(id);
        }
        let init = &c.config["initProcess"];
        let (user, dir) = (
            init["user"].as_str().unwrap(),
            init["workingDirectory"].as_str().unwrap(),
        );
        if let Some(e) = denied(&c.config, user, dir) {
            return e;
        }
        for p in c.config["publishedPorts"].as_array().unwrap() {
            let port = p["hostPort"].as_u64().unwrap() as u16;
            if taken.contains(&port) {
                return error(
                    "internalError",
                    &format!(
                        "failed to start container: bind(descriptor:ptr:bytes:): Address already in use (errno: 48) ({port})"
                    ),
                );
            }
        }
        let mut addresses = Vec::new();
        for n in c.config["networks"].as_array().unwrap() {
            let name = n["network"].as_str().unwrap();
            let subnet = networks[name]["status"]["ipv4Subnet"].as_str().unwrap();
            *serial += 1;
            let ip = subnet.replace(".0/24", &format!(".{}", 1 + *serial % 250));
            addresses.push((name.to_owned(), ip));
        }
        let init = &c.config["initProcess"];
        let fence = init["executable"] == "sh" && init["arguments"][0] == "/opt/recur/fence.sh";
        let root = self.root(id);
        if fence {
            let secs: u64 = init["arguments"][1].as_str().unwrap().parse().unwrap();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            std::fs::create_dir_all(root.join("run/recur")).unwrap();
            std::fs::write(root.join("run/recur/until"), format!("{}\n", now + secs)).unwrap();
            std::fs::write(root.join("run/recur/closed"), "").unwrap();
            std::fs::write(root.join("nft"), "table inet recur\n").unwrap();
            std::fs::write(root.join("etc/hosts"), "127.0.0.1 localhost\n").unwrap();
        }
        let c = containers.get_mut(id).unwrap();
        c.running = true;
        c.addresses = addresses;
        ok(id)
    }

    fn stop(&self, args: &[&str]) -> Ran {
        let (_, ids) = match parse(args, &["-s", "--signal", "-t", "--time"], &["-a", "--all"]) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let mut st = self.state.lock();
        for id in &ids {
            let Some(c) = st.containers.get_mut(*id) else {
                return error("notFound", &format!("container with ID {id} not found"));
            };
            c.running = false;
            c.addresses.clear();
            let _ = std::fs::remove_dir_all(self.root(id).join("run"));
        }
        ok(ids.join("\n"))
    }

    fn delete(&self, args: &[&str]) -> Ran {
        let (opts, ids) = match parse(args, &[], &["-a", "--all", "-f", "--force"]) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let mut st = self.state.lock();
        for id in &ids {
            match st.containers.get(*id) {
                None => return error("notFound", &format!("container with ID {id} not found")),
                Some(c) if c.running && !has(&opts, &["-f", "--force"]) => {
                    return error("invalidState", &format!("container {id} is running"));
                }
                Some(_) => {
                    st.containers.remove(*id);
                    let _ = std::fs::remove_dir_all(self.root(id));
                }
            }
        }
        ok(ids.join("\n"))
    }

    fn managed(id: &str, c: &Container) -> Value {
        let networks: Vec<Value> = c
            .addresses
            .iter()
            .map(|(n, ip)| {
                let gateway = ip.rsplit_once('.').map(|(net, _)| format!("{net}.1")).unwrap();
                json!({ "network": n, "hostname": format!("{id}."), "ipv4Address": format!("{ip}/24"), "ipv4Gateway": gateway })
            })
            .collect();
        let state = if c.running { "running" } else { "stopped" };
        json!({ "id": id, "configuration": c.config, "status": { "state": state, "networks": networks } })
    }

    fn inspect(&self, args: &[&str]) -> Ran {
        let st = self.state.lock();
        let mut found = Vec::new();
        for id in args {
            match st.containers.get(*id) {
                Some(c) => found.push(Self::managed(id, c)),
                None => return error("notFound", &format!("container with ID {id} not found")),
            }
        }
        pretty(&json!(found))
    }

    fn list(&self, args: &[&str]) -> Ran {
        let (opts, _) = match parse(args, &["--format"], &["-a", "--all", "-q", "--quiet"]) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let st = self.state.lock();
        let every = has(&opts, &["-a", "--all"]);
        let shown: Vec<Value> = st
            .containers
            .iter()
            .filter(|(_, c)| every || c.running)
            .map(|(id, c)| Self::managed(id, c))
            .collect();
        pretty(&json!(shown))
    }

    async fn exec(&self, args: &[&str], input: &[u8]) -> Ran {
        let (opts, rest) = match parse(
            args,
            &[
                "-e",
                "--env",
                "--env-file",
                "--gid",
                "-u",
                "--user",
                "--uid",
                "-w",
                "--workdir",
                "--cwd",
            ],
            &["-d", "--detach", "-i", "--interactive", "-t", "--tty"],
        ) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let Some((id, command)) = rest.split_first() else {
            return unknown("");
        };
        let (paths, home) = {
            let st = self.state.lock();
            let Some(c) = st.containers.get(*id) else {
                return error("notFound", &format!("container with ID {id} not found"));
            };
            if !c.running {
                return error("invalidState", "cannot exec: container is not running");
            }
            let init = &c.config["initProcess"];
            let user = all(&opts, &["-u", "--user"])
                .pop()
                .or(init["user"].as_str())
                .unwrap();
            let dir = all(&opts, &["-w", "--workdir", "--cwd"]).pop();
            let dir = dir.or(init["workingDirectory"].as_str()).unwrap();
            if let Some(e) = denied(&c.config, user, dir) {
                return e;
            }
            let mut paths = self.mounts(&c.config);
            let root = self.root(id);
            let home = paths
                .iter()
                .find(|(t, _)| t == "/home/recur")
                .map_or(root.clone(), |(_, p)| p.clone());
            paths.extend([
                ("/run/recur".into(), root.join("run/recur")),
                ("/etc/hosts".into(), root.join("etc/hosts")),
            ]);
            (paths, home)
        };
        let root = self.root(id);
        match command {
            ["/bin/sh", "-c", line] if line.starts_with("exec /bin/sh -c 's=$(dd bs=1 count=") => {
                let n: usize = line["exec /bin/sh -c 's=$(dd bs=1 count=".len()..]
                    .split(' ')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap();
                let script = rewrite(&String::from_utf8_lossy(&input[..n]), &paths);
                let mut stdin = script.into_bytes();
                stdin.extend_from_slice(&input[n..]);
                let line = crate::shell::run_stdin(stdin.len() - (input.len() - n));
                self.sh(&line, &stdin, &home, &root).await
            }
            ["sh", "-c", script] => self.sh(&rewrite(script, &paths), input, &home, &root).await,
            ["cat", path] => {
                self.sh(
                    &rewrite(&format!("cat {path}"), &paths),
                    input,
                    &home,
                    &root,
                )
                .await
            }
            _ => error("unsupported", "the fake runs scripts only"),
        }
    }

    async fn sh(&self, script: &str, input: &[u8], home: &Path, root: &Path) -> Ran {
        let mut child = tokio::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .env_clear()
            .env("HOME", home)
            // The image's WORKDIR.
            .current_dir(home)
            .env("FAKE_ROOT", root)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.dir.path().join("bin").display()),
            )
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut to = child.stdin.take().unwrap();
        let input = input.to_vec();
        let feed = tokio::spawn(async move {
            let _ = tokio::io::AsyncWriteExt::write_all(&mut to, &input).await;
        });
        let out = child.wait_with_output().await.unwrap();
        let _ = feed.await;
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            out.status.code().unwrap_or(-1),
        )
    }
}

/// What vminitd says when a process cannot enter its folder: it changes into it after it dropped
/// the capabilities, and a home folder is its user's alone.
fn denied(config: &Value, user: &str, dir: &str) -> Option<Ran> {
    let caps = |k: &str| config[k].as_array().cloned().unwrap_or_default();
    let dropped = caps("capDrop").iter().any(|c| c == "ALL")
        && !caps("capAdd")
            .iter()
            .any(|c| c == "DAC_OVERRIDE" || c == "ALL");
    let root = user == "root" || user == "0";
    (root && dropped && dir == "/home/recur").then(|| {
        error(
            "internalError",
            &format!("vmexec error: internalError: \"failed to change directory to '{dir}' Error Domain=NSPOSIXErrorDomain Code=13 \"Permission denied\"\""),
        )
    })
}

/// `text` with each of `paths` inside a container where it stands here, longest first, and only
/// where a whole path begins.
fn rewrite(text: &str, paths: &[(String, PathBuf)]) -> String {
    let mut paths: Vec<_> = paths.iter().collect();
    paths.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
    let mut out = String::new();
    let mut rest = text;
    'scan: while !rest.is_empty() {
        for (from, to) in &paths {
            let boundary = |c: char| "/ \n\"';)".contains(c);
            let starts = out.is_empty() || out.ends_with(|c: char| " \n\"'<>=(".contains(c));
            if starts
                && let Some(after) = rest.strip_prefix(from.as_str())
                && after.chars().next().is_none_or(boundary)
            {
                out.push_str(&to.display().to_string());
                rest = after;
                continue 'scan;
            }
        }
        let c = rest.chars().next().unwrap();
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}
