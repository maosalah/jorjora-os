#!/usr/bin/env python3
"""Host-side MikroFS image tool: inspect, check and deliberately corrupt a
MikroOS persistence disk (hdd.img) for the filesystem corruption tests
(scripts/fs-corruption-test.sh).

Mirrors the on-disk formats in crates/kernel/src/servers/{mikrofs,journal}.rs:

  sector 99            quota table
  sector 100           MikroFS superblock ("MIKR", version, file_count,
                       next_data u64 @16, max_files u32 @24, CRC32 @508)
  sectors 101..133     file table slots 0..64 (2 x 256-byte entries/sector,
                       CRC32 of bytes 0..252 stored at 252; 0 = legacy)
  sector 512           journal superblock ("JRNL", v2, head, tail, last_seq)
  sectors 513..1025    journal log ring (512 sectors)
  sectors 1025..1249   v2 only: extension table, slots 64..512
  fsd partition        (min(total, 32768) - 16384, min(total, 32768))

Commands (all operate on a COPY you pass in; nothing else is touched):
  info IMG                      superblock / journal summary
  ls IMG                        list used entries
  fsck IMG                      same checks as the kernel fsck; exit 1 on issues
  add-dir IMG NAME              add a directory entry
  add-file IMG NAME TEXT        add a file (data in a free extent)
  corrupt-entry IMG NAME        flip a byte inside the entry (CRC now stale)
  corrupt-sb IMG                flip a byte inside the superblock (CRC stale)
  corrupt-journal-sb IMG        make the journal superblock head invalid
  free-sectors IMG N            print N free data sectors (highest first)
  journal-inject IMG GOOD_LBA GOOD_BYTE BAD_LBA BAD_BYTE
        append a valid committed transaction writing GOOD_BYTE x512 to
        GOOD_LBA, then a committed transaction whose WriteBlock record has a
        bad checksum (BAD_LBA/BAD_BYTE). Recovery must apply the first and
        stop at the second without applying it.
  sector-is IMG LBA BYTE        exit 0 iff the sector is BYTE repeated
  has-file IMG NAME [TEXT]      exit 0 iff the file exists (with TEXT)
"""
import struct
import sys
import zlib

SECTOR = 512
QUOTA_SECTOR = 99
SB_SECTOR = 100
TABLE_START = 101
TABLE_SECTORS = 32
DATA_START = 133
ENTRY = 256
MAX_V1 = 64
J_START = 512
J_LOG = 512
J_END = J_START + 1 + J_LOG          # 1025
EXT_START = J_END
EXT_SECTORS = 224
EXT_END = EXT_START + EXT_SECTORS    # 1249
MAX_V2 = MAX_V1 + EXT_SECTORS * 2    # 512
MIKR = 0x4D494B52
JRNL = 0x4A524E4C
FSD_PART = 16384

F_USED, F_DIR, F_SYMLINK, F_HARDLINK = 0x01, 0x02, 0x08, 0x10


def crc32(b):
    return zlib.crc32(b) & 0xFFFFFFFF


def fnv(parts):
    h = 0x811C9DC5
    for p in parts:
        for x in p:
            h ^= x
            h = (h * 0x01000193) & 0xFFFFFFFF
    return h


