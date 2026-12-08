#![cfg_attr(windows, windows_subsystem = "windows")]

/// UI state remains accessible after the worker's error has been surfaced.
/// Filesystem transactions take their own locks and validate state separately.
trait UiMutexExt<T> {
    fn guard(&self) -> std::sync::MutexGuard<'_, T>;
}
impl<T> UiMutexExt<T> for std::sync::Mutex<T> {
    fn guard(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

mod controller;
mod cpu;
mod desktop;
mod diagnostics;
mod dlss5;
mod folders;
mod fonts;
mod fsx;
use folders::mod_store;
mod game;
mod graphics_driver;
mod home;
mod i18n;
mod live;
mod logbook;
mod mods;
mod players;
mod preferences;
mod renderer;
mod shell;
mod storage;
mod update;
mod window_events;
use anyhow::{Context, Result, ensure};
use slint::{
    CloseRequestResponse, ComponentHandle, Model, Timer, TimerMode, winit_030::WinitWindowAccessor,
};
use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub use launcher_ui::*;

#[derive(Debug, PartialEq)]
enum Start {
    Window(Option<PathBuf>),
    Play {
        folder: Option<PathBuf>,
        profile: Option<PathBuf>,
        launcher_home: Option<PathBuf>,
    },
}

fn arguments(args: &[OsString]) -> Result<Start> {
    let mut play = false;
    let mut folder = None;
    let mut profile = None;
    let mut launcher_home = None;
    let mut args = args.iter().peekable();
    while let Some(arg) = args.next() {
        let mut path = || {
            args.next_if(|p| !p.to_string_lossy().starts_with("--"))
                .map(PathBuf::from)
        };
        if arg == "--play" {
            ensure!(
                !play && folder.is_none(),
                "--launch and --play go one at a time."
            );
            play = true;
            folder = path();
        } else if arg == "--launch" {
            ensure!(
                !play && folder.is_none(),
                "--launch and --play go one at a time."
            );
            folder = Some(path().context("--launch needs a game folder.")?);
        } else if arg == "--profile" {
            ensure!(profile.is_none(), "Specify only one profile.");
            profile = Some(path().context("--profile needs a profile folder.")?);
        } else if arg == "--launcher-home" {
            ensure!(launcher_home.is_none(), "Specify only one launcher home.");
            launcher_home = Some(std::path::absolute(
                path().context("--launcher-home needs a folder.")?,
            )?);
        }
    }
    if play {
        Ok(Start::Play {
            folder,
            profile,
            launcher_home,
        })
    } else {
        ensure!(
            profile.is_none() && launcher_home.is_none(),
            "Shortcut folder options require --play."
        );
        Ok(Start::Window(folder))
    }
}

fn busy(ui: &MainWindow) -> bool {
    ui.get_navigation_locked()
}

/// A notice about the operation that is running: the window takes it away once nothing runs.
fn busy_notice(ui: &MainWindow, text: String) {
    let text = slint::SharedString::from(text);
    ui.set_busy_notice(text.clone());
    ui.set_notice(text);
}

fn navigate(ui: &MainWindow, root: &Path, page: Page) {
    if busy(ui) {
        return;
    }
    if ui.get_page() == Page::Build && page != Page::Build {
        let game = ui.global::<Game>();
        game.set_play_after_build(false);
        game.set_status("".into());
    }
    if ui.get_page() != page || ui.global::<Updates>().get_show_notes() {
        ui.global::<Game>().set_show_log(false);
        ui.global::<Updates>().set_show_notes(false);
    }
    let result = match page {
        Page::Saves => players::refresh_saves(ui, root),
        Page::Home | Page::Profiles | Page::ChoosePlayer => players::refresh(ui, root),
        Page::Settings => preferences::refresh(ui, root),
        Page::Logs => logbook::refresh(ui, root),
        Page::Mods => {
            mods::refresh(ui);
            Ok(())
        }
        Page::Versions | Page::Build | Page::Launch => Ok(()),
    };
    if matches!(page, Page::Home | Page::Versions) {
        game::forget_build_folders();
        game::refresh(ui, root);
    }
    ui.global::<Shell>().set_popup(Popup::Closed);
    shell::refresh(ui);
    ui.set_page(page);
    if let Err(e) = result {
        ui.set_notice(format!("{e:#}").into());
    }
}

fn notice(ui: &MainWindow, result: Result<()>) {
    if let Err(error) = result {
        ui.set_notice(format!("{error:#}").into());
    }
}

macro_rules! with_window {
    ($handle:expr, |$window:ident $(, $argument:ident)*| $body:block) => {{
        let weak = $handle.as_weak();
        move |$($argument),*| {
            if let Some($window) = weak.upgrade() $body
        }
    }};
}

fn window(root: PathBuf, folder: Option<PathBuf>) -> Result<()> {
    let Some(instance) = home::acquire(&root)? else {
        let signal = root.join("launcher.show");
        if let Some(folder) = folder {
            // Resolve a relative argument in the caller's working directory.
            let folder = std::path::absolute(folder)?;
            home::write_json(&signal, &serde_json::to_value(folder)?)?;
        } else if let Err(error) = fs::File::create_new(&signal)
            && error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(error.into());
        }
        return Ok(());
    };
    // This launcher moved itself: the copy it moved to starts instead. An interrupted move is undone.
    if let Some((program, args)) = folders::relocate::recover(&root)? {
        drop(instance);
        return update::start_launcher(&program, args);
    }
    // The copy a move made: the originals go now, before anything here writes to the copies.
    let moved = folders::relocate::finish_at_start(&root);
    diagnostics::start(&root, false);
    folders::resume_move(&root)?;
    renderer::choose();
    let ui = match MainWindow::new() {
        Ok(ui) => ui,
        Err(error) if renderer::can_retry() => {
            // The OpenGL window could not be made: the CPU renderer may. The lock goes first, the new process takes it.
            let _ = error;
            drop(instance);
            return renderer::restart_in_software();
        }
        Err(error) => return Err(error.into()),
    };
    fonts::register_inter_fallback();
    renderer::log_choice();
    slint::set_xdg_app_id("longshot-launcher")?;
    notice(&ui, update::recover_after_lock());
    if let Some(message) = moved {
        ui.set_notice(message.into());
    }
    notice(
        &ui,
        game::registry::prepare(&root, home::is_portable(&root)),
    );
    preferences::bind(&ui, &root)?;
    let startup_profile = players::bind(&ui, root.clone()).unwrap_or_else(|error| {
        notice(&ui, Err(error));
        false
    });
    let choose_profile = !startup_profile && ui.global::<Players>().get_profiles().row_count() != 1;
    let pending_folder = std::rc::Rc::new(std::cell::RefCell::new(folder));
    if choose_profile {
        ui.set_page(Page::ChoosePlayer);
    } else if let Some(folder) = pending_folder.take()
        // The stable launcher's shortcuts name its own build folders, which this launcher does not use.
        && !game::is_stable_build(&root, &folder)
        && let Err(e) = game::select_folder(&root, &folder)
    {
        ui.set_notice(format!("{e:#}").into());
    }
    let downloads = game::bind(&ui, root.clone());
    update::bind(&ui, root.clone());
    window_events::bind(&ui, root.clone());
    mods::bind(&ui, &root);
    logbook::bind(&ui, &root);
    shell::bind(&ui);
    graphics_driver::bind(&ui, root.clone());
    let poke = root.join("launcher.show");
    let weak = ui.as_weak();
    let nav_root = root.clone();
    let chooser_folder = pending_folder.clone();
    ui.on_navigate(move |page| {
        if let Some(ui) = weak.upgrade() {
            let leaving_chooser = ui.get_page() == Page::ChoosePlayer && page == Page::Home;
            if leaving_chooser
                && let Some(folder) = chooser_folder.take()
                && !game::is_stable_build(&nav_root, &folder)
                && let Err(error) = game::select_folder(&nav_root, &folder)
            {
                ui.set_notice(format!("{error:#}").into());
            }
            navigate(&ui, &nav_root, page);
            if leaving_chooser && let Err(error) = game::first_run(&ui, &nav_root) {
                ui.set_notice(format!("{error:#}").into());
            }
        }
    });
    ui.global::<Preferences>()
        .on_navigate(with_window!(ui, |ui, page| {
            ui.invoke_navigate(page);
        }));
    if !choose_profile {
        game::first_run(&ui, &root)?;
    }
    ui.global::<Game>().on_show_home(with_window!(ui, |ui| {
        ui.invoke_navigate(Page::Home);
    }));
    ui.on_go_back(with_window!(ui, |ui| {
        if ui.global::<Shell>().get_popup() != Popup::Closed {
            ui.global::<Shell>().set_popup(Popup::Closed);
            return;
        }
        if ui.global::<Updates>().get_channel_prompt() {
            ui.global::<Updates>().set_channel_prompt(false);
            return;
        }
        let players = ui.global::<Players>();
        let game = ui.global::<Game>();
        if !players.get_prompt().is_empty() {
            players.invoke_cancel();
            return;
        }
        match ui.get_page() {
            Page::ChoosePlayer => {}
            Page::Mods if mods::back(&ui) => (),
            Page::Saves if players.get_save_details_open() => players.set_save_details_open(false),
            Page::Build if game.get_folders_open() => game.set_folders_open(false),
            Page::Build | Page::Launch if game.get_show_log() => game.set_show_log(false),
            Page::Build | Page::Versions if game.get_show_notes() => game.set_show_notes(false),
            Page::Build if game.get_step() == GameStep::Welcome => game.invoke_skip_setup(),
            Page::Build if game.get_busy() => {
                if game.get_step() == GameStep::Building {
                    game.invoke_confirm_stop();
                } else {
                    busy_notice(
                        &ui,
                        crate::i18n::now("Use Cancel on the build screen to stop this operation."),
                    );
                }
            }
            Page::Build if !game.get_license().is_empty() => game.set_license("".into()),
            Page::Build if game.get_step() == GameStep::Settings => {
                game.set_step(GameStep::Files);
                game.set_status("".into());
            }
            Page::Settings | Page::Home if ui.global::<Updates>().get_show_notes() => {
                ui.global::<Updates>().set_show_notes(false);
            }
            Page::Logs => ui.invoke_navigate(Page::Settings),
            _ => ui.invoke_navigate(Page::Home),
        }
    }));
    let weak = ui.as_weak();
    ui.window().on_close_requested(move || {
        let Some(ui) = weak.upgrade() else { return CloseRequestResponse::HideWindow };
        if ui.get_page() == Page::Launch { ui.global::<Game>().set_show_log(false); }
        if busy(&ui) {
            let game = ui.global::<Game>();
            if game.get_busy() && game.get_step() == GameStep::Building {
                ui.set_close_after_stop(true);
                ui.set_asking_to_stop(true);
            } else {
                busy_notice(&ui, crate::i18n::now("An operation is in progress. Let it finish or cancel it before closing the launcher."));
            }
            CloseRequestResponse::KeepWindowShown
        } else if ui.global::<Game>().get_playing() && let error = ui.global::<Game>().invoke_stop_launch_preparation() && !error.is_empty() {
            ui.set_notice(error);
            CloseRequestResponse::KeepWindowShown
        } else {
            CloseRequestResponse::HideWindow
        }
    });
    ui.global::<Game>().on_confirm_stop(with_window!(ui, |ui| {
        ui.set_close_after_stop(false);
        ui.set_asking_to_stop(true);
    }));
    ui.on_stop_confirmed(with_window!(ui, |ui| {
        ui.set_asking_to_stop(false);
        ui.global::<Game>().invoke_cancel();
    }));
    ui.on_request_exit(with_window!(ui, |ui| {
        let _ = ui
            .window()
            .dispatch_event_with_result(slint::platform::WindowEvent::CloseRequested);
    }));
    let weak = ui.as_weak();
    let notifications = Timer::default();
    let claimed = root.join("launcher.show.claimed");
    let signal_root = root.clone();
    notifications.start(TimerMode::Repeated, Duration::from_millis(500), move || {
        if let Some(ui) = weak.upgrade()
            && !ui.global::<Game>().get_busy()
            && (ui.get_asking_to_stop() || ui.get_close_after_stop())
        {
            let close = ui.get_close_after_stop() && !ui.get_asking_to_stop();
            ui.set_asking_to_stop(false);
            ui.set_close_after_stop(false);
            if close {
                ui.invoke_request_exit();
            }
        }
        if let Some(ui) = weak.upgrade() {
            // Claim the complete request before reading so a later click stays queued.
            if fs::rename(&poke, &claimed).is_ok() {
                if let Ok(bytes) = fs::read(&claimed)
                    && let Ok(folder) = serde_json::from_slice::<PathBuf>(&bytes)
                {
                    pending_folder.replace(Some(folder));
                }
                let _ = fs::remove_file(&claimed);
                ui.window().set_minimized(false);
                ui.window().with_winit_window(|w| w.focus_window());
            }
            if ui.get_page() != Page::ChoosePlayer
                && !busy(&ui)
                && !ui.get_modal_open()
                && let Some(folder) = pending_folder.take()
                && !game::is_stable_build(&signal_root, &folder)
            {
                match game::select_folder(&signal_root, &folder) {
                    Ok(()) => ui.invoke_navigate(Page::Home),
                    Err(error) => ui.set_notice(format!("{error:#}").into()),
                }
            }
        }
    });
    let _live = live::watch(&ui, &root);
    let _controller = controller::listen(&ui);
    let tv = controller::tv_mode();
    ui.set_tv_mode(tv);
    ui.window().set_fullscreen(tv);
    if ui.get_page() == Page::Home {
        focus_home_at_start(&ui, has_window_size);
    }
    let result = ui.run();
    drop(downloads);
    result?;
    drop(ui);
    diagnostics::event("Launcher closed");
    drop(instance);
    update::restart_if_needed()
}

/// Moves the focus to Home's main button, once the window has its size. Slint scrolls a focused control into view: in the
/// minimum size a window starts at, that scroll would go on after the window has grown and leave Home scrolled.
fn focus_home_at_start(ui: &MainWindow, sized: fn(&MainWindow) -> bool) {
    let weak = ui.as_weak();
    Timer::single_shot(Duration::from_millis(16), move || {
        if let Some(ui) = weak.upgrade() {
            if sized(&ui) {
                ui.invoke_focus_home();
            } else {
                focus_home_at_start(&ui, sized);
            }
        }
    });
}

/// Whether the interface is laid out at the size of the window on the screen.
fn has_window_size(ui: &MainWindow) -> bool {
    let window = ui.window();
    window
        .with_winit_window(|native| native.inner_size())
        .is_some_and(|size| window.size() == slint::PhysicalSize::new(size.width, size.height))
}

fn review_shortcut_grants(root: &Path, grants: &[mods::trust::Grant]) -> Result<bool> {
    let window = ShortcutTrustWindow::new().with_context(|| {
        format!(
            "Open Longshot Launcher to review permissions for {} before playing.",
            grants
                .iter()
                .map(mods::trust::Grant::name)
                .collect::<Vec<_>>()
                .join(", ")
        )
    })?;
    fonts::register_inter_fallback();
    let settings = home::settings(root)?;
    i18n::bind(&window.global::<Locale>(), &settings);
    window
        .global::<Mods>()
        .on_review_paragraphs(mods::review_paragraphs);
    window.set_details(mods::trust::descriptions(grants).into());
    let weak = window.as_weak();
    let mut cursor = None;
    window.window().on_winit_window_event(move |_, event| {
        if let Some(visible) = window_events::focus_visibility(event, &mut cursor)
            && let Some(window) = weak.upgrade()
        {
            window.global::<Ink>().set_focus_visible(visible);
        }
        slint::winit_030::EventResult::Propagate
    });
    let allowed = std::rc::Rc::new(std::cell::Cell::new(false));
    let response = allowed.clone();
    let weak = window.as_weak();
    window.on_answer(move |allow| {
        response.set(allow);
        if let Some(window) = weak.upgrade() {
            let _ = window.hide();
        }
    });
    window
        .run()
        .context("A graphical session is required to review mod permissions.")?;
    Ok(allowed.get())
}

/// Closing the first-run chooser leaves the downloaded launcher untouched.
/// What the first-run question answered. `shortcut` is the player's tick for a
/// desktop icon; Windows' install writes its own shortcuts, so only Linux reads it.
pub(crate) struct InstallAnswer {
    pub install: bool,
    pub shortcut: bool,
    /// Whether the folder the shortcut would go in existed when the question was
    /// asked: a folder that was there and then vanished is reported, while one that
    /// was already absent is created as before.
    pub shortcut_folder_present: bool,
}

fn choose_install(dest: &Path) -> Result<Option<InstallAnswer>> {
    #[cfg(target_os = "linux")]
    {
        use slint::winit_030::winit::platform::x11::{WindowAttributesExtX11, WindowType};

        // Only the first window is the install chooser. The portable choice
        // opens the regular launcher in this same process.
        let first_window = std::cell::Cell::new(true);
        slint::BackendSelector::new()
            .with_winit_window_attributes_hook(move |attributes| {
                if first_window.replace(false) {
                    attributes.with_x11_window_type(vec![WindowType::Dialog])
                } else {
                    attributes
                }
            })
            .select()?;
        slint::set_xdg_app_id("longshot-launcher-setup")?;
    }
    let window = SetupWindow::new()?;
    window.set_linux(cfg!(not(windows)));
    // A tick nobody was shown is not a choice: with the desktop folder off, the box
    // stays hidden and its value must not turn into a request.
    #[cfg(not(windows))]
    let shortcut_available = crate::desktop::Shortcut::locate().is_some();
    #[cfg(windows)]
    let shortcut_available = false;
    #[cfg(not(windows))]
    window.set_shortcut_available(shortcut_available);
    #[cfg(not(windows))]
    let shortcut_folder_present = crate::desktop::Shortcut::locate()
        .is_some_and(|shortcut| shortcut.folder().is_some_and(Path::is_dir));
    #[cfg(windows)]
    let shortcut_folder_present = false;
    fonts::register_inter_fallback();
    let settings = home::resolve()
        .and_then(|root| home::settings(&root))
        .unwrap_or_default();
    let language = i18n::bind(&window.global::<Locale>(), &settings);
    let parent = dest.parent().context("Missing installation folder")?;
    window.set_description(
        i18n::lookup(
            language,
            "Install for your account in {0} and open Longshot from your applications menu.",
        )
        .replace("{0}", &home::display(parent))
        .into(),
    );
    let choice = std::rc::Rc::new(std::cell::Cell::new(None));
    let answer = |install| {
        let choice = choice.clone();
        let weak = window.as_weak();
        move || {
            choice.set(Some(install));
            if let Some(window) = weak.upgrade() {
                let _ = window.hide();
            }
        }
    };
    let weak = window.as_weak();
    window.on_cancel(move || {
        if let Some(window) = weak.upgrade() {
            let _ = window.hide();
        }
    });
    window.on_confirmed(answer(true));
    window.on_secondary(answer(false));
    window.run()?;
    let shortcut = shortcut_available && window.get_shortcut();
    Ok(choice.get().map(|install| InstallAnswer {
        install,
        shortcut,
        shortcut_folder_present,
    }))
}

fn run(show_error_dialog: &mut bool) -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    // (the uninstaller is opened from Settings or Apps & features: its errors have no console to go to)
    *show_error_dialog = args.is_empty() || args.iter().any(|arg| arg == "--uninstall");
    if game::handle_nvidia_cache_argument(&args)? || update::startup(&args)? {
        return Ok(());
    }
    *show_error_dialog = true;
    match arguments(&args)? {
        Start::Window(folder) => window(home::resolve()?, folder),
        Start::Play {
            folder,
            profile,
            launcher_home,
        } => {
            let explicit = launcher_home.is_some();
            let root = match launcher_home {
                Some(root) => root,
                None => home::resolve()?,
            };
            // Held while this shortcut prepares and plays: a move of this launcher waits for it,
            // and once one has committed, the moved copy plays instead.
            let launch = folders::relocate::launching(&root)?;
            // (no dialog: it would keep the program open while the uninstaller deletes it)
            if folders::relocate::uninstalling(&root) {
                diagnostics::event("Shortcut: the launcher is being uninstalled, not starting");
                return Ok(());
            }
            if !explicit && let Some((program, _)) = folders::relocate::moved_to(&root) {
                return update::start_launcher(&program, args);
            }
            diagnostics::start(&root, true);
            if let Some(_guard) = home::acquire(&root)? {
                folders::resume_move(&root)?;
                // A damaged earlier launcher's file must not stop every shortcut: the window shows these errors.
                if let Err(e) = game::registry::prepare(&root, home::is_portable(&root)) {
                    diagnostics::event("Preparing the library failed");
                    eprintln!("Longshot Launcher: {e:#}");
                }
                players::initialize(&root)?;
                let _ = game::link_stable_source(&root);
                if let Err(e) = players::migrate(&root) {
                    diagnostics::event("Importing the stable launcher's saves failed");
                    eprintln!("Longshot Launcher: {e:#}");
                }
            }
            // A stable launcher's shortcut names one of its own builds: play the selected version instead.
            let folder = folder.filter(|folder| !game::is_stable_build(&root, folder));
            // The stable launcher's shortcut, before a version is built here: open the launcher to build one.
            if folder.is_none() && !game::has_versions(&root) {
                // No game starts: the window may move this launcher, which waits on the lease.
                drop(launch);
                return window(root, None);
            }
            let session = game::play(&root, folder.as_deref(), profile.as_deref(), |grant| {
                review_shortcut_grants(&root, grant)
            })?;
            // The launcher stays out of sight: the builder's own windows show a build or shader preparation.
            if let Some(session) = session {
                game::wait_shortcut(session)?;
            }
            Ok(())
        }
    }
}

