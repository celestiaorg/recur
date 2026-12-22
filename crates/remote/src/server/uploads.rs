//! Files a client sends. They land under `<data dir>/uploads/<random>/`: the client names the
//! file, never the directory.

use std::collections::HashMap;
use std::io::{self, Write as _};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use crate::devices::random_hex;

const MAX_OPEN: usize = 4;
const MAX_NAME_BYTES: usize = 200;

struct Open {
    name: String,
    file: tempfile::NamedTempFile,
    size: u64,
}

/// One connection's uploads in progress; a dropped connection drops them.
pub(super) struct Uploads {
    dir: PathBuf,
    max: u64,
    open: HashMap<u64, Open>,
}

impl Uploads {
    pub fn new(data_dir: &Path, max: u64) -> Self {
        Self {
            dir: data_dir.join("uploads"),
            max,
            open: HashMap::new(),
        }
    }

    /// Adds a piece; the last one returns the file's path.
    pub fn piece(
        &mut self,
        id: u64,
        name: &str,
        data: &str,
        last: bool,
    ) -> io::Result<Option<PathBuf>> {
        let done = self.add(id, name, data, last);
        if done.is_err() || last {
            self.open.remove(&id);
        }
        done
    }

    fn add(&mut self, id: u64, name: &str, data: &str, last: bool) -> io::Result<Option<PathBuf>> {
        let bytes = STANDARD.decode(data).map_err(io::Error::other)?;
        if !self.open.contains_key(&id) {
            if name.is_empty() {
                return Err(io::Error::other("unknown upload"));
            }
            if self.open.len() >= MAX_OPEN {
                return Err(io::Error::other("too many uploads at once"));
            }
            private_dir(&self.dir)?;
            self.open.insert(
                id,
                Open {
                    name: file_name(name),
                    file: tempfile::NamedTempFile::new_in(&self.dir)?,
                    size: 0,
                },
            );
        }
        let Some(up) = self.open.get_mut(&id) else {
            return Err(io::Error::other("unknown upload"));
        };
        up.size += bytes.len() as u64;
        if up.size > self.max {
            return Err(io::Error::other(format!(
                "the file is larger than {} MB",
                self.max / (1024 * 1024)
            )));
        }
        up.file.write_all(&bytes)?;
        if !last {
            return Ok(None);
        }
        let Some(up) = self.open.remove(&id) else {
            return Err(io::Error::other("unknown upload"));
        };
        let dir = self.dir.join(random_hex(8));
        private_dir(&dir)?;
        let path = dir.join(&up.name);
        up.file.persist(&path).map_err(|e| e.error)?;
        Ok(Some(path))
    }
}

fn private_dir(dir: &Path) -> io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// The last component of a client's file name, safe as a file name here.
fn file_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let mut out = String::new();
    for c in last.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > MAX_NAME_BYTES {
            break;
        }
        out.push(c);
    }
    match out.trim() {
        "" | "." | ".." => "file".to_owned(),
        name => name.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_client_names_only_the_file() {
        for (given, kept) in [
            ("shot.png", "shot.png"),
            ("../../.ssh/authorized_keys", "authorized_keys"),
            ("C:\\x\\y.txt", "y.txt"),
            ("/", "file"),
            ("..", "file"),
            ("a\0b\n.txt", "ab.txt"),
        ] {
            assert_eq!(file_name(given), kept);
        }
    }

    #[test]
    fn pieces_land_in_a_private_dir_and_the_cap_holds() {
        let dir = tempfile::tempdir().unwrap();
        let mut u = Uploads::new(dir.path(), 8);
        let b64 = |s: &str| STANDARD.encode(s);
        assert_eq!(u.piece(1, "a.txt", &b64("hel"), false).unwrap(), None);
        let path = u.piece(1, "", &b64("lo"), true).unwrap().unwrap();
        assert!(path.starts_with(dir.path().join("uploads")));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "hello");
        assert!(u.piece(1, "", &b64("x"), true).is_err(), "finished");
        assert!(u.piece(2, "b", &b64("123456789"), true).is_err(), "too big");
        assert!(u.piece(2, "", &b64("1"), true).is_err(), "dropped");
        assert!(u.open.is_empty());
    }
}
