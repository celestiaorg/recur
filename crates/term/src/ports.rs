use std::collections::{BTreeMap, HashMap};
use std::process::Command;
use std::time::Duration;

use nix::unistd::{Pid, getsid};

use crate::cwd::ended_within;

/// A port that a session's processes listen on, where loopback reaches it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listener {
    pub port: u16,
    /// The program that listens.
    pub process: String,
    /// The session it runs in.
    pub session: String,
}

/// What the processes of `sessions` (id and shell) listen on, by port.
pub(crate) fn listeners(sessions: &[(String, i32)]) -> Vec<Listener> {
    if sessions.is_empty() {
        return Vec::new();
    }
    let members = members(sessions);
    let mut found = BTreeMap::new();
    for (pid, process, port) in listening(&members) {
        if let Some(session) = members.get(&pid) {
            found.entry(port).or_insert_with(|| Listener {
                port,
                process,
                session: session.clone(),
            });
        }
    }
    found.into_values().collect()
}

/// The processes of each shell: its login session's, and whatever those started, by id.
fn members(sessions: &[(String, i32)]) -> HashMap<i32, String> {
    let mut members: HashMap<i32, String> =
        sessions.iter().map(|(s, pid)| (*pid, s.clone())).collect();
    let mut ps = Command::new("ps");
    ps.args(["-axo", "pid=,ppid="]);
    let Some((_, out)) = ended_within(&mut ps, Duration::from_secs(2)) else {
        return members;
    };
    let out = String::from_utf8_lossy(&out).into_owned();
    let all: Vec<(i32, i32)> = out
        .lines()
        .filter_map(|l| {
            let mut words = l.split_whitespace().map(str::parse);
            Some((words.next()?.ok()?, words.next()?.ok()?))
        })
        .collect();
    for (pid, _) in &all {
        let leader = getsid(Some(Pid::from_raw(*pid))).map_or(0, Pid::as_raw);
        if let Some(s) = members.get(&leader).filter(|_| leader > 1).cloned() {
            members.entry(*pid).or_insert(s);
        }
    }
    loop {
        let before = members.len();
        for (pid, parent) in &all {
            if let Some(s) = members.get(parent).cloned() {
                members.entry(*pid).or_insert(s);
            }
        }
        if members.len() == before {
            return members;
        }
    }
}

/// Whether `127.0.0.1` or `::1` reaches what listens on `host`.
#[cfg(any(target_os = "macos", test))]
fn on_loopback(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']);
    host == "*"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
}

/// The pid, program and port of each listening socket.
#[cfg(target_os = "macos")]
fn listening(members: &HashMap<i32, String>) -> Vec<(i32, String, u16)> {
    let pids: Vec<String> = members.keys().map(i32::to_string).collect();
    let mut lsof = Command::new("/usr/sbin/lsof");
    lsof.args(["-nP", "-w", "-a", "-iTCP", "-sTCP:LISTEN", "-Fpcn", "-p"]);
    lsof.arg(pids.join(","));
    // It fails when one of the processes has none.
    match ended_within(&mut lsof, Duration::from_secs(3)) {
        Some((_, out)) => read_lsof(&String::from_utf8_lossy(&out)),
        None => Vec::new(),
    }
}

#[cfg(any(target_os = "macos", test))]
fn read_lsof(out: &str) -> Vec<(i32, String, u16)> {
    let (mut pid, mut process) = (0, String::new());
    let mut found = Vec::new();
    for l in out.lines() {
        let (kind, rest) = l.split_at(l.len().min(1));
        match kind {
            "p" => pid = rest.parse().unwrap_or(0),
            "c" => rest.clone_into(&mut process),
            "n" => {
                if let Some((host, port)) = rest.rsplit_once(':')
                    && let Ok(port) = port.parse()
                    && on_loopback(host)
                {
                    found.push((pid, process.clone(), port));
                }
            }
            _ => {}
        }
    }
    found
}

