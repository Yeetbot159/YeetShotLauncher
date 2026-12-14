# BFRES model optimiser

The launcher runs the BFRES model optimiser from Longshot's `scripts/model-optimise` (the same optimiser the
command line ships) with `--keep-lods 5 --cell 0`: it drops the lower levels of detail and does not weld vertices.
The launcher's embedded Python runtime supplies `zstandard`.

`hookymod/` is HookyMod's zstd/SARC stack, vendored by Longshot under its own licence (`LICENSE-HookyMod.txt`).
