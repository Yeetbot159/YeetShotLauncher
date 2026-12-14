#!/usr/bin/env python3
"""Read, validate and re-pack a BFRES v10 (nn::g3d2) model's geometry.

The CPU-side "file region" is copied byte for byte and patched in place; the GPU region (index
buffers, then vertex buffers) is rebuilt, and every field that points at or sizes a GPU buffer is
patched, including the relocation table.  Everything here was written from the published file-format
reference (EPD Wiki: Bfres 10.2, Common_nn::util, Common_nn::gfx); it holds no game data and the
tests build a synthetic model with it.

Why a shrink cannot just move the GPU bytes: the loader

  * copies the GPU region from the file offset/size in the memory-pool info at 0xb0 (+4 size, +8
    address) into GPU memory;
  * walks the relocation table (`_RLT`) and adds the runtime address of each section's region to
    every listed 64-bit pointer value (a value is a *file offset*; the two GPU sections are the
    index-buffer region and the vertex-buffer region);
  * reads buffer sizes from nn::gfx::BufferInfo (+0 size) and vertex/index locations from u32
    GPU-relative offsets (ResVertex+0x48, ResMesh+0x20).

All four have to stay consistent.  A shrink that only moves bytes and patches the obvious u32 offsets
leaves the loader relocating with stale section ranges, and one that guesses which head u64s are
pointers corrupts the buffer sizes (heads hold data that merely *looks* like a GPU offset).  See
README.md.

Layout this re-packer writes (the same shape retail files use, which is why an unchanged re-pack is
byte-identical to its input):

    file region [0, gpu_off)                  copied, patched in place
    GPU region  [gpu_off, +gpu_size)          index buffers then vertex buffers, each 0x100-aligned
    runtime pool [gpu_off+gpu_size, rlt)      copied unchanged
    relocation table                          copied, section ranges and self offset re-patched
"""

import struct

MAGIC = b'FRES'
SHAPE_SIZE = 0x60
MESH_SIZE = 0x38
BUFFER_ALIGN = 0x100
MAX_SECTIONS = 64
MAX_SHAPES = 4096
MAX_MESHES = 256
MAX_SUBMESHES = 1024
RLT_MAGIC = b'_RLT'
DIC_MAGICS = (0x00000000, 0x4349445f)  # (empty, or "_DIC" little-endian)
ATTR_FORMAT_R32G32B32_FLOAT = 0x1805


class BfresError(Exception):
    """The file is not a BFRES v10 model this tool understands, or an output would be broken."""


def u16(b, o):
    return struct.unpack_from('<H', b, o)[0]


def u32(b, o):
    return struct.unpack_from('<I', b, o)[0]


def u64(b, o):
    return struct.unpack_from('<Q', b, o)[0]


def _align(value, alignment):
    return (value + alignment - 1) // alignment * alignment


def _patch_u8(buf, off, value):
    struct.pack_into('<B', buf, off, value & 0xff)


def _patch_u16(buf, off, value):
    struct.pack_into('<H', buf, off, value & 0xffff)


def _patch_u32(buf, off, value):
    struct.pack_into('<I', buf, off, value & 0xffffffff)


def _patch_u64(buf, off, value):
    struct.pack_into('<Q', buf, off, value & 0xffffffffffffffff)


def nw_string(b, off, cap=4096):
    """A NintendoWare string (u16 length + UTF-8 bytes), or None when `off` is not one."""
    if not 0 < off <= len(b) - 2:
        return None
    n = u16(b, off)
    if n > cap or off + 2 + n > len(b):
        return None
    try:
        text = bytes(b[off + 2:off + 2 + n]).decode('utf-8')
    except UnicodeDecodeError:
        return None
    if any(ord(c) < 0x20 or ord(c) == 0x7f for c in text):
        return None
    return text


def index_width(mesh):
    return {1: 2, 2: 4}.get(mesh.index_format)


# ---------------------------------------------------------------------------------------------
# relocation table


class Section:
    """One file region of the relocation table; its pointers land at its section's runtime base."""

    __slots__ = ('index', 'base_in_file', 'off', 'size', 'first', 'count', 'header_off')

    def __init__(self, index, data, header_off):
        self.index = index
        self.header_off = header_off
        self.base_in_file = u64(data, header_off)
        self.off = u32(data, header_off + 8)
        self.size = u32(data, header_off + 0xc)
        self.first = u32(data, header_off + 0x10)
        self.count = u32(data, header_off + 0x14)

    @property
    def end(self):
        return self.off + self.size


