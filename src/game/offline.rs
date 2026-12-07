//! Offline: a builder the player downloaded from Longshot's releases page themselves, picked from disk. It goes where a
//! download of its release goes, with the record a download writes, so the Build page's preload and the install take it
//! as they take a prefetched download, with no network. Its version is the file's own (its `info`), never its name.
use super::{
    builder_cli,
    channel::Channel,
    jobs::SharedWork,
    process::{Cancel, Context, executable},
    releases::{self, PLATFORM, RELEASE_RECORD},
    versions::valid_name,
    wizard,
};
use crate::{Game, MainWindow, fsx, home};
use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use slint::ComponentHandle;
use std::{fs, io::Read, io::Write, path::Path, time::Duration};

/// The track's name, as the menus and `Game.track` have it.
pub(super) const TRACK: &str = "Offline";
/// The largest file taken as a builder (a release's is about 200 MB).
const MAX_SIZE: u64 = 16 << 30;

/// The system's file picker, for the builder file.
fn choose() -> Option<std::path::PathBuf> {
    let dialog =
        rfd::FileDialog::new().set_title(crate::i18n::now("Choose the builder you downloaded"));
    if cfg!(windows) {
        dialog.add_filter("Longshot builder", &["exe"]).pick_file()
    } else {
        dialog.pick_file()
    }
}

/// Pick file, in the Offline dialog: the file chosen, checked and placed on a thread of its own; then the version is the
/// Build page's (from the Add version menu: the Build page opened on it).
pub(super) fn pick(ui: &MainWindow, home_dir: &Path, work: &SharedWork) -> Result<()> {
    let g = ui.global::<Game>();
    if g.get_offline_busy() {
        return Ok(());
    }
    // (what stops it before the check is said in the dialog, not on the page behind it)
    let ready = || -> Result<Context> {
        ensure!(!g.get_busy(), "Wait for the current operation to finish.");
        Context::load(home_dir)
    };
    let ctx = match ready() {
        Ok(ctx) => ctx,
        Err(e) => {
            g.set_offline_note(format!("{e:#}").into());
            return Ok(());
        }
    };
    let Some(file) = choose() else { return Ok(()) };
    g.set_offline_busy(true);
    g.set_offline_note(crate::i18n::now("Checking the builder…").into());
    let (weak, home_dir, state) = (ui.as_weak(), home_dir.to_owned(), work.clone());
    // (one of the launcher's own workers: cancelled and waited for when it closes, so no copy is left half made)
    super::preload::spawn(work, Cancel::default(), move |cancel| {
        let work = state;
        let result = place(&ctx, &file, &cancel);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let g = ui.global::<Game>();
            g.set_offline_busy(false);
            match result {
                Ok(tag) => {
                    g.set_offline_note("".into());
                    g.set_offline_tag(tag.into());
                    g.set_offline_dialog(false);
                    if g.get_offline_from_menu() {
                        if let Err(e) = wizard::open(
                            &ui,
                            &home_dir,
                            &work,
                            wizard::Install::Channel(TRACK.into()),
                        ) {
                            g.set_status(format!("{e:#}").into());
                            g.set_status_error(true);
                        }
                    } else {
                        // (the Build page's Channel on Offline already: its builder now there to prepare)
                        g.set_track(TRACK.into());
                        g.set_step(crate::GameStep::Files);
                        g.set_warning("".into());
                        g.set_pending_tag("".into());
                        g.set_source_approved(false);
                        g.invoke_prepare_tools();
                    }
                }
                Err(e) => g.set_offline_note(format!("{e:#}").into()),
            }
        });
    });
    Ok(())
}

/// `file` placed as its release's download: copied into the builder cache, asked what it is (`info`), and moved into
/// that release's download folder with its record. Its tag, from the file itself.
pub(super) fn place(ctx: &Context, file: &Path, cancel: &Cancel) -> Result<String> {
    // (the library's lease, as a builder download takes it: no folder move while the cache is written)
    let _lease = super::prune::fetch_lease(&ctx.home, cancel)?;
    place_with(ctx, file, cancel, |exe| {
        builder_cli::info(ctx, exe, Duration::from_secs(90), cancel)
            .context("This file did not run as Longshot's builder. Pick the builder you downloaded from the releases page.")
    })
}

