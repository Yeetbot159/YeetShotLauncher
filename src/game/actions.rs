use super::{
    check_updates, find_files,
    jobs::{Progress, Work, worker},
    process::Context,
    refresh, steam, versions, wizard,
};
use crate::UiMutexExt as _;
use crate::{Game, MainWindow, home};
use anyhow::{Context as _, Result, ensure};
use serde_json::json;
use slint::{ComponentHandle, Model, ModelExt, ModelRc, SharedString};
use std::{
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
    thread,
};
fn set_upscaler(g: &Game<'_>, key: &str, enabled: bool) {
    match key {
        "dlss" => {
            g.set_dlss(enabled);
            // Streamline lives inside the DLSS card.
            if !enabled {
                g.set_streamline(false);
            }
        }
        "fsr4" => g.set_fsr(enabled),
        "xess" => g.set_xess(enabled),
        _ => (),
    }
}

struct Bindings {
    window: slint::Weak<MainWindow>,
    home: PathBuf,
    work: super::jobs::SharedWork,
}

impl Bindings {
    fn call(
        &self,
        action: impl FnOnce(&MainWindow, &Path, &super::jobs::SharedWork) -> Result<()>,
    ) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        if let Err(error) = action(&window, &self.home, &self.work) {
            let g = window.global::<Game>();
            g.set_status(format!("{error:#}").into());
            g.set_status_error(true);
        }
    }

    fn action(
        self: &Rc<Self>,
        action: impl Fn(&MainWindow, &Path, &super::jobs::SharedWork) -> Result<()> + 'static,
    ) -> impl Fn() + 'static {
        let session = self.clone();
        move || session.call(&action)
    }

    fn with_argument<T: 'static>(
        self: &Rc<Self>,
        action: impl Fn(&MainWindow, &Path, &super::jobs::SharedWork, T) -> Result<()> + 'static,
    ) -> impl Fn(T) + 'static {
        let session = self.clone();
        move |value| session.call(|window, home, work| action(window, home, work, value))
    }
}

pub fn bind(ui: &MainWindow, home_dir: PathBuf) -> super::preload::Downloads {
    super::chooser::bind(ui, &home_dir);
    super::romfs::bind(ui, home_dir.clone());
    super::bfres::bind(ui, home_dir.clone());
    // Written before any thread can look at Steam: a home that never asked is settled here.
    super::initialise_steam_access(&home_dir);
    let shortcut_home = home_dir.clone();
    thread::spawn(move || {
        if let Err(error) = super::steam::migrate_shortcuts(&shortcut_home) {
            eprintln!("Steam shortcut migration: {error}");
        }
    });
    #[cfg(windows)]
    {
        let path = home_dir.clone();
        thread::spawn(move || {
            if let Err(error) = super::windowed::repair_versions(&path) {
                eprintln!("Could not inspect installed builders: {error}");
            }
        });
    }
    let state = Arc::new(Mutex::new(Work::default()));
    let g = ui.global::<Game>();
    // (the game's 16 at once; the languages the profile's mods add once its builder says them)
    super::languages::set_models(ui);
    super::languages::refresh(ui, &home_dir, false);
    g.set_windows(cfg!(windows));
    let session = Rc::new(Bindings {
        window: ui.as_weak(),
        home: home_dir,
        work: state,
    });
    #[cfg(windows)]
    super::nvidia::windows::bind(ui);
    g.on_inspect_library(session.action(|ui, home, _| super::inspect_library(ui, home)));
    g.on_open_logs(session.action(|_, home, _| {
        open::that_detached(home.join("logs"))?;
        Ok(())
    }));
    g.on_file_name(|file| {
        Path::new(file.as_str())
            .file_name()
            .map_or_else(SharedString::default, |name| {
                name.to_string_lossy().as_ref().into()
            })
    });
    g.on_note_blocks(|markdown| {
        ModelRc::new(slint::VecModel::from(super::notes::blocks(&markdown)))
    });
    g.on_open_note_link(session.with_argument(|_, _, _, url: SharedString| {
        ensure!(
            super::notes::https(&url),
            "Only HTTPS links can be opened from release notes."
        );
        open::that_detached(url.as_str())?;
        Ok(())
    }));
    g.on_filter_notes(|entries, filter| {
        if filter == "All" {
            return entries;
        }
        let nightly = filter == "Nightly";
        ModelRc::new(entries.filter(move |entry| entry.tag.starts_with("nightly-") == nightly))
    });
    g.on_note_index(|entries, tag| {
        entries
            .iter()
            .position(|entry| entry.tag == tag)
            .map_or(if entries.row_count() == 0 { -1 } else { 0 }, |index| {
                index as i32
            })
    });
    let notes_home = session.home.clone();
    g.on_notes_for(move |tag, _generation| {
        let released = super::CATALOG
            .read()
            .unwrap()
            .as_ref()
            .map_or_else(SharedString::default, |c| c.notes(&tag).into());
        if !released.is_empty() || !tag.starts_with("pr-") {
            return released;
        }
        // (a pull request's version: its description, kept with its note when it was chosen)
        super::releases::pull_notes(&notes_home)
            .remove(tag.as_str())
            .map_or_else(SharedString::default, |note| note.body.into())
    });
    g.set_stable_available(super::STABLE_BUILDS_AVAILABLE);
    let cpu = crate::cpu::this_pc();
    g.set_cpu_prebuilt(cpu.runs_prebuilt());
    g.set_cpu_missing(cpu.missing().join(", ").into());
    if !cpu.runs_prebuilt() {
        g.set_track(super::default_track().into());
    }
    let home = session.home.clone();
    g.on_cpu_notice_seen(move || {
        if let Err(error) = home::patch_settings(&home, &json!({"oldCpuNoticeSeen":true})) {
            eprintln!("Could not remember the processor notice: {error:#}");
        }
    });
    g.on_buildable_release(|tag| super::selectable_release(&tag));
    g.on_get_started(session.action(|ui, home, work| {
        home::patch_settings(home, &json!({"setupVisited":true}))?;
        wizard::open(ui, home, work, wizard::Install::New)
    }));
    g.on_skip_setup(session.action(|window, home, _| {
        home::patch_settings(home, &json!({"setupVisited":true}))?;
        let g = window.global::<Game>();
        g.set_first_run(false);
        g.invoke_show_home();
        Ok(())
    }));
    g.on_begin_track(
        session.with_argument(|window, home, work, track: SharedString| {
            ensure!(
                matches!(
                    track.as_str(),
                    "Stable" | "Nightly" | "Earlier release" | "Main" | "Pull request" | "Offline"
                ),
                "Unknown release channel."
            );
            wizard::open(
                window,
                home,
                work,
                wizard::Install::Channel(track.to_string()),
            )
        }),
    );
    let work = session.work.clone();
    crate::preferences::bind_folders(ui, &session.home, move |ui, home| {
        refresh(ui, home);
        if ui.get_page() == crate::Page::Build {
            let g = ui.global::<Game>();
            let ctx = Context::load(home)?;
            g.set_build_location("".into());
            g.set_mod_review_needed(false);
            {
                let mut state = work.guard();
                state.prepared = None;
                state.check = Default::default();
                state.intent.relocate(&versions::listed(home)?)?;
                wizard::location(ui, &ctx, &state.intent);
            }
            g.set_step(crate::GameStep::Files);
            g.invoke_prepare_tools();
            g.invoke_schedule_check();
        }
        Ok(())
    });
    bind_builder(&g, &session);
    bind_reports(&ui.global::<crate::BuildReport>(), &session);
    bind_library(&g, &session);
    bind_upscalers(&g, &session);
    refresh(ui, &session.home);
    if home::settings(&session.home).is_ok_and(|s| s["checkUpdates"] != false) {
        check_updates(ui, &session.home, &session.work, false);
    }
    super::preload::Downloads(session.work.clone())
}

