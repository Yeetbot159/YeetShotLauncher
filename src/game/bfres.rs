//! The launcher's model and texture optimiser.
//!
//! Longshot's BFRES model optimiser (`scripts/model-optimise`) and texture mip-drop (`scripts/romfs-optimise`) are
//! Python tools that work on an extracted game ROMFS. The launcher carries their scripts and a private Python runtime
//! (embedded in release builds), extracts the game's ROMFS with the PC builder, drops the top mip of every texture,
//! runs the BFRES optimiser with `--keep-lods 5 --cell 0` (no vertex welding), and imports the changed files as an
//! enabled mod of the current profile. Every file is validated by the optimisers before it is written.
use super::{builder_cli, process, releases};
use crate::{MainWindow, Preferences};
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::Value;
use slint::ComponentHandle;
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

/// The release optimiser runtime made by `scripts/optimiser_runtime.py` and embedded by `build.rs`; empty in a
/// developer's build without one (then a system Python with zstandard is used).
static PYTHON_RUNTIME: &[u8] = include_bytes!(env!("YEETSHOT_OPTIMISER_RUNTIME"));
const PYTHON_RUNTIME_MISSING: &str = "This launcher was built without the bundled optimiser runtime, and the PC needs Python 3 with zstandard.";
const MOD_NAME: &str = "Optimised models and textures";

/// The optimiser scripts, as (path under `tools/`, contents). The layout is the Python scripts' own: `optimise_romfs`
/// adds its directory and its sibling `romfs-optimise` to `sys.path`.
const SCRIPTS: &[(&str, &str)] = &[
    (
        "model-optimise/optimise_romfs.py",
        include_str!("../../assets/optimiser/model-optimise/optimise_romfs.py"),
    ),
    (
        "model-optimise/bfres_model.py",
        include_str!("../../assets/optimiser/model-optimise/bfres_model.py"),
    ),
    (
        "romfs-optimise/hookymod/__init__.py",
        include_str!("../../assets/optimiser/romfs-optimise/hookymod/__init__.py"),
    ),
    (
        "romfs-optimise/hookymod/native.py",
        include_str!("../../assets/optimiser/romfs-optimise/hookymod/native.py"),
    ),
    (
        "romfs-optimise/hookymod/sarc.py",
        include_str!("../../assets/optimiser/romfs-optimise/hookymod/sarc.py"),
    ),
    (
        "romfs-optimise/hookymod/util.py",
        include_str!("../../assets/optimiser/romfs-optimise/hookymod/util.py"),
    ),
    (
        "romfs-optimise/hookymod/zs.py",
        include_str!("../../assets/optimiser/romfs-optimise/hookymod/zs.py"),
    ),
    (
        "romfs-optimise/bntx_mipdrop_batch.py",
        include_str!("../../assets/optimiser/romfs-optimise/bntx_mipdrop_batch.py"),
    ),
    (
        "romfs-optimise/bntx_mipdrop2.py",
        include_str!("../../assets/optimiser/romfs-optimise/bntx_mipdrop2.py"),
    ),
];

pub(super) fn bind(ui: &MainWindow, root: PathBuf) {
    let weak = ui.as_weak();
    ui.global::<Preferences>().on_optimise_bfres(move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_navigation_locked() || ui.get_modal_open() {
            return;
        }
        let job = (|| -> Result<_> {
            let ctx = process::Context::load(&root)?;
            let game = super::original_game(&ctx.profile, &ctx.settings)?
                .context("Choose your original game in Settings first.")?;
            let source = process::validated_source(&game)?;
            Ok((ctx, source))
        })();
        let prefs = ui.global::<Preferences>();
        let (ctx, source) = match job {
            Ok(job) => job,
            Err(error) => {
                prefs.set_status(format!("{error:#}").into());
                return;
            }
        };
        prefs.set_status("".into());
        prefs.set_bfres_open(true);
        prefs.set_bfres_running(true);
        prefs.set_bfres_progress(-1.0);
        prefs.set_bfres_result("".into());
        prefs.set_bfres_error("".into());
        let weak = ui.as_weak();
        thread::spawn(move || {
            let result = optimise(&ctx, &source);
            let _ = weak.upgrade_in_event_loop(move |ui| {
                let prefs = ui.global::<Preferences>();
                prefs.set_bfres_running(false);
                match result {
                    Ok(message) => {
                        prefs.set_bfres_progress(1.0);
                        prefs.set_bfres_result(message.into());
                        prefs.set_bfres_error("".into());
                    }
                    Err(error) => {
                        prefs.set_bfres_error(format!("{error:#}").into());
                    }
                }
            });
        });
    });
}