fn main() -> std::process::ExitCode {
    let mut show_error_dialog = false;
    let code = match run(&mut show_error_dialog) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            diagnostics::event("Launcher stopped after an error");
            eprintln!("Longshot Launcher: {e:#}");
            if show_error_dialog && e.downcast_ref::<game::ShortcutReported>().is_none() {
                let _ = rfd::MessageDialog::new()
                    .set_level(rfd::MessageLevel::Error)
                    .set_title("Longshot Launcher")
                    .set_description(format!("{e:#}"))
                    .show();
            }
            std::process::ExitCode::FAILURE
        }
    };
    // Returning ends the process, background threads and all: not while one is starting a builder.
    #[cfg(windows)]
    game::finish_starting();
    code
}

#[cfg(test)]
mod navigation_tests {
    use super::*;
    use slint::platform::{
        Key, Platform, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    };
    use std::{cell::Cell, rc::Rc};

    #[test]
    fn builder_status_stays_in_the_wizard() -> Result<()> {
        struct TestDisplay;
        impl Platform for TestDisplay {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
                Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
            }
        }
        slint::platform::set_platform(Box::new(TestDisplay)).unwrap();

        let home = tempfile::tempdir()?;
        players::initialize(home.path())?;
        let ui = MainWindow::new()?;
        ui.set_page(Page::Build);
        let game = ui.global::<Game>();
        game.set_status("The builder is still preparing".into());

