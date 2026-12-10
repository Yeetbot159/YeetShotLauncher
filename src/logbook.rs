//! Local session logs from the launcher and selected build. Logs are only read on this page.
mod entries;
mod transcript;
use crate::{Game, LogEntry, LogSession, Logbook, MainWindow, fsx, game, i18n, players};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Local};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::SystemTime,
};
pub(crate) use transcript::{BuildLog, Transcript};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

fn visible_build_log(ui: &MainWindow) -> BuildLog {
    if ui.get_page() == crate::Page::Launch {
        BuildLog::Launch
    } else {
        BuildLog::Build
    }
}

/// Where a log lives: the selected build's game logs, the build's own `logs` folder, or the launcher's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Folder {
    /// The game's logs: `diagnostics/logs` in a Longshot 4.0 build, `logs` before ([`game::diagnostics`]).
    Game,
    /// The build's `logs` folder, where its update writes in every version.
    Build,
    Launcher,
}

/// One log the page can show. The file name is its stable key; the names are English catalog keys.
#[derive(Debug)]
pub(crate) struct Source {
    pub folder: Folder,
    pub file: &'static str,
    pub group: &'static str,
    pub name: &'static str,
    pub title: &'static str,
}

const LATEST_GAME: &str = i18n::key("LATEST GAME");
const LAUNCHER: &str = i18n::key("LAUNCHER");
const EARLIER: &str = i18n::key("EARLIER");

/// Every log in the order the page lists them, grouped by what a player looks for after a problem:
/// the latest game run, what the launcher itself did, then older copies.
pub(crate) const SOURCES: [Source; 9] = [
    Source {
        folder: Folder::Game,
        file: "longshot_log.txt",
        group: LATEST_GAME,
        name: i18n::key("Game"),
        title: i18n::key("Game · latest session"),
    },
    Source {
        folder: Folder::Launcher,
        file: "last-launch.log",
        group: LATEST_GAME,
        name: i18n::key("Game launch"),
        title: i18n::key("Game launch · latest session"),
    },
    Source {
        folder: Folder::Build,
        file: "longshot_update.log",
        group: LATEST_GAME,
        name: i18n::key("Game update"),
        title: i18n::key("Game update"),
    },
    Source {
        folder: Folder::Launcher,
        file: "launcher.log",
        group: LAUNCHER,
        name: i18n::key("Launcher (running)"),
        title: i18n::key("Launcher · this session"),
    },
    Source {
        folder: Folder::Launcher,
        file: "last-build.log",
        group: LAUNCHER,
        name: i18n::key("Latest build"),
        title: i18n::key("Latest build"),
    },
    // The shortcut appends to play.log and only rotates it when it grows large.
    Source {
        folder: Folder::Launcher,
        file: "play.log",
        group: LAUNCHER,
        name: i18n::key("Play shortcut"),
        title: i18n::key("Play shortcut"),
    },
    Source {
        folder: Folder::Game,
        file: "longshot_log.1.txt",
        group: EARLIER,
        name: i18n::key("Game"),
        title: i18n::key("Game · previous session"),
    },
    Source {
        folder: Folder::Launcher,
        file: "launcher.1.log",
        group: EARLIER,
        name: i18n::key("Launcher"),
        title: i18n::key("Launcher · previous session"),
    },
    Source {
        folder: Folder::Launcher,
        file: "play.1.log",
        group: EARLIER,
        name: i18n::key("Play shortcut (older)"),
        title: i18n::key("Play shortcut · older entries"),
    },
];

/// The logs that exist, in page order. `game` and `build` are the selected build's game logs and
/// `logs` folders, when there is one.
fn present(
    game: Option<&Path>,
    build: Option<&Path>,
    launcher: &Path,
) -> Vec<(&'static Source, PathBuf)> {
    let usable = |folder: &Path| players::is_dir(folder).then(|| folder.to_owned());
    let (game, build, launcher) = (
        game.and_then(usable),
        build.and_then(usable),
        usable(launcher),
    );
    SOURCES
        .iter()
        .filter_map(|source| {
            let folder = match source.folder {
                Folder::Game => game.as_ref(),
                Folder::Build => build.as_ref(),
                Folder::Launcher => launcher.as_ref(),
            }?;
            let path = folder.join(source.file);
            players::is_file(&path).then_some((source, path))
        })
        .collect()
}

/// A build's game logs folder: `diagnostics/logs` in a Longshot 4.0 build, only while `diagnostics` is a regular
/// folder (a link there would take the page and its exports out of the build), else `logs`.
fn game_logs(build: &Path) -> Option<PathBuf> {
    let folder = game::diagnostics(build);
    (folder == build || players::is_dir(&folder)).then(|| folder.join("logs"))
}

/// The logs that exist for this launcher home, in page order, with their paths. Each path is spelled
/// with every link resolved, so that a read ([`fsx::open_in_place`]) can tell when a folder on the
/// way became a link after this check.
pub(crate) fn available(root: &Path) -> Vec<(&'static Source, PathBuf)> {
    let build = game::selected_build(root)
        .ok()
        .and_then(|build| fs::canonicalize(build).ok());
    present(
        build.as_deref().and_then(game_logs).as_deref(),
        build.map(|build| build.join("logs")).as_deref(),
        &launcher_logs(root),
    )
}

