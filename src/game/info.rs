//! Most builders can describe the game that would launch for this profile. Showing the window
//! only requires a disk lookup; the capability probe updates the picker when it finishes.
use super::{
    process::{Context, executable},
    versions::Version,
};
use crate::{Game, MainWindow};
use slint::ComponentHandle;
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

struct Probe {
    version: PathBuf,
    profile: PathBuf,
    started: Instant,
    built: Option<bool>,
    game_folder: Option<PathBuf>,
}
thread_local! {static PROBE:RefCell<Option<Probe>>=const { RefCell::new(None) };}

pub fn refresh(ui: &MainWindow, home_dir: &Path, profile: &Path, version: &Version) {
    let disk_build = version.folder.join("builds/default");
    let likely_built = disk_build.is_dir();
    let g = ui.global::<Game>();
    let should_probe = PROBE.with_borrow_mut(|last| {
        if let Some(p) = last
            && p.version == version.folder
            && p.profile == profile
            && p.started.elapsed() < RECENT_PROBE
        {
            g.set_playable(p.built.unwrap_or(likely_built));
            return false;
        }
        *last = Some(Probe {
            version: version.folder.clone(),
            profile: profile.to_owned(),
            started: Instant::now(),
            built: None,
            game_folder: None,
        });
        true
    });
    if !should_probe {
        return;
    }
    g.set_playable(likely_built);
    let weak = ui.as_weak();
    let dir = home_dir.to_owned();
    let version = version.clone();
    let profile = profile.to_owned();
    thread::spawn(move || {
        let result = Context::for_profile(&dir, &profile)
            .and_then(|context| probe(&context, &version.folder));
        let Ok((present, output)) = result else {
            return;
        };
        let _ = weak.upgrade_in_event_loop(move |ui| {
            PROBE.with_borrow_mut(|last| {
                if let Some(p) = last
                    && p.version == version.folder
                    && p.profile == profile
                {
                    p.built = Some(present);
                    p.game_folder = output.is_dir().then_some(output);
                    let g = ui.global::<Game>();
                    if g.get_current_tag() == version.tag {
                        g.set_playable(present);
                    }
                }
            });
        });
    });
}

fn probe(context: &Context, version: &Path) -> anyhow::Result<(bool, PathBuf)> {
    let found = describe(
        context,
        version,
        PROBE_TIMEOUT,
        &super::process::Cancel::default(),
    )?;
    Ok((found.present, found.folder))
}

/// Whether the builder placed Streamline's runtime in this build, from its record (`longshot_build.json`).
/// "kept" (a file of the player's stopped it) and "skipped" (it failed) mean it did not.
pub(super) fn streamline_placed(record: &serde_json::Value) -> bool {
    record["streamline"] == "placed"
}

/// What `info` says of a version's game folder for a profile.
pub(super) struct Described {
    pub present: bool,
    /// Play's fast check finds it current: play starts the game with no build and no shader preparation.
    pub up_to_date: bool,
    pub folder: PathBuf,
    /// `capabilities.builder`: what the builder can do.
    pub capabilities: Vec<String>,
    /// `build.left_out`: the upscalers the build left out (its files could not be downloaded), and `build.archives`:
    /// the vendor's ZIP of each at this builder's pins (none from a builder before them).
    pub left_out: Vec<String>,
    pub archives: std::collections::BTreeMap<String, String>,
}

impl Described {
    /// Whether the builder lists capability `name`.
    pub fn can(&self, name: &str) -> bool {
        self.capabilities.iter().any(|c| c == name)
    }
}

/// Home's background check of whether a version is built: it only refines a guess, so it does not wait long.
const PROBE_TIMEOUT: Duration = Duration::from_secs(4);
/// A version probed this recently is not probed again.
const RECENT_PROBE: Duration = Duration::from_secs(4);
/// Play's check, which the player waits for: a builder just built or downloaded took 15 s to answer its first
/// call on Windows, so it waits far longer than Home does.
pub(super) const PLAY_TIMEOUT: Duration = Duration::from_secs(30);

/// `info --profile` of the version's builder, ended after `timeout` or when `cancel` is raised, refused for a
/// builder of another protocol (builder_cli::OldBuilder).
pub(super) fn describe(
    context: &Context,
    version: &Path,
    timeout: Duration,
    cancel: &super::process::Cancel,
) -> anyhow::Result<Described> {
    use anyhow::Context as _;
    let exe = version.join(executable());
    let info = super::builder_cli::info(context, &exe, timeout, cancel)?;
    if super::builder_cli::info_protocol(&info) != Some(super::builder_cli::PROTOCOL) {
        return Err(super::builder_cli::OldBuilder {
            protocol: super::builder_cli::info_protocol(&info),
        }
        .into());
    }
    anyhow::ensure!(
        info["capabilities"].is_object(),
        "No builder capability information."
    );
    let reported = Path::new(
        info["build"]["folder"]
            .as_str()
            .context("Missing build folder.")?,
    );
    let output = build_folder(version, reported)?;
    let builds = version.join("builds");
    anyhow::ensure!(
        !super::versions::linked(&builds) && !super::versions::linked(&output),
        "Linked build folder"
    );
    Ok(Described {
        present: info["build"]["present"] == true,
        up_to_date: info["build"]["up_to_date"] == true,
        folder: output,
        capabilities: super::builder_cli::builder_capabilities(&info),
        left_out: left_out_of(&info["build"]),
        archives: archives_of(&info["build"]),
    })
}

