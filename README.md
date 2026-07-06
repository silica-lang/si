# Silica

[![docs](https://img.shields.io/badge/docs-mdBook-blue)](https://silica-lang.github.io/si/)
[![llms.txt](https://img.shields.io/badge/llms.txt-ai--ready-brightgreen)](https://silica-lang.github.io/si/llms.txt)

> An experimental, **embedded-native** and **agentic-native** programming language.
> File extension: `.si`. Status: early but substantial — the reactive core, composed
> devices on buses, and the full numeric/fault/typestate surface run in a deterministic
> simulator **and** on the nRF52840, through **two independent backends** (C
> and LLVM) that are held to behavioral `sim ≡ metal` parity in Renode — per-feature gates
> against real peripheral models (nRF52840 TWI, watchdog, GPIOTE, timers), run in CI nightly.
> The `sim ≡ metal` claims are Renode-verified in CI; separately, the
> [physical-flashing path](https://silica-lang.github.io/si/getting-started/hardware.html)
> was brought up on a real nRF52840-DK on 2026-07-06 — blink + button, via probe-rs (a
> one-time manual bring-up of the GPIO/timer/GPIOTE paths, not continuous hardware CI).

Silica is a programming language for microcontrollers. Its semantics are built from hardware
concepts — devices, registers, interrupts, time, resources, and capabilities — rather than the
files/heap/`errno` vocabulary most embedded toolchains inherit from C and UNIX. It also aims to
be straightforward for tools to analyze and edit, AI agents included: there is no hidden state,
the grammar is regular and unambiguous, and code is typed structure rather than text that only
gains meaning after a build. Programs run in a deterministic simulator and on the nRF52840 from
the same source.

The full rationale, type system, execution model, and roadmap live in
**[`docs/DESIGN.md`](docs/DESIGN.md)** — start there. A friendlier, user-facing version is
published at **[silica-lang.github.io/si](https://silica-lang.github.io/si/)** (built from
[`docs/book`](docs/book) with [mdBook](https://rust-lang.github.io/mdBook/)). The docs are
also published in the [llms.txt](https://llmstxt.org/) format for AI agents:
[`llms.txt`](https://silica-lang.github.io/si/llms.txt) (index) and
[`llms-full.txt`](https://silica-lang.github.io/si/llms-full.txt) (the whole site in one file).

## Repository layout

| Path | What it is |
| --- | --- |
| [`docs/DESIGN.md`](docs/DESIGN.md) | The design document / spec. The source of truth. |
| [`crates/silicac`](crates/silicac) | `silicac`, the Rust compiler (lexer → parser → resolver → SIR → consumers). |
| [`crates/silicac/std`](crates/silicac/std) | The standard library: peripheral `device`s authored in `.si` (e.g. `gpio`, `timer`). |
| [`examples`](examples) | Example `.si` programs (host, sim, and nRF52840 metal). |
| [`harness`](harness) | The Renode gate suite — each script asserts a feature matches `sim ≡ metal` against Renode's real nRF52840 peripheral models, for **both** the C and the LLVM backend (`BUILD=llvm`). See [`harness/README.md`](harness/README.md). |

## What works today

The compiler runs the **reactive core, composed devices on buses, and the full
numeric/fault/typestate surface** — every feature in a deterministic host simulator and on
the nRF52840 (verified against Renode's real peripheral models in CI; the [physical-flashing
path](https://silica-lang.github.io/si/getting-started/hardware.html) was confirmed on a real
nRF52840-DK on 2026-07-06 — blink + button via probe-rs), from one source, with the metal
image emitted by **either** of two independent backends.

**The language**
- `program` / `board` / `soc` / `device` (`regs`/`config`/`needs`/`ops`/`emits`), typed pin
  bindings, `cell`, and the `on <event>` / `every <duration>` reactive model.
- **Control & data:** `if`/`else`, bounded `for` (compile-time trip counts), `const` items,
  pure `fn` (inlined, recursion-banned), `match` (over literals *and* over an op's
  `ok`/`fault <code>` result), `atomic { … }`, `poll`/`await <cond> within <d> else fault
  <code>`, scheduler `on overflow coalesce|drop_newest|fault`, `reaction … within <d>`
  deadlines, and per-reaction `priority <n>`.
- **Typed numbers:** explicit `as` casts with implicit-narrowing rejected, saturating/wrapping
  operators (`+| -% …`) with **overflow-trap-by-default**, `fixed<I,F>` fixed-point (mul/div,
  decimal + `3v3` voltage literals), runtime `float`/FPU arithmetic, `instant`/`duration` time
  types with `now()`, and the bounded containers — `ring<T,N>`, `buffer<N>`, `array<T,N>`,
  `pool<T,N>` — all statically RAM-budgeted with defined out-of-range behavior.
- **Devices & state:** `when`-typestate (`states`/`become`, with runtime-precondition lowering
  to a safe-state guard), per-field register access semantics (`rc`/`pop_on_read`, `w1c`,
  multi-field single writes), and compile-time **typed overlays** (`overlay … for board`,
  `set`/`remove`).

**The model**
- **A real device model.** `gpio` is an ordinary std-lib `device`, not a compiler built-in
  ("no privileged built-ins" — DESIGN.md §2); pin ops lower to **target-neutral register
  accesses**.
- **Composed devices on a bus** (§3.5): `i2c` and `spi` controllers carry composed sensors
  (BME280 over I²C with datasheet fixed-point compensation, a BMP280-style sensor over SPI).
  A bus transaction **suspends** the reaction (a real IRQ-driven yields state machine on metal)
  so others run during the wait; **multiple consumers on one bus are priority-arbitrated**
  with a bounded wait queue.
- **Compiler-computed concurrency.** Two reactions sharing one `cell` get a priority-ceiling
  **critical section computed automatically** — no `disable_irq` in source (§5.5); on metal it
  lowers to real BASEPRI masking. Single-owner cells are *proven* section-free.
- **Static safety checks.** Binding two things to one physical pad is a **compile error**
  (§3.3); a **measured** worst-case stack bound (from the toolchain call-graph) and a **flash
  budget** are enforced against the chip's memory — no dynamic allocation, no over-budget image.

**Two backends, held to parity**
- SIR (Silica IR) is the contract (§6.1): the simulator, the **C backend**, and the **LLVM
  backend** are all *consumers* of the same IR.
- **On-metal codegen** (`--target metal-nrf52840`, via C or via `--emit-llvm` → `llc`):
  generated linker script, vector table, reset/startup, ordered MMIO with ARM-conformant
  barriers, `every`→**TIMER1**, `now()`/deadlines→**TIMER2** (1 µs; SysTick retired),
  `on <pin>.falling`→GPIOTE/NVIC, the bus yields state machine, hardware watchdog,
  runtime float on the FPU, and `host_io.print`→ARM semihosting — a freestanding image with
  no libc (§6.2/§6.3/§6.4). Each `harness/*.sh` gate asserts the metal behaviour matches the
  simulator's in Renode, for **both** backends.
- **Layer-3 fault decoding** (§5.4): an address-ownership map (from the board) turns a faulting
  address into a language-level diagnosis (*"no device claims this address"* / *"within device
  `gpio0`"*). A companion **site map** decodes the faulting program counter to the offending
  call site and `when`-state (PC→handler/when-state), so a typestate violation names the site,
  not just the address. A `sim` block can `inject fault`, and both backends emit a
  `HardFault_Handler` that decodes against the same maps.
- **DTS→Silica importer** (§8): the `dts_import` tool (`cargo run --bin dts_import <board.dts>`)
  turns a flat device tree into a `board`/`soc` skeleton — every unmapped node is a diagnosed
  stub, never a silent drop. Its sibling `svd_import` turns CMSIS-SVD register maps into typed
  `device` declarations; the [porting guide](https://silica-lang.github.io/si/tooling/porting.html)
  walks both.

Deferred (not foreclosed — see §10/§11): the `arena` container (its siblings `buffer`/`pool`
shipped), and float comparisons / int↔float conversion / `f64` on the single-precision M4F.

## Build & run

Requires a Rust toolchain (`cargo`).

```sh
# Install `silicac` (and the dts_import/svd_import companion tools) onto your PATH...
cargo install --path crates/silicac --locked

# ...or just build the compiler and use `cargo run --` in place of `silicac`
cargo build

# Run the blink + button program in the deterministic simulator
cargo run -- --sim examples/blink_button.si

# Compile a host program to a native binary via the C backend
cargo run -- examples/hello.si -o /tmp/hello && /tmp/hello

# Build a bare-metal nRF52840 image via the C backend (needs arm-none-eabi-gcc)
cargo run -- --target metal-nrf52840 examples/blink_button_nrf52840.si -o blink.elf

# ...or via the LLVM backend — same metal target, a structurally independent path (needs llc;
# emits blink.ll + blink.ld, see the book's Metal Toolchain page for the assemble/link steps)
cargo run -- --target metal-nrf52840 --emit-llvm examples/blink_button_nrf52840.si -o blink

# Run the test suite
cargo test

# End-to-end "sim ≡ metal" gate (needs arm-none-eabi-gcc + Renode); set BUILD=llvm for the LLVM path
RENODE=/path/to/renode ./harness/metal_vs_sim.sh
RENODE=/path/to/renode BUILD=llvm ./harness/metal_vs_sim.sh
```

`silicac` usage:

```
silicac <input.si> [-o <output>] [--emit-c] [--emit-llvm] [--sim] [--target host|metal-nrf52840] [--cc <compiler>] [--opt <level>] [--std <dir>]
```

The standard-library devices are loaded from `crates/silicac/std` by default; override with
`--std <dir>`.

### Example

```si
use std.nrf52840_dk   // the std-shipped nRF52840-DK board — no board boilerplate

program blink {
  use board nrf52840_dk as dev

  let led    = dev.led_user
  let button = dev.btn_user

  cell lit : bool = false

  every 500ms       { lit = not lit; led.set(lit) }
  on button.falling { lit = not lit; led.set(lit) }   // shares `lit` — critical section auto-computed
}
```

This is [`examples/blink_button_nrf52840.si`](examples/blink_button_nrf52840.si) — it runs
in the simulator and builds into a flashable nRF52840 image from the same source. For the
same program with its board defined *inline* (a fictional STM32-style board, sim-only),
see [`examples/blink_button.si`](examples/blink_button.si).

## Status & scope

Silica is experimental and not production software. The long-term aim — being usable for
personal projects in place of an RTOS like Zephyr — is treated as a design constraint rather
than a near-term deliverable, and is mainly what shapes which features are deferred. See
DESIGN.md §1 (scope) and §11 (roadmap).
