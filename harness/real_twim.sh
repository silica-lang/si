#!/usr/bin/env bash
# The honesty keystone (audit 2026-07-04 C3): a Silica-AUTHORED I²C driver
# (std/nrf_twi.si — plain register writes + `await` on the event register; no
# name-convention lowering, no MockBusController) reads the chip-ID register
# of Renode's REAL Sensors.BMP180 through Renode's REAL NRF52840_I2C model.
#
#   RENODE=/path/to/renode ./harness/real_twim.sh             # C backend
#   RENODE=/path/to/renode BUILD=llvm ./harness/real_twim.sh  # LLVM backend
#
# PASS: id == 0x55 (the BMP180 chip ID) and hits keeps counting.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
EX="$REPO/examples/chipid_real_twi_nrf52840.si"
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

ELF="$WORK/chip.elf"
echo "== build (${BUILD:-c} backend) =="
if [[ "${BUILD:-c}" == "llvm" ]]; then
  (cd "$REPO" && cargo run -q --bin silicac -- --target metal-nrf52840 --emit-llvm "$EX" -o "$WORK/chip")
  llc "$WORK/chip.ll" -filetype=obj -o "$WORK/chip.o" || { echo "FAIL: llc"; exit 1; }
  arm-none-eabi-gcc -mcpu=cortex-m4 -mthumb -nostdlib -nostartfiles -T "$WORK/chip.ld" "$WORK/chip.o" -o "$ELF" || { echo "FAIL: link"; exit 1; }
else
  (cd "$REPO" && cargo run -q -- --target metal-nrf52840 "$EX" -o "$ELF")
fi

ID="$(addr "$ELF" id)"; HITS="$(addr "$ELF" hits)"
[[ -n "$ID" && -n "$HITS" ]] || { echo "FAIL: missing symbols"; exit 1; }

RESC="$WORK/run.resc"
cat > "$RESC" <<RESC
mach create "dk"
machine LoadPlatformDescription @platforms/boards/nrf52840dk_nrf52840.repl
machine LoadPlatformDescriptionFromString "bmp: Sensors.BMP180 @ twi0 0x77"
nvic Frequency 64000000
sysbus LoadELF @$ELF
mach set "dk"
emulation RunFor "0.9"
sysbus ReadDoubleWord $ID
sysbus ReadDoubleWord $HITS
quit
RESC
mapfile -t RAW < <(timeout 200 "$RENODE" --console --disable-xwt --plain -e "include @$RESC" 2>&1 | tr -d '\r' | grep -E '^0x[0-9A-Fa-f]{8}')
(( ${#RAW[@]} == 2 )) || { echo "FAIL: expected 2 reads, got ${#RAW[@]}"; exit 1; }
IDV=$(( RAW[0] )); HITSV=$(( RAW[1] ))
echo "metal: id=0x$(printf %02x $IDV) hits=$HITSV  (expect 0x55 / >=3)"

if (( IDV == 0x55 && HITSV >= 3 )); then
  echo "PASS: the Silica-authored nrf_twi driver read the REAL BMP180 chip ID through Renode's REAL TWI model — audit C3."
else
  echo "FAIL: id=0x$(printf %02x $IDV) hits=$HITSV — the real-TWI driver diverged"
  exit 1
fi
