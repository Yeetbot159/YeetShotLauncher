//! The release builder owns the build, update and game processes. The launcher supplies the
//! selected profile, validates release downloads and presents the builder's v1 JSON events.
mod autocheck;
mod bfres;
mod builder_cli;
mod catalog;
mod channel;
mod chooser;
mod discover;
mod forecast;
pub(crate) mod languages;
mod licenses;
mod preload;
mod prune;
pub(crate) use requirements::disk as available_bytes;
mod local_builder;
mod process;
mod recovery;
pub(crate) use recovery::reconnect as reconnect_library;
pub(crate) use steam::{
    initialise_steam_access, launcher_tile_present, migrate_shortcuts, remove_launcher_tile,
    set_launcher_tile,
};
pub(crate) mod registry;
mod releases;
mod report;
mod requirements;
mod reuse;
mod romfs;
mod sharing;
mod source;
mod stable_source;
pub(crate) use stable_source::link_stable_source;
mod steam;
pub(crate) use steam::{ShortcutMove, shortcuts_to_move, shortcuts_to_move_data};
mod upscaler;
mod versions;
pub(crate) use versions::{OwnProfile, storage_versions};

use crate::{Game, MainWindow, home, players};
use anyhow::Result;
use serde_json::Value;
use slint::{ComponentHandle, Model, ModelRc, SharedString};
use std::{path::Path, thread};
mod actions;
mod awake;
mod info;
mod jobs;
mod launch;
mod library;
mod mod_review;
pub(crate) use library::FETCH_LOCK;
pub(crate) use library::{check_move_record, forget_moved_version, record_moved_version};
pub use library::{install_root, managed_folders, owned_folder};

/// Every version folder that describes itself.
pub(crate) fn playable_folders(root: &Path) -> anyhow::Result<Vec<std::path::PathBuf>> {
    Ok(versions::listed(root)?
        .into_iter()
        .map(|version| version.folder)
        .collect())
}

pub(crate) use prune::move_lease;
mod notes;
mod offline;
mod runtime_files;
pub(crate) use notes::launcher_body;
/// The Versions page is shown again: which game folder a profile builds into is asked anew (mods may have moved it).
pub use runtime_files::forget as forget_build_folders;
mod nvidia;
pub use nvidia::handle_nvidia_cache_argument;
#[cfg(any(windows, test))]
mod windowed;
mod wizard;
pub use actions::bind;

/// A version's title and the small line under it: a nightly's number and commit; a pull request's "PR #2822" and a
/// main build's "Main", each with its commit underneath; a stable release's tag. `t` translates.
fn version_title(tag: &str, t: impl Fn(&str) -> String) -> (String, String) {
    let commit = || tag.rsplit('-').next().unwrap_or_default().to_owned();
    match channel::Channel::of(tag) {
        channel::Channel::PullRequest => match channel::tag_pr(tag) {
            Some(number) => (t("PR #{0}").replace("{0}", &number.to_string()), commit()),
            None => (tag.to_owned(), String::new()),
        },
        channel::Channel::Main => (t("Main"), commit()),
        _ => match tag.strip_prefix("nightly-").and_then(|s| s.split_once('-')) {
            Some((build, revision)) => (
                format!("{} {build} · {revision}", t("Nightly")),
                String::new(),
            ),
            None => (tag.to_owned(), String::new()),
        },
    }
}

pub fn original_game(profile_dir: &Path, settings: &Value) -> Result<Option<std::path::PathBuf>> {
    let profile = home::read_json(&profile_dir.join("profile.json"))?;
    Ok(profile["game"]
        .as_str()
        .map(|p| profile_dir.join(p))
        .or_else(|| source::read(settings)))
}

