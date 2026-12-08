//! Uninstall, from Settings, Apps & features or `--uninstall`: the installed launcher (Windows or Linux) or a
//! portable copy. Only what the launcher made for this copy goes; builds, profiles and saves always stay.
use super::beside;
use crate::SetupWindow;
use anyhow::{Context, Result, anyhow};
use slint::ComponentHandle;
use std::{cell::Cell, path::Path, rc::Rc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Placement {
    /// The account's installed launcher: Apps & features on Windows, the applications menu on Linux
    Installed,
    /// A copy that keeps its `Longshot` folder beside it, which stays
    Portable,
}

/// What `current` is, when it can uninstall itself: not a download, a development build or a package manager's copy.
pub(crate) fn kind(current: &Path) -> Option<Placement> {
    if super::externally_managed() {
        return None;
    }
    #[cfg(windows)]
    let installed = super::windows::is_installed(current);
    #[cfg(not(windows))]
    let installed = super::linux::is_installed(current);
    // (the installed program run against another home, a test one or a portable marker's, is not uninstalled from
    // there: that home is not the one the installed launcher keeps)
    let own_home = crate::home::variable("LONGSHOT_LAUNCHER_HOME").is_none()
        && crate::home::resolve().is_ok_and(|home| !crate::home::is_portable(&home));
    if installed {
        own_home.then_some(Placement::Installed)
    } else {
        crate::home::portable_at(current).then_some(Placement::Portable)
    }
}

/// `reopen`: started from the launcher's Settings, which closed for it; an uninstall that is cancelled, or stops on
/// an error before the program is gone, opens it again.
pub(super) fn run(current: &Path, reopen: bool) -> Result<()> {
    // (the first window is the uninstaller's: the renderer this launcher was asked for draws it)
    crate::renderer::choose();
    let copy = kind(current).context(
        "This copy of the launcher is not installed. Uninstall the installed launcher from its own Settings, or delete this file.",
    )?;
    // The instance lock is released before the launcher starts again.
    let outcome = remove(current, copy);
    if reopen && matches!(outcome, Ok(Outcome::Cancelled) | Err(_)) {
        super::start_launcher(current, crate::renderer::carried_arguments())?;
    }
    match outcome? {
        Outcome::LeftBehind(list) => Err(anyhow!(
            "The launcher was uninstalled, but some of it was left behind:\n{list}"
        )),
        Outcome::Cancelled | Outcome::Removed => Ok(()),
    }
}

/// A game started from a desktop or Start menu shortcut runs in a launcher process of its own, which keeps the
/// program in use: its launch lease on the home says so.
pub(crate) fn shortcut_game_running() -> bool {
    crate::home::resolve().is_ok_and(|home| {
        home.is_dir() && matches!(crate::folders::relocate::exclusive_launch(&home), Ok(None))
    })
}

enum Outcome {
    Cancelled,
    Removed,
    /// Removed, with what could not be (the program is gone or going: nothing to open again)
    LeftBehind(String),
}

fn remove(current: &Path, copy: Placement) -> Result<Outcome> {
    let choice = dialogue(Prompt::Uninstall(copy))?;
    if choice == Choice::Close {
        return Ok(Outcome::Cancelled);
    }
    // (a running game only matters to the data cleanup, which checks for one itself: any Longshot game on the PC
    // counts there, and another launcher's game must not stop this one from being uninstalled)
    // The home the launcher uses, a portable copy's or a LONGSHOT_LAUNCHER_HOME included. Only locked, never created:
    // an uninstall leaves no new folder behind.
    let home = crate::home::resolve()?;
    let _lock = if home.is_dir() {
        Some(
            crate::home::lock_instance(&home)?
                .context("Close the launcher before uninstalling it.")?,
        )
    } else {
        None
    };
    // Shortcuts are removed below: none may start a game while they go, and none may be running one.
    let _launches = if home.is_dir() {
        Some(crate::folders::relocate::exclusive_launch(&home)?.context(
            "A game started from a Longshot shortcut is still running. Close it, then uninstall again.",
        )?)
    } else {
        None
    };
    if choice == Choice::ReviewData && home.is_dir() {
        let plan = crate::storage::cleanup::plan_for_uninstall(&home)?;
        let paths = plan.review();
        if !paths.is_empty() {
            if dialogue(Prompt::Review(&paths))? != Choice::Confirm {
                return Ok(Outcome::Cancelled);
            }
            plan.execute()?;
        }
    }
    // Confirmed: from here a shortcut that waited on the lease leaves, see `relocate::uninstalling`. (Written now, not
    // at the first prompt, so a long review cannot outlast it; a cancel or an early error never wrote it.)
    if home.is_dir() {
        crate::folders::relocate::mark_uninstalling(&home)?;
    }
    // Every step is tried, so one that fails leaves as little behind as it can, and all of them are reported.
    let mut failed = Vec::new();
    #[cfg(windows)]
    let spellings = vec![current.to_path_buf()];
    #[cfg(not(windows))]
    let spellings = [vec![current.to_path_buf()], super::linux::aliases(current)].concat();
    if let Err(error) = crate::game::remove_launcher_tile(&spellings) {
        failed.push(error.context("The launcher's Steam tile is still there."));
    }
    #[cfg(windows)]
    super::windows::unregister(current, copy, &mut failed);
    #[cfg(not(windows))]
    super::linux::unregister(current, copy, &mut failed);
    for suffix in [
        ".old",
        ".new",
        ".new.part",
        ".new.zip.part",
        ".rolledback",
        ".update-lock",
    ] {
        if let Err(error) = crate::fsx::remove_file_if_present(&beside(current, suffix)) {
            failed.push(error.into());
        }
    }
    #[cfg(windows)]
    let deleted = super::windows::delete_program(current, copy);
    #[cfg(not(windows))]
    let deleted = super::linux::delete_program(current, copy);
    if let Err(error) = deleted {
        failed.push(error);
    }
    if failed.is_empty() {
        return Ok(Outcome::Removed);
    }
    let list = failed
        .iter()
        .map(|error| format!("{error:#}"))
        .collect::<Vec<_>>()
        .join("\n");
    Ok(Outcome::LeftBehind(list))
}

#[derive(Clone, Copy, PartialEq)]
enum Choice {
    Close,
    Confirm,
    ReviewData,
}

enum Prompt<'a> {
    Uninstall(Placement),
    Review(&'a str),
}

fn dialogue(prompt: Prompt<'_>) -> Result<Choice> {
    use slint::winit_030::{EventResult, WinitWindowAccessor};

    let window = SetupWindow::new()?;
    crate::fonts::register_inter_fallback();
    let weak = window.as_weak();
    let mut cursor = None;
    window.window().on_winit_window_event(move |_, event| {
        if let Some(visible) = crate::window_events::focus_visibility(event, &mut cursor)
            && let Some(ui) = weak.upgrade()
        {
            ui.global::<crate::Ink>().set_focus_visible(visible);
        }
        EventResult::Propagate
    });
    window.set_removing(true);
    window.set_linux(cfg!(not(windows)));
    if let Prompt::Review(paths) = prompt {
        window.set_removal_list(paths.into());
    }
    let settings = crate::home::resolve()
        .and_then(|root| crate::home::settings(&root))
        .unwrap_or_default();
    let lang = crate::i18n::bind(&window.global::<crate::Locale>(), &settings);
    let description = match prompt {
        Prompt::Review(_) => crate::i18n::lookup(
            lang,
            "Uninstall will remove these files and folders. Your builds, profiles and save backups will be kept.",
        ),
        Prompt::Uninstall(Placement::Portable) => crate::i18n::lookup(
            lang,
            "This removes this portable launcher and the shortcuts and Steam tile it made. The Longshot folder beside it, with your builds and saves, stays where it is.",
        ),
        Prompt::Uninstall(Placement::Installed) if cfg!(windows) => crate::i18n::lookup(
            lang,
            "This removes the launcher, its Start menu shortcut, the Longshot shortcuts and Steam tile it made, and its entry in Apps & features. Your builds (the game folders) and your saves stay where they are.",
        ),
        Prompt::Uninstall(Placement::Installed) => crate::i18n::lookup(
            lang,
            "This removes the launcher, its applications menu entry, and the desktop shortcut and Steam tile it made. Your builds (the game folders) and your saves stay where they are.",
        ),
    };
    window.set_description(description.into());
    let choice = Rc::new(Cell::new(Choice::Close));
    let answer = |answer| {
        let choice = choice.clone();
        let weak = window.as_weak();
        move || {
            choice.set(answer);
            if let Some(window) = weak.upgrade() {
                let _ = window.hide();
            }
        }
    };
    window.on_confirmed(answer(Choice::Confirm));
    window.on_secondary(answer(Choice::Close));
    window.run()?;
    if matches!(prompt, Prompt::Uninstall(_))
        && choice.get() == Choice::Confirm
        && window.get_cleanup()
    {
        Ok(Choice::ReviewData)
    } else {
        Ok(choice.get())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_downloaded_copy_cannot_uninstall() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let downloaded = temp.path().join("downloaded");
        std::fs::write(&downloaded, b"downloaded launcher")?;
        assert_eq!(kind(&downloaded), None);
        // (refused before any dialog opens)
        let error = run(&downloaded, false).unwrap_err();
        assert!(error.to_string().contains("not installed"));
        assert_eq!(std::fs::read(&downloaded)?, b"downloaded launcher");
        Ok(())
    }
}
