//! Add files you downloaded: an upscaler a build left out because its vendor files couldn't be downloaded on this PC
//! (offline, or a network that doesn't reach GitHub). The build's record (`longshot_build.json`'s `left_out`) names it;
//! the version's panel says so, with the vendor's ZIP to download on any device, and the ZIP the player picks is given
//! to the version's builder (`runtimes import`), which checks each file against its pin and puts it in the builder
//! cache. The next play builds the upscaler in, with no network.
use super::{
    builder_cli, info,
    process::{Cancel, Context, executable},
    versions,
};
use crate::{Game, MainWindow};
use anyhow::{Result, ensure};
use serde_json::Value;
use slint::ComponentHandle;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

/// An upscaler the build left out: its module key, its name, the ZIP that holds its files.
#[derive(Debug, PartialEq)]
pub(super) struct LeftOut {
    pub key: &'static str,
    pub name: &'static str,
    pub url: String,
}

/// The upscalers a build left out (`found`, the builder's word) that the version still asks for (`requested`), each
/// with the ZIP the builder named for it (empty from a builder that names none). A key this launcher doesn't know is
/// skipped.
pub(super) fn left_out(found: &Found, requested: &[&str]) -> Vec<LeftOut> {
    found
        .keys
        .iter()
        .filter(|key| requested.contains(&key.as_str()))
        .filter_map(|key| {
            let (key, name) = match key.as_str() {
                "dlss" => ("dlss", "NVIDIA DLSS"),
                "fsr4" => ("fsr4", "AMD FSR 4"),
                "xess" => ("xess", "Intel XeSS"),
                _ => return None,
            };
            Some(LeftOut {
                key,
                name,
                url: found.archives.get(key).cloned().unwrap_or_default(),
            })
        })
        .collect()
}

/// What a version's build left out, for a profile, as the version's own builder says (`info`: the game folder it
/// names for the profile, its `left_out` and each one's ZIP at its pins). Kept until that folder's record changes, the
/// page is opened again (a code mod may have moved the profile to another folder: [`forget`]), or a build ends; a
/// failed answer for [`RETRY`].
struct Notice {
    version: PathBuf,
    profile: PathBuf,
    generation: u64,
    /// The record and when it was last changed; `None`: no answer from the builder, asked again after [`RETRY`].
    record: Option<(PathBuf, Option<SystemTime>)>,
    asked: Instant,
    found: Found,
}

/// What a builder said of one build: the upscalers left out, and the ZIP of each it named.
#[derive(Clone, Default)]
pub(super) struct Found {
    pub keys: Vec<String>,
    pub archives: BTreeMap<String, String>,
}

static NOTICE: Mutex<Option<Notice>> = Mutex::new(None);
/// What the notice was read for: raised by [`forget`], so a look begun before it is not kept.
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// The (version, profile, generation) being looked at now, so a refresh starts no second look.
static LOOKING: Mutex<Option<(PathBuf, PathBuf, u64)>> = Mutex::new(None);
/// How long the version's builder has to answer.
const LOOK_TIMEOUT: Duration = Duration::from_secs(20);
/// How soon a builder that didn't answer is asked again.
const RETRY: Duration = Duration::from_secs(30);

/// What `version`'s build for `profile` left out, when known and still current; else `None`, and a look is started
/// that refreshes the page when it is done.
pub(super) fn found(
    ui: &MainWindow,
    home_dir: &Path,
    version: &Path,
    profile: &Path,
) -> Option<Found> {
    let generation = GENERATION.load(Ordering::Acquire);
    let known = NOTICE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|n| {
            let current = n.version == version
                && n.profile == profile
                && n.generation == generation
                && match &n.record {
                    Some((path, at)) => modified(path) == *at,
                    None => n.asked.elapsed() < RETRY,
                };
            current.then(|| n.found.clone())
        });
    if known.is_none() {
        look(ui, home_dir, version, profile, generation);
    }
    known
}

/// Forgets which game folder each profile resolves to: the Versions page is shown again (mods may have changed it) or a
/// build ended. A look already under way is not kept.
pub fn forget() {
    GENERATION.fetch_add(1, Ordering::AcqRel);
    *NOTICE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::symlink_metadata(path)
        .and_then(|m| m.modified())
        .ok()
}