class Entry:
    __slots__ = ('section', 'at', 'arrays', 'per', 'stride', 'header_off')

    def __init__(self, section, data, header_off):
        self.section = section
        self.header_off = header_off
        self.at = u32(data, header_off)
        self.arrays = u16(data, header_off + 4)
        self.per = data[header_off + 6]
        self.stride = data[header_off + 7]

    def slots(self):
        """File offsets of the pointer slots this entry lists."""
        step = 8 * (self.per + self.stride)
        for k in range(self.arrays):
            base = self.at + k * step
            for j in range(self.per):
                yield base + 8 * j


class RelocationTable:
    """The `_RLT` block: a section list naming file regions, and entries naming pointer slots whose
    values point into that section's region.

    The published reference calls an entry's `at` relative to its section's offset; in these files it
    is absolute.  Only the absolute reading puts every slot's value inside its own section's range
    (validate() enforces that, and tests/test_model_optimise.py checks it on a real file when
    LONGSHOT_MODEL_TEST_FILE names one).
    """

    def __init__(self, data):
        self.off = u32(data, 0x18)
        if not 0 < self.off <= len(data) - 0x10 or data[self.off:self.off + 4] != RLT_MAGIC:
            raise BfresError('no _RLT at 0x%x' % self.off)
        self.self_ptr = u32(data, self.off + 4)
        self.count = u32(data, self.off + 8)
        if self.count > MAX_SECTIONS:
            raise BfresError('%d relocation sections' % self.count)
        self.sections = [Section(i, data, self.off + 0x10 + i * 0x18) for i in range(self.count)]
        self.entries_at = self.off + 0x10 + 0x18 * self.count
        self.entries = []
        for sec in self.sections:
            for i in range(sec.count):
                header = self.entries_at + 8 * (sec.first + i)
                if header + 8 > len(data):
                    raise BfresError('a relocation entry runs past the end')
                self.entries.append(Entry(sec, data, header))
        if self.self_ptr != self.off:
            raise BfresError('the relocation table points at itself with 0x%x' % self.self_ptr)

    def slots(self):
        """(slot file offset, section) for every relocatable pointer in the file."""
        for entry in self.entries:
            for slot in entry.slots():
                yield slot, entry.section

    def section_of_value(self, value):
        for sec in self.sections:
            if sec.off <= value < sec.end:
                return sec
        return None


# ---------------------------------------------------------------------------------------------
# model structures


class Mesh:
    """A ResMesh (0x38 bytes): one level of detail of one shape."""

    __slots__ = ('off', 'submesh_off', 'submesh_count', 'index_off', 'index_count',
                 'topology', 'index_format', 'base_vertex')

    def __init__(self, data, off):
        self.off = off
        self.submesh_off = u64(data, off)
        self.submesh_count = u16(data, off + 0x34)
        self.index_off = u32(data, off + 0x20)
        self.topology = u32(data, off + 0x24)
        self.index_format = u32(data, off + 0x28)
        self.index_count = u32(data, off + 0x2c)
        self.base_vertex = u32(data, off + 0x30)
        if self.submesh_count > MAX_SUBMESHES:
            raise BfresError('%d submesh ranges in a mesh' % self.submesh_count)

    def submeshes(self, data):
        """[(byte offset into the index buffer, index count)] as stored."""
        out = []
        for k in range(self.submesh_count):
            p = self.submesh_off + 8 * k
            if p + 8 > len(data):
                raise BfresError('a submesh range runs past the end')
            out.append((u32(data, p), u32(data, p + 4)))
        return out


class Vertex:
    """A ResVertex (FVTX).  Only one vertex buffer per vertex is understood."""

    __slots__ = ('off', 'data_off', 'count', 'stride', 'buffer_size', 'attribute_count',
                 'buffer_count', 'position_offset')

    def __init__(self, data, off):
        self.off = off
        self.attribute_count = data[off + 0x4c]
        self.buffer_count = data[off + 0x4d]
        stride_array = u64(data, off + 0x38)
        self.stride = u32(data, stride_array) if self.buffer_count else 0
        self.data_off = u32(data, off + 0x48)
        self.count = u32(data, off + 0x50)
        buffer_info = u64(data, off + 0x30)
        self.buffer_size = u32(data, buffer_info) if buffer_info else 0
        self.position_offset = None
        attributes = u64(data, off + 8)
        for a in range(min(self.attribute_count, 64)):
            p = attributes + a * 0x10
            if u32(data, p + 8) == ATTR_FORMAT_R32G32B32_FLOAT and data[p + 0xe] == 0:
                self.position_offset = u16(data, p + 0xc)
                break


