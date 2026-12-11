//! The frames of `docs/remote.md`, as JSON text messages.

use std::collections::BTreeMap;

use aws_lc_rs::hmac;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use recur_services::api::{AssetError, Sandboxes, WorkspaceMove};
use recur_services::machines::MachineState;
use recur_services::{Error, ErrorKind};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

/// Bumped on an incompatible change; a mismatch is refused in `hello`.
pub const PROTOCOL: u32 = 1;
/// This build, as shown to the other side.
pub const APP_VERSION: &str = match option_env!("RECUR_VERSION") {
    Some(v) => v,
    None => concat!(env!("CARGO_PKG_VERSION"), "+dev"),
};
/// Replies and uploads larger than this travel in pieces.
pub const CHUNK: usize = 256 * 1024;
/// The largest frame a host reads.
/// An event of a machine, which goes to every client: one that fills a client's queue ends its
/// connection.
pub(crate) const MAX_EVENT: usize = 4 << 20;
/// Of what a machine says about itself in a line.
const MAX_LINE: usize = 1000;

/// A machine's words, as far as they are shown.
pub(crate) fn line(s: &str) -> String {
    s[..s.floor_char_boundary(MAX_LINE)].to_owned()
}

pub const MAX_FRAME: usize = 16 * 1024 * 1024;

/// The message of a call whose outcome is unknown: the host restarted, or forgot the result.
pub const MAY_HAVE_RUN: &str =
    "The connection to the host was lost: this may or may not have run. Check before retrying.";

/// Where a client's event stream stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    pub epoch: String,
    pub seq: u64,
}

/// What a connection is for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum View {
    /// The machine that answers, and no other.
    #[default]
    Own,
    /// Every machine it manages too.
    All,
}

impl View {
    fn is_own(&self) -> bool {
        *self == Self::Own
    }
}

