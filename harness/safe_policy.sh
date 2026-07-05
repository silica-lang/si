#!/usr/bin/env bash
# §5.6 post-safe-state policy + .noinit fault latch gate (audit 2026-07-04 A6).
#
#   RENODE=/path/to/renode ./harness/safe_policy.sh             # C backend
#   RENODE=/path/to/renode BUILD=llvm ./harness/safe_policy.sh  # LLVM backend
#
# examples/safe_policy_nrf52840.si trips a runtime typestate guard on its first
# 100 ms tick → devices drive safe, the fault latches in .noinit (kind 2).
# Two builds from the same source:
#   hold  (sed-derived): parks in the safe state and KEEPS FEEDING the watchdog
#         — the mock's expiry flag must stay 0 (hold used to be defeated by the
#         watchdog), ticks stays frozen, no reboot (prev_kind = 0), and the
#         armed latch is visible (magic = 0x53414645, kind = 2).
#   reset (as written):  issues SYSRESETREQ; the next boot copies the latch into
#         __fault_prev_* — prev_kind must read 2.
#
# The board's wdt is Renode-mocked (harness/MockWatchdog.cs), as in
# watchdog_reset.sh.  Requires cargo, arm-none-eabi-gcc/nm, Renode (llc for llvm).
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
EX="$REPO/examples/safe_policy_nrf52840.si"
RENODE="${RENODE:-renode}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

if [[ -d "$HOME/arm-gnu-toolchain-15.2/Payload/bin" ]]; then PATH="$HOME/arm-gnu-toolchain-15.2/Payload/bin:$PATH"; fi
if [[ "${BUILD:-c}" == "llvm" ]]; then
  if [[ -d /opt/homebrew/opt/llvm/bin ]]; then PATH="/opt/homebrew/opt/llvm/bin:$PATH"; fi
  for t in llc arm-none-eabi-gcc; do command -v "$t" >/dev/null 2>&1 || { echo "SKIP: '$t' not found"; exit 0; }; done
fi
command -v arm-none-eabi-nm >/dev/null 2>&1 || { echo "SKIP: arm-none-eabi-nm not found"; exit 0; }

# Derive the hold variant from the reset source.
HOLD_SRC="$WORK/hold.si"
sed 's/safe_policy = reset/safe_policy = hold/' "$EX" > "$HOLD_SRC"
grep -q 'safe_policy = hold' "$HOLD_SRC" || { echo "FAIL: could not derive the hold variant"; exit 1; }

addr() { arm-none-eabi-nm "$1" | awk -v s="$2" '$3==s{print "0x"$1}'; }

build() { # $1 = src, $2 = out elf
  if [[ "${BUILD:-c}" == "llvm" ]]; then
    local stem="$WORK/$(basename "$1" .si)"
    (cd "$REPO" && cargo run -q --bin silicac -- --target metal-nrf52840 --emit-llvm "$1" -o "$stem")
    llc "$stem.ll" -filetype=obj -o "$stem.o" || { echo "FAIL: llc"; exit 1; }
    arm-none-eabi-gcc -mcpu=cortex-m4 -mthumb -nostdlib -nostartfiles -T "$stem.ld" "$stem.o" -o "$2" || { echo "FAIL: link"; exit 1; }
  else
    (cd "$REPO" && cargo run -q -- --target metal-nrf52840 "$1" -o "$2")
  fi
}

run_and_read() { # $1 = elf → echoes "wdt_fired ticks prev_kind latch_magic latch_kind"
  local elf="$1"
  local t pk lm lk
  t="$(addr "$elf" ticks)"; pk="$(addr "$elf" __fault_prev_kind)"
  lm="$(addr "$elf" __latch_magic)"; lk="$(addr "$elf" __latch_kind)"
  for v in "$t" "$pk" "$lm" "$lk"; do [[ -n "$v" ]] || { echo "FAIL: missing symbol in $elf" >&2; exit 1; }; done
  local resc="$WORK/run.resc"
  cat > "$resc" <<RESC
i @$REPO/harness/MockWatchdog.cs
mach create "dk"
machine LoadPlatformDescription @platforms/boards/nrf52840dk_nrf52840.repl
sysbus Unregister wdt
machine LoadPlatformDescriptionFromString "mockWdt: Mocks.MockWatchdog @ sysbus 0x40010000"
nvic Frequency 64000000
sysbus LoadELF @$elf
mach set "dk"
emulation RunFor "1.0"
sysbus ReadDoubleWord 0x4001000C
sysbus ReadDoubleWord $t
sysbus ReadDoubleWord $pk
sysbus ReadDoubleWord $lm
sysbus ReadDoubleWord $lk
quit
RESC
  mapfile -t RAW < <(timeout 200 "$RENODE" --console --disable-xwt --plain -e "include @$resc" 2>&1 | tr -d '\r' | grep -E '^0x[0-9A-Fa-f]{8}')
  (( ${#RAW[@]} == 5 )) || { echo "FAIL: expected 5 reads, got ${#RAW[@]}: ${RAW[*]:-<none>}" >&2; exit 1; }
  echo "$(( RAW[0] )) $(( RAW[1] )) $(( RAW[2] )) $(( RAW[3] )) $(( RAW[4] ))"
}

echo "== hold build: guard trips → safe + hold; watchdog stays fed =="
build "$HOLD_SRC" "$WORK/hold.elf"
read -r H_WDT H_TICKS H_PREV H_MAGIC H_KIND <<< "$(run_and_read "$WORK/hold.elf")"
echo "hold:  wdt_fired=$H_WDT ticks=$H_TICKS prev_kind=$H_PREV latch_magic=$(printf 0x%08x "$H_MAGIC") latch_kind=$H_KIND"

echo "== reset build: guard trips → safe + SYSRESETREQ; latch survives the reboot =="
build "$EX" "$WORK/reset.elf"
read -r R_WDT R_TICKS R_PREV R_MAGIC R_KIND <<< "$(run_and_read "$WORK/reset.elf")"
echo "reset: wdt_fired=$R_WDT ticks=$R_TICKS prev_kind=$R_PREV latch_magic=$(printf 0x%08x "$R_MAGIC") latch_kind=$R_KIND"

echo "== compare =="
FAIL=0
(( H_WDT == 0 ))            || { echo "FAIL: hold starved the watchdog (fired=$H_WDT) — hold must mean hold (A6)"; FAIL=1; }
(( H_PREV == 0 ))           || { echo "FAIL: hold rebooted (prev_kind=$H_PREV)"; FAIL=1; }
(( H_MAGIC == 0x53414645 )) || { echo "FAIL: hold latch not armed (magic=$H_MAGIC)"; FAIL=1; }
(( H_KIND == 2 ))           || { echo "FAIL: hold latch kind=$H_KIND (expect 2 = typestate guard)"; FAIL=1; }
(( H_TICKS <= 2 ))          || { echo "FAIL: hold kept running (ticks=$H_TICKS)"; FAIL=1; }
(( R_PREV == 2 ))           || { echo "FAIL: reset policy did not reboot with the latch (prev_kind=$R_PREV, expect 2)"; FAIL=1; }
(( FAIL == 0 )) || exit 1
echo "PASS: hold parks fed (wdt=0, latch armed kind=2, no reboot); reset reboots with the latch (prev_kind=2) — §5.6 policies + .noinit latch work (audit A6)."
