#!/usr/bin/env bash
# Tickless-idle gate (§7.4, audit 2026-07-04 E6).
#
#   RENODE=/path/to/renode ./harness/tickless.sh             # C backend
#   RENODE=/path/to/renode BUILD=llvm ./harness/tickless.sh  # LLVM backend
#
# examples/tickless_nrf52840.si awaits for a short window each second.  PASS:
# (a) between windows TIMER2's COMPARE[0] interrupt is DISARMED (INTENSET bit
# 16 low at t=2.5s, mid-gap), (b) awaits still resolve across re-arms
# (done >= 2 at the end) — power saved without breaking suspension.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
EX="$REPO/examples/tickless_nrf52840.si"
RENODE="${RENODE:-renode}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

if [[ -d "$HOME/arm-gnu-toolchain-15.2/Payload/bin" ]]; then PATH="$HOME/arm-gnu-toolchain-15.2/Payload/bin:$PATH"; fi
if [[ "${BUILD:-c}" == "llvm" ]]; then
  if [[ -d /opt/homebrew/opt/llvm/bin ]]; then PATH="/opt/homebrew/opt/llvm/bin:$PATH"; fi
  for t in llc arm-none-eabi-gcc; do command -v "$t" >/dev/null 2>&1 || { echo "SKIP: '$t' not found"; exit 0; }; done
fi
command -v arm-none-eabi-nm >/dev/null 2>&1 || { echo "SKIP: arm-none-eabi-nm not found"; exit 0; }

ELF="$WORK/tk.elf"
echo "== build (${BUILD:-c} backend) =="
if [[ "${BUILD:-c}" == "llvm" ]]; then
  (cd "$REPO" && cargo run -q --bin silicac -- --target metal-nrf52840 --emit-llvm "$EX" -o "$WORK/tk")
  llc "$WORK/tk.ll" -filetype=obj -o "$WORK/tk.o" || { echo "FAIL: llc"; exit 1; }
  arm-none-eabi-gcc -mcpu=cortex-m4 -mthumb -nostdlib -nostartfiles -T "$WORK/tk.ld" "$WORK/tk.o" -o "$ELF" || { echo "FAIL: link"; exit 1; }
else
  (cd "$REPO" && cargo run -q -- --target metal-nrf52840 "$EX" -o "$ELF")
fi

DONE="$(arm-none-eabi-nm "$ELF" | awk '$3=="done"{print "0x"$1}')"
[[ -n "$DONE" ]] || { echo "FAIL: done symbol missing"; exit 1; }
INTENSET=0x4000A304   # TIMER2 INTENSET (reads back the enabled mask)

RESC="$WORK/run.resc"
cat > "$RESC" <<RESC
mach create "dk"
machine LoadPlatformDescription @platforms/boards/nrf52840dk_nrf52840.repl
nvic Frequency 64000000
sysbus LoadELF @$ELF
mach set "dk"
emulation RunFor "2.5"
sysbus ReadDoubleWord $INTENSET
emulation RunFor "0.7"
sysbus ReadDoubleWord $DONE
quit
RESC
mapfile -t RAW < <(timeout 250 "$RENODE" --console --disable-xwt --plain -e "include @$RESC" 2>&1 | tr -d '\r' | grep -E '^0x[0-9A-Fa-f]{8}')
(( ${#RAW[@]} == 2 )) || { echo "FAIL: expected 2 reads, got ${#RAW[@]}"; exit 1; }
INTEN=$(( RAW[0] )); DONEV=$(( RAW[1] ))
echo "mid-gap INTENSET=0x$(printf %x $INTEN) (bit16 = COMPARE[0])  done=$DONEV"

if (( (INTEN & 0x10000) == 0 && DONEV >= 2 )); then
  echo "PASS: the 1ms tick is DISARMED between await windows and awaits still resolve across re-arms — tickless idle (audit E6)."
else
  echo "FAIL: INTENSET=0x$(printf %x $INTEN) done=$DONEV — tick not gated or awaits broken"
  exit 1
fi
