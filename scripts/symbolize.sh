#!/usr/bin/env bash
# Symbolize kernel addresses in a MikroOS serial log.
#
# Usage: scripts/symbolize.sh <serial.log> [kernel-elf]
#   kernel-elf defaults to target/x86_64-unknown-none/debug/mikro_os (the ELF
#   that went into the bootimage; addresses are link addresses — no relocation).
#
# Resolves:
#   * "BT <n> 0x<ret>" backtrace lines from the panic crash block (looked up at
#     ret-1 so the *call* site is reported, not the instruction after it);
#   * "rip=0x..." and "instruction_pointer: VirtAddr(0x...)" in fault/panic lines.
#
# Uses the first of llvm-addr2line / addr2line / llvm-symbolizer found (also
# searched in the rustup llvm-tools dir and Homebrew's llvm). Falls back to a
# nearest-symbol lookup with llvm-nm/nm (function names only, no file:line).
set -u
LOG="${1:-}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ELF="${2:-$ROOT/target/x86_64-unknown-none/debug/mikro_os}"
if [ -z "$LOG" ] || [ ! -f "$LOG" ]; then
  echo "usage: $0 <serial.log> [kernel-elf]" >&2; exit 2
fi
[ -f "$ELF" ] || { echo "symbolize: kernel ELF not found: $ELF" >&2; exit 2; }

find_tool() {
  local t d
  for t in "$@"; do
    command -v "$t" >/dev/null 2>&1 && { command -v "$t"; return 0; }
    for d in /opt/homebrew/opt/llvm/bin /usr/local/opt/llvm/bin /usr/lib/llvm-*/bin \
             "$(rustc --print sysroot 2>/dev/null)/lib/rustlib/"*/bin; do
      [ -x "$d/$t" ] && { echo "$d/$t"; return 0; }
    done
  done
  return 1
}

A2L="$(find_tool llvm-addr2line addr2line || true)"
SYMR="$(find_tool llvm-symbolizer || true)"
NM="$(find_tool llvm-nm nm || true)"

# Collect "label<TAB>lookup_addr" pairs.
PAIRS="$(tr -d '\r' < "$LOG" | awk '
  /^BT +[0-9]+ +0x[0-9a-fA-F]+/ { print "BT " $2 "\t" $3 "\t1"; next }
  ipnext && match($0, /0x[0-9a-fA-F]+/) { print "rip\t" substr($0, RSTART, RLENGTH) "\t0"; ipnext = 0; next }
  /instruction_pointer: VirtAddr\($/ { ipnext = 1; next }
  {
    line = $0
    while (match(line, /rip=0x[0-9a-fA-F]+/)) {
      print "rip\t" substr(line, RSTART + 4, RLENGTH - 4) "\t0"
      line = substr(line, RSTART + RLENGTH)
    }
    line = $0
    while (match(line, /instruction_pointer: VirtAddr\(0x[0-9a-fA-F]+/)) {
      s = substr(line, RSTART, RLENGTH); sub(/.*\(/, "", s)
      print "rip\t" s "\t0"
      line = substr(line, RSTART + RLENGTH)
    }
  }')"

if [ -z "$PAIRS" ]; then
  echo "symbolize: no BT/rip addresses found in $LOG"; exit 0
fi

lookup() { # $1 = hex address (0x...)
  if [ -n "$A2L" ]; then
    "$A2L" -f -C -i -p -e "$ELF" "$1" 2>/dev/null
  elif [ -n "$SYMR" ]; then
    "$SYMR" --obj="$ELF" -f -C -i -p "$1" 2>/dev/null
  elif [ -n "$NM" ]; then
    local want=$(( $1 ))
    "$NM" -n -C --defined-only "$ELF" 2>/dev/null | awk -v want="$want" '
      function hex(s,   i,c,v) { v=0; s=tolower(s); for(i=1;i<=length(s);i++){c=index("0123456789abcdef",substr(s,i,1))-1; v=v*16+c}; return v }
      $2 ~ /^[tTwW]$/ { a=hex($1); if (a<=want) { best=$0; ba=a } else exit }
      END { if (best!="") { n=split(best,f," "); sym=""; for(i=3;i<=n;i++) sym=sym (i>3?" ":"") f[i]; printf "%s+0x%x (nm only, no line info)\n", sym, want-ba } else print "??" }'
  else
    echo "?? (no addr2line/llvm-symbolizer/nm found)"
  fi
}

printf '%s\n' "$PAIRS" | while IFS=$'\t' read -r label addr adj; do
  look="$addr"
  if [ "$adj" = 1 ]; then look=$(printf '0x%x' $(( addr - 1 ))); fi
  out="$(lookup "$look")"
  first="$(printf '%s\n' "$out" | head -1)"
  printf '%-6s %s  %s\n' "$label" "$addr" "$first"
  printf '%s\n' "$out" | tail -n +2 | sed 's/^/         /'
done
