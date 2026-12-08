//! GameBanana results and downloads in Add mods.
mod gamebanana;
mod preview;

pub(super) use gamebanana::{Query, Sort};

use super::{
    CatalogSource, Part, Pending, Screen, Section,
    origin::Origin,
    pick,
    view::{byline, initials, parts_model, shown_name, shown_version},
    words,
};
use crate::{MainWindow, ModRow, Mods, OnlineFileRow, OnlineInstall, OnlineModRow};
use anyhow::{Context, Result, bail, ensure};
use slint::{ComponentHandle, ModelRc, SharedString};
use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use url::Url;

impl Download {
    fn save(&self, dir: &Path) -> Result<PathBuf> {
        let file = self;
        let (stem, extension) = archive_name(&file.name, file.size)
            .context("Choose a ZIP, RAR, 7z or .lsmod file of up to 512 MB.")?;
        let path = dir.join(format!("{stem}.{extension}"));
        let agent = download_agent();
        let mut url = file.url.clone();
        for _ in 0..REDIRECTS {
            ensure!(
                gamebanana::allowed(&url, true),
                "GameBanana redirected the download outside its file service."
            );
            let mut reply = agent
                .get(url.as_str())
                .call()
                .context("GameBanana download failed")?;
            if let Some(next) = next_hop(
                &url,
                reply.status().as_u16(),
                reply
                    .headers()
                    .get("location")
                    .and_then(|l| l.to_str().ok()),
            )? {
                url = next;
                continue;
            }
            let mut body = Counted(reply.body_mut().with_config().reader().take(file.size + 1));
            let mut out = File::create_new(&path)?;
            let _progress = Progress::start(file.size);
            let written = io::copy(&mut body, &mut out)?;
            ensure!(
                written == file.size,
                "The download size differs from the GameBanana listing."
            );
            return Ok(path);
        }
        bail!("GameBanana redirected the download too many times.")
    }
}

/// Redirects a download may follow before it gives up.
const REDIRECTS: usize = 4;

/// Where a download's reply sends it next: `Some` URL for a redirect (checked against GameBanana's file hosts before it
/// is followed), `None` when this reply is the file itself, an error for anything else.
fn next_hop(url: &Url, status: u16, location: Option<&str>) -> Result<Option<Url>> {
    if (300..400).contains(&status) {
        let location = location.context("The download redirect has no location.")?;
        let next = url.join(location)?;
        ensure!(
            gamebanana::allowed(&next, true),
            "GameBanana redirected the download outside its file service."
        );
        return Ok(Some(next));
    }
    ensure!(
        status == 200,
        "GameBanana could not serve that file (HTTP {status})."
    );
    Ok(None)
}

fn is_https(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

// The download under way: bytes so far of its total (no total: none, or it is being unpacked).
static PROGRESS_DONE: AtomicU64 = AtomicU64::new(0);
static PROGRESS_TOTAL: AtomicU64 = AtomicU64::new(0);

/// A download being counted: its total is taken away when it ends, however it ends.
struct Progress;

impl Progress {
    fn start(total: u64) -> Self {
        PROGRESS_DONE.store(0, Ordering::Relaxed);
        PROGRESS_TOTAL.store(total, Ordering::Relaxed);
        Self
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        PROGRESS_TOTAL.store(0, Ordering::Relaxed);
    }
}

/// How far the download has come, 0 to 1, or -1 when none is under way.
pub(super) fn download_fraction() -> f32 {
    let total = PROGRESS_TOTAL.load(Ordering::Relaxed);
    if total == 0 {
        return -1.0;
    }
    (PROGRESS_DONE.load(Ordering::Relaxed) as f64 / total as f64).min(1.0) as f32
}

struct Counted<R>(R);

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(buf)?;
        PROGRESS_DONE.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// A native repository's icon is already downloaded to the builder's cache.
pub(super) fn cached_icon(path: &Path) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    let media = path.parent()?;
    if !path.is_absolute()
        || media.file_name()? != "media"
        || media.parent()?.file_name()? != "mods"
    {
        return None;
    }
    read_picture(path)
}

/// A picture of the cache's, small enough for a row (none: missing, too large, or not a picture).
pub(super) fn read_picture(path: &Path) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    const LIMIT: u64 = 4 << 20;
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > LIMIT {
        return None;
    }
    preview::decode(&bytes, (128, 128))
}

/// A file download's agent: no limit on the whole call (a large file on a slow line takes as long as it takes), but one
/// on connecting and on each read, so a stalled download still fails.
fn download_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .build()
        .into()
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .build()
        .into()
}

#[derive(Default)]
pub(super) struct Listing {
    mods: Vec<Entry>,
    has_next: bool,
}

struct Entry {
    id: u64,
    name: String,
    author: String,
    version: String,
    install: OnlineInstall,
    preview: Option<Url>,
}

#[derive(Clone)]
pub(super) struct Details {
    name: String,
    author: String,
    version: String,
    category: String,
    description: String,
    licence: String,
    files: Vec<Download>,
}

struct Selection {
    index: usize,
    id: u64,
    profile: Option<Details>,
}

impl Entry {
    /// What its Install button does, from its profile's files.
    fn set_files(&mut self, profile: &Details) {
        self.install = install_choice(
            profile
                .files
                .iter()
                .map(|file| (file.name.as_str(), file.size)),
        );
    }
}

