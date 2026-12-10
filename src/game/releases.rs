use super::{
    process::{Cancel, CancelWriter, Context, executable, run},
    versions::{installed, valid_name},
};
use crate::{fsx, home, update};
use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub(super) const PLATFORM: &str = if cfg!(windows) {
    "windows-x64"
} else {
    "linux-x64"
};
/// The release's builder binary, by name (the fork ships it directly, with no signed JSON manifest).
pub(super) fn builder_name() -> &'static str {
    if cfg!(windows) {
        "longshot-builder.exe"
    } else {
        "longshot-builder"
    }
}
/// The C++ runtime the builder opens on Windows, when the release ships it beside the program.
const BOOTSTRAP_DLLS: [&str; 2] = ["libc++.dll", "libunwind.dll"];
pub(super) const RELEASE_RECORD: &str = "longshot_release.json";
/// Longshot's pages on the forge: a pull request's, a commit's.
const LONGSHOT_PAGE: &str = "https://github.com/Yeetbot159/Yeetshot";
const PULLS: &str = "https://api.github.com/repos/Yeetbot159/Yeetshot/pulls?state=open&per_page=30";
const FORGE_PULLS: &str = "https://api.github.com/repos/Yeetbot159/Yeetshot/pulls";

#[derive(Clone, Debug)]
pub(super) struct Source {
    pub sha: String,
    pub tag: String,
    pub warning: String,
    pub unapproved: Option<u64>,
    /// What the pull request list shows for it ("#12 · Title"); empty for main.
    pub label: String,
    /// What the pull request is, kept with the version once built (the Versions sidebar shows it); none for main.
    pub note: Option<PullNote>,
}

/// A pull request version's title, who wrote it and the commit, and who vouches for it.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PullNote {
    /// "#2822 the title"
    pub title: String,
    /// "author · commit"
    pub by: String,
    /// Whether a BigBean wrote or approved it.
    pub trust: String,
    /// The pull request's description (Markdown), shown as the version's release notes; empty when the forge didn't say.
    #[serde(default)]
    pub body: String,
}

/// What a note says of a pull request a BigBean wrote or approved (the sidebar's badge reads it back).
const VOUCHED: &str = "A BigBean wrote or approved this commit.";

impl PullNote {
    /// The title split for the card: "#2822" and the pull request's own title.
    pub(crate) fn number_and_name(&self) -> (&str, &str) {
        match self.title.split_once(' ') {
            Some((number, name)) if number.starts_with('#') => (number, name),
            _ => ("", self.title.as_str()),
        }
    }

    /// Whether a BigBean wrote or approved the commit.
    pub(crate) fn approved(&self) -> bool {
        self.trust == VOUCHED
    }
}

const PULL_NOTES: &str = "pull-request-notes.json";

/// Remember a pull request's note under its version's tag. A failure to write it costs only the sidebar's lines.
pub(super) fn remember_pull(home: &Path, source: &Source) {
    let Some(note) = &source.note else { return };
    let path = home.join(PULL_NOTES);
    // (a file that cannot be read is left as it is: the notes already in it are not replaced by one)
    let mut all = match fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(all) => all,
            Err(_) => return,
        },
        Err(_) => std::collections::BTreeMap::new(),
    };
    if all.get(&source.tag) == Some(note) {
        return;
    }
    all.insert(source.tag.clone(), note.clone());
    if let Ok(text) = serde_json::to_string_pretty(&all) {
        let temp = path.with_extension("json.new");
        if fs::write(&temp, text).is_ok() && fs::rename(&temp, &path).is_err() {
            let _ = fs::remove_file(&temp);
        }
    }
}

/// The notes kept for pull request versions, by tag.
pub(crate) fn pull_notes(home: &Path) -> std::collections::BTreeMap<String, PullNote> {
    fs::read_to_string(home.join(PULL_NOTES))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// The list's row for an open pull request.
pub(super) fn pull_label(number: u64, title: &str) -> String {
    format!("#{number} · {title}")
}

/// Why a pull request number is not one that can be built: Beanstalk lists only open ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NotOpenWhy {
    Merged,
    Closed,
    Missing,
    /// Open on the forge, but not in Beanstalk's list (yet).
    Unlisted,
    /// The forge could not say.
    Unknown,
}

#[derive(Debug)]
pub(super) struct NotOpen {
    pub number: u64,
    pub why: NotOpenWhy,
}

impl std::fmt::Display for NotOpen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let n = self.number;
        match self.why {
            NotOpenWhy::Merged => {
                write!(
                    f,
                    "Pull request #{n} is merged, so it can no longer be built. Choose an open pull request."
                )
            }
            NotOpenWhy::Closed => write!(
                f,
                "Pull request #{n} is closed. Choose an open pull request."
            ),
            NotOpenWhy::Missing => write!(f, "Longshot has no pull request #{n}."),
            NotOpenWhy::Unlisted => write!(
                f,
                "Pull request #{n} is open, but Beanstalk does not list it for building yet. Try again in a few minutes."
            ),
            NotOpenWhy::Unknown => write!(f, "Pull request #{n} is not an open pull request."),
        }
    }
}

impl std::error::Error for NotOpen {}

/// The forge's answer for one pull request: its JSON, or `None` when it has no such pull request.
fn not_open_why(forge: Option<&Value>) -> NotOpenWhy {
    match forge {
        None => NotOpenWhy::Missing,
        Some(pr) if pr["merged"] == true => NotOpenWhy::Merged,
        Some(pr) if pr["state"] == "closed" => NotOpenWhy::Closed,
        Some(pr) if pr["state"] == "open" => NotOpenWhy::Unlisted,
        Some(_) => NotOpenWhy::Unknown,
    }
}

