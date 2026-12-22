//! PTY sessions and terminal emulation state.
//!
//! [`Manager`] owns the live shells (spawn, I/O, resize, flow control, replay, busy/idle
//! detection, interrupt and teardown) and publishes [`Event`]s. The emulator half lives in
//! [`screen`]: alacritty's terminal state the UI renders and feeds input through.

mod cwd;
pub mod input;
mod manager;
pub mod memory;
mod osc7;
pub mod owner;
mod plain;
mod ports;
mod process;
mod queries;
mod ring;
mod scope;
pub mod screen;

pub use manager::{
    Emitter, Error, Event, Info, Manager, OpenOptions, RESTORE_TRAILER, STALL_LIMIT,
    SessionSnapshot, ViewerId,
};
pub use plain::{DEFAULT_TAIL_LINES, MAX_TAIL_LINES, strip_vt, tail_plain};
pub use ports::Listener;
pub use screen::{Output, Screen};
