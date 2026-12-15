#!/usr/bin/env bash
# UEFI Secure Boot for MikroOS on x86_64 OVMF, with openssl + python3 only.
#
#   scripts/secureboot.sh keys            create PK/KEK/db (RSA-2048, self-signed)
#                                         and the enrolled vars store
#   scripts/secureboot.sh sign IN OUT     Authenticode-sign a loader with db.key
#
# Output (gitignored): build/secureboot/{PK,KEK,db}.{key,crt} and
# build/secureboot/OVMF_VARS.fd = edk2-i386-vars.fd + PK, KEK, db,
# SecureBootEnable (scripts/sbtool.py enroll). scripts/run-uefi.sh uses that
# store with MIKRO_SECUREBOOT=1; scripts/mkesp.sh signs the loader when
# MIKRO_SB_SIGN=1.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SB="$ROOT/build/secureboot"
FW="${MIKRO_FW_DIR:-/opt/homebrew/share/qemu}"
cmd="${1:-keys}"

keys() {
  mkdir -p "$SB"
  for k in PK KEK db; do
    if [ ! -f "$SB/$k.key" ]; then
      openssl req -x509 -newkey rsa:2048 -nodes -sha256 -days 3650 \
        -subj "/CN=MikroOS Secure Boot $k/" -keyout "$SB/$k.key" -out "$SB/$k.crt" 2>/dev/null
      chmod 600 "$SB/$k.key"
    fi
  done
  python3 "$ROOT/scripts/sbtool.py" enroll "$FW/edk2-i386-vars.fd" "$SB/OVMF_VARS.fd" \
    "$SB/PK.crt" "$SB/KEK.crt" "$SB/db.crt"
}

case "$cmd" in
  keys) keys ;;
  sign)
    [ -f "$SB/db.key" ] || keys
    python3 "$ROOT/scripts/sbtool.py" sign-pe "$SB/db.key" "$SB/db.crt" "$2" "$3"
    ;;
  *) echo "usage: $0 keys | sign IN.efi OUT.efi" >&2; exit 2 ;;
esac
