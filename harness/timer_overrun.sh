#!/usr/bin/env bash
# TIMER overrun catch-up gate (audit 2026-07-04 A2, §4.5/D15): prove a delayed
# TIMER1 ISR does NOT strand its compare channel until the 32-bit wrap.
#
#   RENODE=/path/to/renode ./harness/timer_overrun.sh             # C backend
#   RENODE=/path/to/renode BUILD=llvm ./harness/timer_overrun.sh  # LLVM backend
#
# Method: examples/every_overrun_nrf52840.si runs a 1 ms `ticks` heartbeat plus
# one `burst` reaction at 1.7 s whose bounded poll spins ~hundreds of ms inside
# the shared TIMER1 ISR.  Without the A2 catch-up the heartbeat's re-armed CC
# lands behind the live counter and the channel goes silent (~71 min): ticks
# freezes near 1700.  With it, the schedule advances past the counter (missed
# periods coalesce, counted in __si_ticks_skipped) and ticks keeps climbing.
#
# The host sim cannot exhibit the overrun (zero-time handlers, §7.1 boundary),
# so this gate asserts the metal recovery directly:
#   ticks ≥ 2000 (kept climbing after the burst) ∧ skipped ≥ 30 ∧ bursts ≥ 1.
#
# Requires: cargo, arm-none-eabi-gcc/nm, Renode (and llc for BUILD=llvm).
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
EX="$REPO/examples/every_overrun_nrf52840.si"
RENODE="${RENODE:-renode}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

if [[ -d "$HOME/arm-gnu-toolchain-15.2/Payload/bin" ]]; then PATH="$HOME/arm-gnu-toolchain-15.2/Payload/bin:$PATH"; fi
if [[ "${BUILD:-c}" == "llvm" ]]; then
  if [[ -d /opt/homebrew/opt/llvm/bin ]]; then PATH="/opt/homebrew/opt/llvm/bin:$PATH"; fi
  for t in llc arm-none-eabi-gcc; do command -v "$t" >/dev/null 2>&1 || { echo "SKIP: '$t' not found (need LLVM + ARM toolchain for BUILD=llvm)"; exit 0; }; done
fi
command -v arm-none-eabi-nm >/dev/null 2>&1 || { echo "SKIP: arm-none-eabi-nm not found"; exit 0; }

addr() { arm-none-eabi-nm "$1" | awk -v s="$2" '$3==s{print "0x"$1}'; }

ELF="$WORK/overrun.elf"
echo "== build (${BUILD:-c} backend) =="
if [[ "${BUILD:-c}" == "llvm" ]]; then
  (cd "$REPO" && cargo run -q --bin silicac -- --target metal-nrf52840 --emit-llvm "$EX" -o "$WORK/overrun")
  llc "$WORK/overrun.ll" -filetype=obj -o "$WORK/overrun.o" || { echo "FAIL: llc"; exit 1; }
  arm-none-eabi-gcc -mcpu=cortex-m4 -mthumb -nostdlib -nostartfiles -T "$WORK/overrun.ld" "$WORK/overrun.o" -o "$ELF" || { echo "FAIL: link"; exit 1; }
else
  (cd "$REPO" && cargo run -q -- --target metal-nrf52840 "$EX" -o "$ELF")
fi

TICKS_ADDR="$(addr "$ELF" ticks)"
BURSTS_ADDR="$(addr "$ELF" bursts)"
SKIP_ADDR="$(addr "$ELF" __si_ticks_skipped)"
for v in "$TICKS_ADDR" "$BURSTS_ADDR" "$SKIP_ADDR"; do
  [[ -n "$v" ]] || { echo "FAIL: missing symbol (ticks/bursts/__si_ticks_skipped) in $ELF"; exit 1; }
done

echo "== run on metal (Renode, 3.0 s virtual) =="
RESC="$WORK/run.resc"
cat > "$RESC" <<RESC
mach create "dk"
machine LoadPlatformDescription @platforms/boards/nrf52840dk_nrf52840.repl
nvic Frequency 64000000
sysbus LoadELF @$ELF
mach set "dk"
emulation RunFor "3.0"
sysbus ReadDoubleWord $TICKS_ADDR
sysbus ReadDoubleWord $BURSTS_ADDR
sysbus ReadDoubleWord $SKIP_ADDR
quit
RESC
mapfile -t RAW < <(timeout 300 "$RENODE" --console --disable-xwt --plain -e "include @$RESC" 2>&1 \
  | tr -d '\r' | grep -E '^0x[0-9A-Fa-f]{8}')
if (( ${#RAW[@]} != 3 )); then echo "FAIL: expected 3 reads, got ${#RAW[@]}: ${RAW[*]:-<none>}"; exit 1; fi
TICKS=$(( RAW[0] )); BURSTS=$(( RAW[1] )); SKIPPED=$(( RAW[2] ))
echo "metal: ticks=$TICKS bursts=$BURSTS skipped=$SKIPPED"

echo "== compare =="
if (( BURSTS < 1 )); then echo "FAIL: the burst reaction never ran (bursts=$BURSTS)"; exit 1; fi
if (( TICKS < 2000 )); then
  echo "FAIL: ticks=$TICKS — the 1 ms channel stalled after the burst (no overrun catch-up; audit A2)"
  exit 1
fi
if (( SKIPPED < 30 )); then
  echo "FAIL: __si_ticks_skipped=$SKIPPED — the catch-up did not record the coalesced periods"
  exit 1
fi
echo "PASS: heartbeat recovered after a ${SKIPPED}-period overrun (ticks=$TICKS, bursts=$BURSTS) — audit A2 catch-up works."