pub fn drop_file(ui: &MainWindow, home: &Path, path: &Path) -> Result<()> {
    let game = ui.global::<Game>();
    anyhow::ensure!(
        !game.get_busy()
            && game.get_license().is_empty()
            && !game.get_folders_open()
            && matches!(
                game.get_step(),
                crate::GameStep::Files | crate::GameStep::Settings
            ),
        "Finish the current operation first."
    );
    let path = process::validated_source(path)?;
    // An update can target another installation. Its source stays local to that wizard.
    if game.get_update_target().is_empty() {
        chooser::remember_for_player(home, &path)?;
    }
    if game.get_source_path().as_str() == path.to_string_lossy() {
        if game.get_step() == crate::GameStep::Files {
            game.invoke_retry_check();
        }
        return Ok(());
    }
    game.set_source_path(path.to_string_lossy().as_ref().into());
    game.set_step(crate::GameStep::Files);
    game.set_file_error(false);
    game.set_status("".into());
    game.set_status_error(false);
    Ok(())
}
pub(crate) use launch::wait_shortcut;
pub(crate) use process::ShortcutReported;
#[cfg(windows)]
pub(crate) use process::{ChildJob, finish_starting};
pub use versions::{play, select_folder};

/// Whether any version of Longshot is installed. A shortcut the stable launcher made plays nothing until one is.
pub(crate) fn has_versions(home: &Path) -> bool {
    versions::listed(home).is_ok_and(|v| !v.is_empty())
}

/// Whether `folder` is one of the stable launcher's own builds, which its shortcuts name and
/// this launcher does not play.
pub(crate) fn is_stable_build(home: &Path, folder: &Path) -> bool {
    let folder = folder.canonicalize().unwrap_or_else(|_| folder.to_owned());
    registry::stable_only(home).is_ok_and(|builds| {
        builds
            .iter()
            .any(|build| build.canonicalize().unwrap_or_else(|_| build.clone()) == folder)
    })
}

/// Resolve only the selected builder's own output folder.
pub fn selected_build(home: &Path) -> Result<std::path::PathBuf> {
    let version = versions::selected(home, None)?;
    let builds = version.folder.join("builds");
    let output = info::folder(&version.folder, &players::current_dir(home)?);
    anyhow::ensure!(
        output.is_dir() && !versions::linked(&builds) && !versions::linked(&output),
        "The selected game has no local build folder."
    );
    Ok(output)
}

/// Where a build's game writes its logs and bug reports: `diagnostics` in a build that carries its
/// image in `data/` (Longshot 4.0 on), the build folder itself before. Longshot's builder decides
/// the same way (`game_layout::diagnostics`).
pub(crate) fn diagnostics(build: &Path) -> std::path::PathBuf {
    if versions::organized_build(build) {
        build.join("diagnostics")
    } else {
        build.to_owned()
    }
}

/// The selected version's tag, for a log bundle's index: no folder name or path.
pub(crate) fn selected_tag(home: &Path) -> Option<String> {
    versions::selected(home, None)
        .ok()
        .map(|version| version.tag)
}

pub fn mod_command(home: &Path) -> Result<std::process::Command> {
    let version = versions::selected(home, None)?;
    let ctx = process::Context::load(home)?;
    ctx.mod_command(&version.folder.join(process::executable()))
}

/// Run a mod query against the exact builder that will compile or launch this profile.
/// A new installation in the build wizard may not appear in the Versions tab yet.
pub(crate) fn mod_command_for(
    home: &Path,
    exe: &Path,
    profile: &Path,
) -> Result<std::process::Command> {
    process::Context::for_profile(home, profile)?.mod_command(exe)
}

pub fn first_run(ui: &MainWindow, root: &Path) -> Result<()> {
    let game = ui.global::<Game>();
    if !crate::cpu::this_pc().runs_prebuilt() && home::settings(root)?["oldCpuNoticeSeen"] != true {
        game.set_cpu_notice(true);
    }
    if game.get_version_rows().row_count() == 0 && home::settings(root)?["setupVisited"] != true {
        let ctx = process::Context::load(root)?;
        wizard::location(ui, &ctx, &wizard::BuildIntent::New);
        game.set_first_run(true);
        game.set_step(crate::GameStep::Welcome);
        ui.set_page(crate::Page::Build);
    }
    Ok(())
}

