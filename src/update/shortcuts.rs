//! The two Start menu entries target the same executable. Windows distinguishes them by AppUserModelID.
use super::{beside, windows::same_file};
use anyhow::{Context, Result, ensure};
use std::{
    env,
    ffi::OsString,
    fs,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        Foundation::RPC_E_CHANGED_MODE,
        Storage::EnhancedStorage::PKEY_AppUserModel_ID,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize, IPersistFile, STGM_READ, StructuredStorage::PROPVARIANT,
        },
        System::Variant::VT_LPWSTR,
        UI::Shell::{
            ExtractIconExW, FOLDERID_Desktop, FOLDERID_Programs, IShellLinkW,
            PropertiesSystem::IPropertyStore, SHCNE_ASSOCCHANGED, SHCNE_UPDATEITEM,
            SHCNF_FLUSHNOWAIT, SHCNF_IDLIST, SHCNF_PATHW, SHChangeNotify, SHStrDupW, ShellLink,
        },
        UI::WindowsAndMessaging::{DestroyIcon, HICON},
    },
    core::{HSTRING, Interface},
};

pub(super) const LAUNCHER_ID: &str = "MagicBean.LongshotLauncher";
const GAME_ID: &str = "MagicBean.Longshot";
// A negative icon index selects the resource ID in launcher.rc.
const HERO_ICON_RESOURCE: i32 = -2;
const PINNED: &str = r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar";

fn with_link<T>(task: impl FnOnce(IShellLinkW) -> windows::core::Result<T>) -> Result<T> {
    // A successful CoInitializeEx is balanced after the shell interfaces drop. An existing
    // apartment of a different type belongs to our caller and can also create a ShellLink.
    unsafe {
        let initialized = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if initialized != RPC_E_CHANGED_MODE {
            initialized.ok()?;
        }
        let result = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).and_then(task);
        if initialized.is_ok() {
            CoUninitialize();
        }
        result.context("Windows could not access the shortcut.")
    }
}

pub(super) fn write(
    path: &Path,
    target: &Path,
    args: &str,
    description: &str,
    app_id: &str,
    icon: i32,
) -> Result<()> {
    fs::create_dir_all(path.parent().context("Missing shortcut directory.")?)?;
    let file = HSTRING::from(path.as_os_str());
    let folder = HSTRING::from(
        target
            .parent()
            .context("Missing launcher directory.")?
            .as_os_str(),
    );
    let exe = HSTRING::from(target.as_os_str());
    with_link(|shell| unsafe {
        shell.SetPath(&exe)?;
        shell.SetWorkingDirectory(&folder)?;
        shell.SetArguments(&HSTRING::from(args))?;
        shell.SetDescription(&HSTRING::from(description))?;
        shell.SetIconLocation(&exe, icon)?;
        let store: IPropertyStore = shell.cast()?;
        // PKEY_AppUserModel_ID requires VT_LPWSTR. SHStrDupW uses the allocator
        // that PROPVARIANT's destructor releases after the shell copies the value.
        let mut id = PROPVARIANT::default();
        let value = &mut *id.Anonymous.Anonymous;
        value.Anonymous.pwszVal = SHStrDupW(&HSTRING::from(app_id))?;
        value.vt = VT_LPWSTR;
        store.SetValue(&PKEY_AppUserModel_ID, &id)?;
        store.Commit()?;
        shell.cast::<IPersistFile>()?.Save(&file, true)
    })
}

fn game_link(desktop: bool) -> Result<PathBuf> {
    let id = if desktop {
        &FOLDERID_Desktop
    } else {
        &FOLDERID_Programs
    };
    // The Shell resolves redirected desktop and Start menu folders (including OneDrive).
    Ok(crate::home::known_folder(id)?.join("Longshot.lnk"))
}

fn shell_string(buffer: &[u16]) -> OsString {
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    OsString::from_wide(&buffer[..len])
}

