#!/usr/bin/env python3
"""Apply the model reduction to every BFRES model in an extracted romfs tree, re-compressed exactly
as the game stores them.

    python optimise_romfs.py [options] <romfs-dir> <out-dir>

Walks every `*.bfres.zs` under `<romfs-dir>` (animation archives have no model and are skipped),
decompresses it with the game's own zstd dictionaries (from the romfs tree's `Pack/`, or `--dicts`),
reduces its geometry with bfres_model.plan_reduce, validates the result (refusing to write a file that
does not pass) and re-compresses it with the same dictionary id as the original, keeping the same
relative path under `<out-dir>`.

    --keep-lods N   keep the first N levels of detail per shape (default 5; 0 = all of them)
    --cell UNITS    also weld vertices closer than UNITS (lossy; default 0 = off)
    --only TEXT     only paths containing TEXT
    --limit N       stop after N models
    --jobs N        worker processes (default 4)
    --dicts DIR     the zstd dictionaries' folder (default: <romfs-dir>)
    --check         write nothing; decompress and validate each model and say what a run would do
    --dry-run       write nothing; count what would change
    --force         also write files whose output validates but whose input does not (not recommended)

`<out-dir>` holds only the files this run changed: overlay it on a copy of the romfs (or hard-link the
untouched files into it) and point the game at the result.

The zstd stack is the one `scripts/romfs-optimise/` vendored (HookyMod, with its author's permission:
see its README and LICENSE-HookyMod.txt); this script imports it rather than copying it.
"""
import argparse
import multiprocessing
import os
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
sys.path.insert(0, os.path.join(os.path.dirname(HERE), 'romfs-optimise'))

import bfres_model  # noqa: E402

_DICTS = None
_OPTIONS = None


def _load_dicts(dict_root):
    global _DICTS
    from hookymod.zs import ZstdDicts
    _DICTS = ZstdDicts()
    count, _ = _DICTS.load_romfs(dict_root)
    return count


def _init_worker(dict_root, options):
    global _OPTIONS
    count = _load_dicts(dict_root)
    _OPTIONS = options
    return count


def _reduce_one(job):
    """(source path, output path) -> (status, before bytes, after bytes, detail)."""
    source, out = job
    from hookymod.zs import frame_info
    try:
        raw = open(source, 'rb').read()
        decompressed = _DICTS.decompress(raw, max_output_size=1 << 31)
    except Exception as error:  # noqa: BLE001 - any decoder error means "leave this file alone"
        return 'skipped', 0, 0, 'decompress: %s' % str(error)[:120]
    if decompressed[:4] != b'FRES':
        return 'skipped', 0, 0, 'not a BFRES model'
    try:
        model = bfres_model.Bfres(decompressed)
    except bfres_model.BfresError as error:
        return 'skipped', 0, 0, 'not a model this tool understands: %s' % error
    problems = model.validate()
    if problems:
        if not _OPTIONS['force']:
            return 'skipped', 0, 0, 'input is not sound: %s' % problems[0]
    try:
        plans = bfres_model.plan_reduce(model, keep_lods=_OPTIONS['keep_lods'],
                                        cell=_OPTIONS['cell'])
        reduced = model.rebuild(plans)
    except bfres_model.BfresError as error:
        return 'skipped', 0, 0, 'refused: %s' % error
    problems = bfres_model.Bfres(reduced).validate()
    if problems:
        return 'refused', 0, 0, 'output would be broken: %s' % problems[0]
    if len(reduced) >= len(decompressed):
        return 'skipped', len(decompressed), len(reduced), 'no gain'
    if _OPTIONS['check'] or _OPTIONS['dry_run']:
        return 'would-change', len(decompressed), len(reduced), ''
    try:
        dict_id, _ = frame_info(raw)
        packed = _DICTS.compress(reduced, dict_id=dict_id, level=_OPTIONS['level'])
        # (a compressed file is only written after it decodes to exactly what was validated)
        if _DICTS.decompress(packed, max_output_size=1 << 31) != reduced:
            return 'refused', 0, 0, 'the re-compressed file does not decode to the reduced model'
    except Exception as error:  # noqa: BLE001 - the dictionary stack's errors, per file
        return 'skipped', 0, 0, 'compress: %s' % str(error)[:120]
    os.makedirs(os.path.dirname(out), exist_ok=True)
    with open(out, 'wb') as f:
        f.write(packed)
    return 'optimised', len(decompressed), len(reduced), '%d' % len(packed)


