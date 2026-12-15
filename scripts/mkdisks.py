#!/usr/bin/env python3
"""Build the MikroOS storage test disks (pure Python, no root, no mtools).

Creates, in the output directory (default: <repo>/target/disks):

  esp-gpt.img  64 MiB  GPT: p1 "EFI System" FAT32 (label ESP), p2 "Basic data"
                       FAT16 (label DATA16)            -> AHCI (sata0)
  nvme.img     32 MiB  MBR: p1 type 0x06 FAT16 (NVMEFAT16), p2 type 0x01
                       FAT12 (NVMEFAT12)               -> NVMe (nvme0n1)
  vblk.img     16 MiB  unpartitioned "superfloppy" FAT16 (VIRTIO) -> virtio-blk (vda)

Every volume gets the same tree: EFI/BOOT/BOOTX64.EFI, long names with
spaces / Unicode / mixed case, an all-lowercase 8.3 name (NT case flags), a
nested directory, a directory big enough to span several clusters, a
deliberately fragmented file, and MANIFEST.TXT ("<size> <crc32-hex> <path>"
per file) which the kernel's boot self-test re-reads to verify every byte.

Usage: scripts/mkdisks.py [outdir]
"""
import os
import struct
import sys
import uuid
import zlib

SECTOR = 512
DOS_DATE = ((2024 - 1980) << 9) | (5 << 5) | 6
DOS_TIME = (12 << 11) | (34 << 5) | (56 // 2)


def crc32(b):
    return zlib.crc32(b) & 0xFFFFFFFF


class Node:
    def __init__(self, name, is_dir, data=b"", fragment=False):
        self.name = name
        self.is_dir = is_dir
        self.data = data
        self.fragment = fragment
        self.children = []
        self.cluster = 0
        self.short = None
        self.nt_flags = 0


class FatImage:
    """A FAT12/16/32 volume built in memory."""

    def __init__(self, sectors, bits, spc, label, root_entries=512):
        self.sectors = sectors
        self.bits = bits
        self.spc = spc
        self.label = label.upper()[:11]
        self.reserved = 32 if bits == 32 else 1
        self.root_entries = 0 if bits == 32 else root_entries
        self.root_secs = (self.root_entries * 32 + SECTOR - 1) // SECTOR
        self.nfats = 2
        fatsz = 1
        while True:
            data = sectors - self.reserved - self.root_secs - self.nfats * fatsz
            clusters = data // spc
            need = ((clusters + 2) * bits + 7) // 8
            need = (need + SECTOR - 1) // SECTOR
            if need <= fatsz:
                break
            fatsz = need
        self.fatsz = fatsz
        self.clusters = clusters
        kind = 12 if clusters < 4085 else 16 if clusters < 65525 else 32
        if kind != bits:
            raise SystemExit(f"{label}: geometry gives FAT{kind}, wanted FAT{bits} ({clusters} clusters)")
        self.data_start = self.reserved + self.nfats * fatsz + self.root_secs
        self.fat = [0] * (clusters + 2)
        self.fat[0] = {12: 0xFF8, 16: 0xFFF8, 32: 0x0FFFFFF8}[bits]
        self.fat[1] = {12: 0xFFF, 16: 0xFFFF, 32: 0x0FFFFFFF}[bits]
        self.eoc = {12: 0xFFF, 16: 0xFFFF, 32: 0x0FFFFFFF}[bits]
        self.next_free = 2
        self.img = bytearray(sectors * SECTOR)
        self.root = Node("", True)

    # ── allocation ──────────────────────────────────────────────────────────
    def alloc(self, n, fragment=False):
        out = []
        c = self.next_free
        while len(out) < n:
            if c >= self.clusters + 2:
                raise SystemExit("volume full")
            if self.fat[c] == 0:
                out.append(c)
                if fragment:
                    c += 1  # skip one: leaves holes filled by later files
            c += 1
        for a, b in zip(out, out[1:]):
            self.fat[a] = b
        if out:
            self.fat[out[-1]] = self.eoc
        while self.next_free < self.clusters + 2 and self.fat[self.next_free] != 0:
            self.next_free += 1
        return out

    def cluster_off(self, c):
        return (self.data_start + (c - 2) * self.spc) * SECTOR

    def write_chain(self, chain, data):
        cb = self.spc * SECTOR
        for i, c in enumerate(chain):
            chunk = data[i * cb:(i + 1) * cb]
            off = self.cluster_off(c)
            self.img[off:off + len(chunk)] = chunk

    # ── tree ────────────────────────────────────────────────────────────────
    def _dir(self, path):
        node = self.root
        for comp in [p for p in path.split("/") if p]:
            nxt = next((c for c in node.children if c.name == comp), None)
            if nxt is None:
                nxt = Node(comp, True)
                node.children.append(nxt)
            node = nxt
        return node

    def mkdir(self, path):
        self._dir(path)

    def add_file(self, path, data, fragment=False):
        d, _, name = path.rpartition("/")
        self._dir(d).children.append(Node(name, False, data, fragment))

    # ── names ───────────────────────────────────────────────────────────────
    @staticmethod
    def _valid83(s):
        ok = set("ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789$%'-_@~`!(){}^#&")
        return all(ch in ok for ch in s)

    def _assign_short(self, parent):
        used = set()
        for n in parent.children:
            base, dot, ext = n.name.rpartition(".")
            if not dot:
                base, ext = n.name, ""
            up_b, up_e = base.upper(), ext.upper()
            if (n.name.count(".") <= 1 and 1 <= len(base) <= 8 and len(ext) <= 3
                    and self._valid83(up_b) and self._valid83(up_e)
                    and (base == up_b or base == base.lower()) and (ext == up_e or ext == ext.lower())):
                short = up_b.ljust(8) + up_e.ljust(3)
                if short not in used:
                    n.short = short
                    n.nt_flags = (0x08 if base != up_b else 0) | (0x10 if ext != up_e else 0)
                    n.lfn = False
                    used.add(short)
                    continue
            # Needs an LFN + generated basis name NAME~N.EXT
            clean = lambda s: "".join(ch for ch in s.upper() if self._valid83(ch))
            b, e = clean(base.replace(" ", "").replace(".", "")), clean(ext)[:3]
            for i in range(1, 100000):
                tail = f"~{i}"
                short = (b[: 8 - len(tail)] + tail).ljust(8) + e.ljust(3)
                if short not in used:
                    break
            n.short, n.nt_flags, n.lfn = short, 0, True
            used.add(short)

    @staticmethod
    def _checksum(short):
        s = 0
        for ch in short.encode("ascii"):
            s = (((s & 1) << 7) + (s >> 1) + ch) & 0xFF
        return s

    def _entries(self, n):
        out = b""
        sb = n.short.encode("ascii")
        if n.lfn:
            units = n.name.encode("utf-16-le")
            units = [units[i:i + 2] for i in range(0, len(units), 2)]
            units.append(b"\x00\x00")
            while len(units) % 13:
                units.append(b"\xff\xff")
            cnt = len(units) // 13
            cs = self._checksum(n.short)
            for seq in range(cnt, 0, -1):
                part = units[(seq - 1) * 13: seq * 13]
                ordv = seq | (0x40 if seq == cnt else 0)
                e = bytes([ordv]) + b"".join(part[0:5]) + bytes([0x0F, 0, cs]) + b"".join(part[5:11]) + b"\x00\x00" + b"".join(part[11:13])
                out += e
        attr = 0x10 if n.is_dir else 0x20
        size = 0 if n.is_dir else len(n.data)
        out += struct.pack("<11sBBBHHHHHHHI", sb, attr, n.nt_flags, 0, DOS_TIME, DOS_DATE, DOS_DATE,
                           (n.cluster >> 16) if self.bits == 32 else 0, DOS_TIME, DOS_DATE, n.cluster & 0xFFFF, size)
        return out

    def _dot(self, name, cluster):
        return struct.pack("<11sBBBHHHHHHHI", name.ljust(11).encode(), 0x10, 0, 0, DOS_TIME, DOS_DATE, DOS_DATE,
                           (cluster >> 16) if self.bits == 32 else 0, DOS_TIME, DOS_DATE, cluster & 0xFFFF, 0)

    # ── layout ──────────────────────────────────────────────────────────────
    def _alloc_files(self, node):
        for c in node.children:
            if c.is_dir:
                self._alloc_files(c)
            elif c.data:
                cb = self.spc * SECTOR
                chain = self.alloc((len(c.data) + cb - 1) // cb, c.fragment)
                c.cluster = chain[0]
                self.write_chain(chain, c.data)

    def _dir_bytes(self, node, parent_cluster, is_root):
        body = b""
        if is_root:
            body += struct.pack("<11sB20s", self.label.ljust(11).encode(), 0x08, b"\x00" * 20)
        else:
            body += self._dot(".", node.cluster) + self._dot("..", 0 if parent_cluster == getattr(self, "root_cluster", 0) else parent_cluster)
        for c in node.children:
            body += self._entries(c)
        return body

    def _layout_dirs(self, node, is_root):
        """Allocate clusters for directories (sizes known now)."""
        self._assign_short(node)
        n_entries = (1 if is_root else 2) + sum(len(self._entries(c)) // 32 for c in node.children)
        if not is_root or self.bits == 32:
            cb = self.spc * SECTOR
            chain = self.alloc(max(1, (n_entries * 32 + cb - 1) // cb))
            node.cluster = chain[0]
            node.chain = chain
            if is_root:
                self.root_cluster = node.cluster
        elif n_entries > self.root_entries:
            raise SystemExit("root directory full")
        for c in node.children:
            if c.is_dir:
                self._layout_dirs(c, False)

    def _write_dirs(self, node, parent_cluster, is_root):
        body = self._dir_bytes(node, parent_cluster, is_root)
        if is_root and self.bits != 32:
            off = (self.reserved + self.nfats * self.fatsz) * SECTOR
            self.img[off:off + len(body)] = body
        else:
            self.write_chain(node.chain, body)
        for c in node.children:
            if c.is_dir:
                self._write_dirs(c, node.cluster, False)

    def build(self):
        # Files first (fragmented ones leave holes), then directories.
        self._alloc_files(self.root)
        self._layout_dirs(self.root, True)
        self._write_dirs(self.root, 0, True)
        # Boot sector.
        bs = bytearray(SECTOR)
        bs[0:3] = b"\xEB\x58\x90" if self.bits == 32 else b"\xEB\x3C\x90"
        bs[3:11] = b"MIKROOS "
        tot16 = self.sectors if self.sectors < 0x10000 and self.bits != 32 else 0
        struct.pack_into("<HBHBHHBHHHII", bs, 11, SECTOR, self.spc, self.reserved, self.nfats, self.root_entries,
                         tot16, 0xF8, 0 if self.bits == 32 else self.fatsz, 63, 255, 0, 0 if tot16 else self.sectors)
        serial = crc32(self.label.encode())
        if self.bits == 32:
            struct.pack_into("<IHHIHH12sBBBI11s8s", bs, 36, self.fatsz, 0, 0, self.root_cluster, 1, 6, b"",
                             0x80, 0, 0x29, serial, self.label.ljust(11).encode(), b"FAT32   ")
            fs = bytearray(SECTOR)  # FSInfo
            struct.pack_into("<I", fs, 0, 0x41615252)
            struct.pack_into("<III", fs, 484, 0x61417272, self.fat[2:].count(0), self.next_free)
            fs[510:512] = b"\x55\xAA"
            self.img[SECTOR:2 * SECTOR] = fs
            self.img[6 * SECTOR:7 * SECTOR] = bs  # backup boot sector (signature set below)
        else:
            struct.pack_into("<BBBI11s8s", bs, 36, 0x80, 0, 0x29, serial, self.label.ljust(11).encode(),
                             b"FAT16   " if self.bits == 16 else b"FAT12   ")
        bs[510:512] = b"\x55\xAA"
        self.img[0:SECTOR] = bs
        if self.bits == 32:
            self.img[6 * SECTOR:7 * SECTOR] = bs
        # FATs.
        fat = bytearray(self.fatsz * SECTOR)
        for c, v in enumerate(self.fat):
            if self.bits == 32:
                struct.pack_into("<I", fat, c * 4, v)
            elif self.bits == 16:
                struct.pack_into("<H", fat, c * 2, v)
            else:
                o = c + c // 2
                if c & 1:
                    fat[o] = (fat[o] & 0x0F) | ((v << 4) & 0xF0)
                    fat[o + 1] = (v >> 4) & 0xFF
                else:
                    fat[o] = v & 0xFF
                    fat[o + 1] = (fat[o + 1] & 0xF0) | ((v >> 8) & 0x0F)
        for i in range(self.nfats):
            off = (self.reserved + i * self.fatsz) * SECTOR
            self.img[off:off + len(fat)] = fat
        return bytes(self.img)


def populate(v, tag):
    files = {}

    def add(path, data, fragment=False):
        v.add_file(path, data, fragment)
        files[path] = data

    pat = lambda n, seed: bytes(((i * 131 + seed * 7 + (i >> 9)) & 0xFF) for i in range(n))
    add("EFI/BOOT/BOOTX64.EFI", b"MZ" + pat(150_000, 1))
    add("EFI/MikroOS/loader.conf", b"default mikroos\ntimeout 3\n")
    add("README.TXT", f"MikroOS {tag} test volume.\n".encode())
    add("lower.txt", b"all lowercase 8.3 name (NT case flags)\n")
    add("A long file name with spaces.txt", b"long file name entry\n" * 20)
    add("Mixed.Case.Name.md", b"# mixed case, two dots\n")
    add("café ☃.txt", "unicode LFN: café ☃\n".encode())
    add("dir1/sub dir/deep.txt", b"nested three levels\n")
    add("empty.dat", b"")
    for i in range(40):  # directory spanning several clusters
        add(f"many/file number {i:02d}.txt", f"entry {i}\n".encode())
    add("frag.bin", pat(70_000, 2), fragment=True)
    add("after-frag.bin", pat(9_000, 3))
    manifest = "".join(f"{len(d)} {crc32(d):08x} /{p}\n" for p, d in sorted(files.items()))
    v.add_file("MANIFEST.TXT", manifest.encode())


def fat_volume(sectors, bits, spc, label):
    v = FatImage(sectors, bits, spc, label)
    populate(v, label)
    return v.build()


def gpt_disk(total_sectors, parts):
    """parts: list of (start, data_bytes, type_guid, name)."""
    img = bytearray(total_sectors * SECTOR)
    entries = bytearray(128 * 128)
    for i, (start, data, tguid, name) in enumerate(parts):
        img[start * SECTOR:start * SECTOR + len(data)] = data
        end = start + len(data) // SECTOR - 1
        struct.pack_into("<16s16sQQQ72s", entries, i * 128, uuid.UUID(tguid).bytes_le,
                         uuid.uuid5(uuid.NAMESPACE_DNS, f"mikroos-{name}").bytes_le, start, end, 0,
                         name.encode("utf-16-le"))
    ecrc = crc32(entries)
    disk_guid = uuid.uuid5(uuid.NAMESPACE_DNS, "mikroos-disk").bytes_le

    def header(my, alt, entries_lba):
        h = bytearray(92)
        struct.pack_into("<8sIIIIQQQQ16sQIII", h, 0, b"EFI PART", 0x00010000, 92, 0, 0, my, alt, 34,
                         total_sectors - 34, disk_guid, entries_lba, 128, 128, ecrc)
        struct.pack_into("<I", h, 16, crc32(h))
        return h + bytes(SECTOR - 92)

    img[SECTOR:2 * SECTOR] = header(1, total_sectors - 1, 2)
    img[2 * SECTOR:2 * SECTOR + len(entries)] = entries
    back_entries = total_sectors - 33
    img[back_entries * SECTOR:back_entries * SECTOR + len(entries)] = entries
    img[(total_sectors - 1) * SECTOR:] = header(total_sectors - 1, 1, back_entries)
    # Protective MBR.
    mbr = bytearray(SECTOR)
    struct.pack_into("<B3sB3sII", mbr, 446, 0, b"\x00\x02\x00", 0xEE, b"\xff\xff\xff", 1,
                     min(total_sectors - 1, 0xFFFFFFFF))
    mbr[510:512] = b"\x55\xAA"
    img[0:SECTOR] = mbr
    return bytes(img)


def mbr_disk(total_sectors, parts):
    img = bytearray(total_sectors * SECTOR)
    mbr = bytearray(SECTOR)
    for i, (start, data, ptype) in enumerate(parts):
        img[start * SECTOR:start * SECTOR + len(data)] = data
        struct.pack_into("<B3sB3sII", mbr, 446 + i * 16, 0, b"\xfe\xff\xff", ptype, b"\xfe\xff\xff", start,
                         len(data) // SECTOR)
    struct.pack_into("<I", mbr, 440, 0x4D494B52)
    mbr[510:512] = b"\x55\xAA"
    img[0:SECTOR] = mbr
    return bytes(img)


def main():
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    out = sys.argv[1] if len(sys.argv) > 1 else os.path.join(root, "target", "disks")
    os.makedirs(out, exist_ok=True)
    MiB = 2048  # sectors

    esp = fat_volume(40 * MiB, 32, 1, "ESP")
    d16 = fat_volume(20 * MiB - 2048 - 34, 16, 4, "DATA16")
    d16 = d16[: len(d16) // SECTOR * SECTOR]
    disk = gpt_disk(64 * MiB, [
        (2048, esp, "C12A7328-F81F-11D2-BA4B-00A0C93EC93B", "EFI System Partition"),
        (2048 + 40 * MiB, d16, "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7", "MikroOS data"),
    ])
    open(os.path.join(out, "esp-gpt.img"), "wb").write(disk)

    f16 = fat_volume(24 * MiB, 16, 4, "NVMEFAT16")
    f12 = fat_volume(4 * MiB, 12, 4, "NVMEFAT12")
    open(os.path.join(out, "nvme.img"), "wb").write(
        mbr_disk(32 * MiB, [(2048, f16, 0x06), (2048 + 24 * MiB, f12, 0x01)]))

    open(os.path.join(out, "vblk.img"), "wb").write(fat_volume(16 * MiB, 16, 4, "VIRTIO"))
    for n in ("esp-gpt.img", "nvme.img", "vblk.img"):
        print(os.path.join(out, n))


if __name__ == "__main__":
    main()