/// A pull request's description from the forge (Beanstalk's list has none). Best effort: empty when it can't say.
fn pull_body(number: u64) -> String {
    let Ok(mut response) = ureq::get(&format!("{FORGE_PULLS}/{number}"))
        .header("Accept", "application/json")
        .call()
    else {
        return String::new();
    };
    response
        .body_mut()
        .with_config()
        .limit(4 << 20)
        .read_to_vec()
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|pr| pr["body"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// Ask the forge why a number Beanstalk does not list is not open. Best effort: Unknown when it can't say.
fn ask_why(number: u64) -> NotOpenWhy {
    match ureq::get(&format!("{FORGE_PULLS}/{number}"))
        .header("Accept", "application/json")
        .call()
    {
        Ok(mut response) => response
            .body_mut()
            .with_config()
            .limit(4 << 20)
            .read_to_vec()
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .map_or(NotOpenWhy::Unknown, |pr| not_open_why(Some(&pr))),
        Err(ureq::Error::StatusCode(404)) => not_open_why(None),
        Err(_) => NotOpenWhy::Unknown,
    }
}
#[derive(Clone, Debug)]
pub(super) enum Target {
    Release(String),
    Source(Source),
}
impl Target {
    pub fn tag(&self) -> &str {
        match self {
            Self::Release(t) => t,
            Self::Source(s) => &s.tag,
        }
    }
}

pub(super) fn latest(track: &str) -> Result<String> {
    ensure!(
        track != "stable" || super::STABLE_BUILDS_AVAILABLE,
        super::STABLE_UNAVAILABLE
    );
    let list = update::list_releases("Yeetshot")?;
    list.into_iter()
        .filter_map(|r| {
            let key = update::channel_order(&r.tag_name, track, 3)?;
            (!r.draft
                && (track == "nightly" || !r.prerelease)
                && r.assets.iter().any(|a| a.name == builder_name()))
            .then_some((key, r.tag_name))
        })
        .max()
        .map(|(_, tag)| tag)
        .with_context(|| format!("No {track} release has a Longshot builder for this system."))
}

fn json_url(url: &str) -> Result<Value> {
    let bytes = ureq::get(url)
        .header("Accept", "application/json")
        .call()?
        .body_mut()
        .with_config()
        .limit(4 << 20)
        .read_to_vec()?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub(super) fn pulls() -> Result<Value> {
    json_url(PULLS)
}

fn sha(value: &Value) -> Result<String> {
    let s = value.as_str().unwrap_or_default();
    ensure!(
        s.len() == 40 && s.bytes().all(|c| c.is_ascii_hexdigit()),
        "The server did not provide a full commit ID."
    );
    Ok(s.to_ascii_lowercase())
}

pub(super) fn pr_number(raw: &str) -> Result<u64> {
    let raw = raw.trim().split(" · ").next().unwrap_or_default();
    let prefix = "github.com/Yeetbot159/Yeetshot/pulls/";
    let number = if let Some(s) = raw.trim_start_matches("https://").strip_prefix(prefix) {
        s.split(['/', '#', '?']).next().unwrap_or_default()
    } else {
        raw.trim_start_matches('#')
    };
    ensure!(
        number.len() <= 9 && number.bytes().all(|n| n.is_ascii_digit()),
        "Enter a Longshot pull request number or its link."
    );
    let number: u64 = number.parse().context("Enter a pull request number.")?;
    ensure!(number > 0, "Enter a positive pull request number.");
    Ok(number)
}

pub(super) fn pull(rows: &Value, number: u64) -> Result<Source> {
    let row = rows
        .as_array() // (GitHub's /pulls returns a plain array, not the forge's `{pulls: [...]}`)
        .context("Beanstalk did not return its list of pull requests.")?
        .iter()
        .find(|r| r["number"] == number)
        .ok_or(NotOpen {
            number,
            why: NotOpenWhy::Unknown,
        })?;
    pull_row(row, number)
}

/// A listed pull request as a source to build. It asks no server: the version list and the pull request picker call it
/// on the UI thread, one row at a time. [`resolve`] adds the description to the one the player picks.
pub(super) fn pull_row(row: &Value, number: u64) -> Result<Source> {
    ensure!(
        (1..=999_999_999).contains(&number),
        "Invalid pull request number."
    );
    let head = sha(&row["head"]["sha"])?;
    let labels = row["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["name"].as_str())
        .collect::<Vec<_>>();
    let linux = labels.iter().any(|l| {
        l.eq_ignore_ascii_case("platform/linux") || l.eq_ignore_ascii_case("platform/steam-deck")
    });
    let windows = labels
        .iter()
        .any(|l| l.eq_ignore_ascii_case("platform/windows"));
    ensure!(
        if cfg!(windows) {
            windows || !linux
        } else {
            linux || !windows
        },
        "This pull request is for another operating system."
    );
    let approved = row["approved"] == true || row["author_bigbean"] == true;
    let title = row["title"].as_str().unwrap_or_default();
    let who = row["user"]["login"].as_str().unwrap_or("unknown");
    let note = PullNote {
        title: format!("#{number} {title}"),
        by: format!("{who} · {}", &head[..8]),
        // (the sidebar says who vouches for it; "type its number" is the Add dialog's question, not the version's)
        trust: if approved {
            VOUCHED
        } else {
            "No BigBean has approved this commit."
        }
        .to_owned(),
        body: String::new(),
    };
    Ok(Source {
        label: pull_label(number, title),
        tag: format!("pr-{number}-{}", &head[..8]),
        // (the Add dialog shows the note as a card and its own short warning; this only says there is one)
        warning: "Runs this pull request's code on your PC. Back up your saves.".to_owned(),
        sha: head,
        unapproved: (!approved).then_some(number),
        note: Some(note),
    })
}

pub(super) fn resolve(track: &str, number: &str) -> Result<Target> {
    match track {
        "Stable" | "Nightly" => Ok(Target::Release(latest(&track.to_ascii_lowercase())?)),
        "Pull request" => {
            let number = pr_number(number)?;
            let mut source =
                pull(&json_url(PULLS)?, number).map_err(|e| match e.downcast::<NotOpen>() {
                    Ok(not_open) => NotOpen {
                        why: ask_why(not_open.number),
                        ..not_open
                    }
                    .into(),
                    Err(e) => e,
                })?;
            if let Some(note) = &mut source.note {
                note.body = pull_body(number);
            }
            Ok(Target::Source(source))
        }
        "Main" => {
            let main = json_url("https://api.github.com/repos/Yeetbot159/Yeetshot/branches/main")?;
            let commit = sha(&main["commit"]["sha"])?;
            Ok(Target::Source(Source {
                tag: format!("main-{}", &commit[..8]),
                warning: format!(
                    "Build commit {} from Longshot’s main branch on your PC. The launcher downloads Rust and the build tools this commit pins, compiles its own builder and builds the game with it.",
                    &commit[..8]
                ),
                sha: commit,
                unapproved: None,
                label: String::new(),
                note: None,
            }))
        }
        _ => bail!("Select a version track."),
    }
}

/// (the upstream's signed JSON manifest: kept for its tests; the fork ships the builder directly)
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct Manifest {
    v: u32,
    version: String,
    platform: String,
    channel: String,
    full: BuilderFile,
    #[serde(default)]
    stamps: std::collections::BTreeMap<String, String>,
}
#[derive(Debug, Serialize, Deserialize)]
#[allow(dead_code)]
struct BuilderFile {
    name: String,
    size: u64,
    sha256: String,
}

#[allow(dead_code)]
impl Manifest {
    fn parse(bytes: &[u8], tag: &str) -> Result<Self> {
        let manifest: Self = serde_json::from_slice(bytes).context("Invalid builder manifest.")?;
        let channel =
            if super::channel::Channel::from_prefix(tag) == super::channel::Channel::Nightly {
                "nightly"
            } else {
                "stable"
            };
        ensure!(
            manifest.v == 1
                && manifest.version == tag
                && manifest.channel == channel
                && manifest.platform == PLATFORM,
            "The signed builder manifest is for another version, channel, or system."
        );
        let file = &manifest.full;
        ensure!(valid_name(&file.name), "The builder file name is invalid.");
        ensure!(
            (1..=16_u64 << 30).contains(&file.size),
            "Invalid builder size."
        );
        ensure!(
            file.sha256.len() == 64 && file.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid builder checksum."
        );
        Ok(manifest)
    }
}

fn bootstrap(
    tag: &str,
    folder: &Path,
    cancel: &Cancel,
    notify: &mut dyn FnMut(&str, Option<f32>),
) -> Result<()> {
    notify("Checking the builder’s signed release…", None);
    let r = update::signed_release("Yeetshot", tag)?;
    let builder = r
        .assets
        .get(builder_name())
        .context("This release does not provide a compatible builder.")?;
    let sha256 = builder
        .sha256
        .as_deref()
        .context("The builder has no signed checksum.")?;
    let size = builder.size;
    let file = update::Asset {
        url: builder.url.clone(),
        size,
        sha256: Some(sha256.to_ascii_lowercase()),
    };
    let mut temp = tempfile::NamedTempFile::new_in(folder)?;
    let mut writer = CancelWriter {
        file: temp.as_file_mut(),
        cancel,
    };
    update::download(&file, &mut writer, |n| {
        notify("Downloading the builder…", Some(n as f32 / size as f32))
    })?;
    cancel.check()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(windows)]
    super::windowed::mark_private_copy(temp.as_file_mut())?;
    temp.as_file().sync_all()?;
    let channel = if super::channel::Channel::from_prefix(tag) == super::channel::Channel::Nightly {
        "nightly"
    } else {
        "stable"
    };
    let full = json!({"name": builder_name(), "size": size, "sha256": sha256});
    let record = json!({"v":1,"version":tag,"platform":PLATFORM,"channel":channel,"full":full,"stamps":{},"program":executable()});
    home::write_json(&folder.join(RELEASE_RECORD), &record)?;
    temp.persist(folder.join(executable()))?;
    // (the C++ runtime the builder opens, beside it: the shaderc build names it, and a player's PC has no copy of it)
    download_runtime(&r, folder, cancel)?;
    Ok(())
}

/// The C++ runtime the builder opens, from `r`'s assets, into `folder` (a no-op when `r` ships none: a Linux release).
fn download_runtime(r: &update::Release, folder: &Path, cancel: &Cancel) -> Result<()> {
    for name in BOOTSTRAP_DLLS {
        let Some(asset) = r.assets.get(name) else {
            continue;
        };
        let Some(sha) = asset.sha256.as_deref() else {
            continue;
        };
        let file = update::Asset {
            url: asset.url.clone(),
            size: asset.size,
            sha256: Some(sha.to_ascii_lowercase()),
        };
        let mut temp = tempfile::NamedTempFile::new_in(folder)?;
        let mut writer = CancelWriter {
            file: temp.as_file_mut(),
            cancel,
        };
        update::download(&file, &mut writer, |_| {})?;
        cancel.check()?;
        temp.as_file().sync_all()?;
        let dest = folder.join(name);
        let _ = fs::remove_file(&dest);
        temp.persist(&dest)?;
    }
    Ok(())
}

/// The runtime beside a builder cached before the release shipped it: fetch only whose are missing.
#[cfg(not(test))]
fn ensure_runtime(tag: &str, folder: &Path, cancel: &Cancel) -> Result<()> {
    if BOOTSTRAP_DLLS.iter().all(|n| folder.join(n).is_file()) {
        return Ok(());
    }
    let r = update::signed_release("Yeetshot", tag)?;
    download_runtime(&r, folder, cancel)
}

/// Re-verify a prefetched executable using the release record kept with it. Otherwise
/// let the signed fetch path restore it in the newly chosen library.
fn copy_prefetch(source: &Path, dest: &Path, tag: &str, cancel: &Cancel) -> Result<bool> {
    use sha2::{Digest, Sha256};
    use std::io::Seek;
    let Ok(record) = home::read_json(&source.join(RELEASE_RECORD)) else {
        return Ok(false);
    };
    let Some(expected) = record["full"]["sha256"].as_str() else {
        return Ok(false);
    };
    let size = record["full"]["size"].as_u64().unwrap_or_default();
    let Ok(mut from) = fs::File::open(source.join(executable())) else {
        return Ok(false);
    };
    let Ok(metadata) = from.metadata() else {
        return Ok(false);
    };
    if record["version"] != tag
        || record["platform"] != PLATFORM
        || record["program"] != executable()
        || !(1..=16u64 << 30).contains(&size)
        || !metadata.is_file()
        || metadata.len() != size
    {
        return Ok(false);
    }
    cancel.check()?;
    let mut copy = tempfile::NamedTempFile::new_in(dest)?;
    std::io::copy(&mut from, copy.as_file_mut())?;
    let matches = |file: &mut std::fs::File| -> Result<bool> {
        file.rewind()?;
        let mut hash = Sha256::new();
        std::io::copy(file, &mut hash)?;
        Ok(format!("{:x}", hash.finalize()) == expected)
    };
    if !matches(copy.as_file_mut())? {
        #[cfg(not(windows))]
        return Ok(false);
        #[cfg(windows)]
        {
            super::windowed::restore_console_copy(copy.as_file_mut())?;
            if !matches(copy.as_file_mut())? {
                return Ok(false);
            }
        }
    }
    #[cfg(windows)]
    super::windowed::mark_private_copy(copy.as_file_mut())?;
    copy.as_file().set_permissions(metadata.permissions())?;
    cancel.check()?;
    copy.as_file().sync_all()?;
    home::write_json(&dest.join(RELEASE_RECORD), &record)?;
    copy.persist(dest.join(executable()))?;
    Ok(true)
}

pub(super) fn download_folder(ctx: &Context, tag: &str) -> Result<PathBuf> {
    ensure!(valid_name(tag), "Invalid release tag.");
    let mut folder = downloads_root(ctx)?;
    folder.push(tag);
    ensure!(
        !fsx::linked_location(&folder)?,
        "The builder cannot download through the folder link at {}. Choose a different cache folder in Data and cache folders.",
        home::display(&folder)
    );
    Ok(folder)
}

/// The folder the releases' downloads go in, one folder each ([`download_folder`]): the builder cache's `downloads`.
pub(super) fn downloads_root(ctx: &Context) -> Result<PathBuf> {
    let root = ctx.cache.parent().context("Missing cache folder.")?;
    let cache_name = ctx
        .cache
        .file_name()
        .context("Missing builder cache folder.")?;
    let root = fsx::resolve_path(root)
        .with_context(|| format!("Could not open the cache folder {}.", home::display(root)))?;
    // The configured cache can live at a linked location. The directories the
    // launcher manages inside it must stay on that resolved path.
    let mut folder = root;
    for name in [cache_name, "downloads".as_ref()] {
        folder.push(name);
        ensure!(
            !fsx::linked_location(&folder)?,
            "The builder cannot download through the folder link at {}. Choose a different cache folder in Data and cache folders.",
            home::display(&folder)
        );
    }
    Ok(folder)
}

/// A release downloaded for a file check or future build is disposable. An
/// installed instance takes its own verified executable when its build starts.
pub(super) fn release(
    ctx: &Context,
    tag: &str,
    cancel: &Cancel,
    notify: &mut dyn FnMut(&str, Option<f32>),
) -> Result<PathBuf> {
    if let Some(v) = installed(&ctx.home)?
        .into_iter()
        .find(|v| v.tag == tag && v.folder.join(RELEASE_RECORD).is_file())
    {
        // (a builder cached before the release shipped its C++ runtime: take the runtime it lacks now)
        #[cfg(not(test))]
        ensure_runtime(tag, &v.folder, cancel)?;
        return Ok(v.folder.join(executable()));
    }
    release_into(ctx, tag, download_folder(ctx, tag)?, cancel, notify)
}

fn release_into(
    ctx: &Context,
    tag: &str,
    dest: PathBuf,
    cancel: &Cancel,
    notify: &mut dyn FnMut(&str, Option<f32>),
) -> Result<PathBuf> {
    release_into_with(ctx, tag, dest, cancel, notify, bootstrap)
}

fn release_into_with(
    ctx: &Context,
    tag: &str,
    dest: PathBuf,
    cancel: &Cancel,
    notify: &mut dyn FnMut(&str, Option<f32>),
    signed_download: impl FnOnce(&str, &Path, &Cancel, &mut dyn FnMut(&str, Option<f32>)) -> Result<()>,
) -> Result<PathBuf> {
    ensure!(valid_name(tag), "Invalid version.");
    ensure!(
        !super::versions::linked(&dest.join(executable())),
        "The builder executable is a link."
    );
    let exe = dest.join(executable());
    if exe.is_file() {
        // (a builder cached before the release shipped its C++ runtime: take the runtime it lacks now)
        #[cfg(not(test))]
        ensure_runtime(tag, &dest, cancel)?;
        return Ok(exe);
    }
    fs::create_dir_all(&dest)?;
    // The background prefetch, wizard and a second launcher may want this release together.
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dest.join(super::library::FETCH_LOCK))?;
    let _lease = loop {
        cancel.check()?;
        match lock.try_lock() {
            Ok(()) => break home::FileLease(lock),
            Err(std::fs::TryLockError::WouldBlock) => {
                notify("Waiting for the builder download…", None);
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    };
    if exe.is_file() {
        #[cfg(not(test))]
        ensure_runtime(tag, &dest, cancel)?;
        return Ok(exe);
    }
    let mut bases = installed(&ctx.home)?
        .into_iter()
        .filter(|v| v.folder != dest && v.folder.join(RELEASE_RECORD).is_file())
        .collect::<Vec<_>>();
    // An installed instance can supply the verified builder without a separate download.
    for cached in bases.iter().filter(|v| v.tag == tag) {
        if copy_prefetch(&cached.folder, &dest, tag, cancel)? {
            return Ok(exe);
        }
    }
    let downloaded = download_folder(ctx, tag)?;
    if downloaded != dest
        && crate::players::is_file(&downloaded.join(executable()))
        && crate::players::is_file(&downloaded.join(RELEASE_RECORD))
        && copy_prefetch(&downloaded, &dest, tag, cancel)?
    {
        return Ok(exe);
    }
    // A same-tag copy that failed validation cannot perform the fallback download.
    bases.retain(|base| base.tag != tag);
    cancel.check()?;
    let mut fetch_error = None;
    // Only a builder of this launcher's protocol runs the fetch; any installed one can be its delta's base.
    if let Some(base) = bases
        .iter()
        .find(|base| super::builder_cli::speaks(ctx, &base.folder.join(executable())))
    {
        let fetch = (|| {
            // A failed or cancelled fetch must never leave an executable that
            // the next launch could mistake for a completed download.
            let staged = tempfile::tempdir_in(&dest)?;
            let from: Vec<_> = bases.iter().map(|b| b.folder.clone()).collect();
            let fetch = super::builder_cli::invoke(
                ctx,
                &base.folder.join(executable()),
                super::builder_cli::Invoke::Fetch {
                    tag,
                    out: staged.path(),
                    from: &from,
                },
            )?;
            run(fetch, "fetched", cancel, notify)?.require("Fetching Longshot")?;
            ensure!(
                copy_prefetch(staged.path(), &dest, tag, cancel)?,
                "The builder did not return a valid executable for {tag}."
            );
            Ok(())
        })();
        match fetch {
            Ok(()) => return Ok(exe),
            Err(error) => fetch_error = Some(error),
        }
    }
    cancel.check()?;
    signed_download(tag, &dest, cancel, notify).with_context(|| match fetch_error {
        Some(error) => format!("Builder fetch failed ({error:#}) and the signed download failed"),
        None => format!("Could not download the signed builder for {tag}"),
    })?;
    Ok(exe)
}

pub(super) fn ensure_builder(
    ctx: &Context,
    target: &Target,
    cancel: &Cancel,
    notify: &mut dyn FnMut(&str, Option<f32>),
) -> Result<PathBuf> {
    builder_for(ctx, target, false, cancel, notify)
}

pub(super) fn ensure_build_destination(
    ctx: &Context,
    target: &Target,
    cancel: &Cancel,
    notify: &mut dyn FnMut(&str, Option<f32>),
) -> Result<PathBuf> {
    builder_for(ctx, target, true, cancel, notify)
}

fn builder_for(
    ctx: &Context,
    target: &Target,
    game_build: bool,
    cancel: &Cancel,
    notify: &mut dyn FnMut(&str, Option<f32>),
) -> Result<PathBuf> {
    let _lease = super::prune::fetch_lease(&ctx.home, cancel)?;
    let current = crate::home::settings(&ctx.home)?;
    ensure!(
        crate::home::work(&ctx.home, &current).join("longshot-builder") == ctx.cache
            && super::install_root(&ctx.home, &current)
                == super::install_root(&ctx.home, &ctx.settings),
        "The selected folders changed. Retry with the new location."
    );
    if !game_build {
        ensure!(
            matches!(target, Target::Release(_)),
            "Source builds require confirmation."
        );
        return release(ctx, target.tag(), cancel, notify);
    }
    let folder = super::library::new_build(&ctx.home, &ctx.settings, target.tag())?;
    let result = install_builder(ctx, target, folder.clone(), cancel, notify);
    if result.is_err() && cancel.check().is_err() {
        drop(_lease);
        if let Err(error) = super::library::discard_build(&ctx.home, &folder, None) {
            eprintln!("Could not remove the cancelled builder download: {error:#}");
        }
    }
    if let Ok(exe) = &result
        && let Some(folder) = exe.parent()
    {
        super::prune::remember(folder);
    }
    result
}

/// Update a version in place: the target's tools go into the version's own folder,
/// replacing its builder. Its game, saves and settings stay; the build that follows
/// brings the game up to date, and a version whose build never ran rebuilds on Play.
pub(super) fn update_tools(
    ctx: &Context,
    target: &Target,
    folder: &Path,
    cancel: &Cancel,
    notify: &mut dyn FnMut(&str, Option<f32>),
) -> Result<PathBuf> {
    let _lease = super::prune::fetch_lease(&ctx.home, cancel)?;
    let exe = folder.join(executable());
    ensure!(
        super::owned_folder(&ctx.home, folder) && super::versions::managed_folder(folder),
        "This copy was added outside the launcher. Choose Add version to install a separate managed copy."
    );
    let current = home::read_json(&folder.join(RELEASE_RECORD))?;
    if matches!(target, Target::Release(_)) && current["version"] == target.tag() {
        // An earlier update already brought these tools.
        super::versions::retag(folder, target.tag())?;
        return Ok(exe);
    }
    crate::players::ensure_paths_idle(&[folder, &ctx.profile])?;
    let staged = tempfile::Builder::new()
        .prefix(".launcher-update-")
        .tempdir_in(folder)?;
    install_builder(ctx, target, staged.path().to_owned(), cancel, notify)?;
    cancel.check()?;
    crate::players::ensure_paths_idle(&[folder, &ctx.profile])?;
    replace_tools(staged.path(), folder)?;
    super::versions::retag(folder, target.tag())?;
    // Folders an earlier launcher retired after updating by moving a version.
    super::prune::remove_legacy_retired(&ctx.home);
    Ok(exe)
}

/// Move the downloaded tools over the version's own. The builder goes last, so a
/// failure part way leaves the earlier builder able to run. Windows refuses to
/// replace a file another program has open: wait a moment, then say what to do.
fn replace_tools(staged: &Path, folder: &Path) -> Result<()> {
    let program = std::ffi::OsString::from(executable());
    let mut names: Vec<_> = fs::read_dir(staged)?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect::<std::io::Result<_>>()?;
    names.retain(|name| name != super::library::FETCH_LOCK);
    names.sort_by_key(|name| *name == program);
    for name in names {
        let from = staged.join(&name);
        let to = folder.join(&name);
        ensure!(
            !super::versions::linked(&to),
            "{} in the version folder is a link.",
            name.to_string_lossy()
        );
        ensure!(
            crate::players::is_file(&from) && !crate::players::is_dir(&to),
            "The new tools do not fit this version folder."
        );
        let mut attempt = 0;
        loop {
            match fs::rename(&from, &to) {
                Ok(()) => break,
                Err(error) if attempt < 10 && in_use(&error) => {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
                Err(error) if in_use(&error) => bail!(
                    "{} is in use, so the update could not replace it. Close Longshot and any program using {}, then choose Update again.",
                    name.to_string_lossy(),
                    home::display(folder)
                ),
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "Could not replace {} in {}. Choose Update again.",
                            name.to_string_lossy(),
                            home::display(folder)
                        )
                    });
                }
            }
        }
    }
    Ok(())
}

fn in_use(error: &std::io::Error) -> bool {
    // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION and ERROR_ACCESS_DENIED on Windows.
    cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32 | 33))
        || error.kind() == std::io::ErrorKind::PermissionDenied
}

