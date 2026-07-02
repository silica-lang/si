# Phase 0 — on-metal backend scope (nRF52840 / Renode)

> Scope + status document for the on-metal backend. **Status: implemented** — all
> five stages (A–E) and the Layer-3 fault decoder are done; per-stage progress and
> the final status are recorded inline below.
> Companion to [`DESIGN.md`](DESIGN.md) §6.2/§6.4 (backend), §4.2 (registers),
> §5.5 (atomicity), §11 (roadmap). The sim-side reactive-core slice was built
> first; this closed the on-metal half of Phase 0.
>
> **Historical note.** This document captures the *original C-backend* metal bring-up
> (Stages A–E) and describes the timing mechanism *as it was then*. Two things have since
> changed and are **superseded below**: (a) `every` no longer runs on **SysTick** — it is
> lowered onto a hardware **TIMER1** compare channel (P1-4), and `now()`/deadlines onto
> **TIMER2** (P6-6), with SysTick fully retired; and (b) the metal lowering now also has a
> **second backend (LLVM) at parity** with the C path described here (`--emit-llvm`, DESIGN.md
> §6.3). The work also went far beyond Phase 0 — Phase-1 composition/yields/arbitration and the
> full Cluster A–F / P0–P6 feature set. The blow-by-blow record lives in
> [`completion-backlog.md`](completion-backlog.md).

## Context

The compiler today runs the canonical blink+button program (`examples/blink_button.si`)
end-to-end in a deterministic host simulator (`silicac --sim`). SIR is already the
target-neutral contract (§6.1): register access lowers to `SirPlace::Reg{device, offset,
mask, shift, access}` and the priority-ceiling critical section lowers to a `SirStmt::Critical`
node — both deliberately emitted even though the single-threaded sim treats them as no-ops,
precisely so the metal backend has something to consume.

This increment makes the **same** `.si` run as real firmware on an **nRF52840 (Cortex-M4F)**,
observed in **Renode**. It closes the outstanding Phase-0 items:

- validation gate **#1** (no dynamic allocation / exact RAM budget),
- validation gate **#3** (barrier insertion in emitted C),
- success criteria "identical program runs in sim **and** on metal" + "LED blinks".

It closed the on-metal half of Phase 0 (the Layer-3 forced-fault decoder, §5.4, landed
shortly after — see below); Phase 0 is complete.

## Target facts (nRF52840 / PCA10056 DK)

- Cortex-M4F @ 64 MHz; **flash 1 MB @ `0x0000_0000`**, **RAM 256 KB @ `0x2000_0000`**;
  vector table at flash base — no second-stage bootloader (simpler than RP2040).
  **Has BASEPRI** → faithful priority-ceiling masking.
- **GPIO P0 @ `0x5000_0000`** (P1 @ `0x5000_0300`): `OUT 0x504`, `OUTSET 0x508`,
  `OUTCLR 0x50C`, `IN 0x510`, `DIR 0x514`, `DIRSET 0x518`, `PIN_CNF[n] 0x700+4*n`.
  DK: **LED1 = P0.13** (active-low), **Button1 = P0.11** (active-low, pull-up).
- **GPIOTE @ `0x4000_6000`**, `GPIOTE_IRQn = 6` → vector index 22 (offset `0x58`).
- **SysTick** (SCS): `CSR 0xE000_E010`, `RVR 0xE000_E014`, `CVR 0xE000_E018`; exception #15
  (offset `0x3C`). **NVIC** `ISER0 @ 0xE000_E100`.

The nRF GPIO layout differs from the STM32-shaped `std/gpio.si` (it uses `OUT`/`DIR`/
`OUTSET`/`OUTCLR`, not `IDR`/`ODR`) — which is exactly why register layout lives in std-lib
`.si` data, not the compiler core.

## What gets built

### 1. std-lib devices (ordinary `.si`, no core privilege — §2)

- `std/nrf_gpio.si` — `OUT/OUTSET/OUTCLR/IN/DIR/DIRSET/PIN_CNF` with correct access
  qualifiers. `OUTSET`/`OUTCLR` are write-1-to-set/clear → the `w1c`-family lowering already
  modelled. `set` lowers to OUTSET/OUTCLR (atomic, no RMW race); `emits falling` is wired via
  GPIOTE.
- `std/systick.si` — how `every` becomes real (folds in the "timer-device wiring" chunk).
- `std/gpiote.si`, `std/nvic.si` — how `on <pin>.falling` resolves to an IRQ + vector entry
  (§4.1: the compiler follows `needs irq` into the interrupt-controller device and generates
  the vector-table entry).

### 2. SIR → MMIO lowering (gate #3)

