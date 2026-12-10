//! The Linux application-menu entry belongs to the launcher. Longshot's game
//! shortcut is a separate desktop entry with a different filename.
use crate::home;
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

/// The most an entry can be once every path in it is escaped: three paths at the
/// host's longest, `Exec` escaped twice and the rest once, with room to spare.
const ENTRY_LIMIT: usize = 64 * 1024;

/// The `[Desktop Entry]` group of an entry file, as far as ownership needs it.
struct Entry {
    kind: Option<String>,
    exec: Option<String>,
    launches_over_dbus: bool,
    /// More than one `Exec` in the group: the file does not say what it starts.
    duplicated_exec: bool,
}

/// Read the group a double click uses. A `[Desktop Action …]` group has its own
/// `Exec` and is reached from a menu inside the entry, never by the icon itself,
/// and keys may carry spaces around the `=`.
fn parse_entry(text: &str) -> Entry {
    let mut entry = Entry {
        kind: None,
        exec: None,
        launches_over_dbus: false,
        duplicated_exec: false,
    };
    let mut main = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(group) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            main = group.trim() == "Desktop Entry";
            continue;
        }
        if !main {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        match key {
            "Type" => entry.kind = Some(value.to_string()),
            "DBusActivatable" => entry.launches_over_dbus = value.eq_ignore_ascii_case("true"),
            "Exec" if entry.exec.is_some() => entry.duplicated_exec = true,
            "Exec" => entry.exec = Some(value.to_string()),
            _ => {}
        }
    }
    entry
}

/// The program an entry starts: `Exec` decides, and an entry that does not say is
/// not this launcher's. `TryExec` is only a hint that the program is installed.
fn entry_program(entry: &Entry) -> Option<PathBuf> {
    if entry.duplicated_exec || entry.launches_over_dbus {
        return None;
    }
    if let Some(kind) = &entry.kind
        && kind != "Application"
    {
        return None;
    }
    // The value is a desktop entry string holding a command line, and that is the
    // only reading: every writer this launcher has had, the C# one included, put the
    // string layer in the file. Guessing between readings let a foreign entry whose
    // decoded target was missing pass as this launcher's.
    parse_command(&desktop_string_unescape(entry.exec.as_deref()?))
}

/// Read an entry file through one handle: a regular file, not a device or a pipe,
/// and no more than an entry can hold, whatever the name pointed at a moment ago.
fn read_bounded(path: &Path, follow: bool) -> Option<String> {
    read_entry(path, follow).map(|(_, text)| text)
}

/// The same read, keeping the handle open: a repair of the file that was checked
/// has to happen on that file, not on whatever the name points at next.
fn read_entry(path: &Path, follow: bool) -> Option<(fs::File, String)> {
    let file = crate::fsx::open_small(path, follow)?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > ENTRY_LIMIT as u64 {
        return None;
    }
    let mut text = String::new();
    (&file)
        .take(ENTRY_LIMIT as u64 + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() <= ENTRY_LIMIT).then_some((file, text))
}

pub struct Menu {
    entry: PathBuf,
    icon: PathBuf,
}

impl Menu {
    pub fn locate() -> Option<Self> {
        let data = home::system_data_folder().ok()?;
        Some(Self::in_directory(&data))
    }

    pub(crate) fn in_directory(data: &Path) -> Self {
        Self {
            entry: data.join("applications/longshot-launcher.desktop"),
            icon: data.join("icons/hicolor/512x512/apps/longshot-launcher.png"),
        }
    }

    /// The program the entry starts, or `None` when there is no readable entry,
    /// when it starts something else, or when it does not say what it starts.
    pub fn installed_target(&self) -> Option<PathBuf> {
        owned_entry_target(&self.entry, true)
    }

    pub(crate) fn register_install(&self, program: &Path, prior_targets: &[&Path]) -> Result<()> {
        if self.entry.try_exists()? {
            let target = self.installed_target();
            ensure!(
                target
                    .as_deref()
                    .is_some_and(|p| same_program(p, program) || prior_targets.contains(&p)),
                "The applications-menu entry points elsewhere. Remove or rename {} before installing.",
                home::display(&self.entry)
            );
        }
        self.install(program)
    }

    pub(crate) fn install(&self, appimage: &Path) -> Result<()> {
        let entry = entry_text(appimage, &self.icon)?;
        ensure!(
            entry.len() <= ENTRY_LIMIT,
            "The launcher path is too long for a desktop entry"
        );
        write(
            &self.icon,
            include_bytes!("../assets/YeetShot-hero.png"),
            false,
        )?;
        write(&self.entry, entry.as_bytes(), true)
    }

    pub(crate) fn belongs_to(&self, program: &Path) -> bool {
        self.installed_target()
            .is_some_and(|target| same_program(&target, program))
    }

    pub(crate) fn remove_for(&self, program: &Path) -> Result<()> {
        ensure!(
            self.belongs_to(program),
            "This copy does not own the applications-menu entry."
        );
        crate::fsx::remove_file_if_present(&self.entry)?;
        // The icon is shared: the desktop shortcut, another account's copy or an
        // entry created later may be showing it, and a 72 KB PNG is not worth
        // guessing about. Only the entry is this program's to remove.
        Ok(())
    }
}

pub(crate) fn write(path: &Path, bytes: &[u8], executable: bool) -> Result<()> {
    let mode = Some(if executable { 0o744 } else { 0o644 });
    crate::fsx::atomic_write(path, mode, false, |file| {
        file.write_all(bytes)?;
        Ok(())
    })
}

/// The same, for a path that must be empty: a file that appeared meanwhile is left as it is.
#[cfg(not(windows))]
fn write_new(path: &Path, bytes: &[u8], executable: bool) -> Result<()> {
    let mode = Some(if executable { 0o744 } else { 0o644 });
    crate::fsx::atomic_write_new(path, mode, false, |file| {
        file.write_all(bytes)?;
        Ok(())
    })
}