/// Who opens `/runner`, where the Manager is the client once it is let in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DialIn {
    /// Its permanent id.
    pub machine: String,
    pub name: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ClientFrame {
    /// Before `hello`: asks the host to show that it knows this device, so that whatever else
    /// answers on its port is told no token. Browsers skip it.
    Prove {
        /// [`key_id`].
        key: String,
        nonce: String,
    },
    Hello {
        protocol: u32,
        app: String,
        /// The device token, or after `prove` the token [`seal`]ed.
        token: String,
        /// Random per client process; call ids are unique within it.
        client: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last: Option<Position>,
        #[serde(default, skip_serializing_if = "View::is_own")]
        view: View,
        /// On `/runner` only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runner: Option<DialIn>,
    },
    Call {
        id: u64,
        method: String,
        #[serde(default)]
        args: Args,
        /// The machine of a Manager's that the call is for: its key. With [`View::All`] only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        place: Option<String>,
        /// Which of the caller's own clients looks, for a Manager that has several.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        viewer: Option<u64>,
    },
    /// One piece of a file. `name` is read from the first; the last answers `{path}`.
    Upload {
        id: u64,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        name: String,
        /// Base64.
        data: String,
        #[serde(default)]
        last: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        place: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Welcome {
    pub protocol: u32,
    pub app: String,
    /// The host's permanent id.
    pub machine: String,
    pub name: String,
    /// `desktop` or `phone`.
    pub scope: String,
    pub epoch: String,
    pub seq: u64,
    /// The host still remembers this client's calls, so they can be resent.
    pub resumed: bool,
    /// What the connection got. A host without it knows neither views nor `viewer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<View>,
}

/// A Manager's machines, sent after `welcome` and whenever they change.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Managed {
    pub machines: Vec<ManagedMachine>,
    /// The machine of each permanent workspace it knows, by key.
    pub placed: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub moves: Vec<WorkspaceMove>,
    #[serde(default, skip_serializing_if = "no_sandboxes")]
    pub sandboxes: Sandboxes,
}

fn no_sandboxes(s: &Sandboxes) -> bool {
    *s == Sandboxes::default()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedMachine {
    /// Its permanent id.
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ssh: String,
    /// It connects to the Manager by itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dialed: bool,
    /// It is a sandbox: what joins the one project it is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    /// The Recur it runs, once it said so.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub app: String,
    pub state: MachineState,
    /// Change when its focus, watches and attachments started over, and when events were missed.
    pub connections: u64,
    pub resyncs: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum HostFrame {
    Proof {
        proof: String,
        nonce: String,
    },
    Welcome(Welcome),
    /// The connection is refused; `retry` is false when trying again cannot help.
    Refused {
        message: String,
        retry: bool,
    },
    Reply {
        id: u64,
        #[serde(flatten)]
        body: ReplyBody,
    },
    /// A piece of a reply's JSON text.
    Part {
        id: u64,
        data: String,
        last: bool,
    },
    /// `seq` is absent for events that are not replayed (`term.data`).
    Event {
        #[serde(default)]
        seq: Option<u64>,
        name: String,
        data: Value,
        /// `data.text` continues the text this connection has of the same block.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        more: bool,
        /// The managed machine it is of, in that machine's own ids.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        place: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        viewer: Option<u64>,
    },
    Managed(Managed),
    /// Events were missed: reload everything.
    Resync {
        seq: u64,
        /// Of this managed machine only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        place: Option<String>,
    },
    /// Keepalive, with the position events this client may not see have reached.
    Tick {
        seq: u64,
    },
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ReplyBody {
    pub ok: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<CallError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorCode {
    /// The service's own error.
    Service,
    /// This device may not call the method.
    Denied,
    UnknownMethod,
    BadArgs,
    /// Too many calls in flight; this one did not run.
    Busy,
    /// The call may or may not have run.
    OutcomeUnknown,
    /// Not connected; this call did not run.
    Offline,
    /// The project is not on that machine; this call did not run.
    NotThere,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallError {
    pub code: ErrorCode,
    pub message: String,
    /// An asset request's HTTP status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
}

impl CallError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            status: None,
        }
    }

    pub(crate) fn outcome_unknown() -> Self {
        Self::new(ErrorCode::OutcomeUnknown, MAY_HAVE_RUN)
    }

    pub(crate) fn denied(method: &str) -> Self {
        Self::new(
            ErrorCode::Denied,
            format!("this device may not call {method}"),
        )
    }
}

impl From<Error> for CallError {
    fn from(e: Error) -> Self {
        let code = match e.kind {
            ErrorKind::NotThere => ErrorCode::NotThere,
            ErrorKind::Unreached => ErrorCode::OutcomeUnknown,
            ErrorKind::Other => ErrorCode::Service,
        };
        Self::new(code, e.message)
    }
}

impl From<AssetError> for CallError {
    fn from(e: AssetError) -> Self {
        Self {
            status: Some(e.status),
            ..Self::new(ErrorCode::Service, e.message)
        }
    }
}

impl From<CallError> for Error {
    fn from(e: CallError) -> Self {
        match e.code {
            ErrorCode::NotThere => Error::not_there(e.message),
            ErrorCode::Offline | ErrorCode::OutcomeUnknown | ErrorCode::Busy => Error {
                kind: ErrorKind::Unreached,
                message: e.message,
            },
            _ => Error::new(e.message),
        }
    }
}

impl From<CallError> for AssetError {
    fn from(e: CallError) -> Self {
        AssetError::new(e.status.unwrap_or(503), e.message)
    }
}

/// A call's arguments by name.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Args(pub Map<String, Value>);

impl Args {
    pub fn put<T: Serialize + ?Sized>(&mut self, name: &str, value: &T) -> Result<(), CallError> {
        let value = serde_json::to_value(value)
            .map_err(|e| CallError::new(ErrorCode::BadArgs, format!("{name}: {e}")))?;
        self.0.insert(name.to_owned(), value);
        Ok(())
    }

    /// Decodes an argument; an absent one reads as `null`.
    pub fn take<T: DeserializeOwned>(&mut self, name: &str) -> Result<T, CallError> {
        serde_json::from_value(self.0.remove(name).unwrap_or_default())
            .map_err(|e| CallError::new(ErrorCode::BadArgs, format!("{name}: {e}")))
    }

    pub fn str(&self, name: &str) -> &str {
        self.0.get(name).and_then(Value::as_str).unwrap_or_default()
    }
}

/// `POST /pair`.
#[derive(Debug, Serialize, Deserialize)]
pub struct PairRequest {
    pub code: String,
    /// The device's display name.
    pub name: String,
    /// `desktop` or `phone`.
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairReply {
    pub token: String,
    pub device: String,
    pub machine: String,
    pub name: String,
}

pub(crate) fn hash(s: &str) -> String {
    recur_base::hex(Sha256::digest(s.as_bytes()))
}

/// Which device a token's hash is, which says nothing about the hash.
pub(crate) fn key_id(token_hash: &str) -> String {
    hash(token_hash)
}

fn keyed(token_hash: &str, what: &str, device_nonce: &str, host_nonce: &str) -> hmac::Tag {
    let key = hmac::Key::new(hmac::HMAC_SHA512, token_hash.as_bytes());
    hmac::sign(
        &key,
        json!([what, device_nonce, host_nonce])
            .to_string()
            .as_bytes(),
    )
}

/// Shows that the host knows a token's hash, for this connection only.
#[doc(hidden)]
pub fn proof(token_hash: &str, device_nonce: &str, host_nonce: &str) -> String {
    recur_base::hex(keyed(token_hash, "host", device_nonce, host_nonce))
}

/// The token under a pad only who knows its hash can make, used for one connection. The token
/// itself, so that the hash a host stores is not enough to connect.
#[doc(hidden)]
pub fn seal(token: &str, device_nonce: &str, host_nonce: &str) -> String {
    let pad = keyed(&hash(token), "device", device_nonce, host_nonce);
    STANDARD.encode(xor(token.as_bytes(), pad.as_ref()))
}

/// The token [`seal`] hid, if it is the one with this hash.
pub(crate) fn unseal(
    sealed: &str,
    token_hash: &str,
    device_nonce: &str,
    host_nonce: &str,
) -> Option<String> {
    let pad = keyed(token_hash, "device", device_nonce, host_nonce);
    let token = xor(&STANDARD.decode(sealed).ok()?, pad.as_ref());
    String::from_utf8(token)
        .ok()
        .filter(|t| same(&hash(t), token_hash))
}

/// Tokens are 64 characters, as long as the pad.
fn xor(bytes: &[u8], pad: &[u8]) -> Vec<u8> {
    bytes.iter().zip(pad).map(|(b, p)| b ^ p).collect()
}

pub(crate) fn same(a: &str, b: &str) -> bool {
    aws_lc_rs::constant_time::verify_slices_are_equal(a.as_bytes(), b.as_bytes()).is_ok()
}

pub(crate) fn text<T: Serialize>(frame: &T) -> String {
    serde_json::to_string(frame).unwrap_or_default()
}
