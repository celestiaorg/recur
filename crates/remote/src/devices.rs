//! The machine's id, its paired devices and their hashed tokens (`remote.json`, 0600), and the
//! one-time pairing codes (in memory).

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::methods::Scope;
use crate::protocol::{PairReply, PairRequest, hash, key_id, same};

pub(crate) const CODE_TTL: Duration = Duration::from_secs(600);
/// No 0/O or 1/I, so a code survives being read aloud.
const CODE_ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const CODE_LEN: usize = 8;
const MAX_CODES: usize = 5;
/// Wrong codes before every outstanding one is dropped.
const MAX_CODE_FAILURES: u32 = 5;
const MAX_NAME: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    Desktop,
    Phone,
}

impl DeviceKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "desktop" => Some(Self::Desktop),
            "phone" => Some(Self::Phone),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Phone => "phone",
        }
    }

    pub(crate) fn may(self, scope: Scope) -> bool {
        match self {
            Self::Desktop => scope >= Scope::Desktop,
            Self::Phone => scope >= Scope::Phone,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub id: String,
    pub name: String,
    pub kind: DeviceKind,
    token_hash: String,
    /// Unix milliseconds.
    pub created_at: i64,
    pub last_seen: i64,
}

impl Device {
    /// The Manager this machine dialed, which is paired the other way around.
    pub(crate) fn manager(machine: &str, name: &str) -> Self {
        Self {
            id: format!("manager-{machine}"),
            name: name.to_owned(),
            kind: DeviceKind::Desktop,
            token_hash: String::new(),
            created_at: 0,
            last_seen: 0,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stored {
    machine_id: String,
    #[serde(default)]
    devices: Vec<Device>,
    /// The secret key of the host's iroh endpoint: its NodeId, which phones pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    iroh_key: Option<String>,
}

/// What `recur-host --provision` reads: whoever makes a sandbox makes its identity and the token
/// of the one device paired with it, and sends only the token's hash.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Provision {
    machine_id: String,
    device_name: String,
    token_hash: String,
}

struct Code {
    hash: String,
    kind: DeviceKind,
    until: Instant,
}

#[derive(Default)]
struct Codes {
    live: Vec<Code>,
    failures: u32,
}

/// Why a pairing attempt failed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PairError {
    /// A wrong, used or expired code.
    Code,
    /// The request itself is wrong.
    Request(&'static str),
    Store(String),
}

pub struct Devices {
    path: PathBuf,
    stored: Mutex<Stored>,
    codes: Mutex<Codes>,
    /// Bumped by every revoke.
    revoked: watch::Sender<u64>,
}

impl Devices {
    /// Opens `remote.json` in `data_dir`, minting the machine id on first use. An unreadable
    /// file is an error: replacing it would change the machine's id and drop its devices.
    pub fn open(data_dir: &Path) -> io::Result<Self> {
        let path = data_dir.join("remote.json");
        let stored = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b)
                .map_err(|e| io::Error::other(format!("{}: {e}", path.display())))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let s = Stored {
                    machine_id: random_hex(16),
                    devices: Vec::new(),
                    iroh_key: None,
                };
                write_private(&path, &s)?;
                s
            }
            Err(e) => return Err(e),
        };
        Ok(Self {
            path,
            stored: Mutex::new(stored),
            codes: Mutex::default(),
            revoked: watch::channel(0).0,
        })
    }

    /// Takes `file` into `data_dir` as its identity and deletes it. Without the file, an identity
    /// taken before is kept: a sandbox starts its host the same way each time.
    pub fn provision(data_dir: &Path, file: &Path) -> io::Result<()> {
        let path = data_dir.join("remote.json");
        let text = match std::fs::read(file) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound && path.exists() => return Ok(()),
            Err(e) => return Err(e),
        };
        let new: Provision = serde_json::from_slice(&text).map_err(io::Error::other)?;
        if !is_hex(&new.machine_id, 32) || !is_hex(&new.token_hash, 64) {
            return Err(io::Error::other("not an identity"));
        }
        if path.exists() {
            let stored: Stored =
                serde_json::from_slice(&std::fs::read(&path)?).map_err(io::Error::other)?;
            if stored.machine_id != new.machine_id {
                return Err(io::Error::other("this machine has another identity"));
            }
        } else {
            let now = now_ms();
            let device = Device {
                id: random_hex(8),
                name: new.device_name,
                kind: DeviceKind::Desktop,
                token_hash: new.token_hash,
                created_at: now,
                last_seen: now,
            };
            let stored = Stored {
                machine_id: new.machine_id,
                devices: vec![device],
                iroh_key: None,
            };
            write_private(&path, &stored)?;
        }
        std::fs::remove_file(file)
    }

    pub fn machine_id(&self) -> String {
        self.stored.lock().machine_id.clone()
    }

    /// The iroh endpoint's secret key, made and kept on first use.
    pub(crate) fn iroh_key(&self) -> io::Result<[u8; 32]> {
        let mut stored = self.stored.lock();
        if let Some(key) = stored.iroh_key.as_deref().and_then(unhex32) {
            return Ok(key);
        }
        let key = random_key();
        stored.iroh_key = Some(recur_base::hex(key));
        write_private(&self.path, &*stored)?;
        Ok(key)
    }

    pub fn list(&self) -> Vec<Device> {
        self.stored.lock().devices.clone()
    }

    pub fn exists(&self, id: &str) -> bool {
        self.stored.lock().devices.iter().any(|d| d.id == id)
    }

    /// A new one-time code for pairing a device of at most `kind`.
    pub fn new_code(&self, kind: DeviceKind) -> Result<String, String> {
        let mut codes = self.codes.lock();
        let now = Instant::now();
        codes.live.retain(|c| c.until > now);
        if codes.live.len() >= MAX_CODES {
            return Err(format!(
                "{MAX_CODES} pairing codes are already waiting; use one or try again later"
            ));
        }
        let code: String = random_bytes(CODE_LEN)
            .iter()
            .map(|b| char::from(CODE_ALPHABET[usize::from(b % 32)]))
            .collect();
        codes.live.push(Code {
            hash: hash(&code),
            kind,
            until: now + CODE_TTL,
        });
        codes.failures = 0;
        Ok(format!("{}-{}", &code[..4], &code[4..]))
    }

    pub(crate) fn pair(&self, req: &PairRequest, host_name: &str) -> Result<PairReply, PairError> {
        let kind =
            DeviceKind::parse(&req.kind).ok_or(PairError::Request("kind is desktop or phone"))?;
        let name: String = req
            .name
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_NAME)
            .collect();
        if name.trim().is_empty() {
            return Err(PairError::Request("name is empty"));
        }
        self.spend(&req.code, kind)?;
        let token = random_hex(32);
        let now = now_ms();
        let device = Device {
            id: random_hex(8),
            name: name.trim().to_owned(),
            kind,
            token_hash: hash(&token),
            created_at: now,
            last_seen: now,
        };
        let id = device.id.clone();
        let mut stored = self.stored.lock();
        stored.devices.push(device);
        if let Err(e) = write_private(&self.path, &*stored) {
            stored.devices.pop();
            return Err(PairError::Store(e.to_string()));
        }
        Ok(PairReply {
            token,
            device: id,
            machine: stored.machine_id.clone(),
            name: host_name.to_owned(),
        })
    }

    /// Uses up the code. A desktop code also pairs a phone; a phone code pairs nothing else.
    fn spend(&self, code: &str, kind: DeviceKind) -> Result<(), PairError> {
        let given: String = code
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect::<String>()
            .to_ascii_uppercase();
        let given = hash(&given);
        let mut codes = self.codes.lock();
        let now = Instant::now();
        codes.live.retain(|c| c.until > now);
        let Some(i) = codes.live.iter().position(|c| same(&c.hash, &given)) else {
            codes.failures += 1;
            if codes.failures >= MAX_CODE_FAILURES {
                codes.live.clear();
            }
            return Err(PairError::Code);
        };
        if kind == DeviceKind::Desktop && codes.live[i].kind == DeviceKind::Phone {
            return Err(PairError::Request(
                "That code pairs a phone only. Make one with Pair a desktop on the other machine.",
            ));
        }
        codes.live.remove(i);
        Ok(())
    }

    /// The device `token` belongs to, marked as seen.
    pub(crate) fn authenticate(&self, token: &str) -> Option<Device> {
        let given = hash(token);
        let mut stored = self.stored.lock();
        let mut found = None;
        for (i, d) in stored.devices.iter().enumerate() {
            if same(&d.token_hash, &given) {
                found = Some(i);
            }
        }
        let i = found?;
        stored.devices[i].last_seen = now_ms();
        if let Err(e) = write_private(&self.path, &*stored) {
            tracing::warn!("remote devices: {e}");
        }
        Some(stored.devices[i].clone())
    }

    /// The token's hash of the device with this [`key_id`].
    pub(crate) fn token_hash(&self, key: &str) -> Option<String> {
        let stored = self.stored.lock();
        let device = stored.devices.iter().find(|d| key_id(&d.token_hash) == key);
        device.map(|d| d.token_hash.clone())
    }

    /// Removes a device and closes its connections. False when there is no such device.
    pub fn revoke(&self, id: &str) -> io::Result<bool> {
        let mut stored = self.stored.lock();
        let Some(i) = stored.devices.iter().position(|d| d.id == id) else {
            return Ok(false);
        };
        let device = stored.devices.remove(i);
        if let Err(e) = write_private(&self.path, &*stored) {
            stored.devices.insert(i, device);
            return Err(e);
        }
        drop(stored);
        self.revoked.send_modify(|n| *n += 1);
        Ok(true)
    }

    pub(crate) fn revocations(&self) -> watch::Receiver<u64> {
        self.revoked.subscribe()
    }
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Replaces a JSON file only its owner can read.
pub(crate) fn write_private<T: Serialize>(path: &Path, stored: &T) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(stored).map_err(io::Error::other)?;
    // A NamedTempFile is created 0600.
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    tmp.write_all(&json)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn random_bytes(n: usize) -> Vec<u8> {
    let mut out = vec![0; n];
    getrandom::fill(&mut out).expect("the OS random source");
    out
}