class Img:
    def __init__(self, path):
        self.path = path
        self.f = open(path, "r+b")
        self.f.seek(0, 2)
        self.total = self.f.tell() // SECTOR

    def rd(self, lba):
        self.f.seek(lba * SECTOR)
        b = self.f.read(SECTOR)
        return b + bytes(SECTOR - len(b))

    def wr(self, lba, data):
        assert len(data) == SECTOR
        self.f.seek(lba * SECTOR)
        self.f.write(data)

    # ── superblock ──
    def sb(self):
        b = self.rd(SB_SECTOR)
        magic, ver, count = struct.unpack_from("<III", b, 0)
        nxt, = struct.unpack_from("<Q", b, 16)
        maxf, = struct.unpack_from("<I", b, 24)
        stored, = struct.unpack_from("<I", b, 508)
        ok = stored == 0 or stored == crc32(b[:508])
        return dict(magic=magic, version=ver, count=count, next=nxt, max=maxf, crc_ok=ok, raw=b)

    def version(self):
        s = self.sb()
        return 2 if s["version"] == 2 and self.total >= EXT_END else 1

    def max_files(self):
        return MAX_V2 if self.version() == 2 else MAX_V1

    def write_sb(self, count):
        s = self.sb()
        b = bytearray(s["raw"])
        struct.pack_into("<I", b, 8, count)
        struct.pack_into("<I", b, 508, crc32(bytes(b[:508])))
        self.wr(SB_SECTOR, bytes(b))

    # ── entries ──
    @staticmethod
    def slot_loc(i):
        base, j = (TABLE_START, i) if i < MAX_V1 else (EXT_START, i - MAX_V1)
        return base + j // 2, (j % 2) * ENTRY

    def entry_raw(self, i):
        lba, off = self.slot_loc(i)
        return self.rd(lba)[off:off + ENTRY]

    def put_entry_raw(self, i, raw):
        lba, off = self.slot_loc(i)
        b = bytearray(self.rd(lba))
        b[off:off + ENTRY] = raw
        self.wr(lba, bytes(b))

    @staticmethod
    def decode(raw):
        flags, nlen = raw[0], raw[1]
        size, dsec = struct.unpack_from("<QQ", raw, 130)
        nsec, = struct.unpack_from("<I", raw, 146)
        stored, = struct.unpack_from("<I", raw, 252)
        return dict(flags=flags, used=bool(flags & F_USED), is_dir=bool(flags & F_DIR),
                    name=raw[2:2 + min(nlen, 128)].decode("utf-8", "replace"), name_len=nlen,
                    size=size, dsec=dsec, nsec=nsec,
                    corrupt=stored != 0 and stored != crc32(raw[:252]))

    @staticmethod
    def encode(name, is_dir, size, dsec, nsec):
        b = bytearray(ENTRY)
        nb = name.encode()
        b[0] = F_USED | (F_DIR if is_dir else 0)
        b[1] = len(nb)
        b[2:2 + len(nb)] = nb
        struct.pack_into("<QQI", b, 130, size, dsec, nsec)
        b[151] = 0x03  # read+write
        struct.pack_into("<I", b, 252, crc32(bytes(b[:252])))
        return bytes(b)

    def entries(self):
        return [(i, self.decode(self.entry_raw(i))) for i in range(self.max_files())]

    def find(self, name):
        for i, e in self.entries():
            if e["used"] and not e["corrupt"] and e["name"] == name:
                return i, e
        return None, None

    # ── layout ──
    def fsd_part(self):
        end = min(self.total, 2 * FSD_PART)
        return max(end - FSD_PART, 0), end

    def regions(self):
        lo, hi = self.fsd_part()
        after = EXT_END if self.version() == 2 else J_END
        return [(DATA_START, J_START), (after, max(lo, after)), (max(hi, after), self.total)]

    def used_extents(self):
        return sorted((e["dsec"], e["dsec"] + e["nsec"]) for _, e in self.entries()
                      if e["used"] and not e["corrupt"] and not e["is_dir"] and e["nsec"] > 0)

    def alloc(self, n):
        used = self.used_extents()
        for lo, hi in self.regions():
            cur = lo
            for s, e in used:
                if e <= lo or s >= hi:
                    continue
                if s >= cur + n:
                    break
                cur = max(cur, e)
            if cur + n <= hi:
                return cur
        raise SystemExit("no space")

    def free_sectors(self, n):
        used = self.used_extents()
        out = []
        for lo, hi in reversed(self.regions()[:2]):
            s = hi - 1
            while s >= lo and len(out) < n:
                if not any(a <= s < b for a, b in used):
                    out.append(s)
                s -= 1
        return out

    def add(self, name, is_dir, data=b""):
        if self.find(name)[0] is not None:
            raise SystemExit(f"{name} exists")
        slot = next(i for i, e in self.entries() if not e["used"])
        nsec = (len(data) + SECTOR - 1) // SECTOR
        dsec = self.alloc(nsec) if nsec else 0
        for k in range(nsec):
            chunk = data[k * SECTOR:(k + 1) * SECTOR]
            self.wr(dsec + k, chunk + bytes(SECTOR - len(chunk)))
        self.put_entry_raw(slot, self.encode(name, is_dir, len(data), dsec, nsec))
        self.write_sb(sum(1 for _, e in self.entries() if e["used"]))

    def read_file(self, e):
        data = b"".join(self.rd(e["dsec"] + k) for k in range(e["nsec"]))
        return data[:e["size"]]

    # ── journal ──
    def jsb(self):
        b = self.rd(J_START)
        magic, ver, head, tail = struct.unpack_from("<IIII", b, 0)
        seq, = struct.unpack_from("<Q", b, 16)
        return dict(magic=magic, version=ver, head=head, tail=tail, seq=seq, raw=b)

    def put_jsb(self, head, tail, seq):
        b = bytearray(SECTOR)
        struct.pack_into("<IIIIQ", b, 0, JRNL, 2, head, tail, seq)
        self.wr(J_START, bytes(b))

    def jrec(self, idx, typ, seq, tx, target=0, payload=None, inline=b"", bad=False):
        """Write one record at log index idx; returns the next index."""
        h = bytearray(SECTOR)
        h[0] = typ
        struct.pack_into("<QQQ", h, 2, seq, tx, target)
        if typ == 4:
            struct.pack_into("<I", h, 26, SECTOR)
            self.wr(J_START + 1 + (idx + 1) % J_LOG, payload)
            ck = fnv([bytes(h[:30]), payload])
            nxt = (idx + 2) % J_LOG
        else:
            struct.pack_into("<I", h, 26, len(inline))
            h[34:34 + len(inline)] = inline
            ck = fnv([bytes(h[:30]), inline])
            nxt = (idx + 1) % J_LOG
        if bad:
            ck ^= 0xDEADBEEF
        struct.pack_into("<I", h, 30, ck)
        self.wr(J_START + 1 + idx, bytes(h))
        return nxt

    def journal_scan(self):
        """Records tail..head: list of (idx, type, seq, tx, target, ok)."""
        j = self.jsb()
        out = []
        if j["magic"] != JRNL or j["head"] >= J_LOG or j["tail"] >= J_LOG:
            return None
        cur, n = j["tail"], 0
        while cur != j["head"] and n < J_LOG:
            h = self.rd(J_START + 1 + cur)
            typ = h[0]
            seq, tx, target = struct.unpack_from("<QQQ", h, 2)
            dlen, stored = struct.unpack_from("<II", h, 26)
            if typ == 4:
                if dlen != SECTOR:
                    out.append((cur, typ, seq, tx, target, False))
                    break
                pl = self.rd(J_START + 1 + (cur + 1) % J_LOG)
                ok = stored == fnv([h[:30], pl])
                step = 2
            elif typ <= 7 and dlen <= SECTOR - 34:
                ok = stored == fnv([h[:30], h[34:34 + dlen]])
                step = 1
            else:
                ok, step = False, 1
            out.append((cur, typ, seq, tx, target, ok))
            if not ok:
                break
            cur = (cur + step) % J_LOG
            n += step
        return out