#[derive(Clone)]
struct Download {
    url: Url,
    /// GameBanana's id of the file.
    id: u64,
    name: String,
    size: u64,
    description: Option<String>,
    version: Option<String>,
}

fn install_choice<'a>(mut files: impl Iterator<Item = (&'a str, u64)>) -> OnlineInstall {
    let Some((name, size)) = files.next() else {
        return OnlineInstall::None;
    };
    if files.next().is_some() {
        OnlineInstall::Multiple
    } else if archive_name(name, size).is_some() {
        OnlineInstall::Single
    } else {
        OnlineInstall::Unsupported
    }
}

fn file_rows(files: &[Download], filter: &str) -> Vec<OnlineFileRow> {
    let filter = filter.trim().to_lowercase();
    files
        .iter()
        .enumerate()
        .filter_map(|(index, file)| {
            let title = words::clean(&file.name);
            let description = file
                .description
                .as_deref()
                .map_or_else(String::new, words::clean);
            let version = file
                .version
                .as_deref()
                .map_or_else(String::new, words::clean);
            if ![&title, &description, &version]
                .iter()
                .any(|value| value.to_lowercase().contains(&filter))
            {
                return None;
            }
            let size = crate::storage::format_size(file.size);
            // (the short facts first, its note last: the line elides from the end)
            let detail = [&version, &size, &description]
                .into_iter()
                .filter(|part| !part.is_empty())
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(" · ");
            Some(OnlineFileRow {
                title: title.into(),
                detail: detail.into(),
                supported: archive_name(&file.name, file.size).is_some(),
                index: index as i32,
            })
        })
        .collect()
}

/// Turn the filename into a safe, portable basename for the private staging folder.
fn archive_name(name: &str, size: u64) -> Option<(String, &'static str)> {
    if size == 0 || size > pick::MOD_MAX || name.contains(['/', '\\', ':']) {
        return None;
    }
    let (stem, extension) = name.rsplit_once('.')?;
    let extension = match extension.to_ascii_lowercase().as_str() {
        "zip" => "zip",
        "rar" => "rar",
        "7z" => "7z",
        "lsmod" => "lsmod",
        _ => return None,
    };
    let stem = super::stable::slug(stem);
    let first = stem.split('.').next().unwrap_or(&stem);
    let reserved = matches!(first, "con" | "prn" | "aux" | "nul")
        || ["com", "lpt"].iter().any(|prefix| {
            first
                .strip_prefix(prefix)
                .is_some_and(|tail| tail.len() == 1 && tail.as_bytes()[0].is_ascii_digit())
        });
    Some((
        if reserved {
            format!("mod-{stem}")
        } else {
            stem
        },
        extension,
    ))
}

// Every catalog mod's profile fetched this session (choosing one again shows it at once), and the ones being fetched.
// (kept away from the screen's lock: a fetch ends while a job may hold it)
static PROFILES: Mutex<Vec<(u64, Details)>> = Mutex::new(Vec::new());
static FETCHING: Mutex<BTreeSet<u64>> = Mutex::new(BTreeSet::new());
/// Profiles whose fetch failed this session: not fetched again on their own (after every job, say), only when the
/// player chooses the mod again ([`retry_profile`]).
static FAILED: Mutex<BTreeSet<u64>> = Mutex::new(BTreeSet::new());
/// Profiles kept at most: past it the oldest choices are fetched again.
const PROFILES_KEPT: usize = 200;

/// Whether this session has read the profile of GameBanana mod `id` already.
pub(super) fn profile_known(id: u64) -> bool {
    known(id).is_some()
}

fn known(id: u64) -> Option<Details> {
    PROFILES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(kept, _)| *kept == id)
        .map(|(_, profile)| profile.clone())
}

fn remember(id: u64, profile: Details) {
    let mut kept = PROFILES.lock().unwrap_or_else(|e| e.into_inner());
    // (oldest first: a profile read again moves to the end)
    kept.retain(|(old, _)| *old != id);
    if kept.len() >= PROFILES_KEPT {
        kept.remove(0);
    }
    kept.push((id, profile));
}

/// The player chose mod `id` again: a fetch that failed before may be tried again.
pub(super) fn retry_profile(id: u64) {
    FAILED.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
}

/// Whether a fetch of this profile may start: none is under way already, and none failed since the player last chose
/// the mod.
pub(super) fn claim_profile(id: u64) -> bool {
    if FAILED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&id)
    {
        return false;
    }
    FETCHING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id)
}

/// A catalog mod's profile from the network, kept for [`Screen::sync_online_profile`] (claimed first with
/// [`claim_profile`]).
pub(super) fn fetch_profile(id: u64) -> Result<()> {
    let fetched = gamebanana::details(id);
    FETCHING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id);
    match fetched {
        Ok(profile) => {
            remember(id, profile);
            Ok(())
        }
        Err(error) => {
            FAILED.lock().unwrap_or_else(|e| e.into_inner()).insert(id);
            Err(error)
        }
    }
}

/// The results page after `page` of a search, read away from the screen's lock.
pub(super) fn fetch_page(query: &Query, page: u32) -> Result<Listing> {
    gamebanana::browse(query, page)
}

pub(super) struct Browser {
    query: Query,
    page: u32,
    listing: Option<Listing>,
    selection: Option<Selection>,
    filter: String,
    listing_previews: preview::Batch,
}

impl Browser {
    fn new() -> Self {
        Self {
            query: Query::default(),
            page: 1,
            listing: None,
            selection: None,
            filter: String::new(),
            listing_previews: preview::Batch::new([]),
        }
    }

