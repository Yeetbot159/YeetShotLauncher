use super::{
    CATALOG, LANGS, check_updates, find_files,
    jobs::{Prepared, Progress, SharedWork, Work, worker},
    process::{Cancel, Context, run, validated_source},
    releases::{self, Target},
    versions,
};
use crate::UiMutexExt as _;
use crate::{Game, MainWindow, home, players};
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};
use slint::{ComponentHandle, SharedString};
use std::{
    path::{Path, PathBuf},
    thread,
};

pub(super) enum Install {
    New,
    Channel(String),
    Update {
        play_after: bool,
        target: Option<(versions::Version, SharedString)>,
    },
}

#[derive(Clone, Default)]
pub(super) enum BuildIntent {
    #[default]
    New,
    Update(versions::Version),
}

impl BuildIntent {
    pub fn instance(&self) -> Option<&versions::Version> {
        match self {
            Self::New => None,
            Self::Update(instance) => Some(instance),
        }
    }

    pub fn relocate(&mut self, versions: &[versions::Version]) -> Result<()> {
        if let Self::Update(instance) = self {
            *instance = versions
                .iter()
                .find(|v| v.id == instance.id && v.folder == instance.folder)
                .context("The selected installation changed. Open the build again.")?
                .clone();
        }
        Ok(())
    }

    fn updating(&self) -> bool {
        matches!(self, Self::Update(_))
    }

    fn updates_inactive(&self, ctx: &Context) -> bool {
        self.instance().is_some_and(|target| {
            !versions::for_profile(&ctx.home, &ctx.profile)
                .is_ok_and(|current| current.folder == target.folder)
        })
    }

    fn check_ownership(&self, home: &Path) -> Result<()> {
        if let Some(instance) = self.instance() {
            ensure!(
                super::owned_folder(home, &instance.folder),
                "This copy was added outside the launcher. Choose Add version to install a separate managed copy."
            );
            check_upgrade_paths(home, &instance.folder)?;
        }
        Ok(())
    }

    fn validate(&self, home_dir: &Path, folder: &Path) -> Result<()> {
        let listed = versions::listed(home_dir)?;
        if let Some(instance) = self.instance() {
            // An update in place retags the folder once its new tools are there.
            ensure!(
                listed
                    .iter()
                    .any(|v| v.folder == instance.folder && v.id == instance.id),
                "The selected version changed. Open the build again."
            );
        }
        match self {
            Self::Update(instance) => {
                ensure!(folder == instance.folder, "The build destination changed.")
            }
            Self::New => ensure!(
                !listed.iter().any(|v| v.folder == folder)
                    && !super::library::build_output_exists(folder)?,
                "This build destination is already occupied. Choose the version again."
            ),
        }
        Ok(())
    }
}

fn build_source(ctx: &Context, intent: &BuildIntent) -> Result<Option<PathBuf>> {
    if intent.updates_inactive(ctx)
        && let Some(source) = intent
            .instance()
            .and_then(|version| super::registry::record(&version.folder))
            .and_then(|record| super::source::read(&record))
            .filter(|source| source.is_absolute())
    {
        return Ok(source.exists().then_some(source));
    }
    Ok(super::original_game(&ctx.profile, &ctx.settings)?.filter(|source| source.exists()))
}

pub(super) fn open(
    ui: &MainWindow,
    home_dir: &Path,
    work: &SharedWork,
    install: Install,
) -> Result<()> {
    let g = ui.global::<Game>();
    ensure!(!g.get_busy(), "Wait for the current operation to finish.");
    let ctx = Context::load(home_dir)?;

    let mut intent = BuildIntent::New;
    let mut pinned_update = SharedString::default();
    let mut track = super::default_track();
    let mut number = SharedString::default();
    let tag = match &install {
        Install::Channel(channel) => {
            ensure!(
                channel != "Stable" || super::STABLE_BUILDS_AVAILABLE,
                super::STABLE_UNAVAILABLE
            );
            ensure!(
                matches!(channel.as_str(), "Main" | "Pull request")
                    || crate::cpu::this_pc().runs_prebuilt(),
                "Your processor has no {}, which the stable and nightly versions need. Choose the main branch or a pull request instead: their builds compile the game for your processor.",
                crate::cpu::this_pc().missing().join(", ")
            );
            track = channel;
            SharedString::default()
        }
        Install::New => SharedString::default(),
        Install::Update { play_after, target } => {
            let (selected, target) = if let Some((version, tag)) = target {
                (version.clone(), tag.clone())
            } else {
                let selected = versions::selected(home_dir, None)?;
                ensure!(
                    selected.tag == g.get_current_tag().as_str(),
                    "The selected version changed. Choose it again."
                );
                (selected, g.get_update_tag())
            };
            ensure!(!target.is_empty(), "Check for updates first.");
            if *play_after {
                ensure!(
                    !g.get_playing(),
                    "Close the game before updating and playing."
                );
            }
            ensure!(
                super::channel(&target) == super::channel(&selected.tag),
                "The update channel changed. Check again."
            );
            track = super::channel(&target);
            pinned_update = target.clone();
            intent = BuildIntent::Update(selected);
            if let Some(pr) = super::channel::tag_pr(&target) {
                number = pr.to_string().into();
                SharedString::default()
            } else if track == "Main" {
                // Re-resolve and review the source commit before building it.
                SharedString::default()
            } else {
                target
            }
        }
    };

    intent.check_ownership(home_dir)?;
    let source = build_source(&ctx, &intent)?;
    if let Install::Update {
        play_after: true,
        target: Some((version, _)),
    } = &install
    {
        versions::remember(home_dir, version, false)?;
    }
    g.set_install_tag(tag);
    g.set_update_target(pinned_update);
    location(ui, &ctx, &intent);
    g.set_track(track.into());
    g.set_source_path(source.map_or_else(SharedString::default, |p| {
        p.to_string_lossy().as_ref().into()
    }));
    let flag = |key: &str| ctx.settings[key] == true;
    let installed = intent
        .instance()
        .map(versions::Version::modules)
        .transpose()?;
    let enabled = |key: &str, name: &str| {
        installed
            .as_ref()
            .map_or_else(|| flag(key), |list| list.contains(&name))
    };
    // A version's own copy, else the player's pick, else (no pick saved, or it is gone) another version's copy.
    let (fsr_library, kept_by) = intent
        .instance()
        .and_then(|version| super::upscaler::library_for(&version.folder))
        .map(|library| (library, None))
        .or_else(|| {
            super::upscaler::for_new_version(
                &ctx.home,
                ctx.settings["fsrLibraryPath"].as_str().map(Path::new),
            )
        })
        .unzip();
    g.set_fsr_library_kept(kept_by.flatten().unwrap_or_default().into());
    g.set_fsr_library(
        fsr_library
            .as_deref()
            .and_then(Path::to_str)
            .unwrap_or_default()
            .into(),
    );
    g.set_dlss(enabled("dlss", "dlss") && super::licenses::accepted("dlss", &ctx.settings));
    // Off for a new version; an update keeps the version's choice.
    g.set_streamline(
        g.get_dlss()
            && intent.instance().is_some_and(|v| v.streamline())
            && versions::accepted_streamline(&ctx.settings),
    );
    g.set_xess(enabled("xess", "xess") && super::licenses::accepted("xess", &ctx.settings));
    g.set_fsr(enabled("fsr", "fsr4") && super::licenses::accepted("fsr4", &ctx.settings));
    // The profile's language (the player's choice, which the game reads over the build's), else the one the version's
    // game is in now, so a rebuild or update keeps it. A mod's language is the profile's alone: a build is asked for the
    // game's language it is built on, and the profile keeps the mod's (`language_follows_build`).
    let built_language = players::game_language(
        &ctx.profile,
        super::profile_settings_form(&ctx.home, &ctx.profile),
    )
    .and_then(|code| {
        if super::languages::stock(&code) {
            Some(code)
        } else {
            super::languages::base_of(&code)
        }
    })
    .or_else(|| {
        intent
            .instance()
            .and_then(|version| super::builder_cli::built_language(&version.folder))
    });
    g.set_language(
        built_language
            .as_deref()
            .or(ctx.settings["language"].as_str())
            .filter(|s| LANGS.contains(s))
            .unwrap_or("en-US")
            .into(),
    );
    g.set_shaders(true);
    g.set_d3d12(ctx.settings["d3d12"].as_bool().unwrap_or(true));
    g.set_wave16(ctx.settings["wave16"].as_bool().unwrap_or(false));
    g.set_optimised_memory(ctx.settings["optimisedMemory"].as_bool().unwrap_or(false));
    if g.get_nvidia_cache_save_warning().is_empty() {
        g.set_nvidia_cache_on_build(nvidia_cache_ticked(&ctx.settings));
    }
    g.set_file_error(false);
    g.set_mod_review_needed(false);
    g.set_source_approved(false);
    g.set_warning("".into());
    g.set_play_after_build(matches!(
        install,
        Install::Update {
            play_after: true,
            ..
        }
    ));
    g.set_pending_tag("".into());
    g.set_status("".into());
    g.set_status_error(false);
    g.set_step(crate::GameStep::Files);
    g.set_license("".into());
    g.set_folders_open(false);
    g.set_number(number);
    {
        let mut state = work.guard();
        state.preload.request();
        let generation = state.generation.wrapping_add(1);
        *state = Work {
            generation,
            downloads: std::mem::take(&mut state.downloads),
            intent,
            ..Work::default()
        };
    }
    g.set_requirements(crate::i18n::now("Checking this PC…").into());
    g.set_requirements_detail("".into());
    let weak = ui.as_weak();
    thread::spawn(move || {
        let report = super::requirements::check();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let g = ui.global::<Game>();
            g.set_requirements(report.title.into());
            g.set_requirements_detail(report.detail.into());
            g.set_requirements_colour(
                report
                    .colour
                    .unwrap_or_else(|| ui.global::<crate::Ink>().get_sage()),
            );
        });
    });
    #[cfg(windows)]
    super::nvidia::windows::check_for_build(ui);
    ui.set_page(crate::Page::Build);
    g.invoke_prepare_tools();
    super::autocheck::schedule(ui, home_dir, work, false);
    find_files(ui);
    if CATALOG.read().unwrap().is_none()
        && (g.get_install_tag().is_empty() || ctx.settings["checkUpdates"] != false)
    {
        check_updates(ui, home_dir, work, false);
    }
    Ok(())
}

