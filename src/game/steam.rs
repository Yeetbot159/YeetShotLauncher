mod access;
mod library;
mod vdf;
use super::process::{Cancel, Context, executable, run};
use crate::home;
use anyhow::{Context as _, Result, ensure};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, SystemTime},
};

static LIBRARY_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The profile folder a tile starts, as the record keeps it.
fn profile_key(profile: &Path) -> String {
    profile
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}

/// The version folder a tile starts, as the record keeps it.
fn version_key(version: &Path) -> String {
    version.to_string_lossy().into_owned()
}

fn name(profile: &Path, data: &serde_json::Value) -> String {
    if profile.file_name().is_some_and(|n| n == "default") {
        return "Longshot".into();
    }
    let title = data["name"]
        .as_str()
        .filter(|name| !name.trim().is_empty())
        .or_else(|| profile.file_name()?.to_str())
        .unwrap_or("Profile");
    format!("Longshot ({title})")
}

pub(super) fn installed(
    home: &Path,
    profile: &Path,
    record: &serde_json::Value,
    builder: &Path,
) -> bool {
    installed_with(home, profile, record, builder, &library::library)
}

fn installed_with(
    home: &Path,
    profile: &Path,
    record: &serde_json::Value,
    builder: &Path,
    discover: &dyn Fn() -> Option<PathBuf>,
) -> bool {
    let version = builder.parent().unwrap_or(builder);
    // (resolved before `version` becomes its key: an unknown folder abstains later instead of guessing)
    let known = super::info::known_folder(version, profile);
    let key = profile_key(profile);
    let version = version_key(version);
    if !access::may_look(home) {
        return access::recorded(home, &key, &version);
    }
    let title = name(profile, record);
    // The snapshot and the record it produces are one observation: a removal cannot land between.
    let _guard = LIBRARY_WRITE.lock().unwrap_or_else(|err| err.into_inner());
    let Some(path) = discover() else {
        // Steam cannot be found right now: keep the last answer instead of claiming it is gone.
        return access::recorded(home, &key, &version);
    };
    let Some(library) = library::Shortcuts::open(&path) else {
        return access::recorded(home, &key, &version);
    };
    let found = library
        .owned_in(home, builder, profile, &title)
        .into_iter()
        .next();
    match found {
        Some((title, app)) => {
            // (an existing tile is refreshed here as well as when it is written: a banner can appear only after
            //  a build that happened since, and the tile would otherwise keep the art it was made with)
            // (only a folder a finished probe named: guessing the default build here would hand a code-mod
            //  profile the default banner, and a copied banner looks foreign, so the correct one could never
            //  replace it afterwards. No answer yet: the refresh abstains and the next write does it)
            if let Some(game) = known {
                let _ = artwork(&path, app, Some(game.as_path()));
            }
            let _ = access::remember(
                home,
                &[access::Tile {
                    title,
                    app,
                    profile: key,
                    version,
                }],
            );
            true
        }
        None => {
            let _ = access::forget(home, &key, &version);
            false
        }
    }
}

pub(super) fn shortcut(
    ctx: &Context,
    version: &Path,
    remove: bool,
    cancel: &Cancel,
    notify: &mut dyn FnMut(&str, Option<f32>),
) -> Result<String> {
    // The player asked for this: remember it before anything is read. A read-only home still gets
    // its shortcut; it just cannot keep the permission.
    if let Err(error) = access::mark_used(&ctx.home) {
        eprintln!("Steam access record: {error}");
    }
    let path = library::library().context("Sign in to Steam before managing its shortcuts.")?;
    let library = library::Shortcuts::open(&path)
        .context("Could not read Steam’s shortcuts. Its library was left untouched.")?;
    let base = name(
        &ctx.profile,
        &home::read_json(&ctx.profile.join("profile.json"))?,
    );
    let existing = library
        .owned_in(&ctx.home, &version.join(executable()), &ctx.profile, &base)
        .into_iter()
        .next();
    let title = if let Some((title, _)) = existing {
        title
    } else {
        ensure!(
            !remove,
            "This installation has no Steam shortcut for this profile."
        );
        let installed = super::versions::selected(&ctx.home, Some(version))?;
        let title = format!("{base} · {}", installed.id);
        library.available_title(&title)
    };
    write_shortcut(ctx, version, &title, remove, cancel, notify)
}