    fn load(&mut self, query: Query) -> Result<()> {
        let listing = gamebanana::browse(&query, 1)?;
        self.listing_previews =
            preview::Batch::new(listing.mods.iter().map(|entry| entry.preview.clone()));
        self.listing = Some(listing);
        self.query = query;
        self.page = 1;
        self.clear_selection();
        Ok(())
    }

    /// A next page of results, added below the ones shown (the list scrolls on rather than paging).
    fn append(&mut self, page: u32, more: Listing) {
        self.listing_previews = self
            .listing_previews
            .extended(more.mods.iter().map(|entry| entry.preview.clone()));
        let listing = self.listing.get_or_insert_with(Listing::default);
        listing.mods.extend(more.mods);
        listing.has_next = more.has_next;
        self.page = page;
    }

    fn entry(&self, index: usize) -> Result<&Entry> {
        self.listing
            .as_ref()
            .and_then(|listing| listing.mods.get(index))
            .context("Choose a mod from the catalog first.")
    }

    /// The mod at `index` chosen, with its profile read again: its files can change after the catalog loads.
    fn refresh_selected(&mut self, index: usize) -> Result<()> {
        let entry = self
            .listing
            .as_mut()
            .and_then(|listing| listing.mods.get_mut(index))
            .context("Choose a mod from the catalog first.")?;
        let id = entry.id;
        let profile = gamebanana::details(id)?;
        remember(id, profile.clone());
        entry.set_files(&profile);
        if self
            .selection
            .as_ref()
            .is_none_or(|selection| selection.index != index)
        {
            self.filter.clear();
        }
        self.selection = Some(Selection {
            index,
            id,
            profile: Some(profile),
        });
        Ok(())
    }

    fn clear_selection(&mut self) {
        self.selection = None;
        self.filter.clear();
    }

    fn profile(&self) -> Option<&Details> {
        self.selection.as_ref()?.profile.as_ref()
    }

    /// Where `file`, one of the chosen mod's, comes from, and the mod's picture when the list has it already.
    fn origin_of(&self, file: &Download) -> Option<(Origin, Option<Pixels>)> {
        let selection = self.selection.as_ref()?;
        let entry = self.entry(selection.index).ok()?;
        let profile = selection.profile.as_ref()?;
        Some((
            origin(
                entry.id,
                profile,
                file,
                &entry.author,
                entry.preview.as_ref(),
            ),
            self.listing_previews.decoded(selection.index),
        ))
    }
}

type Pixels = slint::SharedPixelBuffer<slint::Rgba8Pixel>;

/// What the launcher keeps of a GameBanana mod installed from `file` (`author`: the listing's, when its profile names
/// none).
fn origin(
    id: u64,
    profile: &Details,
    file: &Download,
    author: &str,
    preview: Option<&Url>,
) -> Origin {
    Origin {
        gamebanana: id,
        url: gamebanana::page_url(id),
        name: profile.name.clone(),
        author: if profile.author.is_empty() {
            author.to_owned()
        } else {
            profile.author.clone()
        },
        version: if profile.version.is_empty() {
            file.version
                .as_deref()
                .map(words::clean)
                .unwrap_or_default()
        } else {
            profile.version.clone()
        },
        description: profile.description.clone(),
        file: words::clean(&file.name),
        file_id: file.id,
        preview: preview.map(Url::to_string).unwrap_or_default(),
    }
}

/// A GameBanana mod's picture kept for its installed mod: the list's, else fetched again (none: it shows its initials).
pub(super) fn keep_picture(root: &Path, origin: &Origin, picture: Option<&Pixels>) {
    let fetched;
    let picture = match picture {
        Some(picture) => picture,
        None => {
            let Some(pixels) = Url::parse(&origin.preview)
                .ok()
                .and_then(|url| preview::picture(&url))
            else {
                return;
            };
            fetched = pixels;
            &fetched
        }
    };
    if let Err(error) = super::origin::save_picture(root, origin.gamebanana, picture) {
        eprintln!("could not keep a GameBanana picture: {error:#}");
    }
}

impl Screen {
    /// GameBanana's results are a search's, so the sort picker offers a search's orders.
    pub(super) fn sort_searching(&self) -> bool {
        !self.query.trim().is_empty()
    }

    /// The sort picker's option `index` chosen: GameBanana's results read again in that order. The repositories'
    /// mods, their pages and the selection stay as they are.
    pub(super) fn sort_online(&mut self, index: usize) -> Result<()> {
        ensure!(self.section == Section::Discover, "Open Add mods first.");
        self.sort = *Sort::options(self.sort_searching())
            .get(index)
            .context("Choose an order first.")?;
        self.load_online();
        Ok(())
    }

    pub(super) fn load_online(&mut self) {
        self.online_error.clear();
        self.online = None;
        if self.gamebanana_enabled
            && !self.basic
            && !matches!(self.catalog_source, CatalogSource::Repository(_))
        {
            let mut browser = Browser::new();
            self.sort = self.sort.fitted(self.sort_searching());
            let query = Query {
                text: self.query.trim().chars().take(150).collect(),
                sort: self.sort,
            };
            if let Err(error) = browser.load(query) {
                self.online_error = self.say(&error);
            }
            self.online = Some(browser);
        }
    }