pub(super) fn location(ui: &MainWindow, ctx: &Context, intent: &BuildIntent) {
    let g = ui.global::<Game>();
    g.set_work_folder(ctx.cache.to_string_lossy().as_ref().into());
    let target = match intent {
        BuildIntent::Update(instance) => instance.folder.clone(),
        BuildIntent::New => super::install_root(&ctx.home, &ctx.settings),
    };
    let storage = super::requirements::BuildSpace::inspect(&ctx.cache, &target);
    g.set_build_space(storage.available().into());
    g.set_first_build_space(
        storage
            .recommendation(&ui.global::<crate::Locale>().get_language())
            .into(),
    );
    g.set_low_build_space(storage.below_estimate());
    g.set_space_measured(storage.measured());
}

pub(super) fn check(ui: &MainWindow, home_dir: &Path, work: &SharedWork) -> Result<()> {
    work.guard().intent.check_ownership(home_dir)?;
    let g = ui.global::<Game>();
    let source = validated_source(Path::new(g.get_source_path().as_str()))?;
    let ctx = Context::load(home_dir)?;
    let tag = g.get_install_tag().to_string();
    let track = g.get_track().to_string();
    let number = g.get_number().to_string();
    let requested_release = match track.as_str() {
        "Earlier release" => Some(g.get_release_choice().to_string()),
        // (the builder file the player picked: placed as its release's download already, offline.rs)
        super::offline::TRACK => Some(g.get_offline_tag().to_string()),
        _ => None,
    }
    .filter(|t| !t.is_empty());
    if tag.is_empty() {
        ensure!(
            track != "Stable" || super::STABLE_BUILDS_AVAILABLE,
            super::STABLE_UNAVAILABLE
        );
    }
    if let Some(tag) = &requested_release {
        ensure!(
            super::selectable_release(tag),
            "This release is unavailable for new builds."
        );
    }
    if track == "Earlier release" && requested_release.is_none() {
        bail!("Choose a release from the list.");
    }
    if track == super::offline::TRACK && requested_release.is_none() {
        bail!("Pick the builder file you downloaded.");
    }
    let preloaded = if g.get_tools_ready() {
        g.get_tools_tag().to_string()
    } else {
        String::new()
    };
    let approved = g.get_source_approved() && g.get_confirm_number() == g.get_typed_number();
    let intent = work.guard().intent.clone();
    let update_target = g.get_update_target().to_string();
    let reviewed = work
        .guard()
        .review
        .clone()
        .filter(|t| t.tag() == g.get_pending_tag().as_str() && approved);
    g.set_status("".into());
    g.set_status_error(false);
    g.set_checking_file(false);
    g.set_check_fraction(-1.);
    let check_window = ui.as_weak();
    worker(ui, home_dir, work, move |cancel, progress| {
        let target = if !tag.is_empty() {
            Target::Release(tag)
        } else if let Some(tag) = requested_release {
            ensure!(versions::valid_name(&tag), "Invalid version.");
            Target::Release(tag)
        } else if let Some(t) = reviewed {
            t
        } else {
            let t = if matches!(track.as_str(), "Stable" | "Nightly") && !preloaded.is_empty() {
                Target::Release(preloaded)
            } else {
                releases::resolve(&track, &number)?
            };
            ensure!(
                update_target.is_empty() || update_target == t.tag(),
                "This update changed. Check for updates again."
            );
            if let Target::Source(source) = t {
                return Ok(Progress::Review(source));
            }
            t
        };
        ensure!(
            update_target.is_empty() || update_target == target.tag(),
            "This update changed. Check for updates again."
        );
        let exe = if let BuildIntent::Update(instance) = &intent {
            // The new tools go into the version's own folder. Its game stays until the build.
            releases::update_tools(&ctx, &target, &instance.folder, cancel, progress)?
        } else {
            releases::ensure_build_destination(&ctx, &target, cancel, progress)?
        };
        let checked = (|| -> Result<_> {
            intent.validate(&ctx.home, exe.parent().context("Invalid builder folder")?)?;
            let _ = check_window.upgrade_in_event_loop(|ui| {
                let g = ui.global::<Game>();
                g.set_checking_file(true);
                g.set_check_fraction(-1.);
            });
            progress("Checking your game files…", None);
            let cmd = super::builder_cli::invoke(
                &ctx,
                &exe,
                super::builder_cli::Invoke::Check { game: &source },
            )?;
            let check = run(cmd, "check", cancel, progress)?.require("Checking game files")?;
            ensure!(
                check["ok"] == true,
                "{}",
                check["text"]
                    .as_str()
                    .unwrap_or("These game files are not supported.")
            );
            cancel.check()?;
            let mod_review = crate::mods::trust::pending(&ctx.home, &exe, &ctx.profile)
                .map(|grants| !grants.is_empty());
            cancel.check()?;
            Ok(mod_review)
        })();
        let mod_review = checked.inspect_err(|_| {
            if cancel.check().is_err()
                && matches!(intent, BuildIntent::New)
                && let Some(folder) = exe.parent()
                && let Err(error) = super::library::discard_build(&ctx.home, folder, Some(&source))
            {
                eprintln!("Could not remove the cancelled build folder: {error:#}");
            }
        })?;
        Ok(Progress::Checked(
            Box::new(Prepared {
                ctx,
                exe,
                game: source,
                tag: target.tag().to_owned(),
                intent,
            }),
            mod_review,
        ))
    });
    Ok(())
}