fn bind_builder(game: &Game<'_>, session: &Rc<Bindings>) {
    game.on_pick_offline(session.action(super::offline::pick));
    game.on_add_runtime_files(session.action(super::runtime_files::pick));
    game.on_open_runtime_download(session.with_argument(|_, _, _, url: SharedString| {
        // (only a vendor's archive on GitHub, as runtime_files names it)
        ensure!(
            url.starts_with("https://github.com/") && url.ends_with(".zip"),
            "Only a vendor's ZIP on GitHub can be opened here."
        );
        open::that_detached(url.as_str())?;
        Ok(())
    }));
    game.on_prepare_tools(session.action(|window, home, work| {
        keep_offered_streamline(&window.global::<Game>(), cfg!(windows));
        super::preload::start(window, home, work);
        Ok(())
    }));
    game.on_intro_words(|intro| super::labels(intro.split_whitespace().map(str::to_owned)));
    game.on_requirements_link(session.action(|_, _, _| {
        open::that_detached("https://github.com/Yeetbot159/Yeetshot/blob/main/docs/requirements/")?;
        Ok(())
    }));
    game.on_begin_build(
        session.action(|window, home, work| wizard::open(window, home, work, wizard::Install::New)),
    );
    game.on_schedule_check(session.action(|ui, home, work| {
        super::autocheck::schedule(ui, home, work, false);
        Ok(())
    }));
    game.on_retry_check(session.action(|ui, home, work| {
        super::autocheck::schedule(ui, home, work, true);
        Ok(())
    }));
    game.on_search_now(session.action(|ui, home, work| {
        super::autocheck::search_now(ui, home, work);
        Ok(())
    }));
    game.on_start(session.action(super::mod_review::build));
    game.on_save_nvidia_cache_choice(session.action(|ui, home, _| {
        let game = ui.global::<Game>();
        let warning = wizard::save_nvidia_cache_choice(home, game.get_nvidia_cache_on_build());
        game.set_nvidia_cache_save_warning(warning.into());
        Ok(())
    }));
    game.on_save_renderer_choice(session.action(|ui, home, _| {
        let game = ui.global::<Game>();
        let warning = wizard::save_renderer_choice(home, game.get_d3d12());
        game.set_status(warning.into());
        Ok(())
    }));
    game.on_save_wave16_choice(session.action(|ui, home, _| {
        let game = ui.global::<Game>();
        let warning = wizard::save_wave16_choice(home, game.get_wave16());
        game.set_status(warning.into());
        Ok(())
    }));
    game.on_save_optimised_memory_choice(session.action(|ui, home, _| {
        let game = ui.global::<Game>();
        let warning = wizard::save_optimised_memory_choice(home, game.get_optimised_memory());
        game.set_status(warning.into());
        Ok(())
    }));
    game.on_review_mods(session.action(super::mod_review::review));
    game.on_approve_mod_trust(session.action(super::mod_review::approve));
    game.on_cancel_mod_trust(session.action(super::mod_review::cancel));
    game.on_cancel_rebuild(session.action(super::launch::cancel_rebuild));
    game.on_cancel(session.action(|window, _, work| {
        work.guard().cancel.request();
        window.global::<Game>().set_play_after_build(false);
        window
            .global::<Game>()
            .set_status(crate::i18n::key("Stopping…").into());
        window.global::<Game>().set_status_error(false);
        Ok(())
    }));
    game.on_find_files(session.action(|window, _, _| {
        find_files(window);
        Ok(())
    }));
    game.on_update_version(session.with_argument(|window, home, work, play_after| {
        wizard::open(
            window,
            home,
            work,
            wizard::Install::Update {
                play_after,
                target: None,
            },
        )
    }));
    let bindings = session.clone();
    game.on_update_version_at(move |index, play_after| {
        bindings.call(|window, home, work| {
            let version = version_at(window, home, index)?;
            let tag = super::CATALOG
                .read()
                .unwrap()
                .as_ref()
                .and_then(|catalog| catalog.update_for(&version.tag))
                .context("Check for updates first.")?;
            wizard::open(
                window,
                home,
                work,
                wizard::Install::Update {
                    play_after,
                    target: Some((version, tag.into())),
                },
            )
        });
    });
}

fn module_page(window: &MainWindow) -> Result<crate::Page> {
    let game = window.global::<Game>();
    let page = window.get_page();
    // (the Build page's choices are read when the build starts: they may be made while the builder downloads and
    // the game file is checked, though not once the build runs)
    let preparing = page == crate::Page::Build && game.get_step() == crate::GameStep::Files;
    ensure!(
        matches!(page, crate::Page::Build | crate::Page::Versions)
            && (!game.get_busy() || preparing)
            && !game.get_playing()
            && !window.global::<crate::Preferences>().get_changing_folder(),
        "Wait until the game, build or folder change finishes before changing modules."
    );
    Ok(page)
}

/// The channel of the version the Build page would install, for the offers that depend on it.
fn wizard_channel(g: &Game<'_>) -> super::channel::Channel {
    use super::channel::Channel;
    let tag = g.get_install_tag();
    if !tag.is_empty() {
        return Channel::from_prefix(&tag);
    }
    match g.get_track().as_str() {
        "Nightly" => Channel::Nightly,
        "Main" => Channel::Main,
        "Pull request" => Channel::PullRequest,
        "Earlier release" => Channel::from_prefix(&g.get_release_choice()),
        "Offline" => Channel::from_prefix(&g.get_offline_tag()),
        _ => Channel::Stable,
    }
}