/// Remove a managed version selected from the storage screen; `own` says what happens to its own profile.
pub fn remove_managed(home: &Path, folder: &Path, own: OwnProfile) -> Result<()> {
    let version = versions::installed(home)?
        .into_iter()
        .find(|version| version.folder == folder)
        .ok_or_else(|| {
            anyhow::anyhow!("Only an installed Longshot version can be removed here.")
        })?;
    versions::delete(home, &version, own).map(drop)
}
static CATALOG: std::sync::RwLock<Option<catalog::Catalog>> = std::sync::RwLock::new(None);

pub(crate) const LANGS: &[&str] = &[
    "en-US", "en-GB", "fr", "fr-CA", "de", "it", "es", "es-419", "pt-BR", "nl", "pl", "ru", "ja",
    "ko", "zh-Hans", "zh-Hant",
];

/// Each of [`LANGS`] by its own name, as the game's menu shows them (Longshot's `gpu/vk/vk_menu_i18n.cpp`), so a player
/// finds theirs whatever language the launcher is in. The codes stay what is saved.
pub(crate) const LANGUAGE_NAMES: &[&str] = &[
    "English (US)",
    "English (UK)",
    "Français (France)",
    "Français (Canada)",
    "Deutsch",
    "Italiano",
    "Español (España)",
    "Español (Latinoamérica)",
    "Português (Brasil)",
    "Nederlands",
    "Polski",
    "Русский",
    "日本語",
    "한국어",
    "简体中文",
    "繁體中文",
];

/// A language code's own name ([`LANGUAGE_NAMES`]), or the name of a game language a mod of the profile adds
/// ([`languages`]); the code itself for one neither has.
pub(crate) fn language_name(code: &str) -> String {
    languages::name_of(code)
}

/// The language the game of a profile's version is in now (its build's language.txt), when the profile has a version and
/// it has one: what the game shows while the profile has no game_language of its own.
/// With it, the form its game keeps the profile's settings in ([`profile_settings_form`]).
pub(crate) fn profile_built_language(
    home_dir: &Path,
    profile: &Path,
) -> (Option<String>, players::SettingsForm) {
    match versions::for_profile(home_dir, profile) {
        Ok(version) => (
            builder_cli::built_language(&version.folder),
            settings_form(&version.folder),
        ),
        Err(_) => (None, players::SettingsForm::Ini),
    }
}

/// The form the game of a profile's version keeps the profile's settings in: its build record's capability; the older
/// games' `settings.ini` for a version without it (none chosen yet, or a game from before the settings folder).
pub(crate) fn profile_settings_form(home_dir: &Path, profile: &Path) -> players::SettingsForm {
    versions::for_profile(home_dir, profile).map_or(players::SettingsForm::Ini, |version| {
        settings_form(&version.folder)
    })
}

/// The form of a version folder's game, by its default build's record (the same game in every build of it).
fn settings_form(folder: &Path) -> players::SettingsForm {
    home::read_json(&folder.join("builds/default/longshot_build.json"))
        .map_or(players::SettingsForm::Ini, |record| {
            players::SettingsForm::of_record(&record)
        })
}