fn target_of(shell: &IShellLinkW) -> windows::core::Result<PathBuf> {
    let mut buffer = vec![0; 32_768];
    unsafe { shell.GetPath(&mut buffer, std::ptr::null_mut(), 4)? }; // SLGP_RAWPATH
    Ok(PathBuf::from(shell_string(&buffer)))
}

fn icon_of(shell: &IShellLinkW) -> windows::core::Result<(PathBuf, i32)> {
    let mut buffer = vec![0; 32_768];
    let mut index = 0;
    unsafe { shell.GetIconLocation(&mut buffer, &mut index)? };
    Ok((PathBuf::from(shell_string(&buffer)), index))
}

fn link_target(path: &Path) -> Result<PathBuf> {
    let file = HSTRING::from(path.as_os_str());
    with_link(|shell| unsafe {
        shell.cast::<IPersistFile>()?.Load(&file, STGM_READ)?;
        target_of(&shell)
    })
}

pub(super) fn owns(path: &Path, exe: &Path) -> Result<bool> {
    let target = link_target(path)?;
    // Windows tracking can follow the previous launcher when it moves to .old during the swap.
    Ok(same_file(&target, exe) || same_file(&target, &beside(exe, ".old")))
}

fn change_game(path: &Path, exe: &Path, desktop: bool, enabled: bool) -> Result<()> {
    if path.try_exists()? {
        ensure!(
            owns(path, exe)?,
            "The existing shortcut belongs to another launcher."
        );
        if !enabled {
            fs::remove_file(path)?;
        }
    }
    if enabled {
        write_game(path, exe, desktop)?;
    }
    Ok(())
}

fn write_game(path: &Path, exe: &Path, desktop: bool) -> Result<()> {
    let icon = if desktop { HERO_ICON_RESOURCE } else { 0 };
    write(path, exe, "--play", "Play Longshot", GAME_ID, icon)
}

pub fn game_shortcut(desktop: bool, enabled: bool) -> Result<()> {
    change_game(&game_link(desktop)?, &env::current_exe()?, desktop, enabled)
}

pub fn has_game_shortcut(desktop: bool) -> bool {
    (|| -> Result<bool> {
        let path = game_link(desktop)?;
        Ok(path.is_file() && owns(&path, &env::current_exe()?)?)
    })()
    .unwrap_or(false)
}

fn desktop_icon_index(exe: &Path) -> i32 {
    let mut icon = HICON::default();
    unsafe {
        ExtractIconExW(
            &HSTRING::from(exe.as_os_str()),
            HERO_ICON_RESOURCE,
            Some(&mut icon),
            None,
            1,
        );
        if icon.is_invalid() {
            return 0;
        }
        let _ = DestroyIcon(icon);
    }
    HERO_ICON_RESOURCE
}

pub(super) fn refresh_desktop(exe: &Path, previous: Option<&Path>) -> Result<()> {
    let path = game_link(true)?;
    refresh_game_link(&path, exe, previous, true)
}

/// The game's desktop and Start menu shortcuts that started `previous` start `exe` now. Both are
/// tried; the first failure is returned, naming the shortcut left behind.
pub(super) fn take_over(exe: &Path, previous: &Path) -> Result<()> {
    let mut failed = None;
    for desktop in [true, false] {
        let result = game_link(desktop).and_then(|path| {
            refresh_game_link(&path, exe, Some(previous), desktop)
                .with_context(|| format!("Could not update {}.", crate::home::display(&path)))
        });
        if let Err(error) = result {
            failed.get_or_insert(error);
        }
    }
    failed.map_or(Ok(()), Err)
}