        navigate(&ui, home.path(), Page::Versions);
        assert_eq!(ui.get_page(), Page::Versions);
        assert!(game.get_status().is_empty());

        game.set_status("Could not check for versions".into());
        navigate(&ui, home.path(), Page::Versions);
        assert_eq!(game.get_status(), "Could not check for versions");
        Ok(())
    }

    #[test]
    fn home_opens_unscrolled_in_a_window_that_grows_to_its_size() -> Result<()> {
        struct TestDisplay(Rc<MinimalSoftwareWindow>, Rc<Cell<u64>>);
        impl Platform for TestDisplay {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
                Ok(self.0.clone())
            }
            fn duration_since_start(&self) -> Duration {
                Duration::from_millis(self.1.get())
            }
        }
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        let clock = Rc::new(Cell::new(0));
        let display = TestDisplay(window.clone(), clock.clone());
        slint::platform::set_platform(Box::new(display)).unwrap();
        let ui = MainWindow::new()?;
        let frames = |count| {
            for _ in 0..count {
                clock.set(clock.get() + 16);
                slint::platform::update_timers_and_animations();
            }
        };
        // Where Home's version box ends, as its menu is told.
        let version_box = || {
            let shell = ui.global::<Shell>();
            shell.set_popup(Popup::Version);
            frames(3);
            let bottom = shell.get_anchor_y();
            shell.set_popup(Popup::Closed);
            frames(3);
            bottom
        };
        let built = Rc::new(Cell::new(false));
        let flag = built.clone();
        ui.global::<Game>().on_begin_build(move || flag.set(true));

        let enter = || -> Result<()> {
            for event in [
                slint::platform::WindowEvent::KeyPressed {
                    text: Key::Return.into(),
                },
                slint::platform::WindowEvent::KeyReleased {
                    text: Key::Return.into(),
                },
            ] {
                ui.window().dispatch_event_with_result(event)?;
            }
            Ok(())
        };

        // Until the window system answers, the interface has the window's minimum size.
        window.set_size(slint::PhysicalSize::new(440, 360));
        ui.show()?;
        focus_home_at_start(&ui, |ui| ui.window().size().width == 1280);
        frames(5);
        enter()?;
        assert!(
            !built.get(),
            "the focus moved before the window had its size"
        );
        window.set_size(slint::PhysicalSize::new(1280, 800));
        slint::platform::update_timers_and_animations();
        frames(100);
        enter()?;
        assert!(built.get(), "the main button has the focus");
        let opened = version_box();

        ui.set_page(Page::Saves);
        frames(2);
        ui.set_page(Page::Home);
        frames(2);
        let again = version_box();
        assert!(
            (opened - again).abs() < 2.,
            "Home opened with its version box at {opened}, not {again}"
        );
        Ok(())
    }

    #[test]
    fn the_busy_notice_goes_when_the_operation_ends_and_a_later_notice_stays() -> Result<()> {
        struct TestDisplay;
        impl Platform for TestDisplay {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
                Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
            }
        }
        slint::platform::set_platform(Box::new(TestDisplay)).unwrap();
        let ui = MainWindow::new()?;
        let prefs = ui.global::<Preferences>();
        let running = "An operation is in progress.";

        // Closing the window during a cleanup, then the cleanup ends.
        prefs.set_cleaning(true);
        assert!(busy(&ui));
        busy_notice(&ui, running.into());
        slint::platform::update_timers_and_animations();
        assert_eq!(ui.get_notice(), running);
        prefs.set_cleaning(false);
        slint::platform::update_timers_and_animations();
        assert_eq!(ui.get_notice(), "");

        // A notice that came after it (here an error) is not about the operation: it stays.
        prefs.set_cleaning(true);
        slint::platform::update_timers_and_animations();
        assert!(busy(&ui));
        busy_notice(&ui, running.into());
        ui.set_notice("Could not save the log.".into());
        prefs.set_cleaning(false);
        slint::platform::update_timers_and_animations();
        assert_eq!(ui.get_notice(), "Could not save the log.");
        Ok(())
    }
}