    pub(super) fn online_action(&mut self, root: &Path, action: &str, entry: &str) -> Result<()> {
        let browser = self
            .online
            .as_mut()
            .context("Enable GameBanana in Manage repositories first.")?;
        match action {
            "online-install" | "online-download" => {
                let needs_tools = self.words.t(
                    "Choose a Longshot version with mod tools to install and uninstall downloads here.",
                );
                ensure!(!self.basic, "{needs_tools}");
                let index: usize = entry.parse()?;
                let file = if action == "online-install" {
                    // The file list can change after the catalog loads. Open the picker if it does.
                    browser.refresh_selected(index)?;
                    match browser.profile().map(|detail| detail.files.as_slice()) {
                        Some([file]) if archive_name(&file.name, file.size).is_some() => file,
                        _ => return Ok(()),
                    }
                } else {
                    browser
                        .profile()
                        .and_then(|detail| detail.files.get(index))
                        .context("Choose a file from this mod first.")?
                }
                .clone();
                let (origin, picture) = browser
                    .origin_of(&file)
                    .context("Choose a mod from the catalog first.")?;
                self.review_gamebanana(root, &file, origin, picture)?;
                // The importer can fall back to basic mode during review, where Uninstall is unavailable.
                if self.basic {
                    self.review = None;
                    bail!(needs_tools);
                }
                Ok(())
            }
            _ => bail!("Unknown mod catalog action."),
        }
    }

    /// A GameBanana file downloaded and reviewed as any download is; its confirm remembers `origin`. Over the mods this
    /// profile has from the same GameBanana mod it is an update: they are replaced.
    fn review_gamebanana(
        &mut self,
        root: &Path,
        file: &Download,
        origin: Origin,
        picture: Option<Pixels>,
    ) -> Result<()> {
        let replacing = self.installed_from(origin.gamebanana);
        let was = self
            .origins
            .values()
            .find(|o| o.gamebanana == origin.gamebanana)
            .map(|o| o.version.clone())
            .unwrap_or_default();
        let download = super::mod_import_stage(root)?;
        let path = file.save(download.path())?;
        self.review_online_download(root, path, download, &replacing)?;
        let w = self.words.clone();
        if let Some(review) = &mut self.review {
            if review
                .ids
                .iter()
                .any(|id| replacing.iter().any(|(own, _)| own == id))
            {
                review.title = w.f("Update {0}?", &[&origin.name]);
                review.go = w.t("Update");
                if !was.is_empty() && !origin.version.is_empty() {
                    review.subtitle = words::clean(&format!(
                        "{} → {}",
                        shown_version(&was),
                        shown_version(&origin.version)
                    ));
                }
            }
            review.origin = Some(Pending { origin, picture });
        }
        Ok(())
    }

    /// An installed mod's GameBanana mod read again, and its file downloaded for the same review as an update from Add
    /// mods (its one file, else the one of the same name that was installed).
    pub(super) fn update_from_gamebanana(&mut self, root: &Path, id: &str) -> Result<()> {
        let needs_tools = self
            .words
            .t("Choose a Longshot version with mod tools to install and uninstall downloads here.");
        ensure!(!self.basic, "{needs_tools}");
        let was = self
            .origins
            .get(id)
            .cloned()
            .context("This mod did not come from GameBanana.")?;
        let profile = gamebanana::details(was.gamebanana)?;
        remember(was.gamebanana, profile.clone());
        let supported: Vec<&Download> = profile
            .files
            .iter()
            .filter(|file| archive_name(&file.name, file.size).is_some())
            .collect();
        let file = match supported.as_slice() {
            [one] => *one,
            _ => supported
                .iter()
                .copied()
                .find(|file| words::clean(&file.name) == was.file)
                .with_context(|| {
                    self.words.t(
                        "GameBanana lists more than one file for this mod: choose the one to install in Add mods.",
                    )
                })?,
        }
        .clone();
        let preview = Url::parse(&was.preview).ok();
        let origin = origin(
            was.gamebanana,
            &profile,
            &file,
            &was.author,
            preview.as_ref(),
        );
        let picture = self.origin_pictures.get(&was.gamebanana).cloned();
        self.review_gamebanana(root, &file, origin, picture)?;
        if self.basic {
            self.review = None;
            bail!(needs_tools);
        }
        Ok(())
    }

    /// This profile's mods that came from GameBanana mod `gamebanana` and are still installed: their ids and names.
    pub(super) fn installed_from(&self, gamebanana: u64) -> Vec<(String, String)> {
        self.origins
            .iter()
            .filter(|(_, origin)| origin.gamebanana == gamebanana)
            .filter_map(|(id, _)| {
                let row = self.profile_mods.iter().find(|m| m["id"] == id.as_str())?;
                Some((id.clone(), shown_name(row).to_owned()))
            })
            .collect()
    }

    /// The version GameBanana lists now for a mod installed from it, when it is not the one installed.
    pub(super) fn gamebanana_update(&self, origin: &Origin) -> Option<String> {
        let listed = known(origin.gamebanana)
            .map(|profile| profile.version)
            .or_else(|| {
                let listing = self.online.as_ref()?.listing.as_ref()?;
                let entry = listing.mods.iter().find(|e| e.id == origin.gamebanana)?;
                Some(entry.version.clone())
            })
            .filter(|version| !version.is_empty())?;
        (listed != origin.version).then_some(listed)
    }