pub fn refresh(ui: &MainWindow, home_dir: &Path) {
    languages::refresh(ui, home_dir, false);
    let result = (|| -> Result<()> {
        let mut versions = versions::listed(home_dir)?;
        let profile = players::current_dir(home_dir)?;
        let record = home::read_json(&profile.join("profile.json"))?;
        // The selected version is listed first.
        if let Some(at) = versions::current(&versions, &record)
            .and_then(|s| versions.iter().position(|v| std::ptr::eq(v, s)))
        {
            versions[..=at].rotate_right(1);
        }
        let selected = versions.first();
        let index = selected.map(|_| 0);
        let global = ui.global::<Game>();
        let inspected_id = global.get_inspected_version();
        let inspected = versions
            .iter()
            .position(|v| v.id == inspected_id.as_str())
            .or(index);
        let details = inspected.map(|i| &versions[i]);
        global.set_inspected_index(inspected.map_or(-1, |i| i as i32));
        global.set_inspected_version(details.map_or("", |v| v.id.as_str()).into());
        global.set_stable_installations(
            registry::stable_only(home_dir).is_ok_and(|folders| !folders.is_empty()),
        );
        global.set_selected(index.map_or(-1, |i| i as i32));
        global.set_playable(selected.is_some());
        global.set_steam_shortcut_present(details.is_some_and(|v| {
            steam::installed(
                home_dir,
                &profile,
                &record,
                &v.folder.join(process::executable()),
            )
        }));
        let catalog = CATALOG.read().unwrap();
        let sizes = SIZES.read().unwrap();
        let language = ui.global::<crate::Locale>().get_language().to_string();
        let t = |key: &str| {
            if language.is_empty() || language == "en" {
                key.to_owned()
            } else {
                crate::i18n::lookup(&language, key)
            }
        };
        let inspected_modules = details
            .map(versions::Version::modules)
            .transpose()?
            .unwrap_or_default();
        let pull_notes = releases::pull_notes(home_dir);
        let rows = versions
            .iter()
            .map(|version| {
                let update = catalog.as_ref().and_then(|c| c.update_for(&version.tag));
                // A builder already found to speak another protocol plays only once updated.
                let old = builder_cli::known_protocol(&version.folder.join(process::executable()))
                    .is_some_and(|protocol| protocol != Some(builder_cli::PROTOCOL));
                let status = if old {
                    "Needs an update"
                } else if update.is_some() {
                    "Update available"
                } else if catalog.is_some() {
                    "Up to date"
                } else {
                    "Installed"
                };
                // Keep same-release copies distinguishable when the selected/default row moves.
                let siblings = versions.iter().filter(|v| v.tag == version.tag);
                let copy_suffix = if siblings.clone().nth(1).is_some() {
                    let number = 1 + siblings.filter(|v| v.folder < version.folder).count();
                    format!(" · #{number}").into()
                } else {
                    SharedString::default()
                };
                let inspected = details.is_some_and(|v| v.folder == version.folder);
                let pull = channel::tag_pr(&version.tag).and_then(|_| pull_notes.get(&version.tag));
                let (title, subtitle) = version_title(&version.tag, t);
                crate::VersionRow {
                    pr_number: pull.map_or("", |n| n.number_and_name().0).into(),
                    pr_name: pull.map_or("", |n| n.number_and_name().1).into(),
                    pr_by: pull.map_or("", |n| n.by.as_str()).into(),
                    pr_approved: pull.is_some_and(|n| n.approved()),
                    id: version.id.as_str().into(),
                    dlss: inspected && inspected_modules.contains(&"dlss"),
                    fsr: inspected && inspected_modules.contains(&"fsr4"),
                    xess: inspected && inspected_modules.contains(&"xess"),
                    // What the builder placed, not what was asked: its build record says so.
                    streamline: inspected
                        && inspected_modules.contains(&"dlss")
                        && version.streamline()
                        && home::read_json(
                            &info::folder(&version.folder, &profile).join("longshot_build.json"),
                        )
                        .is_ok_and(|record| info::streamline_placed(&record)),
                    // (the version's builder says where the profile's game folder is, off this thread: nothing
                    // until it has, then the page is refreshed)
                    left_out: ModelRc::new(slint::VecModel::from(if inspected {
                        runtime_files::left_out(
                            &runtime_files::found(ui, home_dir, &version.folder, &profile)
                                .unwrap_or_default(),
                            &inspected_modules,
                        )
                        .into_iter()
                        .map(|l| crate::LeftOutModule {
                            name: l.name.into(),
                            url: l.url.into(),
                        })
                        .collect()
                    } else {
                        Vec::new()
                    })),
                    copy_suffix,
                    title: title.into(),
                    subtitle: subtitle.into(),
                    tag: version.tag.as_str().into(),
                    track: channel(&version.tag).into(),
                    status: status.into(),
                    size: sizes
                        .get(&version.folder)
                        .map(|n| crate::storage::format_size(*n))
                        .unwrap_or_else(|| "—".to_string())
                        .into(),
                    update: update
                        .as_deref()
                        .map(|tag| tag.strip_prefix("nightly-").unwrap_or(tag))
                        .unwrap_or_default()
                        .into(),
                }
            })
            .collect::<Vec<_>>();
        global.set_version_rows(ModelRc::new(slint::VecModel::from(rows)));
        global.set_current_tag(selected.map_or("", |v| v.tag.as_str()).into());
        global.set_update_tag(
            catalog
                .as_ref()
                .and_then(|c| selected.and_then(|v| c.update_for(&v.tag)))
                .unwrap_or_default()
                .into(),
        );
        if let Some(v) = selected {
            info::refresh(ui, home_dir, &profile, v);
        } else {
            info::invalidate();
        }
        Ok(())
    })();
    if let Err(e) = result {
        ui.global::<Game>().set_status(format!("{e:#}").into());
        ui.global::<Game>().set_status_error(true);
    }
}