/// Whether a write was refused because something already occupies the path.
#[cfg(not(windows))]
fn already_exists(error: &anyhow::Error) -> bool {
    error
        .root_cause()
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists)
}

pub fn change(remove: bool) -> Result<()> {
    let menu = Menu::locate().context("Applications directory not found")?;
    let program =
        home::variable("APPIMAGE").context("Only the AppImage can change the menu entry.")?;
    if remove {
        menu.remove_for(&program)
    } else {
        menu.register_install(&program, &[])
    }
}

/// The entry that starts the launcher itself, as the menu and the desktop folder
/// both write it. Longshot's game shortcuts are separate files that this never touches.
fn entry_text(appimage: &Path, icon: &Path) -> Result<String> {
    let image = appimage.to_str().context("Invalid AppImage path")?;
    let icon = icon.to_str().context("Invalid icon path")?;
    // Every value in the file is a desktop entry string, and `Exec` holds a command
    // line inside one: a literal backslash is `\\\\` there, `\\` anywhere else.
    let command = desktop_string(&quote_desktop(appimage)?);
    let image = desktop_string(image);
    let icon = desktop_string(icon);
    Ok(format!(
        "[Desktop Entry]\nType=Application\nName=Longshot Launcher\nComment=Install Longshot's builder, build the game from your own copy, and play\nExec={command}\nTryExec={image}\nIcon={icon}\nTerminal=false\nCategories=Game;\nStartupWMClass=longshot-launcher\n"
    ))
}

/// A desktop entry string value with its escapes written: `\\`, `\n`, `\t`, `\r`.
fn desktop_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str(r"\\"),
            '\n' => out.push_str(r"\n"),
            '\t' => out.push_str(r"\t"),
            '\r' => out.push_str(r"\r"),
            other => out.push(other),
        }
    }
    out
}

/// The same escapes read back. An unknown escape is kept as it stands.
fn desktop_string_unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('s') => out.push(' '),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// What an entry starts, when that can prove ownership: the shell resolves the
/// command itself, so only an absolute path can be compared with this program's.
fn owned_entry_target(entry: &Path, follow: bool) -> Option<PathBuf> {
    owned_entry_target_text(&read_bounded(entry, follow)?)
}

/// The same check on an entry already in memory.
fn owned_entry_target_text(text: &str) -> Option<PathBuf> {
    entry_program(&parse_entry(text)).filter(|path| path.is_absolute())
}

/// The program a command line starts: the quoted form this module writes, or a
/// bare first word. `None` when it cannot be read as one.
fn parse_command(value: &str) -> Option<PathBuf> {
    let value = value.trim();
    let Some(rest) = value.strip_prefix('"') else {
        let word = value.split_whitespace().next()?;
        // A bare word is taken as the path itself; this launcher never writes one,
        // and an escape or field code in it would make the answer a guess.
        return (!word.is_empty() && !word.contains(['\\', '%'])).then(|| PathBuf::from(word));
    };
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                // Arguments may follow the program. Anything joined to the closing
                // quote is a longer name to the shells (`"x"-y` starts `x-y`), so it
                // is not this program and must not be claimed as one.
                let after = chars.as_str();
                if !after.is_empty() && !after.starts_with([' ', '\t']) {
                    return None;
                }
                return Some(PathBuf::from(out)).filter(|path| !path.as_os_str().is_empty());
            }
            // Inside double quotes only these escapes exist. Anything else keeps
            // its backslash in the shells' reading, so a value using one is not
            // something this reader can reproduce and must not be claimed.
            '\\' => match chars.next() {
                Some(escaped @ ('"' | '$' | '`' | '\\')) => out.push(escaped),
                _ => return None,
            },
            // `%%` is a literal percent; a single one starts a field code.
            '%' => {
                if chars.next()? != '%' {
                    return None;
                }
                out.push('%');
            }
            other => out.push(other),
        }
    }
    None
}

/// The launcher's own icon in the account's desktop folder. It starts the same
/// program as the applications-menu entry; a player may want one and not the other.
#[cfg(not(windows))]
pub struct Shortcut {
    entry: PathBuf,
    icon: PathBuf,
}

#[cfg(not(windows))]
impl Shortcut {
    pub fn locate() -> Option<Self> {
        let (desktop, declared) = home::desktop_folder()?;
        let data = home::system_data_folder().ok()?;
        let place = Self::in_directories(&desktop, &data);
        // A desktop folder that is the applications folder would make one file serve
        // as both entries, and removing either would take the other with it. Compare
        // the folders, not the files: the entry need not exist to be shared, and a
        // symlink can spell the same folder two ways.
        let menu = Menu::in_directory(&data);
        if resolved_dir(&desktop) == resolved_dir(menu.entry.parent()?) {
            return None;
        }
        (declared || desktop.is_dir()).then_some(place)
    }

    pub(crate) fn in_directories(desktop: &Path, data: &Path) -> Self {
        Self {
            entry: desktop.join("longshot-launcher.desktop"),
            icon: data.join("icons/hicolor/512x512/apps/longshot-launcher.png"),
        }
    }

    /// The folder the entry lives in, for a caller that must know whether it is
    /// still there.
    pub(crate) fn folder(&self) -> Option<&Path> {
        self.entry.parent()
    }

    /// The program this entry starts, from its `Exec=` line. `TryExec=` only tells the
    /// shell whether the program is installed, so it cannot establish ownership, and a
    /// symlink is someone's own arrangement rather than a file this launcher wrote.
    fn owned_target(&self) -> Option<PathBuf> {
        // One handle decides: a symlink in the slot is someone else's arrangement,
        // a pipe or device is never opened, and a file that grows is not read past
        // the limit an entry can reach.
        owned_entry_target(&self.entry, false)
    }