/// The tile `title` of this version and profile written (or `remove`d) by the launcher itself: it starts the
/// launcher, which plays through the builder (no builder command writes Steam's library).
fn write_shortcut(
    ctx: &Context,
    version: &Path,
    title: &str,
    remove: bool,
    cancel: &Cancel,
    notify: &mut dyn FnMut(&str, Option<f32>),
) -> Result<String> {
    let _guard = LIBRARY_WRITE.lock().unwrap_or_else(|err| err.into_inner());
    cancel.check()?;
    notify("Updating Steam…", None);
    let path = library::library().context("Sign in to Steam before managing its shortcuts.")?;
    let builder = version.join(executable());
    let game = super::info::resolve_folder(ctx, version, &ctx.profile);
    let game = game.as_deref();
    let existing = library::Shortcuts::open(&path)
        .context("Could not read Steam’s shortcuts. Its library was left untouched.")?
        .owned_in(&ctx.home, &builder, &ctx.profile, title)
        .into_iter()
        .find(|(name, _)| name == title);
    let profile = profile_key(&ctx.profile);
    let version_name = version_key(version);
    let tile = |app| access::Tile {
        title: title.to_owned(),
        app,
        profile: profile.clone(),
        version: version_name.clone(),
    };
    let action = match (remove, existing) {
        (true, None) => {
            let _ = access::forget(&ctx.home, &profile, &version_name);
            "absent"
        }
        (true, Some((_, id))) => {
            library::remove_tile(&path, title, id)?;
            // The record follows the write in the same breath: a crash must not leave it claiming
            // a tile Steam no longer has.
            let _ = access::forget(&ctx.home, &profile, &version_name);
            "removed"
        }
        (false, Some((_, id))) => {
            let changed =
                library::use_launcher(&path, title, id, &builder, &ctx.profile, &ctx.home)?;
            if let Some(game) = game {
                let _ = steam_art(ctx, &builder, game);
            }
            artwork(&path, id, game)?;
            let _ = access::remember(&ctx.home, &[tile(id)]);
            if changed { "updated" } else { "unchanged" }
        }
        (false, None) => {
            let (exe, options) = library::launcher_command(&builder, &ctx.profile, &ctx.home)?;
            let id = library::add_tile(&path, title, &exe, &options)?;
            if let Some(game) = game {
                let _ = steam_art(ctx, &builder, game);
            }
            artwork(&path, id, game)?;
            let _ = access::remember(&ctx.home, &[tile(id)]);
            "added"
        }
    };
    Ok(format!(
        "Steam shortcut {action}.{}",
        if !matches!(action, "absent" | "unchanged") && steam_running() {
            " Restart Steam to see the change."
        } else {
            ""
        }
    ))
}

/// Does this builder carry the banner command at all? Read from its file, never by running it: an older builder
/// treats the word as arguments to the game, and asking would start it.
fn knows_steam_art(builder: &Path) -> bool {
    fs::read(builder).is_ok_and(|bytes| bytes.windows(9).any(|word| word == b"steam-art"))
}

/// Ask this version's builder for a banner. A builder that predates the command, or any failure, is optional: the
/// launcher's generated art is written either way.
fn steam_art(ctx: &Context, builder: &Path, game: &Path) -> Result<()> {
    if !knows_steam_art(builder) {
        return Ok(());
    }
    let mut command = ctx.command_for(builder, false, false)?;
    command.args(["steam-art", "--game"]).arg(game);
    let cancel = Cancel::default();
    run(command, "done", &cancel, &mut |_, _| {}).map(|_| ())
}

/// The one tile that opens the launcher itself (Settings' "Add Longshot Launcher to Steam"): no `--play`.
const LAUNCHER_TILE: &str = "Longshot Launcher";

/// Whether the signed-in Steam account has the launcher's own tile.
pub(crate) fn launcher_tile_present(home: &Path) -> bool {
    launcher_tile_present_with(home, &library::library)
}

fn launcher_tile_present_with(home: &Path, discover: &dyn Fn() -> Option<PathBuf>) -> bool {
    if !access::may_look(home) {
        return access::recorded(home, "", "");
    }
    // As in `installed_with`: the look and the record it produces are one observation.
    let _guard = LIBRARY_WRITE.lock().unwrap_or_else(|err| err.into_inner());
    let Some(path) = discover() else {
        return access::recorded(home, "", "");
    };
    let Some(shortcuts) = library::Shortcuts::open(&path) else {
        return access::recorded(home, "", "");
    };
    match shortcuts.claimed(LAUNCHER_TILE) {
        Some((_, app)) => {
            let _ = access::remember(
                home,
                &[access::Tile {
                    title: LAUNCHER_TILE.into(),
                    app,
                    profile: String::new(),
                    version: String::new(),
                }],
            );
            true
        }
        None => {
            let _ = access::forget(home, "", "");
            false
        }
    }
}

/// The launcher's own tile, removed by the uninstaller when it starts `program`: another copy's tile stays, and no
/// Steam (or an unreadable library) leaves nothing to do.
pub(crate) fn remove_launcher_tile(programs: &[std::path::PathBuf]) -> Result<()> {
    let _guard = LIBRARY_WRITE.lock().unwrap_or_else(|err| err.into_inner());
    let Some(path) = library::library() else {
        return Ok(());
    };
    let Some(shortcuts) = library::Shortcuts::open(&path) else {
        return Ok(());
    };
    // (the tile names the program as Settings saw it, which a symlink or a moved AppImage can spell differently)
    let mut ours = programs
        .iter()
        .map(|program| library::argument(program))
        .collect::<Result<Vec<_>>>()?;
    ours.extend(
        super::process::launcher_executable()
            .ok()
            .and_then(|exe| library::argument(&exe).ok()),
    );
    if let Some((tile_exe, id)) = shortcuts.claimed(LAUNCHER_TILE)
        && ours.contains(&tile_exe)
    {
        library::remove_tile(&path, LAUNCHER_TILE, id)?;
    }
    Ok(())
}

