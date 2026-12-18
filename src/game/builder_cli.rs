//! The builder's command line, in one place: every builder the launcher starts is made by [`invoke`].
//!
//! The launcher speaks the builder's protocol 2 (Longshot's `docs/dev/reference/build.md`, "Protocol"): the player's
//! commands take their places from the environment alone (`LONGSHOT_CACHE`, `LONGSHOT_STORE`,
//! `LONGSHOT_SHADER_STORE`, set by `Context::command_for`, and `LONGSHOT_BUILDER_EXE`, set here), the profile as
//! `--profile <dir>`, and `--output json` (a shortcut's play alone: `--output user`, the builder's own windows). No `--cache`, `--store`, `--work`, `--root`, `--profile-id`,
//! `--no-self-update` or `--builder-exe` flag goes to a builder any more.
//!
//! A builder of another protocol is never called with these flags: [`protocol`] asks its `info` once (remembered by
//! the program's size and time) and [`invoke`] refuses it with [`OldBuilder`], which says to update the version.
use super::process::{Cancel, Context, run};
use anyhow::{Result, bail, ensure};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

/// How long a builder's first `info` may take before its protocol is given up on. A builder that has not run since
/// the PC started has taken 12 to 15 s on Windows to answer (its 175 MB file read from disk and scanned), so a
/// slow start is waited for, and only the first one: the answer is remembered ([`save_known`]).
const PROTOCOL_TIMEOUT: Duration = Duration::from_secs(90);

/// The protocols found, kept between runs of the launcher (in its home folder), by program, size and time.
const KNOWN_FILE: &str = "builder-protocols.json";

/// The builder protocol this launcher speaks (`info`'s `protocol`).
pub(super) const PROTOCOL: u64 = 2;

/// What a `build --profile` writes into the profile and then builds.
pub(super) struct Build<'a> {
    pub game: &'a Path,
    pub language: &'a str,
    pub upscalers: &'a [&'static str],
    pub prepare_shaders: bool,
    pub jobs: u32,
    /// `--streamline on|off`, the profile's choice of NVIDIA Streamline: `None` for a builder whose `info` does
    /// not list the `streamline` capability, which would refuse the flag.
    pub streamline: Option<bool>,
}

