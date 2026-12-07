<h1 align="center">
  <img src="assets/longshot.png" width="144" alt=""><br>
  Longshot Launcher
</h1>

<p align="center"><strong>Build and play Longshot on Windows and Linux, from your own copy of the game.</strong></p>

<p align="center">
  <a href="https://longshot.magicbean.dev/download"><strong>Download</strong></a> ·
  <a href="#install-and-play">Install and play</a> ·
  <a href="#updates-and-storage">Updates and storage</a> ·
  <a href="#development">Development</a> ·
  <a href="https://discord.gg/magicbean">Discord</a>
</p>

![The launcher Home screen with a profile, game version, save selector and Play Longshot button](docs/images/launcher-home.png)

## Install and play

| Windows | Linux and Steam Deck |
| --- | --- |
| [Download the Windows launcher](https://longshot.magicbean.dev/download/launcher/windows) and open it. | [Download the AppImage](https://longshot.magicbean.dev/download/launcher/linux), make it executable, then open it. |

On first launch, choose **Install** to add Longshot to your account’s applications menu and use the usual data and cache locations. Choose **Run portable** to keep `Longshot/data` and `Longshot/cache` beside the download. On Linux, Install places the AppImage in `~/.local/share/longshot` (or `$XDG_DATA_HOME/longshot`). Move the whole portable `Longshot` folder with the executable when using portable mode. Its hidden `.portable` marker remembers the choice. To change your mind later, use **Settings → Launcher → Convert to portable…** on an installed copy, or **Install…** on a portable one: the launcher moves itself and everything it keeps, then restarts from its new place.

An in-place update keeps your install choice and starts from the same location. Opening a newer download on the same channel upgrades a recognized installed copy. Opening an equal or older download opens the installed copy. To switch tracks, use **Settings → Launcher**.

See [where Longshot keeps files](docs/paths.md) for the data, cache, portable and upgrade paths.

The downloads above follow the published stable release. This branch shows the Rust/Slint redesign. To try it from this checkout, follow [Development](#development).

1. Open the launcher and select your local `.nup` or `.nx` file, or an extracted game folder containing `romfs` and `exefs`. The launcher checks the copy you select.
2. Choose a game version and start the build. Allow about **15 GiB** for a first build with shaders. Later builds can reuse the tools, compiled code and shaders.
3. On **Home**, choose a version and a save, then select **Play Longshot**. You can leave setup and return from Home or Versions.

The launcher downloads the [Longshot builder](https://git.magicbean.dev/MagicBeanDev/Longshot). Your game files, generated game and saves stay on your PC. When **Play** has to rebuild the game or prepare its shaders first, the launcher shows the progress; from a desktop or Steam shortcut, the builder shows it in its own window. **Settings** can add the launcher itself to Steam. [How the launcher calls the builder](docs/builder.md)

## Inside the launcher

| Where | What you can do |
| --- | --- |
| **Profile menu** | Switch players or create a profile with its own saves, mods and game options. Installed versions are shared across profiles. |
| **Saves** | Choose where to continue, rename or duplicate a slot, or import and export saves. [Profiles and saves](docs/saves.md) |
| **Versions** | Add a separate installation, check all installations for updates, or change one installation’s optional upscaling modules. Updated modules take effect on its next launch. [Pull request builds](docs/pull-requests.md); on a processor without AVX2, only builds from source ([older processors](docs/pull-requests.md#older-processors)) |
| **Mods** | Browse the selected builder’s catalog in **Discover**, from the repositories added in **Manage repositories** (a signed list of mods, or a single mod's git address; when two offer the same mod, the higher one is used), or add a mod you have: **Add a file** or **Add a folder** (or drop it on the window). The launcher reads what you chose: a `.lsmod`, a folder or archive (ZIP, RAR, or 7z) with `mod.toml` (also one folder down) is added; a folder or archive of `romfs`/`exefs` (at its root, in wrapper folders, or in an Atmosphere `atmosphere/contents/<title id>/` layout, several at once) is imported as Longshot mods; a file inside a mod adds that mod. Each shows a review first (what it is, its parts, whether it changes the game's code, its permissions) and nothing is installed until you confirm. Extract password-protected or split archives first. The review rejects damaged archives, older `mod.json` mods, other games' mods, saves and game files. Review permissions before building with a new or changed ExeFS patch. Builders without mod tools still take folders and supported archives of RomFS and ExeFS. |
| **Settings** | Choose data and cache locations, add your own DLSS 5 files (Windows), manage launcher updates, review logs (**Save all logs** puts them in one zip, on this PC, to attach to a bug report), or add local figure dumps. [NFC tags](docs/nfc.md) |

You can navigate the launcher with a mouse, keyboard or controller. Gamepad hints appear along the bottom while you use a controller, including inside dialogs. [Controller navigation](docs/controller.md)

### DLSS 5 files (Windows, experimental)

Longshot does not include or download NVIDIA's DLSS 5. On Windows with an NVIDIA RTX GPU, **Settings → Game** has **DLSS 5 files**. **Add DLSS 5 file…** takes the files you have, tells by its content which of the two each one is, and copies it once to `%LOCALAPPDATA%\Longshot\ngx`, the folder every version's game looks in. Updates and new versions do not copy it again, and adding a newer file replaces the old copy. **NVIDIA's file** is `nvngx_dlssnr.dll` as NVIDIA ships it, signed by NVIDIA (RTX 50 GPUs), copied as `ngx\nvngx_dlssnr.dll`. The **community FP16 file** is a converted copy of it (RTX 20, 30, 40 and 50), copied as `ngx\fp16\nvngx_dlssnr.dll`: only the copy whose SHA-256 the game knows. Any other file is refused. Adding the same file again copies nothing (one you put there by hand becomes the launcher's copy); adding a different file where you put one by hand first asks whether to replace it. **Remove** deletes only the launcher's copy, never the file you added it from or a file you put in the folder by hand; **Remove everything** in Settings → Storage removes the launcher's copies too. Which file runs on which GPU: Longshot's [docs/user/dlss5.md](https://git.magicbean.dev/MagicBeanDev/Longshot/src/branch/main/docs/user/dlss5.md).

### Frame Generation through Streamline (Windows, nightly first)

On Windows, the **NVIDIA DLSS** module of a nightly, main or pull request version comes with a second, optional choice: **Frame Generation through NVIDIA Streamline**, for RTX 40 series cards and later. Stable versions do not offer it yet. Once DLSS is enabled, its dialog becomes **NVIDIA Streamline**'s: its own licence, accepted once in the launcher, and what it brings. It is chosen per version like the modules, and DLSS's dialog leads back to it to turn it on or off; turning DLSS off turns it off. Each **Play** and each build of that version writes the choice into the active profile (`"streamline": true` in `profile.json`, with the licence's receipt), where the builder reads it. Desktop and Steam shortcuts start the launcher, so they do the same. The builder then downloads NVIDIA Streamline 2.14.16 and places its Frame Generation runtime beside the game; turning it off takes the runtime away again on the next Play. A version whose builder cannot do this yet greys it out and says so. The DLSS card shows **Streamline FG** on the Build page once it is chosen, and on the Versions page once the builder has placed the runtime.

## Updates and storage

**Game updates** bring the installation you choose in Versions to the new release in its own folder, keeping its saves and settings ([how](docs/paths.md#updating-a-version)). **Launcher updates** follow the channel in **Settings → Launcher**. When an update is available, Home offers **View changelog** and **Update launcher**. Switching channels in Settings shows the installed and offered releases. Choose **Install and restart** to switch.

When upgrading from the previous stable launcher, compatible installations are imported and saves and mods are copied into profiles. Returning to stable opens the original files. Older stable releases understand the original portable layouts. To use one from a new `Longshot/.portable` setup, open an installed copy and switch its channel to Stable. [Moving from stable](docs/saves.md#moving-from-the-stable-launcher)

| Folder | What it holds | Fresh Linux default | Fresh Windows default |
| --- | --- | --- | --- |
| Longshot data | Profiles, saves, mods and installed versions, including their builders | `~/.local/share/longshot` | `%LOCALAPPDATA%\Longshot\data` |
| Cache | Downloaded tools, compiled objects and shared shader caches | `~/.cache/longshot` | `%LOCALAPPDATA%\Longshot\cache` |

Linux respects `XDG_DATA_HOME` and `XDG_CACHE_HOME`. Existing installations keep their populated or custom locations. Use **Settings → Game** to move a folder. In **Settings → Storage**, **Clean up** previews removable build files and their sizes, including eligible files from the previous launcher. Open **Previous launcher** to clean up individual categories.

### Release notes for players upgrading from 1.3.x

The Rust launcher copies your stable saves and loose mods on first launch. Your original copies stay available when you return to stable. If the previous launcher still knows your game files and they are where they were, the new launcher uses them automatically, so the first build starts from the same `.nup`, `.nx` or dump folder. Your launcher language, game language and a custom build-files folder are reused too; the launcher's update channel, profile choice and telemetry choices start fresh. Choose the cache drive before starting a build if you used a custom one.

Save progress is read-only. The old save editor and its binary-editing contract have been retired. Hookshot game settings import has also been retired. Import individual Hookshot slots from Saves, or import a complete save ZIP to include account and option files. [Save imports and compatibility](docs/saves.md)

## Development

The launcher is written in Rust with a Slint desktop interface. Install Rust and the platform libraries listed in the [CI guide](docs/ci.md), then run from the repository root.

```sh
cargo run --locked
```

Slint uses FemtoVG with OpenGL by default. If its window cannot be created, the launcher starts again once with the CPU renderer. A window that opens and shows nothing is not detected: start the launcher with `--software-renderer` (add it to the shortcut's target on Windows) or set `SLINT_BACKEND=winit-software` to use the CPU renderer, and look for the `Window:` line in `logs/launcher.log`, which says which renderer drew it. Set `SLINT_DEBUG_PERFORMANCE=refresh_lazy,overlay` to display frame timing during interaction. Set `LONGSHOT_LAUNCHER_HOME` to use a separate launcher home for testing.

The executable also accepts `--self-check` to verify startup without opening a window, `--play [<version>] [--profile <folder>]` to play (what Steam tiles and desktop shortcuts run; no launcher window opens), and `--launch <folder>` to open the launcher with that installation selected. Every builder command it runs is made in `src/game/builder_cli.rs` ([builder protocol 2](docs/builder.md)).

| Source | Contents |
| --- | --- |
| [ui](ui) | Slint screens and shared controls |
| [src/game](src/game) | Release discovery, builder communication and launch |
| [src/players](src/players) | Profiles, saves and NFC |
| [src/update.rs](src/update.rs) · [src/update](src/update) | Launcher updates, package verification and rollback |
| [tests/update_handoff](tests/update_handoff) | Compatibility with the previous stable updater |

See [Contributing](CONTRIBUTING.md) for the test commands and PR workflow, [CI](docs/ci.md) for packaging checks and [Releasing](RELEASING.md) for the maintainer guide.

## License

Longshot Launcher is distributed under the [GNU General Public License, version 3 or later](LICENSE).