fn is_game_link(shell: &IShellLinkW) -> windows::core::Result<bool> {
    let mut arguments = vec![0; 32_768];
    unsafe {
        shell.GetArguments(&mut arguments)?;
        if shell_string(&arguments) != "--play" {
            return Ok(false);
        }
        let store: IPropertyStore = shell.cast()?;
        let property = store.GetValue(&PKEY_AppUserModel_ID)?;
        let value = &*property.Anonymous.Anonymous;
        Ok(value.vt == VT_LPWSTR
            && !value.Anonymous.pwszVal.is_null()
            && value
                .Anonymous
                .pwszVal
                .as_wide()
                .iter()
                .copied()
                .eq(GAME_ID.encode_utf16()))
    }
}

fn refresh_game_link(
    path: &Path,
    exe: &Path,
    previous: Option<&Path>,
    desktop: bool,
) -> Result<()> {
    if !path.is_file() {
        return Ok(());
    }
    let file = HSTRING::from(path.as_os_str());
    let belongs_to_launcher =
        |p: &Path| same_file(p, exe) || previous.is_some_and(|old| same_file(p, old));
    let changed = with_link(|shell| unsafe {
        let persist: IPersistFile = shell.cast()?;
        // A malformed or unreadable file has no verified owner. Leave it alone.
        if persist.Load(&file, STGM_READ).is_err() {
            return Ok(false);
        }
        let Ok(target) = target_of(&shell) else {
            return Ok(false);
        };
        if !belongs_to_launcher(&target) || !is_game_link(&shell).unwrap_or(false) {
            return Ok(false);
        }
        let Ok((icon_path, icon_index)) = icon_of(&shell) else {
            return Ok(false);
        };
        let expected_index = icon_index == 0 || desktop && icon_index == HERO_ICON_RESOURCE;
        if !expected_index || !belongs_to_launcher(&icon_path) {
            return Ok(false);
        }
        let desired = if desktop { desktop_icon_index(exe) } else { 0 };
        let targets_current = same_file(&target, exe);
        if targets_current && same_file(&icon_path, exe) && icon_index == desired {
            return Ok(false);
        }
        // Update the existing Shell link so its working directory, hotkey and other fields survive.
        let exe = HSTRING::from(exe.as_os_str());
        if !targets_current {
            shell.SetPath(&exe)?;
        }
        shell.SetIconLocation(&exe, desired)?;
        persist.Save(&file, true)?;
        Ok(true)
    })?;
    if changed {
        unsafe {
            SHChangeNotify(
                SHCNE_UPDATEITEM,
                SHCNF_PATHW,
                Some(file.as_ptr().cast()),
                None,
            );
        }
    }
    Ok(())
}