fn labels(values: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(slint::VecModel::from(
        values
            .into_iter()
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    ))
}

fn check_updates(ui: &MainWindow, home_dir: &Path, work: &jobs::SharedWork, manual: bool) {
    let g = ui.global::<Game>();
    if g.get_checking() {
        return;
    }
    if manual {
        g.set_status("".into());
        g.set_status_error(false);
    }
    let installed: Vec<_> = g
        .get_version_rows()
        .iter()
        .map(|row| row.tag.to_string())
        .collect();
    g.set_checking(true);
    let weak = ui.as_weak();
    let dir = home_dir.to_owned();
    let work = work.clone();
    thread::spawn(move || {
        let result = catalog::Catalog::fetch(&installed);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let g = ui.global::<Game>();
            g.set_checking(false);
            match result {
                Ok(catalog) => {
                    preload::likely(&dir, &catalog, &work);
                    let tags = catalog.versions();
                    let buildable: Vec<_> = tags
                        .iter()
                        .filter(|t| selectable_release(t))
                        .cloned()
                        .collect();
                    if !buildable
                        .iter()
                        .any(|tag| tag == g.get_release_choice().as_str())
                    {
                        g.set_release_choice(
                            buildable
                                .first()
                                .map(String::as_str)
                                .unwrap_or_default()
                                .into(),
                        );
                    }
                    g.set_build_releases(labels(buildable));
                    g.set_releases(ModelRc::from(
                        tags.into_iter()
                            .map(|tag| crate::ReleaseNote {
                                body: catalog.notes(&tag).into(),
                                tag: tag.into(),
                            })
                            .collect::<Vec<_>>()
                            .as_slice(),
                    ));
                    g.set_pulls(labels(catalog.trusted_pulls()));
                    *CATALOG.write().unwrap() = Some(catalog);
                    g.set_catalog_generation(g.get_catalog_generation().wrapping_add(1));
                    g.set_last_version_check(chrono::Utc::now().timestamp().to_string().into());
                    refresh(&ui, &dir);
                }
                Err(e) if manual => {
                    g.set_status(format!("Could not check for versions: {e:#}").into());
                    g.set_status_error(true);
                }
                Err(_) => (),
            }
        });
    });
}
fn find_files(ui: &MainWindow) {
    let game = ui.global::<Game>();
    if game.get_searching() {
        return;
    }
    game.set_searching(true);
    let weak = ui.as_weak();
    thread::spawn(move || {
        let options: Vec<_> = discover::game_files()
            .into_iter()
            .map(|path| crate::SourceCandidate {
                path: path.to_string_lossy().as_ref().into(),
                folder: path.is_dir(),
            })
            .collect();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let g = ui.global::<Game>();
            g.set_found(ModelRc::new(slint::VecModel::from(options)));
            g.set_searching(false);
        });
    });
}