    /// Write the shortcut, never replacing a file that belongs to something else.
    pub(crate) fn register(&self, program: &Path) -> Result<()> {
        match fs::symlink_metadata(&self.entry) {
            Ok(meta) => ensure!(
                meta.file_type().is_file() && self.belongs_to(program),
                "The desktop shortcut points elsewhere. Remove or rename {} first.",
                home::display(&self.entry)
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        self.install(program)
    }

    pub(crate) fn install(&self, appimage: &Path) -> Result<()> {
        let entry = entry_text(appimage, &self.icon)?;
        ensure!(
            entry.len() <= ENTRY_LIMIT,
            "The launcher path is too long for a desktop entry"
        );
        // The menu entry usually wrote this icon already; a shortcut added on its
        // own needs it so the desktop shows the launcher's mark, not a blank page.
        if !crate::players::is_file(&self.icon) {
            write(
                &self.icon,
                include_bytes!("../assets/YeetShot-hero.png"),
                false,
            )?;
        }
        if let Some(folder) = self.entry.parent() {
            fs::create_dir_all(folder)?;
        }
        // An entry that already says this needs no rewrite: the file that was read
        // is the file that stays, instead of a replacement racing another writer.
        // The execute bit is what several desktops start an entry by, and a copy
        // restored from a backup can lose it while keeping the bytes. Both the check
        // and the repair go through one handle, so the file that was read is the one
        // whose mode changes.
        if let Some((file, text)) = read_entry(&self.entry, false)
            && text == entry
            && entry_program(&parse_entry(&text)).is_some_and(|own| same_program(&own, appimage))
        {
            set_launchable(&file)?;
            return Ok(());
        }
        // Publish without replacing. Nothing here rewrites an occupied slot: a file
        // that belongs to another program, or to an older entry of ours, is left for
        // the player to remove rather than replaced under whatever wrote it last.
        match write_new(&self.entry, entry.as_bytes(), true) {
            Ok(()) => {}
            Err(error) if already_exists(&error) => {
                return Err(anyhow::anyhow!(
                    "The desktop shortcut already exists and is not the one Longshot would write. Remove or rename {} first.",
                    home::display(&self.entry)
                ));
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }

    pub(crate) fn belongs_to(&self, program: &Path) -> bool {
        self.owned_target()
            .is_some_and(|target| same_program(&target, program))
    }

    /// Point an entry that starts `previous` at `program`: an installed launcher that
    /// becomes portable, or the other way round, leaves the old file to be deleted, so
    /// a shortcut still naming it would start nothing.
    pub(crate) fn take_over(&self, previous: &Path, program: &Path) -> Result<()> {
        // Nothing on the desktop, or a file that is not this launcher's, is left
        // alone: the same absolute-path ownership check Settings uses, so a bare
        // command that happens to carry the old file's name proves nothing.
        let Some(text) = read_bounded(&self.entry, false) else {
            return Ok(());
        };
        if !owned_entry_target_text(&text).is_some_and(|own| same_program(&own, previous)) {
            return Ok(());
        }
        // The replacement is built and measured before anything moves, so a path this
        // cannot be written for leaves the player's entry exactly where it is.
        let replacement = entry_text(program, &self.icon)?;
        ensure!(
            replacement.len() <= ENTRY_LIMIT,
            "The launcher path is too long for a desktop entry"
        );
        let Some(taken) = stage_aside(&self.entry, "moving", false)? else {
            return Ok(());
        };
        // Read what was actually taken: a file that arrived after the check above is
        // neither rewritten nor deleted.
        let still_previous = read_bounded(&taken.path, false)
            .and_then(|text| owned_entry_target_text(&text))
            .is_some_and(|own| same_program(&own, previous));
        if !still_previous {
            restore_taken(&taken, &self.entry)?;
            return Err(anyhow::anyhow!(
                "The desktop shortcut changed while it was being moved, so it was put back."
            ));
        }
        if let Err(error) = write_new(&self.entry, replacement.as_bytes(), true) {
            // The player keeps a shortcut either way: put the old entry back and say
            // what happened, so the move can stop before the old program is deleted.
            return Err(match restore_taken(&taken, &self.entry) {
                Ok(()) => error,
                Err(kept) => anyhow::anyhow!("{error:#} {kept:#}"),
            });
        }
        discard(&taken)
    }

    pub(crate) fn remove_for(&self, program: &Path) -> Result<()> {
        ensure!(
            self.belongs_to(program),
            "This copy does not own the desktop shortcut."
        );
        // An unlink is by name, so take whatever is in the slot out of it first and
        // read what was taken: a file that arrived after the check is put back
        // instead of being deleted. The staging place is unique per call and never
        // replaces anything, so an interrupted earlier removal can never hand a
        // stranger's file to this one.
        let Some(taken) = stage_aside(&self.entry, "removing", false)? else {
            return Ok(());
        };
        let ours = read_bounded(&taken.path, false).and_then(|text| owned_entry_target_text(&text));
        if ours.is_some_and(|own| same_program(&own, program)) {
            return discard(&taken);
        }
        // Not ours: put it back where it was, without overwriting anything that
        // took the slot in the meantime.
        restore_taken(&taken, &self.entry)?;
        Err(anyhow::anyhow!(
            "The desktop shortcut changed while it was being removed, so it was put back."
        ))
    }
}

/// Add the owner execute bit to the entry that was read, through that entry's own
/// handle: a file that takes the slot afterwards is never touched, and the other
/// permission bits it had are kept.
#[cfg(unix)]
fn set_launchable(file: &fs::File) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    let mode = file
        .metadata()
        .context("The desktop shortcut cannot be read")?
        .permissions()
        .mode();
    if mode & 0o100 != 0 {
        return Ok(());
    }
    let wanted = mode | 0o100;
    // SAFETY: the descriptor is owned by `file`, which outlives this call.
    if unsafe { libc::fchmod(file.as_raw_fd(), wanted) } != 0 {
        return Err(std::io::Error::last_os_error())
            .context("The desktop shortcut cannot be made startable");
    }
    Ok(())
}

#[cfg(not(unix))]
#[allow(dead_code)] // (the no-op stub; the real set_launchable is unix-only)
fn set_launchable(_file: &fs::File) -> Result<()> {
    Ok(())
}

/// The AppImage this process runs from, when it is one that can own an entry: an
/// absolute path, so a relative or empty value is not mistaken for a program.
#[cfg(not(windows))]
pub fn own_appimage() -> Option<PathBuf> {
    let program = home::variable("APPIMAGE")?;
    // Absolute and there: a stale value must not enable a control that would fail.
    (program.is_absolute() && program.is_file()).then_some(program)
}

/// Where a first-install shortcut failure waits for the launcher that opens next.
#[cfg(not(windows))]
const PROBLEM_FILE: &str = "shortcut-problem.txt";

/// Remember a first-install shortcut failure for the launcher that is about to
/// open: the player started this AppImage from a file manager, so a line on the
/// standard error is not something they can see. The note names the AppImage it
/// belongs to, so another launcher sharing this home does not show it.
#[cfg(not(windows))]
pub fn note_shortcut_problem(program: &Path, error: &anyhow::Error) {
    if cfg!(test) {
        return;
    }
    let Ok(folder) = home::resolve() else {
        return;
    };
    let _ = fs::create_dir_all(&folder);
    let text = format!("{}\n{error:#}", program.display());
    let _ = crate::fsx::atomic_write(&folder.join(PROBLEM_FILE), Some(0o600), false, |file| {
        file.write_all(text.as_bytes())?;
        Ok(())
    });
}

/// The note for this launcher, if the last install could not write its shortcut.
/// Reading does not consume it: it stays until a shortcut action answers it, so a
/// player who closes Settings without looking still finds it next time.
#[cfg(not(windows))]
pub fn shortcut_problem(program: &Path) -> Option<String> {
    if cfg!(test) {
        return None;
    }
    let file = home::resolve().ok()?.join(PROBLEM_FILE);
    let text = crate::fsx::read_text(&file, false, 8 * 1024)?;
    let (owner, message) = text.split_once('\n')?;
    same_program(Path::new(owner.trim()), program).then(|| message.trim().to_string())
}

/// Drop the note once a shortcut action has answered it.
#[cfg(not(windows))]
pub fn clear_shortcut_problem(program: &Path) {
    if cfg!(test) {
        return;
    }
    let Ok(file) = home::resolve().map(|folder| folder.join(PROBLEM_FILE)) else {
        return;
    };
    // Only a note this launcher owns is answered by its action; one left by another
    // launcher sharing the folder stays for that one to show.
    let owner = crate::fsx::read_text(&file, false, 8 * 1024).and_then(|text| {
        text.split_once('\n')
            .map(|(owner, _)| owner.trim().to_owned())
    });
    if owner.is_some_and(|owner| same_program(Path::new(&owner), program)) {
        let _ = fs::remove_file(&file);
    }
}

/// Add or remove the desktop shortcut from Settings. The icon stays, because the
/// applications-menu entry may still be using it.
#[cfg(not(windows))]
pub fn change_shortcut(add: bool) -> Result<()> {
    let program = own_appimage().context("Only the AppImage can change the desktop shortcut.")?;
    let shortcut = Shortcut::locate().context("This account has no desktop folder.")?;
    if add {
        shortcut.register(&program)
    } else {
        shortcut.remove_for(&program)
    }
}

/// A name beside the slot that no earlier call can have used, so a removal or a
/// recovery never touches a file left by one that was interrupted.
#[cfg(not(windows))]
fn staged_name(entry: &Path, tag: &str, hidden: bool) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    let stem = entry
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if hidden {
        format!(".longshot-{tag}-{}-{nanos}-{stem}", std::process::id())
    } else {
        format!("{stem}.{tag}-{}-{nanos}", std::process::id())
    }
}

/// Whether a filesystem refused the no-replace flag rather than the move itself:
/// NFS and some other network filesystems answer `EINVAL`, others name it unsupported.
#[cfg(not(windows))]
fn no_replace_unsupported(error: &std::io::Error) -> bool {
    // `ENOTSUP` and `EOPNOTSUPP` are the same value on Linux and macOS, so only one
    // of them can appear in a pattern.
    matches!(
        error.raw_os_error(),
        Some(libc::EINVAL) | Some(libc::ENOTSUP)
    ) || error.kind() == std::io::ErrorKind::Unsupported
}

/// A file taken out of the slot, and the private directory holding it when the
/// filesystem would not move it into a sibling name.
#[cfg(not(windows))]
struct Staged {
    path: PathBuf,
    holder: Option<PathBuf>,
}

/// Take the slot's file out of the way without replacing anything. Where the
/// filesystem has a no-replace rename it is used, so a file that arrived after the
/// check is never touched. Where it refuses the flag, the file is moved into a
/// private directory created for this attempt: creating that directory is what
/// cannot collide, so the ordinary rename that follows has nothing to overwrite.
#[cfg(not(windows))]
fn stage_aside(slot: &Path, tag: &str, force_plain: bool) -> Result<Option<Staged>> {
    let folder = slot
        .parent()
        .context("The desktop shortcut has no folder")?;
    if !force_plain {
        let mut refused = false;
        for _ in 0..3 {
            let candidate = slot.with_file_name(staged_name(slot, tag, true));
            match crate::fsx::rename_new(slot, &candidate) {
                Ok(()) => {
                    return Ok(Some(Staged {
                        path: candidate,
                        holder: None,
                    }));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) if no_replace_unsupported(&error) => {
                    refused = true;
                    break;
                }
                Err(error) => {
                    return Err(error).context("The desktop shortcut could not be set aside");
                }
            }
        }
        if !refused {
            anyhow::bail!("The desktop shortcut could not be set aside");
        }
    }
    for _ in 0..3 {
        let holder = folder.join(staged_name(slot, tag, true));
        match fs::create_dir(&holder) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error).context("The desktop shortcut could not be set aside"),
        }
        let path = holder.join("entry");
        return match fs::rename(slot, &path) {
            Ok(()) => Ok(Some(Staged {
                path,
                holder: Some(holder),
            })),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let _ = fs::remove_dir(&holder);
                Ok(None)
            }
            Err(error) => {
                let _ = fs::remove_dir(&holder);
                Err(error).context("The desktop shortcut could not be set aside")
            }
        };
    }
    anyhow::bail!("The desktop shortcut could not be set aside")
}