    /// The GameBanana mod the selected installed mod came from, to read again for its update (only while GameBanana is
    /// on, and once a session).
    pub(super) fn gamebanana_to_check(&self) -> Option<u64> {
        if !self.gamebanana_enabled || self.basic || self.section != Section::Installed {
            return None;
        }
        let id = self.origin_of(self.selected())?.gamebanana;
        (!profile_known(id)).then_some(id)
    }

    /// Chooses a catalog mod at once, without waiting on the network. Gives back its id when its profile is still to
    /// fetch: the caller fetches it away from the screen's lock ([`fetch_profile`]), then calls
    /// [`Screen::sync_online_profile`].
    pub(super) fn online_select_now(&mut self, index: usize) -> Option<u64> {
        let browser = self.online.as_mut()?;
        let id = browser.entry(index).ok()?.id;
        if browser
            .selection
            .as_ref()
            .is_some_and(|selection| selection.index == index && selection.profile.is_some())
        {
            return None;
        }
        if browser
            .selection
            .as_ref()
            .is_none_or(|selection| selection.index != index)
        {
            browser.filter.clear();
        }
        // (an earlier failure is not this choice's)
        self.online_error.clear();
        browser.selection = Some(Selection {
            index,
            id,
            profile: None,
        });
        self.sync_online_profile();
        let missing = self.online.as_ref().and_then(Browser::profile).is_none();
        missing.then_some(id)
    }

    /// The chosen catalog mod's profile, once [`fetch_profile`] has it: shown, and its row's Install set from it.
    pub(super) fn sync_online_profile(&mut self) {
        let Some(browser) = self.online.as_mut() else {
            return;
        };
        let Some(selection) = browser
            .selection
            .as_mut()
            .filter(|selection| selection.profile.is_none())
        else {
            return;
        };
        let Some(profile) = known(selection.id) else {
            return;
        };
        if let Some(entry) = browser
            .listing
            .as_mut()
            .and_then(|listing| listing.mods.get_mut(selection.index))
            .filter(|entry| entry.id == selection.id)
        {
            entry.set_files(&profile);
        }
        selection.profile = Some(profile);
    }

    /// A profile fetch that failed: said when its mod is still the one chosen (choosing it again tries again).
    pub(super) fn online_profile_failed(&mut self, id: u64, error: &anyhow::Error) {
        let chosen = self
            .online
            .as_ref()
            .and_then(|browser| browser.selection.as_ref())
            .is_some_and(|selection| selection.id == id && selection.profile.is_none());
        if chosen {
            self.online_error = self.say(error);
        }
    }

    /// The search and page that come next in GameBanana's results, when there are more.
    pub(super) fn online_next_page(&self) -> Option<(Query, u32)> {
        let browser = self.online.as_ref()?;
        let more = browser.listing.as_ref()?.has_next;
        more.then(|| (browser.query.clone(), browser.page.saturating_add(1)))
    }

    /// A page read by [`fetch_page`]: added below the results it follows, or its failure said. Whether it failed.
    pub(super) fn online_page_read(
        &mut self,
        query: &Query,
        page: u32,
        read: Result<Listing>,
    ) -> bool {
        let Some(browser) = self
            .online
            .as_mut()
            .filter(|browser| browser.query == *query && browser.page.saturating_add(1) == page)
        else {
            // (another search took the list meanwhile)
            return false;
        };
        match read {
            Ok(more) => {
                browser.append(page, more);
                false
            }
            Err(error) => {
                self.online_error = self.say(&error);
                true
            }
        }
    }

    pub(super) fn clear_online_selection(&mut self) {
        if let Some(browser) = &mut self.online {
            browser.clear_selection();
        }
    }

    pub(super) fn filter_online(&mut self, ui: &MainWindow, query: &str) {
        if let Some(browser) = &mut self.online {
            browser.filter = query.to_owned();
            Self::paint_online_files(&ui.global::<Mods>(), browser);
        }
    }

    fn paint_online_files(mods: &Mods<'_>, browser: &Browser) {
        let files = browser.profile().map_or(&[][..], |profile| &profile.files);
        mods.set_online_file_count(files.len() as i32);
        mods.set_online_files(ModelRc::from(file_rows(files, &browser.filter).as_slice()));
    }

    pub(super) fn paint_online(&self, ui: &MainWindow) {
        let mods = ui.global::<Mods>();
        mods.set_gamebanana_enabled(self.gamebanana_enabled);
        let Some(browser) = &self.online else {
            mods.set_online_visible(false);
            mods.set_online_selected_index(-1);
            mods.set_online_loaded(false);
            mods.set_online_file_count(0);
            mods.set_online_files(ModelRc::default());
            mods.set_online_next(false);
            mods.set_online_rows(ModelRc::default());
            mods.set_online_preview_batch(0);
            mods.set_online_previews(ModelRc::default());
            return;
        };
        // (GameBanana's results carry no category: a category chosen for the repositories' mods hides them, rather
        // than showing them unfiltered under it)
        mods.set_online_visible(self.category == 0);
        mods.set_online_error(self.online_error.as_str().into());
        mods.set_online_selected_index(
            browser
                .selection
                .as_ref()
                .map_or(-1, |selection| selection.index as i32),
        );
        mods.set_online_loaded(browser.profile().is_some());
        mods.set_online_filter_text(browser.filter.as_str().into());
        Self::paint_online_files(&mods, browser);
        mods.set_online_next(
            browser
                .listing
                .as_ref()
                .is_some_and(|listing| listing.has_next),
        );
        browser.listing_previews.paint(ui);
        let rows = self.online_rows(browser);
        // Keep the focused card and its highlight when a profile or its downloads finish loading.
        use slint::Model as _;
        if !mods.get_online_rows().iter().eq(rows.iter().cloned()) {
            mods.set_online_rows(ModelRc::from(rows.as_slice()));
        }
    }