fn install_builder(
    ctx: &Context,
    target: &Target,
    folder: PathBuf,
    cancel: &Cancel,
    notify: &mut dyn FnMut(&str, Option<f32>),
) -> Result<PathBuf> {
    match target {
        Target::Release(tag) => release_into(ctx, tag, folder, cancel, notify),
        Target::Source(s) => {
            remember_pull(&ctx.home, s);
            let exe = folder.join(executable());
            ensure!(
                !super::versions::linked(&exe),
                "The source version folder is a symbolic link."
            );
            if exe.is_file() {
                return Ok(exe);
            }
            if let Some(number) = super::channel::tag_pr(&s.tag) {
                let current = pull(&json_url(PULLS)?, number)?;
                ensure!(
                    current.sha == s.sha && current.unapproved == s.unapproved,
                    "This pull request or its approval has changed. Pick it again to review the new commit."
                );
            }
            // The commit's own builder, compiled here with the toolchain it pins; that builder builds the version.
            let pr = super::channel::tag_pr(&s.tag);
            let link = match pr {
                Some(number) => format!("{LONGSHOT_PAGE}/pulls/{number}"),
                None => format!("{LONGSHOT_PAGE}/commit/{}", s.sha),
            };
            super::local_builder::install(
                ctx,
                &super::local_builder::Input::Commit(&s.sha),
                &s.tag,
                pr,
                &link,
                &folder,
                cancel,
                notify,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn builder_download_resolves_cache_links_but_rejects_managed_folder_links() -> Result<()> {
        use std::os::unix::fs::symlink;

        let t = tempfile::tempdir()?;
        let disk = t.path().join("disk");
        fs::create_dir(&disk)?;
        let alias = t.path().join("alias");
        symlink(&disk, &alias)?;
        let ctx = Context {
            home: t.path().into(),
            settings: json!({}),
            profile: t.path().join("profiles/default"),
            cache: alias.join("work/longshot-builder"),
        };
        let tag = "nightly-20-abcd";
        let dest = download_folder(&ctx, tag)?;
        assert_eq!(
            dest,
            disk.canonicalize()?
                .join("work/longshot-builder/downloads")
                .join(tag)
        );
        let exe = release_into_with(
            &ctx,
            tag,
            dest.clone(),
            &Cancel::default(),
            &mut |_, _| {},
            |_, folder, _, _| Ok(fs::write(folder.join(executable()), b"fixture builder")?),
        )?;
        assert_eq!(release(&ctx, tag, &Cancel::default(), &mut |_, _| {})?, exe);

        let tag = "nightly-21-abcd";
        let linked = dest.with_file_name(tag);
        symlink(&disk, &linked)?;
        let error = download_folder(&ctx, tag).unwrap_err().to_string();
        assert!(error.contains(&home::display(&linked)), "{error}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn failed_builder_fetch_leaves_the_signed_download_a_clean_destination() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir()?;
        let ctx = Context {
            home: home.path().into(),
            settings: json!({}),
            profile: home.path().join("profiles/default"),
            cache: home.path().join("cache"),
        };
        let base = super::super::library::destination(&ctx.home, &ctx.settings, "v3.9.0")?;
        let old = base.join(executable());
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = info ]; then echo '{{\"v\":1,\"type\":\"info\",\"protocol\":2}}'; exit 0; fi\n[ \"$1\" = fetch ] || exit 9\nprintf ran > \"$0.ran\"\nprintf broken > \"$4/{}\"\nexit 1\n",
            executable()
        );
        fs::write(&old, script)?;
        fs::set_permissions(&old, fs::Permissions::from_mode(0o755))?;
        fs::write(base.join(RELEASE_RECORD), "{}")?;
        let tag = "v4.0.0";
        let dest = download_folder(&ctx, tag)?;
        let exe = release_into_with(
            &ctx,
            tag,
            dest.clone(),
            &Cancel::default(),
            &mut |_, _| {},
            |version, folder, _, _| {
                assert_eq!(version, tag);
                assert_eq!(folder, dest);
                assert_eq!(fs::read(old.with_extension("x86_64.ran"))?, b"ran");
                assert!(!folder.join(executable()).exists());
                assert!(fs::read_dir(folder)?.all(|entry| {
                    entry.is_ok_and(|entry| entry.file_name() == ".launcher-fetch.lock")
                }));
                fs::write(folder.join(executable()), b"verified download")?;
                Ok(())
            },
        )?;
        assert_eq!(fs::read(exe)?, b"verified download");
        Ok(())
    }

    #[test]
    fn moving_future_builds_reuses_prefetched_release_without_network() -> Result<()> {
        let home = tempfile::tempdir()?;
        let custom = tempfile::tempdir()?;
        let tag = "v3.9.0";
        let old = super::super::library::destination(home.path(), &json!({}), tag)?;
        fs::write(old.join(executable()), "fixture executable")?;
        home::write_json(
            &old.join(RELEASE_RECORD),
            &json!({"version":tag,"platform":PLATFORM,"program":executable(),"full":{"size":18,"sha256":"6f1af2dfc4d7f16dacf404b1f6c9fd4a65cfffb8edde6dcf957463a0e41fb1ed"}}),
        )?;
        let ctx = Context {
            home: home.path().into(),
            settings: json!({"buildsFolder":custom.path()}),
            profile: home.path().join("profiles/example"),
            cache: home.path().join("work"),
        };
        let dest = super::super::library::destination(&ctx.home, &ctx.settings, tag)?;
        let exe = release_into(&ctx, tag, dest, &Cancel::default(), &mut |_, _| {})?;
        assert_eq!(
            exe.parent(),
            Some(custom.path().canonicalize()?.join(tag).as_path())
        );
        assert_eq!(fs::read(&exe)?, b"fixture executable");
        assert!(old.join(executable()).is_file());
        fs::write(old.join(executable()), "fixture executablX")?;
        assert!(!copy_prefetch(
            &old,
            exe.parent().unwrap(),
            tag,
            &Cancel::default()
        )?);
        assert_eq!(fs::read(&exe)?, b"fixture executable");
        Ok(())
    }

    #[test]
    fn an_update_replaces_the_tools_in_the_same_folder_and_keeps_the_game() -> Result<()> {
        let t = tempfile::tempdir()?;
        let ctx = Context {
            home: t.path().into(),
            settings: json!({}),
            profile: t.path().join("profiles/example"),
            cache: t.path().join("cache/longshot-builder"),
        };
        let new = "nightly-21-bbbbbbbb";
        let cached = download_folder(&ctx, new)?;
        fs::create_dir_all(&cached)?;
        fs::write(cached.join(executable()), b"fixture executable")?;
        home::write_json(
            &cached.join(RELEASE_RECORD),
            &json!({"version":new,"platform":PLATFORM,"program":executable(),"full":{"size":18,"sha256":"6f1af2dfc4d7f16dacf404b1f6c9fd4a65cfffb8edde6dcf957463a0e41fb1ed"}}),
        )?;
        let folder =
            super::super::library::new_build(&ctx.home, &ctx.settings, "nightly-20-aaaaaaaa")?;
        super::super::fake_version(&folder)?;
        fs::write(folder.join(executable()), b"old builder")?;
        home::write_json(
            &folder.join(RELEASE_RECORD),
            &json!({"version":"nightly-20-aaaaaaaa"}),
        )?;
        let save = folder.join("builds/default/user/save/slot.sav");
        fs::create_dir_all(save.parent().unwrap())?;
        fs::write(&save, b"progress")?;
        super::super::versions::register(
            &ctx.home,
            "nightly-20-aaaaaaaa",
            &ctx.home,
            &folder.join("builds/default"),
            &[],
        )?;
        let id = super::super::versions::listed(&ctx.home)?[0].id.clone();
        let exe = update_tools(
            &ctx,
            &Target::Release(new.into()),
            &folder,
            &Cancel::default(),
            &mut |_, _| {},
        )?;
        assert_eq!(exe, folder.join(executable()));
        assert_eq!(fs::read(&exe)?, b"fixture executable");
        assert_eq!(
            home::read_json(&folder.join(RELEASE_RECORD))?["version"],
            new
        );
        assert_eq!(fs::read(&save)?, b"progress");
        let listed = super::super::versions::listed(&ctx.home)?;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);
        assert_eq!(listed[0].tag, new);
        assert_eq!(listed[0].folder, folder);
        assert!(
            fs::read_dir(&folder)?.all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".launcher-update-")),
            "the download's temporary folder is gone"
        );
        // A second Update finds the tools already there.
        update_tools(
            &ctx,
            &Target::Release(new.into()),
            &folder,
            &Cancel::default(),
            &mut |_, _| {},
        )?;
        Ok(())
    }

    #[test]
    fn replacing_tools_moves_the_builder_last_and_refuses_a_folder_in_its_place() -> Result<()> {
        let t = tempfile::tempdir()?;
        let staged = t.path().join("staged");
        let folder = t.path().join("version");
        fs::create_dir_all(&staged)?;
        fs::create_dir_all(&folder)?;
        fs::write(staged.join(executable()), b"new")?;
        fs::write(staged.join(RELEASE_RECORD), b"{}")?;
        fs::write(staged.join(super::super::library::FETCH_LOCK), b"")?;
        fs::write(folder.join(executable()), b"old")?;
        replace_tools(&staged, &folder)?;
        assert_eq!(fs::read(folder.join(executable()))?, b"new");
        assert!(folder.join(RELEASE_RECORD).is_file());
        assert!(!folder.join(super::super::library::FETCH_LOCK).exists());
        fs::write(staged.join("tool"), b"x")?;
        fs::create_dir_all(folder.join("tool"))?;
        assert!(replace_tools(&staged, &folder).is_err());
        Ok(())
    }

    #[test]
    fn adding_the_same_release_twice_creates_distinct_instances() -> Result<()> {
        let t = tempfile::tempdir()?;
        let settings = home::settings(t.path())?;
        let ctx = Context {
            home: t.path().into(),
            profile: t.path().join("profiles/example"),
            cache: home::work(t.path(), &settings).join("longshot-builder"),
            settings,
        };
        let tag = "nightly-20-abcd";
        let cached = download_folder(&ctx, tag)?;
        fs::create_dir_all(&cached)?;
        fs::write(cached.join(executable()), b"fixture executable")?;
        home::write_json(
            &cached.join(RELEASE_RECORD),
            &json!({"version":tag,"platform":PLATFORM,"program":executable(),"full":{"size":18,"sha256":"6f1af2dfc4d7f16dacf404b1f6c9fd4a65cfffb8edde6dcf957463a0e41fb1ed"}}),
        )?;
        assert_eq!(
            release(&ctx, tag, &Cancel::default(), &mut |_, _| {})?,
            cached.join(executable())
        );
        assert!(!ctx.home.join("versions").exists());
        let add = || -> Result<PathBuf> {
            let installed = ensure_build_destination(
                &ctx,
                &Target::Release(tag.into()),
                &Cancel::default(),
                &mut |_, _| {},
            )?;
            let build = installed.parent().unwrap().join("builds/default");
            fs::create_dir_all(&build)?;
            super::super::versions::register(&ctx.home, tag, &ctx.home, &build, &[])?;
            Ok(installed)
        };
        let first = add()?;
        let manifest = cached.join(RELEASE_RECORD);
        let verified = fs::read(&manifest)?;
        let first_record = first.with_file_name(RELEASE_RECORD);
        fs::write(&first_record, b"invalid installed record")?;
        let second = add()?;
        fs::write(&manifest, b"invalid prefetch")?;
        let third = add()?;
        fs::write(&manifest, &verified)?;
        let completed = super::super::versions::selected(&ctx.home, third.parent())?;
        let unrelated_tag = "nightly-21-abcd";
        let unrelated = ctx.home.join("versions").join(unrelated_tag);
        crate::game::fake_version(&unrelated)?;
        super::super::versions::register(
            &ctx.home,
            unrelated_tag,
            &ctx.home,
            &unrelated.join("builds/default"),
            &[],
        )?;
        let mut unrelated_record: Value = serde_json::from_slice(&verified)?;
        unrelated_record["version"] = json!(unrelated_tag);
        let future = download_folder(&ctx, unrelated_tag)?;
        fs::create_dir_all(&future)?;
        fs::write(future.join(executable()), b"fixture executable")?;
        home::write_json(&future.join(RELEASE_RECORD), &unrelated_record)?;
        home::write_json(&unrelated.join(RELEASE_RECORD), &unrelated_record)?;
        let protected = cached.join("personal-file");
        fs::write(&protected, b"keep this")?;
        super::super::prune::after_install(&ctx, &completed, false)?;
        assert!(protected.is_file());
        fs::remove_file(protected)?;
        super::super::prune::after_install(&ctx, &completed, false)?;
        assert!(!cached.exists());
        assert!(future.is_dir());
        assert_ne!(first, second);
        assert_ne!(second, third);
        assert_eq!(fs::read(third)?, b"fixture executable");
        assert_eq!(fs::read(first)?, b"fixture executable");
        assert_eq!(fs::read(second)?, b"fixture executable");
        let ids: std::collections::BTreeSet<_> = super::super::versions::listed(&ctx.home)?
            .into_iter()
            .filter(|version| version.tag == tag)
            .map(|version| version.id)
            .collect();
        assert_eq!(ids.len(), 3);
        Ok(())
    }

    #[test]
    fn refuses_other_repo_for_named_pr() {
        assert_eq!(
            pr_number("https://github.com/Yeetbot159/Yeetshot/pulls/3/files").unwrap(),
            3
        );
        assert!(pr_number("https://github.com/Yeetbot159/other/Longshot/pulls/3").is_err());
        assert!(pr_number("3x").is_err());
    }
    #[test]
    fn bootstrap_checks_version_platform_and_signed_name() {
        let mut manifest = json!({"v":1,"version":"v3.1.0","channel":"stable","platform":PLATFORM,"full":{"name":"longshot-builder","size":10,"sha256":"a".repeat(64)}});
        assert!(Manifest::parse(&serde_json::to_vec(&manifest).unwrap(), "v3.1.0").is_ok());
        assert!(Manifest::parse(&serde_json::to_vec(&manifest).unwrap(), "v3.1.1").is_err());
        manifest["full"]["name"] = json!("../other");
        assert!(Manifest::parse(&serde_json::to_vec(&manifest).unwrap(), "v3.1.0").is_err());
    }

    #[test]
    fn a_number_beanstalk_does_not_list_says_why_it_is_not_open() {
        let head = "0b701b22".repeat(5);
        // (GitHub's /pulls: a plain array, head.sha, user.login)
        let rows = json!([
            {"number": 2728, "title": "Fix the thing", "head": {"sha": head}, "approved": true, "labels": [], "user": {"login": "alice"}},
        ]);
        let open = pull(&rows, 2728).unwrap();
        assert_eq!(open.tag, "pr-2728-0b701b22");
        assert_eq!(open.label, "#2728 · Fix the thing");
        assert_eq!(open.label, pull_label(2728, "Fix the thing"));
        // (listing it fetched no description: see pull_row)
        assert_eq!(open.note.unwrap().body, "");
        let closed = pull(&rows, 2611).unwrap_err();
        let not_open = closed.downcast_ref::<NotOpen>().unwrap();
        assert_eq!((not_open.number, not_open.why), (2611, NotOpenWhy::Unknown));
        assert_eq!(
            not_open_why(Some(&json!({"state": "closed", "merged": true}))),
            NotOpenWhy::Merged
        );
        assert_eq!(
            not_open_why(Some(&json!({"state": "closed", "merged": false}))),
            NotOpenWhy::Closed
        );
        assert_eq!(
            not_open_why(Some(&json!({"state": "open", "merged": false}))),
            NotOpenWhy::Unlisted
        );
        assert_eq!(not_open_why(Some(&json!({}))), NotOpenWhy::Unknown);
        assert_eq!(not_open_why(None), NotOpenWhy::Missing);
        let merged = NotOpen {
            number: 2611,
            why: NotOpenWhy::Merged,
        };
        assert!(merged.to_string().contains("#2611 is merged"));
    }
}