fn look(ui: &MainWindow, home_dir: &Path, version: &Path, profile: &Path, generation: u64) {
    let key = (version.to_owned(), profile.to_owned(), generation);
    {
        let mut looking = LOOKING.lock().unwrap_or_else(|e| e.into_inner());
        if looking.as_ref() == Some(&key) {
            return;
        }
        *looking = Some(key.clone());
    }
    let (weak, home_dir) = (ui.as_weak(), home_dir.to_owned());
    std::thread::spawn(move || {
        let described = Context::for_profile(&home_dir, &key.1)
            .and_then(|ctx| info::describe(&ctx, &key.0, LOOK_TIMEOUT, &Cancel::default()))
            .ok();
        {
            let mut looking = LOOKING.lock().unwrap_or_else(|e| e.into_inner());
            if looking.as_ref() == Some(&key) {
                *looking = None;
            }
        }
        let failed = described.is_none();
        if !keep(&key, described) {
            return;
        }
        if failed {
            // (no answer: asked again once RETRY is over, even if the page isn't refreshed for anything else)
            let (weak, home_dir) = (weak.clone(), home_dir.clone());
            std::thread::spawn(move || {
                std::thread::sleep(RETRY);
                let _ = weak.upgrade_in_event_loop(move |ui| super::refresh(&ui, &home_dir));
            });
        }
        // (the page shows it if that version and profile are still the ones shown: refresh reads the pair it shows)
        let _ = weak.upgrade_in_event_loop(move |ui| super::refresh(&ui, &home_dir));
    });
}

/// Keeps what the builder said for `key` (version, profile, generation), unless [`forget`] was called since the look
/// began: whether it was kept.
fn keep(key: &(PathBuf, PathBuf, u64), described: Option<info::Described>) -> bool {
    let mut notice = NOTICE.lock().unwrap_or_else(|e| e.into_inner());
    if GENERATION.load(Ordering::Acquire) != key.2 {
        return false;
    }
    let record = described.as_ref().map(|d| {
        let path = d.folder.join("longshot_build.json");
        let at = modified(&path);
        (path, at)
    });
    *notice = Some(Notice {
        version: key.0.clone(),
        profile: key.1.clone(),
        generation: key.2,
        record,
        asked: Instant::now(),
        found: described.map_or_else(Found::default, |d| Found {
            keys: d.left_out,
            archives: d.archives,
        }),
    });
    true
}

/// The system's file picker, for the vendor's ZIP.
fn choose() -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title(crate::i18n::now("Choose the ZIP you downloaded"))
        .add_filter("ZIP", &["zip"])
        .pick_file()
}

/// Add files you downloaded, on the inspected version (the Versions page's own lookup): the ZIP chosen, given to that
/// version's builder on a tracked worker, under the library's lease; what it says goes under the button, on that
/// version's panel only.
pub(super) fn pick(ui: &MainWindow, home_dir: &Path, work: &super::jobs::SharedWork) -> Result<()> {
    let g = ui.global::<Game>();
    if g.get_runtime_files_busy() {
        return Ok(());
    }
    let ready = || -> Result<versions::Version> {
        ensure!(!g.get_busy(), "Wait for the current operation to finish.");
        super::actions::inspected_version(ui, home_dir)
    };
    let version = match ready() {
        Ok(version) => version,
        Err(e) => {
            say(
                &g,
                g.get_inspected_version().as_str(),
                &format!("{e:#}"),
                true,
            );
            return Ok(());
        }
    };
    // (a cancelled picker leaves the last answer where it was)
    let Some(zip) = choose() else { return Ok(()) };
    let requested: Vec<String> = version
        .modules()
        .unwrap_or_default()
        .into_iter()
        .map(str::to_owned)
        .collect();
    g.set_runtime_files_busy(true);
    say(
        &g,
        &version.id,
        &crate::i18n::now("Checking the files…"),
        false,
    );
    let (weak, home_dir, id) = (ui.as_weak(), home_dir.to_owned(), version.id.clone());
    let exe = version.folder.join(executable());
    super::preload::spawn(work, Cancel::default(), move |cancel| {
        let answer = import_with(&home_dir, &exe, &zip, &cancel);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let g = ui.global::<Game>();
            g.set_runtime_files_busy(false);
            match answer {
                Ok(done) => say(&g, &id, &taken_text(&done, &requested), false),
                Err(e) => say(&g, &id, &format!("{e:#}"), true),
            }
        });
    });
    Ok(())
}

/// `zip` given to the builder `exe`: under the library's lease, with the cache as Settings has it now (no folder move
/// while the builder writes into it); stopped when the launcher closes (`cancel`).
fn import_with(home_dir: &Path, exe: &Path, zip: &Path, cancel: &Cancel) -> Result<Value> {
    let _lease = super::prune::fetch_lease(home_dir, cancel)?;
    let ctx = Context::load(home_dir)?;
    builder_cli::import_runtimes(&ctx, exe, zip, cancel)
}

/// What the panel says of an import's answer (`{"files": n, "ready": ["dlss"]}`): the upscalers ready that the
/// version still asks for.
fn taken_text(done: &Value, requested: &[String]) -> String {
    let names: Vec<&str> = done["ready"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|key| requested.iter().any(|r| r == key))
        .filter_map(name_of)
        .collect();
    if names.is_empty() {
        crate::i18n::now(
            "Some files were added, but not all an upscaler needs. Check it's the ZIP linked above.",
        )
    } else {
        crate::i18n::now("{0} is ready. Play adds it to the game.")
            .replace("{0}", &names.join(", "))
    }
}

