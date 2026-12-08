//! Per-user setup and removal. Only the installed launcher owns its uninstall entry.
use super::own_tag;
use super::shortcuts;
use super::uninstall::Placement;
use anyhow::{Context, Result};
use std::{
    env,
    ffi::OsString,
    fs, io,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::NamedTempFile;
use windows::{Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID, core::HSTRING};
use winreg::{RegKey, enums::HKEY_CURRENT_USER};

const DISPLAY: &str = "Longshot Launcher";
const ENTRY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\LongshotLauncher";
const NO_WINDOW: u32 = 0x08000000;

struct Places {
    exe: PathBuf,
    link: PathBuf,
}
impl Places {
    fn resolve() -> Result<Self> {
        Ok(Self {
            exe: crate::home::system_data_folder()?
                .join(r"Programs\LongshotLauncher\LongshotLauncher.exe"),
            link: crate::home::roaming_data_folder()?
                .join(r"Microsoft\Windows\Start Menu\Programs\Longshot Launcher.lnk"),
        })
    }

    fn register(&self, installing: bool) -> Result<()> {
        let tag = own_tag();
        let value = tag.trim_start_matches('v');
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let before: Option<String> = hkcu
            .open_subkey(ENTRY)
            .ok()
            .and_then(|key| key.get_value("DisplayVersion").ok());
        // An interrupted install can leave the program in place before its
        // shortcuts or uninstall entry exist. Its next start completes registration.
        if installing || before.as_deref() != Some(value) {
            shortcuts::write(
                &self.link,
                &self.exe,
                "",
                DISPLAY,
                shortcuts::LAUNCHER_ID,
                0,
            )?;
            shortcuts::refresh_game(&self.exe, true)?;
            shortcuts::refresh_icons(&self.exe, &self.link);
        }
        let (key, _) = hkcu.create_subkey(ENTRY)?;
        let exe = self.exe.to_string_lossy();
        let command = format!("\"{exe}\" --uninstall");
        for (name, value) in [
            ("DisplayName", DISPLAY),
            ("DisplayVersion", value),
            ("Publisher", "Magic Bean"),
            ("DisplayIcon", &format!("{exe},0")),
            (
                "InstallLocation",
                &*self.exe.parent().unwrap().to_string_lossy(),
            ),
            ("UninstallString", &command),
            (
                "URLInfoAbout",
                "https://git.magicbean.dev/MagicBeanDev/LongshotLauncher",
            ),
        ] {
            key.set_value(name, &value)?;
        }
        key.set_value("NoModify", &1u32)?;
        key.set_value("NoRepair", &1u32)?;
        key.set_value(
            "EstimatedSize",
            &((fs::metadata(&self.exe)?.len() / 1024).min(u32::MAX as u64) as u32),
        )?;
        Ok(())
    }

    fn installed_order(&self) -> Option<std::cmp::Ordering> {
        let installed: Option<String> = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(ENTRY)
            .ok()
            .and_then(|key| key.get_value("DisplayVersion").ok());
        let stored = installed?;
        let tag = if let Some(s) = stored.strip_prefix("Nightly ") {
            format!("nightly-{}", s.replace(" · ", "-"))
        } else if stored.starts_with("nightly-") {
            stored
        } else {
            format!("v{stored}")
        };
        super::installed_order(&tag, own_tag())
    }

    fn install(&self, source: &Path) -> Result<()> {
        let dest = self.exe.parent().context("Missing install folder.")?;
        fs::create_dir_all(dest)?;
        if !same_file(source, &self.exe) {
            let mut temp = NamedTempFile::new_in(dest)?;
            io::copy(&mut fs::File::open(source)?, temp.as_file_mut())?;
            temp.as_file().sync_all()?;
            temp.persist(&self.exe)?;
        }
        self.register(true)
    }

    /// The Start menu shortcut and the Apps & features entry of this installation.
    fn unregister(&self) -> Result<()> {
        if self.link.is_file() && shortcuts::owns(&self.link, &self.exe).unwrap_or(false) {
            crate::fsx::remove_file_if_present(&self.link)?;
        }
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        match hkcu.delete_subkey_all(ENTRY) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
}

fn powershell(exe: &Path, script: &str) -> Result<Command> {
    let system =
        PathBuf::from(env::var_os("SystemRoot").context("Missing Windows system folder.")?);
    let mut cmd = Command::new(system.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"));
    cmd.creation_flags(NO_WINDOW)
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("LONGSHOT_SETUP_EXE", exe);
    Ok(cmd)
}

/// What the launcher registered for `current`: the game's shortcuts that start it, and for the installed launcher its
/// Start menu shortcut and Apps & features entry. Each failure is collected; the rest still goes.
pub(super) fn unregister(current: &Path, copy: Placement, failed: &mut Vec<anyhow::Error>) {
    if let Err(error) = shortcuts::refresh_game(current, false) {
        failed.push(error.context("A Longshot shortcut is still there."));
    }
    if copy == Placement::Installed
        && let Err(error) = Places::resolve().and_then(|places| places.unregister())
    {
        failed.push(
            error.context("The Start menu shortcut or the Apps & features entry is still there."),
        );
    }
}

/// The running program, deleted once this process has exited; the installed launcher's folder too when nothing else
/// is in it. A portable copy's folder holds its Longshot folder and stays.
pub(super) fn delete_program(current: &Path, copy: Placement) -> Result<()> {
    powershell(
        current,
        r#"
Wait-Process -Id $env:LONGSHOT_SETUP_PID -ErrorAction SilentlyContinue
for ($i = 0; $i -lt 20 -and (Test-Path -LiteralPath $env:LONGSHOT_SETUP_EXE); $i++) {
    Remove-Item -LiteralPath $env:LONGSHOT_SETUP_EXE -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 250
}
if ($env:LONGSHOT_SETUP_FOLDER -eq "1") {
    $dir = [IO.Path]::GetDirectoryName($env:LONGSHOT_SETUP_EXE)
    if (-not (Get-ChildItem -LiteralPath $dir -Force)) { [IO.Directory]::Delete($dir) }
}
"#,
    )?
    .env("LONGSHOT_SETUP_PID", std::process::id().to_string())
    .env(
        "LONGSHOT_SETUP_FOLDER",
        if copy == Placement::Installed {
            "1"
        } else {
            "0"
        },
    )
    .spawn()
    .context("The launcher's program could not be deleted. Delete it by hand.")?;
    Ok(())
}

pub(super) fn installed_program() -> Result<PathBuf> {
    Ok(Places::resolve()?.exe)
}

/// This running copy is the installed launcher, the one copy that can uninstall itself.
pub(super) fn is_installed(current: &Path) -> bool {
    Places::resolve().is_ok_and(|places| same_file(current, &places.exe))
}

/// The installed program moved: its game shortcuts were already taken over by the new copy.
pub(super) fn forget(program: &Path) -> Result<()> {
    let places = Places::resolve()?;
    if same_file(program, &places.exe) {
        places.unregister()?;
    }
    Ok(())
}

pub(super) fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => {
            a == b
                || a.to_string_lossy()
                    .eq_ignore_ascii_case(&b.to_string_lossy())
        }
        _ => false,
    }
}

pub(super) fn startup(current: &Path, args: &[OsString]) -> Result<bool> {
    // The game's Start menu tile has the same executable but its own AppUserModelID.
    unsafe {
        let _ = SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(shortcuts::LAUNCHER_ID));
    }
    let places = Places::resolve()?;
    let install = args.iter().any(|s| s == "--install");
    if same_file(current, &places.exe) {
        places.register(install)?;
        return Ok(false);
    }
    if !install && crate::home::portable_at(current) && !args.iter().any(|s| s == "--play") {
        let _ = shortcuts::refresh_desktop(current, None);
    }
    super::first_launch(
        current,
        &places.exe,
        args,
        places.exe.is_file(),
        places.installed_order(),
        || places.install(current),
    )
}
