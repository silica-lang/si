#!/usr/bin/env bash
# Signed-comparison parity gate (audit 2026-07-04 A11, §4.3).
#
#   RENODE=/path/to/renode ./harness/signed_cmp.sh             # C backend
#   RENODE=/path/to/renode BUILD=llvm ./harness/signed_cmp.sh  # LLVM backend
#
# `cell t : s32 = -1` + `t < 0` used to be a three-way divergence (C signed,
# sim/LLVM unsigned).  The program counts the negative tick (exactly one) and
# the non-negative ones; metal must match the sim: neg_seen = 1, pos_seen ≥ 3.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
EX="$REPO/examples/signed_nrf52840.si"
RENODE="${RENODE:-renode}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

if [[ -d "$HOME/arm-gnu-toolchain-15.2/Payload/bin" ]]; then PATH="$HOME/arm-gnu-toolchain-15.2/Payload/bin:$PATH"; fi
if [[ "${BUILD:-c}" == "llvm" ]]; then
  if [[ -d /opt/homebrew/opt/llvm/bin ]]; then PATH="/opt/homebrew/opt/llvm/bin:$PATH"; fi
  for t in llc arm-none-eabi-gcc; do command -v "$t" >/dev/null 2>&1 || { echo "SKIP: '$t' not found"; exit 0; }; done
fi
command -v arm-none-eabi-nm >/dev/null 2>&1 || { echo "SKIP: arm-none-eabi-nm not found"; exit 0; }

addr() { arm-none-eabi-nm "$1" | awk -v s="$2" '$3==s{print "0x"$1}'; }

ELF="$WORK/signed.elf"
echo "== build (${BUILD:-c} backend) =="
if [[ "${BUILD:-c}" == "llvm" ]]; then
  (cd "$REPO" && cargo run -q --bin silicac -- --target metal-nrf52840 --emit-llvm "$EX" -o "$WORK/signed")
  llc "$WORK/signed.ll" -filetype=obj -o "$WORK/signed.o" || { echo "FAIL: llc"; exit 1; }
  arm-none-eabi-gcc -mcpu=cortex-m4 -mthumb -nostdlib -nostartfiles -T "$WORK/signed.ld" "$WORK/signed.o" -o "$ELF" || { echo "FAIL: link"; exit 1; }
else
  (cd "$REPO" && cargo run -q -- --target metal-nrf52840 "$EX" -o "$ELF")
fi

NEG="$(addr "$ELF" neg_seen)"; POS="$(addr "$ELF" pos_seen)"
[[ -n "$NEG" && -n "$POS" ]] || { echo "FAIL: missing symbols"; exit 1; }

RESC="$WORK/run.resc"
cat > "$RESC" <<RESC
mach create "dk"
machine LoadPlatformDescription @platforms/boards/nrf52840dk_nrf52840.repl
nvic Frequency 64000000
sysbus LoadELF @$ELF
mach set "dk"
emulation RunFor "0.45"
sysbus ReadDoubleWord $NEG
sysbus ReadDoubleWord $POS
quit
RESC
mapfile -t RAW < <(timeout 150 "$RENODE" --console --disable-xwt --plain -e "include @$RESC" 2>&1 | tr -d '\r' | grep -E '^0x[0-9A-Fa-f]{8}')
(( ${#RAW[@]} == 2 )) || { echo "FAIL: expected 2 reads, got ${#RAW[@]}"; exit 1; }
NEGV=$(( RAW[0] )); POSV=$(( RAW[1] ))
echo "metal: neg_seen=$NEGV pos_seen=$POSV  (sim: 1 / 3)"
if (( NEGV == 1 && POSV >= 3 )); then
  echo "PASS: signed compare agrees with the sim on metal (t = -1 < 0 exactly once) — audit A11."
else
  echo "FAIL: signed-compare divergence (neg=$NEGV pos=$POSV; expect 1 / ≥3)"
  exit 1
fi