class Shape:
    """A ResShape (FSHP, 0x60 bytes)."""

    __slots__ = ('off', 'name', 'vertex_off', 'mesh_array', 'mesh_count', 'material_index',
                 'meshes', 'vertex')

    def __init__(self, data, off):
        self.off = off
        self.name = nw_string(data, u64(data, off + 8))
        self.vertex_off = u64(data, off + 0x10)
        self.mesh_array = u64(data, off + 0x18)
        self.mesh_count = data[off + 0x5b]
        self.material_index = u16(data, off + 0x52)
        if self.mesh_count > MAX_MESHES:
            raise BfresError('%d meshes in a shape' % self.mesh_count)
        self.meshes = [Mesh(data, self.mesh_array + i * MESH_SIZE) for i in range(self.mesh_count)]
        self.vertex = Vertex(data, self.vertex_off)

    def lod_vertex_counts(self):
        """Vertices per level of detail.  Each LOD owns a contiguous run of the shape's vertex buffer
        starting at its mesh's base vertex; the last run ends at the vertex count."""
        if not self.meshes:
            return []
        counts = []
        for i, mesh in enumerate(self.meshes):
            end = self.meshes[i + 1].base_vertex if i + 1 < len(self.meshes) else self.vertex.count
            counts.append(end - mesh.base_vertex)
        return counts


class IndexBuffer:
    """One mesh's index data in the GPU region."""

    __slots__ = ('shape', 'mesh', 'off', 'count', 'size', 'indices')

    def __init__(self, data, gpu_off, shape, mesh):
        self.shape = shape
        self.mesh = mesh
        self.count = mesh.index_count
        width = index_width(mesh)
        if width is None:
            raise BfresError('index format %d' % mesh.index_format)
        self.size = self.count * width
        self.off = gpu_off + mesh.index_off
        if self.off + self.size > len(data):
            raise BfresError('an index buffer runs past the end')
        self.indices = list(struct.unpack_from('<%d%s' % (self.count, 'H' if width == 2 else 'I'),
                                               data, self.off)) if self.count else []


class VertexBuffer:
    """One shape's vertex data in the GPU region."""

    __slots__ = ('shape', 'off', 'size', 'stride', 'count', 'data')

    def __init__(self, data, gpu_off, shape):
        v = shape.vertex
        self.shape = shape
        self.stride = v.stride
        self.count = v.count
        self.size = v.buffer_size
        self.off = gpu_off + v.data_off
        if self.off + self.size > len(data):
            raise BfresError('a vertex buffer runs past the end')
        self.data = bytes(data[self.off:self.off + self.size])


# ---------------------------------------------------------------------------------------------
# geometry plans


def plan_identity(bfres):
    """The geometry exactly as it is (re-packing it reproduces the input byte for byte)."""
    return _plan(bfres)


def plan_reduce(bfres, keep_lods=0, cell=0.0):
    """The reduction plans: optionally keep only the first `keep_lods` levels of detail (0 = all), and
    optionally weld vertices on a `cell`-sized position grid (0 = off).

    Retail models hold one vertex run and one index buffer per LOD, so dropping trailing LODs removes
    their whole vertex and index bytes.  The mesh count does not change: a dropped LOD's descriptor is
    rewritten to draw the last kept LOD, so however the game picks a LOD it still gets valid data.
    Welding is lossy (vertices closer than `cell` collapse to the first record of the group).
    """
    if keep_lods and not 1 <= keep_lods <= MAX_MESHES:
        raise BfresError('--keep-lods must be at least 1')
    if cell < 0:
        raise BfresError('--cell cannot be negative')
    plans = []
    for shape, vbuf in zip(bfres.shapes, bfres.vertex_buffers):
        buffers = [b for b in bfres.index_buffers if b.shape is shape]
        if len(buffers) != len(shape.meshes):
            raise BfresError('shape %r: %d meshes, %d index buffers'
                             % (shape.name, len(shape.meshes), len(buffers)))
        counts = shape.lod_vertex_counts()
        kept = min(keep_lods, len(shape.meshes)) if keep_lods else len(shape.meshes)
        stride = shape.vertex.stride
        pos_at = shape.vertex.position_offset
        weld = cell > 0
        if weld and pos_at is None:
            raise BfresError('shape %r has no R32G32B32_Float position attribute' % shape.name)
        vertex = bytearray()
        base = 0
        meshes = []
        for i, (mesh, buf, lod_count) in enumerate(zip(shape.meshes, buffers, counts)):
            if i >= kept:
                break
            records = vbuf.data[mesh.base_vertex * stride:(mesh.base_vertex + lod_count) * stride]
            remap = None
            new_count = lod_count
            if weld:
                records, remap, new_count = _weld(records, lod_count, stride, pos_at, cell)
            if remap is None:
                indices = list(buf.indices)
                submeshes = mesh.submeshes(bfres.data)
            else:
                indices, submeshes = _simplify(mesh, buf.indices, mesh.submeshes(bfres.data), remap)
            vertex += records
            meshes.append({'indices': indices, 'submeshes': submeshes, 'base_vertex': base})
            base += new_count
        plans.append({'vertex': bytes(vertex), 'vertex_count': base, 'meshes': meshes})
    return plans