/// The launcher's own tile added (with its artwork) or removed: what to tell the player.
pub(crate) fn set_launcher_tile(home: &Path, enabled: bool) -> Result<String> {
    // The player asked for this: remember it before anything is read.
    if let Err(error) = access::mark_used(home) {
        eprintln!("Steam access record: {error}");
    }
    let _guard = LIBRARY_WRITE.lock().unwrap_or_else(|err| err.into_inner());
    let path = library::library().context("Sign in to Steam before managing its shortcuts.")?;
    let shortcuts = library::Shortcuts::open(&path)
        .context("Could not read Steam’s shortcuts. Its library was left untouched.")?;
    let exe = library::argument(&super::process::launcher_executable()?)?;
    let existing = shortcuts.claimed(LAUNCHER_TILE);
    let (action, tile) = match (enabled, existing) {
        (false, None) => ("absent", None),
        (false, Some((_, id))) => {
            library::remove_tile(&path, LAUNCHER_TILE, id)?;
            ("removed", None)
        }
        (true, Some((tile_exe, id))) if tile_exe == exe => {
            artwork(&path, id, None)?;
            ("unchanged", Some(id))
        }
        (true, existing) => {
            // The launcher moved: its tile follows (a new id, as Steam's own dialog would give it).
            if let Some((_, id)) = existing {
                library::remove_tile(&path, LAUNCHER_TILE, id)?;
            }
            let id = library::add_tile(&path, LAUNCHER_TILE, &exe, "")?;
            artwork(&path, id, None)?;
            ("added", Some(id))
        }
    };
    match tile {
        Some(app) => {
            let _ = access::remember(
                home,
                &[access::Tile {
                    title: LAUNCHER_TILE.into(),
                    app,
                    profile: String::new(),
                    version: String::new(),
                }],
            );
        }
        None => {
            let _ = access::forget(home, "", "");
        }
    }
    Ok(format!(
        "Steam shortcut {action}.{}",
        if !matches!(action, "absent" | "unchanged") && steam_running() {
            " Restart Steam to see the change."
        } else {
            ""
        }
    ))
}

/// Whether Steam runs now: it holds its library in memory and shows a change at its next start.
fn steam_running() -> bool {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};
    let Ok(mut system) = System::new() else {
        return false;
    };
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    system.processes().values().any(|process| {
        let name = process.name().to_string_lossy().to_ascii_lowercase();
        matches!(
            name.as_str(),
            "steam" | "steam.exe" | "steamwebhelper" | "steamwebhelper.exe"
        )
    })
}

/// Upgrade the signed-in user's previously registered shortcuts in place: each of ours, a builder's tile an earlier
/// launcher wrote among them, now starts the launcher for its version and profile. Unknown targets stay intact.
pub(crate) fn migrate_shortcuts(home: &Path) -> Result<()> {
    migrate_shortcuts_with(home, &library::library)
}

/// The same pass, with discovery injected: a home that never asked for a tile is not looked at, and a home that
/// predates this rule is looked at once. A missing Steam leaves the look owed for a later start.
pub(crate) fn migrate_shortcuts_with(
    home: &Path,
    discover: &dyn Fn() -> Option<PathBuf>,
) -> Result<()> {
    if !access::may_look(home) {
        return Ok(());
    }
    let Some(path) = discover() else {
        // No Steam here yet: leave the one look owed for a later start.
        return Ok(());
    };
    // The look and the record of what it did are one operation: a queued Add or Remove cannot
    // slip between them.
    let _guard = LIBRARY_WRITE.lock().unwrap_or_else(|err| err.into_inner());
    // An account that has never saved a shortcut file has an empty library, not an unknown one.
    // A file we cannot even ask about is a different thing: that is no answer, and the look stays
    // owed for a start where the folder can be read.
    let found = match path.try_exists() {
        Ok(true) => migrate_library(home, &path)?,
        Ok(false) => Vec::new(),
        Err(_) => return Ok(()),
    };
    access::settle_with(home, &found)?;
    Ok(())
}

/// Record this home's standing before anything can look at Steam.
pub(crate) fn initialise_steam_access(home: &Path) {
    access::initialise(home);
}

fn migrate_library(home: &Path, path: &Path) -> Result<Vec<access::Tile>> {
    let snapshot = library::Shortcuts::open(path).context("Could not read Steam’s shortcuts.")?;
    if snapshot.is_empty() {
        return Ok(Vec::new());
    }
    let versions = super::versions::listed(home)?;
    let records = super::registry::described(home)?;
    let mut found = Vec::new();
    for profile in crate::players::list_profiles(home)? {
        let base = name(&profile.dir, &profile.file);
        for version in &versions {
            let record = records
                .iter()
                .find(|entry| entry.folder == version.folder)
                .map(|entry| &entry.record);
            // A shortcut made before an earlier launcher moved this version still names its old folder.
            let historical_owner = |folder: &Path| {
                records
                    .iter()
                    .filter(|entry| library::history(&entry.record).iter().any(|p| p == folder))
                    .count()
            };
            let mut folders = record.map(library::history).unwrap_or_default();
            folders.retain(|old| {
                (!old.exists() || super::registry::record(old).is_none())
                    && historical_owner(old) == 1
                    && !records.iter().any(|entry| &entry.folder == old)
            });
            folders.push(version.folder.clone());
            let target = version.folder.join(executable());
            for folder in folders {
                let builder = folder.join(executable());
                for (name, id) in snapshot.owned_in(home, &builder, &profile.dir, &base) {
                    library::retarget_executable(
                        path,
                        &name,
                        id,
                        &builder,
                        &target,
                        &profile.dir,
                        home,
                    )?;
                    found.push(access::Tile {
                        title: name,
                        app: id,
                        profile: profile_key(&profile.dir),
                        version: version_key(&version.folder),
                    });
                }
            }
        }
    }
    Ok(found)
}

