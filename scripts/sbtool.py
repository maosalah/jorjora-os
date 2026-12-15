#!/usr/bin/env python3
"""UEFI Secure Boot helpers using only the Python standard library + openssl.

  sbtool.py sign-pe KEY.pem CERT.pem IN.efi OUT.efi
      Authenticode-sign a PE32+ image: SHA-256 image hash (PE/COFF spec
      "Calculating the PE Image Hash"), a PKCS#7 SignedData whose content is
      SpcIndirectDataContent, RSA signature from `openssl dgst -sha256 -sign`,
      appended as a WIN_CERTIFICATE (WIN_CERT_TYPE_PKCS_SIGNED_DATA) and
      referenced from the Security data directory.

  sbtool.py pe-hash IN.efi
      Print the Authenticode SHA-256 of an image.

  sbtool.py enroll TEMPLATE_VARS.fd OUT_VARS.fd PK.crt KEK.crt DB.crt
      Copy an edk2 (OVMF) variable store and append the authenticated
      variables PK, KEK, db (each one X.509 EFI_SIGNATURE_LIST) plus
      SecureBootEnable=1, as edk2's variable driver stores them after a
      successful authenticated SetVariable. OVMF then boots in User Mode
      with Secure Boot enforced.
"""
import hashlib, struct, subprocess, sys, tempfile, uuid, os

# ── DER ─────────────────────────────────────────────────────────────────────

