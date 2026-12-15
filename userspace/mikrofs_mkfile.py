#!/usr/bin/env python3
"""
mikrofs_mkfile.py — inject a file into a MikroOS hdd.img at rest.

MikroFS layout (little-endian):
  Sector 100: Superblock  (magic=0x4D494B52 "MIKR", version u32, file_count u32,
                            next_data_sector u64 @ offset 16)
  Sectors 101-132: File table (32 sectors × 512 bytes / 256 bytes per entry = 64 entries)
    Entry (256 bytes):
      [0]   flags u8       (0x01 = USED)
      [1]   name_len u8
      [2]   name[128]
      [130] size u64
      [138] data_sector u64
      [146] data_sectors u32
      [150] attr_flags u8
      [151] permissions u8  (0x01=R 0x02=W 0x04=X)
      [152] tag_count u8
      [153] tags[96]
  Sectors 133+: file data
"""
import sys, struct

SECTOR_SIZE        = 512
SUPERBLOCK_SECTOR  = 100
FILE_TABLE_START   = 101
FILE_TABLE_SECTORS = 32
DATA_START         = 133
FILE_ENTRY_SIZE    = 256
MAX_FILES          = (FILE_TABLE_SECTORS * SECTOR_SIZE) // FILE_ENTRY_SIZE  # 64

MAGIC    = 0x4D494B52
VERSION  = 1
FLAG_USED = 0x01
PERM_RWX  = 0x07

def rd(f, lba):
    f.seek(lba * SECTOR_SIZE)
    d = f.read(SECTOR_SIZE)
    return (d + bytes(SECTOR_SIZE))[:SECTOR_SIZE]

def wr(f, lba, data):
    s = (bytes(data) + bytes(SECTOR_SIZE))[:SECTOR_SIZE]
    f.seek(lba * SECTOR_SIZE)
    f.write(s)

def parse_sb(d):
    magic, version, fc = struct.unpack_from('<III', d, 0)
    nds = struct.unpack_from('<Q', d, 16)[0]
    return magic, version, fc, nds

def make_sb(version, fc, nds):
    s = bytearray(SECTOR_SIZE)
    struct.pack_into('<III', s, 0, MAGIC, version, fc)
    struct.pack_into('<Q',   s, 16, nds)
    return bytes(s)

def parse_entry(sector, off):
    e = sector[off:off+FILE_ENTRY_SIZE]
    flags    = e[0]
    nl       = e[1]
    name     = e[2:2+nl].decode('utf-8','replace') if nl else ''
    size     = struct.unpack_from('<Q', e, 130)[0]
    ds       = struct.unpack_from('<Q', e, 138)[0]
    dc       = struct.unpack_from('<I', e, 146)[0]
    return flags, name, size, ds, dc

def make_entry(name, size, ds, dc):
    e = bytearray(FILE_ENTRY_SIZE)
    nb = name.encode('utf-8')[:128]
    e[0] = FLAG_USED
    e[1] = len(nb)
    e[2:2+len(nb)] = nb
    struct.pack_into('<Q', e, 130, size)
    struct.pack_into('<Q', e, 138, ds)
    struct.pack_into('<I', e, 146, dc)
    e[151] = PERM_RWX
    return bytes(e)

def inject(img_path, dest_name, src_path):
    data = open(src_path, 'rb').read()
    fsize = len(data)
    nsec  = (fsize + SECTOR_SIZE - 1) // SECTOR_SIZE

    with open(img_path, 'r+b') as f:
        # Ensure image is large enough
        f.seek(0, 2)
        need = (DATA_START + nsec + 64) * SECTOR_SIZE
        cur  = f.tell()
        if cur < need:
            f.write(bytes(need - cur))

        sb = rd(f, SUPERBLOCK_SECTOR)
        magic, ver, fc, nds = parse_sb(sb)

        if magic != MAGIC:
            print(f"  Init fresh MikroFS (old magic 0x{magic:08x})")
            ver, fc, nds = VERSION, 0, DATA_START
            for i in range(FILE_TABLE_SECTORS):
                wr(f, FILE_TABLE_START + i, bytes(SECTOR_SIZE))
        else:
            print(f"  Existing MikroFS: files={fc}, next_data={nds}")

        # Find slot
        tgt_idx  = -1
        tgt_ds   = None
        free_idx = -1

        for i in range(MAX_FILES):
            slba = FILE_TABLE_START + (i * FILE_ENTRY_SIZE // SECTOR_SIZE)
            soff = (i * FILE_ENTRY_SIZE) % SECTOR_SIZE
            sec  = rd(f, slba)
            flags, name, size, ds, dc = parse_entry(sec, soff)
            if (flags & FLAG_USED) and name == dest_name:
                tgt_idx, tgt_ds = i, ds
                print(f"  Overwriting '{dest_name}' at index {i}")
                break
            if not (flags & FLAG_USED) and free_idx == -1:
                free_idx = i

        if tgt_idx == -1:
            if free_idx == -1:
                print("ERROR: file table full")
                sys.exit(1)
            tgt_idx = free_idx

        ds = tgt_ds if tgt_ds else nds
        if not tgt_ds:
            nds += nsec

        # Write file data
        padded = (data + bytes(nsec * SECTOR_SIZE))[:nsec * SECTOR_SIZE]
        for i in range(nsec):
            wr(f, ds + i, padded[i*SECTOR_SIZE:(i+1)*SECTOR_SIZE])

        # Write entry
        entry = make_entry(dest_name, fsize, ds, nsec)
        slba  = FILE_TABLE_START + (tgt_idx * FILE_ENTRY_SIZE // SECTOR_SIZE)
        soff  = (tgt_idx * FILE_ENTRY_SIZE) % SECTOR_SIZE
        sec   = bytearray(rd(f, slba))
        sec[soff:soff+FILE_ENTRY_SIZE] = entry
        wr(f, slba, bytes(sec))

        # Update superblock
        if not tgt_ds:
            fc += 1
        wr(f, SUPERBLOCK_SECTOR, make_sb(ver, fc, nds))

        print(f"  '{dest_name}' ({fsize}B) → sector {ds}, index {tgt_idx}")
        print(f"  Superblock: files={fc}, next_data={nds}")

if __name__ == '__main__':
    if len(sys.argv) != 4:
        print("Usage: mikrofs_mkfile.py <hdd.img> <dest_name> <src_file>")
        sys.exit(1)
    inject(sys.argv[1], sys.argv[2], sys.argv[3])
