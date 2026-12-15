# Model and texture optimiser

The launcher runs two Longshot optimisers on the extracted game ROMFS:

- `scripts/romfs-optimise/bntx_mipdrop_batch.py` drops the top mip of every texture (`bntx_mipdrop2.py` removes its
  bytes and re-compresses it).
- `scripts/model-optimise/optimise_romfs.py` runs with `--keep-lods 5 --cell 0`: it drops the lower levels of
  detail and does not weld vertices.

Only the changed files are written to the mod. The launcher's embedded Python runtime supplies `zstandard`.

`hookymod/` is HookyMod's zstd/SARC stack, vendored by Longshot under its own licence (`LICENSE-HookyMod.txt`).