def _walk(romfs, only, limit):
    work = []
    for dirpath, _dirnames, filenames in os.walk(romfs):
        for name in sorted(filenames):
            if not name.endswith('.bfres.zs') or name.endswith('.anim.bfres.zs'):
                continue
            full = os.path.join(dirpath, name)
            rel = os.path.relpath(full, romfs)
            if only and only not in rel:
                continue
            work.append(full)
            if limit and len(work) >= limit:
                return work
    return work


def main(argv=None):
    parser = argparse.ArgumentParser(prog='optimise_romfs.py',
                                     description='Reduce every BFRES model in a romfs tree, validated.')
    parser.add_argument('romfs')
    parser.add_argument('out')
    parser.add_argument('--keep-lods', type=int, default=5, metavar='N',
                        help='keep the first N levels of detail per shape (default 5; 0 = all)')
    parser.add_argument('--cell', type=float, default=0.0, metavar='UNITS',
                        help='also weld vertices closer than UNITS (lossy; default off)')
    parser.add_argument('--only', default='', metavar='TEXT', help='only paths containing TEXT')
    parser.add_argument('--limit', type=int, default=0, metavar='N', help='stop after N models')
    parser.add_argument('--jobs', type=int, default=4, metavar='N', help='worker processes (default 4)')
    parser.add_argument('--dicts', default=None, metavar='DIR',
                        help="the zstd dictionaries' folder (default: the romfs tree)")
    parser.add_argument('--level', type=int, default=6, help='zstd compression level (default 6)')
    parser.add_argument('--check', action='store_true', help='validate and say what would change; write nothing')
    parser.add_argument('--dry-run', action='store_true', help='write nothing, only count')
    parser.add_argument('--force', action='store_true',
                        help='write models whose output validates although their input does not')
    args = parser.parse_args(argv)
    if not args.check and not args.dry_run and os.path.abspath(args.out) == os.path.abspath(args.romfs):
        parser.error('the output folder cannot be the romfs itself: write beside it')

    dict_root = args.dicts or args.romfs
    try:
        count = _load_dicts(dict_root)
    except Exception as error:  # noqa: BLE001 - the dictionary stack's errors
        print("cannot load the zstd dictionaries from %s: %s" % (dict_root, error), file=sys.stderr)
        return 2
    print('loaded %d zstd dictionaries from %s' % (count, dict_root))
    work = _walk(args.romfs, args.only, args.limit)
    print('%d models to reduce (%d workers, keep-lods %d, cell %g)%s'
          % (len(work), args.jobs, args.keep_lods, args.cell, ' (check only)' if args.check else ''))
    if not work:
        return 0
    started = time.time()
    options = {'keep_lods': args.keep_lods, 'cell': args.cell, 'check': args.check,
               'dry_run': args.dry_run, 'force': args.force, 'level': args.level}
    jobs = [(full, os.path.join(args.out, os.path.relpath(full, args.romfs))) for full in work]
    counts = {}
    before = after = 0
    with multiprocessing.Pool(max(1, args.jobs), initializer=_init_worker,
                              initargs=(dict_root, options)) as pool:
        for i, (status, a, b, detail) in enumerate(pool.imap_unordered(_reduce_one, jobs, chunksize=1)):
            counts[status] = counts.get(status, 0) + 1
            before += a
            after += b
            if status in ('skipped', 'refused') and detail:
                print('  %s: %s' % (status, detail))
            if (i + 1) % 100 == 0:
                print('  %d/%d' % (i + 1, len(jobs)), flush=True)
    seconds = time.time() - started
    print('done in %.1fs: %s' % (seconds, ', '.join('%d %s' % (n, k) for k, n in sorted(counts.items()))))
    if before:
        print('models: %d -> %d bytes (%.1f%% smaller)' % (before, after, 100.0 * (before - after) / before))
    return 1 if counts.get('refused') else 0


if __name__ == '__main__':
    sys.exit(main())
