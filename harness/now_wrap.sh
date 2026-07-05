#!/usr/bin/env bash
# now() wrap-monotonicity gate (audit 2026-07-04 A7, §4.5).
#
#   RENODE=/path/to/renode ./harness/now_wrap.sh             # C backend
#   RENODE=/path/to/renode BUILD=llvm ./harness/now_wrap.sh  # LLVM backend
#
# The torn window: the 1 µs counter wraps (every ~71.6 min) but the
# lowest-priority 1 ms tick hasn't bumped __now_high yet — the old read
# returned new-lo/old-high, i.e. time jumped BACK ~71 minutes.  Renode's nRF
# timer model can't seed the counter, so the harness reproduces the window
# from the other side: pause at 50 ms and rewrite the *software* state to
# pre-wrap values (__tick_last = 0xFFFFFFF0, prev = its ns equivalent).  The
# machine is now exactly in the post-wrap-pre-tick window: the live counter
# (small) is below __tick_last.  The un-fixed read returns ~0 → a backwards
# step vs prev → mono_bad; the A7 seqlock + pending-wrap inference returns
# 2^32 µs + lo → monotone, and the next tick re-converges the high word.
#
# PASS: mono_bad = 0 and sampling continued across the seeded wrap.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
EX="$REPO/examples/now_wrap_nrf52840.si"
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

ELF="$WORK/nw.elf"
echo "== build (${BUILD:-c} backend) =="
if [[ "${BUILD:-c}" == "llvm" ]]; then
  (cd "$REPO" && cargo run -q --bin silicac -- --target metal-nrf52840 --emit-llvm "$EX" -o "$WORK/nw")
  llc "$WORK/nw.ll" -filetype=obj -o "$WORK/nw.o" || { echo "FAIL: llc"; exit 1; }
  arm-none-eabi-gcc -mcpu=cortex-m4 -mthumb -nostdlib -nostartfiles -T "$WORK/nw.ld" "$WORK/nw.o" -o "$ELF" || { echo "FAIL: link"; exit 1; }
else
  (cd "$REPO" && cargo run -q -- --target metal-nrf52840 "$EX" -o "$ELF")
fi

TICKLAST="$(addr "$ELF" __tick_last)"
PREV="$(addr "$ELF" prev)"
MONO="$(addr "$ELF" mono_bad)"
SAMP="$(addr "$ELF" samples)"
for v in "$TICKLAST" "$PREV" "$MONO" "$SAMP"; do [[ -n "$v" ]] || { echo "FAIL: missing symbol"; exit 1; }; done

# prev := 0xFFFFFFF0 µs in ns (a plausible pre-wrap now() sample), split into words.
PREV_NS=$(( 0xFFFFFFF0 * 1000 ))
PREV_LO=$(( PREV_NS & 0xFFFFFFFF ))
PREV_HI=$(( PREV_NS >> 32 ))

echo "== run on metal (Renode): 50 ms, seed the post-wrap window, 500 ms more =="
RESC="$WORK/run.resc"
cat > "$RESC" <<RESC
mach create "dk"
machine LoadPlatformDescription @platforms/boards/nrf52840dk_nrf52840.repl
nvic Frequency 64000000
sysbus LoadELF @$ELF
mach set "dk"
emulation RunFor "0.05"
sysbus WriteDoubleWord $TICKLAST 4294967280
sysbus WriteDoubleWord $PREV $PREV_LO
sysbus WriteDoubleWord $(( PREV + 4 )) $PREV_HI
emulation RunFor "0.5"
sysbus ReadDoubleWord $MONO
sysbus ReadDoubleWord $SAMP
quit
RESC
mapfile -t RAW < <(timeout 200 "$RENODE" --console --disable-xwt --plain -e "include @$RESC" 2>&1 | tr -d '\r' | grep -E '^0x[0-9A-Fa-f]{8}')
(( ${#RAW[@]} == 2 )) || { echo "FAIL: expected 2 reads, got ${#RAW[@]}: ${RAW[*]:-<none>}"; exit 1; }
MONO_BAD=$(( RAW[0] )); SAMPLES=$(( RAW[1] ))
echo "metal: mono_bad=$MONO_BAD samples=$SAMPLES"

echo "== compare =="
if (( MONO_BAD != 0 )); then
  echo "FAIL: now() stepped backwards $MONO_BAD time(s) across the wrap window (audit A7)"
  exit 1
fi
if (( SAMPLES < 400 )); then
  echo "FAIL: sampling stalled (samples=$SAMPLES) — the wrap window wedged the program"
  exit 1
fi
echo "PASS: now() stayed monotone across the seeded 2^32 µs wrap window (samples=$SAMPLES) — audit A7 seqlock + wrap inference."