/// The two file stems a slot is written under: the app id Steam gave, and the launcher's own game id.
fn slot_stems(app: u32, suffix: &str) -> [String; 2] {
    [
        format!("{app}{suffix}"),
        format!("{}{suffix}", game_id(app)),
    ]
}

/// Is the slot held by something this launcher did not write? The comparison is exact bytes, and only art this
/// launcher has ever shipped counts as its own: a player's file there is foreign and is never touched.
/// Is anything at all in a slot, in any picture format Steam reads? Used before writing, so a player's .jpg is
/// never given a competing .png beside it.
fn slot_is_held(grid: &Path, app: u32, suffix: &str) -> bool {
    let stems = slot_stems(app, suffix);
    fs::read_dir(grid).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            let path = entry.path();
            path.file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|name| stems.iter().any(|s| s == name))
                && path.extension().is_some_and(|extension| extension != "tmp")
        })
    })
}

fn slot_has_foreign(grid: &Path, app: u32, suffix: &str, ours: &[&[u8]]) -> bool {
    let stems = slot_stems(app, suffix);
    fs::read_dir(grid).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            let path = entry.path();
            let held = path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|name| stems.iter().any(|s| s == name))
                && path.extension().is_some_and(|extension| extension != "tmp");
            // (any picture format Steam reads: a player's custom hero can be a .jpg, and it still holds the slot)
            held && fs::read(&path).is_ok_and(|bytes| !ours.contains(&bytes.as_slice()))
        })
    })
}

/// Remove grid art this launcher wrote itself (the bytes compared exactly, current or previously shipped), so that
/// art the player's game folder now carries can take the slot.
fn retire(grid: &Path, app: u32, suffixes: [(&str, &[&[u8]]); 2]) -> Result<()> {
    for (suffix, ours) in suffixes {
        for stem in slot_stems(app, suffix) {
            let at = grid.join(format!("{stem}.png"));
            if fs::read(&at).is_ok_and(|bytes| ours.contains(&bytes.as_slice())) {
                fs::remove_file(&at)?;
            }
        }
    }
    Ok(())
}

/// A whole banner the game folder carries: a PNG of exactly the hero's size, which the builder writes beside the
/// executable when the player's own dump made one. It is decoded, not sampled: a truncated or corrupt file is not a
/// banner, and must never replace the launcher's own art.
fn whole_hero(bytes: &[u8]) -> bool {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = match decoder.read_info() {
        Ok(reader) => reader,
        Err(_) => return false,
    };
    let info = reader.info();
    if (info.width, info.height) != (1920, 620) {
        return false;
    }
    let Some(size) = reader.output_buffer_size() else {
        return false;
    };
    let mut frame = vec![0; size];
    reader.next_frame(&mut frame).is_ok()
}

fn artwork(library: &Path, app: u32, game: Option<&Path>) -> Result<()> {
    ensure!(
        library.file_name().is_some_and(|n| n == "shortcuts.vdf") && library.is_file(),
        "Steam did not name its shortcuts.vdf."
    );
    let grid = library.parent().unwrap().join("grid");
    fs::create_dir_all(&grid)?;
    // (the game folder's own banner, when it is a whole one: the builder made it from the player's dump, and the
    //  launcher's generated logo goes with it, since the banner already carries the mark)
    let player = game
        .and_then(|game| fs::read(game.join("longshot_hero.png")).ok())
        .filter(|bytes| whole_hero(bytes));
    let generated_hero: &[u8] = include_bytes!("../../assets/steam/hero_1920x620.png");
    let logo: &[u8] = include_bytes!("../../assets/steam/logo_998x323.png");
    // (the launcher's own art from the two releases before this one, carried byte for byte: a tile written by either
    //  holds art the launcher made, so it can give way to the player's banner. A file whose bytes match none of these
    //  belongs to the player or to Steam, and is never touched: `previous/` is what the release before this one shipped
    //  (the copy main carries) and `older/` what the Rust port shipped, the two that can be out there)
    let previous_hero: &[u8] = include_bytes!("../../assets/steam/previous/hero_1920x620.png");
    let previous_logo: &[u8] = include_bytes!("../../assets/steam/previous/logo_998x323.png");
    let older_hero: &[u8] = include_bytes!("../../assets/steam/older/hero_1920x620.png");
    let older_logo: &[u8] = include_bytes!("../../assets/steam/older/logo_998x323.png");
    let hero_art: [&[u8]; 3] = [generated_hero, previous_hero, older_hero];
    let logo_art: [&[u8]; 3] = [logo, previous_logo, older_logo];
    // (a hero the player put there keeps its slot: the banner cannot take it, so the logo must stay as well)
    let foreign_hero = slot_has_foreign(&grid, app, "_hero", &hero_art);
    if player.is_some() {
        retire(&grid, app, [("_hero", &hero_art), ("_logo", &logo_art)])?;
        if foreign_hero {
            // (our previous logo came back: the banner was not used, so the generated art belongs together)
            if !slot_is_held(&grid, app, "_logo") {
                let stems = slot_stems(app, "_logo");
                let mut temp = tempfile::NamedTempFile::new_in(&grid)?;
                temp.write_all(logo)?;
                let _ = temp.persist_noclobber(grid.join(format!("{}.png", stems[0])));
            }
        }
    }
    let art: [(&str, &[u8], bool); 4] = [
        (
            "",
            include_bytes!("../../assets/steam/capsule_920x430.png"),
            true,
        ),
        (
            "p",
            include_bytes!("../../assets/steam/capsulep_600x900.png"),
            true,
        ),
        ("_hero", player.as_deref().unwrap_or(generated_hero), true),
        ("_logo", logo, player.is_none() || foreign_hero),
    ];
    for (suffix, bytes, wanted) in art {
        if !wanted {
            continue;
        }
        let stems = slot_stems(app, suffix);
        let held = fs::read_dir(&grid)?.flatten().any(|entry| {
            let path = entry.path();
            path.extension().is_some_and(|extension| extension != "tmp")
                && path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|name| stems.iter().any(|s| s == name))
        });
        if held {
            continue;
        }
        for stem in stems {
            let mut temp = tempfile::NamedTempFile::new_in(&grid)?;
            temp.write_all(bytes)?;
            if let Err(err) = temp.persist_noclobber(grid.join(format!("{stem}.png")))
                && err.error.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(err.error.into());
            }
        }
    }
    Ok(())
}