/// The launcher's own logs folder, spelled with every link resolved as [`fsx::open_in_place`]
/// needs it: the home's own spelling can lead through one (LONGSHOT_LAUNCHER_HOME, XDG_DATA_HOME).
fn launcher_logs(root: &Path) -> PathBuf {
    fs::canonicalize(root)
        .unwrap_or_else(|_| root.to_owned())
        .join("logs")
}

/// The log the live build and launch views read for `kind`, in the launcher's own logs folder.
fn live_log(root: &Path, kind: BuildLog) -> PathBuf {
    launcher_logs(root).join(kind.filename())
}

/// How long ago a log last changed, in the player's language.
fn ago(then: DateTime<Local>, now: DateTime<Local>, language: &str) -> String {
    // Each message is a literal in a `tr(...)` call, where scripts/translations.py finds it.
    let tr = |text| crate::i18n::lookup(language, text);
    let fill = |pattern: String, n: i64| pattern.replace("{0}", &n.to_string());
    let seconds = (now - then).num_seconds().max(0);
    let days = (now.date_naive() - then.date_naive()).num_days();
    if seconds < 60 {
        tr("just now")
    } else if seconds < 3600 {
        fill(tr("{0} min ago"), seconds / 60)
    } else if seconds < 86_400 {
        fill(tr("{0} h ago"), seconds / 3600)
    } else if days <= 1 {
        tr("yesterday")
    } else {
        fill(tr("{0} days ago"), days)
    }
}

fn errors_text(errors: usize, language: &str) -> String {
    match errors {
        0 => String::new(),
        1 => crate::i18n::lookup(language, "1 error"),
        n => crate::i18n::lookup(language, "{0} errors").replace("{0}", &n.to_string()),
    }
}

type Stamp = (u64, Option<SystemTime>);
static ERRORS: LazyLock<Mutex<HashMap<PathBuf, (Stamp, usize)>>> = LazyLock::new(Default::default);

/// Errors in the part of a log the viewer shows (its last MiB), counted once per size and change time.
/// A log that can't be read shows no count and is tried again next time.
fn errors(path: &Path, stamp: Stamp) -> usize {
    let mut cache = ERRORS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(seen, count)) = cache.get(path)
        && seen == stamp
    {
        return count;
    }
    let Ok((rows, _)) = preview(path) else {
        return 0;
    };
    let count = rows.iter().filter(|row| row.level == "ERROR").count();
    cache.insert(path.to_owned(), (stamp, count));
    count
}