pub(crate) fn unhex32(h: &str) -> Option<[u8; 32]> {
    let mut out = [0; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(h.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    (h.len() == 64).then_some(out)
}

pub(crate) fn random_key() -> [u8; 32] {
    random_bytes(32).try_into().expect("32 bytes")
}

pub(crate) fn random_hex(bytes: usize) -> String {
    recur_base::hex(random_bytes(bytes))
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn req(code: &str, kind: &str) -> PairRequest {
        PairRequest {
            code: code.into(),
            name: "Laptop".into(),
            kind: kind.into(),
        }
    }

    #[test]
    fn codes_are_single_use_and_tokens_stored_hashed() {
        let dir = tempfile::tempdir().unwrap();
        let d = Devices::open(dir.path()).unwrap();
        let code = d.new_code(DeviceKind::Desktop).unwrap();
        let paired = d
            .pair(&req(&code.to_lowercase(), "desktop"), "host")
            .unwrap();
        assert_eq!(paired.machine, d.machine_id());
        assert_eq!(d.pair(&req(&code, "desktop"), "host"), Err(PairError::Code));
        let path = dir.path().join("remote.json");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(&paired.token));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let again = Devices::open(dir.path()).unwrap();
        assert_eq!(again.machine_id(), d.machine_id());
        assert_eq!(again.authenticate(&paired.token).unwrap().id, paired.device);
        assert!(again.authenticate("nope").is_none());
        assert!(again.revoke(&paired.device).unwrap());
        assert!(again.authenticate(&paired.token).is_none());
        assert!(!again.revoke(&paired.device).unwrap());
    }

    #[test]
    fn a_phone_code_pairs_only_a_phone() {
        let dir = tempfile::tempdir().unwrap();
        let d = Devices::open(dir.path()).unwrap();
        let code = d.new_code(DeviceKind::Phone).unwrap();
        assert!(matches!(
            d.pair(&req(&code, "desktop"), "h"),
            Err(PairError::Request(_))
        ));
        assert!(d.pair(&req(&code, "phone"), "h").is_ok());
        let code = d.new_code(DeviceKind::Desktop).unwrap();
        assert!(d.pair(&req(&code, "phone"), "h").is_ok());
        assert_eq!(d.list().len(), 2);
        assert!(d.list().iter().all(|d| d.kind == DeviceKind::Phone));
    }

    #[test]
    fn wrong_guesses_burn_every_code() {
        let dir = tempfile::tempdir().unwrap();
        let d = Devices::open(dir.path()).unwrap();
        let code = d.new_code(DeviceKind::Desktop).unwrap();
        for _ in 0..MAX_CODE_FAILURES {
            assert_eq!(
                d.pair(&req("AAAA-AAAA", "desktop"), "h"),
                Err(PairError::Code)
            );
        }
        assert_eq!(d.pair(&req(&code, "desktop"), "h"), Err(PairError::Code));
        for _ in 0..MAX_CODES {
            d.new_code(DeviceKind::Desktop).unwrap();
        }
        assert!(d.new_code(DeviceKind::Desktop).is_err());
    }

    #[test]
    fn a_provisioned_identity_is_taken_once() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("identity");
        let write = |machine: &str| {
            let text = serde_json::json!({
                "machineId": machine, "deviceName": "Manager", "tokenHash": hash("secret"),
            });
            std::fs::write(&file, text.to_string()).unwrap();
        };
        assert!(Devices::provision(dir.path(), &file).is_err());
        write("nothex");
        assert!(Devices::provision(dir.path(), &file).is_err());
        let machine = "a1".repeat(16);
        write(&machine);
        Devices::provision(dir.path(), &file).unwrap();
        assert!(!file.exists());
        let path = dir.path().join("remote.json");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let d = Devices::open(dir.path()).unwrap();
        assert_eq!(d.machine_id(), machine);
        assert_eq!(d.authenticate("secret").unwrap().name, "Manager");
        // A start again, with the file gone and with a crash before it was deleted.
        Devices::provision(dir.path(), &file).unwrap();
        write(&machine);
        Devices::provision(dir.path(), &file).unwrap();
        assert!(!file.exists() && Devices::open(dir.path()).unwrap().list().len() == 1);
        write(&"b2".repeat(16));
        assert!(Devices::provision(dir.path(), &file).is_err());
        assert_eq!(
            Devices::open(dir.path()).unwrap().machine_id(),
            d.machine_id()
        );
    }

    #[test]
    fn a_damaged_file_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("remote.json"), "{").unwrap();
        assert!(Devices::open(dir.path()).is_err());
    }
}
