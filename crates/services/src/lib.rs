//! Application services: the UI-facing API over the engine plus typed app
//! events.
//!
//! - [`api`]: one async trait per service ([`api::WorkspacesService`], …), the
//!   `app` package DTOs, and [`Services`], the aggregate views hold.
//! - [`boot`]: what the desktop app and the headless host do before the services exist.
//! - [`events`]: [`AppEvent`] and the [`EventHub`] behind
//!   [`Services::subscribe`].
//! - [`machines`]: the other machines a client shows.
//! - `fake` (feature `fake`): typed in-memory fakes of every service over the e2e seed.

pub mod api;
pub mod app;
pub mod boot;
pub mod events;
#[cfg(feature = "fake")]
pub mod fake;
pub mod machines;

mod error;

pub use api::{Backend, Services};
pub use app::{AppConfig, AppOptions, AppServices};
pub use error::{Error, ErrorKind, Result};
pub use events::{AppEvent, EventHub};
pub use recur_engine::browser::{BROWSER_UNAVAILABLE, BrowserFuture, BrowserHook};