    /// GameBanana's results as the list's rows: one installed in this profile says so, and offers its update.
    fn online_rows(&self, browser: &Browser) -> Vec<OnlineModRow> {
        browser
            .listing
            .iter()
            .flat_map(|listing| &listing.mods)
            .map(|entry| {
                // (written as the repositories' are: v1.2)
                let version = shown_version(&entry.version);
                // (installed in this profile: said, and its Install is an Update when GameBanana has a newer one)
                let installed = self
                    .origins
                    .iter()
                    .find(|(id, origin)| {
                        origin.gamebanana == entry.id
                            && self.profile_mods.iter().any(|m| m["id"] == id.as_str())
                    })
                    .map(|(_, origin)| origin);
                let update = installed
                    .and_then(|origin| self.gamebanana_update(origin))
                    .map_or_else(String::new, |v| shown_version(&v));
                OnlineModRow {
                    item: ModRow {
                        name: entry.name.as_str().into(),
                        initials: initials(&entry.name).into(),
                        tone: (entry.id % 5) as i32,
                        browser_url: gamebanana::page_url(entry.id).into(),
                        meta: ["GameBanana", entry.author.as_str(), version.as_str()]
                            .into_iter()
                            .filter(|text| !text.is_empty())
                            .collect::<Vec<_>>()
                            .join(" · ")
                            .into(),
                        badge: if entry.install == OnlineInstall::Unsupported {
                            self.words.t("Not supported").into()
                        } else if installed.is_some() && update.is_empty() {
                            self.words.t("Installed").into()
                        } else {
                            SharedString::default()
                        },
                        installed: installed.is_some(),
                        update: update.into(),
                        ..Default::default()
                    },
                    install: entry.install,
                }
            })
            .collect::<Vec<_>>()
    }

