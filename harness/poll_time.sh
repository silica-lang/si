#!/usr/bin/env bash
# Time-based poll-budget gate (audit 2026-07-04 A18, §3.2).
#
#   RENODE=/path/to/renode ./harness/poll_time.sh             # C backend
#   RENODE=/path/to/renode BUILD=llvm ./harness/poll_time.sh  # LLVM backend
#
# examples/poll_time_nrf52840.si: a 10 ms heartbeat + an every-100ms reaction
# whose poll never satisfies and must burn EXACTLY its 30 ms budget.  With the
# old iteration-count budget one fire pegged the CPU for seconds and the
# heartbeat stalled (~10 ticks); with µs budgets the heartbeat keeps ≥ 60% of
# its 150 ticks over 1.5 s and every fire completes (fires ≥ 12).
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
EX="$REPO/examples/poll_time_nrf52840.si"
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

ELF="$WORK/pt.elf"
echo "== build (${BUILD:-c} backend) =="
if [[ "${BUILD:-c}" == "llvm" ]]; then
  (cd "$REPO" && cargo run -q --bin silicac -- --target metal-nrf52840 --emit-llvm "$EX" -o "$WORK/pt")
  llc "$WORK/pt.ll" -filetype=obj -o "$WORK/pt.o" || { echo "FAIL: llc"; exit 1; }
  arm-none-eabi-gcc -mcpu=cortex-m4 -mthumb -nostdlib -nostartfiles -T "$WORK/pt.ld" "$WORK/pt.o" -o "$ELF" || { echo "FAIL: link"; exit 1; }
else
  (cd "$REPO" && cargo run -q -- --target metal-nrf52840 "$EX" -o "$ELF")
fi

TICKS="$(addr "$ELF" ticks)"; FIRES="$(addr "$ELF" fires)"
[[ -n "$TICKS" && -n "$FIRES" ]] || { echo "FAIL: missing symbols"; exit 1; }

RESC="$WORK/run.resc"
cat > "$RESC" <<RESC
mach create "dk"
machine LoadPlatformDescription @platforms/boards/nrf52840dk_nrf52840.repl
nvic Frequency 64000000
sysbus LoadELF @$ELF
mach set "dk"
emulation RunFor "1.5"
sysbus ReadDoubleWord $TICKS
sysbus ReadDoubleWord $FIRES
quit
RESC
mapfile -t RAW < <(timeout 250 "$RENODE" --console --disable-xwt --plain -e "include @$RESC" 2>&1 | tr -d '\r' | grep -E '^0x[0-9A-Fa-f]{8}')
(( ${#RAW[@]} == 2 )) || { echo "FAIL: expected 2 reads, got ${#RAW[@]}"; exit 1; }
TICKSV=$(( RAW[0] )); FIRESV=$(( RAW[1] ))
echo "metal: ticks=$TICKSV/150 fires=$FIRESV/15 after 1.5 s of 30 ms polls"

if (( TICKSV >= 90 && FIRESV >= 12 )); then
  echo "PASS: a 30 ms poll budget costs ~30 ms of wall time (heartbeat ${TICKSV}/150, fires $FIRESV) — audit A18."
else
  echo "FAIL: ticks=$TICKSV fires=$FIRESV — the poll budget is not wall-time (iteration-count regression?)"
  exit 1
fi