/// Enable when a stable game builder is promoted for this launcher.
pub(crate) const STABLE_BUILDS_AVAILABLE: bool = true;
const STABLE_UNAVAILABLE: &str = "Stable game builds will be available after promotion.";

fn selectable_release(tag: &str) -> bool {
    crate::update::channel_order(tag, "nightly", 3).is_some()
        || (STABLE_BUILDS_AVAILABLE && crate::update::channel_order(tag, "stable", 3).is_some())
}

fn default_track() -> &'static str {
    if !crate::cpu::this_pc().runs_prebuilt() {
        "Main"
    } else if STABLE_BUILDS_AVAILABLE {
        "Stable"
    } else {
        "Nightly"
    }
}

fn channel(tag: &str) -> &'static str {
    channel::Channel::of(tag).label()
}

static SIZES: std::sync::RwLock<std::collections::BTreeMap<std::path::PathBuf, u64>> =
    std::sync::RwLock::new(std::collections::BTreeMap::new());

fn inspect_library(ui: &MainWindow, root: &Path) -> Result<()> {
    let versions = versions::listed(root)?;
    let root = root.to_owned();
    let weak = ui.as_weak();
    thread::spawn(move || {
        let sizes = versions
            .into_iter()
            .filter_map(|v| crate::storage::folder_bytes(&v.folder).map(|n| (v.folder, n)))
            .collect();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            *SIZES.write().unwrap() = sizes;
            refresh(&ui, &root);
        });
    });
    Ok(())
}

#[cfg(test)]
pub(crate) fn fake_version(folder: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(folder.join("builds/default"))?;
    std::fs::write(folder.join(process::executable()), [])
}

/// The record a completed build writes last (see [`registry`]): without it a folder is no version.
#[cfg(test)]
pub(crate) fn describe_fake_version(folder: &std::path::Path, tag: &str) -> anyhow::Result<()> {
    registry::write_record(
        folder,
        &serde_json::json!({"format":1,"id":tag,"version":tag,"build":"default"}),
    )
}

/// Take the existing file `exe` for a builder of the launcher's protocol (see `builder_cli::assume_speaks`).
#[cfg(test)]
#[allow(dead_code)] // (its tests are unix-only)
pub(crate) fn assume_current_builder(exe: &Path) {
    builder_cli::assume_speaks(exe);
}

/// [`fake_version`], described as a completed version of `tag`.
#[cfg(test)]
pub(crate) fn fake_listed_version(folder: &std::path::Path, tag: &str) -> anyhow::Result<()> {
    fake_version(folder)?;
    describe_fake_version(folder, tag)
}

#[cfg(test)]
mod channel_tests {
    use super::*;

    #[test]
    fn promotion_controls_stable_game_defaults_and_new_builds() {
        assert_eq!(
            default_track(),
            if STABLE_BUILDS_AVAILABLE {
                "Stable"
            } else {
                "Nightly"
            }
        );
        assert_eq!(selectable_release("v3.0.0"), STABLE_BUILDS_AVAILABLE);
        assert!(selectable_release("nightly-53-0123abcd"));
        assert!(!selectable_release("stable"));
        assert!(!selectable_release("v1.0.0"));
    }
}

#[cfg(test)]
mod tag_tests {
    use super::channel;
    use crate::update::channel_order;

    #[test]
    fn a_pull_request_and_a_main_build_are_titled_by_what_they_are_with_the_commit_under() {
        let t = |key: &str| key.to_owned();
        let title = |tag: &str| super::version_title(tag, t);
        assert_eq!(
            title("pr-2822-7d5f9718"),
            ("PR #2822".into(), "7d5f9718".into())
        );
        assert_eq!(title("main-7d5f9718"), ("Main".into(), "7d5f9718".into()));
        assert_eq!(
            title("nightly-70-1a2b3c4d"),
            ("Nightly 70 · 1a2b3c4d".into(), String::new())
        );
        assert_eq!(title("v3.1.0"), ("v3.1.0".into(), String::new()));
        // (a tag that only looks like one: as it is)
        assert_eq!(title("pr-222"), ("pr-222".into(), String::new()));
        let german = |key: &str| {
            if key == "Main" {
                "Hauptzweig".to_owned()
            } else {
                key.to_owned()
            }
        };
        assert_eq!(
            super::version_title("main-7d5f9718", german).0,
            "Hauptzweig"
        );
    }