/// The optimiser's private Python: an embedded relocatable runtime, or (in a developer's build) a system Python
/// that can import zstandard. The scripts are written under the launcher's cache.
struct Python {
    program: PathBuf,
    isolated: bool,
}

fn optimise(ctx: &process::Context, source: &Path) -> Result<String> {
    let cancel = process::Cancel::default();
    let target = releases::resolve("Stable", "")?;
    let exe = releases::ensure_builder(ctx, &target, &cancel, &mut |_, _| {})?;
    let base = ctx.cache.join("bfres");
    fs::create_dir_all(&base).with_context(|| format!("create {}", base.display()))?;
    let stage = tempfile::Builder::new()
        .prefix("run-")
        .tempdir_in(&base)
        .with_context(|| format!("create a temporary folder in {}", base.display()))?;

    let extract = stage.path().join("extract");
    fs::create_dir_all(&extract).with_context(|| format!("create {}", extract.display()))?;
    let cmd = builder_cli::invoke(
        ctx,
        &exe,
        builder_cli::Invoke::ExtractRomfs {
            game: source,
            out: &extract,
        },
    )?;
    let answer = process::run_with_stages(
        cmd,
        "done",
        &cancel,
        &mut |_, _| {},
        &mut |_| {},
        &mut |_, _| {},
    )?;
    answer.require("Extracting the game's ROMFS")?;
    let source_romfs = extract.join("romfs");
    ensure!(
        source_romfs.is_dir(),
        "The builder did not extract the game's ROMFS (the game may be too old for this launcher)."
    );

    let mod_root = stage.path().join("mod");
    let mod_romfs = mod_root.join("romfs");
    fs::create_dir_all(&mod_romfs).with_context(|| format!("create {}", mod_romfs.display()))?;
    let (python, tools) = optimiser_python(ctx)?;
    // (the textures first: the model pass reads only the model sources and writes over nothing in the
    // texture pass's output; both passes write only the files they change)
    run_optimiser(
        &python,
        &tools.join("romfs-optimise").join("bntx_mipdrop_batch.py"),
        &source_romfs,
        &mod_romfs,
        &["--jobs", "4"],
        Some(&source_romfs),
        "texture",
    )?;
    run_optimiser(
        &python,
        &tools.join("model-optimise").join("optimise_romfs.py"),
        &source_romfs,
        &mod_romfs,
        &["--keep-lods", "5", "--cell", "0", "--jobs", "4"],
        None,
        "BFRES model",
    )?;
    // (the full extracted ROMFS is the largest temporary copy; let it go before the mod import duplicates the
    // changed textures and models into the profile's mod store)
    let _ = fs::remove_dir_all(&extract);

    let changed =
        count_files(&mod_romfs).with_context(|| format!("read {}", mod_romfs.display()))?;
    if changed == 0 {
        return Ok(crate::i18n::now(
            "No textures or BFRES models needed optimisation; no mod was added.",
        ));
    }

    let cache = ctx.mod_cache()?;
    let mut cmd = builder_cli::invoke(ctx, &exe, builder_cli::Invoke::Mod { cache: &cache })?;
    cmd.arg("import").arg(&mod_root).arg("--name").arg(MOD_NAME);
    let output = cmd.output().context("start the mod import")?;
    let doc = builder_answer(&output)?;
    ensure!(
        doc["result"].as_array().is_some_and(|r| !r.is_empty()),
        "The builder did not import the optimised files."
    );
    Ok(crate::i18n::now(
        "Added and enabled the 'Optimised models and textures' mod. Play to use the optimised game.",
    ))
}