/// The Build page's choice of Streamline stands only on a channel that offers it (checked on a change of
/// channel or release).
fn keep_offered_streamline(g: &Game<'_>, windows: bool) {
    if !super::licenses::streamline_offered(windows, wizard_channel(g)) {
        g.set_streamline(false);
    }
}

thread_local! {
    /// The version folder whose dialog (DLSS's or Streamline's) asked its builder about Streamline, for the answer
    /// that comes later.
    static STREAMLINE_ASKED: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// The dialogs' `streamline-support` for a builder that can place Streamline (`Some(true)`), can't
/// (`Some(false)`: greyed, and it says so) or is not known yet (greyed, without saying why).
fn streamline_support(can: Option<bool>) -> i32 {
    match can {
        None => 0,
        Some(true) => 1,
        Some(false) => 2,
    }
}

/// Show whether the builder of the version at `folder` can place Streamline: what an earlier `info` of it said,
/// else asked in the background (a builder of another protocol lists nothing, so it can't).
fn show_streamline_support(window: &MainWindow, home: &Path, folder: &Path) {
    let g = window.global::<Game>();
    let exe = folder.join(super::process::executable());
    STREAMLINE_ASKED.with_borrow_mut(|asked| *asked = Some(folder.to_owned()));
    let known = super::builder_cli::known_can(&exe, "streamline");
    g.set_streamline_support(streamline_support(known));
    if known.is_some() {
        return;
    }
    let weak = window.as_weak();
    let home = home.to_owned();
    let folder = folder.to_owned();
    std::thread::spawn(move || {
        let asked = super::process::Context::load(&home)
            .and_then(|ctx| super::builder_cli::can(&ctx, &exe, "streamline"));
        let Ok(can) = asked else {
            return;
        };
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if STREAMLINE_ASKED.with_borrow(|asked| asked.as_deref() == Some(folder.as_path())) {
                ui.global::<Game>()
                    .set_streamline_support(streamline_support(Some(can)));
            }
        });
    });
}

/// Turn Frame Generation through Streamline on or off where its dialog was opened: the version it was opened
/// for (Versions), or the build about to start (Build).
fn set_streamline(
    window: &MainWindow,
    home: &Path,
    reviewed: &Option<PathBuf>,
    on: bool,
) -> Result<()> {
    let page = module_page(window)?;
    let g = window.global::<Game>();
    if let Some(folder) = reviewed {
        ensure!(
            page == crate::Page::Versions,
            "Open the module again for the selected installation."
        );
        let _lease = super::move_lease(home)?;
        let v = inspected_version(window, home)?;
        ensure!(
            &v.folder == folder,
            "The selected installation changed. Open the module again."
        );
        crate::players::ensure_paths_idle(&[folder])?;
        versions::set_streamline(home, folder, on)?;
        refresh(window, home);
    } else {
        ensure!(
            page == crate::Page::Build,
            "Open the module again for the current build."
        );
        ensure!(!on || g.get_dlss(), "Enable NVIDIA DLSS first.");
        g.set_streamline(on);
    }
    g.set_streamline_checked(on);
    Ok(())
}

/// The licence a dialog asks for: a module's, or Streamline's (`streamline`), which has a dialog of its own
/// without being a module.
fn dialog_license(key: &str) -> Result<super::licenses::License> {
    Ok(if key == "streamline" {
        *super::licenses::STREAMLINE
    } else {
        super::licenses::for_module(key, cfg!(windows))?
    })
}

/// Opens (or shows again) a module's dialog for the page it is asked from, with its state as saved: the Build
/// page's choices, or the inspected installation's. Streamline's dialog (`streamline`) opens only where DLSS
/// is on and offers it.
fn show_license(
    window: &MainWindow,
    home: &Path,
    key: &str,
    target: &std::cell::RefCell<Option<PathBuf>>,
) -> Result<()> {
    let page = module_page(window)?;
    let g = window.global::<Game>();
    let license = dialog_license(key)?;
    let settings = home::settings(home)?;
    let streamline = key == "streamline";
    // Streamline's dialog reads DLSS's state: it goes with that module.
    let module = if streamline { "dlss" } else { key };
    let (version, active, library, offered, checked) = if page == crate::Page::Versions {
        let v = inspected_version(window, home)?;
        let active = v.modules()?.contains(&module);
        let offered = module == "dlss"
            && super::licenses::streamline_offered(
                cfg!(windows),
                super::channel::Channel::from_prefix(&v.tag),
            );
        if offered {
            show_streamline_support(window, home, &v.folder);
        }
        // Its own copy, else the player's pick, else (no pick saved, or it is gone) another version's copy.
        let lib = super::upscaler::library_for(&v.folder)
            .map(|library| (library, None))
            .or_else(|| {
                super::upscaler::for_new_version(
                    home,
                    settings["fsrLibraryPath"].as_str().map(Path::new),
                )
                .filter(|(library, _)| library.is_file())
            });
        (
            Some(v.folder.clone()),
            active,
            lib,
            offered,
            // As Play reads it: a choice without the licence accepted is not taken.
            v.streamline() && versions::accepted_streamline(&settings),
        )
    } else {
        let active = match module {
            "dlss" => g.get_dlss(),
            "fsr4" => g.get_fsr(),
            _ => g.get_xess(),
        };
        (
            None,
            active,
            Some((
                PathBuf::from(g.get_fsr_library().as_str()),
                Some(g.get_fsr_library_kept().to_string()),
            )),
            module == "dlss"
                && super::licenses::streamline_offered(cfg!(windows), wizard_channel(&g)),
            g.get_streamline(),
        )
    };
    let checked = offered && checked;
    ensure!(
        !streamline || offered,
        "Frame Generation through Streamline is unavailable for this installation."
    );
    ensure!(!streamline || active, "Enable NVIDIA DLSS first.");
    let required = settings[license.setting] != true;
    // Streamline's dialog comes unasked once DLSS is accepted: its licence text is open as long as it asks for it.
    let expanded = license.first_view(home)? || (streamline && required);
    g.set_license_installed(version.is_some());
    g.set_streamline_offered(offered);
    g.set_streamline_checked(checked);
    *target.borrow_mut() = version;
    g.set_license_active(if streamline { checked } else { active });
    let (library, kept_by) = library.unzip();
    g.set_license_library(
        library
            .as_deref()
            .and_then(Path::to_str)
            .unwrap_or_default()
            .into(),
    );
    g.set_license_library_picked(false);
    g.set_license_library_kept(kept_by.flatten().unwrap_or_default().into());
    g.set_license_required(required);
    g.set_license_text(license.summary.into());
    g.set_license_document(license.document.into());
    g.set_license_expanded(expanded);
    g.set_license(key.into());
    Ok(())
}