`SirPlace::Reg` (Stage B) and `SirExpr::RegLoad` (Phase-1 metal lowering) lower to
volatile masked load/store on fixed-width pointers, with `__DSB()`/`__DMB()` fences around
register-write blocks and before IRQ enable (§4.2/§6.2). No C bitfields; fixed-width types
only.

### 3. A metal target in the C backend

Add `--target {host|metal-nrf52840}` (default `host`, so existing host/sim paths are
untouched). Metal mode emits the **freestanding subset** — no libc, no `nanosleep`:

- MMIO register access (item 2);
- a generated **vector table** (`__attribute__((section(".vectors")))`) from the resolved
  `on`/`every` bindings;
- **`SysTick_Handler` / `GPIOTE_IRQHandler`** that dispatch the corresponding reactions;
- **`SirStmt::Critical` → BASEPRI** raise/restore (the metal lowering of the §5.5 node).

### 4. Generated startup + linker (§6.4), comptime-derived from the board type

- **Linker script** from `board.soc.memory` (flash/RAM origin+size): `.vectors/.text/.rodata/
  .data/.bss` + stack at top of RAM.
- **Reset handler**: copy `.data` flash→RAM, zero `.bss`, run device init in dependency order
  (GPIO `DIR`/`PIN_CNF` for the LED, GPIOTE channel for the button, SysTick reload for the
  period), enable IRQs, enter the WFI scheduler loop.