    pub(super) fn paint_online_selection(&self, ui: &MainWindow) {
        if self.section != Section::Discover {
            return;
        }
        let Some(browser) = &self.online else { return };
        let Some(selection) = &browser.selection else {
            return;
        };
        let Ok(entry) = browser.entry(selection.index) else {
            return;
        };
        let profile = selection.profile.as_ref();
        let mods = ui.global::<Mods>();
        mods.set_index(-1);
        mods.set_selected_name(profile.map_or(entry.name.as_str(), |p| &p.name).into());
        mods.set_selected_byline(
            byline(
                &self.words,
                profile
                    .map(|p| &p.author)
                    .filter(|author| !author.is_empty())
                    .map_or(entry.author.as_str(), String::as_str),
                profile.map_or(entry.version.as_str(), |p| &p.version),
                "",
            )
            .into(),
        );
        let tags = profile
            .map(|p| &p.category)
            .filter(|category| !category.is_empty())
            .map(|category| SharedString::from(category.as_str()))
            .into_iter()
            .collect::<Vec<_>>();
        mods.set_selected_tags(ModelRc::from(tags.as_slice()));
        let mut parts = Vec::new();
        if let Some(description) = profile
            .map(|p| &p.description)
            .filter(|text| !text.is_empty())
        {
            parts.push(Part::document(self.words.t("ABOUT"), description));
        }
        parts.push(Part::new(
            self.words.t("FROM"),
            "text",
            vec!["GameBanana".into()],
        ));
        if let Some(licence) = profile.map(|p| &p.licence).filter(|text| !text.is_empty()) {
            parts.push(Part::document(self.words.t("LICENCE"), licence));
        }
        mods.set_selected_parts(parts_model(&parts));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_and_file_requests_stay_on_the_provider() {
        let check = |url, files| gamebanana::allowed(&Url::parse(url).unwrap(), files);
        assert!(check("https://gamebanana.com/dl/1", true));
        assert!(check("https://files.gamebanana.com/mods/a.zip", true));
        assert!(check("https://filecache37.gamebanana.com/mods/a.zip", true));
        assert!(!check("https://files.gamebanana.com/mods/a.zip", false));
        assert!(!check(
            "https://filecache37.gamebanana.com/mods/a.zip",
            false
        ));
        assert!(!check("https://filecache.gamebanana.com/mods/a.zip", true));
        assert!(!check(
            "https://filecache37.gamebanana.com.example/mods/a.zip",
            true
        ));
        assert!(!check(
            "https://filecache37.other.gamebanana.com/mods/a.zip",
            true
        ));
        assert!(!check("http://gamebanana.com/dl/1", true));
        assert!(!check("https://gamebanana.com:444/dl/1", true));
        assert!(!check("https://gamebanana.com.example/dl/1", true));
        assert!(!check("https://example@gamebanana.com/dl/1", true));
        assert_eq!(
            gamebanana::page_url(746375),
            "https://gamebanana.com/mods/746375"
        );
    }

    #[test]
    fn downloads_follow_only_redirects_to_the_file_service() -> Result<()> {
        let start = Url::parse("https://gamebanana.com/dl/1")?;
        let hop = |status, location| next_hop(&start, status, location);
        assert_eq!(hop(200, None)?, None);
        assert_eq!(
            hop(302, Some("https://files.gamebanana.com/mods/a.zip"))?,
            Some(Url::parse("https://files.gamebanana.com/mods/a.zip")?)
        );
        // (a relative location stays on the same host)
        assert_eq!(
            hop(301, Some("/dl/2"))?,
            Some(Url::parse("https://gamebanana.com/dl/2")?)
        );
        assert!(hop(302, None).is_err());
        assert!(hop(302, Some("https://example.com/a.zip")).is_err());
        assert!(hop(307, Some("http://files.gamebanana.com/a.zip")).is_err());
        assert!(hop(302, Some("https://files.gamebanana.com:8443/a.zip")).is_err());
        assert!(hop(302, Some("//evil.example/a.zip")).is_err());
        assert!(hop(404, None).is_err());
        assert!(hop(206, None).is_err());
        Ok(())
    }

    #[test]
    fn only_supported_archives_get_safe_staging_names() {
        assert_eq!(archive_name("Skin.ZIP", 1), Some(("skin".into(), "zip")));
        assert_eq!(
            archive_name("COM1.zip", 1),
            Some(("mod-com1".into(), "zip"))
        );
        assert_eq!(archive_name("../a.zip", 1), None);
        assert_eq!(archive_name("a.zip.exe", 1), None);
        assert_eq!(archive_name("a.RAR", 1), Some(("a".into(), "rar")));
        assert_eq!(archive_name("a.7Z", 1), Some(("a".into(), "7z")));
        assert_eq!(archive_name("a.zip", pick::MOD_MAX + 1), None);
        assert_eq!(
            archive_name("CON.skin.zip", 1),
            Some(("mod-con.skin".into(), "zip"))
        );
    }

    #[test]
    fn filtering_files_keeps_the_chosen_downloads_original_index() -> Result<()> {
        let files = [
            Download {
                url: Url::parse("https://gamebanana.com/dl/3")?,
                id: 3,
                name: "one.tar".into(),
                size: 4096,
                description: Some("For Xbox".into()),
                version: None,
            },
            Download {
                url: Url::parse("https://gamebanana.com/dl/9")?,
                id: 9,
                name: "two.zip".into(),
                size: 2048,
                description: Some("For PlayStation".into()),
                version: Some("1.1".into()),
            },
        ];
        let rows = file_rows(&files, "");
        assert_eq!(rows.len(), 2);
        assert!(!rows[0].supported && rows[1].supported);
        let filtered = file_rows(&files, "playstation");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].detail, "1.1 · 2.0 KiB · For PlayStation");
        assert_eq!(files[filtered[0].index as usize].url.path(), "/dl/9");
        Ok(())
    }

    #[test]
    fn gamebanana_is_opt_in_and_disabling_it_keeps_other_sources() -> Result<()> {
        let home = tempfile::tempdir()?;
        crate::players::initialize(home.path())?;
        crate::home::write_json(
            &home.path().join(crate::home::SETTINGS_FILE),
            &serde_json::json!({"format": 2}),
        )?;
        let mut screen = Screen {
            section: super::super::Section::Sources,
            identity: Some((crate::players::current_dir(home.path())?, PathBuf::new())),
            source_names: vec![(
                super::super::actions::LONGSHOT_MODS.to_owned(),
                "Longshot mods".to_owned(),
            )],
            ..Default::default()
        };
        assert_eq!(screen.catalog_sources().len(), 2);
        screen.act(home.path(), "gamebanana-enable", "", None)?;
        assert_eq!(screen.catalog_sources()[2].1, "GameBanana");
        assert_eq!(
            crate::home::settings(home.path())?["gameBananaEnabled"],
            true
        );
        screen.act(home.path(), "gamebanana-disable", "", None)?;
        assert_eq!(screen.catalog_sources()[1].1, "Longshot Mods");
        assert_eq!(screen.catalog_sources().len(), 2);
        assert_eq!(
            crate::home::settings(home.path())?["gameBananaEnabled"],
            false
        );
        Ok(())
    }

    #[test]
    fn a_gamebanana_mod_installed_here_says_so_and_offers_its_update() {
        let entry = |version: &str| Entry {
            id: 990_001,
            name: "L3 Sprint Toggle".into(),
            author: "Someone".into(),
            version: version.into(),
            install: OnlineInstall::Single,
            preview: None,
        };
        let mut browser = Browser::new();
        browser.listing = Some(Listing {
            mods: vec![entry("1.0")],
            has_next: false,
        });
        let mut screen = Screen {
            section: Section::Discover,
            origins: [(
                "local/l3-sprint-toggle".to_owned(),
                Origin {
                    gamebanana: 990_001,
                    version: "1.0".into(),
                    ..Default::default()
                },
            )]
            .into(),
            ..Default::default()
        };
        // (its mod is no longer in the profile: Install again)
        let row = &screen.online_rows(&browser)[0];
        assert!(!row.item.installed && row.item.badge.is_empty());
        screen.profile_mods = vec![serde_json::json!({"id": "local/l3-sprint-toggle"})];
        let row = &screen.online_rows(&browser)[0];
        assert!(row.item.installed && row.item.update.is_empty());
        assert_eq!(row.item.badge, "Installed");
        assert_eq!(row.item.meta, "GameBanana · Someone · v1.0");
        // (GameBanana lists a newer one: Update)
        browser.listing.as_mut().unwrap().mods[0] = entry("1.1");
        screen.online = Some(browser);
        let browser = screen.online.as_ref().unwrap();
        let row = &screen.online_rows(browser)[0];
        assert!(row.item.installed && row.item.badge.is_empty());
        assert_eq!(row.item.update, "v1.1");
        let origin = &screen.origins["local/l3-sprint-toggle"];
        assert_eq!(screen.gamebanana_update(origin).as_deref(), Some("1.1"));
    }

    #[test]
    fn a_page_read_for_an_older_search_or_page_is_dropped() {
        let entry = |id| Entry {
            id,
            name: format!("Mod {id}"),
            author: String::new(),
            version: String::new(),
            install: OnlineInstall::Unknown,
            preview: None,
        };
        let page = |ids: &[u64]| Listing {
            mods: ids.iter().copied().map(entry).collect(),
            has_next: true,
        };
        let mut browser = Browser::new();
        browser.query = "sprint".into();
        browser.listing = Some(page(&[1, 2]));
        let mut screen = Screen {
            online: Some(browser),
            ..Default::default()
        };
        let ids = |screen: &Screen| -> Vec<u64> {
            let listing = screen.online.as_ref().unwrap().listing.as_ref().unwrap();
            listing.mods.iter().map(|e| e.id).collect()
        };
        let (sprint, other) = (Query::from("sprint"), Query::from("other"));
        let resorted = Query {
            sort: Sort::Newest,
            ..sprint.clone()
        };
        // (another search or sort took the list meanwhile, or the page is not the next one)
        assert!(!screen.online_page_read(&other, 2, Ok(page(&[9]))));
        assert!(!screen.online_page_read(&resorted, 2, Ok(page(&[9]))));
        assert!(!screen.online_page_read(&sprint, 3, Ok(page(&[9]))));
        assert!(!screen.online_page_read(&sprint, 1, Ok(page(&[9]))));
        assert_eq!(ids(&screen), [1, 2]);
        assert!(screen.online_error.is_empty());
        // (a stale failure is not said either)
        assert!(!screen.online_page_read(&other, 2, Err(anyhow::anyhow!("offline"))));
        assert!(screen.online_error.is_empty());
        // the next page of the same search is added below, and the one after it may follow
        assert!(!screen.online_page_read(&sprint, 2, Ok(page(&[3]))));
        assert_eq!(ids(&screen), [1, 2, 3]);
        assert_eq!(screen.online_next_page(), Some((sprint.clone(), 3)));
        // (the same page arriving twice is not added twice)
        assert!(!screen.online_page_read(&sprint, 2, Ok(page(&[3]))));
        assert_eq!(ids(&screen), [1, 2, 3]);
        assert!(screen.online_page_read(&sprint, 3, Err(anyhow::anyhow!("offline"))));
        assert!(!screen.online_error.is_empty());
    }

    #[test]
    fn catalog_downloads_require_the_launchers_uninstall_tools() -> Result<()> {
        let home = tempfile::tempdir()?;
        let mut screen = Screen {
            basic: true,
            online: Some(Browser::new()),
            ..Default::default()
        };
        let error = screen
            .online_action(home.path(), "online-download", "0")
            .unwrap_err();
        assert!(error.to_string().contains("install and uninstall"));
        Ok(())
    }

    #[test]
    fn an_installed_mod_that_did_not_load_can_be_uninstalled() -> Result<()> {
        let home = tempfile::tempdir()?;
        crate::players::initialize(home.path())?;
        let mut screen = Screen {
            identity: Some((crate::players::current_dir(home.path())?, PathBuf::new())),
            rows: vec![serde_json::json!({
                "id": "a/old", "state": "not-loaded", "kind": "manual", "in_profile": true
            })],
            ..Default::default()
        };
        screen.act(home.path(), "remove", "", None)?;
        assert_eq!(
            screen.review.context("Expected an uninstall review")?.args,
            super::super::builder::args(&["remove", "a/old"])
        );
        Ok(())
    }

    #[test]
    fn a_download_is_staged_until_review_and_removed_on_cancel() -> Result<()> {
        let home = tempfile::tempdir()?;
        crate::players::initialize(home.path())?;
        let profile = crate::players::current_dir(home.path())?;
        let mut screen = Screen {
            identity: Some((profile.clone(), PathBuf::new())),
            basic: true,
            ..Default::default()
        };

        let stage = tempfile::tempdir_in(home.path())?;
        let path = stage.path().join("other.zip");
        zip(
            &path,
            "atmosphere/contents/0100000000010000/romfs/file",
            b"file",
        )?;
        let error = screen
            .review_online_download(home.path(), path.clone(), stage, &[])
            .unwrap_err();
        assert!(error.to_string().contains("another game"));
        assert!(screen.review.is_none() && !path.exists());

        let stage = tempfile::tempdir_in(home.path())?;
        let path = stage.path().join("matching.zip");
        zip(
            &path,
            "atmosphere/contents/0400486024DEC000/romfs/file",
            b"file",
        )?;
        screen.review_online_download(home.path(), path.clone(), stage, &[])?;
        assert!(screen.review.is_some() && path.exists() && !profile.join("mods").exists());
        screen.act(home.path(), "cancel", "", None)?;
        assert!(screen.review.is_none() && !path.exists() && !profile.join("mods").exists());
        Ok(())
    }

    fn zip(path: &Path, name: &str, bytes: &[u8]) -> Result<()> {
        use std::io::Write as _;
        let mut file = zip::ZipWriter::new(File::create(path)?);
        file.start_file(name, zip::write::SimpleFileOptions::default())?;
        file.write_all(bytes)?;
        file.finish()?;
        Ok(())
    }
}