/// The sidebar rows: each log's names, its group heading on the first row of the group, and
/// when it changed with its error count.
fn sessions(
    present: &[(&'static Source, PathBuf)],
    now: DateTime<Local>,
    language: &str,
) -> Vec<LogSession> {
    let mut group = "";
    present
        .iter()
        .map(|(source, path)| {
            let meta = path.metadata().ok();
            let modified = meta.as_ref().and_then(|m| m.modified().ok());
            let stamp = (meta.as_ref().map_or(0, fs::Metadata::len), modified);
            let heading = if source.group == group {
                ""
            } else {
                source.group
            };
            group = source.group;
            LogSession {
                key: source.file.into(),
                heading: heading.into(),
                name: source.name.into(),
                title: source.title.into(),
                when: modified
                    .map(|t| ago(t.into(), now, language))
                    .unwrap_or_default()
                    .into(),
                errors: errors_text(errors(path, stamp), language).into(),
            }
        })
        .collect()
}

/// The row to show after a refresh: the log that was selected, wherever it now is, or the first.
fn position(rows: &[LogSession], key: Option<&str>) -> Option<usize> {
    key.and_then(|key| rows.iter().position(|row| row.key == key))
        .or_else(|| (!rows.is_empty()).then_some(0))
}

/// Put the rows in the list. When the same logs are listed, the rows change in place, so the row
/// that has keyboard focus keeps it after Enter or a refresh.
fn show(book: &Logbook<'_>, rows: Vec<LogSession>) {
    let model = book.get_sessions();
    if let Some(list) = model.as_any().downcast_ref::<VecModel<LogSession>>()
        && list.row_count() == rows.len()
        && list.iter().zip(&rows).all(|(old, new)| old.key == new.key)
    {
        for (index, row) in rows.into_iter().enumerate() {
            if list.row_data(index).as_ref() != Some(&row) {
                list.set_row_data(index, row);
            }
        }
    } else {
        book.set_sessions(ModelRc::new(VecModel::from(rows)));
    }
}

fn selected_key(book: &Logbook<'_>) -> Option<SharedString> {
    let index = usize::try_from(book.get_selected()).ok()?;
    Some(book.get_sessions().row_data(index)?.key)
}

fn local(time: SystemTime) -> chrono::DateTime<chrono::Local> {
    time.into()
}

/// The name "Save a copy" proposes: which log it is and the day it was last written.
fn copy_name(path: &Path, modified: Option<SystemTime>) -> String {
    let kind = match path.file_name().and_then(|s| s.to_str()) {
        Some("longshot_log.txt") => "game".into(),
        Some("longshot_log.1.txt") => "game-previous".into(),
        Some("longshot_update.log") => "game-update".into(),
        Some("last-build.log") => "build".into(),
        Some("last-launch.log") => "launch".into(),
        Some("launcher.log") => "launcher".into(),
        Some("launcher.1.log") => "launcher-previous".into(),
        Some("play.log") => "play-shortcut".into(),
        Some("play.1.log") => "play-shortcut-previous".into(),
        // A log this list doesn't name yet keeps its own stem.
        _ => path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("log")
            .replace(['_', '.', ' '], "-"),
    };
    match modified {
        Some(time) => format!("longshot-{kind}-{}.txt", local(time).format("%Y-%m-%d")),
        None => format!("longshot-{kind}.txt"),
    }
}

/// When in the index, in UTC as the launcher's own log writes it.
fn utc(time: SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(time)
        .format("%Y-%m-%d %H:%M:%S UTC")
        .to_string()
}

/// The name "Save all logs" proposes, from when it is saved.
fn bundle_name(now: chrono::DateTime<chrono::Local>) -> String {
    format!("longshot-logs-{}.zip", now.format("%Y-%m-%d-%H%M"))
}

const INDEX: &str = "index.txt";

/// Saves every log the page lists into one zip at `out`: each under its own file name, and an
/// index.txt that names the launcher, the selected game and each file. It stays on this PC.
fn save_all(root: &Path, out: &Path) -> Result<()> {
    // The index names each log by its English title; the zip holds each under its file name.
    let logs: Vec<_> = available(root)
        .into_iter()
        .map(|(source, path)| (source.title, path))
        .collect();
    ensure!(!logs.is_empty(), "There is no local session log to save.");
    let header = format!(
        "Longshot Launcher logs\nLauncher: {}\nGame: {}\nSaved: {}\n",
        crate::update::own_tag(),
        game::selected_tag(root).unwrap_or_else(|| "none selected".into()),
        utc(SystemTime::now()),
    );
    write_bundle(out, &header, &logs)
}

fn write_bundle(out: &Path, header: &str, logs: &[(&str, PathBuf)]) -> Result<()> {
    let dest =
        tempfile::NamedTempFile::new_in(out.parent().context("Choose a destination folder.")?)?;
    let mut zip = ZipWriter::new(dest.reopen()?);
    let mut index = format!("{header}\nFiles:\n");
    let mut names = HashSet::from([INDEX.to_owned()]);
    for (label, path) in logs {
        let file = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("log.txt");
        let mut name = file.to_owned();
        for n in 2.. {
            if names.insert(name.clone()) {
                break;
            }
            name = format!("{n}-{file}");
        }
        // A log can rotate away between the list and the copy: say so rather than lose the rest.
        let opened = fsx::open_in_place(path).and_then(|input| Ok((input.metadata()?, input)));
        let (meta, input) = match opened {
            Ok(opened) => opened,
            Err(e) => {
                index.push_str(&format!("{name}  not included: {e}  ({label})\n"));
                continue;
            }
        };
        let modified = meta.modified().ok();
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .last_modified_time(players::zip_time(modified.unwrap_or_else(SystemTime::now)))
            .large_file(meta.len() >= u64::from(u32::MAX));
        zip.start_file(name.as_str(), options)?;
        // The launcher keeps writing its own log: copy what it held when the copy started.
        let bytes = std::io::copy(&mut input.take(meta.len()), &mut zip)?;
        let when = modified.map_or_else(|| "unknown".to_owned(), utc);
        index.push_str(&format!(
            "{name}  {bytes} bytes  modified {when}  ({label})\n"
        ));
    }
    zip.start_file(
        INDEX,
        SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .last_modified_time(players::zip_time(SystemTime::now())),
    )?;
    std::io::Write::write_all(&mut zip, index.as_bytes())?;
    zip.finish()?.sync_all()?;
    dest.persist(out)?;
    Ok(())
}

const PREVIEW_BYTES: u64 = 1 << 20;

/// The rows the viewer shows (the log's last MiB), and whether earlier lines were left out.
fn preview(path: &Path) -> Result<(Vec<LogEntry>, bool)> {
    ensure!(
        path.parent().is_some_and(players::is_dir) && players::is_file(path),
        "Choose a regular session log."
    );
    let mut file = fsx::open_in_place(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(PREVIEW_BYTES);
    let mut partial = false;
    if start > 0 {
        file.seek(SeekFrom::Start(start - 1))?;
        let mut previous = [0u8];
        file.read_exact(&mut previous)?;
        partial = previous[0] != b'\n';
    }
    let mut bytes = Vec::new();
    file.take(PREVIEW_BYTES).read_to_end(&mut bytes)?;
    let session = match path.file_name().and_then(|s| s.to_str()) {
        Some("last-build.log" | "last-launch.log") => "build",
        Some("launcher.log" | "launcher.1.log" | "play.log" | "play.1.log") => "launcher",
        _ => "game",
    };
    let mut reader = entries::Reader::new(session);
    let rows = String::from_utf8_lossy(&bytes)
        .lines()
        .skip(usize::from(partial))
        .filter_map(|line| reader.line(line))
        .collect::<Vec<_>>();
    Ok((rows, start != 0))
}

fn read_session(path: &Path) -> Result<(ModelRc<LogEntry>, bool)> {
    let (rows, tail) = preview(path)?;
    Ok((ModelRc::new(VecModel::from(rows)), tail))
}

fn raw(ui: &MainWindow, path: &Path) -> slint::SharedString {
    let result = || -> Result<String> {
        ensure!(
            path.parent().is_some_and(players::is_dir) && players::is_file(path),
            "There is no local session log to copy."
        );
        let mut bytes = Vec::new();
        fsx::open_in_place(path)?.read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };
    match result() {
        Ok(text) => text.into(),
        Err(e) => {
            ui.set_notice(e.to_string().into());
            Default::default()
        }
    }
}

/// The selected log's path, found by its file name so a renamed or translated label cannot change it.
fn selected(ui: &MainWindow, home: &Path) -> Option<PathBuf> {
    let key = selected_key(&ui.global::<Logbook>())?;
    available(home)
        .into_iter()
        .find(|(source, _)| source.file == key.as_str())
        .map(|(_, path)| path)
}

pub fn refresh(ui: &MainWindow, root: &Path) -> Result<()> {
    let book = ui.global::<Logbook>();
    let key = selected_key(&book);
    let present = available(root);
    let language = ui.global::<crate::Locale>().get_language();
    let rows = sessions(&present, Local::now(), &language);
    let index = position(&rows, key.as_deref());
    show(&book, rows);
    if let Some((index, (_, path))) = index.and_then(|i| Some((i, present.get(i)?))) {
        book.set_selected(index as i32);
        let (rows, tail) = read_session(path)?;
        book.set_rows(rows);
        book.set_tail(tail);
    } else {
        book.set_selected(-1);
        book.set_rows(Default::default());
        book.set_tail(false);
    }
    Ok(())
}

pub fn bind(ui: &MainWindow, root: &Path) {
    let book = ui.global::<Logbook>();
    let (weak, path) = (ui.as_weak(), root.to_owned());
    book.on_reload(move || {
        if let Some(ui) = weak.upgrade()
            && let Err(error) = refresh(&ui, &path)
        {
            ui.set_notice(error.to_string().into());
        }
    });
    let weak = ui.as_weak();
    book.on_select(move |index| {
        if let Some(ui) = weak.upgrade() {
            let book = ui.global::<Logbook>();
            book.set_selected(index);
            book.invoke_reload();
        }
    });
    let (weak, folder) = (ui.as_weak(), root.join("logs"));
    book.on_folder(move || {
        if let Err(e) = open::that_detached(&folder)
            && let Some(ui) = weak.upgrade()
        {
            ui.set_notice(e.to_string().into());
        }
    });
    let (weak, home) = (ui.as_weak(), root.to_owned());
    book.on_raw(move || {
        weak.upgrade()
            .and_then(|ui| selected(&ui, &home).map(|p| raw(&ui, &p)))
            .unwrap_or_default()
    });
    let (weak, home) = (ui.as_weak(), root.to_owned());
    book.on_save(move || {
        let Some(ui) = weak.upgrade() else { return };
        let Some(source) = selected(&ui, &home) else {
            return;
        };
        let modified = source.metadata().and_then(|m| m.modified()).ok();
        let Some(path) = rfd::FileDialog::new()
            .set_file_name(copy_name(&source, modified))
            .save_file()
        else {
            return;
        };
        let save = || -> Result<()> {
            let mut input = fsx::open_in_place(&source)?;
            let mut output = tempfile::NamedTempFile::new_in(
                path.parent().context("Choose a destination folder")?,
            )?;
            std::io::copy(&mut input, &mut output)?;
            output.persist(path)?;
            Ok(())
        };
        if let Err(e) = save() {
            ui.set_notice(format!("Saving the log: {e}").into());
        }
    });
    let (weak, home) = (ui.as_weak(), root.to_owned());
    book.on_save_all(move || {
        let Some(path) = rfd::FileDialog::new()
            .set_file_name(bundle_name(chrono::Local::now()))
            .add_filter("Zip", &["zip"])
            .save_file()
        else {
            return;
        };
        // A game log can be large: compress it away from the window's thread.
        let (weak, home) = (weak.clone(), home.clone());
        std::thread::spawn(move || {
            if let Err(e) = save_all(&home, &path) {
                let notice = format!("Saving the logs: {e}");
                let _ = weak.upgrade_in_event_loop(move |ui| ui.set_notice(notice.into()));
            }
        });
    });
    book.on_filter(|rows, search, level| {
        if search.is_empty() && level == "DEBUG" {
            return rows;
        }
        let needle = search.to_lowercase();
        let filtered = rows
            .iter()
            .filter(|row| {
                (match level.as_str() {
                    "ERROR" => row.level == "ERROR",
                    "WARN" => matches!(row.level.as_str(), "WARN" | "ERROR"),
                    "INFO" => row.level != "DEBUG",
                    _ => true,
                }) && [&row.time, &row.level, &row.source, &row.message]
                    .iter()
                    .any(|part| part.to_lowercase().contains(&needle))
            })
            .collect::<Vec<_>>();
        ModelRc::new(VecModel::from(filtered))
    });
    let live = ui.global::<Game>();
    let (weak, home) = (ui.as_weak(), root.to_owned());
    let previous = std::cell::Cell::new(None);
    live.on_refresh_log(move || {
        let Some(ui) = weak.upgrade() else { return };
        let kind = visible_build_log(&ui);
        let path = live_log(&home, kind);
        if !path.parent().is_some_and(players::is_dir) || !players::is_file(&path) {
            return;
        }
        let stamp = path
            .metadata()
            .ok()
            .map(|m| (kind, m.len(), m.modified().ok()));
        let game = ui.global::<Game>();
        if stamp != previous.get() || game.get_log_rows().row_count() == 0 {
            if let Ok((rows, tail)) = read_session(&path) {
                game.set_log_rows(rows);
                game.set_log_tail(tail);
            }
            previous.set(stamp);
        }
    });
    let (weak, home) = (ui.as_weak(), root.to_owned());
    live.on_raw_log(move || {
        weak.upgrade()
            .map(|ui| raw(&ui, &live_log(&home, visible_build_log(&ui))))
            .unwrap_or_default()
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::{fs::File, time::Duration};
    use zip::ZipArchive;

    fn entries(zip: &Path) -> Result<Vec<(String, String)>> {
        let mut archive = ZipArchive::new(File::open(zip)?)?;
        (0..archive.len())
            .map(|i| {
                let mut entry = archive.by_index(i)?;
                let mut text = String::new();
                entry.read_to_string(&mut text)?;
                Ok((entry.name()?.into_owned(), text))
            })
            .collect()
    }

    #[test]
    fn save_all_zips_every_listed_log_with_an_index() -> Result<()> {
        let home = tempfile::tempdir()?;
        let logs = home.path().join("logs");
        fs::create_dir(&logs)?;
        fs::write(logs.join("launcher.log"), "launcher started\n")?;
        fs::write(logs.join("last-build.log"), "built\n")?;
        fs::write(logs.join("notes.txt"), "not a session log")?;
        let out = home.path().join("bundle.zip");
        save_all(home.path(), &out)?;
        let files: std::collections::HashMap<_, _> = entries(&out)?.into_iter().collect();
        let mut names: Vec<_> = files.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, [INDEX, "last-build.log", "launcher.log"]);
        assert_eq!(files["launcher.log"], "launcher started\n");
        assert_eq!(files["last-build.log"], "built\n");
        let mut left: Vec<_> = fs::read_dir(home.path())?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<std::io::Result<_>>()?;
        left.sort();
        assert_eq!(
            left,
            ["bundle.zip", "logs"],
            "no temporary file is left behind"
        );
        let index = &files[INDEX];
        assert!(index.starts_with("Longshot Launcher logs\n"), "{index}");
        assert!(index.contains(&format!("Launcher: {}\n", crate::update::own_tag())));
        assert!(index.contains("Game: none selected\n"));
        assert!(index.contains("\nSaved: 20"), "{index}");
        assert!(
            index.contains("launcher.log  17 bytes  modified 20"),
            "{index}"
        );
        assert!(index.contains(" UTC  (Launcher"), "{index}");
        assert!(
            index.contains("last-build.log  6 bytes  modified "),
            "{index}"
        );
        assert!(!index.contains("notes.txt"));
        assert!(!index.contains(&home.path().display().to_string()));
        Ok(())
    }

    /// A launcher home whose profile plays `tag`, and that version's build folder.
    fn home_playing(tag: &str) -> Result<(tempfile::TempDir, PathBuf)> {
        let home = tempfile::tempdir()?;
        let version = home.path().join("versions").join(tag);
        game::fake_listed_version(&version, tag)?;
        let profile = home.path().join("profiles/default");
        fs::create_dir_all(&profile)?;
        crate::home::write_json(
            &home.path().join("settings.json"),
            &serde_json::json!({"format":2,"currentProfile":"default"}),
        )?;
        crate::home::write_json(
            &profile.join("profile.json"),
            &serde_json::json!({"v":1,"name":"Player","version":tag}),
        )?;
        Ok((home, version.join("builds/default")))
    }

    /// Each listed log's file name and what it holds, which says which folder it came from.
    fn listed(home: &Path) -> Result<Vec<(&'static str, String)>> {
        available(home)
            .into_iter()
            .map(|(source, path)| Ok((source.file, fs::read_to_string(path)?)))
            .collect()
    }

    #[test]
    fn an_organized_build_s_game_logs_are_found_in_its_diagnostics_folder() -> Result<()> {
        // Longshot 4.0 builds carry their image in data/: the game writes its logs in
        // diagnostics/logs and the update its own in logs/ (Longshot's game_layout and play.rs).
        let (home, build) = home_playing("nightly-70-1a2b3c4d")?;
        fs::create_dir_all(build.join("data"))?;
        fs::write(build.join("data/image.bin"), [])?;
        let game_logs = build.join("diagnostics/logs");
        fs::create_dir_all(&game_logs)?;
        fs::write(game_logs.join("longshot_log.txt"), "this run\n")?;
        fs::write(game_logs.join("longshot_log.1.txt"), "the run before\n")?;
        fs::create_dir_all(build.join("logs"))?;
        fs::write(build.join("logs/longshot_update.log"), "updated\n")?;
        assert_eq!(
            listed(home.path())?,
            [
                ("longshot_log.txt", "this run\n".into()),
                ("longshot_update.log", "updated\n".into()),
                ("longshot_log.1.txt", "the run before\n".into()),
            ]
        );
        let out = home.path().join("bundle.zip");
        save_all(home.path(), &out)?;
        let files: HashMap<_, _> = entries(&out)?.into_iter().collect();
        assert_eq!(files["longshot_log.txt"], "this run\n");
        assert_eq!(files["longshot_log.1.txt"], "the run before\n");
        assert!(files[INDEX].contains("Game: nightly-70-1a2b3c4d\n"));

        // A build from before keeps everything in logs/; an organized one's stale copy there is not its log.
        fs::write(build.join("logs/longshot_log.txt"), "a flat run\n")?;
        assert_eq!(
            listed(home.path())?[0],
            ("longshot_log.txt", "this run\n".into())
        );
        fs::remove_file(build.join("data/image.bin"))?;
        assert_eq!(
            listed(home.path())?[0],
            ("longshot_log.txt", "a flat run\n".into())
        );
        Ok(())
    }

    #[test]
    fn a_linked_diagnostics_folder_is_never_read_through() -> Result<()> {
        // diagnostics/ linked elsewhere would take the page and its exports out of the build: its
        // game logs are left out, and the update log in the build's own logs/ is still listed.
        let (home, build) = home_playing("nightly-70-1a2b3c4d")?;
        fs::create_dir_all(build.join("data"))?;
        fs::write(build.join("data/image.bin"), [])?;
        fs::create_dir_all(build.join("logs"))?;
        fs::write(build.join("logs/longshot_update.log"), "updated\n")?;
        let elsewhere = home.path().join("elsewhere");
        fs::create_dir_all(elsewhere.join("logs"))?;
        fs::write(
            elsewhere.join("logs/longshot_log.txt"),
            "not this build's\n",
        )?;
        link_folder(&elsewhere, &build.join("diagnostics"))?;

        assert_eq!(
            listed(home.path())?,
            [("longshot_update.log", "updated\n".into())]
        );
        let out = home.path().join("bundle.zip");
        save_all(home.path(), &out)?;
        let files: HashMap<_, _> = entries(&out)?.into_iter().collect();
        assert!(!files.contains_key("longshot_log.txt"));
        assert_eq!(files["longshot_update.log"], "updated\n");
        Ok(())
    }

    #[test]
    fn a_log_whose_folder_becomes_a_link_after_it_is_listed_is_not_read() -> Result<()> {
        // The page lists the logs; diagnostics/ is then swapped for a link before a read (while
        // Save a copy's dialog is open, say). The preview and the zip refuse the game log there.
        let (home, build) = home_playing("nightly-70-1a2b3c4d")?;
        fs::create_dir_all(build.join("data"))?;
        fs::write(build.join("data/image.bin"), [])?;
        fs::create_dir_all(build.join("diagnostics/logs"))?;
        fs::write(
            build.join("diagnostics/logs/longshot_log.txt"),
            "this run\n",
        )?;
        fs::create_dir_all(build.join("logs"))?;
        fs::write(build.join("logs/longshot_update.log"), "updated\n")?;
        let logs: Vec<_> = available(home.path())
            .into_iter()
            .map(|(source, path)| (source.title, path))
            .collect();
        assert_eq!(logs.len(), 2);
        assert!(preview(&logs[0].1).is_ok());

        let elsewhere = home.path().join("elsewhere");
        fs::create_dir_all(elsewhere.join("logs"))?;
        fs::write(
            elsewhere.join("logs/longshot_log.txt"),
            "not this build's\n",
        )?;
        fs::rename(build.join("diagnostics"), home.path().join("moved"))?;
        link_folder(&elsewhere, &build.join("diagnostics"))?;

        assert!(preview(&logs[0].1).is_err());
        let out = home.path().join("bundle.zip");
        write_bundle(&out, "Longshot Launcher logs\n", &logs)?;
        let files: HashMap<_, _> = entries(&out)?.into_iter().collect();
        assert!(!files.contains_key("longshot_log.txt"));
        assert!(files[INDEX].contains("longshot_log.txt  not included: "));
        assert_eq!(files["longshot_update.log"], "updated\n");
        Ok(())
    }

    #[test]
    fn the_live_logs_are_read_under_a_launcher_home_reached_through_a_link() -> Result<()> {
        // LONGSHOT_LAUNCHER_HOME or XDG_DATA_HOME can lead through a link: the live build and
        // launch views still read their logs there.
        let root = tempfile::tempdir()?;
        let real = root.path().join("real");
        fs::create_dir_all(real.join("logs"))?;
        fs::write(real.join("logs/last-build.log"), "built\n")?;
        fs::write(real.join("logs/last-launch.log"), "launched\n")?;
        let home = root.path().join("home");
        link_folder(&real, &home)?;
        for kind in [BuildLog::Build, BuildLog::Launch] {
            preview(&live_log(&home, kind))?;
        }
        // Windows names are not case-sensitive: a `Logs` folder is the launcher's `logs`.
        #[cfg(windows)]
        {
            let other = root.path().join("other");
            fs::create_dir_all(other.join("Logs"))?;
            fs::write(other.join("Logs/last-build.log"), "built\n")?;
            preview(&live_log(&other, BuildLog::Build))?;
        }
        Ok(())
    }

    /// A folder link at `link` to `target`: a junction on Windows, a symbolic link elsewhere.
    fn link_folder(target: &Path, link: &Path) -> Result<()> {
        #[cfg(windows)]
        junction::create(target, link)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link)?;
        Ok(())
    }

    fn at(day: u32, hour: u32, minute: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 11, day, hour, minute, 0)
            .single()
            .expect("a plain local time")
    }

    fn write(path: &Path, text: &str, modified: DateTime<Local>) -> Result<()> {
        fs::write(path, text)?;
        File::options()
            .write(true)
            .open(path)?
            .set_modified(modified.into())?;
        Ok(())
    }

    /// A launcher logs folder and a build logs folder holding every known log.
    fn folders() -> Result<(tempfile::TempDir, PathBuf, PathBuf)> {
        let root = tempfile::tempdir()?;
        let (build, launcher) = (root.path().join("build"), root.path().join("launcher"));
        fs::create_dir_all(&build)?;
        fs::create_dir_all(&launcher)?;
        for source in &SOURCES {
            let folder = match source.folder {
                Folder::Game | Folder::Build => &build,
                Folder::Launcher => &launcher,
            };
            write(&folder.join(source.file), "", at(28, 12, 0))?;
        }
        Ok((root, build, launcher))
    }

    #[test]
    fn logs_are_grouped_latest_game_then_launcher_then_earlier() -> Result<()> {
        let (_root, build, launcher) = folders()?;
        let rows = sessions(
            &present(Some(&build), Some(&build), &launcher),
            at(28, 12, 0),
            "en-US",
        );
        let listed: Vec<_> = rows
            .iter()
            .map(|row| (row.heading.as_str(), row.name.as_str(), row.key.as_str()))
            .collect();
        assert_eq!(
            listed,
            [
                ("LATEST GAME", "Game", "longshot_log.txt"),
                ("", "Game launch", "last-launch.log"),
                ("", "Game update", "longshot_update.log"),
                ("LAUNCHER", "Launcher (running)", "launcher.log"),
                ("", "Latest build", "last-build.log"),
                ("", "Play shortcut", "play.log"),
                ("EARLIER", "Game", "longshot_log.1.txt"),
                ("", "Launcher", "launcher.1.log"),
                ("", "Play shortcut (older)", "play.1.log"),
            ]
        );
        let unique: std::collections::HashSet<_> = SOURCES.iter().map(|s| s.file).collect();
        assert_eq!(unique.len(), SOURCES.len(), "each file is its own key");
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn save_all_refuses_an_empty_list_and_keeps_names_apart() -> Result<()> {
        let home = tempfile::tempdir()?;
        assert!(save_all(home.path(), &home.path().join("none.zip")).is_err());
        assert!(!home.path().join("none.zip").exists());
        let (game, launcher) = (home.path().join("game"), home.path().join("launcher"));
        fs::create_dir(&game)?;
        fs::create_dir(&launcher)?;
        fs::write(game.join("play.log"), "game")?;
        fs::write(launcher.join("play.log"), "launcher")?;
        fs::write(launcher.join(INDEX), "a log named like the index")?;
        let out = home.path().join("bundle.zip");
        let logs = [
            ("Game", game.join("play.log")),
            ("Launcher", launcher.join("play.log")),
            ("Odd", launcher.join(INDEX)),
            ("Gone", launcher.join("launcher.1.log")),
        ];
        write_bundle(&out, "Header\n", &logs)?;
        let files = entries(&out)?;
        let names: Vec<_> = files.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["play.log", "2-play.log", "2-index.txt", INDEX]);
        assert_eq!(files[1].1, "launcher");
        assert!(files[3].1.starts_with("Header\n\nFiles:\n"));
        assert!(files[3].1.contains("launcher.1.log  not included: "));
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn each_row_says_when_its_log_changed_and_its_errors() -> Result<()> {
        let (_root, build, launcher) = folders()?;
        let now = at(28, 12, 0);
        write(
            &launcher.join("last-build.log"),
            "2026-11-28T10:00:00Z  {\"v\":1,\"type\":\"error\",\"text\":\"A unit failed\"}\n",
            at(28, 10, 0),
        )?;
        write(
            &build.join("longshot_log.1.txt"),
            "12:00:00.000 [ERROR] One\n12:00:01.000 [ERROR] Two\n",
            at(27, 9, 0),
        )?;
        let rows = sessions(&present(Some(&build), Some(&build), &launcher), now, "fr");
        let row = |key: &str| rows.iter().find(|row| row.key == key).expect("listed");
        let latest_build = row("last-build.log");
        assert_eq!(latest_build.when, "il y a 2 h");
        assert_eq!(latest_build.errors, "1 erreur");
        assert_eq!(latest_build.title, "Latest build");
        let earlier = row("longshot_log.1.txt");
        assert_eq!(earlier.when, "hier");
        assert_eq!(earlier.errors, "2 erreurs");
        assert_eq!(earlier.name, "Game");
        assert_eq!(earlier.title, "Game · previous session");
        let clean = row("launcher.log");
        assert_eq!(clean.when, "à l'instant");
        assert_eq!(clean.errors, "");
        Ok(())
    }

    #[test]
    fn missing_logs_and_groups_are_hidden() -> Result<()> {
        let (_root, build, launcher) = folders()?;
        for file in ["longshot_log.txt", "launcher.1.log", "play.1.log"] {
            fs::remove_file(build.join(file)).or_else(|_| fs::remove_file(launcher.join(file)))?;
        }
        fs::remove_file(build.join("longshot_log.1.txt"))?;
        let rows = sessions(
            &present(Some(&build), Some(&build), &launcher),
            at(28, 12, 0),
            "en-US",
        );
        let headed: Vec<_> = rows
            .iter()
            .map(|row| (row.heading.as_str(), row.key.as_str()))
            .collect();
        // The heading moves to the first log left in its group; an empty group disappears.
        assert_eq!(
            headed,
            [
                ("LATEST GAME", "last-launch.log"),
                ("", "longshot_update.log"),
                ("LAUNCHER", "launcher.log"),
                ("", "last-build.log"),
                ("", "play.log"),
            ]
        );
        // With no selected build, only the launcher's own logs are listed.
        let launcher_only = present(None, None, &launcher);
        assert!(
            launcher_only
                .iter()
                .all(|(s, _)| s.folder == Folder::Launcher)
        );
        assert_eq!(launcher_only.len(), 4);
        Ok(())
    }

    #[test]
    fn every_name_title_and_heading_is_translated() {
        for source in &SOURCES {
            for text in [source.group, source.name, source.title] {
                assert_ne!(
                    crate::i18n::lookup("fr", text),
                    text,
                    "{text} has no French translation"
                );
            }
        }
        assert_eq!(
            crate::i18n::lookup("fr", "Game · previous session"),
            "Jeu · session précédente"
        );
    }

    #[test]
    fn times_read_as_how_long_ago() {
        let now = at(28, 12, 0);
        let cases = [
            (at(28, 11, 59) + chrono::Duration::seconds(30), "just now"),
            (at(28, 11, 59), "1 min ago"),
            (at(28, 11, 0) + chrono::Duration::seconds(1), "59 min ago"),
            (at(28, 11, 0), "1 h ago"),
            (at(27, 12, 1), "23 h ago"),
            (at(27, 12, 0), "yesterday"),
            (at(28, 11, 48), "12 min ago"),
            (at(28, 10, 0), "2 h ago"),
            (at(27, 13, 0), "23 h ago"),
            (at(27, 9, 0), "yesterday"),
            (at(26, 23, 0), "2 days ago"),
            (at(18, 12, 0), "10 days ago"),
            // A clock set back still reads as recent rather than negative.
            (at(28, 12, 5), "just now"),
        ];
        for (then, expected) in cases {
            assert_eq!(ago(then, now, "en-US"), expected);
        }
        assert_eq!(ago(at(28, 11, 48), now, "fr"), "il y a 12 min");
        assert_eq!(ago(at(27, 9, 0), now, "fr"), "hier");
    }

    #[cfg(not(windows))]
    #[test]
    fn errors_are_counted_as_the_viewer_filter_shows_them() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("longshot_log.txt");
        let log = "12:00:01.000 [INFO] Starting\n12:00:02.000 [ERROR] Audio device lost\n\
                   12:00:03.000 [WARN] Slow frame\n12:00:04.000 [FATAL] Out of memory\n";
        write(&path, log, at(28, 12, 0))?;
        let stamp = |path: &Path| -> Result<Stamp> {
            let meta = path.metadata()?;
            Ok((meta.len(), meta.modified().ok()))
        };
        let (rows, _) = preview(&path)?;
        let shown = rows.iter().filter(|row| row.level == "ERROR").count();
        assert_eq!(errors(&path, stamp(&path)?), shown);
        assert_eq!(shown, 2);
        assert_eq!(errors_text(2, "en-US"), "2 errors");
        assert_eq!(errors_text(1, "fr"), "1 erreur");
        assert_eq!(errors_text(0, "en-US"), "");
        // A log rewritten at the same size is counted again once its change time moves.
        let same_size = log
            .replace("[ERROR]", "[INFO] ")
            .replace("[FATAL]", "[INFO] ");
        assert_eq!(same_size.len(), log.len());
        write(&path, &same_size, at(28, 12, 1))?;
        assert_eq!(errors(&path, stamp(&path)?), 0);
        // A log that can't be read has no count, and isn't remembered as clean.
        let missing = root.path().join("gone.log");
        assert_eq!(errors(&missing, (1, None)), 0);
        assert!(!ERRORS.lock().unwrap().contains_key(&missing));
        Ok(())
    }

    #[test]
    fn proposed_names_say_which_log_and_when() {
        let day = SystemTime::UNIX_EPOCH + Duration::from_secs(1_795_000_000);
        let date = local(day).format("%Y-%m-%d").to_string();
        let name = |file: &str| copy_name(Path::new("logs").join(file).as_path(), Some(day));
        assert_eq!(
            name("longshot_log.txt"),
            format!("longshot-game-{date}.txt")
        );
        assert_eq!(
            name("launcher.1.log"),
            format!("longshot-launcher-previous-{date}.txt")
        );
        assert_eq!(name("last-build.log"), format!("longshot-build-{date}.txt"));
        assert_eq!(
            name("longshot_update.log"),
            format!("longshot-game-update-{date}.txt")
        );
        assert_eq!(
            name("play.1.log"),
            format!("longshot-play-shortcut-previous-{date}.txt")
        );
        assert_eq!(
            copy_name(Path::new("play.log"), None),
            "longshot-play-shortcut.txt"
        );
        assert_eq!(
            name("new_log.2.txt"),
            format!("longshot-new-log-2-{date}.txt")
        );
        let saved = chrono::TimeZone::with_ymd_and_hms(&chrono::Local, 2026, 11, 28, 14, 5, 0);
        assert_eq!(
            bundle_name(saved.unwrap()),
            "longshot-logs-2026-11-28-1405.zip"
        );
    }

    #[test]
    fn selection_follows_the_file_not_the_row_or_label() -> Result<()> {
        let (_root, build, launcher) = folders()?;
        let now = at(28, 12, 0);
        fs::remove_file(build.join("longshot_log.txt"))?;
        let before = sessions(
            &present(Some(&build), Some(&build), &launcher),
            now,
            "en-US",
        );
        let launcher_row = position(&before, Some("launcher.log")).expect("listed");
        // A new game log appears above it: the same file stays selected.
        write(&build.join("longshot_log.txt"), "", now)?;
        let after = sessions(&present(Some(&build), Some(&build), &launcher), now, "fr");
        let index = position(&after, Some("launcher.log")).expect("still listed");
        assert_eq!(after[index].key, "launcher.log");
        assert_eq!(index, launcher_row + 1);
        // A log that went away falls back to the first row; nothing listed selects nothing.
        assert_eq!(position(&after, Some("missing.log")), Some(0));
        assert_eq!(position(&after, None), Some(0));
        assert_eq!(position(&[], Some("launcher.log")), None);
        Ok(())
    }
}
