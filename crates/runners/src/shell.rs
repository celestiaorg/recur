//! Shell text for other machines. A script is sent on standard input, never in an argument, so
//! what it says is in no process list or history there, and no login shell parses it.

use std::collections::BTreeMap;

/// `s` as one word of `/bin/sh`.
pub(crate) fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Assignments for the start of a script. `None` when a value cannot be in a shell variable.
pub(crate) fn vars(vars: &[(&str, &str)]) -> Option<String> {
    let mut out = String::new();
    for (k, v) in vars {
        if v.contains('\0') {
            return None;
        }
        out.push_str(&format!("{k}={}\n", quote(v)));
    }
    Some(out)
}

/// The command that runs a script of `len` bytes from standard input and leaves what follows it
/// there. It is the same text whatever is run, and quoted so that sh, csh and fish read it alike.
/// The braces keep half a script of a broken connection from running.
pub(crate) fn run_stdin(len: usize) -> String {
    format!("exec {}", sh_stdin(len))
}

/// [`run_stdin`] without its `exec`, for after another program's arguments.
pub(crate) fn sh_stdin(len: usize) -> String {
    format!("/bin/sh -c 's=$(dd bs=1 count={len} 2>/dev/null) && eval \"$s\"'")
}

/// A script as [`run_stdin`] takes it: nothing runs unless all of it arrived.
pub(crate) fn whole(script: &str) -> String {
    format!("{{\n{script}\n}}\n")
}

/// The `RECUR:key=value` lines of what a script said. Anything a login prints is passed over.
pub(crate) fn said(out: &str) -> BTreeMap<String, String> {
    out.lines()
        .filter_map(|l| l.strip_prefix("RECUR:")?.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.trim().to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    use super::*;

    fn sh(stdin: &str, len: usize) -> (String, bool) {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(run_stdin(len))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(stdin.as_bytes()).unwrap();
        drop(pipe);
        let out = child.wait_with_output().unwrap();
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            out.status.success(),
        )
    }

    #[test]
    fn values_stay_values() {
        for v in [
            "plain",
            "it's",
            "$(touch /tmp/x) `id` \"q\" \\ ; & | > < * ~ !",
            "two\nlines",
            "-n",
            "ünï",
        ] {
            let script = whole(&format!("{}printf %s \"$v\"", vars(&[("v", v)]).unwrap()));
            assert_eq!(sh(&script, script.len()), (v.to_owned(), true));
        }
        assert!(vars(&[("v", "a\0b")]).is_none());
    }

    #[test]
    fn what_follows_the_script_is_its_input_and_half_of_it_does_nothing() {
        let script = whole("echo start; cat");
        let (out, ok) = sh(&format!("{script}the payload"), script.len());
        assert!(ok && out == "start\nthe payload", "{out}");
        let (out, ok) = sh(&script[..script.len() - 6], script.len());
        assert!(!ok && out.is_empty(), "{out}");
    }

    #[test]
    fn only_marked_lines_are_read() {
        let m = said("Welcome!\nRECUR:os=Linux\nRECUR:x=a=b \nRECUR:bad\n");
        assert_eq!(m.len(), 2);
        assert_eq!((&*m["os"], &*m["x"]), ("Linux", "a=b"));
    }
}