#[cfg(test)]
mod pull_note_tests {
    use super::*;

    fn source(number: u64, trust: &str) -> Source {
        Source {
            sha: "ab".repeat(20),
            tag: format!("pr-{number}-abababab"),
            warning: String::new(),
            unapproved: None,
            label: String::new(),
            note: Some(PullNote {
                title: format!("#{number} Title"),
                by: "Author · abababab".into(),
                trust: trust.into(),
                body: format!("Pull request {number}'s description."),
            }),
        }
    }

    #[test]
    fn notes_are_kept_per_tag_and_a_damaged_file_is_left_alone() {
        let home = tempfile::tempdir().unwrap();
        remember_pull(home.path(), &source(1, "A"));
        remember_pull(home.path(), &source(2, "B"));
        let all = pull_notes(home.path());
        assert_eq!(all.len(), 2);
        assert_eq!(all["pr-2-abababab"].trust, "B");
        // (the description is kept with it: the version's release notes)
        assert_eq!(all["pr-2-abababab"].body, "Pull request 2's description.");
        fs::write(home.path().join(PULL_NOTES), "{ not json").unwrap();
        remember_pull(home.path(), &source(3, "C"));
        assert_eq!(
            fs::read_to_string(home.path().join(PULL_NOTES)).unwrap(),
            "{ not json"
        );
        assert!(pull_notes(home.path()).is_empty());
    }

    #[test]
    fn a_note_written_before_descriptions_were_kept_still_reads() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join(PULL_NOTES),
            r##"{"pr-1-abababab": {"title": "#1 T", "by": "A · abababab", "trust": "x"}}"##,
        )
        .unwrap();
        assert_eq!(pull_notes(home.path())["pr-1-abababab"].body, "");
    }

    #[test]
    fn a_note_splits_its_number_from_its_title_and_reads_its_trust() {
        let note = source(2822, VOUCHED).note.unwrap();
        assert_eq!(note.number_and_name(), ("#2822", "Title"));
        assert!(note.approved());
        let odd = PullNote {
            title: "No number".into(),
            ..note
        };
        assert_eq!(odd.number_and_name(), ("", "No number"));
        assert!(
            !source(1, "No BigBean has approved this commit.")
                .note
                .unwrap()
                .approved()
        );
    }
}