def plan_keep_lods(bfres, keep):
    """Keep only the first `keep` levels of detail."""
    return plan_reduce(bfres, keep_lods=keep)


def plan_decimate(bfres, cell):
    """Weld vertices on a `cell`-sized position grid in every LOD and drop degenerate triangles."""
    return plan_reduce(bfres, cell=cell)


def _plan(bfres):
    """The geometry as parsed, ready to re-pack."""
    plans = []
    for shape, vbuf in zip(bfres.shapes, bfres.vertex_buffers):
        buffers = [b for b in bfres.index_buffers if b.shape is shape]
        plans.append({
            'vertex': vbuf.data,
            'vertex_count': vbuf.count,
            'meshes': [{'indices': list(buf.indices),
                        'submeshes': mesh.submeshes(bfres.data),
                        'base_vertex': mesh.base_vertex}
                       for mesh, buf in zip(shape.meshes, buffers)],
        })
    return plans


def _weld(vertex_bytes, count, stride, pos_at, cell):
    """Cluster the LOD's vertices on a position grid; return (records, old->new, new count)."""
    groups = {}
    remap = [0] * count
    records = bytearray()
    for i in range(count):
        rec = vertex_bytes[i * stride:(i + 1) * stride]
        x, y, z = struct.unpack_from('<3f', rec, pos_at)
        key = (round(x / cell), round(y / cell), round(z / cell))
        got = groups.get(key)
        if got is None:
            got = groups[key] = len(groups)
            records += rec
        remap[i] = got
    return bytes(records), remap, len(groups)


def _simplify(mesh, indices, submeshes, remap):
    """Remap an index buffer through `remap`, drop degenerate triangles, and rebuild the submesh
    ranges (byte offset, index count) over the new buffer."""
    width = index_width(mesh)
    if width is None:
        raise BfresError('index format %d' % mesh.index_format)
    mapped = [remap[i] for i in indices]
    if mesh.topology != 3:
        return mapped, list(submeshes)
    total = len(mapped)
    keep = [True] * total
    for t in range(0, total - 2, 3):
        a, b, c = mapped[t], mapped[t + 1], mapped[t + 2]
        if a == b or b == c or a == c:
            keep[t] = keep[t + 1] = keep[t + 2] = False
    if all(keep):
        return mapped, list(submeshes)
    # (every kept index, and how many kept so far at each old position)
    before = [0] * (total + 1)
    out = []
    for i in range(total):
        before[i] = len(out)
        if keep[i]:
            out.append(mapped[i])
    before[total] = len(out)
    ranges = []
    for byte_off, count in submeshes:
        start = byte_off // width
        end = min(total, start + count)
        kept = before[end] - before[start]
        ranges.append((before[start] * width, kept))
    return out, ranges


# ---------------------------------------------------------------------------------------------
# the file