fn place_with(
    ctx: &Context,
    file: &Path,
    cancel: &Cancel,
    info: impl FnOnce(&Path) -> Result<Value>,
) -> Result<String> {
    let meta =
        fs::metadata(file).with_context(|| format!("Could not open {}.", home::display(file)))?;
    ensure!(
        meta.is_file(),
        "Pick the builder file itself, not a folder."
    );
    ensure!(
        (1..=MAX_SIZE).contains(&meta.len()),
        "{} is not Longshot's builder.",
        home::display(file)
    );
    let root = releases::downloads_root(ctx)?;
    fs::create_dir_all(&root)?;
    // (a copy, asked and kept: the file run is the file installed, made executable here, the player's left as it is)
    let staged = tempfile::Builder::new()
        .prefix(".offline-")
        .tempdir_in(&root)?;
    let exe = staged.path().join(executable());
    let (size, sha256) = copy_hashed(file, &exe, cancel)?;
    {
        #[cfg_attr(not(windows), allow(unused_mut))]
        // (read and written: Windows' mark reads the program's header before it writes)
        let mut copy = fs::OpenOptions::new().read(true).write(true).open(&exe)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            copy.set_permissions(fs::Permissions::from_mode(0o755))?;
        }
        #[cfg(windows)]
        super::windowed::mark_private_copy(&mut copy)?;
        copy.sync_all()?;
    }
    cancel.check()?;
    let tag = release_of(&info(&exe)?)?;
    cancel.check()?;
    let dest = releases::download_folder(ctx, &tag)?;
    fs::create_dir_all(&dest)?;
    // (the preload, a check or a second launcher may be fetching this release now: its lock, as theirs)
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dest.join(super::library::FETCH_LOCK))?;
    let _lease = loop {
        cancel.check()?;
        match lock.try_lock() {
            Ok(()) => break fsx::FileLease(lock),
            Err(fs::TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(100)),
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    };
    // (that release's builder there already, downloaded or picked before: kept)
    if !dest.join(executable()).is_file() {
        let name = file
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(executable());
        let record = json!({
            "v": 1,
            "version": tag,
            "platform": PLATFORM,
            "channel": Channel::of(&tag).registry_name(),
            "full": {"name": name, "size": size, "sha256": sha256},
            "stamps": {},
            "program": executable(),
            "offline": true,
        });
        home::write_json(&dest.join(RELEASE_RECORD), &record)?;
        fs::rename(&exe, dest.join(executable()))?;
    }
    Ok(tag)
}

/// The tag of the release a builder's `info` answer says it is: one of this launcher's protocol, for this system, a
/// stable or nightly release (not a developer's or a source build's builder).
pub(super) fn release_of(info: &Value) -> Result<String> {
    ensure!(
        builder_cli::info_protocol(info) == Some(builder_cli::PROTOCOL),
        "This builder does not work with this version of the launcher. Download a current one from the releases page, or update the launcher."
    );
    ensure!(
        info["platform"] == PLATFORM,
        "This builder is for another system. Download the {} one.",
        if cfg!(windows) { "Windows" } else { "Linux" }
    );
    let tag = info["version"]["tag"]
        .as_str()
        .filter(|tag| {
            // (a `-dirty` nightly: a developer's build of it, not the release)
            valid_name(tag)
                && !tag.ends_with("-dirty")
                && !Channel::of(tag).is_source()
                && super::selectable_release(tag)
        })
        .context(
            "This builder is not one of Longshot's releases. Download one from the releases page.",
        )?;
    Ok(tag.to_owned())
}