    #[test]
    fn game_tags_classify_and_order_by_track() {
        for (tag, track) in [
            ("v3.0.0", "Stable"),
            ("v3.1.0", "Stable"),
            ("v10.0.0", "Stable"),
            ("v3.1.0-rc.1", "Stable"),
            ("v3.1.0-rc.12", "Stable"),
            ("nightly-2029-c544828f", "Nightly"),
            ("nightly-2029-c544828f-dirty", "Nightly"),
            ("nightly-1-00000000", "Nightly"),
            ("nightly-2029", "Stable"),
            ("nightly-2029-c544828", "Stable"),
            ("nightly-2029-C544828F", "Stable"),
            ("nightly-x-c544828f", "Stable"),
            ("nightly-1234567890-c544828f", "Stable"),
            ("v3.1.0-rc.1-3-g1a2b3c4", "Stable"),
            ("v2.1.0-rc.1", "Stable"),
            ("v2.0.7", "Stable"),
            ("pr-222-1a2b3c4d", "Pull request"),
            ("pr-1-00000000", "Pull request"),
            ("pr-0-1a2b3c4d", "Stable"),
            ("pr-222-1A2B3C4D", "Stable"),
            ("pr-222-1a2b3c4", "Stable"),
            ("pr-222", "Stable"),
        ] {
            assert_eq!(channel(tag), track, "{tag}");
        }
        for (new, old) in [
            ("v3.1.0", "v3.0.14"),
            ("v3.0.10", "v3.0.9"),
            ("v4.0.0", "v3.9.9"),
            ("v10.0.0", "v9.0.0"),
            ("nightly-2030-0a1b2c3d", "nightly-2029-c544828f"),
            ("nightly-10000-aaaaaaaa", "nightly-9999-bbbbbbbb"),
            ("nightly-2029-c544828f-dirty", "nightly-2029-c544828f"),
        ] {
            let track = if channel(new) == "Nightly" {
                "nightly"
            } else {
                "stable"
            };
            let new_key = channel_order(new, track, 3).unwrap();
            let old_key = channel_order(old, track, 3).unwrap();
            assert!(new_key > old_key, "{new} must follow {old}");
        }
        for (a, b) in [
            ("v3.1.0", "v3.1.0-rc.2"),
            ("v3.1.0-rc.2", "v3.1.0-rc.1"),
            ("v3.1.0-rc.1", "v3.0.14"),
            ("nightly-2029-c544828f", "v3.1.0"),
            ("nightly-2029-c544828f", "v3.1.0-rc.3"),
            ("nightly-1-aaaaaaaa", "v3.0.1"),
            ("v3.1.0", "v2.9.0"),
            ("v3.0.0", "v2.2.0-rc.1"),
            ("v3.1.0-rc.3-248-gc544828f", "v3.1.0"),
            ("nightly-2029-c544828f", "dev"),
            ("v3.1.0", "dev"),
            ("nightly-2029-c544828f", "nightly"),
            ("pr-222-bbbbbbbb", "pr-222-1a2b3c4d"),
            ("pr-223-1a2b3c4d", "pr-222-1a2b3c4d"),
            ("pr-222-1a2b3c4d", "nightly-2029-c544828f"),
            ("pr-222-1a2b3c4d", "v3.1.0"),
        ] {
            for track in ["stable", "nightly"] {
                assert!(
                    channel_order(a, track, 3).is_none() || channel_order(b, track, 3).is_none(),
                    "{a} and {b} must not be compared on {track}"
                );
            }
        }
    }
}
