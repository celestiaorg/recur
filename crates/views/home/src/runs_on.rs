//! "Runs on": which machine a new workspace or schedule of a project is made on. Not there while
//! this machine is the only answer.

use std::time::Duration;

use gpui_kit::{App, AppContext as _, AsyncApp, Entity, Window};
use recur_services::Services;
use recur_services::api::{NEW_SANDBOX, SandboxChoice, sandbox_of};
use recur_ui::IconName;
use recur_ui::widgets::select::{Select, SelectOption, TriggerStyle};
use recur_view_core::{AppState, RunPlace};

/// A select's value for this machine, whose key is empty.
const HERE: &str = "here";

pub(crate) fn runs_on_select(window: &mut Window, cx: &mut App) -> Entity<Select> {
    cx.new(|cx| {
        Select::new(Vec::new(), window, cx)
            .label("Runs on")
            .menu_variant(recur_ui::logic::menu_space::MenuVariant::Wide)
    })
}

/// The profile of a new sandbox, beside Runs on while that is a sandbox provider.
pub(crate) fn profile_select(window: &mut Window, cx: &mut App) -> Entity<Select> {
    cx.new(|cx| {
        Select::new(Vec::new(), window, cx)
            .label("Profile")
            .menu_variant(recur_ui::logic::menu_space::MenuVariant::Wide)
    })
}

/// The profiles `key`'s provider offers, `key`'s picked; none when it is no sandbox.
pub(crate) fn sync_profile(
    sel: &Entity<Select>,
    key: &str,
    trigger: &TriggerStyle,
    choices: &[SandboxChoice],
    cx: &mut App,
) -> bool {
    let Some((provider, _)) = sandbox_of(key) else {
        return false;
    };
    let options: Vec<SelectOption> = choices
        .iter()
        .filter(|c| c.provider == provider)
        .map(|c| {
            let size = format!("{} CPU, {} GB", c.cpus, c.memory_mb / 1024);
            SelectOption::new(c.place(), c.name.clone()).hint(size)
        })
        .collect();
    let key = key.to_owned();
    sel.update(cx, |s, cx| {
        s.set_options(options, cx);
        if s.value().as_ref() != key {
            s.set_value(key, cx);
        }
        if s.trigger() != trigger {
            s.set_trigger_style(trigger.clone(), cx);
        }
    });
    true
}

/// The machine key a picked value names.
pub(crate) fn picked(value: &str) -> &str {
    match value {
        HERE => "",
        key => key,
    }
}

/// The places `project_id` can run on, when there is something to choose or to say.
pub(crate) fn places(project_id: &str, s: &AppState) -> Vec<RunPlace> {
    match s.machines.is_empty() && s.sandboxes.choices.is_empty() {
        true => Vec::new(),
        false => s.run_places(project_id),
    }
}

/// A place that is a machine: a schedule's sandbox would have to be made each time.
pub(crate) fn machines(project_id: &str, s: &AppState) -> Vec<RunPlace> {
    let mut all = places(project_id, s);
    all.retain(|p| !p.key.starts_with(NEW_SANDBOX));
    if s.machines.is_empty() {
        all.clear();
    }
    all
}

/// Why a new sandbox cannot be made now.
pub(crate) fn sandbox_why_not(key: &str, s: &AppState) -> Option<String> {
    let c = s.sandbox_choice(key)?;
    (!c.why_not.is_empty()).then(|| c.why_not.clone())
}

/// What has to happen first when the project is not where it is to run.
pub(crate) fn set_up_first(project_id: &str, key: &str, s: &AppState) -> Option<String> {
    let places = s.run_places(project_id);
    let place = places.into_iter().find(|p| p.key == key && !p.there)?;
    let project = s.project(project_id)?;
    let name = match place.key.as_str() {
        "" => "this machine",
        _ => &place.name,
    };
    Some(format!(
        "{} is not on {name} yet. Recur sets it up there for you.",
        project.name
    ))
}

pub(crate) fn sync_runs_on(
    sel: &Entity<Select>,
    places: &[RunPlace],
    key: &str,
    trigger: &TriggerStyle,
    cx: &mut App,
) {
    let value = |key: &str| if key.is_empty() { HERE } else { key }.to_owned();
    let icon = |key: &str| match key {
        "" => IconName::Monitor,
        k if k.starts_with(NEW_SANDBOX) => IconName::Box,
        _ => IconName::Server,
    };
    let options = places
        .iter()
        .map(|p| {
            let option = SelectOption::new(value(&p.key), p.name.clone()).icon(icon(&p.key));
            match p.there {
                _ if p.key.starts_with(NEW_SANDBOX) => option.group("New sandbox"),
                true => option,
                false => option.group("Recur sets these up"),
            }
        })
        .collect();
    let (picked, shown) = (value(key), icon(key));
    sel.update(cx, |s, cx| {
        s.set_options(options, cx);
        if s.value().as_ref() != picked {
            s.set_value(picked, cx);
        }
        s.set_icon(Some(shown), cx);
        if s.trigger() != trigger {
            s.set_trigger_style(trigger.clone(), cx);
        }
    });
}

/// Has the project be where it is to run, and says how far that has come.
pub(crate) async fn ensure_project(
    services: &Services,
    key: &str,
    project: &str,
    cx: &mut AsyncApp,
    mut step: impl FnMut(String, &mut AsyncApp),
) -> recur_services::Result<String> {
    const LOOK: Duration = Duration::from_millis(500);
    let ensured = services.manager.ensure_project(key, project);
    futures::pin_mut!(ensured);
    loop {
        let look = cx.background_executor().timer(LOOK);
        match futures::future::select(ensured.as_mut(), look).await {
            futures::future::Either::Left((done, _)) => return done,
            futures::future::Either::Right(_) => {}
        }
        let setups = services.manager.list_project_setups().await;
        let now = setups.unwrap_or_default().into_iter();
        let mut mine = now.filter(|s| s.machine == key && s.project_id == project);
        if let Some(s) = mine.next() {
            step(s.step, cx);
        }
    }
}