#[cfg(target_os = "linux")]
fn listening(members: &HashMap<i32, String>) -> Vec<(i32, String, u16)> {
    let mut inodes = HashMap::new();
    for file in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let table = std::fs::read_to_string(file).unwrap_or_default();
        inodes.extend(table.lines().filter_map(read_tcp));
    }
    let mut found = Vec::new();
    for pid in members.keys() {
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(to) = std::fs::read_link(fd.path()) else {
                continue;
            };
            let to = to.to_string_lossy();
            let inode = to
                .strip_prefix("socket:[")
                .and_then(|s| s.strip_suffix(']'));
            if let Some(port) = inode.and_then(|i| inodes.get(i)) {
                let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"));
                let comm = comm.unwrap_or_default().trim().to_owned();
                found.push((*pid, comm, *port));
            }
        }
    }
    found
}

/// The inode and port of a listening socket that loopback reaches, of a `/proc/net/tcp` line.
#[cfg(any(target_os = "linux", test))]
fn read_tcp(line: &str) -> Option<(String, u16)> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let (host, port) = words.get(1)?.rsplit_once(':')?;
    let any = host.bytes().all(|b| b == b'0');
    let v4 = host.len() == 8 && host.ends_with("7F");
    // ::1, 127.* in IPv6, as the words are in memory.
    let v6 = host == "00000000000000000000000001000000"
        || (host.starts_with("0000000000000000FFFF0000") && host.ends_with("7F"));
    let listens = *words.get(3)? == "0A";
    (listens && (any || v4 || v6)).then_some(())?;
    Some((
        (*words.get(9)?).to_owned(),
        u16::from_str_radix(port, 16).ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sockets_that_loopback_reaches() {
        let out = "p10\ncnode\nf3\nn127.0.0.1:5173\nf4\nn[::1]:5174\nf5\nn*:8080\nf6\nn192.168.1.4:9000\np11\ncpython3\nf1\nn[fe80::1]:1\n";
        let got: Vec<_> = read_lsof(out).into_iter().map(|(p, _, n)| (p, n)).collect();
        assert_eq!(got, [(10, 5173), (10, 5174), (10, 8080)]);

        let line = |host: &str, state: &str| {
            read_tcp(&format!(
                "  0: {host}:1435 00000000:0000 {state} 00000000:00000000 00:00000000 00000000  1000        0 4242 1"
            ))
        };
        let want = Some(("4242".to_owned(), 0x1435));
        for host in [
            "0100007F",
            "00000000",
            "00000000000000000000000000000000",
            "00000000000000000000000001000000",
            "0000000000000000FFFF00000100007F",
        ] {
            assert_eq!(line(host, "0A"), want, "{host}");
        }
        assert_eq!(line("0100007F", "01"), None, "connected");
        assert_eq!(line("0401A8C0", "0A"), None, "192.168.1.4");
    }

    #[test]
    fn a_child_of_the_shell_that_listens_is_found() {
        use std::io::BufRead as _;
        use std::os::unix::process::CommandExt as _;
        // A grandchild in a process group of its own, as a job of an interactive shell is.
        let script = "import socket,time,os,sys\ns=socket.socket();s.bind(('127.0.0.1',0));s.listen()\nprint(s.getsockname()[1],flush=True)\ntime.sleep(60)";
        let mut sh = Command::new("/bin/sh");
        sh.args(["-c", "python3 -c \"$0\"; true", script])
            .process_group(0)
            .stdout(std::process::Stdio::piped());
        let mut sh = sh.spawn().unwrap();
        let mut line = String::new();
        std::io::BufReader::new(sh.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let port: u16 = line.trim().parse().unwrap();
        let pid = sh.id() as i32;
        let got = listeners(&[("s1".into(), pid)]);
        crate::process::signal_group(pid, nix::sys::signal::Signal::SIGKILL);
        let _ = sh.wait();
        let got: Vec<_> = got.iter().map(|l| (l.port, &*l.session)).collect();
        assert_eq!(got, [(port, "s1")]);
    }
}