/// What the FSR 4 dialog does with the file its chooser gave.
fn pick_library(window: &MainWindow, work: &super::jobs::SharedWork, path: PathBuf) -> Result<()> {
    super::upscaler::open_library(&path)?;
    let g = window.global::<Game>();
    g.set_license_library(path.to_string_lossy().as_ref().into());
    g.set_license_library_kept(SharedString::default());
    g.set_license_library_picked(true);
    work.guard().library_pick = Some(path);
    Ok(())
}

fn bind_upscalers(game: &Game<'_>, session: &Rc<Bindings>) {
    let reviewed = Rc::new(std::cell::RefCell::new(None::<PathBuf>));
    let target = reviewed.clone();
    game.on_choose_library(session.action(|window, _, work| {
        module_page(window)?;
        let g = window.global::<Game>();
        ensure!(
            !cfg!(windows) && g.get_license() == "fsr4",
            "Open the FSR module first."
        );
        if let Some(path) = rfd::FileDialog::new()
            .set_title(crate::i18n::now("Choose your Vulkan FSR 4 library"))
            .add_filter("Vulkan FSR 4 library", &["so"])
            .pick_file()
        {
            pick_library(window, work, path)?;
        }
        Ok(())
    }));
    game.on_ask_license(
        session.with_argument(move |window, home, _, key: SharedString| {
            show_license(window, home, key.as_str(), &target)
        }),
    );
    game.on_open_license(session.action(|window, _, _| {
        let key = window.global::<Game>().get_license();
        if let Some(url) = dialog_license(&key)?.source {
            open::that_detached(url)?;
        }
        Ok(())
    }));
    game.on_accept_license(session.action(move |window, home, work| {
        let page = module_page(window)?;
        let g = window.global::<Game>();
        let key = g.get_license();
        let active = g.get_license_active();
        let picked = key == "fsr4" && !cfg!(windows) && g.get_license_library_picked();
        // The button reads Save, not Disable: FSR 4 is on and a library was chosen.
        let repicked = picked && active;
        let enable = !active || repicked;
        if key == "streamline" {
            // Not a module: its licence is the launcher's to record (each profile gets its receipt before a build
            // or play takes it), and the choice is the inspected version's, or the build's about to start.
            // Turned on only for a builder known to place it, as the dialog's button says.
            ensure!(
                !enable || !g.get_license_installed() || g.get_streamline_support() == 1,
                "This version's builder can't add Streamline yet. Update the version to use it."
            );
            // The choice first: where it can't be saved (the game is running), no licence is recorded. A choice
            // without its licence is not taken.
            let folder = reviewed.borrow().clone();
            set_streamline(window, home, &folder, enable)?;
            if enable {
                let recorded = home::patch_settings(
                    home,
                    &json!({(super::licenses::STREAMLINE.setting): true}),
                );
                if recorded.is_err() && folder.is_none() {
                    // The Build page's choice stands only with its licence: its build would refuse it.
                    g.set_streamline(false);
                    g.set_streamline_checked(false);
                }
                recorded?;
                g.set_license_required(false);
            }
            g.set_license("".into());
            return Ok(());
        }
        let license = super::licenses::for_module(&key, cfg!(windows))?;
        let path = g.get_license_library();
        // A chosen file by its own path: the dialog's text loses what isn't Unicode in a name.
        let source = match work.guard().library_pick.clone() {
            Some(chosen) if picked => chosen,
            _ => PathBuf::from(path.as_str()),
        };
        let source = source.as_path();
        let fsr = key == "fsr4" && !cfg!(windows) && enable;
        if fsr {
            super::upscaler::open_library(source)?;
        }
        let selected = reviewed.borrow().clone();
        if let Some(folder) = selected {
            ensure!(
                page == crate::Page::Versions,
                "Open the module again for the selected installation."
            );
            let _lease = super::move_lease(home)?;
            let v = inspected_version(window, home)?;
            ensure!(
                v.folder == folder,
                "The selected installation changed. Open the module again."
            );
            crate::players::ensure_paths_idle(&[&folder])?;
            let mut modules = v.modules()?;
            ensure!(
                modules.contains(&key.as_str()) == active,
                "The module settings changed. Open the module again."
            );
            if repicked {
                // The module stays on, so only its copy changes: the last write that can fail, so a refused Save
                // leaves the old copy.
                home::patch_settings(home, &json!({(license.setting):true}))?;
                super::upscaler::pin(&folder, source)?;
            } else {
                if fsr {
                    super::upscaler::pin(&folder, source)?;
                }
                modules.retain(|k| *k != key.as_str());
                if enable {
                    modules.push(&key);
                }
                if enable {
                    home::patch_settings(home, &json!({(license.setting):true}))?;
                }
                versions::set_modules(home, &v.folder, &modules)?;
            }
            refresh(window, home);
        } else {
            ensure!(
                page == crate::Page::Build,
                "Open the module again for the current build."
            );
            // The build and the settings hold the library as text.
            ensure!(
                !fsr || source.to_str().is_some(),
                "The launcher can't store this library's path. Rename the file or its folder."
            );
            if enable {
                home::patch_settings(home, &json!({(license.setting):true}))?;
            }
            if fsr {
                // The player's own pick only: a copy another version keeps stands in for it, never replaces it.
                if work.guard().intent.instance().is_none()
                    && g.get_license_library_kept().is_empty()
                {
                    home::patch_settings(home, &json!({"fsrLibraryPath":source}))?;
                }
                g.set_fsr_library(path);
                g.set_fsr_library_kept(g.get_license_library_kept());
                // The build's complaint that there was none is answered; any other message stays.
                if g.get_status() == crate::i18n::now("Choose your Vulkan FSR 4 library").as_str() {
                    g.set_status("".into());
                }
            }
            set_upscaler(&g, &key, enable);
        }
        // DLSS just turned on where Streamline is offered: the dialog becomes Streamline's, unless the inspected
        // version's builder is known not to place it.
        let unusable = g.get_license_installed() && g.get_streamline_support() == 2;
        if key == "dlss" && enable && g.get_streamline_offered() && !unusable {
            // DLSS's change is saved: if Streamline's dialog can't be shown, this one closes rather than offer
            // DLSS a second time.
            let shown = show_license(window, home, "streamline", &reviewed);
            if shown.is_err() {
                g.set_license("".into());
            }
            return shown;
        }
        g.set_license("".into());
        Ok(())
    }));
}

