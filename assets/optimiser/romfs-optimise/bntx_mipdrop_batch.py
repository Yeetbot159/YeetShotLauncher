#!/usr/bin/env python3
"""Batch mip-drop (full byte removal) every .bntx.zs in an extracted romfs tree and re-compress.

    python3 tools/bntx_mipdrop_batch.py <romfs-dir> <out-dir> [--only SUBSTR] [--limit N] [--jobs N]

Walks every `*.bntx.zs` under `<romfs-dir>`, decompresses (zstd with the game's dictionaries from
`ROMFS_ROOT`, default `ns2-assets/dictdir`), drops its top mip AND removes the bytes
(tools/bntx_mipdrop2.drop_bytes), re-compresses with the same dictionary id as the original (a fast
level: the game only decodes, so the level only affects disk size, not the decoded memory), and
writes the result to `<out-dir>` with the same relative path. Workers run in parallel (`--jobs`).
"""
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
# (the dictionaries come from the player's own romfs, via ROMFS_ROOT)

import bntx_mipdrop2
from hookymod.zs import ZstdDicts, frame_info

_DICTS = None
_LEVEL = 6


def _init_worker(dict_root, level):
    global _DICTS, _LEVEL
    _DICTS = ZstdDicts()
    _DICTS.load_romfs(dict_root)
    _LEVEL = level


def _process_one(job):
    full, out = job
    raw = open(full, 'rb').read()
    try:
        dec = _DICTS.decompress(raw, max_output_size=1 << 30)
    except Exception:
        return 'skip'
    dropped = bntx_mipdrop2.drop_bytes(dec)
    if dropped is None:
        return 'skip'
    did, _ = frame_info(raw)
    try:
        zs = _DICTS.compress(dropped, dict_id=did, level=_LEVEL)
    except Exception:
        return 'skip'
    os.makedirs(os.path.dirname(out), exist_ok=True)
    with open(out, 'wb') as f:
        f.write(zs)
    return 'ok'


def main():
    argv = sys.argv[1:]
    if len(argv) < 2:
        raise SystemExit(__doc__)
    src_root, out_dir = argv[0], argv[1]
    only = argv[argv.index('--only') + 1] if '--only' in argv else ''
    limit = int(argv[argv.index('--limit') + 1]) if '--limit' in argv else 0
    jobs = int(argv[argv.index('--jobs') + 1]) if '--jobs' in argv else 8
    dict_root = os.environ.get('ROMFS_ROOT', r'D:\Longshot_xbox1\ns2-assets\dictdir')
    d = ZstdDicts()
    n, _ = d.load_romfs(dict_root)
    print('loaded %d zstd dicts: %s' % (n, d.describe()), flush=True)
    work = []
    for dirpath, _dirnames, filenames in os.walk(src_root):
        for name in filenames:
            if not name.endswith('.bntx.zs'):
                continue
            full = os.path.join(dirpath, name)
            rel = os.path.relpath(full, src_root)
            if only and only not in rel:
                continue
            # (normpath: a drive whose root keeps a trailing separator, or a rel that starts with one, would
            # otherwise make a `\\` in the middle of the path, which some console file systems refuse with EINVAL)
            work.append((full, os.path.normpath(os.path.join(out_dir, rel))))
            if limit and len(work) >= limit:
                break
        if limit and len(work) >= limit:
            break
    print('%d .bntx.zs to mip-drop (%d workers)' % (len(work), jobs), flush=True)
    done = skipped = 0
    if jobs <= 1:
        # (one at a time: a UWP app's sandbox refuses a multiprocessing pool's pipes, WinError 5)
        _init_worker(dict_root, 6)
        pool = None
        statuses = [_process_one(job) for job in work]
    else:
        from multiprocessing import Pool
        pool = Pool(jobs, initializer=_init_worker, initargs=(dict_root, 6))
        statuses = pool.imap_unordered(_process_one, work, chunksize=16)
    try:
        for status in statuses:
            if status == 'ok':
                done += 1
            else:
                skipped += 1
            if (done + skipped) % 500 == 0:
                print('  %d mip-dropped, %d skipped' % (done, skipped), flush=True)
    finally:
        if pool is not None:
            pool.close()
            pool.join()
    print('done: %d mip-dropped, %d skipped' % (done, skipped), flush=True)


if __name__ == '__main__':
    main()