pub(super) fn refresh_game(exe: &Path, keep: bool) -> Result<()> {
    for desktop in [true, false] {
        let path = game_link(desktop)?;
        if keep {
            refresh_game_link(&path, exe, Some(&beside(exe, ".old")), desktop)?;
        } else if path.is_file() && owns(&path, exe).unwrap_or(false) {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

/// The shortcuts among `candidates` that start `exe`: only those show its icon.
fn owned_links(exe: &Path, candidates: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    candidates
        .into_iter()
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
                && path.is_file()
                && owns(path, exe).unwrap_or(false)
        })
        .collect()
}

/// Explorer keeps the icon it last read for a program's path, and an update puts the new
/// launcher at the same path. Explorer is told that the program and the shortcuts that show
/// its icon changed (the launcher's and the game's Start menu entries, the desktop, items pinned
/// to the taskbar), and to drop the icons it holds, so they show the new launcher's icon. The
/// icon cache on disk is left alone.
pub(super) fn refresh_icons(exe: &Path, launcher_link: &Path) {
    let mut candidates = vec![launcher_link.to_owned()];
    candidates.extend([true, false].into_iter().filter_map(|d| game_link(d).ok()));
    if let Ok(entries) =
        crate::home::roaming_data_folder().and_then(|d| Ok(fs::read_dir(d.join(PINNED))?))
    {
        candidates.extend(entries.flatten().map(|entry| entry.path()));
    }
    let links = owned_links(exe, candidates);
    unsafe {
        for path in std::iter::once(exe).chain(links.iter().map(PathBuf::as_path)) {
            let path = HSTRING::from(path.as_os_str());
            SHChangeNotify(
                SHCNE_UPDATEITEM,
                SHCNF_PATHW,
                Some(path.as_ptr().cast()),
                None,
            );
        }
        SHChangeNotify(
            SHCNE_ASSOCCHANGED,
            SHCNF_IDLIST | SHCNF_FLUSHNOWAIT,
            None,
            None,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_icon(path: &Path) -> Result<(PathBuf, i32)> {
        with_link(|shell| unsafe {
            shell
                .cast::<IPersistFile>()?
                .Load(&HSTRING::from(path.as_os_str()), STGM_READ)?;
            icon_of(&shell)
        })
    }

    #[test]
    fn automatic_refresh_leaves_custom_shortcuts_byte_for_byte() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = env::current_exe()?;
        let path = dir.path().join("Longshot.lnk");
        let custom_icon = dir.path().join("custom.ico");
        fs::write(&custom_icon, b"custom desktop icon")?;
        for (arguments, app_id, icon_path, index) in [
            ("--play", GAME_ID, custom_icon.as_path(), 0),
            ("--play", GAME_ID, exe.as_path(), 1),
            ("", GAME_ID, exe.as_path(), 0),
            ("--play --different", GAME_ID, exe.as_path(), 0),
            ("--play", "Other.App", exe.as_path(), 0),
        ] {
            write(&path, &exe, arguments, "Custom shortcut", app_id, index)?;
            with_link(|shell| unsafe {
                let file = HSTRING::from(path.as_os_str());
                let persist: IPersistFile = shell.cast()?;
                persist.Load(&file, STGM_READ)?;
                shell.SetIconLocation(&HSTRING::from(icon_path.as_os_str()), index)?;
                persist.Save(&file, true)
            })?;
            let before = fs::read(&path)?;
            refresh_game_link(&path, &exe, None, true)?;
            assert_eq!(
                fs::read(&path)?,
                before,
                "{arguments:?} {app_id} {icon_path:?} {index}"
            );
        }
        Ok(())
    }

    #[test]
    fn malformed_shortcut_does_not_block_registration_or_get_rewritten() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("Longshot.lnk");
        let exe = env::current_exe()?;
        let malformed = b"not a Shell link";
        fs::write(&path, malformed)?;
        refresh_game_link(&path, &exe, Some(&beside(&exe, ".old")), true)?;
        assert_eq!(fs::read(&path)?, malformed);
        Ok(())
    }

    #[test]
    fn portable_start_updates_a_legacy_icon_once_and_preserves_link_fields() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = env::current_exe()?;
        let path = dir.path().join("Longshot.lnk");
        write(&path, &exe, "--play", "My description", GAME_ID, 0)?;
        let file = HSTRING::from(path.as_os_str());
        let working = HSTRING::from(dir.path().as_os_str());
        with_link(|shell| unsafe {
            let persist: IPersistFile = shell.cast()?;
            persist.Load(&file, STGM_READ)?;
            shell.SetWorkingDirectory(&working)?;
            shell.SetHotkey(0x024c)?;
            persist.Save(&file, true)
        })?;
        refresh_game_link(&path, &exe, None, true)?;
        assert_eq!(read_icon(&path)?, (exe.clone(), HERO_ICON_RESOURCE));
        with_link(|shell| unsafe {
            let mut text = [0; 32_768];
            shell.cast::<IPersistFile>()?.Load(&file, STGM_READ)?;
            shell.GetWorkingDirectory(&mut text)?;
            assert_eq!(PathBuf::from(shell_string(&text)), dir.path());
            text.fill(0);
            shell.GetDescription(&mut text)?;
            assert_eq!(shell_string(&text), "My description");
            assert_eq!(shell.GetHotkey()?, 0x024c);
            assert!(is_game_link(&shell)?);
            Ok(())
        })?;
        let updated = fs::read(&path)?;
        refresh_game_link(&path, &exe, None, true)?;
        assert_eq!(fs::read(&path)?, updated);
        Ok(())
    }

    #[test]
    fn upgrade_retargets_the_backup_with_desktop_and_start_menu_icon_choices() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = env::current_exe()?;
        let previous = dir.path().join("LongshotLauncher.exe.old");
        fs::write(&previous, b"backup fixture")?;
        for (desktop, index) in [(true, HERO_ICON_RESOURCE), (false, 0)] {
            let path = dir
                .path()
                .join(if desktop { "Desktop.lnk" } else { "Start.lnk" });
            write(&path, &previous, "--play", "My description", GAME_ID, 0)?;
            refresh_game_link(&path, &exe, Some(&previous), desktop)?;
            assert!(same_file(&link_target(&path)?, &exe));
            assert_eq!(read_icon(&path)?, (exe.clone(), index));
        }
        Ok(())
    }

    #[test]
    fn icons_refresh_only_on_shortcuts_that_start_the_launcher() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = env::current_exe()?;
        let other = dir.path().join("Another launcher.exe");
        fs::write(&other, b"fixture")?;
        let ours = dir.path().join("Longshot Launcher.lnk");
        let theirs = dir.path().join("Another launcher.lnk");
        let not_a_link = dir.path().join("notes.txt");
        write(&ours, &exe, "", "Longshot Launcher", LAUNCHER_ID, 0)?;
        write(
            &theirs,
            &other,
            "",
            "Another launcher",
            "Another.Launcher",
            0,
        )?;
        fs::write(&not_a_link, b"fixture")?;
        let missing = dir.path().join("Longshot.lnk");
        let candidates = [&ours, &theirs, &not_a_link, &missing].map(|p| p.to_path_buf());
        assert_eq!(owned_links(&exe, candidates), vec![ours.clone()]);
        Ok(())
    }
    #[test]
    fn only_the_desktop_game_link_uses_the_hero_icon() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = env::current_exe()?;
        for (name, desktop, expected) in [
            ("Desktop.lnk", true, HERO_ICON_RESOURCE),
            ("Start.lnk", false, 0),
        ] {
            let path = dir.path().join(name);
            change_game(&path, &exe, desktop, true)?;
            assert!(owns(&path, &exe)?);
            assert_eq!(read_icon(&path)?, (exe.clone(), expected));
        }
        Ok(())
    }

    #[test]
    fn desktop_icon_uses_default_after_restoring_a_launcher_without_hero() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let link = dir.path().join("Fixture.lnk");
        let restored = dir.path().join("LongshotLauncher.exe");
        let previous = dir.path().join("LongshotLauncher.exe.rolledback");
        fs::write(&restored, b"fixture without an icon resource")?;
        fs::write(&previous, b"backup fixture")?;
        write_game(&link, &previous, true)?;
        refresh_game_link(&link, &restored, None, true)?;
        assert_eq!(read_icon(&link)?, (previous.clone(), HERO_ICON_RESOURCE));
        refresh_game_link(&link, &restored, Some(&previous), true)?;
        assert_eq!(read_icon(&link)?, (restored.clone(), 0));
        assert!(owns(&link, &restored)?);
        Ok(())
    }

    #[test]
    fn only_our_game_link_is_changed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("Longshot.lnk");
        let exe = env::current_exe()?;
        change_game(&file, &exe, true, true)?;
        assert!(owns(&file, &exe)?);
        let other = dir.path().join("Another launcher.exe");
        fs::write(&other, b"fixture")?;
        assert!(change_game(&file, &other, true, false).is_err());
        change_game(&file, &exe, true, false)?;
        assert!(!file.exists());
        Ok(())
    }
}