/// `build.left_out`'s upscaler names.
fn left_out_of(build: &serde_json::Value) -> Vec<String> {
    build["left_out"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .map(str::to_owned)
        .collect()
}

/// `build.archives`: only a vendor's ZIP on GitHub, as the link opens nothing else.
fn archives_of(build: &serde_json::Value) -> std::collections::BTreeMap<String, String> {
    build["archives"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
        .filter(|(_, url)| {
            url.starts_with("https://github.com/")
                && url.ends_with(".zip")
                && !url.contains(char::is_whitespace)
        })
        .collect()
}

/// The build folder the builder reported, spelled under this version's `builds`. A linked home (`/home` ->
/// `/var/home` on Fedora Atomic) can give the builder a different spelling of the same folder.
fn build_folder(version: &Path, reported: &Path) -> anyhow::Result<PathBuf> {
    use anyhow::Context as _;
    let builds = version.join("builds");
    anyhow::ensure!(
        super::versions::is_build_in(reported, &builds),
        "The builder reported a folder outside this version."
    );
    Ok(builds.join(reported.file_name().context("Missing build folder name.")?))
}

/// The game folder for the shortcut paths: ask this build's own `info`, never a cached answer for another
/// profile. A code-mod profile builds into its own folder, and the default build's banner is not its banner.
pub(super) fn resolve_folder(ctx: &Context, version: &Path, profile: &Path) -> Option<PathBuf> {
    let described = describe(
        ctx,
        version,
        SHORTCUT_TIMEOUT,
        &super::process::Cancel::default(),
    )
    .ok()
    .map(|described| described.folder)
    .filter(|folder| folder.is_dir());
    if described.is_some() {
        return described;
    }
    // A failed answer only falls back for the default profile, whose build folder this launcher has always
    // known. Any other profile abstains: builds/default belongs to a different build, and handing its banner
    // to this one would look like a player's own art, so the right banner could never take the slot.
    let is_default = profile.file_name().is_some_and(|name| name == "default");
    is_default
        .then(|| folder(version, profile))
        .filter(|folder| folder.is_dir())
}

/// A shortcut is a click the player waits on; a builder's first `info` took 15 s on Windows.
const SHORTCUT_TIMEOUT: Duration = Duration::from_secs(20);

/// The folder a finished probe reported for this version and profile, and only that: an unknown answer abstains
/// rather than guessing `builds/default`, which belongs to another profile's build.
pub(super) fn known_folder(version: &Path, profile: &Path) -> Option<PathBuf> {
    PROBE.with_borrow(|last| {
        last.as_ref()
            .filter(|p| p.version == version && p.profile == profile)
            .and_then(|p| p.game_folder.clone())
            .filter(|folder| folder.is_dir())
    })
}

/// The builder resolves code-mod profiles into their own build directory.
pub(super) fn folder(version: &Path, profile: &Path) -> PathBuf {
    PROBE
        .with_borrow(|last| {
            last.as_ref()
                .filter(|p| p.version == version && p.profile == profile)
                .and_then(|p| p.game_folder.clone())
        })
        .unwrap_or_else(|| version.join("builds/default"))
}

pub(super) fn invalidate() {
    PROBE.with_borrow_mut(|p| *p = None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(unix)]
    #[test]
    fn a_build_reported_under_the_real_home_is_inside_the_linked_version() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let real_home = temp.path().join("var/home");
        let version = real_home.join("player/versions/nightly-920");
        std::fs::create_dir_all(version.join("builds/default"))?;
        std::os::unix::fs::symlink(&real_home, temp.path().join("home"))?;
        let linked = temp.path().join("home/player/versions/nightly-920");

        let folder = build_folder(&linked, &version.join("builds/default"))?;
        assert_eq!(folder, linked.join("builds/default"));
        assert!(
            build_folder(
                &linked,
                &real_home.join("player/versions/other/builds/default")
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn a_described_builder_says_what_it_can_do() {
        let found = Described {
            present: true,
            up_to_date: true,
            folder: PathBuf::new(),
            capabilities: super::super::builder_cli::builder_capabilities(
                &json!({"capabilities": {"builder": ["play", "info", "streamline"], "game": []}}),
            ),
            left_out: vec![],
            archives: Default::default(),
        };
        assert!(found.can("streamline") && !found.can("stream"));
    }

    #[test]
    fn a_build_s_left_out_and_only_a_vendor_zip_on_github_are_taken() {
        let build = json!({
            "left_out": ["dlss", "xess"],
            "archives": {
                "dlss": "https://github.com/NVIDIA/DLSS/archive/abc.zip",
                "xess": "https://example.com/xess.zip",
                "fsr4": "https://github.com/a/b/archive/c.exe",
                "bad": 3
            }
        });
        assert_eq!(left_out_of(&build), ["dlss", "xess"]);
        let archives = archives_of(&build);
        assert_eq!(archives.len(), 1);
        assert_eq!(
            archives["dlss"],
            "https://github.com/NVIDIA/DLSS/archive/abc.zip"
        );
        // (a builder before them: none)
        assert!(left_out_of(&json!({})).is_empty() && archives_of(&json!(null)).is_empty());
    }

    #[test]
    fn only_a_placed_runtime_counts_as_streamline() {
        assert!(streamline_placed(&json!({"streamline": "placed"})));
        for record in [
            json!({"streamline": "kept"}),
            json!({"streamline": "skipped"}),
            json!({"streamline": true}),
            json!({}),
        ] {
            assert!(!streamline_placed(&record), "{record}");
        }
    }
}
