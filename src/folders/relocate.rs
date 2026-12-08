//! Move this whole launcher between its two forms. An installed launcher keeps its program and
//! its folders in this account's standard places; a portable one keeps them in a folder of the
//! player's choice: the program beside a `Longshot` folder that holds its data and cache.
//!
//! The move is a transaction in three parts:
//!
//! 1. [`Relocation::apply`] copies everything into private stages beside its destinations, checks
//!    the copies, records what each original looked like, and publishes. A journal in this
//!    launcher's folder lists everything it created, so a failure, a cancel or a crash removes
//!    exactly that ([`recover`] at the next start) and nothing else.
//! 2. The commit: the new folder's marker and receipt are in place, and a handoff record in this
//!    launcher's folder names the new copy. From then on Cancel is refused, and this launcher and
//!    its game shortcuts start the new copy instead ([`moved_to`]).
//! 3. The new copy's first start ([`finish`]) checks the handoff matches its receipt, waits for
//!    this launcher to close, and removes each original only if it is unchanged since it was
//!    copied. Anything it cannot remove yet stays in the receipt for the next start.
use super::{Entry, overlap, tree};
use crate::{game, home, players, storage};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    ffi::OsString,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// In the new launcher's folder: the originals it removes, and what each looked like when copied.
const RECEIPT: &str = "moved-from.json";
/// In the old launcher's folder, from the commit: where the launcher went.
const HANDOFF: &str = "moved-to.json";
/// In the old launcher's folder, during the move: everything it created, to undo.
const JOURNAL: &str = "relocating.json";
/// The prefix of every stage and temporary file a move makes.
const STAGE: &str = ".longshot-relocate-";
/// The fingerprint of an original removed however it changed: the old launcher's own log.
const ANY: &str = "any";
/// A version folder's ownership marker, which the move writes again for the copy.
const OWNER: &str = ".longshot-launcher-owner";
/// In a launcher's folder: held shared by a game shortcut's start while it prepares and plays,
/// and exclusively by a move's commit and its cleanup, so neither pulls files from under the other.
const LAUNCH: &str = ".launch.lock";

/// This account's own record of each move, outside both launcher folders. What a launcher folder
/// says about a move (its journal, handoff or receipt) counts only when this record agrees, so a
/// portable folder from someone else can neither remove files nor name a program to start.
fn record_path(token: &str) -> Result<PathBuf> {
    ensure!(
        token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid launcher move record."
    );
    Ok(home::system_data_folder()?
        .join("longshot-moves")
        .join(format!("{token}.json")))
}

/// The account's record of the move a launcher folder's file names, if it is that folder's move.
/// `side` is "old" for the folder moved from, "new" for the one moved to.
fn record_for(file: &Path, side: &str, folder: &Path) -> Option<(PathBuf, Value)> {
    let token = home::read_json(file).ok()?["token"].as_str()?.to_owned();
    let path = record_path(&token).ok()?;
    let record = home::read_json(&path).ok()?;
    let folder = tree::absolute(folder).ok()?;
    (record["format"] == 1
        && record["token"] == token.as_str()
        && record[side].as_str().map(Path::new) == Some(folder.as_path()))
    .then_some((path, record))
}

/// A launch lease on a launcher folder, or none while another holds it the other way.
fn launch_lease(folder: &Path, mode: crate::fsx::LockMode) -> Result<Option<home::FileLease>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(folder.join(LAUNCH))?;
    match home::FileLease::try_acquire(file, mode) {
        Ok(lease) => Ok(Some(lease)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

/// Left in the launcher's folder by an uninstall once the player has confirmed it, while it still holds the launch
/// lease: a shortcut that waited on the lease then leaves instead of opening the program as it is deleted. Recent
/// only, so a reinstall's shortcuts start again.
const UNINSTALLING: &str = ".uninstalling";
const UNINSTALL_WINDOW: Duration = Duration::from_secs(120);

/// Replaces the directory entry, never writing through a link someone left there.
pub(crate) fn mark_uninstalling(root: &Path) -> Result<()> {
    crate::fsx::atomic_write(&root.join(UNINSTALLING), None, false, |_| Ok(()))
}

/// Whether this launcher is being uninstalled, or just was: a recent mark that is a file of its own.
pub(crate) fn uninstalling(root: &Path) -> bool {
    fs::symlink_metadata(root.join(UNINSTALLING)).is_ok_and(|meta| {
        meta.file_type().is_file()
            && meta
                .modified()
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < UNINSTALL_WINDOW))
    })
}

/// Held while nothing may start from a game shortcut: none if one is preparing or playing now.
pub(crate) fn exclusive_launch(root: &Path) -> Result<Option<home::FileLease>> {
    launch_lease(root, crate::fsx::LockMode::Exclusive)
}