def fsck(img, verbose=True):
    issues = []
    s = img.sb()
    if s["magic"] != MIKR:
        issues.append("bad superblock magic")
    elif not s["crc_ok"]:
        issues.append("superblock CRC mismatch")
    disk_end = img.total
    regions = img.regions()
    good, bad = [], set()
    for i, e in img.entries():
        if not e["used"]:
            continue
        if e["corrupt"] or e["name_len"] == 0 or e["name_len"] > 128:
            bad.add(i)
            issues.append(f"slot {i}: entry CRC/name corrupt")
            continue
        if not e["is_dir"] and e["nsec"] > 0:
            lo, hi = e["dsec"], e["dsec"] + e["nsec"]
            inside = hi <= disk_end and any(lo >= a and hi <= b for a, b in regions)
            if not inside or e["size"] > e["nsec"] * SECTOR:
                bad.add(i)
                issues.append(f"slot {i} {e['name']}: extent {lo}..{hi} outside data regions")
                continue
        elif not e["is_dir"] and e["size"] > 0:
            bad.add(i)
            issues.append(f"slot {i} {e['name']}: size without extent")
            continue
        good.append((i, e))
    ext = sorted((e["dsec"], e["dsec"] + e["nsec"], i, e["name"]) for i, e in good
                 if not e["is_dir"] and e["nsec"] > 0)
    for a, b in zip(ext, ext[1:]):
        if b[0] < a[1]:
            issues.append(f"overlap: {a[3]} and {b[3]}")
    jr = img.journal_scan()
    if jr is None:
        issues.append("journal superblock invalid")
    else:
        for rec in jr:
            if not rec[5]:
                issues.append(f"journal record at {rec[0]} has a bad checksum")
    if verbose:
        v = img.version()
        print(f"mikrofs v{v}: {len(good)} good entries, {img.max_files()} slots, "
              f"sb_crc_ok={s['crc_ok']}, journal records pending={0 if jr is None else len(jr)}")
        for m in issues:
            print("  ISSUE:", m)
        print("fsck:", "clean" if not issues else f"{len(issues)} issue(s)")
    return issues