class Bfres:
    """A parsed BFRES v10 model, enough of it to re-pack geometry."""

    def __init__(self, data):
        if len(data) < 0x200 or bytes(data[:4]) != MAGIC:
            raise BfresError('not a FRES file')
        self.data = bytes(data)
        self.version = (self.data[0xa], self.data[9], self.data[8])
        if self.version[0] != 10:
            raise BfresError('BFRES version %d (only 10.x is understood)' % self.version[0])
        if u16(self.data, 0xc) != 0xfeff:
            raise BfresError('not little endian')
        self.file_size = u32(self.data, 0x1c)
        self.pool_info_off = u64(self.data, 0xb0)
        if not 0 < self.pool_info_off < len(self.data):
            raise BfresError('no memory-pool info')
        self.gpu_off = u64(self.data, self.pool_info_off + 8)
        self.gpu_size = u32(self.data, self.pool_info_off + 4)
        if not (0 < self.gpu_off < len(self.data) and 0 < self.gpu_size <= len(self.data) - self.gpu_off):
            raise BfresError('GPU region 0x%x+0x%x does not fit the file' % (self.gpu_off, self.gpu_size))
        self.runtime_off = self.gpu_off + self.gpu_size
        self.rlt = RelocationTable(self.data)
        self.model_off = u64(self.data, 0x28)
        if self.data[self.model_off:self.model_off + 4] != b'FMDL':
            raise BfresError('no FMDL at 0x%x' % self.model_off)
        self.model_name = nw_string(self.data, u64(self.data, self.model_off + 8))
        self.shape_count = u16(self.data, self.model_off + 0x6a)
        self.material_count = u16(self.data, self.model_off + 0x6c)
        if self.shape_count > MAX_SHAPES:
            raise BfresError('%d shapes' % self.shape_count)
        shape_array = u64(self.data, self.model_off + 0x28)
        self.shapes = [Shape(self.data, shape_array + i * SHAPE_SIZE) for i in range(self.shape_count)]
        self.vertex_buffers = []
        self.index_buffers = []
        for shape in self.shapes:
            self.vertex_buffers.append(VertexBuffer(self.data, self.gpu_off, shape))
            for mesh in shape.meshes:
                self.index_buffers.append(IndexBuffer(self.data, self.gpu_off, shape, mesh))
        self.instructions = []
        for shape in self.shapes:
            self.instructions.extend(mesh for mesh in shape.meshes)

    # -- what is in it ------------------------------------------------------------------------

    def summary(self):
        return {
            'file_bytes': len(self.data),
            'gpu_bytes': self.gpu_size,
            'cpu_bytes': len(self.data) - self.gpu_size,
            'shapes': len(self.shapes),
            'meshes': len(self.index_buffers),
            'vertices': sum(b.count for b in self.vertex_buffers),
            'indices': sum(b.count for b in self.index_buffers),
            'vertex_bytes': sum(b.size for b in self.vertex_buffers),
            'index_bytes': sum(b.size for b in self.index_buffers),
            'runtime_bytes': self.rlt.off - self.runtime_off,
            'relocation_slots': sum(1 for _ in self.rlt.slots()),
        }

    # -- validation ---------------------------------------------------------------------------

    def validate(self):
        """Every structural invariant this tool relies on (and the loader needs), as a problem list."""
        problems = []

        def bad(message):
            if len(problems) < 100:
                problems.append(message)

        data = self.data
        if self.file_size != len(data):
            bad('header file size 0x%x != 0x%x' % (self.file_size, len(data)))
        if self.runtime_off > self.rlt.off:
            bad('GPU region 0x%x..0x%x overlaps the relocation table at 0x%x'
                % (self.gpu_off, self.runtime_off, self.rlt.off))
        # the relocation table's regions and the pointers listed for them
        regions = []
        for sec in self.rlt.sections:
            if sec.size:
                regions.append((sec.off, sec.end, sec))
        for i, (lo, hi, sec) in enumerate(regions):
            for lo2, hi2, sec2 in regions[i + 1:]:
                if lo < hi2 and lo2 < hi:
                    bad('relocation sections %d and %d overlap' % (sec.index, sec2.index))
        for slot, sec in self.rlt.slots():
            if slot + 8 > len(data):
                bad('a relocation slot 0x%x is past the end' % slot)
                continue
            value = u64(data, slot)
            if value and not (sec.off <= value < sec.end):
                bad('pointer at 0x%x (0x%x) is outside its section %d (0x%x..0x%x)'
                    % (slot, value, sec.index, sec.off, sec.end))
        # the GPU region tiles into index buffers then vertex buffers
        index_end = self.gpu_off
        for buf in self.index_buffers:
            if not 0 < buf.count or not buf.size:
                continue
            if buf.off != index_end:
                bad('index buffer for mesh 0x%x starts at 0x%x, expected 0x%x'
                    % (buf.mesh.off, buf.off, index_end))
            index_end = _align(buf.off + buf.size, BUFFER_ALIGN)
            if buf.off + buf.size > self.runtime_off:
                bad('index buffer for mesh 0x%x runs past the GPU region' % buf.mesh.off)
        vertex_end = index_end
        for buf in self.vertex_buffers:
            if buf.off != vertex_end:
                bad('vertex buffer for shape %r starts at 0x%x, expected 0x%x'
                    % (buf.shape.name, buf.off, vertex_end))
            vertex_end = _align(buf.off + buf.size, BUFFER_ALIGN)
            if buf.off + buf.size > self.runtime_off:
                bad('vertex buffer for shape %r runs past the GPU region' % buf.shape.name)
        if vertex_end > self.runtime_off:
            bad('the buffers end at 0x%x, past the GPU region end 0x%x' % (vertex_end, self.runtime_off))
        # each shape's vertex data and every LOD's indices
        for shape, vbuf in zip(self.shapes, self.vertex_buffers):
            if shape.name is None:
                bad('shape at 0x%x has no name' % shape.off)
            if not shape.meshes:
                bad('shape %r has no meshes' % shape.name)
                continue
            if shape.material_index >= self.material_count:
                bad('shape %r uses material %d of %d' % (shape.name, shape.material_index,
                                                         self.material_count))
            stride = shape.vertex.stride
            if not 0 < stride <= 256 or stride % 4:
                bad('shape %r has vertex stride %d' % (shape.name, stride))
            if shape.vertex.count * stride != vbuf.size:
                bad('shape %r: vertex count %d * stride %d != buffer size %d'
                    % (shape.name, shape.vertex.count, stride, vbuf.size))
            if shape.vertex.position_offset is None:
                bad('shape %r has no R32G32B32_Float position attribute' % shape.name)
            elif shape.vertex.position_offset + 12 > stride:
                bad('shape %r: position attribute 0x%x does not fit stride %d'
                    % (shape.name, shape.vertex.position_offset, stride))
            if shape.vertex.attribute_count == 0:
                bad('shape %r has no vertex attributes' % shape.name)
            counts = shape.lod_vertex_counts()
            if sums := sum(counts):
                if sums != shape.vertex.count:
                    bad('shape %r: LOD vertex runs sum to %d, vertex count is %d'
                        % (shape.name, sums, shape.vertex.count))
            for count in counts:
                if count < 0:
                    bad('shape %r: a LOD vertex run is negative' % shape.name)
            buffers = [b for b in self.index_buffers if b.shape is shape]
            for mesh, buf, lod_count in zip(shape.meshes, buffers, counts):
                if mesh.index_count and mesh.topology != 3:
                    bad('shape %r mesh 0x%x is not triangles (topology %d)'
                        % (shape.name, mesh.off, mesh.topology))
                if mesh.index_count % 3:
                    bad('shape %r mesh 0x%x index count %d is not a multiple of 3'
                        % (shape.name, mesh.off, mesh.index_count))
                if mesh.index_format not in (1, 2):
                    bad('shape %r mesh 0x%x index format %d' % (shape.name, mesh.off, mesh.index_format))
                width = index_width(mesh) or 2
                if buf.indices and mesh.base_vertex + max(buf.indices) >= shape.vertex.count:
                    bad('shape %r mesh 0x%x: index %d + base vertex %d >= vertex count %d'
                        % (shape.name, mesh.off, max(buf.indices), mesh.base_vertex,
                           shape.vertex.count))
                if buf.indices and max(buf.indices) >= lod_count:
                    bad('shape %r mesh 0x%x: index %d beyond its LOD run of %d vertices'
                        % (shape.name, mesh.off, max(buf.indices), lod_count))
                info = u64(data, mesh.off + 0x18)
                if info and u32(data, info) != mesh.index_count * width:
                    bad('shape %r mesh 0x%x: buffer-info size %d != %d'
                        % (shape.name, mesh.off, u32(data, info), mesh.index_count * width))
                ranges = mesh.submeshes(data)
                expected = 0
                for byte_off, count in ranges:
                    if byte_off != expected * width:
                        bad('shape %r mesh 0x%x: submesh at %d bytes, expected %d'
                            % (shape.name, mesh.off, byte_off, expected * width))
                    if count % 3:
                        bad('shape %r mesh 0x%x: submesh index count %d is not triangles'
                            % (shape.name, mesh.off, count))
                    expected += count
                if ranges and expected != mesh.index_count:
                    bad('shape %r mesh 0x%x: submesh ranges cover %d of %d indices'
                        % (shape.name, mesh.off, expected, mesh.index_count))
                if not ranges and mesh.index_count:
                    bad('shape %r mesh 0x%x: %d indices in no submesh range'
                        % (shape.name, mesh.off, mesh.index_count))
        # the dictionaries still name every shape and material
        shape_dic = _dictionary(data, u64(data, self.model_off + 0x30))
        if shape_dic is None:
            bad('the shape dictionary does not parse')
        else:
            keys = {node['key'] for node in shape_dic['nodes']}
            for shape in self.shapes:
                if shape.name not in keys:
                    bad('shape %r is not a key of the shape dictionary' % shape.name)
        material_dic = _dictionary(data, u64(data, self.model_off + 0x40))
        if material_dic is None:
            bad('the material dictionary does not parse')
        else:
            if material_dic['count'] != self.material_count:
                bad('the material dictionary has %d keys, the model %d'
                    % (material_dic['count'], self.material_count))
            for name in material_dic['keys']:
                if name is None:
                    bad('a material dictionary key does not parse')
        model_dic = _dictionary(data, u64(data, 0x30))
        if model_dic is None:
            bad('the model dictionary does not parse')
        elif self.model_name not in {node['key'] for node in model_dic['nodes']}:
            bad('%r is not a key of the model dictionary' % self.model_name)
        return problems

    # -- re-packing ---------------------------------------------------------------------------

    def rebuild(self, plans, identity=False):
        """The file with the GPU region re-packed from `plans` (see plan_identity and friends).
        Raises BfresError when a plan does not fit the file's structures.  `identity` keeps the
        retail GPU padding, which makes an unchanged re-pack byte-identical to the input."""
        if len(plans) != len(self.shapes):
            raise BfresError('%d geometries for %d shapes' % (len(plans), len(self.shapes)))
        data = self.data
        head = bytearray(data[:self.gpu_off])
        gpu = bytearray()
        index_offsets = {}
        for shape, plan in zip(self.shapes, plans):
            buffers = [b for b in self.index_buffers if b.shape is shape]
            if len(plan['meshes']) > len(shape.meshes) or len(buffers) != len(shape.meshes):
                raise BfresError('shape %r: %d meshes in the plan, %d in the file'
                                 % (shape.name, len(plan['meshes']), len(shape.meshes)))
            _patch_u8(head, shape.off + 0x5b, len(plan['meshes']))
            for mesh, buf, mesh_plan in zip(shape.meshes, buffers, plan['meshes']):
                width = index_width(mesh)
                while len(gpu) % BUFFER_ALIGN:
                    gpu.append(0)
                index_offsets[id(mesh)] = len(gpu)
                gpu += _write_indices(mesh_plan['indices'], width)
                info = u64(head, mesh.off + 0x18)
                if info:
                    _patch_u32(head, info, len(mesh_plan['indices']) * width)
                _patch_u32(head, mesh.off + 0x20, index_offsets[id(mesh)])
                _patch_u32(head, mesh.off + 0x2c, len(mesh_plan['indices']))
                _patch_u16(head, mesh.off + 0x34, len(mesh_plan['submeshes']))
                submesh_off = u64(head, mesh.off)
                for k, (byte_off, count) in enumerate(mesh_plan['submeshes']):
                    _patch_u32(head, submesh_off + 8 * k, byte_off)
                    _patch_u32(head, submesh_off + 8 * k + 4, count)
                _patch_u32(head, mesh.off + 0x30, mesh_plan['base_vertex'])
            # (a dropped LOD's descriptor stays in the mesh array but past the count: leave nothing in
            # it that points at or sizes data that has moved)
            for mesh in shape.meshes[len(plan['meshes']):]:
                info = u64(head, mesh.off + 0x18)
                if info:
                    _patch_u32(head, info, 0)
                _patch_u32(head, mesh.off + 0x20, 0)
                _patch_u32(head, mesh.off + 0x2c, 0)
                _patch_u32(head, mesh.off + 0x30, 0)
                _patch_u16(head, mesh.off + 0x34, 0)
        index_total = _align(len(gpu), BUFFER_ALIGN)
        while len(gpu) % BUFFER_ALIGN:
            gpu.append(0)
        vertex_offsets = {}
        for shape, plan in zip(self.shapes, plans):
            while len(gpu) % BUFFER_ALIGN:
                gpu.append(0)
            vertex_offsets[id(shape.vertex)] = len(gpu)
            gpu += plan['vertex']
            vertex = shape.vertex
            _patch_u32(head, vertex.off + 0x48, vertex_offsets[id(vertex)])
            _patch_u32(head, vertex.off + 0x50, plan['vertex_count'])
            info = u64(head, vertex.off + 0x30)
            if info:
                _patch_u32(head, info, len(plan['vertex']))
        while len(gpu) % BUFFER_ALIGN:
            gpu.append(0)
        # (the retail files pad the GPU region; an unchanged re-pack keeps that padding)
        if identity:
            while len(gpu) < self.gpu_size:
                gpu.append(0)
            if len(gpu) > self.gpu_size:
                raise BfresError('the identity re-pack does not fit the original GPU region')
        new_gpu_size = len(gpu)
        offsets = self._section_offsets(index_total, new_gpu_size)
        # the runtime-pool region and the relocation table, moved after the smaller GPU region
        tail = bytearray(data[self.runtime_off:])
        tail_base = self.runtime_off
        new_rlt_off = offsets['relocation'][0]
        _patch_u32(tail, self.rlt.off - tail_base + 4, new_rlt_off)
        for sec in self.rlt.sections:
            off, size = offsets['section%d' % sec.index]
            _patch_u32(tail, sec.header_off - tail_base + 8, off)
            _patch_u32(tail, sec.header_off - tail_base + 0xc, size)
        remap = self._value_remap(index_offsets, vertex_offsets, offsets)
        for slot, _section in self.rlt.slots():
            value = u64(head, slot)
            if value:
                new_value = remap(value)
                if new_value != value:
                    _patch_u64(head, slot, new_value)
        # header: file size, GPU region, relocation table
        out = head + gpu + tail
        _patch_u32(out, 0x1c, len(out))
        _patch_u32(out, 0x16c, new_gpu_size)
        _patch_u64(out, 0x170, self.gpu_off)
        _patch_u32(out, 0x18, new_rlt_off)
        return bytes(out)

    def _section_offsets(self, index_total, gpu_len):
        """(new file offset, new size) of each section's region."""
        runtime_off = self.gpu_off + gpu_len
        relocation_off = runtime_off + (self.rlt.off - self.runtime_off)
        offsets = {}
        for sec in self.rlt.sections:
            if sec.off == 0:
                offsets['section%d' % sec.index] = (0, sec.size)
            elif sec.off == self.gpu_off:
                offsets['section%d' % sec.index] = (self.gpu_off, index_total)
            elif self.gpu_off < sec.off < self.runtime_off:
                offsets['section%d' % sec.index] = (self.gpu_off + index_total,
                                                    gpu_len - index_total)
            elif sec.off == self.runtime_off:
                offsets['section%d' % sec.index] = (runtime_off, sec.size)
            elif sec.off == self.rlt.off:
                offsets['section%d' % sec.index] = (relocation_off, sec.size)
            else:
                raise BfresError('relocation section %d sits at an offset this tool does not map: 0x%x'
                                 % (sec.index, sec.off))
        offsets['runtime'] = (runtime_off, None)
        offsets['relocation'] = (relocation_off, None)
        return offsets

    def _value_remap(self, index_offsets, vertex_offsets, offsets):
        """Map an old pointer value (a file offset) to its new one for regions that moved."""
        moved = []
        for buf in self.index_buffers:
            if buf.size and id(buf.mesh) in index_offsets:
                moved.append((buf.off, buf.size, self.gpu_off + index_offsets[id(buf.mesh)]))
        for buf in self.vertex_buffers:
            if buf.size:
                moved.append((buf.off, buf.size, self.gpu_off + vertex_offsets[id(buf.shape.vertex)]))
        old_gpu_end = self.runtime_off
        runtime_delta = offsets['runtime'][0] - self.runtime_off

        def remap(value):
            if value == self.gpu_off:
                return value  # (the pool address itself)
            if self.gpu_off < value < old_gpu_end:
                for old, size, new in moved:
                    if old <= value < old + size:
                        return new + (value - old)
                raise BfresError('GPU pointer 0x%x is not inside a data buffer' % value)
            if old_gpu_end <= value < self.rlt.off:
                return value + runtime_delta
            return value
        return remap


def _write_indices(indices, width):
    if width is None:
        raise BfresError('index format not understood')
    if not indices:
        return b''
    if width == 2:
        if max(indices) > 0xffff:
            raise BfresError('index %d does not fit a u16' % max(indices))
        return struct.pack('<%dH' % len(indices), *indices)
    return struct.pack('<%dI' % len(indices), *indices)


def _dictionary(data, off):
    """Parse an nn::util::ResDic into its node keys (None when it is not one)."""
    if not 0x18 <= off <= len(data) - 0x18:
        return None
    magic = u32(data, off)
    count = u32(data, off + 4)
    if magic not in DIC_MAGICS or count > MAX_SHAPES * 4:
        return None
    nodes = []
    keys = []
    for i in range(count):
        p = off + 0x18 + 0x10 * i
        if p + 0x10 > len(data):
            return None
        key = nw_string(data, u64(data, p + 8))
        node = {'ref': u32(data, p), 'left': u16(data, p + 4), 'right': u16(data, p + 6),
                'key': key, 'key_off': u64(data, p + 8)}
        nodes.append(node)
        keys.append(key)
    return {'off': off, 'count': count, 'nodes': nodes, 'keys': keys}
