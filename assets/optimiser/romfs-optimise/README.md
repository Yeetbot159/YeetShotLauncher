# ROMFS optimiser — drop the top mip of every texture

Makes a Longshot game's textures much smaller, which reduces both VRAM and RAM. It works on
**your own** extracted romfs; nothing here contains or downloads game data.

Measured on this PC: three successive drops took the market's textures from **1,610 MB to 191 MB of
VRAM** and dropped working-set RAM to under 5 GB with the `HOS_WS_CAP_MB` switch. Each drop removes
the largest mip of every texture, which is about **70 % of that texture's bytes**.

## You need

- Your **own** extracted romfs, e.g. `longshot-builder extract-romfs --game <your.nup> --out <dir>`
- That romfs's own dictionary: `<romfs>\Pack\ZsDic.pack.zs` (it ships with your dump)
- Python 3 with `zstandard`: `pip install zstandard`

## Run it

```
Optimise.bat "D:\path\to\your\romfs"
```

or directly:

```
set ROMFS_ROOT=D:\path\to\your\romfs
python tools\romfs-optimise\bntx_mipdrop_batch.py "D:\path\to\your\romfs" "<out dir>" --jobs 8
```

Re-compresses with the same dictionary id as the original, so the game reads it exactly as before.

**Run it as many times as you like** — each pass drops another mip. Two passes is a good balance
(one pass is subtle, three is visibly softer). Point the launcher/game at the output folder.

## Provenance and licence

- `bntx_mipdrop2.py` — the BNTX mip-drop transform. This project's own code (`struct`, `sys` only).
- `bntx_mipdrop_batch.py` — the batch driver over a romfs tree. This project's own code.
- `hookymod/` (`zs.py`, `native.py`, `sarc.py`, `util.py`) — **[HookyMod](https://github.com/NuxsGit/HookyMod)** by
  **NuxsGit**, under the **HookyMod Noncommercial License 1.0** (`LICENSE-HookyMod.txt`, included here). Vendored into
  this tool with NuxsGit's **express permission**, who has stopped maintaining the project. That permission covers this
  use only; the license's terms still apply to the vendored files.

The dictionary (`ZsDic.pack.zs`) is extracted from the player's own game dump. It is **not** part of
this repository and must never be committed — the repo gitignores `*.nup`, `romfs/` and `exefs/` for
that reason.