/// Throw a staged file away, and the private directory that held it.
#[cfg(not(windows))]
fn discard(staged: &Staged) -> Result<()> {
    crate::fsx::remove_file_if_present(&staged.path)?;
    if let Some(holder) = &staged.holder {
        let _ = fs::remove_dir(holder);
    }
    Ok(())
}

/// Move a file onto a place without replacing what is there. A link is the
/// no-replace primitive that also exists where the rename flag is refused.
#[cfg(unix)]
fn publish_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    // Through the syscall helper, not glibc's `renameat2` wrapper: the AppImage
    // release links at glibc 2.27, which predates it.
    match crate::fsx::rename_new(from, to) {
        Ok(()) => Ok(()),
        Err(error) if no_replace_unsupported(&error) => {
            fs::hard_link(from, to)?;
            fs::remove_file(from)?;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Put a staged file back where it was, never overwriting a new occupant: if one is
/// there, the file that changed is kept under a name of its own.
#[cfg(all(unix, not(windows)))]
fn restore_taken(staged: &Staged, to: &Path) -> Result<()> {
    match publish_no_replace(&staged.path, to) {
        Ok(()) => {
            if let Some(holder) = &staged.holder {
                let _ = fs::remove_dir(holder);
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => keep_beside(staged, to),
        Err(error) => Err(error).with_context(|| {
            format!(
                "The desktop shortcut could not be put back; it is still at {}",
                home::display(&staged.path)
            )
        }),
    }
}

/// Keep a staged file beside the slot under a name of its own, without replacing
/// anything, and say where. If it cannot be moved, say where it still is.
#[cfg(not(windows))]
fn keep_beside(staged: &Staged, to: &Path) -> Result<()> {
    for _ in 0..3 {
        let kept = to.with_file_name(staged_name(to, "kept", false));
        match publish_no_replace(&staged.path, &kept) {
            Ok(()) => {
                if let Some(holder) = &staged.holder {
                    let _ = fs::remove_dir(holder);
                }
                return Err(anyhow::anyhow!(
                    "Another file took the desktop slot, so the one that changed is kept as {}",
                    home::display(&kept)
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "The other desktop file could not be kept; it is still at {}",
                        home::display(&staged.path)
                    )
                });
            }
        }
    }
    Err(anyhow::anyhow!(
        "The other desktop file could not be kept; it is still at {}",
        home::display(&staged.path)
    ))
}

/// A folder with every symlink resolved, including one that does not exist yet: the
/// nearest folder that does is resolved and the rest is put back on the end. Two
/// spellings of one folder then compare equal whether or not a file is in it.
/// (Only the desktop shortcut asks this: the menu entry has no second folder.)
#[cfg(not(windows))]
fn resolved_dir(path: &Path) -> Option<PathBuf> {
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        if let Ok(found) = current.canonicalize() {
            let mut out = found;
            for part in missing.iter().rev() {
                out.push(part);
            }
            return Some(out);
        }
        missing.push(current.file_name()?.to_os_string());
        current = current.parent()?;
    }
}

fn same_program(left: &Path, right: &Path) -> bool {
    left == right
        || left
            .canonicalize()
            .ok()
            .zip(right.canonicalize().ok())
            .is_some_and(|(left, right)| left == right)
}

fn quote_desktop(path: &Path) -> Result<String> {
    let value = path
        .to_str()
        .context("The launcher path cannot be written in a desktop entry")?;
    ensure!(
        !value.contains(['\n', '\r']),
        "The launcher path contains a line break"
    );
    let mut quoted = String::from("\"");
    for c in value.chars() {
        match c {
            '"' | '$' | '`' => {
                quoted.push('\\');
                quoted.push(c);
            }
            '\\' => quoted.push_str(r"\\"),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(c),
        }
    }
    quoted.push('"');
    Ok(quoted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_launcher_entry_can_move_without_touching_the_game_shortcut() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let menu = Menu::in_directory(tmp.path());
        let game = tmp.path().join("applications/longshot.desktop");
        fs::create_dir_all(game.parent().unwrap())?;
        fs::write(&game, "game shortcut")?;
        let old = tmp.path().join("old.AppImage");
        let moved = tmp.path().join("new 100%.AppImage");
        menu.install(&old)?;
        assert_eq!(menu.installed_target().as_ref(), Some(&old));
        menu.install(&moved)?;
        assert_eq!(
            fs::read(&menu.icon)?,
            include_bytes!("../assets/YeetShot-hero.png")
        );
        assert_eq!(menu.installed_target().as_ref(), Some(&moved));
        assert!(fs::read_to_string(&menu.entry)?.contains("100%%.AppImage"));
        assert!(menu.remove_for(&old).is_err());
        assert!(menu.register_install(&old, &[]).is_err());
        assert!(menu.belongs_to(&moved));
        menu.remove_for(&moved)?;
        assert_eq!(fs::read_to_string(game)?, "game shortcut");
        // The icon is shared with the desktop shortcut and with any later entry, so
        // removing the menu entry leaves it in place.
        assert!(menu.icon.exists());
        Ok(())
    }

    #[test]
    fn desktop_strings_round_trip_their_escapes() {
        for value in [
            "/tmp/plain.AppImage",
            "/tmp/back\\slash.AppImage",
            "/tmp/Cr\u{e8}me br\u{fb}l\u{e9}e.AppImage",
            "/tmp/tab\there.AppImage",
        ] {
            assert_eq!(desktop_string_unescape(&desktop_string(value)), value);
        }
        assert!(desktop_string("/a\\b").contains(r"\\"));
    }

    #[test]
    fn only_the_main_group_exec_decides_what_an_entry_starts() {
        let with_action = parse_entry(
            "[Desktop Entry]\nType=Application\nExec=\"/opt/other\"\n[Desktop Action new]\nExec=\"/opt/longshot\"\n",
        );
        assert_eq!(
            entry_program(&with_action),
            Some(PathBuf::from("/opt/other"))
        );
        let duplicate = parse_entry(
            "[Desktop Entry]\nType=Application\nExec=\"/opt/other\"\nExec=\"/opt/longshot\"\n",
        );
        assert_eq!(entry_program(&duplicate), None);
        let dbus = parse_entry(
            "[Desktop Entry]\nType=Application\nDBusActivatable=true\nExec=\"/opt/longshot\"\n",
        );
        assert_eq!(entry_program(&dbus), None);
        let link = parse_entry(
            "[Desktop Entry]\nType=Link\nURL=https://example.com\nExec=\"/opt/longshot\"\n",
        );
        assert_eq!(entry_program(&link), None);
        let spaced =
            parse_entry("[Desktop Entry]\nType = Application \nExec = \"/opt/longshot\" \n");
        assert_eq!(entry_program(&spaced), Some(PathBuf::from("/opt/longshot")));
    }

    #[cfg(not(windows))]
    #[test]
    fn a_shortcut_follows_the_launcher_when_it_moves() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let desktop = tmp.path().join("Desktop");
        let data = tmp.path().join("data");
        fs::create_dir_all(&desktop)?;
        let shortcut = Shortcut::in_directories(&desktop, &data);
        let installed = tmp.path().join("installed/LongshotLauncher.AppImage");
        let portable = tmp.path().join("portable/LongshotLauncher.AppImage");
        shortcut.register(&installed)?;
        // The move rewrites the entry at the new place, keeping its mode.
        shortcut.take_over(&installed, &portable)?;
        assert!(shortcut.belongs_to(&portable));
        assert!(!shortcut.belongs_to(&installed));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&shortcut.entry)?.permissions().mode();
            assert_eq!(mode & 0o777, 0o744);
        }
        // Nothing on the desktop: nothing to take over, and nothing is created.
        shortcut.remove_for(&portable)?;
        shortcut.take_over(&installed, &portable)?;
        assert!(!shortcut.entry.exists());
        // A file that starts something else is left exactly as it is.
        let other = tmp.path().join("other.AppImage");
        let foreign = entry_text(&other, &shortcut.icon)?;
        fs::write(&shortcut.entry, &foreign)?;
        shortcut.take_over(&installed, &portable)?;
        assert_eq!(fs::read_to_string(&shortcut.entry)?, foreign);
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn an_entry_with_an_escape_that_reads_differently_is_not_ours() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let desktop = tmp.path().join("Desktop");
        fs::create_dir_all(&desktop)?;
        let shortcut = Shortcut::in_directories(&desktop, &tmp.path().join("d"));
        let program = tmp.path().join("Longshot.AppImage");
        // Two file-layer backslashes before `e` are one command-layer backslash, which
        // the shells keep: this entry starts a path that is not the launcher's.
        let text = format!(
            "[Desktop Entry]\nType=Application\nName=Longshot Launcher\nExec=\"{}\\\\eAppImage\"\n",
            program.display()
        );
        fs::write(&shortcut.entry, &text)?;
        assert!(!shortcut.belongs_to(&program));
        // A bare command name is resolved by the shell, so it proves nothing either.
        fs::write(
            &shortcut.entry,
            "[Desktop Entry]\nType=Application\nExec=longshot-launcher\n",
        )?;
        assert!(!shortcut.belongs_to(&program));
        Ok(())
    }

    #[test]
    fn an_entry_that_starts_a_longer_name_is_not_claimed() {
        // `"x"-y` starts `x-y` for the shells, so the prefix is not this program.
        let longer = parse_entry(
            "[Desktop Entry]\nType=Application\nExec=\"/opt/Longshot.AppImage\"-evil\n",
        );
        assert_eq!(entry_program(&longer), None);
        // A value carrying only the command layer is not a format any writer of this
        // launcher produced: it is read as it stands, not guessed the other way.
        let single =
            parse_entry("[Desktop Entry]\nType=Application\nExec=\"/opt/odd\\tmpath.AppImage\"\n");
        assert_eq!(
            entry_program(&single),
            Some(PathBuf::from("/opt/odd\tmpath.AppImage"))
        );
        // A whole value: the executable, then an argument.
        let argued = parse_entry(
            "[Desktop Entry]\nType=Application\nExec=\"/opt/Longshot.AppImage\" --install\n",
        );
        assert_eq!(
            entry_program(&argued),
            Some(PathBuf::from("/opt/Longshot.AppImage"))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_quarantined_stranger_is_put_back_or_kept_beside() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let slot = tmp.path().join("longshot-launcher.desktop");
        let path = tmp.path().join(staged_name(&slot, "removing", true));
        fs::write(&path, "stranger")?;
        let taken = Staged { path, holder: None };
        // Nothing took the slot: the file goes back where it was.
        restore_taken(&taken, &slot)?;
        assert_eq!(fs::read_to_string(&slot)?, "stranger");
        // A new occupant wins the slot; the stranger is kept beside it, not deleted.
        fs::write(&taken.path, "stranger two")?;
        fs::write(&slot, "occupant")?;
        let error = restore_taken(&taken, &slot).unwrap_err();
        assert!(format!("{error:#}").contains("kept as"), "{error:#}");
        assert_eq!(fs::read_to_string(&slot)?, "occupant");
        assert!(!taken.path.exists());
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn removal_and_restore_work_without_a_no_replace_rename() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let slot = tmp.path().join("longshot-launcher.desktop");
        fs::write(&slot, "an entry")?;
        // A filesystem that refuses the flag: the file goes into a private directory
        // of its own, which cannot collide with anything.
        let staged = stage_aside(&slot, "removing", true)?.expect("a file to take aside");
        assert!(!slot.exists());
        assert_eq!(fs::read_to_string(&staged.path)?, "an entry");
        let holder = staged.holder.clone().expect("a private directory");
        assert!(holder.is_dir());
        // It goes back the same way, and the directory goes with it.
        restore_taken(&staged, &slot)?;
        assert_eq!(fs::read_to_string(&slot)?, "an entry");
        assert!(!holder.exists());
        // Taking it aside twice over an occupied slot keeps the stranger.
        let staged = stage_aside(&slot, "removing", true)?.expect("a file to take aside");
        fs::write(&slot, "occupant")?;
        let error = restore_taken(&staged, &slot).unwrap_err();
        assert!(format!("{error:#}").contains("kept as"), "{error:#}");
        assert_eq!(fs::read_to_string(&slot)?, "occupant");
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn relocation_leaves_a_bare_command_entry_alone() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let desktop = tmp.path().join("Desktop");
        fs::create_dir_all(&desktop)?;
        let shortcut = Shortcut::in_directories(&desktop, &tmp.path().join("data"));
        let installed = tmp.path().join("installed/LongshotLauncher.AppImage");
        let portable = tmp.path().join("portable/LongshotLauncher.AppImage");
        // The old program's own file name as a bare command: the shell resolves it, so
        // this entry is not proof that it starts the old program.
        fs::write(
            &shortcut.entry,
            "[Desktop Entry]\nType=Application\nName=Longshot\nExec=LongshotLauncher.AppImage\n",
        )?;
        let before = fs::read(&shortcut.entry)?;
        shortcut.take_over(&installed, &portable)?;
        assert_eq!(fs::read(&shortcut.entry)?, before);
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn relocation_keeps_the_entry_when_the_replacement_cannot_be_written() -> Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir()?;
        let desktop = tmp.path().join("Desktop");
        fs::create_dir_all(&desktop)?;
        let shortcut = Shortcut::in_directories(&desktop, &tmp.path().join("data"));
        let installed = tmp.path().join("installed/LongshotLauncher.AppImage");
        shortcut.register(&installed)?;
        let before = fs::read(&shortcut.entry)?;
        // A path that cannot be written into a desktop entry at all.
        let unwritable = tmp
            .path()
            .join(std::ffi::OsStr::from_bytes(b"bad\xff.AppImage"));
        assert!(shortcut.take_over(&installed, &unwritable).is_err());
        // Validated before anything moved: the player's entry is untouched.
        assert_eq!(fs::read(&shortcut.entry)?, before);
        assert!(shortcut.belongs_to(&installed));
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn desktop_shortcut_round_trips_awkward_paths() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let desktop = tmp.path().join("Desktop");
        fs::create_dir_all(&desktop)?;
        let shortcut = Shortcut::in_directories(&desktop, &tmp.path().join("data"));
        for name in [
            "back\\slash.AppImage",
            "quote\"d.AppImage",
            "dollar$.AppImage",
            "percent%.AppImage",
            "tab\there.AppImage",
        ] {
            let program = tmp.path().join(name);
            shortcut.register(&program)?;
            assert!(shortcut.belongs_to(&program), "{name}");
            let text = read_bounded(&shortcut.entry, false).unwrap();
            assert_eq!(entry_program(&parse_entry(&text)), Some(program.clone()));
            shortcut.remove_for(&program)?;
            assert!(!shortcut.entry.exists(), "{name}");
        }
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn a_pipe_in_the_slot_is_not_taken_for_an_entry() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let desktop = tmp.path().join("Desktop");
        fs::create_dir_all(&desktop)?;
        let shortcut = Shortcut::in_directories(&desktop, &tmp.path().join("data"));
        let name = std::ffi::CString::new(shortcut.entry.as_os_str().as_encoded_bytes())?;
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);
        // Reading it would block; it is rejected without being opened.
        assert!(!shortcut.belongs_to(Path::new("/opt/longshot")));
        assert!(shortcut.register(Path::new("/opt/longshot")).is_err());
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn an_owned_entry_is_repaired_but_never_replaced() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir()?;
        let desktop = tmp.path().join("Desktop");
        fs::create_dir_all(&desktop)?;
        let shortcut = Shortcut::in_directories(&desktop, &tmp.path().join("data"));
        let program = tmp.path().join("Longshot.AppImage");
        shortcut.register(&program)?;
        // A copy restored without its execute bit is repaired, not rewritten.
        fs::set_permissions(&shortcut.entry, fs::Permissions::from_mode(0o644))?;
        shortcut.register(&program)?;
        let mode = fs::metadata(&shortcut.entry)?.permissions().mode() & 0o777;
        assert_eq!(mode & 0o100, 0o100, "mode {mode:o}");
        // An older entry of ours with other contents is left for the player to remove.
        let stale = fs::read_to_string(&shortcut.entry)?
            .replace("Name=Longshot Launcher", "Name=Longshot Launcher (old)");
        fs::write(&shortcut.entry, &stale)?;
        assert!(shortcut.belongs_to(&program));
        let error = shortcut.register(&program).unwrap_err();
        assert!(
            format!("{error:#}").contains("Remove or rename"),
            "{error:#}"
        );
        assert_eq!(fs::read_to_string(&shortcut.entry)?, stale);
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn a_long_entry_stays_owned_and_removable() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let desktop = tmp.path().join("Desktop");
        fs::create_dir_all(&desktop)?;
        let mut deep = tmp.path().join("data");
        for step in 0..30 {
            deep.push(format!("{step:02}-{}", "b".repeat(85)));
        }
        let program = deep.join("Longshot Launcher.AppImage");
        fs::create_dir_all(program.parent().unwrap())?;
        let shortcut = Shortcut::in_directories(&desktop, &deep);
        shortcut.register(&program)?;
        let size = fs::metadata(&shortcut.entry)?.len() as usize;
        assert!(size > 8192, "the fixture entry is {size} bytes");
        assert!(size <= ENTRY_LIMIT);
        assert!(shortcut.belongs_to(&program));
        shortcut.remove_for(&program)?;
        Ok(())
    }

    /// The `Exec` value the earlier writer produced: four backslashes for a literal
    /// one, two before a quote, dollar sign or backtick, and a doubled percent.
    #[cfg(unix)]
    fn legacy_exec(path: &Path) -> String {
        let mut quoted = String::from("\"");
        for c in path.to_str().unwrap().chars() {
            match c {
                '"' | '$' | '`' => {
                    quoted.push_str("\\\\");
                    quoted.push(c);
                }
                '\\' => quoted.push_str("\\\\\\\\"),
                '%' => quoted.push_str("%%"),
                _ => quoted.push(c),
            }
        }
        quoted.push('"');
        quoted
    }

    // A backslash is a path separator on Windows, so this fixture is Unix only.
    #[cfg(unix)]
    #[test]
    fn a_menu_entry_written_before_the_string_layer_is_still_ours() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let menu = Menu::in_directory(tmp.path());
        fs::create_dir_all(tmp.path().join("applications"))?;
        let program = tmp.path().join("odd\\tmpath.AppImage");
        fs::write(&program, b"#!/bin/sh\n")?;
        // The earlier writer put the path in `TryExec` as it stood and quoted it in
        // `Exec` with its own escaping; the current reader decodes the same value.
        let legacy = format!(
            "[Desktop Entry]\nType=Application\nName=Longshot Launcher\nExec={}\nTryExec={}\nIcon={}\n",
            legacy_exec(&program),
            program.display(),
            menu.icon.display()
        );
        fs::write(&menu.entry, legacy)?;
        assert_eq!(menu.installed_target(), Some(program.clone()));
        assert!(menu.belongs_to(&program));
        menu.register_install(&program, &[])?;
        assert!(menu.belongs_to(&program));
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn desktop_shortcut_starts_this_program_and_keeps_a_foreign_file() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let desktop = tmp.path().join("Desktop");
        let data = tmp.path().join("data");
        fs::create_dir_all(&desktop)?;
        let shortcut = Shortcut::in_directories(&desktop, &data);
        let program = tmp.path().join("Longshot Launcher.AppImage");
        shortcut.register(&program)?;
        assert!(shortcut.belongs_to(&program));
        assert!(crate::players::is_file(&shortcut.icon));
        let text = fs::read_to_string(&shortcut.entry)?;
        assert_eq!(entry_program(&parse_entry(&text)), Some(program.clone()));
        assert!(text.contains("Name=Longshot Launcher"));
        assert!(text.contains(&format!("Exec=\"{}\"", program.display())));
        assert!(text.contains(&format!("Icon={}", shortcut.icon.display())));
        // The desktop shells offer to start an entry only when it is executable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&shortcut.entry)?.permissions().mode();
            assert_eq!(mode & 0o777, 0o744);
        }
        // One of ours is rewritten in place.
        shortcut.register(&program)?;
        assert!(shortcut.belongs_to(&program));

        // A file that starts something else is never replaced: `Exec` decides, not
        // `TryExec`, which can name this program while the entry runs another.
        let other = tmp.path().join("other.AppImage");
        let foreign = entry_text(&other, &shortcut.icon)?.replace(
            &format!("TryExec={}", other.display()),
            &format!("TryExec={}", program.display()),
        );
        fs::write(&shortcut.entry, &foreign)?;
        assert!(!shortcut.belongs_to(&program));
        assert!(shortcut.register(&program).is_err());
        assert!(shortcut.remove_for(&program).is_err());
        assert_eq!(fs::read_to_string(&shortcut.entry)?, foreign);
        // A file only another program owns can be removed by that program.
        shortcut.remove_for(&other)?;
        assert!(!shortcut.entry.exists());
        // Removing takes the entry only: the menu entry still uses the icon.
        assert!(crate::players::is_file(&shortcut.icon));

        // A symlink in the slot is someone else's arrangement, even when it leads to
        // an entry that starts this program.
        let elsewhere = tmp.path().join("elsewhere.desktop");
        fs::write(&elsewhere, entry_text(&program, &shortcut.icon)?)?;
        std::os::unix::fs::symlink(&elsewhere, &shortcut.entry)?;
        assert!(!shortcut.belongs_to(&program));
        assert!(shortcut.register(&program).is_err());
        Ok(())
    }
}