/// `from` copied to `to` (made anew), its size and SHA-256 (lower-case hex) as read.
fn copy_hashed(from: &Path, to: &Path, cancel: &Cancel) -> Result<(u64, String)> {
    use sha2::{Digest, Sha256};
    let mut input =
        fs::File::open(from).with_context(|| format!("Could not open {}.", home::display(from)))?;
    let mut output = fs::File::create(to)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1 << 20];
    let mut size = 0_u64;
    loop {
        cancel.check()?;
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        ensure!(
            size <= MAX_SIZE,
            "{} is not Longshot's builder.",
            home::display(from)
        );
        hash.update(&buffer[..n]);
        output.write_all(&buffer[..n])?;
    }
    output.sync_all()?;
    Ok((size, format!("{:x}", hash.finalize())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(t: &Path) -> Context {
        Context {
            home: t.into(),
            settings: json!({}),
            profile: t.join("profiles/default"),
            cache: t.join("work/longshot-builder"),
        }
    }

    fn answer(tag: Option<&str>, platform: &str, protocol: u64) -> Value {
        json!({"protocol": protocol, "platform": platform, "version": {"tag": tag}})
    }

    #[test]
    fn the_version_is_the_builders_own_answer() {
        let ok = |info: &Value| release_of(info).map_err(|e| e.to_string());
        let p = builder_cli::PROTOCOL;
        assert_eq!(
            ok(&answer(Some("nightly-1276-f11da3bc"), PLATFORM, p)).unwrap(),
            "nightly-1276-f11da3bc"
        );
        assert_eq!(ok(&answer(Some("v4.1.0"), PLATFORM, p)).unwrap(), "v4.1.0");
        let other = if PLATFORM == "linux-x64" {
            "windows-x64"
        } else {
            "linux-x64"
        };
        assert!(
            ok(&answer(Some("v4.1.0"), other, p))
                .unwrap_err()
                .contains("another system")
        );
        assert!(
            ok(&answer(Some("v4.1.0"), PLATFORM, p + 1))
                .unwrap_err()
                .contains("does not work")
        );
        assert!(
            ok(&json!({"platform": PLATFORM, "version": {"tag": "v4.1.0"}}))
                .unwrap_err()
                .contains("does not work")
        );
        // (a developer's build, a source build's, a name that is no release: not a release)
        for tag in [
            None,
            Some("main-0123abcd"),
            Some("pr-12-0123abcd"),
            Some("nightly-42-0123abcd-dirty"),
            Some("../x"),
        ] {
            assert!(
                ok(&answer(tag, PLATFORM, p))
                    .unwrap_err()
                    .contains("not one of Longshot's releases"),
                "{tag:?}"
            );
        }
    }

    #[test]
    fn a_picked_builder_goes_where_its_releases_download_goes() -> Result<()> {
        let t = tempfile::tempdir()?;
        let ctx = context(t.path());
        // (a renamed file: its name is not its version)
        let file = t.path().join("builder (1)");
        fs::write(&file, b"fixture builder")?;
        let asked = std::cell::Cell::new(false);
        let tag = place_with(&ctx, &file, &Cancel::default(), |exe| {
            asked.set(true);
            assert_eq!(fs::read(exe)?, b"fixture builder");
            Ok(answer(
                Some("nightly-42-0123abcd"),
                PLATFORM,
                builder_cli::PROTOCOL,
            ))
        })?;
        assert!(asked.get());
        assert_eq!(tag, "nightly-42-0123abcd");
        let dest = releases::download_folder(&ctx, &tag)?;
        assert_eq!(fs::read(dest.join(executable()))?, b"fixture builder");
        let record = home::read_json(&dest.join(RELEASE_RECORD))?;
        assert_eq!(record["version"], tag);
        assert_eq!(record["platform"], PLATFORM);
        assert_eq!(record["channel"], "nightly");
        assert_eq!(record["program"], executable());
        assert_eq!(record["full"]["size"], 15);
        assert_eq!(
            record["full"]["sha256"],
            "cefa3d228f851fff3a2ad3013dddf0d458aa4f24c5f6e6fa22e4decd62165b79"
        );
        // (the player's file left as it was; no copy left behind in the cache)
        assert_eq!(fs::read(&file)?, b"fixture builder");
        let left: Vec<_> = fs::read_dir(releases::downloads_root(&ctx)?)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<std::io::Result<_>>()?;
        assert_eq!(left, [std::ffi::OsString::from(&tag)]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(dest.join(executable()))?.permissions().mode() & 0o111,
                0o111
            );
        }
        Ok(())
    }

    #[test]
    fn a_refused_file_leaves_nothing_behind() -> Result<()> {
        let t = tempfile::tempdir()?;
        let ctx = context(t.path());
        let file = t.path().join("longshot-builder-v4.1.0-linux-x64");
        fs::write(&file, b"not for here")?;
        let error = place_with(&ctx, &file, &Cancel::default(), |_| {
            Ok(answer(Some("v4.1.0"), "elsewhere", builder_cli::PROTOCOL))
        })
        .unwrap_err();
        assert!(error.to_string().contains("another system"), "{error}");
        assert_eq!(fs::read_dir(releases::downloads_root(&ctx)?)?.count(), 0);
        // (an empty file, a folder: refused before anything runs)
        let empty = t.path().join("empty");
        fs::write(&empty, b"")?;
        let never = |_: &Path| -> Result<Value> { panic!("not run") };
        assert!(place_with(&ctx, &empty, &Cancel::default(), never).is_err());
        assert!(place_with(&ctx, t.path(), &Cancel::default(), never).is_err());
        Ok(())
    }

    #[test]
    fn the_preload_takes_a_picked_builder_without_the_network() -> Result<()> {
        let t = tempfile::tempdir()?;
        let ctx = context(t.path());
        let file = t.path().join("downloaded");
        fs::write(&file, b"fixture builder")?;
        let tag = place_with(&ctx, &file, &Cancel::default(), |_| {
            Ok(answer(
                Some("nightly-42-0123abcd"),
                PLATFORM,
                builder_cli::PROTOCOL,
            ))
        })?;
        // (what the preload asks for: the download there already, nothing fetched)
        let exe = releases::release(&ctx, &tag, &Cancel::default(), &mut |_, _| {})?;
        assert_eq!(fs::read(exe)?, b"fixture builder");
        Ok(())
    }
}