fn game_id(app: u32) -> u64 {
    (u64::from(app) << 32) | 0x02000000
}

pub(super) fn route(ctx: &Context, exe: &Path) -> Option<Child> {
    if !cfg!(target_os = "linux")
        || ["SteamGameId", "SteamAppId"]
            .iter()
            .any(|s| home::variable(s).is_some())
        || std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .split(':')
            .any(|d| d.eq_ignore_ascii_case("gamescope"))
    {
        return None;
    }
    // Only a home that asked for, or already holds, our tile is routed through Steam.
    if !access::may_look(&ctx.home) {
        return None;
    }
    let library = library::library()?;
    let meta = library.metadata().ok()?;
    if meta.len() > 16 << 20 {
        return None;
    }
    let changed = meta.modified().ok()?;
    // The file's mtime must precede a currently running Steam client's start. An update
    // to a shortcut while Steam runs is visible only after the next Steam restart.
    let boot = fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("btime ")?.parse::<u64>().ok())?;
    let mut command = Command::new("getconf");
    super::process::restore_host_environment(&mut command);
    let ticks = command.arg("CLK_TCK").output().ok()?;
    let ticks = std::str::from_utf8(&ticks.stdout)
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?
        .max(1);
    let active = fs::read_dir("/proc").ok()?.flatten().any(|e| {
        if e.file_name().to_string_lossy().parse::<u32>().is_err()
            || !fs::read_to_string(e.path().join("comm")).is_ok_and(|s| s.trim() == "steam")
        {
            return false;
        }
        let stat = fs::read_to_string(e.path().join("stat")).unwrap_or_default();
        let started = stat
            .rsplit_once(')')
            .and_then(|(_, fields)| fields.split_ascii_whitespace().nth(19))
            .and_then(|s| s.parse::<u64>().ok());
        started
            .and_then(|t| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(boot + t / ticks)))
            .is_some_and(|t| t >= changed && t <= SystemTime::now())
    });
    if !active {
        return None;
    }
    let profile = home::read_json(&ctx.profile.join("profile.json")).ok()?;
    let (_, id) = library::Shortcuts::open(&library)?
        .owned_in(&ctx.home, exe, &ctx.profile, &name(&ctx.profile, &profile))
        .into_iter()
        .next()?;
    let mut command = Command::new("xdg-open");
    super::process::restore_host_environment(&mut command);
    let mut opener = command
        .arg(format!("steam://rungameid/{}", game_id(id)))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    for _ in 0..20 {
        match opener.try_wait().ok()? {
            Some(s) if s.success() => return Some(opener),
            Some(_) => return None,
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    Some(opener)
}

/// A launcher-owned shortcut in the signed-in Steam account that points at a version being moved.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct ShortcutMove {
    profile: std::path::PathBuf,
    library: std::path::PathBuf,
    title: String,
    id: u32,
    from: std::path::PathBuf,
    to: std::path::PathBuf,
    new_profile: std::path::PathBuf,
}

impl ShortcutMove {
    pub(crate) fn retarget(&self, home: &Path, forward: bool) -> Result<()> {
        let target = if forward { &self.to } else { &self.from };
        let exe = target.join(executable());
        let (old_profile, new_profile) = if forward {
            (&self.profile, &self.new_profile)
        } else {
            (&self.new_profile, &self.profile)
        };
        let present = || {
            library::Shortcuts::open(&self.library).is_some_and(|s| {
                s.owned_in(home, &exe, new_profile, &self.title)
                    .contains(&(self.title.clone(), self.id))
            })
        };
        if present() {
            return Ok(());
        }
        ensure!(
            library::library().as_deref() == Some(self.library.as_path()),
            "The signed-in Steam account changed."
        );
        let original = if forward { &self.from } else { &self.to };
        library::prepare_retarget(
            home,
            &self.library,
            &self.title,
            &original.join(executable()),
            old_profile,
            self.id,
        )?;
        let mut ctx = Context::load(home)?;
        ctx.profile = new_profile.clone();
        write_shortcut(
            &ctx,
            target,
            &self.title,
            false,
            &Cancel::default(),
            &mut |_, _| {},
        )?;
        ensure!(
            present(),
            "Steam did not preserve the shortcut for {}.",
            self.title
        );
        Ok(())
    }
}

