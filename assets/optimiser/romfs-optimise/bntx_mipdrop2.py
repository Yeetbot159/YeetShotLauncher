#!/usr/bin/env python3
"""Drop the top mip of every texture in a BNTX `Ounc` container AND remove its bytes, so the
game's loader (which copies the data block) sees a matching, smaller block.

    python3 tools/bntx_mipdrop2.py <in.bntx> <out.bntx>

For each BRTI: the mip-0 bytes of every layer are cut from the data block, the block and
relocation table shrink, the header's rlt/size and the BRTD size are repointed, and the mip
pointer table shifts left (new mip N = old mip N+1, minus the removed per-layer size).
"""
import struct
import sys


def u32(b, o):
    return struct.unpack_from('<I', b, o)[0]


def u16(b, o):
    return struct.unpack_from('<H', b, o)[0]


def u64(b, o):
    return struct.unpack_from('<Q', b, o)[0]


def drop_bytes(src):
    """The mip-dropped BNTX with each texture's mip-0 bytes removed and every pointer/field the
    game's loader reads repointed, or `None` when it is no BNTX or no texture had a mip to drop.
    """
    out = bytearray(src)
    count = u32(out, 0x24)
    array = u32(out, 0x28)
    # cuts: (offset, length) sorted descending so the file shrinks from the end
    cuts = []
    dropped = []  # (brti, mips, step, layers) for the repoint pass
    changed = 0
    for i in range(count):
        brti = u32(out, array + i * 8) if count > 1 else u32(out, array)
        if out[brti:brti + 4] != b'BRTI':
            continue
        mips = u16(out, brti + 0x16)
        if mips < 2:
            continue
        mip0 = u64(out, brti + 0x2a0)
        mip1 = u64(out, brti + 0x2a0 + 8)
        step = mip1 - mip0
        if step <= 0 or step > (1 << 30):
            continue
        layers = u32(out, brti + 0x30) or 1
        stride = u32(out, brti + 0x50) // layers
        # cut mip 0 from every layer's chain (layer 0's first, then the next layer's)
        for l in range(layers):
            cuts.append((mip0 + l * stride, step))
        dropped.append((brti, mips, step, layers))
        changed += 1
    if not changed:
        return None
    # apply the cuts (each removes `step` bytes at its offset; descending keeps offsets valid)
    cuts.sort(reverse=True)
    for off, length in cuts:
        del out[off:off + length]
    total_removed = sum(length for _, length in cuts)
    # fix every BRTI: mips, width/height, size, and the mip pointer table (new N = old N+1 - step)
    for brti, mips, step, layers in dropped:
        struct.pack_into('<H', out, brti + 0x16, mips - 1)
        struct.pack_into('<I', out, brti + 0x24, u32(out, brti + 0x24) >> 1)
        struct.pack_into('<I', out, brti + 0x28, u32(out, brti + 0x28) >> 1)
        struct.pack_into('<I', out, brti + 0x50, u32(out, brti + 0x50) - step * layers)
        for n in range(mips - 1):
            struct.pack_into('<Q', out, brti + 0x2a0 + n * 8, u64(src, brti + 0x2a0 + (n + 1) * 8) - step)
    # the header's rlt and file size, and the BRTD size: all before the tail, so they shrink by the
    # removed bytes before them
    old_rlt = u32(src, 0x18)
    removed_before_rlt = sum(length for off, length in cuts if off <= old_rlt)
    new_rlt = old_rlt - removed_before_rlt
    struct.pack_into('<I', out, 0x18, new_rlt)
    struct.pack_into('<I', out, 0x1C, u32(src, 0x1C) - total_removed)
    brtd = u32(src, 0x30)
    struct.pack_into('<Q', out, brtd + 8, u64(src, brtd + 8) - total_removed)
    # the relocation table: its self pointer, each section's byte range, and the mip table's
    # entry count. Every value is read from the ORIGINAL table's place (`src` at `old_rlt`, not the
    # shifted `new_rlt`), then written at its shifted place in `out`.
    if out[new_rlt:new_rlt + 4] == b'_RLT':
        struct.pack_into('<I', out, new_rlt + 4, new_rlt)
        ns = u32(src, old_rlt + 8)
        for k in range(ns):
            s = old_rlt + 0x10 + 0x18 * k
            off = u32(src, s + 8)
            size = u32(src, s + 0xc)
            removed_before_off = sum(length for o, length in cuts if o < off)
            removed_in = sum(length for o, length in cuts if off <= o < off + size)
            if removed_before_off:
                struct.pack_into('<I', out, new_rlt + 0x10 + 0x18 * k + 8, off - removed_before_off)
            if removed_in:
                struct.pack_into('<I', out, new_rlt + 0x10 + 0x18 * k + 0xc, size - removed_in)
        # the relocation entries: the mip pointer table's entry (its `at` is the table) loses one
        # pointer, so its `offs` count (the byte at +6) drops from mips to mips-1.
        eb = old_rlt + 0x10 + 0x18 * ns
        nent = sum(u32(src, old_rlt + 0x10 + 0x18 * k + 0x14) for k in range(ns))
        for e in range(nent):
            p = eb + 8 * e
            at = u32(src, p)
            for brti, mips, step, layers in dropped:
                if at == brti + 0x2a0:
                    struct.pack_into('<B', out, p - removed_before_rlt + 6, mips - 1)
    return bytes(out)


def main():
    if len(sys.argv) < 3:
        raise SystemExit(__doc__)
    src = open(sys.argv[1], 'rb').read()
    dropped = drop_bytes(src)
    if dropped is None:
        open(sys.argv[2], 'wb').write(src)
        print('no textures with a mip to drop')
    else:
        open(sys.argv[2], 'wb').write(dropped)
        print('dropped mip 0; wrote %s (%d -> %d bytes)' % (sys.argv[2], len(src), len(dropped)))


if __name__ == '__main__':
    main()