#[cfg(test)]
mod cli_tests {
    use super::*;
    fn parse(args: &[&str]) -> Result<Start> {
        arguments(&args.iter().map(OsString::from).collect::<Vec<_>>())
    }
    #[test]
    fn handles_shortcuts_and_unknown_options() {
        assert_eq!(
            parse(&["--extra", "--play", "A folder"]).unwrap(),
            Start::Play {
                folder: Some("A folder".into()),
                profile: None,
                launcher_home: None,
            }
        );
        assert_eq!(
            parse(&["--play"]).unwrap(),
            Start::Play {
                folder: None,
                profile: None,
                launcher_home: None,
            }
        );
        assert_eq!(
            parse(&["--profile", "Player Two", "--play", "Version One"]).unwrap(),
            Start::Play {
                folder: Some("Version One".into()),
                profile: Some("Player Two".into()),
                launcher_home: None,
            }
        );
        assert!(
            matches!(parse(&["--play", "--launcher-home", "Control"]), Ok(Start::Play { launcher_home: Some(path), .. }) if path.is_absolute())
        );
        assert!(parse(&["--launcher-home", "Control"]).is_err());
        assert!(parse(&["--play", "--profile"]).is_err());
        assert!(parse(&["--profile", "unused"]).is_err());
        assert!(parse(&["--launch", "--play"]).is_err());
        assert!(parse(&["--launch", "dir", "--play"]).is_err());
    }
}