pub(super) struct Options {
    dlss: bool,
    fsr: bool,
    xess: bool,
    pub(super) language: String,
    pub(super) shaders: bool,
    /// The build screen's "Raise NVIDIA's shader cache" tick (Windows): the build raises the driver's global cache to
    /// 16 GB before it starts, asking Windows for administrator rights when the driver needs them.
    pub(super) nvidia_cache: Option<slint::Weak<MainWindow>>,
    /// Frame Generation through Streamline, inside DLSS: kept in the version's record, said to a builder that
    /// can by `build --streamline on|off`, and written into the profile by every Play.
    pub(super) streamline: bool,
}
impl Options {
    pub(super) fn upscalers(&self) -> Vec<&'static str> {
        [(self.dlss, "dlss"), (self.fsr, "fsr4"), (self.xess, "xess")]
            .into_iter()
            .filter_map(|(on, name)| on.then_some(name))
            .collect()
    }
}
pub(super) fn build(ui: &MainWindow, home_dir: &Path, work: &SharedWork) -> Result<()> {
    let g = ui.global::<Game>();
    if g.get_nvidia_cache_checking() {
        return Ok(());
    }
    ensure!(
        super::autocheck::matches_prepared(ui, work),
        "Wait for the selected game files to be checked."
    );
    let p = work
        .guard()
        .prepared
        .clone()
        .context("Check your game files first.")?;
    ensure!(
        players::current_dir(home_dir)? == p.ctx.profile,
        "The active profile changed. Choose the game files again."
    );
    let options = Options {
        dlss: g.get_dlss(),
        fsr: g.get_fsr(),
        xess: g.get_xess(),
        language: g.get_language().to_string(),
        shaders: g.get_shaders(),
        nvidia_cache: wants_nvidia_cache(
            g.get_windows(),
            g.get_nvidia_cache_mb(),
            g.get_nvidia_cache_busy(),
            g.get_nvidia_cache_on_build(),
        )
        .then(|| ui.as_weak()),
        streamline: g.get_dlss()
            && g.get_streamline()
            && super::licenses::streamline_offered(
                cfg!(windows),
                super::channel::Channel::from_prefix(&p.tag),
            ),
    };
    let mut settings = home::settings(home_dir)?;
    if !cfg!(windows) && options.fsr {
        let source = g.get_fsr_library();
        super::upscaler::open_library(Path::new(source.as_str()))?;
        settings["fsrLibraryPath"] = json!(source.as_str());
    }
    ensure!(
        !options.dlss || super::licenses::accepted("dlss", &settings),
        "Accept NVIDIA's licence first."
    );
    ensure!(
        !options.streamline || versions::accepted_streamline(&settings),
        "Accept the licence for Frame Generation through Streamline first."
    );
    ensure!(
        !options.xess || super::licenses::accepted("xess", &settings),
        "Accept Intel's licence first."
    );
    ensure!(
        !options.fsr || super::licenses::accepted("fsr4", &settings),
        "Review AMD's licence information first."
    );
    ensure!(
        LANGS.contains(&options.language.as_str()),
        "Choose a supported game language."
    );
    let report_home = home_dir.to_owned();
    let statistics = p.ctx.statistics();
    let summary = super::report::Summary::new(
        &p.tag,
        p.intent.updating(),
        !g.get_install_tag().is_empty(),
        options.upscalers(),
        options.shaders,
    );
    g.set_log_rows(slint::ModelRc::default());
    g.set_finalizing(false);
    g.set_overall(-1.);
    g.set_stage_fractions(slint::ModelRc::default());
    g.set_show_log(false);
    g.set_log_filter("".into());
    g.set_eta("".into());
    g.set_stage_rows(slint::ModelRc::default());
    let weak = ui.as_weak();
    g.set_step(crate::GameStep::Building);
    g.set_status(crate::i18n::key("Starting the build…").into());
    g.set_status_error(false);
    worker(ui, home_dir, work, move |cancel, progress| {
        let mut monitor = super::forecast::Monitor::new(
            Some(weak),
            &settings,
            options.shaders,
            p.intent.updating(),
        );
        let started = std::time::Instant::now();
        match execute_build(p, &options, &settings, cancel, progress, &mut monitor) {
            Ok(()) => Ok(Progress::Built(started.elapsed())),
            Err(e) if cancel.check().is_err() => Err(e),
            Err(e) => {
                let report = summary.finish(monitor.stages)?;
                if statistics
                    && let Some(died) = e.downcast_ref::<super::process::UnexpectedExit>()
                    && home::settings(&report_home)
                        .is_ok_and(|s| s["sendPerformanceStatistics"] == true)
                    && let Ok(payload) = super::report::fallback(&report, died.status)
                {
                    thread::spawn(move || {
                        let _ = super::report::send(&payload);
                    });
                }
                Ok(Progress::Problem {
                    why: format!("{e:#}"),
                    report,
                })
            }
        }
    });
    Ok(())
}