def der_len(n):
    if n < 0x80:
        return bytes([n])
    b = n.to_bytes((n.bit_length() + 7) // 8, "big")
    return bytes([0x80 | len(b)]) + b

def tlv(tag, body):
    return bytes([tag]) + der_len(len(body)) + body

def seq(*parts): return tlv(0x30, b"".join(parts))
def set_of(*parts): return tlv(0x31, b"".join(sorted(parts)))
def octets(b): return tlv(0x04, b)
def integer(n): return tlv(0x02, n.to_bytes(max(1, (n.bit_length() + 8) // 8), "big"))
def null(): return b"\x05\x00"
def explicit(n, body): return tlv(0xA0 | n, body)

def oid(dotted):
    p = [int(x) for x in dotted.split(".")]
    out = bytes([40 * p[0] + p[1]])
    for v in p[2:]:
        enc = [v & 0x7F]
        v >>= 7
        while v:
            enc.append(0x80 | (v & 0x7F))
            v >>= 7
        out += bytes(reversed(enc))
    return tlv(0x06, out)

def read_tlv(b, off):
    """-> (tag, header_len, body_len)"""
    tag = b[off]
    l = b[off + 1]
    if l < 0x80:
        return tag, 2, l
    n = l & 0x7F
    return tag, 2 + n, int.from_bytes(b[off + 2:off + 2 + n], "big")

def children(b, off):
    tag, h, l = read_tlv(b, off)
    p, end = off + h, off + h + l
    out = []
    while p < end:
        t, hh, ll = read_tlv(b, p)
        out.append((p, hh + ll))
        p += hh + ll
    return out

def cert_issuer_serial(cert):
    tbs_off, _ = children(cert, 0)[0]
    kids = children(cert, tbs_off)
    i = 0
    if cert[kids[0][0]] == 0xA0:  # [0] version
        i = 1
    serial = cert[kids[i][0]:kids[i][0] + kids[i][1]]
    issuer = cert[kids[i + 2][0]:kids[i + 2][0] + kids[i + 2][1]]
    return issuer, serial

def pem_to_der(path):
    out = subprocess.run(["openssl", "x509", "-in", path, "-outform", "DER"], check=True, capture_output=True)
    return out.stdout

# ── PE ──────────────────────────────────────────────────────────────────────

def pe_layout(img):
    pe = struct.unpack_from("<I", img, 0x3C)[0]
    assert img[pe:pe + 4] == b"PE\0\0", "not a PE image"
    nsect = struct.unpack_from("<H", img, pe + 6)[0]
    optsz = struct.unpack_from("<H", img, pe + 20)[0]
    opt = pe + 24
    magic = struct.unpack_from("<H", img, opt)[0]
    ddir = opt + (112 if magic == 0x20B else 96)
    cksum = opt + 64
    secdir = ddir + 4 * 8
    hdrsize = struct.unpack_from("<I", img, opt + 60)[0]
    sects = []
    for i in range(nsect):
        s = opt + optsz + 40 * i
        size, ptr = struct.unpack_from("<II", img, s + 16)
        sects.append((ptr, size))
    return cksum, secdir, hdrsize, sects

def pe_hash(img):
    cksum, secdir, hdrsize, sects = pe_layout(img)
    cert_off, cert_size = struct.unpack_from("<II", img, secdir)
    h = hashlib.sha256()
    h.update(img[:cksum])
    h.update(img[cksum + 4:secdir])
    h.update(img[secdir + 8:hdrsize])
    done = hdrsize
    for ptr, size in sorted(s for s in sects if s[1]):
        h.update(img[ptr:ptr + size])
        done = max(done, ptr + size)
    end = len(img) - (cert_size if cert_off else 0)
    if end > done:
        h.update(img[done:end])
    return h.digest()

OID_SHA256 = "2.16.840.1.101.3.4.2.1"
OID_SPC_INDIRECT = "1.3.6.1.4.1.311.2.1.4"
OID_SPC_PE_IMAGE = "1.3.6.1.4.1.311.2.1.15"
OID_SPC_OPUS = "1.3.6.1.4.1.311.2.1.12"
OID_SPC_STMT_TYPE = "1.3.6.1.4.1.311.2.1.11"
OID_SPC_INDIVIDUAL = "1.3.6.1.4.1.311.2.1.21"
OID_CONTENT_TYPE = "1.2.840.113549.1.9.3"
OID_MSG_DIGEST = "1.2.840.113549.1.9.4"
OID_RSA = "1.2.840.113549.1.1.1"
OID_SIGNED_DATA = "1.2.840.113549.1.7.2"

def sign_pe(key, cert_pem, src, dst):
    img = bytearray(open(src, "rb").read())
    cksum, secdir, _, _ = pe_layout(img)
    if struct.unpack_from("<I", img, secdir + 4)[0]:
        sys.exit("image already signed")
    while len(img) % 8:
        img += b"\0"
    digest = pe_hash(bytes(img))
    sha256_alg = seq(oid(OID_SHA256), null())
    obsolete = "<<<Obsolete>>>".encode("utf-16-be")
    pe_image_data = seq(tlv(0x03, b"\x00"), explicit(0, tlv(0xA2, tlv(0x80, obsolete))))
    spc = seq(seq(oid(OID_SPC_PE_IMAGE), pe_image_data), seq(sha256_alg, octets(digest)))
    _, h, _ = read_tlv(spc, 0)
    content_digest = hashlib.sha256(spc[h:]).digest()  # value octets only
    attrs = [
        seq(oid(OID_CONTENT_TYPE), set_of(oid(OID_SPC_INDIRECT))),
        seq(oid(OID_MSG_DIGEST), set_of(octets(content_digest))),
        seq(oid(OID_SPC_OPUS), set_of(seq())),
        seq(oid(OID_SPC_STMT_TYPE), set_of(seq(oid(OID_SPC_INDIVIDUAL)))),
    ]
    signed_attrs = set_of(*attrs)
    with tempfile.TemporaryDirectory() as t:
        p = os.path.join(t, "attrs.der")
        open(p, "wb").write(signed_attrs)
        sig = subprocess.run(["openssl", "dgst", "-sha256", "-sign", key, p], check=True, capture_output=True).stdout
    cert = pem_to_der(cert_pem)
    issuer, serial = cert_issuer_serial(cert)
    _, ah, _ = read_tlv(signed_attrs, 0)
    signer = seq(integer(1), seq(issuer, serial), sha256_alg,
                 tlv(0xA0, signed_attrs[ah:]),  # [0] IMPLICIT SET OF Attribute
                 seq(oid(OID_RSA), null()), octets(sig))
    signed_data = seq(integer(1), set_of(sha256_alg),
                      seq(oid(OID_SPC_INDIRECT), explicit(0, spc)),
                      tlv(0xA0, cert), set_of(signer))
    pkcs7 = seq(oid(OID_SIGNED_DATA), explicit(0, signed_data))
    wc = bytearray(struct.pack("<IHH", 8 + len(pkcs7), 0x0200, 0x0002) + pkcs7)
    while len(wc) % 8:
        wc += b"\0"
    struct.pack_into("<I", wc, 0, len(wc))
    off = len(img)
    img += wc
    struct.pack_into("<II", img, secdir, off, len(wc))
    struct.pack_into("<I", img, cksum, 0)
    open(dst, "wb").write(img)
    print("signed %s -> %s (Authenticode SHA-256 %s)" % (src, dst, digest.hex()))

# ── Variable store ──────────────────────────────────────────────────────────

AUTH_VAR_STORE = uuid.UUID("aaf32c78-947b-439a-a180-2e144ec37792").bytes_le
GLOBAL = uuid.UUID("8be4df61-93ca-11d2-aa0d-00e098032b8c").bytes_le
IMAGE_SECURITY_DB = uuid.UUID("d719b2cb-3d3a-4596-a3bc-dad00e67656f").bytes_le
SECURE_BOOT_ENABLE = uuid.UUID("f0a30bc7-af08-4556-99c4-001009c93a44").bytes_le
CERT_X509 = uuid.UUID("a5c059a1-94e4-4aa7-87b5-ab155c2bf072").bytes_le
OWNER = uuid.UUID("4d494b52-4f53-4f57-4e45-523030303031").bytes_le

NV, BS, RT, TBAW = 1, 2, 4, 0x20

def esl(cert):
    sd = OWNER + cert
    return CERT_X509 + struct.pack("<III", 28 + len(sd), 0, len(sd)) + sd

def var_record(name, guid, attrs, data):
    n = (name + "\0").encode("utf-16-le")
    hdr = struct.pack("<HBBIQ16sIII", 0x55AA, 0x3F, 0, attrs, 0, b"\0" * 16, 0, len(n), len(data)) + guid
    assert len(hdr) == 60
    rec = hdr + n + data
    while len(rec) % 4:
        rec += b"\xff"
    return rec

def enroll(template, out, pk, kek, db):
    fv = bytearray(open(template, "rb").read())
    hdrlen = struct.unpack_from("<H", fv, 0x30)[0]
    assert fv[0x28:0x2C] == b"_FVH", "not a firmware volume"
    store = hdrlen
    assert fv[store:store + 16] == AUTH_VAR_STORE, "not an authenticated variable store"
    size = struct.unpack_from("<I", fv, store + 16)[0]
    p = store + 28
    while struct.unpack_from("<H", fv, p)[0] == 0x55AA:
        state = fv[p + 2]
        nsz, dsz = struct.unpack_from("<II", fv, p + 36)
        if state == 0x3F:
            name = fv[p + 60:p + 60 + nsz].decode("utf-16-le").rstrip("\0")
            if name in ("PK", "KEK", "db", "SecureBootEnable"):
                sys.exit("template already holds %s" % name)
        p += 60 + nsz + dsz
        p = (p + 3) & ~3
    recs = b"".join([
        var_record("PK", GLOBAL, NV | BS | RT | TBAW, esl(pem_to_der(pk))),
        var_record("KEK", GLOBAL, NV | BS | RT | TBAW, esl(pem_to_der(kek))),
        var_record("db", IMAGE_SECURITY_DB, NV | BS | RT | TBAW, esl(pem_to_der(db))),
        var_record("SecureBootEnable", SECURE_BOOT_ENABLE, NV | BS, b"\x01"),
    ])
    assert p + len(recs) <= store + size, "variable store full"
    assert all(b == 0xFF for b in fv[p:p + len(recs)]), "store area not erased"
    fv[p:p + len(recs)] = recs
    open(out, "wb").write(fv)
    print("enrolled PK, KEK, db (+SecureBootEnable) into %s at store offset %#x" % (out, p - store))

def main():
    a = sys.argv[1:]
    if a[:1] == ["sign-pe"] and len(a) == 5:
        sign_pe(*a[1:])
    elif a[:1] == ["pe-hash"] and len(a) == 2:
        print(pe_hash(open(a[1], "rb").read()).hex())
    elif a[:1] == ["enroll"] and len(a) == 6:
        enroll(*a[1:])
    else:
        sys.exit(__doc__)

if __name__ == "__main__":
    main()