fn run_optimiser(
    python: &Python,
    script: &Path,
    source: &Path,
    out: &Path,
    args: &[&str],
    romfs_root: Option<&Path>,
    label: &str,
) -> Result<()> {
    let mut command = Command::new(&python.program);
    if python.isolated {
        command.arg("-I");
    }
    command
        .arg(script)
        .arg(source)
        .arg(out)
        .args(args)
        .env("PYTHONUNBUFFERED", "1");
    if let Some(root) = romfs_root {
        command.env("ROMFS_ROOT", root);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let output = command
        .output()
        .with_context(|| format!("start the {label} optimiser ({})", python.program.display()))?;
    if !output.status.success() {
        let mut detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if detail.is_empty() {
            detail = String::from_utf8_lossy(&output.stdout).trim().to_string();
        }
        let tail: String = detail
            .lines()
            .rev()
            .take(20)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        bail!("The {label} optimiser failed: {tail}");
    }
    Ok(())
}

fn optimiser_python(ctx: &process::Context) -> Result<(Python, PathBuf)> {
    let base = ctx.cache.join("optimiser");
    let tools = base.join("tools");
    for (name, contents) in SCRIPTS {
        let path = tools.join(name);
        let parent = path.parent().context("the optimiser script path")?;
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        if fs::read(&path).ok().as_deref() != Some(contents.as_bytes()) {
            fs::write(&path, contents).with_context(|| format!("write {}", path.display()))?;
        }
    }
    if !PYTHON_RUNTIME.is_empty() {
        let root = base.join(format!("runtime-{}", PYTHON_RUNTIME.len()));
        let home = root.join("python");
        let marker = root.join(".complete");
        if !marker.is_file() || find_python(&home).is_none() {
            if root.exists() {
                fs::remove_dir_all(&root).with_context(|| format!("replace {}", root.display()))?;
            }
            fs::create_dir_all(&root).with_context(|| format!("create {}", root.display()))?;
            extract_runtime(&root)?;
            fs::write(&marker, b"1").with_context(|| format!("write {}", marker.display()))?;
        }
        let program =
            find_python(&home).context("the bundled optimiser runtime has no Python executable")?;
        return Ok((
            Python {
                program,
                isolated: true,
            },
            tools,
        ));
    }
    for name in ["python3", "python"] {
        let ok = Command::new(name)
            .args(["-c", "import zstandard"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if ok {
            return Ok((
                Python {
                    program: PathBuf::from(name),
                    isolated: false,
                },
                tools,
            ));
        }
    }
    bail!(PYTHON_RUNTIME_MISSING)
}

/// Unzip the embedded CPython runtime under `root` (the zip's entries start with `python/`).
fn extract_runtime(root: &Path) -> Result<()> {
    let mut archive = zip::ZipArchive::new(io::Cursor::new(PYTHON_RUNTIME))
        .context("read the embedded BFRES optimiser runtime")?;
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .context("read a BFRES optimiser runtime file")?;
        let Some(relative) = entry.enclosed_name() else {
            bail!("the embedded BFRES optimiser runtime has an unsafe path");
        };
        let destination = root.join(relative);
        if entry.is_dir() {
            fs::create_dir_all(&destination)
                .with_context(|| format!("create {}", destination.display()))?;
            continue;
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let mut file = fs::File::create(&destination)
            .with_context(|| format!("write {}", destination.display()))?;
        io::copy(&mut entry, &mut file)
            .with_context(|| format!("write {}", destination.display()))?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&destination, fs::Permissions::from_mode(mode))
                .with_context(|| format!("set permissions on {}", destination.display()))?;
        }
    }
    Ok(())
}

fn find_python(home: &Path) -> Option<PathBuf> {
    let relative: &[&str] = if cfg!(windows) {
        &["python.exe", "Scripts/python.exe"]
    } else {
        &[
            "bin/python3",
            "bin/python",
            "python3",
            "python",
            "python3.14",
            "python3.13",
            "python3.12",
        ]
    };
    for path in relative {
        let candidate = home.join(path);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    // (a differently packaged runtime: look two folders down)
    for root in [home.to_path_buf(), home.join("bin")] {
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.is_empty() || name.starts_with('.') {
                    continue;
                }
                let candidate = if cfg!(windows) {
                    root.join(&*name).join("python.exe")
                } else {
                    root.join(&*name).join("python3")
                };
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn count_files(dir: &Path) -> Result<usize> {
    let mut total = 0;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(folder) = pending.pop() {
        for entry in fs::read_dir(&folder).with_context(|| format!("read {}", folder.display()))? {
            let entry = entry.with_context(|| format!("read {}", folder.display()))?;
            let kind = entry
                .file_type()
                .with_context(|| format!("read {}", entry.path().display()))?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                total += 1;
            }
        }
    }
    Ok(total)
}

fn builder_answer(output: &std::process::Output) -> Result<Value> {
    let raw = String::from_utf8_lossy(&output.stdout);
    let document = raw
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|value| value["ok"].is_boolean())
        .with_context(|| {
            format!(
                "The builder did not return a mod result: {}",
                raw.lines().last().unwrap_or("").trim()
            )
        })?;
    if document["ok"].as_bool() != Some(true) {
        let text = document["error"]["text"]
            .as_str()
            .or_else(|| document["error"]["code"].as_str())
            .or_else(|| document["text"].as_str())
            .unwrap_or("The mod import failed.");
        bail!("{text}");
    }
    if !output.status.success() {
        bail!("The mod import stopped with {}.", output.status);
    }
    Ok(document)
}