pub(crate) fn shortcuts_to_move(home: &Path, from: &Path, to: &Path) -> Result<Vec<ShortcutMove>> {
    shortcuts_to_move_data(home, from, to, &home::data_dir(home)?.join("profiles"))
}

pub(crate) fn shortcuts_to_move_data(
    home: &Path,
    from: &Path,
    to: &Path,
    new_profiles: &Path,
) -> Result<Vec<ShortcutMove>> {
    if !access::may_look(home) {
        return Ok(Vec::new());
    }
    let Some(library) = library::library() else {
        return Ok(Vec::new());
    };
    if !library.is_file() || !home::data_dir(home)?.join("profiles").is_dir() {
        return Ok(Vec::new());
    }
    let snapshot =
        library::Shortcuts::open(&library).context("Could not read Steam's shortcuts.")?;
    let mut moves = Vec::new();
    for profile in crate::players::list_profiles(home)? {
        let dir = profile.dir;
        for (title, id) in snapshot.owned_in(
            home,
            &from.join(executable()),
            &dir,
            &name(&dir, &profile.file),
        ) {
            moves.push(ShortcutMove {
                profile: dir.clone(),
                library: library.clone(),
                title,
                id,
                from: from.into(),
                to: to.into(),
                new_profile: new_profiles.join(&profile.id),
            });
        }
    }
    Ok(moves)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::Cell;

    /// A home that never asked Steam for anything: no versions, no legacy settings.
    fn fresh() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn a_settled_home_never_looks_for_steam() {
        let home = fresh();
        initialise_steam_access(home.path());
        let looks = Cell::new(0);
        let discover = || {
            looks.set(looks.get() + 1);
            None
        };
        migrate_shortcuts_with(home.path(), &discover).unwrap();
        assert_eq!(looks.get(), 0, "a home that never asked must not probe");
    }

    #[cfg(not(windows))]
    #[test]
    fn a_shortcuts_file_that_cannot_be_asked_about_leaves_the_look_owed() {
        // Where the account's config folder should be there is a file, so asking about the
        // shortcut file inside it fails. That is not the account having no shortcuts: the answer
        // is unknown, and a later start that can read the folder gets the look.
        let home = fresh();
        std::fs::write(home.path().join("settings.json"), br#"{"steamTile":true}"#).unwrap();
        initialise_steam_access(home.path());
        let account = home.path().join("userdata/123");
        std::fs::create_dir_all(&account).unwrap();
        std::fs::write(account.join("config"), b"not a folder").unwrap();
        let discover = || Some(account.join("config/shortcuts.vdf"));
        migrate_shortcuts_with(home.path(), &discover).unwrap();
        assert!(
            access::load(home.path()).import.is_none(),
            "a folder we cannot read is not an empty library"
        );
        assert!(access::may_look(home.path()), "the look stays owed");
    }

    #[test]
    fn a_home_that_asked_looks_exactly_once_per_start() {
        let home = fresh();
        initialise_steam_access(home.path());
        access::mark_used(home.path()).unwrap();
        let looks = Cell::new(0);
        let discover = || {
            looks.set(looks.get() + 1);
            None
        };
        migrate_shortcuts_with(home.path(), &discover).unwrap();
        assert_eq!(looks.get(), 1);
        assert!(
            access::load(home.path()).used,
            "the click is the permission"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn an_account_without_a_shortcuts_file_spends_the_look() {
        let home = fresh();
        std::fs::write(home.path().join("settings.json"), br#"{"steamTile":true}"#).unwrap();
        initialise_steam_access(home.path());
        assert!(access::may_look(home.path()), "the home may hold a tile");
        let missing = home.path().join("userdata/123/config/shortcuts.vdf");
        let discover = || Some(missing.clone());
        migrate_shortcuts_with(home.path(), &discover).unwrap();
        assert!(
            access::load(home.path()).import.is_some(),
            "an account with no shortcut file has an empty library"
        );
        assert!(!access::may_look(home.path()));
    }

    #[cfg(not(windows))]
    #[test]
    fn a_look_that_finds_no_steam_is_not_spent() {
        let home = fresh();
        std::fs::write(home.path().join("settings.json"), br#"{"steamTile":true}"#).unwrap();
        initialise_steam_access(home.path());
        assert!(access::may_look(home.path()), "the home may hold a tile");
        let looks = Cell::new(0);
        let discover = || {
            looks.set(looks.get() + 1);
            None
        };
        migrate_shortcuts_with(home.path(), &discover).unwrap();
        assert_eq!(looks.get(), 1);
        assert!(access::load(home.path()).import.is_none());
        assert!(access::may_look(home.path()), "a later start tries again");
    }

    #[test]
    fn the_label_answers_from_the_record_without_steam() {
        let home = fresh();
        initialise_steam_access(home.path());
        let profile = home.path().join("profiles/default");
        std::fs::create_dir_all(&profile).unwrap();
        let record = json!({"name": "Angela"});
        let version = home.path().join("versions/v1");
        let builder = version.join(executable());
        let absent = || None;
        assert!(!installed_with(
            home.path(),
            &profile,
            &record,
            &builder,
            &absent
        ));
        access::remember(
            home.path(),
            &[access::Tile {
                title: "Longshot".into(),
                app: 42,
                profile: "default".into(),
                version: version_key(&version),
            }],
        )
        .unwrap();
        // Steam cannot be read here at all: the last known answer stands.
        assert!(installed_with(
            home.path(),
            &profile,
            &record,
            &builder,
            &absent
        ));
    }

    #[test]
    fn a_missing_steam_keeps_the_launcher_tile_record() {
        let home = fresh();
        initialise_steam_access(home.path());
        let absent = || None;
        assert!(!launcher_tile_present_with(home.path(), &absent));
        access::remember(
            home.path(),
            &[access::Tile {
                title: LAUNCHER_TILE.into(),
                app: 7,
                profile: String::new(),
                version: String::new(),
            }],
        )
        .unwrap();
        assert!(
            launcher_tile_present_with(home.path(), &absent),
            "an unreadable Steam must not erase what was verified"
        );
    }
}

#[cfg(test)]
mod hero_art {
    use super::{artwork, whole_hero};
    use std::fs;

    const GENERATED: &[u8] = include_bytes!("../../assets/steam/hero_1920x620.png");
    const PREVIOUS_HERO: &[u8] = include_bytes!("../../assets/steam/previous/hero_1920x620.png");
    const PREVIOUS_LOGO: &[u8] = include_bytes!("../../assets/steam/previous/logo_998x323.png");
    const OLDER_HERO: &[u8] = include_bytes!("../../assets/steam/older/hero_1920x620.png");
    const OLDER_LOGO: &[u8] = include_bytes!("../../assets/steam/older/logo_998x323.png");

    #[test]
    fn whole_hero_is_a_complete_png_of_the_heros_own_size() {
        assert!(whole_hero(GENERATED), "the generated hero is a whole one");
        assert!(
            whole_hero(PREVIOUS_HERO),
            "the hero the released launcher ships is a whole one too"
        );
        assert!(whole_hero(OLDER_HERO), "and the Rust port's");
        assert!(
            !whole_hero(&GENERATED[..GENERATED.len() / 2]),
            "a truncated file is not"
        );
        let mut wrong = GENERATED.to_vec();
        wrong[16..20].copy_from_slice(&1920u32.to_be_bytes());
        wrong[20..24].copy_from_slice(&621u32.to_be_bytes());
        assert!(!whole_hero(&wrong), "a banner of another size is not used");
        assert!(!whole_hero(b"not a png"));
        // (a signature, an IHDR of the right size and an IEND, with no image data: a file that only looks whole)
        let mut hollow = Vec::new();
        hollow.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        let mut chunk = |kind: &[u8; 4], body: &[u8]| {
            hollow.extend_from_slice(&(body.len() as u32).to_be_bytes());
            hollow.extend_from_slice(kind);
            hollow.extend_from_slice(body);
            hollow.extend_from_slice(&[0, 0, 0, 0]); // (a CRC the decoder recomputes far enough to refuse)
        };
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&1920u32.to_be_bytes());
        ihdr.extend_from_slice(&620u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        chunk(b"IHDR", &ihdr);
        chunk(b"IEND", &[]);
        assert!(
            !whole_hero(&hollow),
            "header-shaped but no image data is not a banner"
        );
    }

    /// A library of its own, a game folder of its own, and (when asked) the art an older launcher left in the grid.
    fn stage(
        banner: Option<&[u8]>,
        grid: &[(&str, &[u8])],
    ) -> anyhow::Result<(tempfile::TempDir, std::path::PathBuf, std::path::PathBuf)> {
        let root = tempfile::tempdir()?;
        let library = root.path().join("shortcuts.vdf");
        fs::write(&library, b"shortcuts")?;
        let game = root.path().join("builds/default");
        fs::create_dir_all(&game)?;
        if let Some(bytes) = banner {
            fs::write(game.join("longshot_hero.png"), bytes)?;
        }
        let dir = root.path().join("grid");
        fs::create_dir_all(&dir)?;
        for (name, bytes) in grid {
            fs::write(dir.join(format!("{name}.png")), bytes)?;
        }
        Ok((root, library, game))
    }

    #[test]
    fn the_game_folders_banner_takes_the_hero_slot_and_the_logo_goes() -> anyhow::Result<()> {
        let (_root, library, game) = stage(Some(PREVIOUS_HERO), &[])?;
        artwork(&library, 42, Some(&game))?;
        let grid = library.parent().unwrap().join("grid");
        assert_eq!(
            fs::read(grid.join("42_hero.png"))?,
            PREVIOUS_HERO,
            "the game folder's banner is the hero"
        );
        assert!(
            !grid.join("42_logo.png").exists(),
            "no generated logo beside it"
        );
        Ok(())
    }

    /// A whole 1920x620 PNG that is nobody's shipped artwork: the stand-in for what a build makes in its own folder.
    fn a_builds_banner() -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 1920, 620);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("header");
            writer
                .write_image_data(&vec![7u8; 1920 * 620 * 3])
                .expect("pixels");
        }
        bytes
    }

    #[test]
    fn a_players_jpeg_logo_is_not_given_a_competing_png() -> anyhow::Result<()> {
        let banner = a_builds_banner();
        let root = tempfile::tempdir()?;
        let library = root.path().join("shortcuts.vdf");
        fs::write(&library, b"shortcuts")?;
        let game = root.path().join("builds/default");
        fs::create_dir_all(&game)?;
        fs::write(game.join("longshot_hero.png"), &banner)?;
        let dir = root.path().join("grid");
        fs::create_dir_all(&dir)?;
        let hero = b"a player's own jpeg hero".to_vec();
        let logo = b"a player's own jpeg logo".to_vec();
        fs::write(dir.join("42_hero.jpg"), &hero)?;
        fs::write(dir.join("42_logo.jpg"), &logo)?;
        artwork(&library, 42, Some(&game))?;
        assert_eq!(fs::read(dir.join("42_hero.jpg"))?, hero);
        assert_eq!(fs::read(dir.join("42_logo.jpg"))?, logo);
        assert!(
            !dir.join("42_logo.png").exists(),
            "the player's own logo holds the slot in its own format"
        );
        Ok(())
    }

    #[test]
    fn a_players_jpeg_hero_holds_the_slot_and_keeps_its_logo() -> anyhow::Result<()> {
        let banner = a_builds_banner();
        let root = tempfile::tempdir()?;
        let library = root.path().join("shortcuts.vdf");
        fs::write(&library, b"shortcuts")?;
        let game = root.path().join("builds/default");
        fs::create_dir_all(&game)?;
        fs::write(game.join("longshot_hero.png"), &banner)?;
        let dir = root.path().join("grid");
        fs::create_dir_all(&dir)?;
        let jpeg = b"a player's own jpeg hero".to_vec();
        fs::write(dir.join("42_hero.jpg"), &jpeg)?;
        fs::write(dir.join("42_logo.png"), PREVIOUS_LOGO)?;
        artwork(&library, 42, Some(&game))?;
        assert_eq!(
            fs::read(dir.join("42_hero.jpg"))?,
            jpeg,
            "the player's own hero is untouched, whatever its format"
        );
        assert_eq!(
            fs::read(dir.join("42_logo.png"))?,
            include_bytes!("../../assets/steam/logo_998x323.png").as_slice(),
            "the launcher's logo comes back, current bytes"
        );
        assert!(
            !dir.join("42_hero.png").exists(),
            "the banner cannot take a slot a player's hero holds"
        );
        Ok(())
    }

    #[test]
    fn an_upgrade_retires_the_art_the_released_launcher_shipped() -> anyhow::Result<()> {
        // (a tile as the current release wrote it: its hero and logo, the bytes main carries, byte for byte)
        let banner = a_builds_banner();
        let (_root, library, game) = stage(
            Some(&banner),
            &[("42_hero", PREVIOUS_HERO), ("42_logo", PREVIOUS_LOGO)],
        )?;
        artwork(&library, 42, Some(&game))?;
        let grid = library.parent().unwrap().join("grid");
        assert_eq!(
            fs::read(grid.join("42_hero.png"))?,
            banner,
            "the release's hero gives way to the build's banner"
        );
        assert!(
            !grid.join("42_logo.png").is_file(),
            "the release's logo is recognised as the launcher's own and retires with it"
        );
        Ok(())
    }

    #[test]
    fn an_upgrade_from_the_rust_port_release_is_retired_too() -> anyhow::Result<()> {
        let banner = a_builds_banner();
        let (_root, library, game) = stage(
            Some(&banner),
            &[("42_hero", OLDER_HERO), ("42_logo", OLDER_LOGO)],
        )?;
        artwork(&library, 42, Some(&game))?;
        let grid = library.parent().unwrap().join("grid");
        assert_eq!(fs::read(grid.join("42_hero.png"))?, banner);
        assert!(
            !grid.join("42_logo.png").is_file(),
            "the Rust port's logo is the launcher's own as well"
        );
        Ok(())
    }

    #[test]
    fn an_upgrade_retires_the_previously_shipped_art() -> anyhow::Result<()> {
        let (_root, library, game) = stage(
            Some(PREVIOUS_HERO),
            &[("42_hero", GENERATED), ("42_logo", PREVIOUS_LOGO)],
        )?;
        artwork(&library, 42, Some(&game))?;
        let grid = library.parent().unwrap().join("grid");
        assert_eq!(fs::read(grid.join("42_hero.png"))?, PREVIOUS_HERO);
        assert!(
            !fs::read(grid.join("42_logo.png")).is_ok_and(|bytes| bytes == PREVIOUS_LOGO),
            "the previously shipped logo is recognised as the launcher's own"
        );
        Ok(())
    }

    #[test]
    fn a_heros_own_art_keeps_its_slot_and_the_logo_stays() -> anyhow::Result<()> {
        let player = b"a banner the player made";
        let (_root, library, game) = stage(Some(PREVIOUS_HERO), &[("42_hero", player)])?;
        artwork(&library, 42, Some(&game))?;
        let grid = library.parent().unwrap().join("grid");
        assert_eq!(fs::read(grid.join("42_hero.png"))?, player, "untouched");
        assert!(grid.join("42_logo.png").is_file(), "the logo still belongs");
        Ok(())
    }

    #[test]
    fn without_a_banner_the_slots_are_written_as_before() -> anyhow::Result<()> {
        let (_root, library, game) = stage(None, &[])?;
        artwork(&library, 42, Some(&game))?;
        let grid = library.parent().unwrap().join("grid");
        assert_eq!(fs::read(grid.join("42_hero.png"))?, GENERATED);
        assert!(grid.join("42_logo.png").is_file());
        Ok(())
    }
}
