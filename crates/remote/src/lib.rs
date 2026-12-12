//! Remote hosts (`docs/remote.md`): the protocol, the server a host runs over its `Services`,
//! and the client that implements every service trait by sending the call.
//!
//! The call tables are generated from the service traits by `build.rs`; `methods.txt` says which
//! devices may call what.

mod blocks;
mod client;
mod control;
mod devices;
mod git_signing;
mod github_login;
mod hooks;
mod ids;
mod listen;
mod markdown;
mod methods;
mod model_proxy;
mod place;
mod ports;
mod protocol;
mod push;
mod router;
mod secrets;
mod server;

pub use client::{ConnState, RemoteClient, Status, Target, pair};
pub use control::{RemoteHost, default_listen, host_name};
pub use devices::{Device, DeviceKind, Devices};
pub use hooks::{ClientHooks, PassThrough};
pub use listen::{DEFAULT_PORT, ListenError, check_listen};
pub use methods::{METHODS, Method, Scope, dispatch, event_scope, scope};
pub use protocol::{
    APP_VERSION, Args, CallError, ErrorCode, MAY_HAVE_RUN, PROTOCOL, PairReply, PairRequest, proof,
    seal,
};
pub use router::{Drivers, Installer, Progress, Router, RouterOptions, ShippedDrivers, Tokens};
pub use secrets::REDACTED;
pub use server::phone::METHODS as PHONE_METHODS;
pub use server::{BoxAgents, Limits, Options, Relay, Server};