- **RAM-budget computation (gate #1)**: sum statics + `.bss` + `.data` + worst-case stack and
  emit it; exceeding the region is a build error.

### 5. Renode harness (CI gate)

A generated `.resc` loading the nRF52840 platform + an `LED` on P0.13 and a `Button` on P0.11;
a Robot/script test that runs virtual time, **injects button presses at 1.2 s / 1.8 s**, and
asserts the **same LED toggle sequence** the `--sim` integration test asserts.
Toolchain: `arm-none-eabi-gcc -mcpu=cortex-m4 -mthumb -nostartfiles -T <generated>.ld`.

## Staging (each stage independently testable)

| Stage | Deliverable | Renode checkpoint |
| --- | --- | --- |
| **A** ✅ | `--target` flag; linker-script + vector-table + reset generation; RAM-budget gate; metal `main` runs `sys.start` then idles | firmware links & boots in Renode |
| **B** ✅ | `SirPlace::Reg`→MMIO with barriers; `std/nrf_gpio.si`; init sets `DIR` | LED driven once at boot — observed on the pin |
| **C** ✅ | `every`→SysTick (handler + vector entry + startup config) | LED **blinks** periodically |
| **D** ✅ | `on falling`→GPIOTE+NVIC vector; `Critical`→BASEPRI | full **blink+button**, shared cell, injected presses |
| **E** ✅ | `harness/metal_vs_sim.sh` asserting the sim-identical sequence; README docs | **automated metal gate** |

## Progress

**Stage A — done** (verified in Renode). `silicac --target metal-nrf52840
examples/boot_nrf52840.si -o boot.elf` generates the linker script from
`board.soc.memory`, a vector table + reset/startup (`.data` copy, `.bss` zero,
`sys.start` dispatch, WFI idle), and the freestanding C (no libc). Booting the
ELF in Renode: `value` reads back `0x2A` after `sys.start` (proving startup +
`.data` init + reaction dispatch), CPU idles in WFI. RAM-budget gate (#1) reports
`2052 B of 262144 B`. Covered by `tests/metal_codegen.rs` (hermetic) and
end-to-end with `arm-none-eabi-gcc` + Renode 1.16.1.

**Stage B — done** (verified in Renode). `SirPlace::Reg` lowers to ordered
volatile MMIO with `__DMB()` barriers (gate #3); `std/nrf_gpio.si` is the nRF
GPIO device; the generated startup configures output-pin direction (`DIR`)
before `sys.start`. On `examples/blink_button_nrf52840.si`, `sys.start`'s
`led.set(true)` drives P0.13: Renode's `OUT` (`0x5000_0504`) reads back `0x2000`
after boot (was `0x0`). The *same* program runs under `--sim` (mock registers).
Direction-register selection is a documented heuristic (a writable register
distinct from the data register) to be replaced by per-pin config ops.

**Stage C — done** (verified in Renode). `every` lowers onto the Cortex-M
SysTick (§4.5): `systick_plan` computes a 1 ms base reload from
`board.soc.clocks` (RVR = `core_hz/1000 - 1`; a 24-bit-overflow or non-whole-ms
period is a compile error), and the generated `SysTick_Handler` software-counts
base ticks per `every` reaction. Startup programs SYST_RVR/CVR/CSR and enables
interrupts; the vector table gains the SysTick entry (#15). On
`blink_button_nrf52840.si` the LED toggles in Renode: `OUT` bit 13 tracks the
`lit` cell 1↔0. Timing note: Renode's SysTick rate follows its CPU clock, which
must be pinned to 64 MHz in the Stage-E harness for sim≡metal *timing* (the
*sequence* already matches). SysTick is programmed at its architectural SCS
address (it is part of the Cortex-M core, not a board peripheral).

**Stage D — done** (verified in Renode). `on <pin>.falling` lowers to a GPIOTE
channel (event mode, HiToLo) + an NVIC vector entry (#22 = IRQ 6); the generated
`GPIOTE_IRQHandler` clears the event and dispatches the bound reactions. Input
pins get `PIN_CNF` (connect + pull-up). The `Critical` node lowers to a real
**BASEPRI** raise/restore at the priority ceiling (§5.5): the timer (SysTick) and
button (GPIOTE) are given *distinct* NVIC priorities (button more urgent), so the
shared-`lit` access genuinely masks the racing interrupt. Verified: an isolated
button example toggles the LED per press (`OUT` 0↔0x2000); the full blink+button
runs with SysTick + GPIOTE + BASEPRI coexisting, blinks, responds to injected
presses, and never faults. GPIOTE register details are nRF-specific to this
target (SIR stays neutral); a GPIOTE std-device with full event routing is a
documented refinement.

**Stage E — done.** `harness/metal_vs_sim.sh` is the automated **sim ≡ metal**
gate: it runs `--sim` for the reference LED sequence, compiles the same program
with `--target metal-nrf52840`, runs it in Renode with the NVIC/SysTick clock
pinned to 64 MHz (so the 500 ms period is real-time) while injecting the button
at the `sim` block's times, and asserts the metal LED sequence equals the
simulator's. Result: `sim 1 0 1 0 1 0 1` ≡ `metal 1 0 1 0 1 0 1` — **PASS**. The
hermetic `tests/metal_codegen.rs` covers codegen in CI; this harness is the
end-to-end on-metal complement (needs arm-gcc + Renode, run on demand).

## Status: metal scope complete

All five stages done; the §9.6 "identical program in sim and on metal" criterion
is met and automated. This completed the on-metal half of Phase 0; the Layer-3
forced-fault → decoded-trace decoder (§5.4) landed next (see below), finishing
Phase 0.

### Phase-1 metal lowering (done)

Closed the sim≡metal gap for the Phase-1 keystone (composition + yields) — and has
since gone further (bus IRQ state machine, multi-consumer arbitration), on both the C
and the LLVM backend. Highlights:

- **`SirExpr::RegLoad` → volatile masked MMIO read** — the read counterpart of the
  Stage-B store lowering. A register read (e.g. `button.get()`) now emits
  `((((uint32_t)(*(volatile uint32_t *)<addr>UL)) & <mask>UL) >> <shift>)`, matching
  the simulator's `(reg & field_mask) >> field_shift` exactly (no RMW, so a `w1c`
  status bit is undisturbed). Covered by `reg_load_lowers_to_volatile_masked_read`
  in `tests/metal_codegen.rs`. `SirStmt::DeviceOp` now emits `#error` on metal
  rather than a silent no-op.

- **`SirStmt::BusXfer` → IRQ-driven segment state machine + fault disposition (D2)** —
  a composed-device read (`sensor.read_temp()` → `i2c read_reg`) lowers to a real
  suspend/resume state machine (§5.2), not a busy-wait. The yielding reaction's
  flat body is split at each top-level `BusXfer` into segments held in a static
  frame (`__rf_N`: dispatcher state + retry counter + fault flag + every
  cross-yield temp). Each transaction writes the controller's *declared* registers
  (`CR/SR/SA/RA/DR`, resolved by name; bit conventions documented in
  `std/i2c_controller.si`), **arms the controller's completion IRQ, records the
  owner (`__bus_owner`), and returns** — so the scheduler runs other reactions
  while it is in flight. The generated `__BUS_IRQHandler` re-enters the owner's
  dispatcher at the next segment, which reads the result and continues. The
  trigger entry **coalesces** a re-fire that arrives while still in flight (§5.1).
  The Layer-2 disposition matches the sim's `dispose` across the suspension:
  `retry(max)` re-runs from segment 0 (re-kicks) until exhausted then escalates,
  `safe` masks interrupts + runs `__drive_safe()` then holds, `skip`/`escalate`
  drop the activation. `examples/sensor_i2c.si`, `examples/sensor_spi.si`, and
  `examples/safe_state.si` build and link with `arm-none-eabi-gcc`; covered by
  `bus_xfer_lowers_to_irq_driven_segment_state_machine`,
  `propagated_bus_fault_lowers_to_the_reaction_disposition`,
  `spi_bus_xfer_lowers_to_irq_driven_segment_state_machine`, and
  `safe_disposition_drives_safe_state_on_metal`. A wedged bus never raises the
  IRQ, so the owner stays in flight and the watchdog catches it (§5.6) — now
  matching the simulator's `Hang` exactly.

  *On-hardware interleaving (E1) — done.* `harness/bus_parity.sh` +
  `harness/MockBusController.cs` validate the §5.2 interleaving on nRF52840 in
  Renode: the mock controller implements the std `CR/SR/SA/RA/DR` protocol at
  `0x4000_3000` (Renode does not model the abstract controller) and raises the
  completion IRQ (NVIC #8) after a latency. Running
  `examples/bus_interleave_nrf52840.si`, a higher-priority button reaction runs
  **during** the sensor's bus suspension — sampled mid-window as `hits=1,
  samples=0`, post-window as `hits=1, samples=1`, an ordering impossible under a
  busy-poll. This matches the simulator's trace order exactly, closing the
  Phase-1 metal interleaving gap.

## How the Phase-0 gates close

- **Gate #1 (RAM budget):** Stage A emits the summed static footprint and fails the build if
  it exceeds the RAM region.
- **Gate #2 (deterministic pin muxing):** already closed (duplicate-pad compile error).
- **Gate #3 (barriers):** Stage B emits `__DSB`/`__DMB` around register-write blocks and
  before IRQ enable; an assertion checks their presence in the generated C.
- **Success — sim ≡ metal:** Stage E asserts byte-for-byte the same LED toggle sequence the
  sim test asserts.

## Risks / open calls

1. **Renode GPIO/GPIOTE fidelity** — the highest-leverage unknown. Mitigation: Stage B proves a
   single observed pin write before the IRQ path is built on top.
2. **`every`→SysTick vs a nRF `TIMER`/`RTC`** — SysTick is simplest and architectural; modelled
   as a std device (not a core built-in) so §2 holds. A `TIMER`/`RTC` swap is a later increment.
3. **Toolchain availability** — `arm-none-eabi-gcc` and Renode (with the nRF52840 model) must be
   present in dev/CI; to be confirmed and documented.

## Layer-3 fault decoder (§4.4/§5.4) — done

The final Phase-0 item. A shared **address-ownership map** (`crate::layer3`)
computed from the board — each device's MMIO span + the flash/RAM regions — turns
a faulting address into a language-level diagnosis (*"no device claims this
address"* / *"within device `gpio0` …"*).

- **Simulator (primary):** a `sim` block can `inject fault <addr> at <dur>`; the
  interpreter decodes each against the ownership map and emits a structured
  `Fault` trace record. This satisfies the §11 "forced fault → decoded trace
  record" criterion and is where §7.2 says the decoder lives. Covered by
  `tests/sim_fault_decode.rs` and `examples/fault_nrf52840.si`.
- **Metal:** the backend emits the ownership table (indices, no on-device
  strings — §4.3) + a `HardFault_Handler` (vector #3) that reads SCB BFAR, scans
  the table, and records `{addr, owner, pending}` to fixed RAM for the host to
  render. Covered by a hermetic codegen test; the handler was verified to execute
  and scan the table on the Renode CPU. **Live forced-fault decode is limited by
  Renode**, which tolerates unmapped accesses (no bus fault raised) and exposes
  BFAR read-only — an emulator constraint, not a compiler one; on real silicon the
  precise bus fault populates BFAR.

The **site map** (PC→handler/op/when-state) half of §5.4 — for *"handler X touched
device Y outside its valid when state"* — has since landed (P7-4, PRs #90/#91): the
backend emits a per-call-site PC table and the `HardFault_Handler` decodes the
faulting PC to its handler and `when`-state.

## Phase 0 status

All §11 deliverables and the three validation-matrix gates are met; the §9.6
success criteria — identical program in sim and on metal, LED blinks, button
shares a cell without a manual critical section, and a forced fault shows up as a
decoded trace record — are demonstrated. Remaining refinements (GPIOTE/NVIC as std
devices, multi-port GPIO) are documented inline and are additive, not foreclosed.
(The Layer-3 site map and timer-as-device wiring — `every`→TIMER1, `now()`/deadlines
→TIMER2 — have since landed; see the completion backlog P7-4 / P1-4 / P6-6.)
