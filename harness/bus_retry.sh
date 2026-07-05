#!/usr/bin/env bash
# `retry` disposition metal gate (audit 2026-07-04 A16, §4.4).
#
#   RENODE=/path/to/renode ./harness/bus_retry.sh             # C backend
#   RENODE=/path/to/renode BUILD=llvm ./harness/bus_retry.sh  # LLVM backend
#
# examples/bus_retry_nrf52840.si reads a sensor every 100 ms under
# `on fault retry(max = 3)`.  At 250 ms the harness arms the mock bus
# controller's FaultBits (nak = 0x2) so the NEXT completion faults; the
# reaction must retry (fresh locals, A16) and recover — the fault window is
# cleared after ~12 ms (FaultBits does not self-clear; a permanently-faulting
# bus correctly exhausts retries and escalates per A8) — `samples` keeps
# climbing to the same count a clean run reaches (the sim's oracle: every
# tick eventually succeeds).
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
EX="$REPO/examples/bus_retry_nrf52840.si"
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

ELF="$WORK/retry.elf"
echo "== build (${BUILD:-c} backend) =="
if [[ "${BUILD:-c}" == "llvm" ]]; then
  (cd "$REPO" && cargo run -q --bin silicac -- --target metal-nrf52840 --emit-llvm "$EX" -o "$WORK/retry")
  llc "$WORK/retry.ll" -filetype=obj -o "$WORK/retry.o" || { echo "FAIL: llc"; exit 1; }
  arm-none-eabi-gcc -mcpu=cortex-m4 -mthumb -nostdlib -nostartfiles -T "$WORK/retry.ld" "$WORK/retry.o" -o "$ELF" || { echo "FAIL: link"; exit 1; }
else
  (cd "$REPO" && cargo run -q -- --target metal-nrf52840 "$EX" -o "$ELF")
fi

SAMPLES="$(addr "$ELF" samples)"
[[ -n "$SAMPLES" ]] || { echo "FAIL: no samples symbol"; exit 1; }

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
emulation RunFor "0.295"
mockBus FaultBits 0x2
emulation RunFor "0.012"
mockBus FaultBits 0x0
emulation RunFor "0.793"
sysbus ReadDoubleWord $SAMPLES
quit
RESC
OUT="$(timeout 200 "$RENODE" --console --disable-xwt --plain -e "include @$RESC" 2>&1 | tr -d '\r' | grep -E '^0x[0-9A-Fa-f]{8}' | tail -1)"
SAMPLESV=$(( OUT ))
echo "metal: samples=$SAMPLESV after 1.1 s with one injected NAK  (expect ≥ 10: retry recovered)"

if (( SAMPLESV >= 10 )); then
  echo "PASS: the retry disposition recovered from an injected bus fault on metal (samples=$SAMPLESV) — audit A16."
else
  echo "FAIL: samples=$SAMPLESV — the faulted tick did not recover via retry"
  exit 1
fi
