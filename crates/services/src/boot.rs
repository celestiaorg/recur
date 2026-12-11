//! The boot steps the desktop app and the headless host share.

use std::path::{Path, PathBuf};

use recur_domain::OpenPathResult;
use recur_platform::open_boot::SettingsMap;
use recur_platform::openipc::{Response, SettingsRequest};
use recur_store::applog::AppLogGuard;

use crate::Services;

/// An OpenPath result as the IPC wire reply.
#[derive(Clone)]
pub struct Opened(pub OpenPathResult);

impl From<Opened> for Response {
    fn from(o: Opened) -> Response {
        let r = o.0;
        Response {
            path: r.path,
            project_id: r.project_id,
            workspace_id: r.workspace_id,
            file: r.file,
            created: r.created,
            loose: r.loose,
            ..Response::default()
        }
    }
}

/// The process environment: the log, the login shell's PATH and the open-file limit. Call it
/// before any thread starts (it sets the environment).
pub fn process(data_dir: &Path) -> AppLogGuard {
    let (writer, guard) = recur_store::applog::tee_app_log(data_dir);
    let fmt = tracing_subscriber::fmt().event_format(recur_store::applog::GoLogFormat);
    let _ = match writer {
        Some(w) => fmt.with_writer(w).try_init(),
        None => fmt.with_writer(std::io::stderr).try_init(),
    };
    // launchd and systemd start with a bare PATH: probe the login shell before anything looks up
    // claude, gh, git…
    recur_platform::cliinstall::ensure_path();
    recur_platform::raise_fd_limit();
    guard
}

/// Files dropped in earlier runs stay readable (transcript chips, restored tabs), and the
/// shipped bundles and skills are seeded.
pub fn shipped(data_dir: &Path) {
    recur_code::load_external_allow_file(&data_dir.join("external-allow.json").to_string_lossy());
    let seed = |dir: std::io::Result<PathBuf>, src: &dyn recur_bundles::SeedSource, what: &str| {
        let Ok(dir) = dir else { return };
        if let Err(err) = recur_bundles::seed_defaults(&dir.to_string_lossy(), src, ".") {
            tracing::warn!("seed {what}: {err}");
        }
    };
    // User bundles live in ~/.recur/bundles; project and user skills win on name collision.
    seed(
        recur_store::paths::bundles_dir(),
        &recur_bundles::SHIPPED_BUNDLES,
        "default bundles",
    );
    seed(
        recur_store::paths::recur_skills_dir(),
        &recur_bundles::SHIPPED_SKILLS,
        "recur skills",
    );
}

/// Answers `recur config`.
pub async fn settings_request(
    services: &Services,
    req: SettingsRequest,
) -> Result<SettingsMap, String> {
    let mut set = services
        .settings
        .get_settings()
        .await
        .map_err(|e| e.to_string())?;
    if let Some(value) = req.value {
        let next = set.with_config_value(&req.key, value)?;
        set = services
            .settings
            .set_settings(&next)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(set
        .config_values()
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect())
}
