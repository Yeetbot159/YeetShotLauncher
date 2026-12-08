use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

pub(super) const LIBRARY: &str = "amd_fidelityfx_upscaler_vk.so";

pub(super) fn open_library(path: &Path) -> Result<File> {
    ensure!(
        !path.as_os_str().is_empty(),
        "{}",
        crate::i18n::now("Choose your Vulkan FSR 4 library")
    );
    let mut file = File::open(path).context("Could not open the FSR 4 library.")?;
    let mut magic = [0; 5];
    file.read_exact(&mut magic)
        .context("This is not a Vulkan FSR 4 library.")?;
    ensure!(
        magic == *b"\x7fELF\x02",
        "Choose a 64-bit Vulkan FSR 4 shared library."
    );
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}
fn install(library: &Path, folder: &Path) -> Result<()> {
    let target = folder.join(LIBRARY);
    ensure!(
        !super::versions::linked(&target),
        "The installed FSR library is linked."
    );
    if target.canonicalize().ok().as_ref() == Some(&library.canonicalize()?) {
        return Ok(());
    }
    let mut input = open_library(library)?;
    let mut temp = tempfile::NamedTempFile::new_in(folder)?;
    std::io::copy(&mut input, &mut temp)?;
    temp.as_file().sync_all()?;
    temp.persist(target)?;
    Ok(())
}

/// Older installations kept the library only beside the built game.
pub(super) fn library_for(version: &Path) -> Option<PathBuf> {
    let pin = version.join(LIBRARY);
    if crate::players::is_file(&pin) {
        return Some(pin);
    }
    let builds = version.join("builds");
    let default = builds.join("default");
    let legacy = default.join(LIBRARY);
    (crate::players::is_dir(&builds)
        && crate::players::is_dir(&default)
        && crate::players::is_file(&legacy))
    .then_some(legacy)
}

/// The library a new version takes, and the tag of the installed version whose copy it is when it isn't the player's
/// own pick: the pick while it is there, else the copy an installed version keeps (the default version's first), so a
/// pick moved or deleted since, or one made on the Versions page (which pins it without saving it), doesn't stop the
/// install. No copy anywhere: the pick as it is, which the build refuses.
pub(super) fn for_new_version(
    home: &Path,
    chosen: Option<&Path>,
) -> Option<(PathBuf, Option<String>)> {
    if let Some(chosen) = chosen
        && chosen.try_exists().unwrap_or(true)
    {
        return Some((chosen.to_owned(), None));
    }
    super::versions::listed(home)
        .unwrap_or_default()
        .into_iter()
        .find_map(|version| library_for(&version.folder).map(|copy| (copy, Some(version.tag))))
        .or_else(|| chosen.map(|chosen| (chosen.to_owned(), None)))
}

pub(super) fn pin(version: &Path, source: &Path) -> Result<()> {
    ensure!(
        crate::players::is_dir(version),
        "The installation folder is missing or linked."
    );
    install(source, version)
}

/// Standalone launches can find FSR beside the game after a successful build.
pub(super) fn install_for_build(version: &Path, build: &Path) -> Result<()> {
    let builds = version.join("builds");
    ensure!(
        build.parent() == Some(&builds)
            && crate::players::is_dir(version)
            && !super::versions::linked(&builds)
            && !super::versions::linked(build),
        "The FSR build folder is outside this installation or linked."
    );
    if let Some(source) = library_for(version) {
        std::fs::create_dir_all(build)?;
        install(&source, build)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_library_chosen_asks_for_one() {
        let error = open_library(Path::new("")).map(drop).unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            crate::i18n::now("Choose your Vulkan FSR 4 library")
        );
    }

    #[test]
    fn fsr_library_survives_source_removal_and_is_copied_to_the_profile_build() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let version = tmp.path().join("version");
        std::fs::create_dir(&version)?;
        let file = tmp.path().join("selected.so");
        std::fs::write(&file, b"\x7fELF\x02fixture")?;
        pin(&version, &file)?;
        std::fs::remove_file(file)?;
        let build = version.join("builds/modded");
        install_for_build(&version, &build)?;
        assert_eq!(std::fs::read(build.join(LIBRARY))?, b"\x7fELF\x02fixture");
        assert!(install_for_build(&version, tmp.path()).is_err());
        Ok(())
    }

    #[test]
    fn a_new_version_takes_an_installed_copy_when_the_chosen_library_is_gone() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().join("launcher");
        let data = tmp.path().join("data");
        crate::home::patch_settings(&home, &serde_json::json!({"dataFolder": &data}))?;
        let installed = data.join("versions/nightly-862");
        crate::game::fake_version(&installed)?;
        crate::game::describe_fake_version(&installed, "nightly-862")?;
        let chosen = tmp.path().join("Downloads").join(LIBRARY);
        std::fs::create_dir_all(chosen.parent().context("no parent")?)?;
        std::fs::write(&chosen, b"\x7fELF\x02fixture")?;
        pin(&installed, &chosen)?;

        // The pick while it is there.
        assert_eq!(
            for_new_version(&home, Some(&chosen)),
            Some((chosen.clone(), None))
        );
        // Moved or deleted since: the copy the installed version keeps, and whose it is.
        std::fs::remove_file(&chosen)?;
        let (library, kept) = for_new_version(&home, Some(&chosen)).context("no library")?;
        open_library(&library)?;
        assert_eq!(library, installed.join(LIBRARY));
        assert_eq!(kept.as_deref(), Some("nightly-862"));
        // Picked on the Versions page, which pins it without saving it: the same copy.
        assert_eq!(
            for_new_version(&home, None),
            Some((library, Some("nightly-862".to_owned())))
        );
        // A version from before the pin keeps it beside its built game.
        std::fs::remove_file(installed.join(LIBRARY))?;
        let legacy = installed.join("builds/default").join(LIBRARY);
        std::fs::write(&legacy, b"\x7fELF\x02fixture")?;
        let (library, _) = for_new_version(&home, Some(&chosen)).context("no library")?;
        assert_eq!(library, legacy);
        // No copy anywhere: the pick as it is, so the build says it can't be opened.
        std::fs::remove_file(&legacy)?;
        assert_eq!(
            for_new_version(&home, Some(&chosen)),
            Some((chosen.clone(), None))
        );
        assert!(open_library(&chosen).is_err());
        assert_eq!(for_new_version(&home, None), None);
        Ok(())
    }
}