def main():
    if len(sys.argv) < 3:
        print(__doc__)
        sys.exit(2)
    cmd, img = sys.argv[1], Img(sys.argv[2])
    a = sys.argv[3:]
    if cmd == "info":
        s, j = img.sb(), img.jsb()
        print(f"sectors={img.total} magic={s['magic']:#x} version={s['version']} files={s['count']} "
              f"max_files={s['max']} sb_crc_ok={s['crc_ok']}")
        print(f"journal magic={j['magic']:#x} v{j['version']} head={j['head']} tail={j['tail']} last_seq={j['seq']}")
    elif cmd == "ls":
        for i, e in img.entries():
            if e["used"]:
                print(f"{i:3} {'d' if e['is_dir'] else '-'} {e['size']:8} @{e['dsec']}+{e['nsec']} "
                      f"{e['name']}{' (CORRUPT)' if e['corrupt'] else ''}")
    elif cmd == "fsck":
        sys.exit(1 if fsck(img) else 0)
    elif cmd == "add-dir":
        img.add(a[0], True)
    elif cmd == "add-file":
        img.add(a[0], False, a[1].encode())
    elif cmd == "corrupt-entry":
        i, _ = img.find(a[0])
        if i is None:
            raise SystemExit(f"{a[0]} not found")
        raw = bytearray(img.entry_raw(i))
        raw[200] ^= 0x5A  # inside the tag area: CRC (unchanged) now mismatches
        img.put_entry_raw(i, bytes(raw))
        print(f"corrupted slot {i} ({a[0]})")
    elif cmd == "corrupt-sb":
        b = bytearray(img.rd(SB_SECTOR))
        b[300] ^= 0xA5
        img.wr(SB_SECTOR, bytes(b))
    elif cmd == "corrupt-journal-sb":
        j = img.jsb()
        b = bytearray(j["raw"])
        struct.pack_into("<I", b, 8, 0xFFFFFFF0)
        img.wr(J_START, bytes(b))
    elif cmd == "free-sectors":
        print(" ".join(str(x) for x in img.free_sectors(int(a[0]))))
    elif cmd == "journal-inject":
        good_lba, good_b, bad_lba, bad_b = int(a[0]), int(a[1], 0), int(a[2]), int(a[3], 0)
        j = img.jsb()
        if j["magic"] != JRNL:
            img.put_jsb(0, 0, 0)
            j = img.jsb()
        idx = j["head"]
        tail = j["head"]  # everything before is already checkpointed
        seq = max(j["seq"], 1) + 1000
        idx = img.jrec(idx, 1, seq, 9001)
        idx = img.jrec(idx, 4, seq + 1, 9001, good_lba, bytes([good_b]) * SECTOR)
        idx = img.jrec(idx, 2, seq + 2, 9001)
        idx = img.jrec(idx, 1, seq + 3, 9002)
        idx = img.jrec(idx, 4, seq + 4, 9002, bad_lba, bytes([bad_b]) * SECTOR, bad=True)
        idx = img.jrec(idx, 2, seq + 5, 9002)
        img.put_jsb(idx, tail, j["seq"])
        print(f"injected: good tx -> LBA {good_lba}, corrupt tx -> LBA {bad_lba}; head {j['head']} -> {idx}")
    elif cmd == "sector-is":
        sys.exit(0 if img.rd(int(a[0])) == bytes([int(a[1], 0)]) * SECTOR else 1)
    elif cmd == "has-file":
        _, e = img.find(a[0])
        if e is None:
            sys.exit(1)
        if len(a) > 1 and img.read_file(e) != a[1].encode():
            sys.exit(1)
    else:
        print(__doc__)
        sys.exit(2)


if __name__ == "__main__":
    main()