fn name_of(key: &str) -> Option<&'static str> {
    match key {
        "dlss" => Some("NVIDIA DLSS"),
        "fsr4" => Some("AMD FSR 4"),
        "xess" => Some("Intel XeSS"),
        _ => None,
    }
}

fn say(g: &Game<'_>, id: &str, text: &str, error: bool) {
    g.set_runtime_files_for(id.into());
    g.set_runtime_files_note(text.into());
    g.set_runtime_files_error(error);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn keys(v: &[&str]) -> Vec<String> {
        v.iter().map(|k| k.to_string()).collect()
    }

    const DLSS: &str =
        "https://github.com/NVIDIA/DLSS/archive/1111111111111111111111111111111111111111.zip";

    #[test]
    fn each_upscaler_left_out_has_the_zip_its_builder_named() {
        let all = ["dlss", "fsr4", "xess"];
        let found = Found {
            keys: keys(&["dlss", "xess", "future"]),
            archives: [("dlss".to_string(), DLSS.to_string())].into(),
        };
        assert_eq!(
            left_out(&found, &all),
            [
                LeftOut {
                    key: "dlss",
                    name: "NVIDIA DLSS",
                    url: DLSS.into()
                },
                // (a builder that names no ZIP for it: no link)
                LeftOut {
                    key: "xess",
                    name: "Intel XeSS",
                    url: String::new()
                },
            ]
        );
        // (none left out: nothing)
        assert!(left_out(&Found::default(), &all).is_empty());
        // (a module turned off since: not offered)
        assert!(left_out(&found, &["fsr4"]).is_empty());
    }

    #[test]
    fn an_import_says_what_is_ready_of_what_is_asked_for() {
        let dlss = keys(&["dlss"]);
        assert!(
            taken_text(&json!({"files": 30, "ready": ["dlss"]}), &dlss).contains("NVIDIA DLSS")
        );
        assert!(!taken_text(&json!({"files": 1, "ready": []}), &dlss).contains("ready"));
        // (DLSS turned off since: not promised)
        assert!(!taken_text(&json!({"files": 30, "ready": ["dlss"]}), &[]).contains("NVIDIA DLSS"));
    }

    /// A look begun before the page was shown again (a code mod may have moved the profile's folder) is not kept.
    #[test]
    fn a_look_from_before_forget_is_not_kept() {
        let described = || info::Described {
            present: true,
            up_to_date: true,
            folder: PathBuf::from("/v/builds/default"),
            capabilities: vec![],
            left_out: keys(&["dlss"]),
            archives: BTreeMap::new(),
        };
        let key = (
            PathBuf::from("/v"),
            PathBuf::from("/p"),
            GENERATION.load(Ordering::Acquire),
        );
        forget();
        assert!(!keep(&key, Some(described())));
        let key = (key.0, key.1, GENERATION.load(Ordering::Acquire));
        assert!(keep(&key, Some(described())));
        let kept = NOTICE
            .lock()
            .unwrap()
            .as_ref()
            .map(|n| n.found.keys.clone());
        assert_eq!(kept, Some(keys(&["dlss"])));
        forget();
        assert!(NOTICE.lock().unwrap().is_none());
    }

    /// Add files you downloaded's work, with a fake builder: the version's own program, the cache Settings names
    /// (`LONGSHOT_CACHE`), `runtimes import <zip>` with the ZIP as one word, and its answer.
    #[cfg(unix)]
    #[test]
    fn an_import_runs_the_version_s_builder_on_the_cache_play_uses() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        std::fs::create_dir_all(home.join("profiles/default"))?;
        let exe = temp.path().join("version").join(executable());
        std::fs::create_dir_all(exe.parent().unwrap())?;
        std::fs::write(
            &exe,
            "#!/bin/sh\nif [ \"$1\" = info ]; then echo '{\"v\":1,\"type\":\"info\",\"protocol\":2,\"capabilities\":{\"builder\":[],\"game\":[]}}'; exit 0; fi\nprintf '%s\\n' \"$LONGSHOT_CACHE\" \"$@\" > \"$0.asked\"\necho '{\"v\":1,\"type\":\"info\",\"files\":30,\"ready\":[\"dlss\"]}'\n",
        )?;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))?;
        let zip = temp.path().join("my downloads/DLSS 310.zip");
        let done = import_with(&home, &exe, &zip, &Cancel::default())?;
        assert_eq!(done["ready"], json!(["dlss"]));
        let asked = std::fs::read_to_string(format!("{}.asked", exe.display()))?;
        let lines: Vec<&str> = asked.lines().collect();
        let cache = Context::load(&home)?.cache;
        assert_eq!(lines[0], cache.to_string_lossy());
        assert_eq!(lines[1..4], ["runtimes", "import", zip.to_str().unwrap()]);
        Ok(())
    }
}