fn version_at(window: &MainWindow, home: &Path, index: i32) -> Result<versions::Version> {
    let row = window
        .global::<Game>()
        .get_version_rows()
        .row_data(usize::try_from(index)?)
        .context("Choose a version.")?;
    versions::listed(home)?
        .into_iter()
        .find(|v| v.id == row.id.as_str())
        .context("This version is no longer in the library.")
}

pub(super) fn inspected_version(window: &MainWindow, home: &Path) -> Result<versions::Version> {
    let id = window.global::<Game>().get_inspected_version();
    if id.is_empty() {
        return versions::selected(home, None);
    }
    versions::listed(home)?
        .into_iter()
        .find(|v| v.id == id.as_str())
        .context("This version is no longer in the library.")
}

fn activate_version(window: &MainWindow, home: &Path, index: i32) -> Result<()> {
    let v = version_at(window, home, index)?;
    versions::remember(home, &v, false)?;
    window.global::<Game>().set_inspected_version(v.id.into());
    window.global::<Game>().set_status("".into());
    window.global::<Game>().set_status_error(false);
    refresh(window, home);
    Ok(())
}

fn bind_library(game: &Game<'_>, session: &Rc<Bindings>) {
    game.on_select_version(
        session.with_argument(|window, home, _, index| activate_version(window, home, index)),
    );
    game.on_inspect_version(session.with_argument(|window, home, _, index| {
        let inspected = version_at(window, home, index)?;
        window
            .global::<Game>()
            .set_inspected_version(inspected.id.into());
        refresh(window, home);
        Ok(())
    }));
    game.on_play_version(session.with_argument(|window, home, work, index| {
        // (every Play of the page comes here: none while files are added to the cache, which it would build without)
        ensure!(
            !window.global::<Game>().get_runtime_files_busy(),
            "Wait for the files you added to be checked."
        );
        activate_version(window, home, index)?;
        work.guard().finished_build = None;
        super::mod_review::play(window, home, work)
    }));
    game.on_open_folder(session.action(|window, home, _| {
        let v = inspected_version(window, home)?;
        open::that_detached(v.folder)?;
        Ok(())
    }));
    game.on_open_versions_folder(session.action(|_, home, _| {
        let folder = super::install_root(home, &home::settings(home)?);
        std::fs::create_dir_all(&folder).context("Could not prepare the versions folder.")?;
        open::that_detached(folder).context("Could not open the versions folder.")?;
        Ok(())
    }));
    game.on_play(session.action(|ui, home, work| {
        work.guard().finished_build = None;
        super::mod_review::play(ui, home, work)
    }));
    game.on_play_completed_build(session.action(super::mod_review::play));
    game.on_check_updates(session.action(|window, home, work| {
        check_updates(window, home, work, true);
        Ok(())
    }));
    game.on_version_check_age(|checked, _tick| {
        checked.as_str().parse::<i64>().map_or(0, |timestamp| {
            let seconds = chrono::Utc::now().timestamp().saturating_sub(timestamp);
            i32::try_from(seconds.max(0) / 60).unwrap_or(i32::MAX)
        })
    });
    game.on_remove(session.action(|window, home, work| {
        let v = inspected_version(window, home)?;
        request_removal(window, work, v);
        Ok(())
    }));
    game.on_remove_folder(
        session.with_argument(|window, home, work, folder: SharedString| {
            let p = window.global::<crate::Preferences>();
            match versions::removal_target(home, Path::new(folder.as_str())) {
                Ok(version) => request_removal(window, work, version),
                Err(error) => p.set_status(format!("{error:#}").into()),
            }
            Ok(())
        }),
    );
    game.on_confirm_remove(session.action(|window, home, work| {
        let g = window.global::<Game>();
        let own = if g.get_removal_own_profile() && g.get_removal_delete_own_profile() {
            versions::OwnProfile::Remove
        } else {
            versions::OwnProfile::Keep
        };
        let v = work
            .guard()
            .pending_removal
            .clone()
            .context("Choose a version.")?;
        let dir = home.to_owned();
        worker(window, home, work, move |_, _| {
            let kept = versions::delete(&dir, &v, own).inspect_err(|_| {
                crate::diagnostics::event("Version removal did not complete");
            })?;
            Ok(Progress::Removed(kept))
        });
        Ok(())
    }));
    game.on_steam_shortcut(session.with_argument(|window, home, work, remove| {
        let v = inspected_version(window, home)?;
        let ctx = Context::load(home)?;
        worker(window, home, work, move |cancel, progress| {
            Ok(Progress::Message(steam::shortcut(
                &ctx, &v.folder, remove, cancel, progress,
            )?))
        });
        Ok(())
    }));
}

fn request_removal(
    window: &MainWindow,
    work: &super::jobs::SharedWork,
    version: versions::Version,
) {
    let g = window.global::<Game>();
    g.set_removal_tag(version.tag.as_str().into());
    g.set_removal_folder(home::display(&version.folder).into());
    g.set_removal_own_profile(versions::has_own_profile(&version.folder));
    g.set_removal_delete_own_profile(false);
    work.guard().pending_removal = Some(version);
    g.set_status("".into());
    g.set_status_error(false);
    g.set_confirming_removal(true);
}

fn bind_reports(game: &crate::BuildReport<'_>, session: &Rc<Bindings>) {
    game.on_preview_report(session.action(|window, _, work| {
        let report = work
            .guard()
            .report
            .clone()
            .context("No failed build is selected.")?;
        window
            .global::<crate::BuildReport>()
            .set_report_preview(report.into());
        Ok(())
    }));
    game.on_save_diagnostic(session.action(|window, _, _| {
        if let Some(file) = rfd::FileDialog::new()
            .set_title(crate::i18n::now("Save local launcher diagnostics"))
            .set_file_name("longshot-launcher-diagnostics.txt")
            .save_file()
        {
            crate::diagnostics::save(&file)?;
            window
                .global::<crate::BuildReport>()
                .set_report_status(crate::i18n::now("Diagnostics saved.").into());
        }
        Ok(())
    }));
    game.on_send_report(session.action(|window, _, work| {
        let g = window.global::<crate::BuildReport>();
        ensure!(
            window.global::<Game>().get_step() == crate::GameStep::Problem
                && !g.get_reporting()
                && !g.get_report_sent(),
            "No report is waiting to be sent."
        );
        let report = work
            .guard()
            .report
            .clone()
            .context("No failed build is selected.")?;
        ensure!(
            g.get_report_preview().as_str() == report,
            "Preview the report before sending."
        );
        g.set_reporting(true);
        g.set_report_status(crate::i18n::now("Sending…").into());
        let weak = window.as_weak();
        thread::spawn(move || {
            let result = super::report::send(&report);
            let _ = weak.upgrade_in_event_loop(move |window| {
                let g = window.global::<crate::BuildReport>();
                if g.get_report_preview().as_str() != report {
                    return;
                }
                g.set_reporting(false);
                match result {
                    Ok(()) => {
                        g.set_report_sent(true);
                        g.set_report_status(crate::i18n::now("Sent to the Longshot team.").into());
                    }
                    Err(e) => g.set_report_status(format!("Could not send the report: {e}").into()),
                }
            });
        });
        Ok(())
    }));
}