fn execute_build(
    p: Prepared,
    options: &Options,
    settings: &Value,
    cancel: &Cancel,
    progress: &mut dyn FnMut(&str, Option<f32>),
    monitor: &mut super::forecast::Monitor,
) -> Result<()> {
    let destination = p.exe.parent().context("Invalid builder folder")?;
    let mut locations = vec![
        ("<game source>", p.game.as_path()),
        ("<profile>", p.ctx.profile.as_path()),
        ("<builder cache>", p.ctx.cache.as_path()),
        ("<build destination>", destination),
    ];
    if let BuildIntent::Update(old) = &p.intent {
        locations.push(("<installed version>", old.folder.as_path()));
    }
    if let Some(library) = settings["fsrLibraryPath"].as_str() {
        locations.push(("<FSR library>", Path::new(library)));
    }
    let mut transcript =
        crate::logbook::Transcript::start(&p.ctx.home, crate::logbook::BuildLog::Build, &locations)
            .inspect_err(|e| eprintln!("Could not open the local build log: {e}"))
            .ok();
    let mut record = |source: &str, line: &str| {
        if let Some(log) = &mut transcript
            && let Err(e) = log.line(source, line)
        {
            eprintln!("Could not write the local build log: {e}");
            transcript = None;
        }
    };
    let operation = match &p.intent {
        BuildIntent::New => "Install",
        BuildIntent::Update(_) => "Update",
    };
    record(
        "launcher",
        &format!("[INFO] {operation} started · target {}", p.tag),
    );
    if let BuildIntent::Update(old) = &p.intent {
        record(
            "launcher",
            &format!("[INFO] Updating {} at <installed version>", old.tag),
        );
    }
    let location = destination.strip_prefix(&p.ctx.home).map_or_else(
        |_| "outside <launcher>".to_owned(),
        |relative| format!("under <launcher> at {relative:?}"),
    );
    record(
        "launcher",
        &format!("[INFO] <build destination> is {location}"),
    );
    record(
        "launcher",
        "[INFO] Input <game source> · profile <profile> · cache <builder cache>",
    );
    let upscalers = options.upscalers();
    record(
        "launcher",
        &format!(
            "[INFO] Language {} · upscalers {} · prepare shaders {}",
            options.language,
            if upscalers.is_empty() {
                "none".to_owned()
            } else {
                upscalers.join(", ")
            },
            if options.shaders { "yes" } else { "no" },
        ),
    );
    build_and_register(
        &p,
        options,
        settings,
        cancel,
        progress,
        monitor,
        &mut record,
    )
    .inspect_err(|error| record("launcher", &format!("[ERROR] {error:#}")))
}

fn build_and_register(
    p: &Prepared,
    options: &Options,
    settings: &Value,
    cancel: &Cancel,
    progress: &mut dyn FnMut(&str, Option<f32>),
    monitor: &mut super::forecast::Monitor,
    record: &mut dyn FnMut(&str, &str),
) -> Result<()> {
    let destination = p.exe.parent().context("Invalid builder folder")?;
    let folder = build_output(p, options, settings, cancel, progress, monitor, record)
        .inspect_err(|_| {
            if cancel.check().is_err() && matches!(p.intent, BuildIntent::New) {
                match super::library::discard_build(&p.ctx.home, destination, Some(&p.game)) {
                    Ok(()) => record("launcher", "[INFO] Removed the cancelled build folder"),
                    Err(error) => record(
                        "launcher",
                        &format!("[WARN] Could not remove the cancelled build folder: {error:#}"),
                    ),
                }
            }
        })?;
    let upscalers = options.upscalers();
    monitor.finalizing();
    progress("Registering the installation…", None);
    record("launcher", "[INFO] Registering the installation");
    let folder =
        built_in(&folder, destination).context("The game folder is missing from this version.")?;
    if !cfg!(windows) && options.fsr {
        super::upscaler::install_for_build(destination, &folder)?;
    }
    versions::register(&p.ctx.home, &p.tag, &p.game, &folder, &upscalers)?;
    if matches!(p.intent, BuildIntent::New) {
        let _ = std::fs::remove_file(destination.join(versions::INSTALLING));
    }
    let mut selected = versions::selected(&p.ctx.home, Some(&folder))?;
    // Kept even where this version's builder can't place it yet: the Versions page says so, and an update to a
    // builder that can takes it.
    if options.streamline != selected.streamline() {
        versions::set_streamline(&p.ctx.home, &selected.folder, options.streamline)?;
        selected = versions::selected(&p.ctx.home, Some(&folder))?;
    }
    remember_build_options(p, options, &selected)?;
    progress("Checking unused builder downloads…", None);
    record("launcher", "[INFO] Checking unused builder downloads");
    if let Err(e) = super::prune::after_install(&p.ctx, &selected, p.intent.updating()) {
        eprintln!("Version cleanup deferred: {e}");
    }
    let keep = home::settings(&p.ctx.home)?["keepBuildFiles"] != false;
    if !keep {
        progress("Cleaning up temporary build files…", None);
        record("launcher", "[INFO] Cleaning up temporary build files");
    }
    if let Err(error) = crate::storage::after_build(&p.ctx.home, keep) {
        crate::diagnostics::event("Build file cleanup did not complete");
        eprintln!("Build completed, but its temporary files could not be cleaned up: {error}");
    }
    record("launcher", "[INFO] Build completed");
    Ok(())
}

fn remember_build_options(
    p: &Prepared,
    options: &Options,
    selected: &versions::Version,
) -> Result<()> {
    players::with_edit_lock(&p.ctx.profile, || {
        let mut profile = players::read_profile(&p.ctx.profile)?;
        if p.intent.updating() {
            let installed = versions::listed(&p.ctx.home)?;
            if !versions::current(&installed, &profile)
                .is_some_and(|current| current.folder == selected.folder)
            {
                return Ok(());
            }
        } else {
            let instance_id = if selected.id.is_empty() {
                &p.tag
            } else {
                &selected.id
            };
            profile["version"] = json!(instance_id);
        }
        profile["game"] = json!(p.game);
        home::write_json(&p.ctx.profile.join("profile.json"), &profile)?;
        // (the profile's own version only, as above: its game language follows the wizard's, unless its game is playing)
        // (the form of the version the profile now plays, whose game reads the choice)
        let form = super::profile_settings_form(&p.ctx.home, &p.ctx.profile);
        players::language_follows_build(&p.ctx.profile, form, &options.language, || {
            players::profile_idle(&[p.ctx.profile.as_path()])
        })?;

        let mut patch = json!({"dlss": options.dlss, "fsr": options.fsr, "xess": options.xess, "language": options.language});
        for (key, value) in super::source::fields(&p.game)? {
            patch[key] = value;
        }
        home::patch_settings(&p.ctx.home, &patch)
    })
}

fn build_output(
    p: &Prepared,
    options: &Options,
    settings: &Value,
    cancel: &Cancel,
    progress: &mut dyn FnMut(&str, Option<f32>),
    monitor: &mut super::forecast::Monitor,
    record: &mut dyn FnMut(&str, &str),
) -> Result<PathBuf> {
    let destination = p.exe.parent().context("Invalid builder folder")?;
    p.ctx.prepare_mod_store()?;
    p.intent.validate(&p.ctx.home, destination)?;
    if !cfg!(windows) && options.fsr {
        let source = settings["fsrLibraryPath"]
            .as_str()
            .context("Choose your Vulkan FSR 4 library.")?;
        super::upscaler::pin(destination, Path::new(source))?;
    }
    if let Some(instance) = p.intent.instance() {
        // Never rebuild a version its profile or game is using.
        players::ensure_paths_idle(&[&instance.folder, &p.ctx.profile])?;
    }
    let marker = destination.join(versions::INSTALLING);
    if matches!(p.intent, BuildIntent::New) && !marker.try_exists()? {
        std::fs::File::create_new(&marker)?;
    }
    let _stay_awake = super::awake::BuildInhibitor::acquire();
    cancel.check()?;
    if let Some(ui) = &options.nvidia_cache {
        raise_nvidia_cache(ui, &p.ctx.home, progress, record);
        // Cancel pressed during the administrator prompt still follows fresh-install cleanup.
        cancel.check()?;
    }
    let reused = super::reuse::existing(p, options, cancel, progress).unwrap_or_else(|error| {
        eprintln!("Could not reuse the existing game: {error:#}");
        None
    });
    cancel.check()?;
    let folder = if let Some(folder) = reused {
        record(
            "launcher",
            "[INFO] Reused verified files from an installed copy of this version.",
        );
        folder
    } else {
        let storage = super::requirements::BuildSpace::inspect(&p.ctx.cache, destination);
        if storage.below_estimate() {
            record(
                "launcher",
                &format!(
                    "[WARN] {}. {} Updates may use less.",
                    storage.available(),
                    storage.recommendation("en-US")
                ),
            );
        }
        run_builder(p, options, settings, cancel, progress, monitor, record)?
    };
    cancel.check()?;
    Ok(folder)
}

