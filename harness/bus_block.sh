#!/usr/bin/env bash
# Block bus transfer gate (§3.5/SIL-003, audit 2026-07-04 B6).
#
#   RENODE=/path/to/renode ./harness/bus_block.sh             # C backend
#   RENODE=/path/to/renode BUILD=llvm ./harness/bus_block.sh  # LLVM backend
#
# examples/bus_block_nrf52840.si burst-reads a 6-byte frame per 200 ms tick:
# ONE kick (CNT=6 programmed before CR), ONE completion IRQ, the resume drains
# the mock's FIFO (0xB0..0xB5 — the same pattern the sim writes) into the
# buffer.  PASS: sum = 1071 (= Σ 0xB0..0xB5, matching the sim exactly) and
# samples keeps counting.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
EX="$REPO/examples/bus_block_nrf52840.si"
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

ELF="$WORK/blk.elf"
echo "== build (${BUILD:-c} backend) =="
if [[ "${BUILD:-c}" == "llvm" ]]; then
  (cd "$REPO" && cargo run -q --bin silicac -- --target metal-nrf52840 --emit-llvm "$EX" -o "$WORK/blk")
  llc "$WORK/blk.ll" -filetype=obj -o "$WORK/blk.o" || { echo "FAIL: llc"; exit 1; }
  arm-none-eabi-gcc -mcpu=cortex-m4 -mthumb -nostdlib -nostartfiles -T "$WORK/blk.ld" "$WORK/blk.o" -o "$ELF" || { echo "FAIL: link"; exit 1; }
else
  (cd "$REPO" && cargo run -q -- --target metal-nrf52840 "$EX" -o "$ELF")
fi

SUM="$(addr "$ELF" sum)"; SAMPLES="$(addr "$ELF" samples)"
[[ -n "$SUM" && -n "$SAMPLES" ]] || { echo "FAIL: missing symbols"; exit 1; }

RESC="$WORK/run.resc"
cat > "$RESC" <<RESC
i @$REPO/harness/MockBusController.cs
mach create "dk"
machine LoadPlatformDescription @platforms/boards/nrf52840dk_nrf52840.repl
sysbus Unregister twi0
machine LoadPlatformDescriptionFromString "mockBus: Mocks.MockBusController @ sysbus 0x40003000 { IRQ -> nvic@8 }"
nvic Frequency 64000000
sysbus LoadELF @$ELF
mach set "dk"
emulation RunFor "0.9"
sysbus ReadDoubleWord $SUM
sysbus ReadDoubleWord $SAMPLES
quit
RESC
mapfile -t RAW < <(timeout 200 "$RENODE" --console --disable-xwt --plain -e "include @$RESC" 2>&1 | tr -d '\r' | grep -E '^0x[0-9A-Fa-f]{8}')
(( ${#RAW[@]} == 2 )) || { echo "FAIL: expected 2 reads, got ${#RAW[@]}"; exit 1; }
SUMV=$(( RAW[0] )); SAMPLESV=$(( RAW[1] ))
echo "metal: sum=$SUMV samples=$SAMPLESV  (sim: 1071 / 4)"

if (( SUMV == 1071 && SAMPLESV >= 3 )); then
  echo "PASS: one suspension moved the whole 6-byte frame (sum=1071 ≡ sim) — §3.5/SIL-003, audit B6."
else
  echo "FAIL: sum=$SUMV samples=$SAMPLESV — block transfer diverged from the sim"
  exit 1
fi