#[cfg(test)]
mod module_tests {
    use super::*;
    use slint::platform::{
        Platform, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    };

    /// FSR 4 can be on with no library saved (an update remembers the module, not the pick), and the dialog of a
    /// module that is on offered only Disable: a library picked there was thrown away, and the build refused.
    #[cfg(not(windows))]
    #[test]
    fn a_library_picked_while_fsr4_is_on_is_saved() -> Result<()> {
        use std::os::unix::ffi::OsStrExt;
        // In its own process, where no running game is found: saving to a version asks that.
        let Some(scratch) = std::env::var_os("LONGSHOT_TEST_FSR_PICK_ROOT") else {
            let sandbox = tempfile::tempdir()?;
            let status = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "game::actions::module_tests::a_library_picked_while_fsr4_is_on_is_saved",
                    "--nocapture",
                ])
                .env("LONGSHOT_TEST_FSR_PICK_ROOT", sandbox.path())
                .env("LONGSHOT_TEST_PLAYER_PROCESSES", "none")
                .status()?;
            ensure!(status.success(), "The isolated library test failed.");
            return Ok(());
        };
        struct Display;
        impl Platform for Display {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
                Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
            }
        }
        slint::platform::set_platform(Box::new(Display)).unwrap();
        let home = Path::new(&scratch);
        let tag = "nightly-32-12345678";
        let instance = home.join("versions").join(tag);
        crate::game::fake_listed_version(&instance, tag)?;
        let profile = home.join("profiles/default");
        std::fs::create_dir_all(&profile)?;
        home::patch_settings(home, &json!({"currentProfile":"default"}))?;
        home::write_json(
            &profile.join("profile.json"),
            &json!({"v":1,"name":"Player","version":tag}),
        )?;
        let first = home.join("first.so");
        std::fs::write(&first, b"\x7fELF\x02first")?;
        let first_text = first.to_str().unwrap();
        let second = home.join("second.so");
        std::fs::write(&second, b"\x7fELF\x02second")?;

        let ui = MainWindow::new()?;
        let game = ui.global::<Game>();
        let session = Rc::new(Bindings {
            window: ui.as_weak(),
            home: home.into(),
            work: Default::default(),
        });
        bind_upscalers(&game, &session);
        bind_library(&game, &session);

        // The Build page, FSR 4 on and no library.
        ui.set_page(crate::Page::Build);
        game.set_fsr(true);
        game.invoke_ask_license("fsr4".into());
        assert!(game.get_license_active());
        pick_library(&ui, &session.work, first.clone())?; // Choose FSR 4 library
        game.set_status(crate::i18n::now("Choose your Vulkan FSR 4 library").into());
        game.invoke_accept_license();
        assert!(game.get_license().is_empty(), "{}", game.get_status());
        assert!(game.get_status().is_empty(), "{}", game.get_status());
        assert!(game.get_fsr());
        assert_eq!(game.get_fsr_library(), first_text);
        assert_eq!(home::settings(home)?["fsrLibraryPath"], first_text);
        // Opened again with nothing picked, the button still turns it off.
        game.invoke_ask_license("fsr4".into());
        game.invoke_accept_license();
        assert!(!game.get_fsr());

        // An installed version with FSR 4 on and no copy of its own shows the saved library: choosing that same
        // file is still a Save, which gives the version its copy.
        versions::set_modules(home, &instance, &["fsr4"])?;
        refresh(&ui, home);
        ui.set_page(crate::Page::Versions);
        game.invoke_inspect_version(0);
        game.invoke_ask_license("fsr4".into());
        assert!(game.get_license_active(), "{}", game.get_status());
        assert_eq!(game.get_license_library(), first_text);
        pick_library(&ui, &session.work, first.clone())?;
        game.invoke_accept_license();
        assert!(game.get_license().is_empty(), "{}", game.get_status());
        assert_eq!(inspected_version(&ui, home)?.modules()?, ["fsr4"]);
        let copy = instance.join(crate::game::upscaler::LIBRARY);
        assert_eq!(std::fs::read(&copy)?, b"\x7fELF\x02first");

        // A name that isn't Unicode: copied from the file itself, but not something a build can be given.
        let odd = home.join(std::ffi::OsStr::from_bytes(b"odd-\xff.so"));
        std::fs::write(&odd, b"\x7fELF\x02odd")?;
        for (library, bytes) in [(&second, &b"second"[..]), (&odd, &b"odd"[..])] {
            game.invoke_ask_license("fsr4".into());
            pick_library(&ui, &session.work, library.clone())?;
            game.invoke_accept_license();
            assert!(game.get_license().is_empty(), "{}", game.get_status());
            assert_eq!(std::fs::read(&copy)?, [b"\x7fELF\x02", bytes].concat());
        }
        ui.set_page(crate::Page::Build);
        game.set_fsr(true);
        game.invoke_ask_license("fsr4".into());
        pick_library(&ui, &session.work, odd)?;
        game.invoke_accept_license();
        assert_eq!(game.get_license(), "fsr4");
        assert!(
            game.get_status().contains("can't store"),
            "{}",
            game.get_status()
        );
        assert_eq!(game.get_fsr_library(), first_text);
        Ok(())
    }

    #[test]
    fn inspecting_a_version_preserves_activation_and_targets_its_modules() -> Result<()> {
        struct Display;
        impl Platform for Display {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
                Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
            }
        }
        slint::platform::set_platform(Box::new(Display)).unwrap();
        let scratch = tempfile::tempdir()?;
        let home = scratch.path();
        let tag = "nightly-32-12345678";
        let instance = home.join("versions").join(tag);
        crate::game::fake_listed_version(&instance, tag)?;
        let other_tag = "nightly-34-abcdef01";
        let other = home.join("versions").join(other_tag);
        crate::game::fake_listed_version(&other, other_tag)?;
        let stable_tag = "v3.2.0";
        crate::game::fake_listed_version(&home.join("versions").join(stable_tag), stable_tag)?;
        let profile = home.join("profiles/default");
        std::fs::create_dir_all(&profile)?;
        home::write_json(
            &home.join("settings.json"),
            &json!({"format":2,"currentProfile":"default"}),
        )?;
        home::write_json(
            &profile.join("profile.json"),
            &json!({"v":1,"name":"Player","version":tag}),
        )?;

        let ui = MainWindow::new()?;
        let game = ui.global::<Game>();
        let session = Rc::new(Bindings {
            window: ui.as_weak(),
            home: home.into(),
            work: Default::default(),
        });
        bind_upscalers(&game, &session);
        bind_library(&game, &session);
        refresh(&ui, home);
        ui.set_page(crate::Page::Versions);
        let other_index = game
            .get_version_rows()
            .iter()
            .position(|row| row.tag == other_tag)
            .unwrap() as i32;
        game.invoke_inspect_version(other_index);
        assert_eq!(game.get_inspected_index(), other_index);
        assert_eq!(versions::selected(home, None)?.tag, tag);
        game.set_busy(true);
        game.invoke_ask_license("dlss".into());
        assert!(game.get_license().is_empty());
        game.set_busy(false);
        game.invoke_ask_license("dlss".into());
        assert_eq!(game.get_license(), "dlss");
        assert!(!game.get_license_active());
        game.set_license("".into()); // Dismiss before consent.
        assert!(versions::selected(home, None)?.modules()?.is_empty());
        game.invoke_ask_license("dlss".into());
        assert!(!game.get_license_expanded());
        game.invoke_accept_license();
        assert!(versions::selected(home, None)?.modules()?.is_empty());
        assert_eq!(inspected_version(&ui, home)?.modules()?, ["dlss"]);
        assert!(!game.get_dlss());
        // Where Streamline is offered (Windows), accepting DLSS turns the dialog into Streamline's own, which asks
        // for its licence with the text open; elsewhere it closes.
        assert_eq!(
            game.get_license(),
            if cfg!(windows) { "streamline" } else { "" },
            "{}",
            game.get_status()
        );
        if cfg!(windows) {
            assert!(!game.get_license_active());
            assert!(game.get_license_required());
            assert!(game.get_license_expanded());
            assert!(game.get_license_installed());
            game.set_license("".into()); // Close: DLSS stays on, Streamline off.
        }
        assert!(!inspected_version(&ui, home)?.streamline());
        assert_eq!(inspected_version(&ui, home)?.modules()?, ["dlss"]);
        game.invoke_ask_license("dlss".into());
        assert_eq!(game.get_license(), "dlss");
        assert!(game.get_license_active());
        // DLSS's dialog leads to Streamline's on Windows only, for the inspected version alone.
        assert_eq!(game.get_streamline_offered(), cfg!(windows));
        assert!(game.get_license_installed());
        assert!(!game.get_streamline_checked());
        game.invoke_ask_license("streamline".into());
        if cfg!(windows) {
            assert_eq!(game.get_license(), "streamline", "{}", game.get_status());
            assert!(game.get_license_required());
            assert!(game.get_license_expanded());
            assert!(home::settings(home)?["streamlineLicense"].is_null());
            // Where the choice can't be saved (another version is inspected by now), no licence is recorded either.
            game.set_streamline_support(1);
            let first_index = game
                .get_version_rows()
                .iter()
                .position(|row| row.tag == tag)
                .unwrap() as i32;
            game.invoke_inspect_version(first_index);
            game.invoke_accept_license();
            assert!(!inspected_version(&ui, home)?.streamline());
            game.invoke_inspect_version(other_index);
            assert_eq!(game.get_license(), "streamline");
            assert!(!inspected_version(&ui, home)?.streamline());
            assert!(home::settings(home)?["streamlineLicense"].is_null());
            // Nor for a builder that can't place it, or that hasn't answered yet.
            for support in [0, 2] {
                game.set_streamline_support(support);
                game.invoke_accept_license();
                assert_eq!(game.get_license(), "streamline");
                assert!(!inspected_version(&ui, home)?.streamline());
                assert!(home::settings(home)?["streamlineLicense"].is_null());
            }
            game.set_streamline_support(1);
            game.invoke_accept_license();
            assert!(game.get_license().is_empty(), "{}", game.get_status());
            assert_eq!(home::settings(home)?["streamlineLicense"], true);
            assert!(inspected_version(&ui, home)?.streamline());
            assert_eq!(inspected_version(&ui, home)?.modules()?, ["dlss"]);
            assert!(!versions::selected(home, None)?.streamline());
            // Opened again: on, and the same button turns it off, then on without asking for the licence again.
            game.invoke_ask_license("dlss".into());
            assert!(game.get_streamline_checked());
            game.invoke_ask_license("streamline".into());
            assert!(game.get_license_active());
            assert!(!game.get_license_required());
            assert!(!game.get_license_expanded());
            game.invoke_accept_license();
            assert!(game.get_license().is_empty(), "{}", game.get_status());
            assert!(!inspected_version(&ui, home)?.streamline());
            assert_eq!(inspected_version(&ui, home)?.modules()?, ["dlss"]);
            game.invoke_ask_license("streamline".into());
            assert!(!game.get_license_active());
            assert!(!game.get_license_required());
            game.set_streamline_support(1);
            game.invoke_accept_license();
            assert!(inspected_version(&ui, home)?.streamline());
            game.invoke_ask_license("dlss".into());
            assert!(game.get_streamline_checked());
        } else {
            // Not offered: Streamline's dialog doesn't open.
            assert_eq!(game.get_license(), "dlss");
        }
        game.set_playing(true);
        game.invoke_accept_license();
        assert_eq!(inspected_version(&ui, home)?.modules()?, ["dlss"]);
        game.set_playing(false);
        game.invoke_accept_license();
        assert!(inspected_version(&ui, home)?.modules()?.is_empty());
        // Disabling DLSS turns Streamline off with it (turned on above on Windows), and closes the dialog.
        assert!(!inspected_version(&ui, home)?.streamline());
        assert!(game.get_license().is_empty());
        // Without DLSS, Streamline's dialog doesn't open.
        game.invoke_ask_license("streamline".into());
        assert!(game.get_license().is_empty());
        // Another module's dialog closes once accepted.
        game.invoke_ask_license("fsr4".into());
        if cfg!(windows) {
            game.invoke_accept_license();
            assert!(game.get_license().is_empty(), "{}", game.get_status());
            assert_eq!(inspected_version(&ui, home)?.modules()?, ["fsr4"]);
            game.invoke_ask_license("fsr4".into());
            game.invoke_accept_license();
            assert!(inspected_version(&ui, home)?.modules()?.is_empty());
            // DLSS turned on again: Streamline's dialog comes back, its licence already accepted.
            game.invoke_ask_license("dlss".into());
            game.invoke_accept_license();
            assert_eq!(game.get_license(), "streamline", "{}", game.get_status());
            assert!(!game.get_license_required());
            assert!(!game.get_license_active());
            game.set_license("".into());
            game.invoke_ask_license("dlss".into());
            game.invoke_accept_license();
            assert!(inspected_version(&ui, home)?.modules()?.is_empty());
            // A version whose builder is known not to place Streamline: accepting DLSS closes the dialog too.
            game.invoke_ask_license("dlss".into());
            game.set_streamline_support(2);
            game.invoke_accept_license();
            assert!(game.get_license().is_empty(), "{}", game.get_status());
            assert_eq!(inspected_version(&ui, home)?.modules()?, ["dlss"]);
            game.invoke_ask_license("dlss".into());
            game.invoke_accept_license();
            assert!(inspected_version(&ui, home)?.modules()?.is_empty());
        }
        game.set_license("".into());
        // A Stable version doesn't offer Streamline: accepting DLSS there closes the dialog.
        let stable_index = game
            .get_version_rows()
            .iter()
            .position(|row| row.tag == stable_tag)
            .unwrap() as i32;
        game.invoke_inspect_version(stable_index);
        game.invoke_ask_license("dlss".into());
        assert!(!game.get_streamline_offered());
        game.invoke_accept_license();
        assert!(game.get_license().is_empty(), "{}", game.get_status());
        assert_eq!(inspected_version(&ui, home)?.modules()?, ["dlss"]);
        // Nor does Streamline's own dialog open there, with DLSS on.
        game.invoke_ask_license("streamline".into());
        assert!(game.get_license().is_empty());
        game.invoke_inspect_version(other_index);
        game.invoke_select_version(other_index);
        // The selected version moves to the top of the list.
        assert_eq!(game.get_selected(), 0);
        assert_eq!(game.get_version_rows().row_data(0).unwrap().tag, other_tag);
        assert_eq!(versions::selected(home, None)?.tag, other_tag);

        ui.set_page(crate::Page::Settings);
        ui.global::<crate::Preferences>()
            .set_section(crate::SettingsGroup::Storage);
        // A box ticked for an earlier dialog never carries over: a plain Remove keeps the version's own profile.
        game.set_removal_delete_own_profile(true);
        game.invoke_remove_folder(instance.to_str().unwrap().into());
        assert_eq!(game.get_removal_tag(), tag);
        assert!(game.get_confirming_removal());
        assert!(!game.get_removal_delete_own_profile());
        assert_eq!(
            session
                .work
                .guard()
                .pending_removal
                .as_ref()
                .unwrap()
                .folder,
            instance
        );
        assert_eq!(versions::selected(home, None)?.tag, other_tag);

        // While the Build page prepares (the builder downloading, the files checked), its modules can be chosen;
        // once the build runs, not.
        ui.set_page(crate::Page::Build);
        game.set_busy(true);
        for (step, opens) in [
            (crate::GameStep::Files, true),
            (crate::GameStep::Building, false),
        ] {
            game.set_step(step);
            game.set_license("".into());
            game.invoke_ask_license("dlss".into());
            assert_eq!(
                !game.get_license().is_empty(),
                opens,
                "{}",
                game.get_status()
            );
        }
        game.set_license("".into());
        game.set_busy(false);
        game.set_step(crate::GameStep::Files);
        ui.set_page(crate::Page::Versions);

        // The Build page: its DLSS card carries the choice, and turning DLSS off clears it.
        game.set_dlss(true);
        game.set_streamline(true);
        set_upscaler(&game, "dlss", false);
        assert!(!game.get_streamline());
        // Its channel, for the offer: the tag being updated, else the track and the release picked.
        use super::super::channel::Channel;
        game.set_install_tag("".into());
        for (track, release, channel) in [
            ("Stable", "", Channel::Stable),
            ("Nightly", "", Channel::Nightly),
            ("Main", "", Channel::Main),
            ("Pull request", "", Channel::PullRequest),
            ("Earlier release", "v3.2.0", Channel::Stable),
            ("Earlier release", "nightly-42-aa", Channel::Nightly),
        ] {
            game.set_track(track.into());
            game.set_release_choice(release.into());
            assert!(wizard_channel(&game) == channel, "{track} {release}");
        }
        game.set_install_tag("pr-7-0123abcd".into());
        game.set_track("Stable".into());
        assert!(wizard_channel(&game) == Channel::PullRequest);
        // A change of channel keeps the choice where it is offered, and clears it elsewhere.
        game.set_streamline(true);
        keep_offered_streamline(&game, true);
        assert!(game.get_streamline());
        game.set_install_tag("".into());
        keep_offered_streamline(&game, true);
        assert!(!game.get_streamline());
        game.set_track("Nightly".into());
        game.set_streamline(true);
        keep_offered_streamline(&game, false);
        assert!(!game.get_streamline());
        // The Build page's Streamline dialog (Windows): where its licence can't be recorded, the choice doesn't
        // stand either, so the card doesn't say Streamline FG for a build that would refuse it.
        if cfg!(windows) {
            ui.set_page(crate::Page::Build);
            game.set_dlss(true);
            game.invoke_ask_license("streamline".into());
            assert_eq!(game.get_license(), "streamline", "{}", game.get_status());
            assert!(!game.get_license_active());
            let settings = home.join(home::SETTINGS_FILE);
            let saved = std::fs::read(&settings)?;
            std::fs::write(&settings, "[]")?;
            game.invoke_accept_license();
            assert_eq!(game.get_license(), "streamline");
            assert!(!game.get_streamline());
            assert!(!game.get_streamline_checked());
            std::fs::write(&settings, saved)?;
            game.invoke_accept_license();
            assert!(game.get_license().is_empty(), "{}", game.get_status());
            assert!(game.get_streamline());
            game.set_dlss(false);
            game.set_streamline(false);
        }
        // The dialog's support: known capable, known not, or not known yet.
        assert_eq!(
            [None, Some(true), Some(false)].map(streamline_support),
            [0, 1, 2]
        );
        Ok(())
    }
}
