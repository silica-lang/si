#!/usr/bin/env bash
# Typed cross-yield locals gate (audit 2026-07-04 A4): a 64-bit `instant` local
# captured before an `await` must survive the suspension un-truncated.
#
#   RENODE=/path/to/renode ./harness/instant_frame.sh             # C backend
#   RENODE=/path/to/renode BUILD=llvm ./harness/instant_frame.sh  # LLVM backend
#
# Method: examples/instant_across_yield_nrf52840.si measures an await's
# round-trip time (`now() - t0`) every 500 ms and counts plausible results in
# `ok`.  Before A4 the frame temp was uint32_t/i32: once uptime passed 2^32 ns
# (~4.295 s) `t0` truncated, the delta went huge, and `ok` froze (~8).  With
# typed locals `ok` keeps climbing through the wrap: 6 s → ok ≥ 10.
#
# Requires: cargo, arm-none-eabi-gcc/nm, Renode (and llc for BUILD=llvm).
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
EX="$REPO/examples/instant_across_yield_nrf52840.si"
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

ELF="$WORK/instant.elf"
echo "== build (${BUILD:-c} backend) =="
if [[ "${BUILD:-c}" == "llvm" ]]; then
  (cd "$REPO" && cargo run -q --bin silicac -- --target metal-nrf52840 --emit-llvm "$EX" -o "$WORK/instant")
  llc "$WORK/instant.ll" -filetype=obj -o "$WORK/instant.o" || { echo "FAIL: llc"; exit 1; }
  arm-none-eabi-gcc -mcpu=cortex-m4 -mthumb -nostdlib -nostartfiles -T "$WORK/instant.ld" "$WORK/instant.o" -o "$ELF" || { echo "FAIL: link"; exit 1; }
else
  (cd "$REPO" && cargo run -q -- --target metal-nrf52840 "$EX" -o "$ELF")
fi

OK_ADDR="$(addr "$ELF" ok)"
[[ -n "$OK_ADDR" ]] || { echo "FAIL: no `ok` symbol in $ELF"; exit 1; }

echo "== run on metal (Renode, 6.0 s virtual — past the 2^32 ns wrap at ~4.3 s) =="
RESC="$WORK/run.resc"
cat > "$RESC" <<RESC
mach create "dk"
machine LoadPlatformDescription @platforms/boards/nrf52840dk_nrf52840.repl
nvic Frequency 64000000
sysbus LoadELF @$ELF
mach set "dk"
emulation RunFor "6.0"
sysbus ReadDoubleWord $OK_ADDR
quit
RESC
OK="$(timeout 300 "$RENODE" --console --disable-xwt --plain -e "include @$RESC" 2>&1 | tr -d '\r' | grep -E '^0x[0-9A-Fa-f]{8}' | tail -1)"
OK=$(( OK ))
echo "metal: ok=$OK  (expect ≥ 10; a truncating frame temp freezes at ~8)"

echo "== compare =="
if (( OK < 10 )); then
  echo "FAIL: ok=$OK — the instant local truncated across the yield (audit A4)"
  exit 1
fi
echo "PASS: 64-bit instant survived the suspension through the 2^32 ns wrap (ok=$OK) — audit A4."