/// For a game shortcut's start: held while it prepares and plays. It waits while a move of this
/// launcher commits; once one has, [`moved_to`] names the copy to start instead.
pub(crate) fn launching(root: &Path) -> Result<Option<home::FileLease>> {
    if !players::is_dir(root) {
        return Ok(None);
    }
    loop {
        if let Some(lease) = launch_lease(root, crate::fsx::LockMode::Shared)? {
            return Ok(Some(lease));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Files of the launcher's folder that belong to the running process, or that name the old places.
const LEFT_BEHIND: &[&str] = &[
    "launcher.lock",
    "launcher.show",
    "launcher.show.claimed",
    ".version-library.lock",
    "version-locations",
    RECEIPT,
    HANDOFF,
    JOURNAL,
    LAUNCH,
    super::MOVE_RECEIPT,
    home::SETTINGS_FILE,
];

/// Folders of the launcher's folder that move through their own entries, and only what this
/// launcher owns of them.
const OWN_ENTRIES: &[&str] = &[
    "profiles",
    "mods",
    "versions",
    "work",
    "nfc",
    "save-backups",
    "builder-data",
    "recovered-settings",
    "ngx",
    "sandbox",
];

/// The game's own folders (Windows), which an installed launcher keeps in `%LOCALAPPDATA%\Longshot`
/// and a portable one in its data folder: DLSS 5 files and the sandbox's record.
const GAME_FOLDERS: &[&str] = &["ngx", "sandbox"];

/// The stable launcher's files, in the folder an installed launcher shares with it: copied, and
/// kept for a player who goes back to it.
const STABLE: &[&str] = &["settings.json", "settings-v2.json", "builds.json", "user"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    /// Into a folder the player chooses.
    Portable,
    /// Into this account's standard places.
    Installed,
}

/// Cancelling, until the move commits: after that, it goes on to its restart.
#[derive(Default)]
pub(crate) struct Cancel {
    flag: AtomicBool,
    committed: Mutex<bool>,
}

impl Cancel {
    /// Ask the move to stop and undo itself. False once it has committed.
    pub(crate) fn cancel(&self) -> bool {
        let committed = self.committed.lock().unwrap_or_else(|e| e.into_inner());
        if *committed {
            return false;
        }
        self.flag.store(true, Ordering::Release);
        true
    }

    fn commit(&self) -> Result<()> {
        let mut committed = self.committed.lock().unwrap_or_else(|e| e.into_inner());
        tree::running(&self.flag)?;
        *committed = true;
        Ok(())
    }
}

/// Where one form of the launcher keeps each of its things, in one spelling: the file system's
/// own (`tree::absolute`), so that containment checks compare like with like.
#[derive(Clone, Debug)]
struct Layout {
    /// The launcher's folder as the launcher opens it: its instance lock is named after this.
    lock: PathBuf,
    control: PathBuf,
    data: PathBuf,
    cache: PathBuf,
    backups: PathBuf,
    nfc: Option<PathBuf>,
    builder_data: PathBuf,
    /// The folder each of the game's own folders ([`GAME_FOLDERS`], in that order) is in: only on
    /// Windows. A portable launcher's DLSS 5 files are beside its settings
    /// (`dlss5::portable_folder`), its sandbox record in the data folder it names to the game.
    game: Option<[PathBuf; 2]>,
    program: PathBuf,
}

impl Layout {
    fn current(root: &Path) -> Result<Self> {
        let settings = home::settings(root)?;
        let program =
            home::portable_executable().context("The launcher's own file was not found.")?;
        let control = tree::absolute(root)?;
        let data = tree::absolute(&home::data_folder(root, &settings))?;
        let game = if !cfg!(windows) {
            None
        } else if home::is_portable(root) {
            Some([control.clone(), data.clone()])
        } else {
            let shared = tree::absolute(&home::system_data_folder()?.join("Longshot"))?;
            Some([shared.clone(), shared])
        };
        Ok(Self {
            lock: root.to_owned(),
            data,
            cache: tree::absolute(&home::work(root, &settings))?,
            backups: tree::absolute(&players::backup_root(root)?)?,
            nfc: match home::variable("LONGSHOT_NFC_DIR") {
                Some(_) => None,
                None => Some(tree::absolute(&players::nfc_folder(root)?)?),
            },
            builder_data: tree::absolute(&home::builder_data(root))?,
            program: tree::absolute(&program)?,
            game,
            control,
        })
    }

    fn portable(folder: &Path, program: &std::ffi::OsStr) -> Self {
        let container = folder.join("Longshot");
        let data = container.join("data");
        Self {
            lock: data.clone(),
            control: data.clone(),
            cache: container.join("cache"),
            backups: data.join("save-backups"),
            nfc: Some(data.join("nfc")),
            builder_data: data.join("builder-data"),
            game: cfg!(windows).then(|| [data.clone(), data.clone()]),
            program: folder.join(program),
            data,
        }
    }

    fn installed() -> Result<Self> {
        let installed = home::Installed::locate()?;
        let shared = home::system_data_folder()?.join(if cfg!(windows) {
            "Longshot"
        } else {
            "longshot"
        });
        Ok(Self {
            lock: installed.control.clone(),
            builder_data: tree::absolute(&installed.data.join("builder-data"))?,
            backups: tree::absolute(&shared.join("save-backups"))?,
            nfc: Some(tree::absolute(&shared.join("nfc"))?),
            game: if cfg!(windows) {
                let shared = tree::absolute(&shared)?;
                Some([shared.clone(), shared])
            } else {
                None
            },
            control: tree::absolute(&installed.control)?,
            data: tree::absolute(&installed.data)?,
            cache: tree::absolute(&installed.cache)?,
            program: tree::absolute(&crate::update::installed_program()?)?,
        })
    }
}

/// Which way this launcher can move, if any.
pub(crate) fn available(root: &Path) -> Option<Target> {
    if crate::update::externally_managed() || home::variable("LONGSHOT_LAUNCHER_HOME").is_some() {
        return None;
    }
    if home::is_portable(root) {
        return Some(Target::Installed);
    }
    home::Installed::locate()
        .is_ok_and(|installed| installed.control == root)
        .then_some(Target::Portable)
}

/// Whether links can be made in `folder`: the mod store and the builder's cache need them, and
/// FAT32 and exFAT drives cannot hold them.
fn links_work(folder: &Path) -> Result<bool> {
    let probe = tempfile::Builder::new()
        .prefix(STAGE)
        .tempdir_in(folder)
        .context("The launcher cannot write to this folder.")?;
    let target = probe.path().join("target");
    let link = probe.path().join("link");
    fs::create_dir(&target)?;
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(&target, &link).is_ok();
    #[cfg(windows)]
    let made = junction::create(&target, &link).is_ok();
    Ok(made)
}

pub(crate) struct Relocation {
    root: PathBuf,
    target: Target,
    from: Layout,
    to: Layout,
    entries: Vec<Entry>,
    /// Single files of the launcher's folder, with where each goes.
    files: Vec<(PathBuf, PathBuf)>,
    /// Originals the stable launcher still uses: copied, not removed.
    kept: HashSet<PathBuf>,
    /// The game's own folders that stay where they are: the new place already has one.
    left: Vec<PathBuf>,
    /// Files the new place already has, identical: not copied, and removed as the originals are.
    duplicates: Vec<(PathBuf, PathBuf)>,
    token: String,
}

impl Relocation {
    /// Plan the move to `folder` (portable) or to this account's standard places (installed).
    pub(crate) fn prepare(root: &Path, target: Target, folder: Option<&Path>) -> Result<Self> {
        ensure!(
            available(root) == Some(target),
            "This launcher cannot be moved this way."
        );
        for name in [HANDOFF, JOURNAL, super::MOVE_RECEIPT, RECEIPT] {
            ensure!(
                !tree::exists(&root.join(name))?,
                "Restart the launcher to finish its previous move first."
            );
        }
        let from = Layout::current(root)?;
        ensure!(
            players::is_file(&from.program),
            "The launcher's own file was not found."
        );
        let to = match target {
            Target::Portable => {
                let folder = folder.context("Choose a folder.")?;
                ensure!(players::is_dir(folder), "Choose a regular folder.");
                let folder = tree::absolute(folder)?;
                let name = from
                    .program
                    .file_name()
                    .context("The launcher's own file was not found.")?;
                let to = Layout::portable(&folder, name);
                let container = folder.join("Longshot");
                ensure!(
                    !home::reserved(&crate::fsx::plain(&container)),
                    "This folder is kept for the installed launcher. Choose another folder."
                );
                ensure!(
                    !tree::exists(&container)?,
                    "This folder already has a Longshot folder. Choose another folder."
                );
                ensure!(
                    !tree::exists(&to.program)?,
                    "This folder already has a file named {}. Choose another folder.",
                    name.to_string_lossy()
                );
                // The markers of earlier portable layouts would win over the new one.
                let mut old_home = to.program.clone().into_os_string();
                old_home.push(".home");
                ensure!(
                    !tree::exists(Path::new(&old_home))?
                        && !(cfg!(windows) && tree::exists(&folder.join("portable"))?),
                    "This folder holds an older portable launcher. Choose another folder."
                );
                for own in [&from.control, &from.data, &from.cache] {
                    ensure!(
                        !overlap(&container, own),
                        "Choose a folder outside the launcher's data and cache."
                    );
                }
                ensure!(
                    links_work(&folder)?,
                    "This drive cannot hold the folder links the launcher uses for mods (FAT32 and exFAT drives cannot). Choose a folder on an NTFS drive on Windows, or ext4, Btrfs or similar on Linux."
                );
                to
            }
            Target::Installed => {
                let to = Layout::installed()?;
                ensure!(
                    !tree::exists(&to.program)?,
                    "A launcher is already installed at {}. Uninstall it first, or keep this copy portable.",
                    home::display(&to.program)
                );
                for name in [home::SETTINGS_FILE, HANDOFF, JOURNAL, RECEIPT] {
                    ensure!(
                        !tree::exists(&to.control.join(name))?,
                        "An installed launcher is already in {}. Uninstall it first, or keep this copy portable.",
                        home::display(&to.control)
                    );
                }
                to
            }
        };
        let mut plan = Self {
            root: root.to_owned(),
            target,
            from,
            to,
            entries: Vec::new(),
            files: Vec::new(),
            kept: HashSet::new(),
            left: Vec::new(),
            duplicates: Vec::new(),
            token: token(),
        };
        plan.collect()?;
        plan.check()?;
        Ok(plan)
    }

    /// Where the launcher goes: the chosen folder, or the installed program.
    pub(crate) fn destination(&self) -> PathBuf {
        let path = match self.target {
            Target::Portable => self.to.program.parent().unwrap_or(&self.to.program),
            Target::Installed => &self.to.program,
        };
        crate::fsx::plain(path).into_owned()
    }

    /// The program to start once this launcher has closed, and what to start it with.
    pub(crate) fn restart(&self) -> (PathBuf, Vec<OsString>) {
        let args = match self.target {
            // It registers itself: its Start menu or applications-menu entry and uninstall entry.
            Target::Installed => vec!["--install".into()],
            Target::Portable => Vec::new(),
        };
        (crate::fsx::plain(&self.to.program).into_owned(), args)
    }

    fn container(&self) -> Option<PathBuf> {
        (self.target == Target::Portable)
            .then(|| self.to.control.parent().map(Path::to_owned))
            .flatten()
    }

    fn add(&mut self, old: &Path, new: PathBuf, version: bool) -> Result<()> {
        if !tree::exists(old)? {
            return Ok(());
        }
        ensure!(
            players::is_dir(old),
            "{} is linked or is not a folder.",
            home::display(old)
        );
        let old = tree::absolute(old)?;
        if self.entries.iter().any(|entry| overlap(&entry.old, &old)) {
            return Ok(());
        }
        self.entries.push(Entry { old, new, version });
        Ok(())
    }

    /// Everything to move, with where it goes.
    fn collect(&mut self) -> Result<()> {
        let (from, to) = (self.from.clone(), self.to.clone());
        let mut versions = game::managed_folders(&self.root)?;
        versions.sort();
        let library = to.data.join("versions");
        let mut names = HashSet::new();
        for version in versions {
            let name = version
                .file_name()
                .context("Invalid version folder.")?
                .to_string_lossy()
                .into_owned();
            let mut new = library.join(&name);
            for suffix in 2.. {
                if names.insert(new.clone()) {
                    break;
                }
                new = library.join(format!("{name}.instance-{suffix}"));
            }
            self.add(&version, new, true)?;
        }
        let mut pairs = vec![
            (from.data.join("profiles"), to.data.join("profiles")),
            (from.data.join("mods"), to.data.join("mods")),
            (
                from.data.join("recovered-settings"),
                to.data.join("recovered-settings"),
            ),
            (from.builder_data.clone(), to.builder_data.clone()),
            (from.backups.clone(), to.backups.clone()),
            (
                from.cache.join("longshot-builder"),
                to.cache.join("longshot-builder"),
            ),
        ];
        if home::variable("LONGSHOT_SHADER_STORE").is_none() {
            pairs.push((
                from.cache.join("shader-store"),
                to.cache.join("shader-store"),
            ));
        }
        if let (Some(old), Some(new)) = (&from.nfc, &to.nfc) {
            pairs.push((old.clone(), new.clone()));
        }
        for (old, new) in pairs {
            self.add(&old, new, false)?;
        }
        if let (Some(olds), Some(news)) = (&from.game, &to.game) {
            for ((name, old), new) in GAME_FOLDERS.iter().zip(olds).zip(news) {
                let (old, new) = (old.join(name), new.join(name));
                // Never over the game's files already there: they stay where they are.
                if tree::exists(&old)? && tree::exists(&new)? {
                    self.left.push(old);
                } else {
                    self.add(&old, new, false)?;
                }
            }
        }
        // The rest of the launcher's own folder: its logs, version list and the like.
        let shared = self.target == Target::Portable;
        for item in fs::read_dir(&from.control)? {
            let item = item?;
            let name = item.file_name();
            let Some(text) = name.to_str() else { continue };
            if LEFT_BEHIND.contains(&text) || OWN_ENTRIES.contains(&text) || text.starts_with(STAGE)
            {
                continue;
            }
            let path = from.control.join(&name);
            if self.entries.iter().any(|entry| overlap(&entry.old, &path)) {
                continue;
            }
            let new = to.control.join(&name);
            let stable = STABLE.contains(&text);
            // An installed launcher's folder can already hold the stable launcher's own copy. A
            // portable copy's identical one is only a duplicate: it goes, the other stays.
            if stable && tree::exists(&new)? {
                if !shared
                    && players::is_file(&path)
                    && players::is_file(&new)
                    && crate::fsx::same_file_contents(&path, &new, || Ok(()))?
                {
                    self.duplicates.push((path, new));
                }
                continue;
            }
            if stable && shared {
                self.kept.insert(path.clone());
            }
            let kind = item.file_type()?;
            if kind.is_file() {
                self.files.push((path, new));
            } else if kind.is_dir() {
                self.add(&path, new, false)?;
            }
        }
        Ok(())
    }

    fn check(&self) -> Result<()> {
        let protected: Vec<_> = storage::protected_paths(&self.root)?
            .iter()
            .filter_map(|path| tree::absolute(path).ok())
            .collect();
        let container = self.container();
        let sources = self
            .entries
            .iter()
            .map(|e| (&e.old, &e.new))
            .chain(self.files.iter().map(|(old, new)| (old, new)));
        for (old, new) in sources {
            ensure!(
                !tree::exists(new)?,
                "{} already exists. Move it away first.",
                home::display(new)
            );
            for entry in &self.entries {
                ensure!(
                    !overlap(old, &entry.new),
                    "Choose a folder outside the launcher's data and cache."
                );
            }
            if let Some(container) = &container {
                ensure!(
                    !overlap(old, container),
                    "Choose a folder outside the launcher's data and cache."
                );
            }
            for path in &protected {
                ensure!(
                    !path.starts_with(old),
                    "The game files at {} must stay where they are. Choose them again from another folder first.",
                    home::display(path)
                );
            }
        }
        Ok(())
    }

    /// Copy, check and publish everything, then commit. `progress` hears the bytes copied and the
    /// total. Nothing is removed here: the new launcher does it once this one has closed.
    pub(crate) fn apply(&self, cancel: &Cancel, mut progress: impl FnMut(u64, u64)) -> Result<()> {
        tree::running(&cancel.flag)?;
        let _lease = game::move_lease(&self.root)?;
        for name in [HANDOFF, JOURNAL, super::MOVE_RECEIPT] {
            ensure!(
                !tree::exists(&self.root.join(name))?,
                "Restart the launcher to finish its previous move first."
            );
        }
        // No game shortcut is starting from this launcher's files; any that starts now waits,
        // and after the commit starts the new copy instead.
        let _launch = launch_lease(&self.from.control, crate::fsx::LockMode::Exclusive)?
            .context("A game is starting from a shortcut. Try again once it is running.")?;
        let sources: Vec<_> = self.sources().collect();
        idle(&sources)?;
        let mut total = fs::metadata(&self.from.program)?.len();
        for source in &sources {
            total += size(source, &cancel.flag)?;
        }
        let mut journal = Journal::start(self)?;
        let result = self.transact(cancel, total, &mut progress, &mut journal);
        match result {
            // Committed: the account's record says so, and the new copy removes the rest.
            Ok(()) => {
                journal.close();
                Ok(())
            }
            Err(error) => {
                journal.roll_back();
                Err(error)
            }
        }
    }

    fn sources(&self) -> impl Iterator<Item = &Path> {
        self.entries
            .iter()
            .map(|e| e.old.as_path())
            .chain(self.files.iter().map(|(old, _)| old.as_path()))
    }

    fn transact(
        &self,
        cancel: &Cancel,
        total: u64,
        progress: &mut dyn FnMut(u64, u64),
        journal: &mut Journal,
    ) -> Result<()> {
        let flag = &cancel.flag;
        // An installed destination is reserved: no other launcher can open it while it fills.
        let _reserved = match self.target {
            Target::Installed => {
                if !tree::exists(&self.to.control)? {
                    journal.make_parents(&self.to.control)?;
                    journal.create(&self.to.control, true, || fs::create_dir(&self.to.control))?;
                }
                let held = home::lock_instance(&self.to.lock)?.with_context(|| {
                    format!(
                        "Another launcher is using {}. Close it first.",
                        home::display(&self.to.control)
                    )
                })?;
                for name in [home::SETTINGS_FILE, HANDOFF, JOURNAL, RECEIPT] {
                    ensure!(
                        !tree::exists(&self.to.control.join(name))?,
                        "An installed launcher is already in {}.",
                        home::display(&self.to.control)
                    );
                }
                ensure!(
                    !tree::exists(&self.to.program)?,
                    "A launcher is already installed at {}.",
                    home::display(&self.to.program)
                );
                Some(held)
            }
            Target::Portable => None,
        };
        let container = self.container();
        if let Some(container) = &container {
            journal.create(container, true, || fs::create_dir(container))?;
        }
        let before = self.fingerprints(flag)?;

        // Copy into private stages, all kept until the end so hard links between them hold.
        let counted = std::cell::Cell::new(0);
        progress(0, total);
        let mut heard = |bytes| {
            counted.set(counted.get() + bytes);
            progress(counted.get().min(total), total);
        };
        let mut copies = tree::Copies::new(&mut heard);
        let mut staged = Vec::new();
        for (index, Entry { old, new, .. }) in self.entries.iter().enumerate() {
            let parent = new.parent().context("Invalid destination folder.")?;
            let stage = parent.join(format!("{STAGE}{}-{index}", self.token));
            journal.make_parents(&stage)?;
            journal.create(&stage, true, || fs::create_dir(&stage))?;
            let copy = stage.join("copy");
            tree::copy(old, &copy, new, &self.entries, flag, &mut copies)
                .with_context(|| format!("Could not copy {}.", home::display(old)))?;
            staged.push(copy);
        }
        // The builder locks stay held until the copies are checked.
        let _locks = std::mem::take(&mut copies.locks);
        drop(copies);
        let mut heard = |bytes| {
            counted.set(counted.get() + bytes);
            progress(counted.get().min(total), total);
        };
        let mut staged_files = Vec::new();
        for (index, (old, new)) in self.files.iter().enumerate() {
            let temp = stage_beside(new, &format!("{}-file-{index}", self.token))?;
            journal.make_parents(&temp)?;
            journal.create(&temp, true, || copy_file(old, &temp, flag, &mut heard))?;
            staged_files.push(temp);
        }
        let program = stage_beside(&self.to.program, &format!("{}-program", self.token))?;
        journal.make_parents(&program)?;
        journal.create(&program, true, || {
            copy_file(&self.from.program, &program, flag, &mut heard)
        })?;

        // Check the copies, then that nothing changed while they were made.
        let logs = self.from.control.join("logs");
        for (Entry { old, new, .. }, copy) in self.entries.iter().zip(&staged) {
            // This launcher is still writing its log.
            ensure!(
                *old == logs || tree::same(old, copy, old, new, &self.entries, false, flag)?,
                "Files changed while they were copied. Nothing was moved."
            );
        }
        for ((old, _), copy) in self.files.iter().zip(&staged_files) {
            ensure!(
                crate::fsx::same_file_contents(old, copy, || tree::running(flag))?,
                "Files changed while they were copied. Nothing was moved."
            );
        }
        let after = self.fingerprints(flag)?;
        ensure!(
            before == after,
            "Files changed while they were copied. Nothing was moved."
        );
        // What each verified copy looks like, taken while still staged: the cleanup removes an
        // original only while its copy is still this.
        let verified = self.verified(&staged, &staged_files, flag)?;
        idle(&self.sources().collect::<Vec<_>>())?;
        tree::running(flag)?;

        // Publish under the final names; nothing already there is ever replaced.
        for (Entry { new, .. }, copy) in self.entries.iter().zip(&staged) {
            journal.create(new, true, || crate::fsx::rename_new(copy, new))?;
            if let Some(stage) = copy.parent() {
                let _ = fs::remove_dir(stage);
            }
        }
        for ((_, new), temp) in self.files.iter().zip(&staged_files) {
            journal.create(new, true, || crate::fsx::rename_new(temp, new))?;
        }
        let locations = self.to.control.join("version-locations");
        if !tree::exists(&locations)? {
            journal.create(&locations, true, || fs::create_dir(&locations))?;
        }
        for entry in self.entries.iter().filter(|e| e.version) {
            // A version outside the default library, or renamed in it, needs its own record.
            if !game::owned_folder(&self.to.control, &entry.new) {
                game::record_moved_version(&self.to.control, &entry.new)?;
            }
        }
        let settings = self.to.control.join(home::SETTINGS_FILE);
        let value = self.settings()?;
        journal.create(&settings, true, || write_new(&settings, &value))?;
        // The cleanup's instructions are in the account's record; the new folder only names it.
        journal.set_manifest(self.manifest(&after, &verified)?)?;
        let receipt = self.to.control.join(RECEIPT);
        let value = json!({"format": 3, "token": self.token});
        journal.create(&receipt, true, || write_new(&receipt, &value))?;
        journal.create(&self.to.program, true, || {
            crate::fsx::rename_new(&program, &self.to.program)
        })?;
        let (count, total) = (counted.get(), total);
        progress(count.max(total), total);

        // The commit. With its marker the folder is a portable launcher; with the account's record
        // committed, this launcher hands every start to the new copy.
        cancel.commit()?;
        if let Some(container) = &container {
            fs::File::create_new(container.join(".portable"))?.sync_all()?;
        }
        journal.commit()?;
        let (program, _) = self.restart();
        home::write_json(
            &self.from.control.join(HANDOFF),
            &json!({"format": 1, "token": self.token, "program": program}),
        )?;
        if self.target == Target::Installed {
            // The installed copy registers itself, which a portable copy's own menu entry would refuse.
            let _ = crate::update::forget_installation(&self.from.program);
        }
        Ok(())
    }

    /// What each original looks like now. This launcher's log changes as it runs: it is not
    /// compared, and is removed as it is.
    fn fingerprints(&self, flag: &AtomicBool) -> Result<Vec<String>> {
        let logs = self.from.control.join("logs");
        self.sources()
            .map(|path| {
                if path == logs {
                    Ok(ANY.into())
                } else {
                    fingerprint(path, flag)
                }
            })
            .collect()
    }

    /// What each verified copy looks like in its stage, in the order of [`Self::sources`]. A
    /// version's ownership marker is left out: the move writes it again once the copy is published.
    fn verified(
        &self,
        staged: &[PathBuf],
        staged_files: &[PathBuf],
        flag: &AtomicBool,
    ) -> Result<Vec<String>> {
        let logs = self.from.control.join("logs");
        let entries = self.entries.iter().zip(staged).map(|(entry, copy)| {
            if entry.old == logs {
                Ok(ANY.into())
            } else {
                fingerprint_copy(copy, entry.version, flag)
            }
        });
        let files = staged_files.iter().map(|copy| fingerprint(copy, flag));
        entries.chain(files).collect()
    }

    /// The new copy's settings: folders follow its layout again.
    fn settings(&self) -> Result<Value> {
        let mut settings = home::settings(&self.root)?;
        let object = settings.as_object_mut().context("Invalid settings.")?;
        for key in [
            "dataFolder",
            "work",
            "buildsFolder",
            "earlierWork",
            "moveParents",
            "portableHome",
        ] {
            object.remove(key);
        }
        match self.target {
            Target::Portable => {
                object.insert(
                    "portableHome".into(),
                    json!(crate::fsx::plain(&self.to.control)),
                );
            }
            Target::Installed => {
                let key = if cfg!(windows) {
                    "windowsFolderDefaults"
                } else {
                    "linuxFolderDefaults"
                };
                object.insert(key.into(), json!(1));
            }
        }
        Ok(settings)
    }

    /// What the cleanup removes, and what each original and copy looked like.
    fn manifest(&self, prints: &[String], verified: &[String]) -> Result<Value> {
        let mut prints = prints.iter().zip(verified);
        let mut moved = Vec::new();
        for (old, new, version) in self
            .entries
            .iter()
            .map(|e| (&e.old, &e.new, e.version))
            .chain(self.files.iter().map(|(old, new)| (old, new, false)))
        {
            let (print, copy) = prints.next().context("Invalid launcher move record.")?;
            if !self.kept.contains(old) {
                moved.push(json!({"old": old, "new": new, "print": print, "copy": copy,
                                  "version": version}));
            }
        }
        for (old, new) in &self.duplicates {
            let flag = AtomicBool::new(false);
            let (print, copy) = (fingerprint(old, &flag)?, fingerprint(new, &flag)?);
            moved.push(json!({"old": old, "new": new, "print": print, "copy": copy}));
        }
        Ok(json!({
            "lock": self.from.lock,
            "control": self.from.control,
            "cache": self.from.cache,
            "program": self.from.program,
            "installed": self.target == Target::Portable,
            "moved": moved,
            "left": self.left,
        }))
    }
}

/// No game or builder uses these.
fn idle(paths: &[&Path]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    players::ensure_paths_idle(paths)
}

fn token() -> String {
    use std::hash::{BuildHasher, RandomState};
    let now = std::time::SystemTime::now();
    format!(
        "{:016x}{:016x}",
        RandomState::new().hash_one(now),
        RandomState::new().hash_one(std::process::id())
    )
}

fn stage_beside(path: &Path, name: &str) -> Result<PathBuf> {
    let parent = path.parent().context("Invalid destination folder.")?;
    Ok(parent.join(format!("{STAGE}{name}")))
}

/// Write JSON to a name nothing has yet.
fn write_new(path: &Path, value: &Value) -> io::Result<()> {
    let mut file = fs::File::create_new(path)?;
    serde_json::to_writer_pretty(&mut file, value)?;
    file.write_all(b"\n")?;
    file.sync_all()
}

/// Copy one file to a name nothing has yet, stopping when cancelled.
fn copy_file(
    from: &Path,
    to: &Path,
    flag: &AtomicBool,
    heard: &mut dyn FnMut(u64),
) -> io::Result<()> {
    let mut source = fs::File::open(from)?;
    let mut target = fs::File::create_new(to)?;
    let mut buffer = vec![0; 1 << 20];
    loop {
        if flag.load(Ordering::Acquire) {
            return Err(io::Error::other("Folder change cancelled."));
        }
        let read = source.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        target.write_all(&buffer[..read])?;
        heard(read as u64);
    }
    target.set_permissions(fs::metadata(from)?.permissions())?;
    target.set_modified(fs::metadata(from)?.modified()?)?;
    target.sync_all()
}

fn size(path: &Path, cancelled: &AtomicBool) -> Result<u64> {
    tree::running(cancelled)?;
    let meta = fs::symlink_metadata(path)?;
    if storage::is_link(&meta) {
        return Ok(0);
    }
    if !meta.is_dir() {
        return Ok(meta.len());
    }
    let mut total = 0;
    for entry in fs::read_dir(path)? {
        total += size(&entry?.path(), cancelled)?;
    }
    Ok(total)
}

/// What a file or folder looks like: every name below it, with each file's size and time and
/// each link's target. An original whose fingerprint is unchanged since it was copied is the
/// copy's original; one that changed has something the copy lacks.
fn fingerprint(path: &Path, flag: &AtomicBool) -> Result<String> {
    fingerprint_of(path, false, flag)
}

/// A copy's fingerprint. For a version, without the ownership marker the move writes again.
fn fingerprint_copy(path: &Path, version: bool, flag: &AtomicBool) -> Result<String> {
    fingerprint_of(path, version, flag)
}

fn fingerprint_of(path: &Path, skip_owner: bool, flag: &AtomicBool) -> Result<String> {
    let mut hash = Sha256::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        tree::running(flag)?;
        // (joining an empty path would add a separator, which a file refuses)
        let full = if relative.as_os_str().is_empty() {
            path.to_owned()
        } else {
            path.join(&relative)
        };
        let meta = fs::symlink_metadata(&full)?;
        hash.update(relative.as_os_str().as_encoded_bytes());
        hash.update([0]);
        if storage::is_link(&meta) {
            hash.update(b"link");
            hash.update(fs::read_link(&full)?.as_os_str().as_encoded_bytes());
        } else if meta.is_dir() {
            hash.update(b"dir");
            let mut names: Vec<_> = fs::read_dir(&full)?
                .map(|entry| entry.map(|e| e.file_name()))
                .collect::<io::Result<_>>()?;
            if skip_owner && relative.as_os_str().is_empty() {
                names.retain(|name| name != OWNER);
            }
            names.sort();
            pending.extend(names.into_iter().rev().map(|name| relative.join(name)));
        } else {
            let modified = meta
                .modified()?
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            hash.update(b"file");
            hash.update(meta.len().to_le_bytes());
            hash.update(modified.as_nanos().to_le_bytes());
        }
        hash.update([0]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// Everything a move made, written down in the account's record before it is made, so that a
/// failure, a cancel or a crash removes exactly that. The launcher folder only holds a marker
/// naming the record.
struct Journal {
    marker: PathBuf,
    record: PathBuf,
    value: Value,
}

impl Journal {
    fn start(plan: &Relocation) -> Result<Self> {
        let record = record_path(&plan.token)?;
        fs::create_dir_all(record.parent().context("Invalid launcher move record.")?)?;
        let (program, args) = plan.restart();
        let value = json!({
            "format": 1,
            "token": plan.token,
            "old": plan.from.control,
            "new": plan.to.control,
            "program": program,
            "args": args.iter().map(|a| a.to_string_lossy()).collect::<Vec<_>>(),
            "made": [],
            "committed": false,
        });
        write_new(&record, &value)?;
        let marker = plan.from.control.join(JOURNAL);
        if let Err(error) = write_new(&marker, &json!({"format": 1, "token": plan.token})) {
            let _ = fs::remove_file(&record);
            return Err(error.into());
        }
        Ok(Self {
            marker,
            record,
            value,
        })
    }

    fn save(&self) -> Result<()> {
        home::write_json(&self.record, &self.value)
    }

    /// Make `path`, recorded first: `whole` for what is the move's own throughout, otherwise a
    /// folder the move only made room with, removed again only while empty. A path that was there
    /// already is not this move's.
    fn create(
        &mut self,
        path: &Path,
        whole: bool,
        make: impl FnOnce() -> io::Result<()>,
    ) -> Result<()> {
        let made = self.value["made"]
            .as_array_mut()
            .context("Invalid launcher move record.")?;
        made.push(json!({"path": path, "whole": whole}));
        self.save()?;
        if let Err(error) = make() {
            if error.kind() == io::ErrorKind::AlreadyExists
                && let Some(made) = self.value["made"].as_array_mut()
            {
                made.pop();
                self.save()?;
            }
            return Err(error)
                .with_context(|| format!("Could not create {}.", home::display(path)));
        }
        Ok(())
    }

    /// Every folder above `path` that is not there yet.
    fn make_parents(&mut self, path: &Path) -> Result<()> {
        let mut missing = Vec::new();
        let mut parent = path.parent();
        while let Some(folder) = parent {
            if tree::exists(folder)? {
                break;
            }
            missing.push(folder.to_owned());
            parent = folder.parent();
        }
        for folder in missing.into_iter().rev() {
            self.create(&folder, false, || fs::create_dir(&folder))?;
        }
        Ok(())
    }

    /// What the cleanup is to do, kept in the record rather than in the new launcher's folder.
    fn set_manifest(&mut self, manifest: Value) -> Result<()> {
        self.value["manifest"] = manifest;
        self.save()
    }

    fn commit(&mut self) -> Result<()> {
        self.value["committed"] = json!(true);
        self.save()
    }

    fn roll_back(&self) {
        remove_made(&self.value);
        let _ = fs::remove_file(&self.marker);
        let _ = fs::remove_file(&self.record);
    }

    fn close(&self) {
        let _ = fs::remove_file(&self.marker);
    }
}

/// Remove what a move's record lists as made, last first.
fn remove_made(record: &Value) {
    for item in record["made"].as_array().into_iter().flatten().rev() {
        let Some(path) = item["path"].as_str().map(Path::new) else {
            continue;
        };
        if !path.is_absolute() {
            continue;
        }
        match fs::symlink_metadata(path) {
            Ok(_) if item["whole"] != true => {
                let _ = fs::remove_dir(path);
            }
            Ok(meta) if meta.is_dir() => {
                let _ = fs::remove_dir_all(path);
            }
            Ok(_) => {
                let _ = fs::remove_file(path);
            }
            Err(_) => {}
        }
    }
}

fn restart_of(record: &Value) -> Option<(PathBuf, Vec<OsString>)> {
    let program = PathBuf::from(record["program"].as_str()?);
    let args = record["args"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(OsString::from)
        .collect();
    program.is_absolute().then_some((program, args))
}

/// The copy this launcher moved itself to, when the account's record of that move says it
/// committed: start it instead of this one.
pub(crate) fn moved_to(root: &Path) -> Option<(PathBuf, Vec<OsString>)> {
    [HANDOFF, JOURNAL].iter().find_map(|name| {
        let (_, record) = record_for(&root.join(name), "old", root)?;
        (record["committed"] == true)
            .then(|| restart_of(&record))
            .flatten()
    })
}

/// At a start of this launcher: hand over to the copy a committed move made, or undo a move a
/// crash interrupted. A journal or handoff the account has no record of (one that came with a
/// copied folder) is not this launcher's move: it is set aside and nothing else happens.
pub(crate) fn recover(root: &Path) -> Result<Option<(PathBuf, Vec<OsString>)>> {
    if let Some(moved) = moved_to(root) {
        ensure!(
            players::is_file(&moved.0),
            "This launcher moved to {}, which is gone. Remove {} to use this one again.",
            home::display(&moved.0),
            home::display(&root.join(HANDOFF))
        );
        return Ok(Some(moved));
    }
    for name in [JOURNAL, HANDOFF] {
        let marker = root.join(name);
        if !tree::exists(&marker)? {
            continue;
        }
        if name == JOURNAL
            && let Some((record, value)) = record_for(&marker, "old", root)
        {
            remove_made(&value);
            fs::remove_file(&record)?;
        }
        fs::remove_file(&marker)?;
    }
    Ok(None)
}

/// The program a launcher folder was moved from, when the account's record vouches for it: the
/// installed copy's registration may take over that program's own menu entry (Linux).
#[cfg(not(windows))]
pub(crate) fn moved_from_program(control: &Path) -> Option<PathBuf> {
    let receipt = control.join(RECEIPT);
    let (_, record) = record_for(&receipt, "new", control)?;
    if record["committed"] != true {
        return None;
    }
    record["manifest"]["program"].as_str().map(PathBuf::from)
}

/// One original the cleanup removes, with what it and its copy looked like when the copy was made.
#[derive(Clone)]
struct Moved {
    old: PathBuf,
    new: PathBuf,
    print: String,
    copy: String,
    /// A version folder: its copy's ownership marker was written again, and is not compared.
    version: bool,
    /// Where the original is set aside before it is checked and removed: recorded before it is
    /// moved there, so a crash at any point leaves it findable.
    aside: Option<PathBuf>,
    /// The set-aside original was checked unchanged: its removal may have started.
    verified: bool,
}

impl Moved {
    fn read(item: &Value) -> Result<Self> {
        let path = |value: &Value| -> Result<PathBuf> {
            let path = PathBuf::from(value.as_str().context("Invalid launcher move record.")?);
            ensure!(path.is_absolute(), "Invalid launcher move record.");
            Ok(path)
        };
        Ok(Self {
            old: path(&item["old"])?,
            new: path(&item["new"])?,
            print: item["print"].as_str().unwrap_or_default().to_owned(),
            copy: item["copy"].as_str().unwrap_or_default().to_owned(),
            version: item["version"] == true,
            aside: match &item["aside"] {
                Value::Null => None,
                aside => Some(path(aside)?),
            },
            verified: item["verified"] == true,
        })
    }

    fn value(&self) -> Value {
        json!({"old": self.old, "new": self.new, "print": self.print, "copy": self.copy,
               "version": self.version, "aside": self.aside, "verified": self.verified})
    }

    /// Its copy is still what was verified.
    fn copy_unchanged(&self) -> Result<bool> {
        Ok(tree::exists(&self.new)?
            && (self.copy == ANY
                || fingerprint_copy(&self.new, self.version, &AtomicBool::new(false))
                    .is_ok_and(|now| now == self.copy)))
    }

    /// The original, wherever it is, is still what was copied.
    fn original_unchanged(&self, at: &Path) -> bool {
        self.print == ANY
            || fingerprint(at, &AtomicBool::new(false)).is_ok_and(|now| now == self.print)
    }
}

enum Retired {
    Removed,
    /// Kept, with why.
    Kept(String),
    /// Checked and set aside, but not yet all removed: the rest goes at the next start.
    Parked(PathBuf),
}

/// The `.longshot-previous-*` folder an original is set aside in.
fn holding(path: &Path) -> Option<&Path> {
    let parent = path.parent()?;
    parent
        .file_name()?
        .to_str()?
        .starts_with(".longshot-previous-")
        .then_some(parent)
}

/// How the cleanup removes a checked original. Tests stop it halfway.
type Remove<'a> = &'a dyn Fn(&Path) -> io::Result<()>;

fn remove_tree(path: &Path) -> io::Result<()> {
    if players::is_dir(path) {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Remove an original if it and its copy are both still what they were when the copy was made.
/// The original is moved aside first, so nothing can write to it between the check and the
/// removal; one that changed goes back where it was, and so does one whose copy changed. Each step
/// is saved to the record (`save`) before it is taken, so a crash or a removal stopped halfway
/// resumes from where it was.
fn retire_unchanged(
    item: &mut Moved,
    save: &mut dyn FnMut(&Moved) -> Result<()>,
    remove: Remove,
) -> Result<Retired> {
    let kept_copy = |item: &Moved, at: &Path| {
        Retired::Kept(format!(
            "{} was kept: its copy at {} is gone or changed",
            home::display(at),
            home::display(&item.new)
        ))
    };
    // Set aside at an earlier start.
    if let Some(aside) = item.aside.clone()
        && tree::exists(&aside)?
    {
        let hold = holding(&aside)
            .context("Invalid launcher move record.")?
            .to_owned();
        if !item.verified {
            // Not checked yet, so none of it was removed: checked now, and put back if it changed.
            if !item.original_unchanged(&aside) {
                crate::fsx::rename_new(&aside, &item.old).with_context(|| {
                    format!("The original was kept in {}.", home::display(&aside))
                })?;
                let _ = fs::remove_dir(&hold);
                return Ok(Retired::Kept(format!(
                    "{} changed after it was copied, so it was kept",
                    home::display(&item.old)
                )));
            }
            item.verified = true;
            save(item)?;
        }
        if !item.copy_unchanged()? {
            return Ok(kept_copy(item, &aside));
        }
        if remove(&aside).is_err() {
            return Ok(Retired::Parked(aside));
        }
        let _ = fs::remove_dir(&hold);
        return Ok(Retired::Removed);
    }
    let old = item.old.clone();
    if !tree::exists(&old)? {
        return Ok(Retired::Removed);
    }
    if !item.copy_unchanged()? {
        return Ok(kept_copy(item, &old));
    }
    let parent = old.parent().context("Missing source folder.")?;
    let hold = tempfile::Builder::new()
        .prefix(".longshot-previous-")
        .tempdir_in(parent)?
        .keep();
    let aside = hold.join(old.file_name().context("Invalid source.")?);
    item.aside = Some(aside.clone());
    item.verified = false;
    save(item)?;
    if let Err(error) = crate::fsx::rename_new(&old, &aside) {
        let _ = fs::remove_dir(&hold);
        return Err(error.into());
    }
    if !item.original_unchanged(&aside) {
        crate::fsx::rename_new(&aside, &old)
            .with_context(|| format!("The original was kept in {}.", home::display(&aside)))?;
        let _ = fs::remove_dir(&hold);
        return Ok(Retired::Kept(format!(
            "{} changed after it was copied, so it was kept",
            home::display(&old)
        )));
    }
    item.verified = true;
    if let Err(error) = save(item) {
        // Not recorded as checked: it goes back, untouched, for the next start.
        crate::fsx::rename_new(&aside, &old)
            .with_context(|| format!("The original was kept in {}.", home::display(&aside)))?;
        let _ = fs::remove_dir(&hold);
        return Err(error);
    }
    if remove(&aside).is_err() {
        return Ok(Retired::Parked(aside));
    }
    let _ = fs::remove_dir(&hold);
    Ok(Retired::Removed)
}

/// At the moved launcher's start, before anything writes to its files: once the launcher it was
/// moved from has closed, remove the originals that are unchanged since they were copied, its
/// program and its registrations. What to remove and how far it got are this account's record of
/// the move; the new folder's receipt only names that record. Returns what to tell the player.
/// Whatever cannot be removed yet stays for the next start.
pub(crate) fn finish(root: &Path, wait: Duration) -> Result<Vec<String>> {
    finish_with(root, wait, &remove_tree)
}

fn finish_with(root: &Path, wait: Duration, remove: Remove) -> Result<Vec<String>> {
    let receipt_path = root.join(RECEIPT);
    if !players::is_file(&receipt_path) {
        return Ok(Vec::new());
    }
    // Only a move this account made and committed, to this very folder.
    let Some((record_file, mut record)) =
        record_for(&receipt_path, "new", root).filter(|(_, r)| r["committed"] == true)
    else {
        fs::remove_file(&receipt_path)?;
        bail!(
            "This launcher's record of a move is not one this account made. Nothing was removed."
        );
    };
    let manifest = record["manifest"].clone();
    let path = |value: &Value| -> Result<PathBuf> {
        let path = PathBuf::from(value.as_str().context("Invalid launcher move record.")?);
        ensure!(path.is_absolute(), "Invalid launcher move record.");
        Ok(path)
    };
    let lock = path(&manifest["lock"])?;
    let control = path(&manifest["control"])?;
    let cache = path(&manifest["cache"])?;
    let program = path(&manifest["program"])?;
    let installed = manifest["installed"] == true;
    ensure!(
        record["old"].as_str().map(Path::new) == Some(control.as_path()),
        "Invalid launcher move record."
    );
    let moved = manifest["moved"]
        .as_array()
        .context("Invalid launcher move record.")?
        .iter()
        .map(Moved::read)
        .collect::<Result<Vec<_>>>()?;

    // Never anything this launcher uses now.
    let here = tree::absolute(root)?;
    let settings = home::settings(root)?;
    let own = [
        here,
        tree::absolute(&home::data_folder(root, &settings))?,
        tree::absolute(&home::work(root, &settings))?,
    ];
    let current = home::portable_executable().and_then(|p| tree::absolute(&p).ok());
    for old in moved
        .iter()
        .flat_map(|m| std::iter::once(&m.old).chain(m.aside.as_ref()))
        .chain([&control, &program])
    {
        ensure!(
            own.iter().all(|path| !overlap(path, old)) && current.as_deref() != Some(old.as_path()),
            "The launcher move record names this launcher's own files."
        );
    }

    // The old launcher closes just before it starts this one: wait for its own lock, by the name
    // it took it, and hold it throughout.
    let mut held = None;
    let deadline = std::time::Instant::now() + wait;
    while held.is_none() && players::is_dir(&control) {
        held = home::lock_instance(&lock)?;
        if held.is_none() {
            ensure!(
                std::time::Instant::now() < deadline,
                "The launcher this one was moved from is still open. Its files are removed at the next start."
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    // No game shortcut is preparing or playing from the old files, and none can start to.
    let _launch = if players::is_dir(&control) {
        Some(
            launch_lease(&control, crate::fsx::LockMode::Exclusive)?.context(
                "A game started from a shortcut is using the old files. They are removed at the next start.",
            )?,
        )
    } else {
        None
    };
    let olds: Vec<_> = moved.iter().map(|m| m.old.as_path()).collect();
    idle(&olds).context("Its files are removed at the next start, once the game has closed.")?;

    let mut messages = Vec::new();
    let container = control.parent().map(Path::to_owned);
    // Only the launcher's own program goes: never one a developer ran from a build folder.
    let ours = if installed {
        let data = tree::absolute(&home::system_data_folder()?)?;
        program.starts_with(data)
            && program.file_name().is_some_and(|name| {
                name == "LongshotLauncher.exe" || name == "LongshotLauncher.AppImage"
            })
    } else {
        // Beside `Longshot/data`, or beside an earlier layout's `LongshotLauncher-data` or `<AppImage>.home`.
        let folder = program.parent();
        folder.is_some()
            && [
                container.as_deref(),
                container.as_deref().and_then(Path::parent),
            ]
            .contains(&folder)
    };
    // A shortcut that still names the old program keeps it, and the handoff, until it is updated.
    let mut program_left = false;
    if let Some(current) = &current
        && let Err(error) = crate::update::take_over_shortcuts(current, &program)
    {
        messages.push(format!("{error:#} It is tried again at the next start."));
        program_left = true;
    }
    if ours
        && installed
        && !program_left
        && let Err(error) = crate::update::forget_installation(&program)
    {
        messages.push(format!("{error:#}"));
        program_left = true;
    }
    // The record follows each original's state as it goes: set aside, checked, then gone.
    let mut state = moved;
    let mut remaining = Vec::new();
    for index in 0..state.len() {
        let mut item = state[index].clone();
        let mut save = |item: &Moved| -> Result<()> {
            state[index] = item.clone();
            record["manifest"]["moved"] = json!(state.iter().map(Moved::value).collect::<Vec<_>>());
            home::write_json(&record_file, &record)
        };
        match retire_unchanged(&mut item, &mut save, remove) {
            Ok(Retired::Removed) => {}
            // Kept on purpose: told once, then left to the player.
            Ok(Retired::Kept(why)) => messages.push(why),
            Ok(Retired::Parked(aside)) => {
                messages.push(format!(
                    "{} could not be removed yet; it is tried again at the next start",
                    home::display(&aside)
                ));
                remaining.push(item);
            }
            Err(error) => {
                messages.push(format!("{} ({error:#})", home::display(&item.old)));
                remaining.push(item);
            }
        }
    }
    // A program cannot be removed while it runs, and the old one may still be exiting.
    if ours && !program_left {
        for attempt in 0.. {
            match fs::remove_file(&program) {
                Ok(()) => break,
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) if attempt == 40 => {
                    messages.push(format!("{} ({error})", home::display(&program)));
                    program_left = true;
                    break;
                }
                Err(_) => std::thread::sleep(Duration::from_millis(250)),
            }
        }
    }

    if !remaining.is_empty() || program_left {
        // Tried again at the next start; the record and handoff stay so the old copy keeps handing over.
        record["manifest"]["moved"] = json!(remaining.iter().map(Moved::value).collect::<Vec<_>>());
        home::write_json(&record_file, &record)?;
        return Ok(messages);
    }
    for path in manifest["left"].as_array().into_iter().flatten() {
        if let Some(path) = path.as_str() {
            messages.push(format!(
                "{} was kept where it was: the new place already had one",
                home::display(Path::new(path))
            ));
        }
    }

    // What the old copy's folder still holds of the move, while its locks are held.
    let _ = fs::remove_dir_all(control.join("version-locations"));
    for name in LEFT_BEHIND {
        if !["launcher.lock", LAUNCH].contains(name) {
            let _ = fs::remove_file(control.join(name));
        }
    }
    // The folders whose contents moved through their own entries, when that left them empty.
    for name in OWN_ENTRIES {
        let _ = fs::remove_dir(control.join(name));
    }
    if installed {
        // Shared with the stable launcher and any other installed copy: its locks stay.
        let _ = fs::remove_dir(&control);
        if ours
            && cfg!(windows)
            && let Some(folder) = program.parent()
        {
            let _ = fs::remove_dir(folder);
        }
    } else {
        // No program is left to open the portable folder: it goes, but only what the move emptied.
        let _ = fs::remove_file(control.join("launcher.lock"));
        let _ = fs::remove_file(control.join(LAUNCH));
        let _ = fs::remove_dir(&control);
        if let Some(container) = &container {
            if container.file_name().is_some_and(|name| name == "Longshot") {
                let _ = fs::remove_file(container.join(".portable"));
            }
            if control
                .file_name()
                .is_some_and(|name| name == "LongshotLauncher-data")
            {
                let _ = fs::remove_file(container.join("portable"));
            }
        }
    }
    let _ = fs::remove_dir(&cache);
    if !installed && let Some(container) = &container {
        let _ = fs::remove_dir(container);
    }
    drop(held);
    fs::remove_file(&receipt_path)?;
    let _ = fs::remove_file(&record_file);
    if let Some(records) = record_file.parent() {
        let _ = fs::remove_dir(records);
    }
    Ok(messages)
}

/// At a start of the moved launcher, before anything writes to its files: [`finish`], waiting a
/// little for the old launcher to close. What to tell the player, if anything.
pub(crate) fn finish_at_start(root: &Path) -> Option<String> {
    if !players::is_file(&root.join(RECEIPT)) {
        return None;
    }
    match finish(root, Duration::from_secs(10)) {
        Ok(messages) if messages.is_empty() => None,
        Ok(messages) => Some(format!(
            "The launcher moved. About its old files: {}.",
            messages.join("; ")
        )),
        Err(error) => Some(format!("{error:#}")),
    }
}

// On Windows the move takes away the account's real Start menu and uninstall entries.
#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    const PHASE: &str = "LONGSHOT_TEST_RELOCATE";
    const NAME: &str =
        "folders::relocate::tests::an_installed_launcher_becomes_portable_and_installed_again";
    const RENAMED: &str = "My renamed game";

    #[test]
    fn a_confirmed_uninstall_stops_shortcuts_and_never_writes_through_a_link() {
        let root = tempfile::tempdir().unwrap();
        assert!(!uninstalling(root.path()));
        #[cfg(unix)]
        {
            let outside = root.path().join("outside");
            fs::write(&outside, "keep").unwrap();
            std::os::unix::fs::symlink(&outside, root.path().join(UNINSTALLING)).unwrap();
            assert!(!uninstalling(root.path()));
            mark_uninstalling(root.path()).unwrap();
            assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
        }
        mark_uninstalling(root.path()).unwrap();
        assert!(uninstalling(root.path()));
    }

    /// A token this account has no record of: the files of a copied folder name such moves. Only
    /// read: the record is looked for in the account's real folder, and is not there.
    const STRANGER: &str = "00000000000000000000000000000bad";

    #[test]
    fn move_files_that_came_with_a_folder_are_not_this_accounts() -> Result<()> {
        let sandbox = tempfile::tempdir()?;
        let base = sandbox.path().canonicalize()?;
        let (old, new) = (base.join("old"), base.join("new"));
        fs::create_dir_all(&old)?;
        fs::create_dir_all(&new)?;
        let victim = base.join("someone's files");
        fs::create_dir(&victim)?;
        fs::write(victim.join("file"), b"theirs")?;
        let program = base.join("another program");
        fs::write(&program, b"program")?;

        // A journal or handoff with no record: set aside, nothing undone, nothing started.
        home::write_json(&old.join(JOURNAL), &json!({"format": 1, "token": STRANGER}))?;
        home::write_json(
            &old.join(HANDOFF),
            &json!({"format": 1, "token": STRANGER, "program": program}),
        )?;
        assert_eq!(moved_to(&old), None);
        assert_eq!(recover(&old)?, None);
        assert!(!old.join(JOURNAL).exists() && !old.join(HANDOFF).exists());
        assert!(victim.join("file").is_file());

        // A receipt with no record removes nothing it names.
        home::write_json(&new.join(RECEIPT), &json!({"format": 3, "token": STRANGER}))?;
        assert!(finish(&new, Duration::from_millis(100)).is_err());
        assert!(victim.join("file").is_file() && program.is_file());
        assert!(!new.join(RECEIPT).exists());
        assert_eq!(moved_from_program(&new), None);
        Ok(())
    }

    #[test]
    fn an_installed_launcher_becomes_portable_and_installed_again() -> Result<()> {
        if let Some(phase) = home::variable(PHASE) {
            let base = home::variable("LONGSHOT_TEST_BASE").unwrap();
            return match phase.to_str() {
                Some("installed") => installed(&base),
                Some("portable") => portable(&base),
                _ => installed_again(&base),
            };
        }
        // A Flatpak host marks every process as package-managed.
        if Path::new("/.flatpak-info").exists() {
            return Ok(());
        }
        let sandbox = tempfile::tempdir()?;
        let base = sandbox.path().canonicalize()?;
        let installed = base.join("share/longshot/LongshotLauncher.AppImage");
        fs::create_dir_all(installed.parent().unwrap())?;
        fs::write(&installed, b"program")?;
        fs::create_dir(base.join("usb"))?;
        for (phase, program) in [
            ("installed", installed.clone()),
            ("portable", base.join("usb/LongshotLauncher.AppImage")),
            ("installed-again", installed),
        ] {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", NAME, "--nocapture"])
                .env(PHASE, phase)
                .env("LONGSHOT_TEST_BASE", &base)
                .env("LONGSHOT_LAUNCHER_EXE", program)
                .env("XDG_DATA_HOME", base.join("share"))
                .env("XDG_CACHE_HOME", base.join("cache"))
                .env("HOME", base.join("home"))
                .env_remove("LONGSHOT_LAUNCHER_HOME")
                .env_remove("LONGSHOT_LAUNCHER_NO_SELF_UPDATE")
                .env_remove("FLATPAK_ID")
                .env_remove("SNAP")
                .env_remove("LONGSHOT_NFC_DIR")
                .env_remove("LONGSHOT_SHADER_STORE")
                .env_remove("APPIMAGE")
                .status()?;
            ensure!(status.success(), "The {phase} launcher failed");
        }
        Ok(())
    }

    fn installed(base: &Path) -> Result<()> {
        let root = home::resolve()?;
        assert_eq!(root, base.join("share/longshot/launcher"));
        let _instance = home::acquire(&root)?.unwrap();
        // Data and cache folders chosen in Settings move too, and the new copy forgets them.
        let (data, work) = (base.join("custom-data"), base.join("custom-cache"));
        home::patch_settings(
            &root,
            &json!({"dataFolder": data, "work": work, "uiLanguage": "fr"}),
        )?;
        players::initialize(&root)?;
        assert_eq!(home::data_folder(&root, &home::settings(&root)?), data);
        let cache = work.join("longshot-builder");
        fs::create_dir_all(&cache)?;
        fs::write(cache.join("object"), b"compiled")?;
        super::super::mod_store::ensure(&cache, &data)?;
        fs::write(data.join("mods/mod.txt"), b"mod")?;
        let backups = players::backup_root(&root)?;
        fs::create_dir_all(&backups)?;
        fs::write(backups.join("save.bak"), b"save")?;
        // A folder whose removal the test stops halfway through, to resume at the next start.
        let recovered = data.join("recovered-settings");
        fs::create_dir_all(&recovered)?;
        fs::write(recovered.join("first"), b"recovered")?;
        fs::write(recovered.join("second"), b"recovered")?;
        for name in ["1.0.0", RENAMED] {
            let version = data.join("versions").join(name);
            game::fake_version(&version)?;
            game::record_moved_version(&root, &version)?;
        }
        // The stable launcher's own settings, in the folder the two share.
        fs::write(root.join("settings.json"), b"{}")?;
        assert_eq!(available(&root), Some(Target::Portable));

        // A move a crash interrupted: the next start undoes what this account's record lists.
        let token = "0123456789abcdef0123456789abcdef";
        let stage = base.join(format!("{STAGE}crashed"));
        fs::create_dir(&stage)?;
        fs::write(stage.join("copied"), b"half")?;
        let record = record_path(token)?;
        fs::create_dir_all(record.parent().unwrap())?;
        home::write_json(
            &record,
            &json!({"format": 1, "token": token, "old": root, "new": base.join("elsewhere"),
                    "made": [{"path": stage, "whole": true}], "committed": false}),
        )?;
        home::write_json(&root.join(JOURNAL), &json!({"format": 1, "token": token}))?;
        assert_eq!(recover(&root)?, None);
        assert!(!stage.exists() && !record.exists() && !root.join(JOURNAL).exists());

        let usb = base.join("usb");
        let program = usb.join("LongshotLauncher.AppImage");
        assert!(Relocation::prepare(&root, Target::Portable, Some(&data)).is_err());
        // Cancelled halfway, the move leaves nothing of itself and every original as it was.
        let plan = Relocation::prepare(&root, Target::Portable, Some(&usb))?;
        let cancel = Cancel::default();
        assert!(
            plan.apply(&cancel, |copied, _| {
                if copied > 0 {
                    cancel.cancel();
                }
            })
            .is_err()
        );
        assert_eq!(fs::read_dir(&usb)?.count(), 0);
        assert!(!root.join(JOURNAL).exists() && !root.join(HANDOFF).exists());
        assert_eq!(fs::read_dir(record.parent().unwrap())?.count(), 0);
        assert!(cache.join("object").is_file() && data.join("mods/mod.txt").is_file());
        assert!(
            fs::read_dir(&data)?.all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(STAGE))
        );

        let plan = Relocation::prepare(&root, Target::Portable, Some(&usb))?;
        assert_eq!(plan.destination(), usb);
        let mut last = (0, 0);
        let cancel = Cancel::default();
        plan.apply(&cancel, |copied, total| last = (copied, total))?;
        assert!(last.1 > 0 && last.0 == last.1);
        // Committed: too late to cancel, and this launcher hands every start to the new copy.
        assert!(!cancel.cancel());
        assert_eq!(plan.restart(), (program.clone(), Vec::new()));
        assert_eq!(moved_to(&root), Some((program.clone(), Vec::new())));
        assert_eq!(fs::read(&program)?, b"program");
        assert!(home::portable_at(&program));
        assert!(!root.join(JOURNAL).exists());
        // Nothing is removed before the new launcher starts.
        assert!(cache.join("object").is_file() && data.join("profiles").is_dir());
        Ok(())
    }

    fn portable(base: &Path) -> Result<()> {
        let usb = base.join("usb/Longshot");
        let root = home::resolve()?;
        assert_eq!(root, usb.join("data"));
        assert!(home::is_portable(&root));
        let _instance = home::acquire(&root)?.unwrap();
        // While the old launcher is open, or a game shortcut prepares or plays from its files,
        // nothing of it is removed.
        let old_control = base.join("share/longshot/launcher");
        let open = home::lock_instance(&old_control)?.unwrap();
        assert!(finish(&root, Duration::from_millis(200)).is_err());
        drop(open);
        let playing = launching(&old_control)?;
        assert!(finish(&root, Duration::from_millis(200)).is_err());
        drop(playing);
        assert!(root.join(RECEIPT).is_file());
        assert!(base.join("custom-data/profiles").is_dir());
        // The receipt only names this account's record: what else it says is not read.
        let victim = base.join("victim");
        fs::create_dir(&victim)?;
        let mut receipt = home::read_json(&root.join(RECEIPT))?;
        receipt["moved"] = json!([{"old": victim, "new": root, "print": ANY, "copy": ANY}]);
        home::write_json(&root.join(RECEIPT), &receipt)?;
        // An original that changed after it was copied has something the copy lacks, and one whose
        // copy changed is the last good one: both stay.
        let late = base.join("custom-data/mods/late.txt");
        fs::write(&late, b"added after the copy")?;
        fs::write(
            root.join("save-backups/older.bak"),
            b"put back by a sync tool",
        )?;
        // Its removal stops after one file.
        let halfway = |path: &Path| {
            if path
                .file_name()
                .is_some_and(|name| name == "recovered-settings")
            {
                fs::remove_file(path.join("first"))?;
                return Err(io::Error::other("stopped halfway"));
            }
            remove_tree(path)
        };
        let told = finish_with(&root, Duration::from_secs(5), &halfway)?;
        assert_eq!(told.len(), 3, "{told:?}");
        assert!(
            told.iter()
                .any(|t| t.contains("changed after it was copied")),
            "{told:?}"
        );
        assert!(
            told.iter().any(|t| t.contains("gone or changed")),
            "{told:?}"
        );
        assert!(victim.is_dir());
        assert!(late.is_file() && !root.join("mods/late.txt").exists());
        let old_backups = base.join("share/longshot/save-backups");
        assert!(old_backups.join("save.bak").is_file());
        // The folder stopped halfway was set aside and checked, and its place recorded: one file is
        // gone, the other still there.
        assert!(told.iter().any(|t| t.contains("tried again")), "{told:?}");
        assert!(root.join(RECEIPT).is_file());
        assert!(!base.join("custom-data/recovered-settings").exists());
        let (_, record) = record_for(&root.join(RECEIPT), "new", &root).expect("record");
        let entry = record["manifest"]["moved"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| {
                m["old"]
                    .as_str()
                    .is_some_and(|o| o.ends_with("recovered-settings"))
            })
            .expect("recorded")
            .clone();
        assert_eq!(entry["verified"], true);
        let aside = PathBuf::from(entry["aside"].as_str().unwrap());
        assert!(!aside.join("first").exists() && aside.join("second").is_file());
        // The next start removes the rest of it, and finishes.
        assert_eq!(finish(&root, Duration::from_secs(5))?, Vec::<String>::new());
        assert!(!aside.exists() && !aside.parent().unwrap().exists());
        assert!(root.join("recovered-settings/second").is_file());
        assert!(!root.join(RECEIPT).exists());
        assert_eq!(
            fs::read_dir(base.join("share/longshot-moves")).map_or(0, |d| d.count()),
            0
        );

        let settings = home::settings(&root)?;
        assert_eq!(settings["uiLanguage"], "fr");
        assert!(settings["dataFolder"].is_null() && settings["work"].is_null());
        assert_eq!(home::data_folder(&root, &settings), root);
        let cache = home::work(&root, &settings);
        assert_eq!(cache, usb.join("cache"));
        assert_eq!(
            fs::read(cache.join("longshot-builder/object"))?,
            b"compiled"
        );
        assert_eq!(
            fs::read(cache.join("longshot-builder/mods/mod.txt"))?,
            b"mod"
        );
        assert_eq!(
            cache.join("longshot-builder/mods").canonicalize()?,
            root.join("mods").canonicalize()?
        );
        assert!(root.join("profiles/default/profile.json").is_file());
        assert_eq!(
            fs::read(players::backup_root(&root)?.join("save.bak"))?,
            b"save"
        );
        for name in ["1.0.0", RENAMED] {
            assert!(
                game::owned_folder(&root, &root.join("versions").join(name)),
                "{name}"
            );
        }

        // The installed launcher is gone, but the stable launcher keeps its settings.
        let old = base.join("share/longshot");
        assert!(!old.join("LongshotLauncher.AppImage").exists());
        assert!(!base.join("custom-data/profiles").exists());
        assert!(!base.join("custom-data/versions/1.0.0").exists());
        assert!(!base.join("custom-cache/longshot-builder").exists());
        assert!(!old_control.join(home::SETTINGS_FILE).exists());
        assert!(!old_control.join(HANDOFF).exists());
        assert!(old_control.join("settings.json").is_file());

        // The player's own file beside the portable folders stays through the next move.
        fs::write(usb.join("game.nsp"), b"game")?;
        // The kept original backups would be in the way of the installed ones: set them aside.
        fs::rename(&old_backups, base.join("kept-backups"))?;
        assert_eq!(available(&root), Some(Target::Installed));
        // Cancelled, an install leaves none of the folders it made room in.
        let plan = Relocation::prepare(&root, Target::Installed, None)?;
        let cancel = Cancel::default();
        assert!(
            plan.apply(&cancel, |copied, _| {
                if copied > 0 {
                    cancel.cancel();
                }
            })
            .is_err()
        );
        assert!(!base.join("cache").exists() && !old.join("profiles").exists());
        assert!(!old.join("LongshotLauncher.AppImage").exists());
        let plan = Relocation::prepare(&root, Target::Installed, None)?;
        plan.apply(&Cancel::default(), |_, _| {})?;
        // The installed copy may take over the portable copy's menu entry.
        assert_eq!(
            moved_from_program(&old_control),
            Some(base.join("usb/LongshotLauncher.AppImage"))
        );
        assert_eq!(
            plan.restart(),
            (
                old.join("LongshotLauncher.AppImage"),
                vec![OsString::from("--install")]
            )
        );
        Ok(())
    }

    fn installed_again(base: &Path) -> Result<()> {
        let root = home::resolve()?;
        assert_eq!(root, base.join("share/longshot/launcher"));
        let _instance = home::acquire(&root)?.unwrap();
        assert_eq!(finish(&root, Duration::from_secs(5))?, Vec::<String>::new());
        let usb = base.join("usb");
        assert!(!usb.join("LongshotLauncher.AppImage").exists());
        for left in ["Longshot/data", "Longshot/cache"] {
            let left = usb.join(left);
            assert!(
                !left.exists(),
                "{left:?} holds {:?}",
                fs::read_dir(&left).map(|d| d.map(|e| e.unwrap().file_name()).collect::<Vec<_>>())
            );
        }
        assert!(!usb.join("Longshot/.portable").exists());
        assert_eq!(fs::read(usb.join("Longshot/game.nsp"))?, b"game");

        let settings = home::settings(&root)?;
        assert_eq!(settings["uiLanguage"], "fr");
        assert_eq!(settings["linuxFolderDefaults"], 1);
        assert!(settings["portableHome"].is_null());
        let data = home::data_folder(&root, &settings);
        assert_eq!(data, base.join("share/longshot"));
        let cache = home::work(&root, &settings);
        assert_eq!(cache, base.join("cache/longshot"));
        assert_eq!(
            fs::read(cache.join("longshot-builder/mods/mod.txt"))?,
            b"mod"
        );
        assert!(data.join("profiles/default/profile.json").is_file());
        assert_eq!(
            fs::read(players::backup_root(&root)?.join("save.bak"))?,
            b"save"
        );
        for name in ["1.0.0", RENAMED] {
            assert!(
                game::owned_folder(&root, &data.join("versions").join(name)),
                "{name}"
            );
        }
        assert_eq!(available(&root), Some(Target::Portable));
        Ok(())
    }
}
