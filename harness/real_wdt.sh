#!/usr/bin/env bash
# REAL nRF52840 watchdog gate (§5.6, audit 2026-07-04 C4) — replaces
# MockWatchdog.cs with Renode's own Timers.NRF52840_Watchdog (already in the
# platform at 0x4001_0000; we do NOT unregister it).
#
#   RENODE=/path/to/renode ./harness/real_wdt.sh             # C backend
#   RENODE=/path/to/renode BUILD=llvm ./harness/real_wdt.sh  # LLVM backend
#
# Two runs of examples/wdt_real_nrf52840.si (50ms window, sensor tick 100ms,
# bus via MockBusController — the WEDGE source, unrelated to the watchdog):
#   * wedged bus (huge latency): the reaction suspends forever, idle feeds
#     stop, the REAL watchdog must reset the machine.
#   * healthy bus (3ms): feeds continue, no reset.
# Reset detection: a canary value is seeded into `samples` mid-run; a machine
# reset re-runs boot init and clobbers it back to a small counter value.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
EX="$REPO/examples/wdt_real_nrf52840.si"
RENODE="${RENODE:-renode}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

if [[ -d "$HOME/arm-gnu-toolchain-15.2/Payload/bin" ]]; then PATH="$HOME/arm-gnu-toolchain-15.2/Payload/bin:$PATH"; fi
if [[ "${BUILD:-c}" == "llvm" ]]; then
  if [[ -d /opt/homebrew/opt/llvm/bin ]]; then PATH="/opt/homebrew/opt/llvm/bin:$PATH"; fi
  for t in llc arm-none-eabi-gcc; do command -v "$t" >/dev/null 2>&1 || { echo "SKIP: '$t' not found"; exit 0; }; done
fi
command -v arm-none-eabi-nm >/dev/null 2>&1 || { echo "SKIP: arm-none-eabi-nm not found"; exit 0; }

ELF="$WORK/wdt.elf"
echo "== build (${BUILD:-c} backend) =="
if [[ "${BUILD:-c}" == "llvm" ]]; then
  (cd "$REPO" && cargo run -q --bin silicac -- --target metal-nrf52840 --emit-llvm "$EX" -o "$WORK/wdt")
  llc "$WORK/wdt.ll" -filetype=obj -o "$WORK/wdt.o" || { echo "FAIL: llc"; exit 1; }
  arm-none-eabi-gcc -mcpu=cortex-m4 -mthumb -nostdlib -nostartfiles -T "$WORK/wdt.ld" "$WORK/wdt.o" -o "$ELF" || { echo "FAIL: link"; exit 1; }
else
  (cd "$REPO" && cargo run -q -- --target metal-nrf52840 "$EX" -o "$ELF")
fi

SAMPLES="$(arm-none-eabi-nm "$ELF" | awk '$3=="samples"{print "0x"$1}')"
[[ -n "$SAMPLES" ]] || { echo "FAIL: samples symbol missing"; exit 1; }
CANARY=$(( 0x1234 ))

# run <latency_us> → prints the final `samples` value.
run_scenario() {
  local latency_us="$1"
  local resc="$WORK/run_$latency_us.resc"
  cat > "$resc" <<RESC
i @$REPO/harness/MockBusController.cs
mach create "dk"
machine LoadPlatformDescription @platforms/boards/nrf52840dk_nrf52840.repl
sysbus Unregister twi0
machine LoadPlatformDescriptionFromString "mockBus: Mocks.MockBusController @ sysbus 0x40003000 { IRQ -> nvic@8; LatencyMicroseconds: $latency_us }"
nvic Frequency 64000000
sysbus LoadELF @$ELF
mach set "dk"
emulation RunFor "0.12"
sysbus WriteDoubleWord $SAMPLES $CANARY
emulation RunFor "0.9"
sysbus ReadDoubleWord $SAMPLES
quit
RESC
  timeout 200 "$RENODE" --console --disable-xwt --plain -e "include @$resc" 2>&1 | tr -d '\r' | grep -E '^0x[0-9A-Fa-f]{8}' | tail -1
}

echo "== wedged bus (never completes) — the REAL watchdog must reset =="
WEDGED_HEX="$(run_scenario 30000000)"
WEDGED=$(( WEDGED_HEX ))
echo "   samples=$WEDGED (canary was $CANARY)"

echo "== healthy bus (3ms) — no reset =="
HEALTHY_HEX="$(run_scenario 3000)"
HEALTHY=$(( HEALTHY_HEX ))
echo "   samples=$HEALTHY (>= canary means the seed survived, no reset)"

if (( WEDGED < 0x1000 && HEALTHY >= CANARY )); then
  echo "PASS: Renode's REAL NRF52840_Watchdog reset the wedged machine (canary clobbered by re-boot) and left the healthy one alone — audit C4, MockWatchdog retired."
else
  echo "FAIL: wedged=$WEDGED healthy=$HEALTHY — real-watchdog behavior diverged"
  exit 1
fi