/// One builder command of protocol 2.
pub(super) enum Invoke<'a> {
    /// `check --game <file>`: whether the player's copy is the supported one.
    Check { game: &'a Path },
    /// `build --profile <dir>` with the settings it writes into the profile; it prepares the shaders itself.
    Build(Build<'a>),
    /// `play --profile <dir>`: built when it must be, then the game. `own_windows`: `--output user`, the builder's
    /// progress window and message boxes, for a shortcut that leaves the launcher out of sight; else `--output json`,
    /// its events for the launcher's Launch page.
    Play { own_windows: bool },
    /// `info --profile <dir>`: what the builder, the profile and its game folder are, the protocol among it.
    Info,
    /// `fetch <tag> --out <folder> [--from <folder> ...]`: another release's builder installed into `out`.
    Fetch {
        tag: &'a str,
        out: &'a Path,
        from: &'a [PathBuf],
    },
    /// `from-source --self --archive <path> --commit <sha> --out <folder> --name <version>`: the version folder of a
    /// commit's source, made of itself by the builder compiled from that very source. `archive`: the commit's archive
    /// (the one downloaded, or a pull request stack's merge).
    FromSource {
        archive: &'a Path,
        commit: &'a str,
        out: &'a Path,
        name: &'a str,
    },
    /// `verify --out <folder>`: a game folder's files checked against its record.
    Verify { out: &'a Path },
    /// `extract-romfs --game <file> --out <folder>`.
    ExtractRomfs { game: &'a Path, out: &'a Path },
    /// `perf-report <game folder> --send`.
    PerfReport { folder: &'a Path },
    /// `mod --profile <dir>`; the caller adds the mod command and its words. `cache` is the mod store's cache.
    Mod { cache: &'a Path },
    /// `runtimes import <zip>`: an upscaler's vendor files the player downloaded, checked against the builder's pins and
    /// put in the builder cache (`LONGSHOT_CACHE`, the one its builds use).
    RuntimesImport { from: &'a Path },
}

impl Invoke<'_> {
    fn name(&self) -> &'static str {
        match self {
            Self::Check { .. } => "check",
            Self::Build(_) => "build",
            Self::Play { .. } => "play",
            Self::Info => "info",
            Self::Fetch { .. } => "fetch",
            Self::FromSource { .. } => "from-source",
            Self::Verify { .. } => "verify",
            Self::ExtractRomfs { .. } => "extract-romfs",
            Self::PerfReport { .. } => "perf-report",
            Self::Mod { .. } => "mod",
            Self::RuntimesImport { .. } => "runtimes",
        }
    }
}

/// The command for `kind`, run by the builder `exe` for the context's profile: the environment's places, the
/// subcommand, its flags, and `--output json`. A builder of another protocol is refused ([`OldBuilder`]).
pub(super) fn invoke(ctx: &Context, exe: &Path, kind: Invoke<'_>) -> Result<Command> {
    invoke_for(ctx, exe, kind, false)
}

/// [`invoke`]; `independent`: a play that outlives the launcher (process::launch_program).
pub(super) fn invoke_for(
    ctx: &Context,
    exe: &Path,
    kind: Invoke<'_>,
    independent: bool,
) -> Result<Command> {
    if !matches!(kind, Invoke::Info) {
        require(ctx, exe)?;
    }
    let play = matches!(kind, Invoke::Play { .. });
    let mut cmd = ctx.command_for(exe, play, independent)?;
    // `longshot_version.txt` names the program that made the game folder: the launcher.
    cmd.env(
        "LONGSHOT_BUILDER_EXE",
        super::process::launcher_executable()?,
    );
    // Explicitly pass both choices: the game now defaults to Direct3D 12.
    if play {
        let d3d12 = ctx.settings["d3d12"].as_bool().unwrap_or(true);
        cmd.env("RX_D3D12", if d3d12 { "1" } else { "0" });
        // The wave-16 compute renderer is opt-in: off keeps the normal Direct3D 12 renderer.
        // Pass 0 rather than leaving the variable unset so an inherited RX_D3D12_WAVE16
        // cannot turn it on behind the player's back.
        let wave16 = d3d12 && ctx.settings["wave16"].as_bool().unwrap_or(false);
        cmd.env("RX_D3D12_WAVE16", if wave16 { "1" } else { "0" });
        // The Optimised memory tick: the renderers make the working set's hard quota 1 GB and trim it to 900 MB once
        // it presents frames, so shader preparation may use more RAM than the 1 GB the game settles to in play.
        // Direct3D 12 keeps 128 MB
        // textures and 32 MB mirrors; Vulkan (including the wave-16 fallback) keeps 512 MB textures, 128 MB
        // mirrors, no start-up image pool and two workers. Only a play gets these: a build is not the game.
        if ctx.settings["optimisedMemory"].as_bool().unwrap_or(false) {
            cmd
                // No 2 GB floor: a minimum keeps the game's working set resident even when the renderer
                // trims it. The launcher's first 2 GB floor is what made the game show ~2 GB in Task Manager.
                // A small, non-zero minimum also lets Windows accept the renderers' trims; 0 is refused (87).
                .env("HOS_WS_FLOOR_MB", "1")
                .env("RX_D3D12_LEAN_MEMORY", "1")
                .env("RX_D3D12_TEXTURE_BUDGET_MB", "128")
                .env("RX_D3D12_MIRROR_MB", "32")
                .env("RX_D3D12_WS_TRIM_MB", "900")
                .env("RX_D3D12_WS_TRIM_PRESENTS", "60")
                .env("RX_D3D12_WS_CAP_MB", "1024")
                .env("RX_VK_VRAM_MB", "512")
                .env("RX_VK_MIRROR_MB", "128")
                .env("RX_VK_IMAGE_PREALLOC", "0")
                .env("RX_VK_WORKERS", "2")
                .env("RX_VK_LOAD_WORKERS", "2")
                .env("RX_VK_WS_TRIM_MB", "900")
                .env("RX_VK_WS_TRIM_PRESENTS", "60")
                .env("RX_VK_WS_CAP_MB", "1024");
        }
    }
    cmd.arg(kind.name());
    arguments(&mut cmd, ctx, &kind);
    Ok(cmd)
}

/// `kind`'s flags after its subcommand, `--output json` last (`--output user` for a play with its own windows).
fn arguments(cmd: &mut Command, ctx: &Context, kind: &Invoke<'_>) {
    match kind {
        Invoke::Check { game } => {
            cmd.arg("--game").arg(game);
        }
        Invoke::Build(args) => {
            cmd.arg("--profile").arg(&ctx.profile);
            build_settings(cmd, args);
            if ctx.statistics() {
                cmd.arg("--send-build-statistics");
            }
        }
        Invoke::Play { own_windows } => {
            cmd.arg("--profile").arg(&ctx.profile);
            if ctx.statistics() {
                cmd.arg("--send-build-statistics");
            }
            if *own_windows {
                // Named, not left to the builder's guess: Steam can give it a terminal-less stderr either way.
                cmd.args(["--output", "user"]);
                return;
            }
        }
        Invoke::Info => {
            cmd.arg("--profile").arg(&ctx.profile);
        }
        Invoke::Fetch { tag, out, from } => {
            cmd.arg(tag).arg("--out").arg(out);
            for folder in *from {
                cmd.arg("--from").arg(folder);
            }
        }
        Invoke::FromSource {
            archive,
            commit,
            out,
            name,
        } => {
            cmd.arg("--self")
                .arg("--archive")
                .arg(archive)
                .arg("--commit")
                .arg(commit)
                .arg("--out")
                .arg(out)
                .arg("--name")
                .arg(name);
        }
        Invoke::Verify { out } => {
            cmd.arg("--out").arg(out);
        }
        Invoke::ExtractRomfs { game, out } => {
            cmd.arg("--game").arg(game).arg("--out").arg(out);
        }
        Invoke::PerfReport { folder } => {
            cmd.arg(folder).arg("--send");
        }
        Invoke::Mod { cache } => {
            // The mod store may live apart from the build files (crate::mod_store).
            cmd.env("LONGSHOT_CACHE", cache);
            cmd.arg("--profile").arg(&ctx.profile);
        }
        Invoke::RuntimesImport { from } => {
            cmd.arg("import").arg(from);
        }
    }
    cmd.args(["--output", "json"]);
}

/// `build --profile`'s settings: each written into the profile's profile.json by the builder.
fn build_settings(cmd: &mut Command, args: &Build<'_>) {
    cmd.arg("--game")
        .arg(args.game)
        .arg("--language")
        .arg(args.language)
        .arg("--upscaler")
        .arg(if args.upscalers.is_empty() {
            "none".to_string()
        } else {
            args.upscalers.join(",")
        });
    // The player accepted these vendors' terms before choosing their upscalers.
    let licenses: Vec<_> = args
        .upscalers
        .iter()
        .filter_map(|module| super::licenses::vendor(module))
        .collect();
    if !licenses.is_empty() {
        cmd.arg("--accept-licenses").arg(licenses.join(","));
    }
    cmd.arg("--prepare-shaders")
        .arg(if args.prepare_shaders { "on" } else { "off" })
        .arg("--jobs")
        .arg(args.jobs.to_string());
    // Always said when the builder can: the profile is shared between versions and may hold another's choice.
    if let Some(on) = args.streamline {
        cmd.arg("--streamline").arg(if on { "on" } else { "off" });
    }
}

/// A version whose builder speaks another protocol: it is updated, never called with this launcher's flags.
#[derive(Debug)]
pub(super) struct OldBuilder {
    pub protocol: Option<u64>,
}
impl std::fmt::Display for OldBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.protocol {
            Some(n) if n > PROTOCOL => write!(
                f,
                "This version is newer than this launcher (builder protocol {n}). Update the launcher to play it."
            ),
            _ => f.write_str(
                "This version was made for an older launcher. Choose Update on the Versions page to play it.",
            ),
        }
    }
}
impl std::error::Error for OldBuilder {}

/// What an `info` of a builder said that stays true for its program: its protocol and `capabilities.builder`.
#[derive(Clone)]
struct Known {
    protocol: Option<u64>,
    capabilities: Vec<String>,
}

/// The builders already asked, by program, its size and time (an update in place changes them).
type Key = (PathBuf, u64, Option<SystemTime>);
static PROTOCOLS: Mutex<Option<HashMap<Key, Known>>> = Mutex::new(None);
/// The home folder whose [`KNOWN_FILE`] was read into [`PROTOCOLS`].
static LOADED: Mutex<Option<PathBuf>> = Mutex::new(None);
/// One lock per builder program: a builder is asked once at a time, and the others wait for its answer.
static ASKING: Mutex<Option<HashMap<PathBuf, Arc<AtomicBool>>>> = Mutex::new(None);

/// The turn to ask one builder, given back when dropped.
struct Turn(Arc<AtomicBool>);
impl Drop for Turn {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn key(exe: &Path) -> Option<Key> {
    let meta = std::fs::metadata(exe).ok()?;
    Some((exe.to_owned(), meta.len(), meta.modified().ok()))
}

fn nanos(time: Option<SystemTime>) -> Option<u128> {
    time?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_nanos())
}

/// What an earlier run of the launcher learned (once per process): a builder whose size and time are the same is the
/// same builder, so a restart does not wait for a cold program to answer again. A row without `capabilities` (written
/// by a launcher that kept only the protocol) is left out: that builder is asked once more, rather than taken for one
/// that can do nothing.
fn load_known(ctx: &Context) {
    let mut loaded = LOADED.lock().unwrap_or_else(|e| e.into_inner());
    if loaded.as_deref() == Some(ctx.home.as_path()) {
        return;
    }
    *loaded = Some(ctx.home.clone());
    let Ok(file) = crate::home::read_json(&ctx.home.join(KNOWN_FILE)) else {
        return;
    };
    let mut known = PROTOCOLS.lock().unwrap_or_else(|e| e.into_inner());
    let known = known.get_or_insert_with(HashMap::new);
    for row in file["builders"].as_array().into_iter().flatten() {
        let (Some(path), Some(len), Some(time), Some(capabilities)) = (
            row["path"].as_str(),
            row["size"].as_u64(),
            row["modified"]
                .as_str()
                .and_then(|t| t.parse::<u128>().ok()),
            row["capabilities"].as_array(),
        ) else {
            continue;
        };
        let Some(key) = key(Path::new(path)) else {
            continue;
        };
        if key.1 == len && nanos(key.2) == Some(time) {
            known.entry(key).or_insert_with(|| Known {
                protocol: row["protocol"].as_u64(),
                capabilities: capabilities
                    .iter()
                    .filter_map(|name| name.as_str().map(str::to_owned))
                    .collect(),
            });
        }
    }
}

/// [`PROTOCOLS`], for the builders still there as they were, written to [`KNOWN_FILE`]. A failure to write is not one
/// to tell the player: the builder is asked again next time.
fn save_known(ctx: &Context) {
    let rows: Vec<_> = PROTOCOLS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .flatten()
        .filter(|(k, _)| key(&k.0).is_some_and(|now| now == **k))
        .filter_map(|((path, size, time), known)| {
            Some(serde_json::json!({
                "path": path,
                "size": size,
                "modified": nanos(*time)?.to_string(),
                "protocol": known.protocol,
                "capabilities": known.capabilities,
            }))
        })
        .collect();
    let _ = crate::home::write_json(
        &ctx.home.join(KNOWN_FILE),
        &serde_json::json!({ "builders": rows }),
    );
}

/// Wait for the turn to ask the builder `exe`, or for `cancel`. Whoever has it asks; the others then find the answer.
fn take_turn(exe: &Path, cancel: &Cancel) -> Result<Turn> {
    let taken = ASKING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .entry(exe.to_owned())
        .or_default()
        .clone();
    loop {
        cancel.check()?;
        if taken
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Ok(Turn(taken));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The protocol the builder `exe` says in `info`; `None` for one that says none (before protocol 2). A builder asked
/// by another thread is waited for, not asked again at the same time (each ask that gave up killed the builder
/// partway through a slow start).
pub(super) fn protocol(ctx: &Context, exe: &Path) -> Result<Option<u64>> {
    Ok(known_or_asked(ctx, exe)?.protocol)
}

/// Whether the builder `exe` says it can do `name` (`info`'s `capabilities.builder`), asked once per program.
pub(super) fn can(ctx: &Context, exe: &Path, name: &str) -> Result<bool> {
    Ok(known_or_asked(ctx, exe)?
        .capabilities
        .iter()
        .any(|c| c == name))
}

/// What `exe`'s `info` said: from this run or an earlier one ([`load_known`]), else asked once it is this thread's
/// turn ([`take_turn`]).
fn known_or_asked(ctx: &Context, exe: &Path) -> Result<Known> {
    load_known(ctx);
    if let Some(known) = known(exe) {
        return Ok(known);
    }
    let cancel = Cancel::default();
    let _turn = take_turn(exe, &cancel)?;
    if let Some(known) = known(exe) {
        return Ok(known);
    }
    let info = ask(ctx, exe, PROTOCOL_TIMEOUT, &cancel)?;
    Ok(Known {
        protocol: info_protocol(&info),
        capabilities: builder_capabilities(&info),
    })
}

/// The protocol already known for `exe`, without asking it.
pub(super) fn known_protocol(exe: &Path) -> Option<Option<u64>> {
    known(exe).map(|k| k.protocol)
}

/// Whether `exe` can do `name`, when an earlier `info` of it said, without asking it.
pub(super) fn known_can(exe: &Path, name: &str) -> Option<bool> {
    known(exe).map(|k| k.capabilities.iter().any(|c| c == name))
}

fn known(exe: &Path) -> Option<Known> {
    let key = key(exe)?;
    PROTOCOLS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()?
        .get(&key)
        .cloned()
}

/// `info`'s `protocol`.
pub(super) fn info_protocol(info: &serde_json::Value) -> Option<u64> {
    info["protocol"].as_u64()
}

/// What the launcher may ask of a builder, from its `info` answer (`capabilities.builder`).
pub(super) fn builder_capabilities(info: &serde_json::Value) -> Vec<String> {
    info["capabilities"]["builder"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_owned))
        .collect()
}

/// Remember the protocol and capabilities an `info` of `exe` said.
fn note_info(exe: &Path, info: &serde_json::Value) {
    if let Some(key) = key(exe) {
        PROTOCOLS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(HashMap::new)
            .insert(
                key,
                Known {
                    protocol: info_protocol(info),
                    capabilities: builder_capabilities(info),
                },
            );
    }
}

/// Take the file `exe` for a builder of this protocol without asking it, for a test of what a command carries.
#[cfg(test)]
#[allow(dead_code)] // (its tests are unix-only)
pub(super) fn assume_speaks(exe: &Path) {
    note_info(exe, &serde_json::json!({ "protocol": PROTOCOL }));
}

/// Take the file `exe` for a builder of this protocol that can do `capabilities`, without asking it (tests).
#[cfg(test)]
pub(super) fn assume_can(exe: &Path, capabilities: &[&str]) {
    note_info(
        exe,
        &serde_json::json!({ "protocol": PROTOCOL, "capabilities": {"builder": capabilities} }),
    );
}

/// Refuse a builder of another protocol ([`OldBuilder`]).
pub(super) fn require(ctx: &Context, exe: &Path) -> Result<()> {
    match protocol(ctx, exe)? {
        Some(PROTOCOL) => Ok(()),
        protocol => Err(OldBuilder { protocol }.into()),
    }
}

/// Whether the builder `exe` speaks this launcher's protocol (an unanswered `info`: no).
pub(super) fn speaks(ctx: &Context, exe: &Path) -> bool {
    protocol(ctx, exe).is_ok_and(|p| p == Some(PROTOCOL))
}

/// `info --profile` run, ended after `timeout` or when `cancel` is raised: its event (its protocol remembered). The
/// time counts from the builder's start, not from the wait for another ask of it to end.
pub(super) fn info(
    ctx: &Context,
    exe: &Path,
    timeout: Duration,
    cancel: &Cancel,
) -> Result<serde_json::Value> {
    let _turn = take_turn(exe, cancel)?;
    ask(ctx, exe, timeout, cancel)
}

/// `runtimes import <from>` by the builder `exe`: its answer (`{"files": n, "ready": [...]}`), or the builder's own
/// words for why it took nothing. Not in the builder's turn, which only `info` asks take: `invoke` may itself ask the
/// builder its protocol, in that turn.
pub(super) fn import_runtimes(
    ctx: &Context,
    exe: &Path,
    from: &Path,
    cancel: &Cancel,
) -> Result<serde_json::Value> {
    let cmd = invoke(ctx, exe, Invoke::RuntimesImport { from })?;
    run(cmd, "info", cancel, &mut |_, _| {})?.require("Adding the files")
}

/// [`info`] by whoever has the turn.
fn ask(ctx: &Context, exe: &Path, timeout: Duration, cancel: &Cancel) -> Result<serde_json::Value> {
    let cmd = invoke(ctx, exe, Invoke::Info)?;
    let (done, watch) = std::sync::mpsc::channel::<()>();
    let deadline = cancel.clone();
    std::thread::spawn(move || {
        if watch.recv_timeout(timeout) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
            deadline.expire();
        }
    });
    let answer = run(cmd, "info", cancel, &mut |_, _| {});
    let _ = done.send(());
    if answer.is_err() && cancel.expired() {
        crate::diagnostics::event("Builder check timed out");
        bail!(
            "Longshot's builder did not answer within {} seconds. It may still be starting for the first time: try again in a moment.",
            timeout.as_secs()
        );
    }
    let info = answer?.require("Checking the builder")?;
    ensure!(info.is_object(), "The builder's info is not an object.");
    note_info(exe, &info);
    save_known(ctx);
    Ok(info)
}

/// The language a version's game was built in, so a rebuild or update keeps it.
pub(super) fn built_language(folder: &Path) -> Option<String> {
    let build = folder.join("builds/default");
    [
        build.join("config/language.txt"),
        build.join("language.txt"),
    ]
    .iter()
    .filter(|path| crate::players::is_file(path))
    .find_map(|path| std::fs::read_to_string(path).ok())
    .and_then(|text| {
        // (as the game reads it: the first line that is not blank or a comment and names a language it has)
        text.trim_start_matches('\u{feff}')
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .find_map(crate::players::language_code)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn play_passes_renderer_and_wave16_choices() {
        let exe = std::env::current_exe().unwrap();
        assume_speaks(&exe);
        for (settings, expected, expected_wave16) in [
            (serde_json::json!({}), "1", "0"),
            (serde_json::json!({"d3d12": true}), "1", "0"),
            (serde_json::json!({"d3d12": false}), "0", "0"),
            (serde_json::json!({"d3d12": true, "wave16": true}), "1", "1"),
            (
                serde_json::json!({"d3d12": false, "wave16": true}),
                "0",
                "0",
            ),
            (serde_json::json!({"wave16": true}), "1", "1"),
        ] {
            let ctx = Context {
                home: PathBuf::from("/home"),
                cache: PathBuf::from("/cache"),
                profile: PathBuf::from("/profiles/p1"),
                settings,
            };
            let command = invoke(&ctx, &exe, Invoke::Play { own_windows: false }).unwrap();
            let value = command
                .get_envs()
                .find(|(k, _)| *k == OsStr::new("RX_D3D12"));
            assert_eq!(value.and_then(|(_, v)| v), Some(OsStr::new(expected)));
            let wave16 = command
                .get_envs()
                .find(|(k, _)| *k == OsStr::new("RX_D3D12_WAVE16"));
            assert_eq!(
                wave16.and_then(|(_, v)| v),
                Some(OsStr::new(expected_wave16)),
                "RX_D3D12_WAVE16 with RX_D3D12={expected} and wave16={expected_wave16}"
            );
        }
    }

    #[test]
    fn wave16_is_a_play_only_choice() {
        let exe = std::env::current_exe().unwrap();
        assume_speaks(&exe);
        let ctx = Context {
            home: PathBuf::from("/home"),
            cache: PathBuf::from("/cache"),
            profile: PathBuf::from("/profiles/p1"),
            settings: serde_json::json!({"d3d12": true, "wave16": true}),
        };
        let game = Path::new("/g.nup");
        for kind in [
            Invoke::Build(Build {
                game,
                language: "en",
                upscalers: &[],
                prepare_shaders: false,
                jobs: 1,
                streamline: None,
            }),
            Invoke::Check { game },
            Invoke::Info,
        ] {
            let command = invoke(&ctx, &exe, kind).unwrap();
            assert!(
                command
                    .get_envs()
                    .all(|(key, _)| key != OsStr::new("RX_D3D12_WAVE16")),
                "the wave-16 choice was passed to a command that does not play the game"
            );
        }
    }

    #[test]
    fn play_passes_optimised_memory() {
        let exe = std::env::current_exe().unwrap();
        assume_speaks(&exe);
        let memory = [
            ("HOS_WS_FLOOR_MB", "1"),
            ("RX_D3D12_LEAN_MEMORY", "1"),
            ("RX_D3D12_TEXTURE_BUDGET_MB", "128"),
            ("RX_D3D12_MIRROR_MB", "32"),
            ("RX_D3D12_WS_TRIM_MB", "900"),
            ("RX_D3D12_WS_TRIM_PRESENTS", "60"),
            ("RX_D3D12_WS_CAP_MB", "1024"),
            ("RX_VK_VRAM_MB", "512"),
            ("RX_VK_MIRROR_MB", "128"),
            ("RX_VK_IMAGE_PREALLOC", "0"),
            ("RX_VK_WORKERS", "2"),
            ("RX_VK_LOAD_WORKERS", "2"),
            ("RX_VK_WS_TRIM_MB", "900"),
            ("RX_VK_WS_TRIM_PRESENTS", "60"),
            ("RX_VK_WS_CAP_MB", "1024"),
        ];
        let context = |settings| Context {
            home: PathBuf::from("/home"),
            cache: PathBuf::from("/cache"),
            profile: PathBuf::from("/profiles/p1"),
            settings,
        };
        for (settings, ticked) in [
            (serde_json::json!({"optimisedMemory": true}), true),
            (serde_json::json!({"optimisedMemory": false}), false),
            (serde_json::json!({}), false),
        ] {
            let command = invoke(
                &context(settings),
                &exe,
                Invoke::Play { own_windows: false },
            )
            .unwrap();
            for (name, value) in memory {
                let actual = command
                    .get_envs()
                    .find(|(key, _)| *key == OsStr::new(name))
                    .and_then(|(_, value)| value);
                assert_eq!(
                    actual,
                    ticked.then(|| OsStr::new(value)),
                    "{name} with the tick {ticked}"
                );
            }
            // A hard working-set cap applies during shader preparation too; the renderers' trims keep the
            // 1 GB target once frames are presented, so the launcher must not set the hard cap.
            assert!(
                command
                    .get_envs()
                    .all(|(key, _)| key != OsStr::new("HOS_WS_CAP_MB")),
                "the hard working-set cap would cap shader preparation"
            );
        }
        // Only a play plays the game: no build, check or info carries the memory profile.
        let game = Path::new("/g.nup");
        for kind in [
            Invoke::Build(Build {
                game,
                language: "en",
                upscalers: &[],
                prepare_shaders: false,
                jobs: 1,
                streamline: None,
            }),
            Invoke::Check { game },
            Invoke::Info,
        ] {
            let command = invoke(
                &context(serde_json::json!({"optimisedMemory": true})),
                &exe,
                kind,
            )
            .unwrap();
            for (name, _) in memory {
                assert!(
                    command.get_envs().all(|(key, _)| key != OsStr::new(name)),
                    "{name} was passed to another command"
                );
            }
        }
    }

    fn words(kind: Invoke<'_>, statistics: bool) -> Vec<String> {
        let ctx = Context {
            home: PathBuf::from("/home"),
            cache: PathBuf::from("/cache"),
            profile: PathBuf::from("/profiles/p1"),
            settings: serde_json::json!({"sendPerformanceStatistics": statistics}),
        };
        let mut cmd = Command::new("builder");
        cmd.arg(kind.name());
        arguments(&mut cmd, &ctx, &kind);
        cmd.get_args()
            .map(OsStr::to_string_lossy)
            .map(String::from)
            .collect()
    }

    #[test]
    fn every_command_says_json_and_names_no_place_as_a_flag() {
        let out = Path::new("/v");
        let game = Path::new("/g.nup");
        let all = [
            Invoke::Check { game },
            Invoke::Build(Build {
                game,
                language: "en",
                upscalers: &[],
                prepare_shaders: true,
                jobs: 4,
                streamline: Some(true),
            }),
            Invoke::Play { own_windows: false },
            Invoke::Info,
            Invoke::Fetch {
                tag: "nightly",
                out,
                from: &[],
            },
            Invoke::FromSource {
                archive: out,
                commit: "abc",
                out,
                name: "pr-1",
            },
            Invoke::Verify { out },
            Invoke::ExtractRomfs { game, out },
            Invoke::PerfReport { folder: out },
            Invoke::Mod {
                cache: Path::new("/mods"),
            },
            Invoke::RuntimesImport { from: out },
        ];
        for kind in all {
            let name = kind.name();
            let args = words(kind, false);
            assert_eq!(args[0], name);
            assert!(
                args.ends_with(&["--output".into(), "json".into()]),
                "{args:?}"
            );
            for flag in [
                "--cache",
                "--store",
                "--work",
                "--root",
                "--profile-id",
                "--no-self-update",
                "--builder-exe",
                "--no-prepare-shaders",
            ] {
                assert!(!args.iter().any(|a| a == flag), "{name}: {flag}");
            }
        }
    }

    #[test]
    fn play_and_build_name_the_profile_folder_and_the_players_yes() {
        assert_eq!(
            words(Invoke::Play { own_windows: false }, true),
            [
                "play",
                "--profile",
                "/profiles/p1",
                "--send-build-statistics",
                "--output",
                "json"
            ]
        );
        let build = words(
            Invoke::Build(Build {
                game: Path::new("/g.nup"),
                language: "fr",
                upscalers: &["dlss", "fsr4"],
                prepare_shaders: false,
                jobs: 6,
                streamline: None,
            }),
            false,
        );
        assert_eq!(
            build[..9],
            [
                "build",
                "--profile",
                "/profiles/p1",
                "--game",
                "/g.nup",
                "--language",
                "fr",
                "--upscaler",
                "dlss,fsr4"
            ]
        );
        let shaders = build.iter().position(|a| a == "--prepare-shaders").unwrap();
        assert_eq!(build[shaders + 1], "off");
        assert!(!build.iter().any(|a| a == "--send-build-statistics"));
        // A builder without the capability hears nothing of Streamline.
        assert!(!build.iter().any(|a| a.contains("streamline")), "{build:?}");
    }

    #[test]
    fn a_build_says_streamline_on_or_off_only_to_a_builder_that_can() {
        for (choice, said) in [
            (Some(true), Some("on")),
            (Some(false), Some("off")),
            (None, None),
        ] {
            let build = words(
                Invoke::Build(Build {
                    game: Path::new("/g.nup"),
                    language: "fr",
                    upscalers: &["dlss"],
                    prepare_shaders: true,
                    jobs: 2,
                    streamline: choice,
                }),
                false,
            );
            let at = build.iter().position(|a| a == "--streamline");
            assert_eq!(at.map(|i| build[i + 1].as_str()), said, "{build:?}");
            // Streamline is never an --accept-licenses vendor: its receipt is the launcher's to write.
            let accept = build.iter().position(|a| a == "--accept-licenses").unwrap();
            assert_eq!(build[accept + 1], "nvidia", "{build:?}");
        }
    }

    #[test]
    fn the_builders_capabilities_are_read_from_info() {
        let new = serde_json::json!({"capabilities": {"builder": ["play", "info", "streamline"], "game": []}});
        assert_eq!(builder_capabilities(&new), ["play", "info", "streamline"]);
        for old in [
            serde_json::json!({"capabilities": {"builder": ["play", "info"]}}),
            serde_json::json!({"capabilities": {}}),
            serde_json::json!({}),
        ] {
            assert!(!builder_capabilities(&old).iter().any(|c| c == "streamline"));
        }
    }

    #[test]
    fn a_commit_s_builder_makes_the_version_of_itself() {
        let path = Path::new("/a.tar.gz");
        let args = words(
            Invoke::FromSource {
                archive: path,
                commit: "abc",
                out: Path::new("/v"),
                name: "pr-1",
            },
            false,
        );
        assert_eq!(
            args[..10],
            [
                "from-source",
                "--self",
                "--archive",
                "/a.tar.gz",
                "--commit",
                "abc",
                "--out",
                "/v",
                "--name",
                "pr-1"
            ]
        );
    }

    #[test]
    fn a_shortcuts_play_lets_the_builder_show_its_own_windows() {
        assert_eq!(
            words(Invoke::Play { own_windows: true }, false),
            ["play", "--profile", "/profiles/p1", "--output", "user"]
        );
    }

    #[test]
    fn a_builder_of_another_protocol_is_old() {
        assert_eq!(info_protocol(&serde_json::json!({"protocol": 2})), Some(2));
        assert_eq!(info_protocol(&serde_json::json!({"type": "info"})), None);
        assert!(OldBuilder { protocol: None }.to_string().contains("Update"));
        assert!(
            OldBuilder { protocol: Some(3) }
                .to_string()
                .contains("Update the launcher")
        );
    }

    #[test]
    fn a_rebuild_keeps_the_language_its_game_was_built_in() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let build = temp.path().join("builds/default");
        assert_eq!(built_language(temp.path()), None);
        std::fs::create_dir_all(build.join("config"))?;
        std::fs::write(build.join("language.txt"), "de\n")?;
        assert_eq!(built_language(temp.path()).as_deref(), Some("de"));
        std::fs::write(build.join("config/language.txt"), "fr\n")?;
        assert_eq!(built_language(temp.path()).as_deref(), Some("fr"));
        Ok(())
    }

    /// language.txt as the builder writes it (build-driver's `folder::language_text`) and the game writes it again: a
    /// comment, the code, then the codes it may be changed to.
    fn written_by_the_game(code: &str) -> String {
        let mut text = String::from(
            "# The game's language. Change the line below to one of the codes listed here, save, and start the game again.\n\n",
        );
        text.push_str(code);
        text.push_str("\n\n");
        for (code, name) in [
            ("en-US", "English (US)"),
            ("zh-Hans", "简体中文"),
            ("zh-Hant", "繁體中文"),
        ] {
            text.push_str(&format!("# {code:<8} {name}\n"));
        }
        text
    }

    #[test]
    fn an_update_keeps_the_language_the_player_chose_in_the_game() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let build = temp.path().join("builds/default");
        std::fs::create_dir_all(build.join("config"))?;
        let language = build.join("config/language.txt");
        std::fs::write(&language, written_by_the_game("zh-Hans"))?;
        assert_eq!(built_language(temp.path()).as_deref(), Some("zh-Hans"));
        // Edited by hand, as the file says it may be: Notepad's BOM and line ends, any case, a note after the code.
        std::fs::write(
            &language,
            "\u{feff}# mine\r\n\r\nzh-hant   # Traditional\r\n",
        )?;
        assert_eq!(built_language(temp.path()).as_deref(), Some("zh-Hant"));
        // A line that names no language the game has is passed over, as the game passes it over.
        std::fs::write(&language, "Chinese\nja\n")?;
        assert_eq!(built_language(temp.path()).as_deref(), Some("ja"));
        std::fs::write(&language, "# nothing\n\n")?;
        assert_eq!(built_language(temp.path()), None);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_builder_that_does_not_answer_in_time_says_so_not_cancelled() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let exe = temp.path().join("builder");
        std::fs::write(&exe, "#!/bin/sh\nsleep 5\n")?;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))?;
        let ctx = Context {
            home: temp.path().into(),
            cache: temp.path().join("cache"),
            profile: temp.path().join("profile"),
            settings: serde_json::json!({}),
        };
        let error = info(&ctx, &exe, Duration::from_millis(300), &Cancel::default()).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("did not answer"), "{text}");
        assert!(!text.contains("Cancelled"), "{text}");
        Ok(())
    }

    /// A fake builder that counts its starts in `<exe>.starts` and says `info` after `pause` seconds.
    #[cfg(unix)]
    fn counting_builder(dir: &Path, pause: &str) -> Result<(Context, PathBuf)> {
        use std::os::unix::fs::PermissionsExt;
        let exe = dir.join("builder");
        std::fs::write(
            &exe,
            format!(
                "#!/bin/sh\necho x >> \"$0.starts\"\nsleep {pause}\necho '{{\"v\":1,\"type\":\"info\",\"protocol\":2}}'\n"
            ),
        )?;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))?;
        let ctx = Context {
            home: dir.join("home"),
            cache: dir.join("cache"),
            profile: dir.join("profile"),
            settings: serde_json::json!({}),
        };
        std::fs::create_dir_all(&ctx.home)?;
        Ok((ctx, exe))
    }

    /// A new run of the launcher, as far as `exe` goes: nothing in memory.
    fn restart(exe: &Path) {
        if let Some(known) = PROTOCOLS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            known.retain(|key, _| key.0 != exe);
        }
        *LOADED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    #[cfg(unix)]
    fn starts(exe: &Path) -> usize {
        std::fs::read_to_string(format!("{}.starts", exe.display()))
            .map_or(0, |text| text.lines().count())
    }

    #[test]
    fn runtimes_import_names_the_zip_as_one_word() {
        let zip = Path::new("/d/Téléchargements/DLSS 310.zip");
        assert_eq!(
            words(Invoke::RuntimesImport { from: zip }, false),
            [
                "runtimes",
                "import",
                "/d/Téléchargements/DLSS 310.zip",
                "--output",
                "json"
            ]
        );
    }

    /// An import from a builder whose protocol isn't known yet: asked once, then imported, never waiting on itself.
    #[cfg(unix)]
    #[test]
    fn an_import_from_a_builder_not_asked_yet_ends() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let (ctx, exe) = counting_builder(temp.path(), "0")?;
        std::fs::write(
            &exe,
            "#!/bin/sh\nif [ \"$1\" = runtimes ]; then echo '{\"v\":1,\"type\":\"info\",\"files\":30,\"ready\":[\"dlss\"]}'; exit 0; fi\necho '{\"v\":1,\"type\":\"info\",\"protocol\":2,\"capabilities\":{\"builder\":[],\"game\":[]}}'\n",
        )?;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))?;
        restart(&exe);
        let (tx, rx) = std::sync::mpsc::channel();
        let (c, e) = (ctx.clone(), exe.clone());
        std::thread::spawn(move || {
            let _ = tx.send(
                import_runtimes(&c, &e, Path::new("/d/DLSS.zip"), &Cancel::default())
                    .map(|v| v["ready"].clone()),
            );
        });
        let answer = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("the import waited on its own turn");
        assert_eq!(answer?, serde_json::json!(["dlss"]));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn builders_asked_together_are_started_once() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (ctx, exe) = counting_builder(temp.path(), "1")?;
        let answers: Vec<_> = std::thread::scope(|scope| {
            let asks: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| protocol(&ctx, &exe)))
                .collect();
            asks.into_iter().map(|ask| ask.join().unwrap()).collect()
        });
        for answer in answers {
            assert_eq!(answer?, Some(PROTOCOL));
        }
        assert_eq!(starts(&exe), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_protocol_found_is_known_again_after_a_restart() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (ctx, exe) = counting_builder(temp.path(), "0")?;
        assert_eq!(protocol(&ctx, &exe)?, Some(PROTOCOL));
        assert_eq!(starts(&exe), 1);
        restart(&exe);
        assert_eq!(known_protocol(&exe), None);
        assert_eq!(protocol(&ctx, &exe)?, Some(PROTOCOL));
        assert_eq!(starts(&exe), 1, "asked again");
        // (a builder updated in place is another builder)
        std::fs::write(&exe, std::fs::read_to_string(&exe)? + "# new\n")?;
        restart(&exe);
        assert_eq!(protocol(&ctx, &exe)?, Some(PROTOCOL));
        assert_eq!(starts(&exe), 2);
        Ok(())
    }

    #[test]
    fn a_builders_capabilities_are_known_again_after_a_restart() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let ctx = Context {
            home: temp.path().join("home"),
            cache: temp.path().join("cache"),
            profile: temp.path().join("profile"),
            settings: serde_json::json!({}),
        };
        std::fs::create_dir_all(&ctx.home)?;
        let able = temp.path().join("able");
        let unable = temp.path().join("unable");
        std::fs::write(&able, "able")?;
        std::fs::write(&unable, "unable")?;
        assume_can(&able, &["play", "info", "streamline"]);
        assume_can(&unable, &["play", "info"]);
        save_known(&ctx);
        restart(&able);
        restart(&unable);
        assert_eq!(known_can(&able, "streamline"), None);
        load_known(&ctx);
        assert_eq!(known_protocol(&able), Some(Some(PROTOCOL)));
        assert_eq!(known_can(&able, "streamline"), Some(true));
        assert_eq!(known_can(&unable, "streamline"), Some(false));

        // A row kept by a launcher that saved only the protocol: its builder is asked again, not taken for one
        // that can do nothing.
        let (_, size, time) = key(&able).unwrap();
        crate::home::write_json(
            &ctx.home.join(KNOWN_FILE),
            &serde_json::json!({ "builders": [{
                "path": able,
                "size": size,
                "modified": nanos(time).unwrap().to_string(),
                "protocol": PROTOCOL,
            }] }),
        )?;
        restart(&able);
        load_known(&ctx);
        assert_eq!(known_protocol(&able), None);
        assert_eq!(known_can(&able, "streamline"), None);
        Ok(())
    }
}