fn check_upgrade_paths(home: &Path, folder: &Path) -> Result<()> {
    use crate::storage::{InstallationCheck, InstallationProtection};
    match crate::storage::installation_protection(home, folder, InstallationCheck::Replace)? {
        Some(InstallationProtection::StableRegistry(_)) => bail!(
            "The previous launcher's build list still references this installation. Choose Add version to install the update separately."
        ),
        Some(InstallationProtection::Other(_)) => bail!(
            "A registered game source or external build overlaps this installation folder. Choose Add version to install the update separately."
        ),
        None => Ok(()),
    }
}

/// `folder`, the game folder the builder reported, in the spelling of the version folder `version`, when it is a folder
/// in that version's `builds`. A Linux home symlink or a Windows verbatim path can give the builder a different
/// spelling for the same directory. Keep the launcher's spelling for registry lookups.
fn built_in(folder: &Path, version: &Path) -> Option<PathBuf> {
    let builds = version.join("builds");
    let registered = builds.join(folder.file_name()?);
    (versions::is_build_in(folder, &builds) && registered.is_dir()).then_some(registered)
}

/// `build --streamline on|off` for a builder that lists the capability (None: it is told nothing of it). Before
/// `on`, Streamline's receipt goes into the profile: the builder places the runtime only with it, and never
/// writes it itself.
fn streamline_flag(
    ctx: &super::process::Context,
    exe: &Path,
    wanted: bool,
) -> Result<Option<bool>> {
    if !super::builder_cli::can(ctx, exe, "streamline")? {
        return Ok(None);
    }
    if wanted {
        versions::record_streamline_receipt(&ctx.profile)?;
    }
    Ok(Some(wanted))
}

fn run_builder(
    p: &Prepared,
    options: &Options,
    settings: &Value,
    cancel: &Cancel,
    progress: &mut dyn FnMut(&str, Option<f32>),
    monitor: &mut super::forecast::Monitor,
    record: &mut dyn FnMut(&str, &str),
) -> Result<PathBuf> {
    let available = thread::available_parallelism().map_or(1, usize::from) as u32;
    let streamline = streamline_flag(&p.ctx, &p.exe, options.streamline)?;
    let cmd = super::builder_cli::invoke(
        &p.ctx,
        &p.exe,
        super::builder_cli::Invoke::Build(super::builder_cli::Build {
            game: &p.game,
            language: &options.language,
            upscalers: &options.upscalers(),
            prepare_shaders: options.shaders,
            jobs: super::forecast::workers(settings["buildWorkers"].as_u64(), available),
            streamline,
        }),
    )?;
    let result = super::process::run_with_stages(
        cmd,
        "done",
        cancel,
        progress,
        &mut |e| monitor.observe(e),
        record,
    )?
    .checked_build()?;
    Ok(PathBuf::from(
        result["folder"]
            .as_str()
            .context("The build finished without a game folder.")?,
    ))
}

const NVIDIA_CACHE_KEY: &str = "nvidiaCacheOnBuild";

fn nvidia_cache_ticked(settings: &Value) -> bool {
    settings[NVIDIA_CACHE_KEY].as_bool().unwrap_or(false)
}

pub(super) fn save_nvidia_cache_choice(home: &Path, ticked: bool) -> String {
    match home::patch_settings(home, &json!({ NVIDIA_CACHE_KEY: ticked })) {
        Ok(()) => String::new(),
        Err(error) => format!(
            "{} {error:#}",
            crate::i18n::now(
                "Your NVIDIA shader cache choice could not be saved for later builds."
            )
        ),
    }
}

/// The launcher's Renderer switch: `"d3d12"` in launcher-settings.json (true Direct3D 12, false Vulkan). Its save, when
/// the player changes the tick.
pub(super) fn save_renderer_choice(home: &Path, d3d12: bool) -> String {
    match home::patch_settings(home, &json!({ "d3d12": d3d12 })) {
        Ok(()) => String::new(),
        Err(error) => format!(
            "{} {error:#}",
            crate::i18n::now("Your renderer choice could not be saved.")
        ),
    }
}

/// The launcher's Wave 16 switch: `"wave16"` in launcher-settings.json (true for the separate wave-16
/// compute renderer on Direct3D 12; false for the normal Direct3D 12 renderer). Its save, when the player
/// changes the tick.
pub(super) fn save_wave16_choice(home: &Path, wave16: bool) -> String {
    match home::patch_settings(home, &json!({ "wave16": wave16 })) {
        Ok(()) => String::new(),
        Err(error) => format!(
            "{} {error:#}",
            crate::i18n::now("Your wave-16 renderer choice could not be saved.")
        ),
    }
}

/// The launcher's Optimised memory switch: `"optimisedMemory"` in launcher-settings.json (true for the game's
/// lean memory profile). Its save, when the player changes the tick.
pub(super) fn save_optimised_memory_choice(home: &Path, optimised: bool) -> String {
    match home::patch_settings(home, &json!({ "optimisedMemory": optimised })) {
        Ok(()) => String::new(),
        Err(error) => format!(
            "{} {error:#}",
            crate::i18n::now("Your optimised memory choice could not be saved.")
        ),
    }
}

/// Whether a build raises NVIDIA's shader cache: only as the build screen showed the tick (Windows, a cache the
/// driver reports under 4 GB) and it was left ticked, and not while Settings' own raise or check is running (two
/// raises at once would ask for two administrator prompts).
fn wants_nvidia_cache(windows: bool, low_mb: i32, busy: bool, ticked: bool) -> bool {
    windows && low_mb > 0 && !busy && ticked
}

