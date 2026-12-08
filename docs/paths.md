# Where Longshot keeps files

These are the default application paths. Linux uses absolute `XDG_DATA_HOME` and `XDG_CACHE_HOME` values when set. A folder chosen in Settings can override the data or cache location. File numbers, version IDs, profile IDs and names depend on what you install or play.

## Install, data and cache roots

| Location | Linux and Steam Deck | Windows | New portable install |
| --- | --- | --- | --- |
| Launcher executable | `~/.local/share/longshot/LongshotLauncher.AppImage` | `%LOCALAPPDATA%\Programs\LongshotLauncher\LongshotLauncher.exe` | The downloaded executable |
| Launcher settings, logs and registries | `~/.local/share/longshot/launcher/` | `%LOCALAPPDATA%\LongshotLauncher\` | `Longshot/data/` beside the executable |
| Profiles, versions and shared mods | `~/.local/share/longshot/` | `%LOCALAPPDATA%\Longshot\data\` | `Longshot/data/` |
| Cache selected in Settings | `~/.cache/longshot/` | `%LOCALAPPDATA%\Longshot\cache\` | `Longshot/cache/` |
| Builder's files under that cache | `longshot-builder/` | `longshot-builder\` | `longshot-builder/` |
| NFC tags | `~/.local/share/longshot/nfc/` | `%LOCALAPPDATA%\Longshot\nfc\` | `Longshot/data/nfc/` |
| Save backups | `~/.local/share/longshot/save-backups/` | `%LOCALAPPDATA%\Longshot\save-backups\` | `Longshot/data/save-backups/` |
| The game's user folder (recordings, mod screenshots, mouse sensitivity, temporary files) | `~/.local/share/longshot/` | `%APPDATA%\Longshot\` | `Longshot/data/profiles/<id>/user/` |
| DLSS 5 files added in Settings | not used | `%LOCALAPPDATA%\Longshot\ngx\` | `Longshot/data/ngx/` |
| Windows sandbox's permission record and crash dump scratch | none | `%LOCALAPPDATA%\Longshot\sandbox\` | `Longshot/data/sandbox/` |
| The game's own Mesa and NVIDIA shader caches (Linux) | `~/.cache/longshot/{mesa,nvidia}/` | the driver's own folders | `driver-cache/` in the builder's cache |
| Desktop integration | `$XDG_DATA_HOME/applications/longshot-launcher.desktop` and `icons/hicolor/512x512/apps/longshot-launcher.png`; when the first-run question's tick is left on, or Settings adds it, also `longshot-launcher.desktop` in the account's desktop folder (`XDG_DESKTOP_DIR`, else `~/Desktop` when that directory exists) | `%APPDATA%\Microsoft\Windows\Start Menu\Programs\` and the current user's LongshotLauncher uninstall entry | `Longshot/.portable` records the portable run mode, not a desktop-integration choice |

On Linux, an in-place update keeps the AppImage filename. An AppImage install writes the applications-menu entry; `--install` (a reinstall, which can also move or repair the executable) writes that entry and never the desktop shortcut, which is added from Settings afterwards. A package-managed launcher (Flatpak, Snap, `--no-self-update`) leaves the menu entry and any desktop shortcut to its packaging, and rejects `--install`. `user-dirs.dirs` is read from `$XDG_CONFIG_HOME` when it is set, else `~/.config`; a declaration that switches the desktop off is respected, and no `~/Desktop` fallback is used for it. The updater writes `.new` while staging and keeps `.old` for rollback, with an `.update-lock` during a swap. An installer also records the installed tag in `.version`.

A portable install has these places from the first game version that knows `LONGSHOT_PORTABLE_DATA`; a game built by an
earlier version still writes its user folder and sandbox record to the installed places. DLSS 5 files work with every
version. On the first start of a newer game, the recordings, screenshots, mouse sensitivity and mod item journal in the
installed user folder are copied into the profile's, and kept where they were. DLSS 5 files added before stay in
`%LOCALAPPDATA%\Longshot\ngx`, where games still find them.

### Switching between installed and portable

**Settings → Launcher → Convert to portable…** moves an installed launcher into a folder you choose, and **Install…**
moves a portable one to the installed places above. The program, the settings and logs, profiles, saves, mods, installed
versions, save backups, NFC tags, the builder's cache and shader store and, on Windows, DLSS 5 files (`ngx`) and the
sandbox's record go into the other column of the table. A folder chosen for the data or cache in Settings is moved
too, and the new copy follows its own layout again. DLSS 5 files or a sandbox record the new place already has are
kept, and so are the old ones, where they were. The folder must hold links (not FAT32 or exFAT).

The move is a transaction:

1. Everything is copied into hidden `.longshot-relocate-*` stages beside its destination and compared with the
   originals, which stay where they are. This account's record of the move, `longshot-moves/<token>.json` in the
   account's application data folder (`~/.local/share`, `%LOCALAPPDATA%`), lists everything the move creates, folders
   it made room in included: cancelling, a failure or, at the next start, a crash removes exactly that.
   `relocating.json` in the launcher folder only names the record.
2. The commit: the record lists each original and its verified copy as they were when copied (their files' names,
   sizes and times; a version's ownership marker, which the move writes again, aside), the record is marked committed,
   and `moved-from.json` in the new folder and `moved-to.json` in the old one name it. From then on Cancel is refused, and the old program and the game's shortcuts start the new copy instead. A game
   shortcut holds `.launch.lock` in the launcher folder while it prepares and plays: the move waits for it to commit,
   and the cleanup for it to end.
3. The new copy's next start, before anything writes to its files, checks that this account's record names the move
   from the old folder to this one, waits for the old launcher to close (its own lock) and for no game to use the old
   files, then removes each original only if it and its copy are both unchanged since the copy: otherwise it is kept
   where it was, and the player is told. Then the game's shortcuts are pointed at the new program, and the old program
   and, for an installed launcher, its applications-menu or Start menu entry and uninstall entry go. What it cannot
   finish yet (a locked file, a shortcut it could not update) stays in the record for the next start. Where an original
   is set aside is recorded before it is moved there, and that it was checked before any of it is removed, so a crash
   or a removal stopped halfway resumes from there.

A journal, handoff or receipt the account has no record of, such as one that came with a portable folder copied from
someone else, is set aside: nothing it names is removed or started.

Only what the move copied is removed: a folder it emptied goes, any other file stays. The stable launcher's own
settings in the shared launcher folder stay for it, and an installed launcher folder keeps its `launcher.lock`. Steam
tiles still name the old places: add them again from Settings. What the game itself writes to the installed places
(its user folder) stays there, as for any portable copy.

## Written outside a portable folder

| What | Where | Why |
| --- | --- | --- |
| The sandbox's AppContainer profile | `%LOCALAPPDATA%\Packages\longshot.game\` and the user's registry | Windows chooses it. `longshot-builder sandbox-revoke` removes it |
| Permissions the sandbox gives | The access lists of the granted files and folders | `sandbox-revoke` takes them back |
| Graphics drivers' shader caches | `%LOCALAPPDATA%\{NVIDIA,AMD,Intel}\` and `D3DSCache` (Windows); the launcher window's own in `~/.cache` (Linux) | The drivers choose them. The sandbox makes only those of the PC's GPUs |
| Short-lived temporary files | `%TEMP%`, `$TMPDIR`, `/tmp/longshot-<uid>/`, `$XDG_RUNTIME_DIR` | Save imports, NFC scans, updates, compiling, files opened for the player |
| Self-update staging | Beside the launcher executable, outside `Longshot/` | The executable is replaced there |
| Shortcuts, Steam tiles, Linux menu entry | The desktop, Start menu, Steam's `userdata`, `~/.local/share/applications` | Only when you ask for them |
| NVIDIA shader cache size (Windows) | The driver's global profile, for every game | Raise an enabled cache under 4 GB to 16 GB from Settings or by ticking **Raise NVIDIA's shader cache to 16 GB (recommended)** under Optional modules before building. The build checkbox starts unticked and remembers your choice. Windows asks for administrator rights when the driver needs them. Declining a build's request unticks the checkbox |
| Controller rules (Linux) | System packages | Only when you choose that action |
| Pipeline lists and files a mod asks to download | Your Downloads folder | Files meant for you |
| File dialogs, browser and file manager | Their own histories | The operating system's |

A game started by running a portable version's builder directly is found as portable by the `versions/` folder it is in.
With the data or version folder moved elsewhere in Settings, start it from the launcher: only the launcher says it is
portable there.

## Launcher settings and player data

| Under the launcher settings root | Purpose |
| --- | --- |
| `launcher-settings.json` | Rust launcher preferences, including custom paths and the launcher update channel |
| `library.json` | Which version is the default. Only choices that belong to no one version live here: if it is lost, the launcher rebuilds it and only the default choice is lost |
| `version-locations/` | Ownership records for versions outside the default library |
| `versions.json.backup` | The version list earlier launchers kept, kept as it was when the launcher first read each version into its own folder. Nothing reads it afterwards |
| `settings.json`, `builds.json` | Current stable launcher's files, read for save and mod import and cleanup |
| `stable-saves-v1.json`, `stable-mods-v1.json`, `stable-prefs-v1.json`, `stable-source-v1.json` | Record which previous saves, mods, settings and game file were reused |
| `launcher.lock` | Single-instance lock on Linux |
| `logs/` | Launcher and shortcut sessions, plus the latest build and launch logs |

| Under the data root | Purpose |
| --- | --- |
| `profiles/<id>/profile.json` | Profile name, selected version and save, and profile mod settings |
| `profiles/<id>/saves/save/<account>/slot_XX/` | Save progress and optional caption or screenshot data |
| `profiles/<id>/saves/save-work/` | Game save transactions |
| `profiles/<id>/mods/`, `mods.json`, `trust.json` | Profile mods, switches and content approvals |
| `profiles/<id>/settings/settings.toml`, `profiles/<id>/settings.ini` | Game options: `settings/settings.toml` for a game whose build lists the `settings_folder` feature (the builder copies `settings.ini` into `settings/` once, before its first start), `settings.ini` for older games |
| `recovered-settings/` | Build-local options preserved when removing a version if there are several settings files, no single profile claims them, or the owning profile already has different options. Recovery recognizes `config/settings.ini`, legacy `longshot_options.ini`, and `settings.ini` at the root of a known build |
| `mods/` | Shared mod files |
| `builder-data/` | Builder metadata earlier builders kept. Builders of protocol 2 keep the licences a player accepted in `profiles/<id>/profile.json` instead, and the launcher no longer names this folder to them |
| `versions/<instance>/` | Permanent installation folder named with a random 16-character hexadecimal ID. Contains the verified builder (`Longshot.exe` or `Longshot.x86_64`), `longshot_release.json`, and `version.json` |
| `versions/<instance>/version.json` | The version's own description: its id, release tag, channel, game source, upscaling modules, earlier tags, and when it was created and updated. Written last when a build completes, so a folder without it holds no complete version. The Versions list is a scan of these folders. Copies of one release in several folders are separate versions, each with its own id |
| `versions/<instance>/longshot_release.json` | The release receipt for the builder. The launcher uses it to verify the executable and to choose a compatible copy or delta for a download. It can exist before the first build completes |
| `versions/<instance>/.launcher-fetch.lock` | The file used to coordinate fetching, updating, and removing builder tools across processes. It can remain after the operating system releases the lock |
| `versions/<instance>/.longshot-launcher-owner` | Where ownership is recorded separately, the token that matches the launcher's `version-locations/` entry. The launcher checks both before treating the folder as one it owns |
| `versions/<instance>/builds/<build>/` | The generated game executable, renderer, resources, build metadata and game logs. A build can also have local `cache/` and `mods/` folders |
| `versions/<instance>/launcher-instance.json` | Written by earlier launchers for `--profile-id`. The current launcher does not write it. Builders still read it for legacy shortcuts that use `--profile <id>` |

## Updating a version

An update changes a version where it is. The launcher puts the new release's builder tools into the same version folder (the builder's `fetch`, or the signed download, as for a new version), records the new tag in `version.json`, then runs the builder's `build` there. The generated game and its runtime files stay in `builds/<build>/`. Saves and settings stay in their profile. Steam shortcuts and profiles keep pointing at the same version folder and id. The update is refused while that version or its profile is in use. On Windows, a file another program holds open makes the update stop with a message saying which file and to choose **Update** again.

An update that is cancelled or fails after its tools are in place leaves the earlier game there: **Play** has the builder bring it up to date, and a failed rebuild keeps the game it had. There is no rollback to the previous release: install it with **Add version** instead.

Earlier launchers moved an updated version into a new folder and kept the old one for rollback. On its first start, this launcher reads their `versions.json` once, writes each listed folder's `version.json` with its existing id, and keeps the list as `versions.json.backup`. Folders they retired after an update, or left from a staged update, are not versions: the migration and every update in place remove them, keeping any folder a version describes, a profile names or holds its game in, one in use, and one that holds saves or settings. A folder that cannot be removed is logged and kept, and the update carries on. The stable launcher's `builds.json` is read but never changed.

## Builder cache

These folders are relative to the builder cache root. The launcher names it to every builder command in the environment (`LONGSHOT_CACHE`, with `LONGSHOT_STORE` for `store/` and `LONGSHOT_SHADER_STORE` for the shader store), never as a flag. A standalone builder uses the platform defaults above, or the same variables when they are set.

| Directory | Purpose |
| --- | --- |
| `downloads/<tag>/` | Prefetched builder executable, release receipt and download lock; also a builder picked from disk with **Offline** ([builder.md](builder.md#a-builder-picked-from-disk-offline)) |
| `builds/<instance-key>/` | Build cache for new work. Holds the build lock, generated `exefs/`, `image/`, `gen/`, `build/`, timing data, build log and game-folder reference |
| `work/<instance-key>/` | Earlier build cache. A builder can reuse an existing instance here, including with older builder releases |
| `store/compile/`, `store/lifts/` | Objects and translations shared across builds |
| `shader-store/` | Shared shader packs: `spirv.zpack` and `spirv.zidx` (compressed), and `spirv.pack` and `spirv.idx` for builds from before them. Storage counts and clears both. `LONGSHOT_SHADER_STORE` can override the location |
| `from-source/` | What builds a pull request's or main's version: the commit's source, its tools, the crates, the compiled builders. 8 GB at most, the least recently used going first, checked before the compile and again after the build. Storage lists it as "Builds from source" with a Remove, and the launcher's data cleanup takes it; neither while a build holds its lock |
| `tools/`, `sources/`, `runtimes/` | Tools, unpacked sources and optional vendor upscaler files |
| `mods/` | The builder's mod store. Where the launcher manages it, files live under the data root |

## Existing locations and imported files

- A previous Linux install can still use `~/.cache/longshot/launcher/work/`, including `longshot-builder/` below it. Earlier standalone builders can use `~/.cache/longshot-builder/`. On Windows, older caches include `%LOCALAPPDATA%\LongshotLauncher\work\` and `%LOCALAPPDATA%\Longshot\Builder\`. Storage also checks retained custom cache locations.
- A Windows portable copy copies the NFC tags stable kept in `%LOCALAPPDATA%\Longshot\nfc\` into its own `nfc/` once, beside any it already has (a tag of the same name is kept); `nfc-from-stable.json` marks the copy done. Its changes stay its own.
- Windows portable releases can use a sibling `portable` marker and `LongshotLauncher-data/`. Linux portable releases can use an adjacent `<AppImage>.home/`. Those layouts continue to resolve their existing data.
- Stable saves and mods can be read under `~/.local/share/longshot/user/` on Linux and `%APPDATA%\Longshot\` on Windows, and from older registered game folders. Save import also looks in the installed Hookshot, NX2navi, Lichii, Eden and Eglantine directories.
- The builder reads the selected `.nup`, `.nx`, or extracted `romfs/` and `exefs/` input at the location you choose. Save archives and manually selected files use their chosen paths.
- Steam integration reads or updates the selected Steam account's `config/shortcuts.vdf` itself and keeps its Longshot shortcut metadata beside it (`shortcuts.vdf.longshot-builder`, the note earlier builders wrote, in the same format). The library as it was before the launcher's first change is kept once as `shortcuts.vdf.bak-longshot`. Every Longshot tile starts the launcher (`--play <version> --profile <folder> --launcher-home <folder>`), never a builder: a tile that starts a builder, from an earlier launcher, is moved to the launcher with its Steam id the next time the launcher writes or checks its shortcuts.


When a folder move is interrupted during metadata publication, the launcher finishes updating its settings on the next start. Each version's `version.json` moves with its folder. Storage lists leftover staging directories and parked originals under **Your data → Interrupted folder move**, with their locations. A parked original can hold the only copy of a profile, so these rows are excluded from cache cleanup.
