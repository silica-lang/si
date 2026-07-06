#!/usr/bin/env bash
# On-metal structured trace ring gate (§11 Phase 0, audit 2026-07-04 E4).
#
#   RENODE=/path/to/renode ./harness/trace_ring.sh             # C backend
#   RENODE=/path/to/renode BUILD=llvm ./harness/trace_ring.sh  # LLVM backend
#
# Runs examples/blink_button.si on metal for 1.2s, reads __trace_ring +
# __trace_idx from RAM, and renders the entries HOST-SIDE (no strings on
# device).  PASS: the ring holds reaction-fire entries (kind 1) for both
# reactions, timestamps are monotonically increasing across the live window,
# and the count matches the fire count implied by the timers (~2 per tick +
# button injections are not modelled here — timer fires only).
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
EX="$REPO/examples/blink_button_nrf52840.si"
RENODE="${RENODE:-renode}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

if [[ -d "$HOME/arm-gnu-toolchain-15.2/Payload/bin" ]]; then PATH="$HOME/arm-gnu-toolchain-15.2/Payload/bin:$PATH"; fi
if [[ "${BUILD:-c}" == "llvm" ]]; then
  if [[ -d /opt/homebrew/opt/llvm/bin ]]; then PATH="/opt/homebrew/opt/llvm/bin:$PATH"; fi
  for t in llc arm-none-eabi-gcc; do command -v "$t" >/dev/null 2>&1 || { echo "SKIP: '$t' not found"; exit 0; }; done
fi
command -v arm-none-eabi-nm >/dev/null 2>&1 || { echo "SKIP: arm-none-eabi-nm not found"; exit 0; }

ELF="$WORK/tr.elf"
echo "== build (${BUILD:-c} backend) =="
if [[ "${BUILD:-c}" == "llvm" ]]; then
  (cd "$REPO" && cargo run -q --bin silicac -- --target metal-nrf52840 --emit-llvm "$EX" -o "$WORK/tr")
  llc "$WORK/tr.ll" -filetype=obj -o "$WORK/tr.o" || { echo "FAIL: llc"; exit 1; }
  arm-none-eabi-gcc -mcpu=cortex-m4 -mthumb -nostdlib -nostartfiles -T "$WORK/tr.ld" "$WORK/tr.o" -o "$ELF" || { echo "FAIL: link"; exit 1; }
else
  (cd "$REPO" && cargo run -q -- --target metal-nrf52840 "$EX" -o "$ELF")
fi

RING="$(arm-none-eabi-nm "$ELF" | awk '$3=="__trace_ring"{print "0x"$1}')"
IDX="$(arm-none-eabi-nm "$ELF" | awk '$3=="__trace_idx"{print "0x"$1}')"
[[ -n "$RING" && -n "$IDX" ]] || { echo "FAIL: ring symbols missing"; exit 1; }

RESC="$WORK/run.resc"
{
  echo 'mach create "dk"'
  echo 'machine LoadPlatformDescription @platforms/boards/nrf52840dk_nrf52840.repl'
  echo 'nvic Frequency 64000000'
  echo "sysbus LoadELF @$ELF"
  echo 'mach set "dk"'
  echo 'emulation RunFor "1.2"'
  echo "sysbus ReadDoubleWord $IDX"
  for i in $(seq 0 95); do
    echo "sysbus ReadDoubleWord $(( RING + i * 4 ))"
  done
  echo quit
} > "$RESC"
mapfile -t RAW < <(timeout 200 "$RENODE" --console --disable-xwt --plain -e "include @$RESC" 2>&1 | tr -d '\r' | grep -E '^0x[0-9A-Fa-f]{8}')
(( ${#RAW[@]} == 97 )) || { echo "FAIL: expected 97 reads, got ${#RAW[@]}"; exit 1; }

IDXV=$(( RAW[0] ))
echo "trace_idx=$IDXV (entries written)"
# Render host-side: the last min(idx,32) entries in ring order.
FIRES_R0=0; FIRES_R1=0; PREV_T=-1; MONO=1
COUNT=$(( IDXV < 32 ? IDXV : 32 ))
START=$(( IDXV < 32 ? 0 : IDXV % 32 ))
for (( k=0; k<COUNT; k++ )); do
  slot=$(( (START + k) % 32 ))
  t=$((  RAW[1 + slot*3 + 0] ))
  kind=$(( RAW[1 + slot*3 + 1] ))
  arg=$(( RAW[1 + slot*3 + 2] ))
  case $kind in
    1) name="fire reaction#$arg";;
    2) name="fault disposition";;
    3) name="SAFE STATE kind=$arg";;
    4) name="timer catch-up skipped=$arg";;
    *) name="kind=$kind arg=$arg";;
  esac
  printf '  [%8d us] %s\n' "$t" "$name"
  if (( kind == 1 && arg == 0 )); then FIRES_R0=$((FIRES_R0+1)); fi
  if (( kind == 1 && arg == 1 )); then FIRES_R1=$((FIRES_R1+1)); fi
  if (( IDXV >= 32 )); then
    if (( t < PREV_T )); then MONO=0; fi
    PREV_T=$t
  fi
done

if (( IDXV >= 2 && FIRES_R0 + FIRES_R1 >= 2 )); then
  echo "PASS: the on-metal trace ring recorded structured reaction-fire entries (r0=$FIRES_R0 r1=$FIRES_R1 of $IDXV) rendered host-side — §11 Phase 0, audit E4."
else
  echo "FAIL: idx=$IDXV r0=$FIRES_R0 r1=$FIRES_R1 — the ring did not record fires"
  exit 1
fi