/// The build screen's tick (Windows): NVIDIA's global shader cache raised to 16 GB, through Windows' administrator
/// prompt when the driver wants one. A failure is logged and the build goes on; a declined prompt also unticks it
/// for later builds, so the player is not asked again at every build.
fn raise_nvidia_cache(
    ui: &slint::Weak<MainWindow>,
    home: &Path,
    progress: &mut dyn FnMut(&str, Option<f32>),
    record: &mut dyn FnMut(&str, &str),
) {
    #[cfg(windows)]
    {
        progress(&crate::i18n::now("Raising NVIDIA's shader cache…"), None);
        let (change, reading) = super::nvidia::windows::raise();
        let mut save_warning = None;
        match change {
            Ok(change) => {
                let raised = reading.as_ref().is_ok_and(|after| {
                    after.is_some_and(|after| after.confirms_raise(change.saved))
                });
                let outcome = if raised {
                    "raised to 16 GB"
                } else if change.saved {
                    "save could not be verified at 16 GB"
                } else {
                    "no change made"
                };
                let after = match &reading {
                    Ok(Some(after)) => after.to_string(),
                    Ok(None) => "driver unavailable".to_owned(),
                    Err(error) => format!("read failed ({error:#})"),
                };
                record(
                    "launcher",
                    &format!(
                        "[INFO] NVIDIA shader cache: before: {}; after: {after}; elevated helper: {}; setting saved: {}; {outcome}",
                        change.before, change.elevated, change.saved
                    ),
                );
            }
            Err(error) => {
                record("launcher", &format!("[WARN] {error:#}"));
                if error.is::<super::nvidia::windows::Declined>() {
                    let warning = save_nvidia_cache_choice(home, false);
                    if !warning.is_empty() {
                        record("launcher", &format!("[WARN] {warning}"));
                    }
                    save_warning = Some(warning);
                }
            }
        }
        let low = reading.ok().flatten().and_then(|after| after.low());
        // Queued from the build worker before its completion, including on cancellation.
        let _ = ui.upgrade_in_event_loop(move |ui| {
            let game = ui.global::<Game>();
            game.set_nvidia_cache_mb(low.unwrap_or(0) as i32);
            if let Some(warning) = save_warning {
                game.set_nvidia_cache_on_build(false);
                game.set_nvidia_cache_save_warning(warning.into());
            }
        });
    }
    #[cfg(not(windows))]
    let _ = (ui, home, progress, record);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn a_build_reported_under_the_real_home_registers_under_the_linked_home() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let real_home = temp.path().join("var/home");
        let home_link = temp.path().join("home");
        let version = real_home.join("player/versions/nightly-845-388c9d4b");
        let game = version.join("builds/default");
        fs::create_dir_all(&game)?;
        std::os::unix::fs::symlink(&real_home, &home_link)?;
        let linked_version = home_link.join("player/versions/nightly-845-388c9d4b");
        let linked_game = linked_version.join("builds/default");

        assert_eq!(built_in(&game, &linked_version), Some(linked_game.clone()));
        assert_eq!(built_in(&linked_game, &version), Some(game));
        assert_eq!(
            built_in(&version.join("builds/missing"), &linked_version),
            None
        );
        let other = real_home.join("player/versions/nightly-846/builds/default");
        fs::create_dir_all(&other)?;
        assert_eq!(built_in(&other, &linked_version), None);
        Ok(())
    }

    #[test]
    fn updating_an_inactive_version_uses_its_source_and_preserves_profile_defaults() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let profile = root.join("profiles/default");
        fs::create_dir_all(&profile)?;
        let active_source = root.join("active.nup");
        let other_source = root.join("other.nup");
        fs::write(&active_source, b"active")?;
        fs::write(&other_source, b"other")?;
        let setup = |tag: &str, source: &Path| -> Result<versions::Version> {
            let folder = root.join("versions").join(tag);
            crate::game::fake_version(&folder)?;
            versions::register(root, tag, source, &folder.join("builds/default"), &[])?;
            versions::selected(root, Some(&folder))
        };
        let active = setup("nightly-20-abcd", &root.join("old.nup"))?;
        let other = setup("nightly-21-abcd", &other_source)?;
        let profile_file = profile.join("profile.json");
        let profile_data = json!({"v":1,"name":"Player","version":active.id,"game":active_source});
        home::write_json(&profile_file, &profile_data)?;
        home::patch_settings(root, &json!({"language":"en-US","nup":active_source}))?;
        let settings = home::settings(root)?;
        let ctx = Context {
            home: root.into(),
            cache: home::work(root, &settings).join("longshot-builder"),
            profile: profile.clone(),
            settings: settings.clone(),
        };
        let intent = BuildIntent::Update(other.clone());
        assert_eq!(build_source(&ctx, &intent)?, Some(other_source.clone()));
        assert_eq!(
            build_source(&ctx, &BuildIntent::Update(active))?,
            Some(active_source.clone())
        );
        assert_eq!(build_source(&ctx, &BuildIntent::New)?, Some(active_source));
        let options = Options {
            dlss: false,
            fsr: false,
            xess: false,
            language: "fr".into(),
            shaders: false,
            nvidia_cache: None,
            streamline: false,
        };
        // (the profile's own game language, which an update of another version must leave alone)
        fs::write(profile.join("settings.ini"), "game_language=zh-Hans\n")?;
        let prepared = Prepared {
            ctx,
            game: other_source.clone(),
            exe: other.folder.join(super::super::process::executable()),
            tag: other.tag.clone(),
            intent,
        };
        remember_build_options(&prepared, &options, &other)?;
        assert_eq!(home::read_json(&profile_file)?, profile_data);
        assert_eq!(
            players::game_language(&profile, players::SettingsForm::Ini).as_deref(),
            Some("zh-Hans")
        );
        assert_eq!(home::settings(root)?, settings);

        fs::remove_file(other_source)?;
        assert_eq!(build_source(&prepared.ctx, &prepared.intent)?, None);
        Ok(())
    }

    #[test]
    fn updating_a_discovered_copy_explains_how_to_add_a_managed_copy() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let custom = root.join("library");
        home::patch_settings(root, &json!({"buildsFolder": custom}))?;
        let folder = custom.join("external");
        crate::game::fake_version(&folder)?;
        fs::write(folder.join("builds/default/longshot"), b"synthetic")?;
        home::write_json(
            &folder.join("longshot_release.json"),
            &json!({"v":1,"version":"nightly-1"}),
        )?;
        home::write_json(
            &folder.join("builds/default/longshot_build.json"),
            &json!({"format":1,"builder":"nightly-1"}),
        )?;
        // A copy another launcher made carries its record: the scan lists it, it is not owned.
        crate::game::describe_fake_version(&folder, "nightly-1")?;
        let instance = versions::selected(root, Some(&folder))?;
        let error = BuildIntent::Update(instance)
            .check_ownership(root)
            .unwrap_err();
        assert!(error.to_string().contains("Add version"));
        assert_eq!(fs::read_dir(custom)?.count(), 1);
        Ok(())
    }

    #[test]
    fn shared_updates_explain_why_a_separate_installation_is_needed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let active = root.join("versions/nightly-1");
        crate::game::fake_version(&active)?;
        let build = active.join("builds/default");
        let stable = root.join(crate::game::registry::STABLE);
        home::write_json(&stable, &json!({"format":1,"builds":[{"folder":build}]}))?;
        let error = check_upgrade_paths(root, &active).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("previous launcher's build list still references")
        );
        assert!(error.to_string().contains("Choose Add version"));

        let original = active.join("original.nup");
        home::write_json(&stable, &json!({"format":1,"builds":[{"nup":original}]}))?;
        let error = check_upgrade_paths(root, &active).unwrap_err();
        assert!(error.to_string().contains("registered game source"));
        assert!(error.to_string().contains("Choose Add version"));
        Ok(())
    }

    #[test]
    fn an_update_builds_in_the_same_folder_and_keeps_the_id_and_player_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let version = root.join("versions/0123456789abcdef");
        let build = version.join("builds/default");
        fs::create_dir_all(&build)?;
        let profile = root.join("profiles/default");
        fs::create_dir_all(&profile)?;
        home::write_json(
            &profile.join("profile.json"),
            &json!({"v":1,"name":"Default","version":"0123456789abcdef"}),
        )?;
        let exe = version.join(crate::game::process::executable());
        fs::write(
            &exe,
            r#"#!/bin/sh
set -eu
if [ "$1" = info ]; then
    echo '{"v":1,"type":"info","protocol":2,"capabilities":{}}'
elif [ "$1" = build ]; then
    printf '%s\n' "$@" >build.args
    mkdir -p builds/default
    echo new > builds/default/game.bin
    printf '{"v":1,"type":"done","folder":"%s/builds/default"}\n' "$PWD"
fi
"#,
        )?;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))?;
        fs::write(build.join("game.bin"), b"old")?;
        fs::write(build.join("longshot_options.ini"), b"player choices")?;
        let game = root.join("my copy.nup");
        fs::write(&game, [])?;
        versions::register(root, "nightly-1-aaaaaaaa", &game, &build, &[])?;
        let instance = versions::selected(root, None)?;
        let before = crate::game::registry::record(&version).unwrap();
        let options = Options {
            dlss: false,
            fsr: false,
            xess: false,
            language: "fr".into(),
            shaders: false,
            nvidia_cache: None,
            streamline: false,
        };
        execute_build(
            Prepared {
                ctx: Context::load(root)?,
                game: game.clone(),
                exe,
                tag: "nightly-2-bbbbbbbb".into(),
                intent: BuildIntent::Update(instance),
            },
            &options,
            &json!({}),
            &Cancel::default(),
            &mut |_, _| {},
            &mut super::super::forecast::Monitor::new(None, &json!({}), false, true),
        )?;
        assert_eq!(fs::read(build.join("game.bin"))?, b"new\n");
        assert_eq!(
            fs::read(build.join("longshot_options.ini"))?,
            b"player choices"
        );
        let args = fs::read_to_string(version.join("build.args"))?;
        assert!(args.contains("--language\nfr\n"));
        assert!(args.contains("--upscaler\nnone\n"));
        let record = crate::game::registry::record(&version).unwrap();
        assert_eq!(record["id"], before["id"]);
        assert_eq!(record["version"], "nightly-2-bbbbbbbb");
        assert_eq!(record["previousTags"], json!(["nightly-1-aaaaaaaa"]));
        assert_eq!(fs::read_dir(root.join("versions"))?.count(), 1);
        assert_eq!(versions::selected(root, None)?.folder, version);
        Ok(())
    }

    #[test]
    fn successful_build_and_play_reuse_the_profile_and_registered_version() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let version = root.join("versions/v3.2.0");
        let profile = root.join("profiles/default");
        fs::create_dir_all(&version)?;
        fs::create_dir_all(&profile)?;
        home::write_json(
            &profile.join("profile.json"),
            &json!({"v":1,"name":"Default","unknown":[{"ok":true}]}),
        )?;
        let exe = version.join(crate::game::process::executable());
        // A real child process with the supported NDJSON ABI. The fixture never reads game content.
        fs::write(
            &exe,
            r#"#!/bin/sh
set -eu
if [ "$1" = mod ] && [ "$6" = installed ]; then
    echo '{"ok":true,"result":{"mods":[]}}'
elif [ "$1" = info ]; then
    test "$2" = --profile
    test -f "$3/profile.json"
    printf '{"v":1,"type":"info","protocol":2,"capabilities":{},"build":{"present":true,"up_to_date":true,"folder":"%s/builds/code-mod"}}\n' "$PWD"
elif [ "$1" = build ]; then
    printf '%s\n' "$@" >build.args
    test -d "$3"
    echo 'unstructured fixture stdout'
    echo 'fixture stderr' >&2
    for i in 1 2; do
        echo '{"v":1,"type":"stage","stage":"compile","text":"Compiling the game"}'
        echo '{"v":1,"type":"progress","stage":"compile","fraction":0.5}'
    done
    mkdir -p builds/default
    printf '{"v":1,"type":"done","folder":"%s/builds/default"}\n' "$PWD"
else
    printf '%s\n' "$@" >play.args
    printf '%s' "${RX_VK_FSR_DIR:-}" >play.fsr
fi
"#,
        )?;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))?;
        let game = root.join("my copy.nup");
        fs::write(&game, [])?;
        let prepared = Prepared {
            ctx: Context::load(root)?,
            game: game.clone(),
            exe,
            tag: "v3.2.0".into(),
            intent: BuildIntent::New,
        };
        let options = Options {
            dlss: false,
            fsr: false,
            xess: false,
            language: "en-US".into(),
            shaders: false,
            nvidia_cache: None,
            streamline: false,
        };
        execute_build(
            prepared,
            &options,
            &json!({"buildWorkers":2}),
            &Cancel::default(),
            &mut |_, _| {},
            &mut super::super::forecast::Monitor::new(None, &json!({}), false, false),
        )?;
        let transcript = fs::read_to_string(root.join("logs/last-build.log"))?;
        assert!(transcript.contains("Install started · target v3.2.0"));
        assert!(transcript.contains("Input <game source> · profile <profile>"));
        let (_, finalization) = transcript
            .split_once(r#""type":"done""#)
            .expect("builder finished");
        assert!(finalization.contains("Registering the installation"));
        assert!(finalization.trim_end().ends_with("[INFO] Build completed"));
        assert_eq!(transcript.matches("Compiling the game").count(), 2);
        assert_eq!(transcript.matches(r#""type":"progress""#).count(), 2);
        assert!(transcript.contains("stdout\tunstructured fixture stdout"));
        assert!(transcript.contains("stderr\tfixture stderr"));
        let args = fs::read_to_string(version.join("build.args"))?;
        let args: Vec<_> = args.lines().collect();
        assert!(args.windows(2).any(|w| w == ["--jobs", "2"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--game", game.to_str().unwrap()])
        );
        assert!(args.windows(2).any(|w| w == ["--prepare-shaders", "off"]));
        assert!(args.windows(2).any(|w| w == ["--output", "json"]));
        assert!(!args.contains(&"--cache") && !args.contains(&"--builder-exe"));
        assert!(!args.contains(&"--accept-licenses"));
        assert!(!args.contains(&"--send-build-statistics"));
        // A builder whose `info` lists no `streamline` is never told of it.
        assert!(!args.contains(&"--streamline"));
        let catalog = versions::installed(root)?;
        assert_eq!(catalog.len(), 1);
        let state = home::read_json(&profile.join("profile.json"))?;
        assert_eq!(state["version"], "v3.2.0");
        assert_eq!(state["unknown"][0]["ok"], true);
        // Editing the instance stores the choice without starting a build.
        versions::set_modules(root, &version, &["dlss"])?;
        home::patch_settings(root, &json!({"dlssLicense":true}))?;
        assert_eq!(home::read_json(&profile.join("profile.json"))?, state);
        assert!(!version.join("play.args").exists());
        // A shortcut starts without the GUI capability cache. A reporting opt-out
        // must reach the profile-specific build that will actually run.
        let mod_build = version.join("builds/code-mod");
        fs::create_dir_all(&mod_build)?;
        fs::write(mod_build.join("longshot_crash.ini"), "send=1\n")?;
        fs::write(
            version.join("builds/default/longshot_crash.ini"),
            "send=1\n",
        )?;
        let child = versions::play(root, Some(&version.join("builds/default")), None, |_| {
            anyhow::bail!("A profile without mods should start directly.")
        })?
        .expect("the fixture requested no approvals");
        crate::game::wait_shortcut(child)?;
        assert_eq!(
            fs::read_to_string(mod_build.join("longshot_crash.ini"))?,
            "send=0\n"
        );
        assert_eq!(
            fs::read_to_string(version.join("builds/default/longshot_crash.ini"))?,
            "send=1\n"
        );
        let play = fs::read_to_string(version.join("play.args"))?;
        assert!(play.lines().any(|arg| arg == profile.to_str().unwrap()));
        assert_eq!(play.lines().next(), Some("play"));
        // A shortcut lets the builder show its own windows.
        assert!(play.contains("--output\nuser\n"));
        assert!(
            !play
                .lines()
                .any(|arg| arg == "--no-self-update" || arg == "--upscaler")
        );
        assert!(!play.contains("--accept-licenses"));
        let receipt = home::read_json(&profile.join("profile.json"))?;
        // Play takes the version's upscalers from the profile.
        assert_eq!(receipt["upscalers"], json!(["dlss"]));
        assert_eq!(
            receipt["licenses"]["nvidia"],
            "9981c6350dc58c0ce21f024fd65e31e851c31689"
        );
        // Nor does its play write Streamline into the profile.
        assert!(receipt.get("streamline").is_none());
        assert!(receipt["licenses"].get("streamline").is_none());
        versions::set_modules(root, &version, &[])?;
        let pinned = versions::play(root, Some(&version), Some(&profile), |_| Ok(false))?
            .expect("Steam entry with no mod approvals");
        crate::game::wait_shortcut(pinned)?;
        assert_eq!(
            home::read_json(&profile.join("profile.json"))?["upscalers"],
            json!([])
        );
        assert!(fs::read_to_string(version.join("play.fsr"))?.is_empty());
        fs::write(
            version.join("amd_fidelityfx_upscaler_vk.so"),
            b"\x7fELF\x02fixture",
        )?;
        versions::set_modules(root, &version, &["fsr4"])?;
        let pinned = versions::play(root, Some(&version), Some(&profile), |_| Ok(false))?
            .expect("Steam entry with no mod approvals");
        crate::game::wait_shortcut(pinned)?;
        assert_eq!(
            home::read_json(&profile.join("profile.json"))?["upscalers"],
            json!(["fsr4"])
        );
        assert_eq!(
            fs::read_to_string(version.join("play.fsr"))?,
            version.to_string_lossy()
        );
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod reuse_tests;

#[cfg(test)]
mod nvidia_cache_tests {
    use super::{nvidia_cache_ticked, wants_nvidia_cache};
    use serde_json::json;

    #[test]
    fn a_build_raises_the_cache_only_as_the_tick_was_shown_and_left_ticked() {
        assert!(wants_nvidia_cache(true, 1024, false, true));
        assert!(!wants_nvidia_cache(true, 1024, false, false), "unticked");
        assert!(!wants_nvidia_cache(false, 1024, false, true), "not Windows");
        assert!(
            !wants_nvidia_cache(true, 0, false, true),
            "no small cache: no tick shown"
        );
        assert!(
            !wants_nvidia_cache(true, 1024, true, true),
            "Settings' raise or check running"
        );
    }

    #[test]
    fn the_tick_defaults_to_off_and_uses_the_saved_choice() {
        assert!(!nvidia_cache_ticked(&json!({})));
        assert!(nvidia_cache_ticked(&json!({ "nvidiaCacheOnBuild": true })));
        assert!(!nvidia_cache_ticked(
            &json!({ "nvidiaCacheOnBuild": false })
        ));
    }
}

#[cfg(test)]
mod streamline_tests {
    use super::streamline_flag;
    use crate::game::process::Context;
    use crate::home;
    use anyhow::Result;
    use serde_json::json;
    use std::fs;

    /// `build --streamline`: said only to a builder that can, and the receipt goes into the profile before `on`
    /// (the builder places the runtime only with it, and never writes it).
    #[test]
    fn a_build_tells_a_capable_builder_and_writes_the_receipt_before_on() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let profile = root.join("profiles/default");
        fs::create_dir_all(&profile)?;
        home::write_json(
            &profile.join("profile.json"),
            &json!({"v": 1, "name": "Player"}),
        )?;
        let ctx = Context {
            home: root.into(),
            cache: root.join("cache"),
            profile: profile.clone(),
            settings: json!({"dlssLicense": true, "streamlineLicense": true}),
        };
        let read = || home::read_json(&profile.join("profile.json"));
        let unable = root.join("unable.exe");
        let able = root.join("able.exe");
        fs::write(&unable, b"older")?;
        fs::write(&able, b"newer builder")?;
        super::super::builder_cli::assume_can(&unable, &["play", "info"]);
        super::super::builder_cli::assume_can(&able, &["play", "info", "streamline"]);

        assert_eq!(streamline_flag(&ctx, &unable, true)?, None);
        assert_eq!(
            read()?,
            json!({"v": 1, "name": "Player"}),
            "an unable builder: nothing written"
        );
        assert_eq!(streamline_flag(&ctx, &able, false)?, Some(false));
        assert!(
            read()?["licenses"].get("streamline").is_none(),
            "off: no receipt"
        );
        assert_eq!(streamline_flag(&ctx, &able, true)?, Some(true));
        assert_eq!(
            read()?["licenses"]["streamline"],
            "625db07d4bca5abc67d781c42af7e7fb0761f1b6"
        );
        assert!(
            read()?.get("streamline").is_none(),
            "the build writes the choice, not the launcher"
        );
        Ok(())
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::built_in;
    use anyhow::Result;
    use std::fs;

    /// Longshot issue 2661: a version folder in a data folder of its own is reserved by its verbatim spelling
    /// (`\\?\C:\...`) and the builder started from it, but the builder names its game folder from its own path, which
    /// Windows gives plain.
    #[test]
    fn a_game_folder_the_builder_names_plainly_is_in_a_verbatim_version_folder() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let plain = temp.path().join("versions").join("nightly-842-86b3b9e4");
        let game = plain.join("builds").join("default");
        fs::create_dir_all(&game)?;
        let verbatim = fs::canonicalize(&plain)?;
        assert!(
            verbatim.to_string_lossy().starts_with(r"\\?\"),
            "{}",
            verbatim.display()
        );
        // (accepted, and carried on in the version folder's own spelling, the one the registry's lookups use)
        let in_verbatim = verbatim.join("builds").join("default");
        assert_eq!(
            built_in(&game, &verbatim),
            Some(in_verbatim.clone()),
            "{} not in {}",
            game.display(),
            verbatim.display()
        );
        assert_eq!(built_in(&in_verbatim, &plain), Some(game.clone()));
        assert_eq!(built_in(&game, &plain), Some(game.clone()));
        // (still refused: a folder that isn't there, and one outside the version's builds)
        assert_eq!(
            built_in(&plain.join("builds").join("missing"), &verbatim),
            None
        );
        let other = temp.path().join("elsewhere").join("default");
        fs::create_dir_all(&other)?;
        assert_eq!(built_in(&other, &verbatim), None);
        Ok(())
    }
}
