# Silica — Design Document

> An experimental, embedded-native and agentic-native programming language.
> **Name:** Silica (after the silicon substrate). **File extension:** `.si`.
> Status: this document describes the intent and structure of a **working implementation**. The
> `silicac` compiler in this repository realizes the reactive core, composed devices on buses, and
> the full numeric/fault/typestate surface, running in a deterministic simulator and on real
> hardware (nRF52840) through **two independent backends** (C and LLVM) held to `sim ≡ metal` parity
> in Renode. Inline `> Status:` notes throughout record what is built versus what is deliberately
> deferred (§10/§11); the document is versioned alongside the code and evolves with it.

---

## Pre-publish checklist (not yet performed)

These are recorded here as a gate, not done in this draft (they require live network checks and a
publishing decision):

- [ ] Confirm the `silica` GitHub org is free; fall back to `silica-lang`, or the alternates
  `Ingot` / `Etch`.
- [ ] Confirm `silica` on crates.io / PyPI / npm; same fallbacks.
- [ ] Re-confirm `.si` has no live collision in any toolchain a contributor is likely to have on
  `$PATH` (known dead/irrelevant uses only: Autodesk Softimage, a 1997 game asset format).

---

## 1. Goals & scope

Silica has two design goals, which are intended to point the same way rather than trade off:

- **Embedded-native.** Semantics are built from hardware concepts — *devices, registers,
  interrupts, time, resources, capabilities* — rather than from the C-and-UNIX vocabulary
  (files, heap, stdio, errno, flat untyped memory) most embedded toolchains inherit. A
  program's mental model is the *board*, not a stripped-down PC.
- **Agentic-native.** The language aims to be a good target for analysis, editing, and
  debugging by tools — compilers and AI agents alike — not by adding "AI features," but by
  removing the things that make code hard to reason about mechanically: hidden state, ambiguous
  grammar, and untyped text that only becomes meaningful after a build.

The premise is that these are largely the same goal: code a compiler can analyze is also easier
for an agent to edit and a person to read, and embedded work is a reasonable place to test it
because it is already about explicit resources, explicit time, and observable hardware. Both
goals favor the same **three properties**:

1. **Explicitness.** Effects, time, resources, and capabilities are visible *in types*. Nothing
   that matters to correctness is implicit. If a function touches a device, takes time, can fail,
   or needs a capability, its signature says so.
2. **Regularity.** A boring, indexable `subject verb args` grammar — *not* natural language.
   Every construct has one spelling. Entities are named, never positionally referenced. The
   grammar is something you can pattern-match, not parse-by-vibes. (Regularity is a feature for the
   agent and a constraint on the designer: resist "convenient" special cases.)
3. **Structured truth.** The canonical artifact is *validated structure*, not text that happens to
   parse. Edits are structured graph operations over named entities. The same mechanism that
   replaces Devicetree overlays is the mechanism an agent uses to edit code.

In one line: **no hidden *software* state, and nothing about the program's resources, topology, or
effects is statically unknowable.** This is a claim about software, not physics: dynamic hardware
behaviour — input levels, interrupt timing, analog values, clock tolerance, bus faults,
metastability, the environment — is real and is modelled *explicitly* as events, faults, and
bounded waits, never assumed away. What the language removes is *hidden* state (implicit globals,
untyped effects, unknowable resource use), not *uncertainty about the world*. Where the embedded
goal and the agentic goal appear to pull apart, that is taken as a sign the design needs work
rather than a tradeoff to split.

**Scope.** Silica is experimental, not production software. The long-term aim — potentially being
usable for personal projects in place of an RTOS like Zephyr — is not a v1 deliverable but a
**constraint** that design decisions are checked against. Target hardware is **fully open / documented / open-source hardware**, which sidesteps
vendor NDAs and keeps the typed peripheral library tractable.

---

## 2. Guiding principles & tenets

These are the rules the rest of the document must obey. They are load-bearing.

**Scope, not foreclosure.** Deciding *not to build something yet* is fine and expected. Designing
something that *bars a capability permanently* is not. Foreclosure lives in two places only — the
**type system** and the **memory model** — so those two are designed conservatively and reviewed
hardest. The feature list is allowed to be short; the type system is not allowed to be a dead end.
Section 10 audits the deferred list against this rule.

**No privileged built-ins.** `gpio`, `uart`, the interrupt controller, the system timer — these
are ordinary `device` types from the standard library, privileged in no way. The compiler *core*
knows only a small fixed vocabulary: `regs`, `ops`, `when`, `on`, `every`, and the type system. A
user-defined exotic peripheral is identical in status to a "built-in." There is no two-tier system
where blessed code can do what user code cannot. (This is what makes the long tail of weird
hardware expressible at all — see §3.5 and §4.1.)

**Bounded allocation, not absent allocation.** Silica has no free-for-all `malloc`. It *does* have
statically-sized pools and arenas the compiler can reason about. "A buffer pool exists" is allowed
and encouraged; "an unbounded heap exists" is not. This single tenet is what keeps networking and
filesystems structurally on the table (both need buffers) while preserving static analyzability
(total RAM use is a compile-time sum). See §5.3.

**Port the facts, not the framework.** Decades of hardware knowledge — base addresses, IRQ
numbers, clock trees — live in Zephyr's Devicetree corpus. Silica *harvests the facts* via a
mechanical transpiler (§8) but **does not** port the framework (the driver model, init levels,
Kconfig conditional compilation, function-pointer dispatch). The framework re-imports the C/UNIX
mental model and would quietly rewrite Silica into a skin over Zephyr. Drivers are designed from
**datasheets**, the real source of truth for `regs`/`ops`.

**Structured truth over text.** The source-of-record is a typed graph of named entities. Text is a
serialization. Overlays, patches, and agent edits are validated transforms on the graph, not text
merges (§3.6, §7.3).

**One mechanism where two goals meet.** Wherever the "declarative hardware" goal and the "agentic
edit" goal both apply (notably overlays), there is exactly **one** mechanism, not two. Collapsing
them is a design win, not a coincidence to be tolerated.

---

## 3. Lexical & syntactic design

### 3.1 Design constraints on the grammar

The grammar is **regular and indexable**: `subject verb args`, one spelling per construct, every
entity named, no positional/anonymous references (the Devicetree `<&phandle 0 2>` cell-array
pattern is explicitly banned — see §3.5). The banned thing is anonymous reference to *named
entities* (the phandle-by-position pattern); **typed scalar arguments are not banned** — `gpio_a.pin(5)`
passes a pad index, and `pll(hse, mul = 84, div = 8)` passes one named entity plus named scalars.
The rule is "you never refer to a *thing* by its position in an array," not "functions take no
arguments." Whitespace is not significant beyond token separation;
blocks are brace-delimited. There is **no preprocessor** and **no textual include-order
semantics** — a hard rule, because it is also what keeps content-addressed storage un-foreclosed
(§9.5).

A sketch in EBNF-ish form (illustrative, not final):

```ebnf
module      = { item } ;
item        = interface | device | board | program | overlay | const | comptime_fn ;

device      = "device" ident [ "implements" ident { "," ident } ] "{"
                [ regs_sec ] [ config_sec ] [ needs_sec ] ops_sec [ states_sec ] [ safe_sec ]
              "}" ;
regs_sec    = "regs" "{" { reg_decl } "}" ;
reg_decl    = ident ":" reg_type "at" int_lit "{" { field_decl } "}" ;
field_decl  = ident ":" ( "bit" "[" int "]" | "field" "[" int ":" int "]" )
                [ "=" ident ] [ "as" enum_ref ] ;

ops_sec     = "ops" "{" { op_decl | emit_decl } "}" ;
op_decl     = "op" ident "(" [ params ] ")" [ "when" state_expr ]
                "->" return_type [ "yields" ] block ;
emit_decl   = "emits" ident ":" "event" [ "when" cond ] ;

return_type = type | type "or" "fault" ;

program     = "program" ident "{" { use_decl | let_decl | state_decl | reaction } "}" ;
reaction    = ( "on" event_ref | "every" duration_lit ) [ "within" duration_lit ]
                [ fault_disp ] block ;
fault_disp  = "on" "fault" disposition ;

overlay     = "overlay" ident "for" path "{" { edit } "}" ;
edit        = "set" path "=" expr
            | "extend" path block
            | "remove" path ;
```

The rest of this section shows real `.si` against this grammar. The same grammar is used
throughout the document; every snippet is meant to parse under it.

> **The expressiveness floor (audit 2026-07-04, cluster B).** The audit's top language finding:
> `match` (with a mandatory `_` arm) was the ONLY conditional — no `if`, loops, functions, or
> constants, leaving real driver bodies unwritable.  Shipping incrementally: **B1 `if` / `else if`
> / `else` is implemented** (statement form; no wildcard required; the condition is §4.3/§4.5
> checked; the A1 typestate branch-meet applies across arms, and a missing `else` contributes the
> fall-through path to the intersection).  **B2 `for <var> in <start>..[=]<end>` is
> implemented**: both bounds are compile-time constants (trip count static — WCET = count ×
> body, stack unaffected, ≤ 65536 trips), the induction variable is body-scoped fresh storage,
> the body may not suspend, and a `become` in a ≥1-trip body counts as unconditional (a
> zero-trip body's facts are discarded).  **B3 `const` items are implemented** (§4.7):
> top-level named compile-time constants — int / bool / duration / fixed-point decimal —
> folded at resolve time in declaration order (consts may reference earlier consts), usable in
> expressions, `for` bounds, and config/`where` environments, with duplicate/hazard/range
> diagnostics; a decimal const scales at its use site exactly like the literal.  The std
> `bme280` now names its I²C address, register, and calibration constants (the audit's
> flagship magic-number complaint).  **B4 pure `fn` is implemented** (§4.7): top-level
> `fn name(p: type, …) [-> type] { … }` — parameters + constants only (cells/registers/devices
> are not in scope: purity by construction, plus `become`/`await` rejected at declaration),
> inlined at each call site (WCET/stack analyzability unchanged; the D4 follow-up may cache),
> early `return` short-circuits via a per-call flag, recursion banned (SIL-005), callable from
> reactions AND device op bodies (the `compensate()` shape).  **B5 `array<T, N>` is
> implemented** (§5.3): fixed-size element-typed storage with bounds-guarded buffer-style
> `get`/`set`/`len` (OOB = defined 0/no-op pending the D6 container sweep), 1–8-byte elements
> (u64/instant math works), statically RAM-budgeted, in the A13 concurrency graph, on all three
> consumers.  **B6 block bus transfer is implemented** (§3.5/SIL-003): `buffer`-typed op
> parameters pass BY REFERENCE through composition, and the std i2c interface/controller gain
> `read_block(addr, reg, rx: buffer, n)` — ONE suspension moves the whole frame (the kick
> programs the controller's new `CNT` register; the resume drains the FIFO, capacity-clamped;
> the Renode mock serves the same deterministic byte pattern as the sim).  Full-duplex
> `transfer(tx, rx)` naming arrives with the real controller bodies (P8-C3).
> **Cluster B complete**: `if`/`for`/`const`/`fn`/arrays/block-transfer — the audit's
> expressiveness floor is closed.
>
> **C3 — the real controller (the honesty keystone) is implemented**: `std/nrf_twi.si` is an
> nRF52840 TWI master whose op bodies are WRITTEN IN SILICA — plain register writes kick the
> transaction and an `await` on the event register is the suspension; no name-convention
> lowering, no mock.  `harness/real_twim.sh` validates it on BOTH backends against Renode's
> real `NRF52840_I2C` model wired to a real `Sensors.BMP180` (chip-ID `0x55` read back).
> The abstract `i2c_controller` (+ MockBusController) remains the sim-modelled bus and the
> arbitration/fault-match substrate; migrating those onto in-language bodies and retiring the
> name-convention path is tracked as C3b/C7.
>
> **C4 — the real watchdog is implemented**: `std/nrf_wdt.si` declares the actual nRF52840 WDT
> (CRV in 32768 Hz ticks / RREN / TASKS_START / RR0 with the 0x6E524635 reload key); the
> backends derive the feed/start protocol from the register names (nRF vs the abstract
> CR/RLR/KR — both supported).  `harness/real_wdt.sh` proves the §5.6 contract against
> Renode's own `Timers.NRF52840_Watchdog` on both backends — a wedged bus stops the idle
> feeds and the REAL watchdog resets the machine (canary-seeded detection); MockWatchdog is
> retired from this path.
>
> **C6 — the shared metal plan is implemented**: the metal DECISIONS — IRQ set + NVIC priority
> bytes (`backend::irq_plan`), the BASEPRI byte mapping, the TIMER2-tick condition
> (`module_needs_tick`), segment splitting (`split_segments`), and the C4 watchdog protocol —
> live once in `backend/mod.rs`; the two printers stay independent but consume the same data.
> `tests/metal_plan.rs` extracts the actual IPR bytes from BOTH emissions and asserts they match
> the plan.  Building this surfaced a live H3-class divergence: the LLVM tick condition was
> missing the `within`-deadline term (a deadline-only program got no TIMER2 tick on the LLVM
> backend) — fixed by the shared condition and pinned by a test.
> `examples/pure_fn.si`, `examples/arrays.si`, `examples/bus_block_nrf52840.si` + tests.
> `examples/if_else.si`, `examples/for_loop.si`, `examples/const_items.si` + matching tests.

> **Front-end robustness (audit 2026-07-04 A9).** The lexer and parser are panic-clean on
> adversarial source: literal scaling (durations, sizes, frequencies, fixed-point fractions) is
> checked arithmetic with diagnostics instead of multiply/pow overflow panics; expression
> recursion is bounded (256 levels — a 50k-deep `((((…` is a clean error, not a stack overflow);
> "unexpected EOF" errors anchor at the end of the file rather than 1:1.  Regressions live in
> `tests/adversarial.rs`; a `cargo fuzz` target (`fuzz/fuzz_targets/frontend.rs`) drives the
> whole lex→parse→resolve pipeline for continuous fuzzing.  **CI (audit C1):** every push/PR
> runs the full hermetic `cargo test` suite plus a host-simulator smoke over representative
> examples (`.github/workflows/test.yml`); the Renode sim≡metal smoke gates (both backends) run
> nightly and on demand (`renode-smoke.yml`) — the per-feature Renode gates remain the per-PR
> hard gate run locally by the development loop.  **Hardware-facing literals are
> range-checked (audit A10):** register bit/field indices (≤ 63), pin indices (bounded by the
> port's data-register width — `pin(261)` used to silently poke bit 5 via `as u8`), IRQ lines
> (≤ 495), `alt_fn` (≤ 15), and `fixed<I,F>` shapes (I+F in 1..=64) are spanned diagnostics
> when out of range, never silent truncations.
>
> **Signed correctness (audit 2026-07-04 A11).** Unary minus exists (`cell t : s32 = -5`; a
> literal folds to two's complement at the context width, a runtime `-x` lowers to `0 - x` so
> `-INT_MIN` traps by default), negative literals check the signed lower bound (`-200` does not
> fit an `s8`; `-5` is rejected unsigned), negating a declared-unsigned value is an error, and
> ordered comparisons on signed operands lower to a width/signedness-carrying `SirExpr::Cmp` so
> all three consumers compare identically — previously `t < 0` on an `s32` was TRUE on C-metal
> and FALSE on the sim (raw) and LLVM (`icmp ult`), a silent three-way divergence.  The sim also
> sign-extends casts to signed targets.  Gate: `harness/signed_cmp.sh` (C and `BUILD=llvm`).
>
> **Duplicate definitions are diagnostics (audit 2026-07-04 A12).** Program-level names (cells,
> `let`s, `use` aliases — one namespace), top-level `device`/`interface`/`board` definitions,
> per-device op and state names, and board instance names all reject duplicates with spanned
> errors.  They previously last-won silently — worse, a duplicate cell's arithmetic was checked
> at the FIRST declaration's width while the second's binding was used, so a duplicate
> `cell x : u8` never trapped (defeating SIL-004).  The check surfaced two real alias/cell
> collisions in the existing test corpus.
>
> **Register files in the concurrency graph (audit 2026-07-04 A13).** The §5.5 ceiling analysis
> treated *cells* as the only shared state; a read-modify-write register store raced any other
> store to the same file unprotected — two reactions driving different pins of one GPIO `OUT`
> register (the canonical blink+button shape, minus the shared cell) could lose a pin write,
> invisibly to the serialized sim.  Each device instance's register file is now an implicit
> shared resource: stored to by ≥ 2 reactions with at least one RMW ⇒ every storing statement
> wraps in a priority-ceiling critical at the storers' max priority; single-owner ports stay
> proven section-free, and `atomic {}` blocks take the register ceiling too.  (The generated
> runtime typestate cell was already an ordinary `is_cell` var — now verified in-graph by test.)
>
> **NVIC/priority hardening (audit 2026-07-04 A14).** The single shared GPIOTE line takes ONE
> IPR write at its most urgent contender (the per-event write was last-write-wins — declaring a
> high-priority button after a low-priority one would silently demote the whole line once user
> priorities exist); §5.5 criticals raise via `BASEPRI_MAX` (conditional — a nested critical
> with a looser ceiling can never lower the active mask mid-section); the BASEPRI byte encoding
> is clamped and the resolver caps application priorities at 6 levels (0..=5; `0xE0` stays the
> TIMER2 tick's) so ceilings can never alias by u8 overflow.
>
> **Backend hygiene (audit 2026-07-04 A15).** LLVM's ISR-shared scheduler state (`@__rf_*`,
> `@__bus_owner`/`@__bus_waiting_*`, `@__deadline_*`) is `volatile` at all 41 access sites — it
> was safe only while the IR went straight to `llc`; any `opt` pass could legally cache it.
> Yielding frames' temp names are evicted from the var map after emission (a later reaction
> reusing the same local name used to produce invalid IR).  Hazardous identifiers (C keywords,
> `main`/handler symbols, the reserved `__` prefix) are rejected at declaration instead of being
> pasted verbatim into C/IR.  The host C target declares reaction locals and includes `<stdio.h>`
> under the same gate as the helper that needs it — host images now compile with plain `cc`.

### 3.2 A leaf device: `uart`

A *leaf* device is backed directly by memory-mapped registers. It declares four sections —
`regs` (the memory-mapped truth), `config` (typed fields + constraints), `needs` (typed wiring to
other devices), and `ops` (capabilities = verbs, guarded by `when` state) — plus an optional state
set and a `safe_state`.

```si-sketch
// (design sketch: `enum` config values, `where … in` ranges, `comptime`, and
// `pin_group` are not yet implemented — see §12 status.  The regs/ops/typestate
// shape IS the implemented device grammar.)
device uart implements byte_sink, byte_source {
  regs {
    SR  : reg32 at 0x00 access ro { txe: bit[7], rxne: bit[5], busy: bit[3] }   // status: read-only
    DR  : reg32 at 0x04 access rw side_effect pop_on_read { data: field[7:0] }  // read consumes a byte (§4.2)
    BRR : reg32 at 0x08 access rw { div: field[15:0] }
    CR1 : reg32 at 0x0C access rw { enable: bit[13], rxneie: bit[5], txeie: bit[7] }
  }

  config {
    baud   : u32 where baud in 1_200 ..= 4_000_000
    parity : enum { none, even, odd } = none
    bits   : enum { seven, eight, nine } = eight
  }

  needs {
    clock : clock_source                 // typed reference, not a phandle
    irq   : irq_line
    pins  : pin_group                    // typed pad mux (§3.3 pinctrl); one owner per physical pad
  }

  states { off, ready }
  safe_state = off

  ops {
    op enable() when off -> () {
      BRR.div  = comptime clock.hz / baud      // baud-rate divisor lives in BRR; computed at compile time (§4.7)
      CR1{ enable = 1, rxneie = 1 }            // single read-modify-write, volatile + ordered
      become ready                              // state transition
    }

    op write(b: u8) when ready -> () or fault {
      poll SR.txe == 1 within 2ms else fault timeout    // bounded busy-wait; does NOT yield (§5.2)
      DR.data = b
    }

    emits rx_ready : event when SR.rxne and CR1.rxneie   // RXNE pending AND its IRQ enabled; wired to `irq` (§4.1)
  }
}
```

Notes that matter:

- **Register access is always volatile and correctly ordered automatically.** `CR1{ enable = 1,
  rxneie = 1 }` is one read-modify-write; `DR.data = b` is one volatile store. The programmer never
  writes `volatile` or memory barriers — those are properties of the *register type*, not of the
  access site (§4.2).
- **Two bounded-wait spellings, one visible distinction.** `poll <cond> within <d> else fault` is a
  bounded *busy-wait* that does **not** yield the scheduler (used here because `TXE` clears in
  sub-microseconds). Its sibling `await <cond> within <d>` *suspends*, and **any op that can reach an
  `await` must be marked `yields`** (§5.2). That is why `write` is not `yields` but `read_temp` (§3.5)
  is — busy-wait vs. suspend is a type-level choice, never hidden.

  > **Status (implemented).** `await <cond> within <d> else fault <code>` parses with the same shape
  > as `poll` and lowers to `SirStmt::Await`. **Resume model (the chosen default):** on reaching the
  > `await` the handler *yields* to the scheduler; the condition is re-checked on a cadence (a
  > fraction of the budget) until it holds — resume the handler — or the `within` budget elapses —
  > raise `fault` to the reaction's Layer-2 disposition. In the sim this is a true suspension via the
  > event queue (an `AwaitRecheck` is a peer of the bus `Resume`), so other reactions run meanwhile
  > and a *different* reaction can make the condition true (modelled + tested). An `await` is a *poll*
  > of its condition, so it is exempt from the §5.5 auto-critical and is rejected inside an `atomic`
  > (a critical cannot span a suspension). **Metal:** currently lowered as a bounded re-check loop
  > (`wfi` between checks) that respects `within` — the condition can be set by an ISR between checks;
  > a full D2-style suspend/resume of the handler *frame* across the await is the noted follow-up.
- `op write(...) -> () or fault` is **fallible**: the caller must discharge the fault path or it is
  a compile error (§4.4).
- `become ready` is the only way to change `when`-state; states are explicit and finite, which is
  what makes the Layer-3 fault decoder possible (§5.4).
- `implements byte_sink, byte_source` declares the *interfaces* this device provides — the basis of
  composition (§3.5, §4.1).

### 3.3 An instance / board declaration

A **board** is a typed value describing a concrete SoC + wiring: its memory map, clock tree, and
peripheral instances. This is the typed replacement for a Devicetree board file — *types in the
language*, named references instead of phandles, grammar-level relations instead of cell arrays,
typed literals instead of preprocessor macros.

```si
board nucleo_f401re {
  soc stm32f401re {
    memory {
      flash : region at 0x0800_0000 size 512K
      sram  : region at 0x2000_0000 size 96K
    }
    clocks {
      hse  : clock_source = 8MHz
      sysclk : clock_source = pll(hse, mul = 84, div = 8)   // 84MHz, computed
    }
    irqs { usart2_irq : irq_line = 38 }
  }

  // GPIO ports are ordinary device instances too — no privileged built-ins (§2)
  gpio_a : gpio at 0x4002_0000 { needs { clock = soc.sysclk } }
  gpio_c : gpio at 0x4002_0800 { needs { clock = soc.sysclk } }

  // Pad multiplexing is a typed, checked resource: every physical pad has exactly one owner.
  // Assigning the same pad twice, or an alt-function the pad cannot provide, is a compile error.
  pinctrl {
    usart2_pins : pinmux {
      tx = gpio_a.pin(2) as alt_fn(7) drive push_pull speed high
      rx = gpio_a.pin(3) as alt_fn(7) pulling up
    }
  }

  // peripheral instances are typed, checked against all four device sections
  usart2 : uart at 0x4000_4400 {           // 0x4000_4400 is USART2 on this SoC — instance named for the part
    config { baud = 115_200 }
    needs  { clock = soc.sysclk, irq = soc.usart2_irq, pins = pinctrl.usart2_pins }
  }

  led_user  : gpio.pin = gpio_a.pin(5)  as output
  btn_user  : gpio.pin = gpio_c.pin(13) as input pulling up

  // The hardware watchdog is a first-class device the scheduler feeds automatically (§5.6).
  watchdog : wdt at 0x4000_2C00 { config { timeout = 100ms } }
}
```

Typed literals (`512K`, `8MHz`, `115_200`, `3v3`, `level-high`) carry units and are checked at
their use sites (§4.6). `pll(hse, mul = 84, div = 8)` is evaluated at compile time and produces a
`clock_source` whose `.hz` is known statically — which is what makes `clock.hz / baud` in the uart
`enable` op a constant.

> **Decision (audit D6):** voltage forms (`3v3`, `1v8`) are UNIT-ANNOTATED fixed-point decimals
> — readable sugar, not a checked dimension.  Rationale: the places a voltage matters (pin
> bindings, supply rails) are structural board declarations the type system already scopes;
> a full dimensional-analysis layer would buy little for its complexity.  Revisit only if a
> real mis-wiring class shows up that structure does not catch.

### 3.4 A reactive program: blink + button

`on <event>` and `every <duration>` are the **entire** concurrency model. No task-create, no
semaphores, no manual RTOS plumbing.

```si
program blink {
  use board nucleo_f401re as nucleo

  let led    = nucleo.led_user
  let button = nucleo.btn_user

  cell lit : bool = false           // shared state, see §5.5 for atomicity

  every 500ms {
    lit = not lit
    led.set(lit)
  }

  on button.falling {
    lit = not lit          // keep the shared cell consistent — both reactions now touch `lit`
    led.set(lit)
  }
}
```

`cell` marks state that more than one reaction may touch. The compiler computes the critical
section automatically from the static handler↔cell graph (§5.5); there is no `disable_irq` in user
code. `every 500ms` is a *primitive temporal trigger*; the compiler implements it by allocating a
timer/compare channel from the board's timer devices — the timer is an ordinary `device`, not a
privileged built-in (§4.1).

### 3.5 A composed device on a bus (the keystone)

The keystone of the whole design: a `device` can declare it is **implemented in terms of another
device** (a bus) and express its `ops` as **transactions on that bus**, not raw MMIO. A device's
ops are defined over a *substrate* that is **either a register file (leaf) or another device's op
surface (composed)**. The recursion bottoms out at a leaf whose ops touch MMIO.

Buses are **interfaces** — a named set of ops with semantics — that concrete controllers
*provide* and downstream devices `needs`:

```si-sketch
// (design sketch: `type` aliases, `u7`, and full-duplex `transfer(tx, rx)` are
// not yet implemented.  The shipped std interface (std/i2c.si) has
// read_reg/write_reg and the B6 block primitive `read_block(addr, reg,
// rx: buffer, n)` — one suspension per frame; full-duplex `transfer` lands
// with the real controller bodies, P8-C3.)
interface i2c {
  type address = u7
  // Block transfer is the primitive: ONE yield wraps an entire DMA/FIFO transaction (SIL-003).
  op transfer(addr: address, tx: buffer, rx: buffer)   -> () or fault yields
  // The per-register ops are thin conveniences expressed over `transfer`.
  op write_reg(addr: address, reg: u8, val: u8)        -> () or fault yields
  op read_reg (addr: address, reg: u8)                 -> u8 or fault yields
  op read_reg24(addr: address, reg: u8)                -> u24 or fault yields
}

**Block transfer is the primitive; per-register ops are sugar (Gemini SIL-003).** If every byte
crossed the bus through its own `yields` op, a multi-byte read would lower to a deep async state
machine that suspends per byte — large frames (§5.3) and heavy scheduler churn. So the wire-level
primitive is a whole-transaction `transfer(tx, rx)` that **suspends once** and can wrap a hardware
FIFO loop or a DMA channel underneath; `read_reg`/`write_reg` are thin, readable conveniences
expressed over it. The composed-device examples below keep the per-register spelling for clarity, but
a driver that moves a block (a display frame, a sensor burst) reaches for `transfer` and pays one
suspension, not N.
```

A concrete I²C controller is a *leaf* device that `implements i2c` (its ops bottom out in MMIO).
A sensor is a *composed* device that `needs` something providing `i2c` — it has **no `regs`** (the
`REG_*` names below are the sensor's *remote* register addresses passed as `reg` arguments over the
bus, **not** local MMIO; `ctrl_bits()`/`compensate()` are pure `comptime`/fixed-point helpers, §4.7):

```si-sketch
// (design sketch: interface-scoped types (`i2c.address`), needs-defaults, and
// `oversample in 1..=16` constraints are not yet implemented.  The shipped
// std/bme280.si is the compilable version: named consts (B3), fixed-point
// compensation, `?` fault propagation.)
device bme280 implements sensor {
  needs {
    bus  : i2c
    addr : i2c.address = 0x76
  }

  config {
    mode       : enum { sleep, forced, normal } = normal
    oversample : u8 where oversample in 1 ..= 16 = 1
  }

  states { uninit, ready, sleep }    // `sleep` is the device typestate, distinct from the `mode` config field
  safe_state = sleep                 // (sketch: a composed device's safe op must run over a
                                     //  possibly-wedged bus — bounded safe ops for composed
                                     //  devices are an open §5.6/D05 refinement; today the
                                     //  fault path drives LEAF devices' safe registers)

  ops {
    op init() when uninit -> () or fault {
      bus.write_reg(addr, REG_CTRL_MEAS, ctrl_bits())?   // `?` = propagate fault to handler
      become ready
    }

    op read_temp() when ready -> fixed<16,16> or fault yields {
      let raw = bus.read_reg24(addr, REG_TEMP)?          // a yielding bus transaction
      return compensate(raw)                              // pure fixed-point math (§4.3)
    }
  }
}
```

This one mechanism does an enormous amount of work, and is why it is designed first:

- **It unifies leaf and composed devices.** The *consumer* of an op never knows or cares whether
  the substrate is MMIO or another device. `sensor.read_temp()` and `uart.write(b)` are called
  identically.
- **It is the same shape as SD-over-SPI, NIC-over-anything, flash-over-QSPI** — i.e. the filesystem
  and networking deferrals (§10) are *instances* of this pattern, not new mechanisms.
- **It forces the concurrency decision.** A bus transaction takes real time. The op is marked
  `yields` (§5.2): the handler suspends and the scheduler runs other ready work until the
  transaction completes. Composition is what makes strict run-to-completion untenable and
  run-to-completion-*between-yields* necessary.
- **It honours "no privileged built-ins."** `i2c` is a std-lib interface; the controller and the
  sensor are equal citizens.

> **Caveat (flagged honestly): "compiles directly to MMIO" is precisely true only for leaf
> devices.** A composed op compiles to *bus transactions*, which themselves compile down through
> the controller's leaf ops to MMIO. There is **no C HAL anywhere** — it is Silica ops all the way
> down — but the reader should not expect `bme280.read_temp()` to MMIO into the sensor directly. It
> can't; the sensor has no memory map on this core. See §6.6.

**A bus is a shared resource, so composition implies an arbitration model (D06).** When two composed
devices (`bme280`, a second sensor) `needs` the same `i2c` controller, the controller is contended,
and the design makes that explicit rather than hoping handlers never overlap:

- **Transactions are exclusive.** A bus transaction (start→…→stop) is an indivisible unit; the
  controller serves one at a time. A second reaction's transaction does not interleave at the wire.
- **Waiting is bounded and queued.** A reaction needing a busy bus *yields* (§5.2) onto a
  **statically-bounded** per-bus queue; full queue ⇒ the declared overflow policy (§5.1, D02), not
  unbounded waiting.
- **Arbitration is deterministic.** Order of service is by reaction priority with a stable tie-break
  — same as the scheduler — so contention does not introduce nondeterminism.
- **Per-device speed/mode is type-checked.** Each device's required bus speed/mode is part of the
  interface's semantic contract (§4.1, D18); incompatible co-tenants on one bus are a compile error.
- **Bus faults and recovery are explicit.** Arbitration-lost, stuck-SDA/clock-stretch timeout, and
  the recovery sequence are declared fault codes (§4.4, D14) and a defined recovery op, not silent
  retries.

This is still the *same* keystone — a controller is just a device whose op surface several consumers
share — but the resource discipline is named, because "two drivers, one bus" is where naïve
composition models break in practice (§12).

### 3.6 A typed overlay / patch

Overlays are **typed structured edits** (`set`, `extend`, `remove`) over named entities — *not*
text or fragment merges. This is simultaneously the Devicetree-overlay replacement **and** the
agentic graph-edit surface. The two goals collapse into one mechanism.

```si-sketch
// (design sketch: `extend` is parsed but deliberately rejected — only
// `set`/`remove` are implemented; see the §3.6 status note.)
overlay tune_uart for board.nucleo_f401re {
  set    usart2.config.baud = 9_600
  extend usart2.needs { dma_tx = soc.dma1.stream6 }
  remove led_user
}
```

Every edit is **type-checked against the target's schema**: `set usart2.config.baud = 9_600` checks
that `baud` is a `config` field and that `9_600` satisfies its `where` constraint; `extend
usart2.needs { dma_tx = ... }` checks that `dma_tx` is a declared (or extendable) need with a
matching type; `remove led_user` checks the entity exists and that nothing still references it. A
malformed overlay fails to compile, the same way malformed code does — there is no "the merge
applied but the result is nonsense" failure mode that text-based Devicetree overlays have.

Because edits address **named paths** and never textual positions, an agent can emit them
deterministically, and they are the natural unit for a future content-addressed store (§9.5).

> **Status (implemented — compile-time `set`/`remove`).** `overlay <name> for board.<b> { … }` is
> parsed (`Item::Overlay`) and applied to the target board *before* it is built, so the existing §4.1
> config `where`-check validates the patched value. `set <inst>.config.<field> = <value>` checks the
> instance and config field exist and overrides the value (an out-of-range value fails its `where`
> constraint); `remove <name>` deletes an instance/pin binding and errors if it doesn't exist; an
> overlay targeting an unknown board is rejected. **Remaining:** `extend <inst>.needs { … }` is
> parsed-rejected (a noted follow-up), the `remove` dangling-reference check (nothing still uses it)
> is not yet enforced, and the agent overlay-edit *API* stays out of scope (Phase 2).

---

## 4. Type system

The type system is one of the two places foreclosure can happen, so it is designed to be
expressive at the *boundaries* (devices, faults, capabilities, time) even where v1 leaves the
interior simple.

### 4.1 Devices, interfaces, and capabilities

A `device` type is an **interface-with-behavior over a register-backed (or device-backed)
resource** — *not* a Devicetree node with a schema. Its four sections each contribute to checking:

- `regs` — the memory-mapped layout (leaf devices only). Types here are register/bit-field types
  (§4.2).
- `config` — typed fields with `where` constraints, checked at instantiation.
- `needs` — typed *relations* to other devices: `clock`, `reset`, `power_domain`, `irq`, a `bus`, a
  `dma` channel. These replace phandles. A `needs` is satisfied by a named reference whose type
  matches. **Clock/reset/power are first-class relations, not a flat `clock_source` scalar** (§4.5,
  D17): a peripheral commonly needs its clock *enabled*, its reset *deasserted*, and its power domain
  *up* before any op is legal — so these are devices/relations the compiler can order in generated
  startup (§6.4), not assumed-on globals. v1 *freezes the clock tree after init*; typed dynamic
  frequency changes are deferred-not-foreclosed (§10).
- `ops` — verbs, each optionally guarded by `when <state>` and typed for fallibility (§4.4),
  latency (`yields`, §5.2), and capability.

**`when`-state is static where provable, runtime-checked otherwise (D07).** When the compiler can
prove from straight-line control flow that a device is in the required state at a call site (e.g. a
`become ready` dominates the call), the `when` guard is a **static typestate** check with zero
runtime cost. Where the state cannot be statically established — across an event boundary, after a
`yields`, or through a dynamic reference — the guard lowers to a **runtime precondition** whose
violation is a Layer-3 fault (§5.4), not undefined behaviour. The design goal is to maximise the
statically-proven fraction; the runtime check is the sound fallback, never silently skipped.

> **Status (implemented — static half).** Devices declare `states { … }`; an op may be guarded
> `when <state>` and transitions with `become <state>`. The resolver tracks each device's provable
> state through a reaction's straight-line flow: a `when S` op call when a dominating `become S` has
> not run is a compile error; a `when`/`become` naming an undeclared state is rejected at the device
> (including a `become` nested in a `match` arm or `atomic` block).
> **Conditional flow is a meet (audit 2026-07-04 A1).** A `become` under a `match` is *conditional*:
> each arm's typestate facts are computed from the pre-match snapshot, and the post-match state is
> their **intersection** — only what *every* arm establishes survives as proven. A merely-conditional
> init therefore does not certify a later `when` call; it lowers the runtime guard below instead
> (the state is still *establishable*, so it is not a hard error). A `become` outside a device op
> body (at reaction level) is a compile error, not a silent no-op. `tests/typestate.rs` (branch-meet
> cases).
> **Persistent across reactions (audit #35 P2-2).** State established during `on sys.start` — the
> boot-time writer that runs exactly once before the scheduler — now **persists** into every later
> reaction (`persistent_states`), so a device configured at boot (`power_on()` → `become ready`) is
> provably `ready` in a separate `every`/`on` reaction's `read() when ready`. This is sound (sys.start
> precedes all event/timer reactions) and is the canonical "configure at boot, use everywhere" driver
> pattern; a device *not* initialised at boot still resets to its declared initial state per reaction
> (so the check stays honest). `tests/typestate.rs`, `examples/typestate_persist.si`.
>
> **Runtime-checked half (audit P3-3).** A `when S` op call that is **not** statically provable in its
> reaction — because `S` is established in a *different* reaction (e.g. configured on a button press,
> used in a periodic reaction) — no longer needs to be rejected. The compiler emits a **runtime
> precondition guard**: a generated per-device state cell (`__dev<id>_state`, written by every
> `become`) is checked at the call site, and a mismatch drives the system to its safe state (§5.6,
> `SirStmt::DriveSafe`) — calling an op in the wrong state is undefined. A state that **no** reaction
> can establish stays a compile error (the op is provably uncallable). The same SIR drives both
> consumers: the sim halts in `drive_safe`; metal does `__drive_safe()` + halt. `harness/typestate_runtime.sh`
> is the Renode gate (unarmed → ticks frozen; armed → ticks climb); `examples/typestate_runtime.si`.
> **Layer-3 site map — table generation (audit #35 P7-4a).** Codegen now emits a **PC→(handler,
> `when`-state) site table** (`layer3::site_map`; §7.2): one entry per reaction handler carrying its
> `__reaction_<id>` entry symbol (a `sys.start` reaction inlines into `@Reset_Handler` on the LLVM
> backend), its reaction id, and the device typestate it provably runs under — rendered as a host-side
> comment, no on-device strings (§4.3). Both backends emit it (`__site_fn`/`__site_rid`), verified by
> `metal_codegen.rs` (C) and `llvm_canary.rs` (LLVM). **Fault-time decode (audit #35 P7-4b).** The
> `HardFault` vector target is now a **naked trampoline** that recovers the active stack pointer (MSP
> unless EXC_RETURN bit 2 selects PSP) as the exception-frame pointer and tail-branches to
> `__hardfault_decode(frame)`, which reads the *stacked* PC (`frame[6]`) and attributes it to the owning
> handler via a **nearest-below** scan over the site tables (greatest entry `<= pc`), recording
> `__fault_pc`/`__fault_site` beside the address record. The decode logic is `layer3::decode_site`
> (the host oracle, unit-tested + exercised in `sim_fault_decode.rs`); on metal, per Renode's BFAR
> limitation the `harness/fault_decode_metal.sh` gate proves the naked trampoline + decoder + site
> table **link and coexist** with a live program (the address→owner and PC→handler decode themselves
> are validated by the sim oracle + the IR/C canary). **Remaining:** soundness of a *proven* state
> across a `yields` when a shared device may be preempted, and op-internal transitions read from the
> op's own top-level `become` (not through nested sub-op inlining).

An **interface** is the contract a device provides (`implements i2c`) or requires
(`needs bus: i2c`). Interfaces are how composition is typed: any device providing `i2c` can satisfy
any `needs bus: i2c` — a controller does not need to know about the sensors that will use it.

**Interfaces are nominal with structural conformance (D18).** Pure structural matching would let a
bus with the *same op shapes but different semantics* be silently accepted, so an interface is named
(`implements i2c` is a declared claim, not an accident of matching signatures) **and** carries
*semantic properties* the compiler and tools can check and version. For `i2c` those properties
include addressing mode (7- vs 10-bit), maximum bus speed, transaction atomicity (start→stop is one
indivisible unit), clock-stretching support, and bus-recovery behaviour. A device declares the
properties it requires; the controller declares what it provides; a mismatch (a 400 kHz-only sensor
on a 100 kHz-capped controller) is a **compile error**, not a runtime surprise.

> **Status (implemented).** An interface declares `property <name> [= default]`; a controller adds a
> `provides <iface> { <name> = <value> }` block; a device constrains a need with
> `needs { bus : i2c where <expr> }`. At board-bind the resolver const-evaluates the requirement
> against the provider's values (overlaid on interface defaults, reusing the §4.1 `where` evaluator),
> and a false result — or a reference to a property the provider doesn't declare — is a compile
> error. `std/i2c.si` now declares `max_speed`/`addressing`; `std/i2c_controller.si` provides
> `400_000`/`7`. **Remaining:** the richer property set (atomicity, clock-stretch, bus-recovery
> behaviour) is expressible but not yet declared on the std interface; property values are
> integer/bool constants only.

**Capabilities** are unforgeable typed values that gate access. A handler can only touch a device
it has been *granted* (passed a typed reference to). Floating-point requires an `fpu` capability the
board only provides if the SoC declares an FPU (§4.3). A secure-enclave boundary is "a core with a
capability boundary." Capabilities are the through-line that keeps the confidential-computing and
coprocessor deferrals open (§10): they are already in the type model, so adding a boundary later is
"introduce a new capability," not "retrofit the type system."

> **Threat model — what capabilities do and do not buy (D20).** Capabilities are a *source-level
> discipline*: inside safe Silica they prevent a handler from touching a device it was not granted,
> the way a borrow checker prevents aliasing. On bare metal with no MPU/TrustZone/MMU, a compiled
> capability is **not** a hardware isolation boundary — `raw` (§4.2), an FFI edge (§10), or a
> hardware fault can step outside it. The honest claim is: *capabilities prevent accidental misuse
> within well-typed Silica; real security isolation requires hardware support (MPU regions,
> TrustZone, an enclave) that a capability can be made to **drive** but does not itself provide.*
> Keeping capabilities clean in the type model is what lets such a hardware boundary later be
> *attached* to a capability rather than retrofitted.

**How `on`/`every` stay primitive while devices stay un-privileged.** The compiler core knows the
*binding/trigger* concepts `on` and `every`. It does **not** know what a UART or an NVIC is. A
device declares `emits <name> : event`; `on usart2.rx_ready { ... }` binds a handler to that event
source. The compiler resolves the binding to a concrete IRQ by following the device's `needs irq`
(status, audit C7: on the nRF52840 slice this resolution is a fixed backend mapping — GPIOTE
IRQ 6 for pin events — the declared `needs irq` relation is honored structurally but not yet
consulted for the number; board-declared IRQ routing lands with P8-E2/E5)
relation into the (ordinary, std-lib) interrupt-controller device, and generates the vector-table
entry. `every` is implemented over an ordinary timer device the same way. **The primitives are
control-flow constructs; the devices remain equal citizens.** Nothing about `gpio`, `uart`, or the
NVIC is special to the compiler.

### 4.2 Registers and bit-fields

Bit and register fields are **first-class**, not bit-twiddling on a `u32`:

- Named single bits: `SR.busy`.
- Named multi-bit ranges: `CR.mode[2:0]` (declared `mode: field[2:0]`).
- Enums mapped to field values: declare `mode: field[2:0] as Mode` then write `CR.mode = fast`.
- Single-op read-modify-write over several fields: `CR1{ enable = 1, rxneie = 1 }`.
- Raw bitwise ops still available when you want them: `CR1.raw |= 0x2000`.

The register *type* carries the access semantics: **every access is volatile and correctly
ordered, automatically.** Ordering between accesses to the *same* peripheral is preserved; ordering
across peripherals uses the minimal barrier the target requires. The programmer never reasons about
`volatile` or fences — that is exactly the kind of hidden, easy-to-get-wrong detail the language
removes. A `raw` escape hatch (§3.5 mention; here at the field level `CR1.raw`) exists for the
exotic ~5%, and it is *opt-in and visible* — you can grep for `.raw`.

**"Volatile and ordered" is necessary but not sufficient — registers need a real access model
(D04).** Hardware registers are not just memory that must not be cached; their *semantics* differ
per field, and getting them wrong silently corrupts state. So a `reg`/`field` declaration carries
explicit access qualifiers, and the compiler enforces them:

| Qualifier | Meaning | What the compiler does |
| --- | --- | --- |
| `ro` / `wo` / `rw` | read-only / write-only / read-write | rejects an illegal direction at compile time |
| `w1c` | write-1-to-clear | a "clear" lowers to writing `1` to that bit, **never** read-modify-write |
| `rc` | read-to-clear / read-has-side-effects | the read is treated as an effect; never elided, reordered, or duplicated |
| `side_effect pop_on_read` | reading a data/FIFO register **consumes** data | a destructive read; the simulator and debug "watch" views must not peek it (watching a FIFO would drain it) — see the `DR` register in §3.2 |
| `reserved` | reserved bits | preserved across any read-modify-write; never written with arbitrary values |
| `reset = <v>` | power-on reset value | known statically; feeds the generated startup and the simulator (§7.1) |
| `width = 8\|16\|32` | required access width | byte/half/word access enforced; no illegal narrowing/widening of the bus access |

Qualifiers attach at the **register or the field** level (`SR : reg32 ... access ro { ... }`, or a
per-field `txe: bit[7] access ro`), so a status register that mixes read-only flags with a `w1c` bit
is described exactly. This matters most exactly where the simple "RMW everything" model is *wrong*: writing a multi-field
update to a register that contains a `w1c` status bit would inadvertently clear it; an `rc` data
register read must not be duplicated by the optimizer; reserved bits must survive. The model also
states ordering obligations the bare "volatile" claim glosses: a **barrier is required** before
enabling an interrupt source and around DMA buffer hand-off (the store that arms DMA must not be
reordered before the buffer is written). The **C backend must not emit C bitfields** for any of this
(their layout is implementation-defined); register access lowers to explicit masked loads/stores on
fixed-width volatile pointers (§6.2, D09).

> **Status (implemented — per-field access + direction, audit #35 P0-2a).** Access qualifiers attach
> at the **register or the field** level and are now **load-bearing**: `RegInfo.fields` carries each
> field's resolved access (its own qualifier, else the register's), threaded resolver→SIR→backend, so
> a `w1c` field inside an `rw` register lowers to a **single masked write** (not a sibling-clobbering
> read-modify-write) and a plain `rw` field still RMWs. Writing a `ro` register/field or reading a
> `wo` one is a **compile error**. `w1c`/`wo` already emit a single write in the backend
> (`emit_mmio_store`); the sim models `w1c`. **Read-side-effects (audit #35 P0-2b).** `rc`/`pop_on_read`
> are now load-bearing: a register read with a side effect (`rc` access, the `pop_on_read`/`side_effect`
> modifier — now captured rather than swallowed — or any `rc` field) makes a partial *field* write a
> **compile error** (the implicit read-modify-write would disturb it) — write the whole register, use a
> `w1c` field, or `.raw`. The sim models the read-clear (`rc` *and* `pop_on_read`, via a `read_clears`
> flag on `SirExpr::RegLoad`) in **every** read position — assignment RHS *and* `if`/`poll`/`await`
> conditions (audit #35 P7-6a); on metal the hardware clears on the volatile read. **Multi-field single
> write (audit #35 P0-2c).** `REG{ a = .., b = .. }` updates several fields of one register in **one**
> store (`Stmt::RegWrite` → `SirStmt::RegWrite`): a single masked write when every field is w1c/wo,
> else one read-modify-write over the *union* mask — never one RMW per field. Direction (`ro`),
> duplicate-field, unknown-field, and read-side-effect-RMW errors all apply. **Finding 2 complete.**
> **`reserved` / `width=` enforcement (audit #35 P7-6b).** A register marked `reserved` rejects a
> whole-register write of an arbitrary value (it would clobber the undeclared reserved bits) — the
> register must be written per-field, whose read-modify-write reads and writes the reserved bits back
> unchanged, preserving them. A `width = 8|16|32` modifier must equal the register's storage width
> (`reg8`/`reg16`/`reg32`), else it is a parse error — no illegal narrowing/widening of the bus access.
> Both are covered by `tests/reg_access.rs`. **Finding-2 register residual fully closed.**

> **Status (implemented — ARM-conformant barriers, audit #35 P1-1).** The emitted barriers now match
> the Cortex-M architecture rather than over-/under-barriering. **Cheaper:** Device-memory accesses
> are kept in program order by the architecture (and `volatile` blocks compiler reordering), so a
> register store emits a *single trailing* `__DMB()` (the ordering point) instead of the old
> before-and-after pair. **More correct:** `__ISB()` is now defined and emitted after `MSR BASEPRI`
> so the raised priority-ceiling is in effect before the protected access (the RTIC pattern, replacing
> a `__DMB`); a `__DSB()` is emitted after an interrupt-source clear (GPIOTE `EVENTS_IN`) before the
> handler returns, and `__DSB();__ISB()` after the bus NVIC-disable, so an interrupt does not
> spuriously re-enter; a `__DSB()` precedes the bus completion-IRQ enable, and an `__ISB()` follows
> the global `cpsie i`. Verified by `metal_codegen.rs` (single-DMB-per-store, ISB-after-BASEPRI,
> DSB-at-event-clear) and the `metal_vs_sim` + `bus_parity` Renode gates. **Two-backend parity
> (audit #35 P7-1):** the LLVM backend now emits the same *single trailing* `dmb 0xf` after every
> register `store volatile` (it previously omitted it), so the C and LLVM MMIO-ordering lowerings are
> byte-for-byte equivalent — verified by `llvm_canary.rs`
> (`reg_store_is_followed_by_a_dmb_matching_the_c_backend`, a store→dmb adjacency + C/LLVM barrier-count
> equality check). **Remaining (deferred):**
> fully eliminating the trailing `__DMB()` for runs with no Normal↔Device dependency.

### 4.3 The number / data model

Fixed-width integers are first-class and width is **always explicit**: `u8 u16 u32 u64` and signed
`s8 s16 s32 s64`. **There is no `int`** and no pointer-width default; a register field can also have
an odd width like `u7` or `u24`.

| Concern | Rule |
| --- | --- |
| Overflow | **Traps by default** (it is a fault — see the flagged inconsistency below). Wrapping is a *distinct* operator `+%`, `-%`, `*%`. Saturating is a third: `+|`, `-|`, `*|`. |
| Widening | Implicit only when **lossless** (`u8 → u16`). |
| Narrowing | **Never implicit.** Use an explicit, fallible or truncating cast. |
| Mixed sign | **No** implicit signed/unsigned mixing. |
| Booleans | A distinct type, **not** an integer. |
| Bytes | A thin, **bounded** `buffer<N>` / `bytes` type tied to the pool/arena model (§5.3). |
| Text | Minimal byte-strings only. **No Unicode / text machinery** on device. |
| Endianness | **Explicit** at the byte/buffer boundary: `u32.le`, `u32.be` when (de)serializing. |

> **Status (implemented — conversions).** The Widening / Narrowing / Mixed-sign rules are enforced.
> The resolver runs a `value_type` pass over each statement: a declared-typed value assigned to a
> narrower type, or signed/unsigned operands mixed in one operation, is a compile error; an
> out-of-range integer literal for its target type is rejected. The single escape hatch is the
> explicit cast `<expr> as <type>` (`AST::Cast` → `SirExpr::Cast`), which the sim truncates to the
> target width and the C backend emits as a fixed-width C cast. Integer *literals* and device-op /
> register results stay width-flexible so ordinary code needs no annotation. **Remaining:** `.le`/`.be`
> endianness, odd-width fields (`u7`/`u24`) in expressions, and a *checked* (fallible) narrowing cast
> are not yet built — only the truncating `as`. (Overflow trap-by-default is tracked separately as B1.)
> **Unknown/unsupported types hard-error (audit #35 P7-3 / Finding C).** `resolve_type_expr` used to
> end both matches with `_ => SirType::U32`, so a misspelled/undeclared type name and a
> parsed-but-unlowered `buffer<N>`/anon-enum silently compiled as `u32` — a "nothing statically
> unknowable" hole. A type annotation at any declaration site (cell/local/op-param/cast target, and a
> `ring<T,N>` element) is now checked: an unknown name is `unknown type \`X\``, and `buffer<N>` /
> `enum { … }` are explicit "not yet implemented" errors (the latter until P7-5a lowers `buffer<N>`).
> Pure type *inference* still falls back to `u32`, and the error is deduped by span so it is reported
> once per annotation.

> **Flagged inconsistency in the source decisions.** The settled list says overflow "traps by
> default" but parenthesizes "(fault in debug/sim)", which quietly implies *no* trap in
> release/on-metal — re-introducing exactly the silent-wraparound footgun the design exists to
> kill. **Recommendation: trap by default everywhere, including release.** On metal a trap is just
> the Layer-3 fault path (§5.4); it is not free, but neither is a silent wrong answer in a motor
> controller. Provide an explicit, *visible* opt-out at two grains: `+%`/`+|` operators for a single
> wrap/saturate site, and a **scoped directive `@overflow(saturate | wrap | trap)`** on a block or op
> that sets the default arithmetic mode inside it (Gemini SIL-004). The directive earns its place
> because the *correct* behaviour for a real-time control loop is usually **saturation**, not a trap
> (clamping a PID term beats faulting a live motor controller) and not silent wrap — and writing `+|`
> on every line of the loop is exactly the kind of noise an agent gets wrong. `@overflow(saturate)`
> makes "this whole loop clamps" one greppable declaration; **trap stays the global default**
> everywhere it is not explicitly overridden. The default must be safe; the opt-out must be loud.
> (This is a place where the embedded goal and the agentic goal agree: an agent reasons far better
> about a language whose `+` means one thing within a clearly-marked scope.)
>
> **Status (implemented).** Trap-by-default is now the resolved behaviour, sim *and* metal
> (SIL-004 inconsistency closed — no "silent in release" carve-out). Plain `+`/`-`/`*` lower to
> width-checked ops at the assignment-target type: in the sim an overflow drives the system to its
> safe state (`OVERFLOW TRAP` trace); on metal the generated `__si_*` helper uses
> `__builtin_*_overflow` and calls `__silica_overflow_trap` → `__drive_safe()` + halt. The explicit
> `+%`/`-%`/`*%` (wrap) and `+|`/`-|`/`*|` (saturate) operators lex/parse/lower end-to-end. Proven on
> nRF52840 in Renode by `harness/overflow_trap.sh` (a u8 counter halts at the overflow tick under
> `+`, keeps running under `+%`). **Remaining:** the scoped `@overflow(saturate | wrap | trap)`
> block directive (needs attribute syntax) — the per-operator opt-out covers the same ground for now.

**Fixed-point is first-class.** The binary point is in the type: `fixed<16,16>` is 16 integer bits
and 16 fractional bits. The compiler handles scaling on multiply/add (a `fixed<16,16>` multiply
computes in a wider intermediate then rescales; the rescale obeys the same overflow rule). This is
the default way to do fractional math on the many parts without an FPU — and it needs no FPU
because it is integer math underneath.

**Float is not in the core.** It is opt-in and allowed *only* if the target SoC type **declares an
FPU** (an `fpu` capability, §4.1). Using `float` on an FPU-less part is a **compile error**, not a
silent soft-float fallback. In the toy we *refuse* rather than emit slow soft-float — but this is
**not foreclosed**: soft-float can later be a std-lib-provided capability that satisfies the same
`fpu` requirement.

> **Status (implemented — FPU gate).** A SoC declares the capability with an `fpu` line in its `soc`
> block (`SocDef.fpu`). `float`/`f32`/`f64`/`double` resolve to `SirType::F32`/`F64`, and a `float`
> cell or `let` on a board whose SoC does *not* declare `fpu` is a compile error (no silent
> soft-float). Runtime float **arithmetic** is implemented front-to-back (audit P6-8): SIR
> `FloatLit`/`FloatArith`, type-directed `+ - * /` in the resolver, the sim computing on the IEEE
> bits, and **both** backends enabling the FPU at reset and emitting hardware float (no soft-float
> libcalls) — bit-exact `sim ≡ metal` on the M4F. **Remaining:** the broader capability system —
> unforgeable typed device grants and the "a handler touches only granted devices" check — is not yet
> built (the FPU capability is the first, concrete instance); float comparisons, int↔float
> conversion, and `f64` on the single-precision M4F are follow-ups, and mixing int and float operands
> without a cast is unsupported.

> **Status (implemented — `fixed<I,F>` type + casts + add/sub, audit #35 P0-3a).** `fixed<I,F>` is a
> first-class `SirType::Fixed { int_bits, frac_bits, signed }` stored in a 2's-complement integer of
> the smallest of 8/16/32/64 bits that holds `I+F` (e.g. Q16.16 → `int32_t`). It is a **distinct**
> `ValType` from integers: mixing fixed with an integer, or two different `fixed<I,F>` scales, is a
> compile error (cast explicitly). A cast touching fixed-point rescales by shifting the binary point
> (`SirExpr::FixedCast`): int→fixed `<< F`, fixed→int `>> F`, fixed→fixed by the frac-bit difference.
> Same-scale **add/sub** are raw integer ops at the storage width (so they are overflow-checked exactly
> like the backing integer). **Multiply/divide (audit #35 P0-3c).** `SirExpr::FixedArith` rescales:
> mul computes in a 64-bit intermediate then `>> F`; div `<< F` then divides (div-by-zero traps to
> safe-state). The rescaled result obeys trap/wrap/saturate at the storage width via emitted
> `__si_fixmul_*` / `__si_fixdiv_*` helpers; the sim mirrors it in `eval_fixed`. **Literals (audit #35
> P0-3b).** Decimal (`0.5`, `3.25`) and the documented voltage form (`3v3`, `1v8`) lex to
> `Token::FixedLit(mantissa, frac_digits)` → `ExprKind::FixedLit`, and adopt the enclosing
> `fixed<I,F>` scale (default Q16.16): `raw = round(mantissa·2^F / 10^digits)`. `examples/fixed.si`
> (sum 7, prod 12, half 3, gained 4 = 3.0·1.5), `tests/fixed.rs`. **End-to-end proof (audit #35
> P0-3d).** `std/bme280.si` no longer elides its compensation: `read_temp_c()` reads a raw ADC word
> over the I²C bus (a yielding transaction) and returns a compensated `fixed<16,16>` °C value via
> cast + subtract + fixed-divide — `(adc − T0)/span`. The sim mock's raw `0x5AB0` (23216) compensates
> to exactly 25.00 °C (`examples/sensor_temp_c.si`, `tests/bme280.rs`); `bus_parity` Renode parity
> still holds. **Finding 3 complete** — the FPU-less numeric path is functional, and the composition
> keystone now does the awkward part the audit flagged. **Remaining (deferred):** the full BME280
> t_fine polynomial (more terms, same shape) and unsigned/`>64`-bit fixed.

### 4.4 Fallibility and faults

Three distinct layers, kept distinct.

**Layer 1 — expected operational failures (NAK, timeout, out-of-range): fallibility in the type.**
A fallible op returns `T or fault`. You cannot obtain the `T` without discharging the fault path —
ignoring it is a **compile error**. This kills the errno / unchecked-return-code footgun at the
type level. Discharge is by pattern match or by the propagation operator `?`, which forwards the
fault outward:

```si
op read_temp() when ready -> fixed<16,16> or fault yields {
  let raw = bus.read_reg24(addr, REG_TEMP)?   // on fault, return it from read_temp
  return compensate(raw)
}
```

**Faults are opaque.** There is **one** `fault` type with a `code` inside — dispatched by a
`match` arm per declared code, not a typed error zoo:

```si
match usart2.write(b) {
  ok            => { }                            // success (bind a result with `ok v =>`)
  fault timeout => { retries = retries + 1 }      // one arm per *declared* code
  _             => { }                            // catch-all for the remaining codes
}
```

This is chosen for *learnability* and *agentic regularity* over fine-grained expressiveness: an
agent (and a human) only ever handles one error shape. The cost — you cannot get the compiler to
prove you handled every distinct error *variant* — is accepted deliberately.

**But each op must *declare* its possible fault codes (D14).** The runtime type stays the single
`fault`, yet an op's signature lists the codes it can raise — `op read_reg(...) -> u8 or
fault{nak, timeout, arblost}` — so the set is *known statically* even though the value is opaque at
runtime. This buys back what matters without a typed-error zoo: tooling and the agent see exactly
which failures to expect; the simulator can fault-inject the right set (§7.1); and a fault
disposition or `match` can be checked for **completeness against the declared codes** and flagged
when it ignores one a device documents (e.g. silently dropping `crc` on a sensor read). Recovery in
embedded systems routinely depends on *which* failure occurred — `timeout` vs `nak` vs `exhausted`
vs `overflow` vs a `when`-precondition violation — so the codes are first-class to docs, tools, and
disposition validation, while the value stays one regular shape to handle.

> **Status (implemented — `match` + totality, incl. match over fault codes).** The `match` statement
> is the surface conditional (`match <expr> { <lit> => …, _ => … }`, lowered to a guarded if-chain
> over `SirStmt::If`); value matching is enforced **total** (a `_` arm is required; duplicate literal
> arms rejected).
>
> **Match over an op's result is now built (audit #35 P2-4).** `match dev.op() { ok v => …, fault
> <code> => …, … }` (the `match usart2.write(b)` form above) runs the op *without* propagating; the
> resolver checks **exhaustiveness against the op's declared fault codes** — every `fault <code>` must
> name a declared code, and `ok` + every declared code must be covered (or a `_` supplied). The
> outcome flows through ONE `BusXfer` (`code_dst`: `0` = ok, `1 + i` = the i-th declared fault code),
> dispatched by the if-chain on both consumers: the **sim** maps an injected `bus_fault <code>` to the
> arm; **metal** decodes the controller's named SR error bits (nak/arblost/timeout) into the same arm
> — `harness/fault_match.sh` is the Renode parity gate. Since the P3-1 multi-fire fix it drives all
> four outcomes across four consecutive fires in **one boot** (nak→timeout→arblost→ok), each to its own
> arm. examples/fault_match.si, tests/match_stmt.rs.
>
> **Composed-op match (P3-2).** `match` now also works one composition hop up: a `match
> sensor.read_temp()` where `read_temp` is a **composed** op whose body wraps a single bus transaction
> (`return bus.read_reg(...)?`, §3.5) — the outcome rides the inner transaction reached through
> inlining, so no backend change is needed (the `code_dst` path already services an inlined `BusXfer`).
> Fault codes + exhaustiveness come from that transaction (the leaf controller's runtime codes); a
> *multi-transaction* composed op is rejected with a clear error. examples/fault_match_composed.si.
> **Remaining:** value patterns are integer/bool only; `match` over a multi-transaction composed op.
>
> **Status (P3-1 — yielding reactions re-fire on metal).** A yielding `every` reaction now fires
> repeatedly on metal. The bus completion line is *level* (held asserted until the next transaction),
> so after `__BUS_IRQHandler` disabled the NVIC line a stale **pending** survived; the next kick's
> `__bus_irq_enable()` re-took it spuriously and resumed before the new transfer completed — so the
> reaction fired only once. Fix: each kick clears the bus IRQ's NVIC pending (`__bus_irq_clear_pending`,
> ICPR) before arming. Gate: `harness/bus_refire.sh` (≥3 fires in one boot → counter == 3);
> `harness/bus_parity.sh` unchanged. (§5.2)

**Layer 2 — propagation through the reactive model: fault disposition.** Fallibility composes
*within* a handler (via `?`), but a handler has **no caller to unwind to** — it was invoked by an
event, not a function call. So each reaction declares a **fault disposition**, the reactive-model
equivalent of a catch block, attached to the *event source* rather than a stack frame:

```si
on sensor.sample_ready on fault retry(max = 3) {   // disposition: retry up to 3×
  let t = bme280.read_temp()?
  log_sample(t)
}

every 1s on fault skip {                            // disposition: drop this tick, keep scheduling
  housekeeping()?
}
```

Dispositions are a small, fixed set with sane defaults: **`retry`**, **`skip`** (drop this event,
keep running), **`safe`** (drive devices to safe state — §5.6), **`escalate`** (raise to the
Layer-3 handler). The default if unstated is conservative (`escalate`) so that an unhandled fault is
never silently dropped.

**`retry` semantics (audit 2026-07-04 A16).** `retry` re-runs the *whole handler body from the
top*, with **fresh locals** (the activation's temporaries are cleared on every attempt, on all
three consumers).  Reactions are not transactions: cell writes and bus operations already
performed before the faulting op are **not rolled back** — a retried prefix re-executes, so
authors keep pre-fault effects idempotent.  (A lint flagging non-idempotent prefixes under
`retry` lands with the structured-diagnostics work, P8-D1.)  Exhausted retries escalate to
Layer 3 (A8).  Gate: `harness/bus_retry.sh` — a mid-run injected NAK on the mock controller is
recovered by retry on both backends.

> **Status (audit 2026-07-04 A8).** "Never silently dropped" is now literally true: `escalate`
> (and retry exhaustion) reaches the Layer-3 handler on all three consumers — devices drive to
> their safe states via `__enter_safe_state` (kind 6) and the declared §5.6 `safe_policy`
> applies.  It previously traced-and-continued in the sim and bare-`return`ed on metal —
> behaviorally `skip`, without even a trace.  A program that wants to keep running through
> faults says so explicitly (`on fault skip` / `retry`).  `examples/escalate.si`.

**Layer 3 — hardware faults (HardFault / bus fault / mem fault, and `when`-precondition
violations).** A **language-level fault decoder** maps a hardware trap back to language-level truth
— "handler *X* touched device *Y* outside its valid `when` state," or "MMIO to an address no device
claims" — using the same graph-aware information that debug info carries (§7.2). See §5.4 for how the
decoder is built and §5.6 for safe-state. The decoder is possible *because* states are explicit and
every address range has a declared owning device.

### 4.5 Time as a type

`duration` and `instant` are **distinct types**, so unit errors are type errors:

```si
let deadline : instant  = now() + 500ms   // ok: instant + duration -> instant
let bad                 = now() + 5       // compile error: instant + (untyped) int
let elapsed : duration  = now() - start   // ok: instant - instant -> duration
```

A `duration` is represented as a count of ticks in a **known monotonic tick domain** whose rate is
*derived from the board's clock topology* — i.e. the typed hardware model already knows the timer
clock, so `500ms` lowers to an exact tick count for *this* board. `instant` is a reading of the
monotonic clock; arithmetic is defined so only sensible combinations type-check.

> **Status (implemented).** `instant`/`duration` are distinct `SirType`s (both `uint64_t` ns at
> runtime) and `now()` reads the clock — the sim's virtual time, a host `clock_gettime` monotonic
> read, or a TIMER2-driven uptime counter on metal. The resolver's `time_kind` pass enforces the
> rules above: `instant - instant → duration`, `instant ± duration → instant`, and rejects
> `instant + instant`, `now() + <bare int>`, scaling an instant, comparing an instant to a
> non-instant, and assigning an instant to a non-instant cell. A duration literal (`500ms`) is kept
> type-distinct from a bare integer (`5`) via a dedicated `DurationLit` AST node, so the canonical
> `now() + 500ms` (ok) vs `now() + 5` (error) distinction holds. Since P6-6 metal `now()` is **1 µs**
> resolution (a live TIMER2 CAPTURE read; SysTick retired). **Remaining:** the `rounded` modes below
> (D15) are not yet enforced.

> **Status (implemented — `every` on a hardware TIMER, audit #35 P1-4).** `every` no longer runs on a
> 1 ms-quantized SysTick prescaler; it is lowered onto **nRF52840 TIMER1** (1 MHz, free-running 32-bit
> counter, one CC compare channel per `every` reaction, dispatched from `TIMER1_IRQHandler`, re-armed
> `CC += period`). Period→ticks is **exact-or-error** at 1 µs resolution (`backend::c::timer_plan`):
> a sub-µs period, a period beyond the 32-bit counter, or more than 4 `every` reactions is a compile
> error — but `every 1500us` (rejected by the old 1 ms grid) now just works. (Since P6-6 the `now()`/
> `within`-deadline/await/watchdog bookkeeping also runs on a hardware TIMER — TIMER2 — and SysTick is
> fully retired; see the P6-6 note in §6.3.) Validated on Renode (`metal_vs_sim`, `bus_parity`,
> `deadline_reset`, `watchdog_reset` all PASS); `examples/every_timer_nrf52840.si` runs two fine-grained
> periods on two compare channels.

**Depth.** v1 ships *unit-safety* (the above). The representation is chosen so that **deadline /
WCET annotations attach later without redesign**: a reaction may already be written `on x within
2ms { ... }` (§3.4), which today is a runtime-checked bound and tomorrow can feed a static
schedulability analysis. The run-to-completion-between-yields model (§5.2) keeps this amenable: the
unit of timing analysis is a *handler segment between yields*, each of which is straight-line +
bounded-loop code (§9.2). Time-as-a-type is therefore not just ergonomics; it is the on-ramp to
WCET reasoning, and it is foreclosure-checked against it.

**Conversion and jitter are specified, not hand-waved (D15).** Lowering `500ms` to ticks has rules:
the value is converted at compile time against the board's tick rate; **conversion must be exact, or
it is a compile error** unless an explicit rounding mode is given (`500ms rounded nearest`), so a
period the hardware cannot represent fails loudly rather than silently drifting. A periodic `every`
is **fixed-rate** (the next deadline is computed from the *scheduled* time, not from handler
completion), so handler execution time does not accumulate as drift. If a periodic handler **overruns**
its own period, the default is **coalesce** (the missed tick is dropped, not queued — a backlog of
stale ticks is worse than skipping), and the overrun is observable via the trace ring (§7.1, D13);
`every ... on fault` and the `within` deadline (§9.2) let a program choose otherwise. Clock
*drift* (crystal tolerance, temperature) is a physical fact the type system does not pretend to
remove (§1, D12); it surfaces as the bound on `instant` accuracy, not as a guarantee.

> **Status (metal overrun catch-up — audit 2026-07-04 A2).** The nRF TIMER COMPARE fires on
> *equality*, so a `CC += period` re-arm issued after the counter had already passed the new CC
> went silent until the 32-bit wrap (~71.6 min at 1 µs). Both backends' TIMER1 (per-`every`) and
> TIMER2 (1 ms tick) re-arms now capture the live counter (`TASKS_CAPTURE` onto the same CC —
> clobber-then-rewrite, no spare channel) and advance the schedule by whole periods until it
> strictly leads: missed periods **coalesce** per D15, counted in the nm-readable
> `__si_ticks_skipped` (the on-metal trace ring is a follow-up, P8-E4). Periods are bounded at
> i32 ticks (~35.8 min) so the signed catch-up distance is well-defined. Gate:
> `harness/timer_overrun.sh` (C and `BUILD=llvm`) forces a ~100-period overrun and asserts
> recovery. The same gate exposed and fixed a latent leak: an early-exit fault disposition
> (skip/escalate/retry) from *inside* a critical section now restores BASEPRI to the outermost
> saved baseline before leaving the reaction — it previously leaked the raised mask, silencing
> the TIMER IRQs permanently. The host simulator cannot exhibit overrun (zero-time handlers) —
> a documented §7.1 fidelity boundary.
>
> **Typed locals (audit 2026-07-04 A4).** Reaction locals and cross-yield frame members are now
> sized from the resolver's recorded SIR types (`SirReaction::locals`) on both metal backends —
> a 64-bit local (`instant`/`duration`/`u64`, e.g. `let t0 = now()` captured before an `await`)
> used to be declared `uint32_t`/`i32` and silently truncated, so `now() - t0` misfired once
> uptime passed 2^32 ns (~4.3 s).  Gate: `harness/instant_frame.sh` (C and `BUILD=llvm`) runs
> 6 s of virtual time — through the wrap — and asserts the measurement keeps landing.
>
> **`now()` wrap monotonicity (audit 2026-07-04 A7).** The hi/lo read itself was torn around the
> 2^32 µs counter wrap (~71.6 min): between the wrap and the lowest-priority 1 ms tick bumping
> the high word, `now()` returned new-lo/old-high — time jumped **back** ~71 minutes (the exact
> bug class §4.5 exists to kill).  Both backends now read under a seqlock (hi / capture lo /
> re-check hi, retry on change) with pending-wrap inference (`lo < __tick_last` ⇒ account for the
> unrecorded wrap locally).  Gate: `harness/now_wrap.sh` (C and `BUILD=llvm`) seeds the
> post-wrap-pre-tick window state and asserts zero backwards steps — the pre-fix code
> reproducibly steps back once.

### 4.6 Typed literals

Literals carry units and are checked at use: `4K`/`512K`/`64M` (sizes), `115_200`/`16MHz` (rates),
`level-high`/`falling` (signal polarities/edges), `3v3`/`1v8` (voltages), `500ms`/`2us`
(durations). They replace the C preprocessor's stringly-typed constants. `16MHz` is a
`clock_source`-compatible frequency; assigning it where a `duration` is expected is a type error.

### 4.7 Compile-time evaluation

A bounded `comptime` sublanguage (§9.4) computes values at compile time: register divisors
(`comptime clock.hz / baud`), lookup tables (sine/gamma/CRC LUTs as `comptime` array initializers),
computed addresses, and **pool sizes**. It is *total and bounded* — bounded loops and recursion, no
unbounded computation — which is precisely what keeps the memory model statically sized (a pool's
size must be a `comptime` value). The same evaluator produces the linker script, vector table, and
`.data`/`.bss` layout from the board type (§6.4).

---

## 5. Execution model

### 5.1 Reactive scheduling

The whole concurrency model is `on <event>` and `every <duration>`. There are no threads, tasks,
semaphores, or mutexes in the surface language. A **reaction** is bound to an event source (a device
`emits`, or a timer for `every`). The runtime is an event-driven scheduler: when an event fires, its
reaction(s) run. Priorities derive from the event source (an IRQ priority; a timer tick), and the
compiler knows the full static set of reactions and the cells each touches.

> **Status (audit E2, implemented):** per-reaction `priority <n>` (0..=5) overrides the
> trigger-class defaults (timers 1, device events 2) and flows through the sim scheduler and
> the shared NVIC plan; a compile-time `silicac: sched:` report lists every reaction's
> trigger/priority/deadline plus the derived IRQ plan — the response-time-analysis groundwork
> (measured per-segment WCET plugs in next).  **Caveat:** all `every` reactions share the
> TIMER1 line, which takes the MOST urgent contender's priority — masking correctness holds
> (criticals raise via BASEPRI_MAX), but a long low-priority timer body can delay a
> mid-priority event by its own length; the per-priority timer split (TIMER3/4 instances) is
> the follow-up.  Board-declared IRQ numbers feeding event priorities remain future work
> (E5-adjacent).

**Scheduler contract (D02).** "Event-driven" is not a specification, so the model fixes the
following, all statically sized to keep RAM a compile-time constant (§5.3):

- **Bounded queues.** Each event source has a statically-sized pending capacity (often 1). Capacity
  is part of the program's RAM budget, not a dynamic queue.
- **Overflow is explicit.** When an event arrives and its pending slot is full, the policy is
  declared per source — **coalesce** (collapse to one pending — the default for level/periodic
  sources), **drop-newest**, or **fault** (raise to the Layer-3/overflow handler). There is no
  silent unbounded growth and no silent loss.

  > **Status (implemented).** A reaction declares its policy with an `on overflow <coalesce |
  > drop_newest | fault>` clause (`SirReaction.overflow`, default `Coalesce`). When an event
  > re-fires while an activation is in flight, the sim's `fire()` applies it: coalesce (the prior
  > behaviour) collapses the re-fire; drop-newest discards it (distinct trace); `fault` drives the
  > device to its safe state and stops — a system-integrity fault. On metal the yielding-reaction
  > trigger entry branches the same way (coalesce/drop → return; `fault` → `__drive_safe()` + halt).
  > Multi-consumer bus arbitration — a bounded per-bus wait queue when ≥2 reactions share one
  > controller — **is** implemented (audit P6-9, priority-ordered, implicit; the simulator oracle and
  > both metal backends, §3.5). **Remaining:** a pending capacity > 1 (today the slot is exactly one,
  > the common case) and a per-event-*source* declaration (vs per-reaction) are follow-ups.
- **Single live activation per reaction.** A reaction has at most one in-flight activation. If its
  event re-fires while it is running *or yielded*, the re-fire follows the overflow policy above
  (default: coalesce). Reactions are **not** re-entrant; there is no stack of suspended activations
  of the same handler.
- **Deterministic order.** When several reactions are runnable at once, they run in a deterministic
  order: by source priority, ties broken by a stable compile-time order. Same inputs ⇒ same order,
  on metal and in sim (§7.1, D19).
- **Missed timer ticks** follow the `every` overrun rule (§4.5, D15): coalesced by default, observable
  via trace (§7.1).

### 5.2 Run-to-completion vs. suspension — *run-to-completion between yields*

This is the central execution decision, and the keystone (§3.5) forces it. The options:

- **Strict run-to-completion (RTC).** Each handler runs to its end before any other runs. Simple,
  no per-handler stack, trivially analyzable — but a handler that needs a slow bus transaction must
  **busy-block**, starving everything else. With device composition over I²C/SPI this is untenable.
- **Suspendable handlers (`await`-style).** A handler may suspend at explicit points and resume
  later, requiring a **compiler state-machine transform** (à la Embassy in Rust): each handler
  becomes a state machine whose locals across a suspension point are captured in a statically-sized
  frame. More compiler work; introduces reentrancy concerns (§5.5).

**Recommendation: run-to-completion *between explicit yield points*.** A handler never blocks the
scheduler; it either completes or **yields**. Yields are explicit and typed — an op that suspends is
marked `yields` in its signature (`op read_temp() ... yields`), so suspension is visible in the type
exactly like fallibility is. Between two yields, a handler is strict RTC (straight-line + bounded
loops). This:

- makes device composition over slow buses natural (the bus op yields; other reactions run);
- keeps each *segment* analyzable for WCET (§4.5, §9.2);
- preserves the "no hidden state" promise — every suspension is spelled `yields`/`await`, never
  implicit.

The cost is the state-machine lowering (§6) and the reentrancy it creates: while one handler is
yielded, another can run and touch shared `cells` (§5.5). That cost is paid once in the compiler and
the atomicity construct, and it buys the entire composed-device and future-networking story.

### 5.3 Memory & allocation — bounded, not absent

No general heap. Memory comes in **statically-sized** forms the compiler sums at build time:

- `pool<T, N>` — N slots of `T`; allocation returns `handle or fault` (`fault` = exhausted).
- `arena` — a region you carve bounded sub-allocations from with a reset point.
- `ring<T, N>` — a bounded ring buffer (the canonical producer/consumer between an `on` and an
  `every` handler).
- `buffer<N>` / `bytes` — bounded byte storage for DMA and protocol framing.

> **Status (implemented — `ring<T, N>`).** The canonical producer/consumer queue is built: a
> `ring<T, N>` cell with `push`/`pop`/`len`/`is_empty`/`is_full`, modelled in the sim and lowered on
> metal to a backing array + head/tail/count indices, all summed into the static RAM budget
> (`ring<u32,16>` → 76 B; verified by `c::ram_budget`). On a full ring `push` overwrites the oldest
> (a defined, bounded overflow policy); cross-reaction sharing is priority-ceiling protected by the
> existing §5.5 auto-critical (ring ops register as cell touches). **`buffer<N>` (audit #35 P7-5a).**
> A second real bounded container: `buffer<N>` is `N` bytes of fixed backing storage with
> bounds-guarded `.set(i,v)`/`.get(i)`/`.len` — an out-of-range `set` is a defined no-op and an
> out-of-range `get` reads 0 (never UB, §5.3 "bounded allocation, not absent"). Modelled in the sim and
> lowered on both backends to a `uint8_t __buf_<n>[N]` / `[N x i8]` array summed into the static RAM
> budget; verified by `tests/buffer.rs`, `examples/buffer_nrf52840.si`, and a Renode readback
> (`got=200`, `cap=8`) confirming sim ≡ metal. **`pool<T, N>` (audit #35 P7-5b).** A third bounded
> container: `N` slots of `T` with `.alloc()` (claims the first free slot, returning its handle or the
> exhausted sentinel `cap` — a defined bounded allocation, no dynamic memory), `.free(h)`, `.set(h,v)`,
> `.get(h)`, `.count()`, `.cap()`.  Lowered on both backends to a slot array + per-slot used flags + an
> allocated count (the LLVM `alloc` scan is an unrolled `select` chain, pure SSA); verified by
> `tests/pool.rs`, `examples/pool_nrf52840.si`, and a Renode readback (`got=200`, exhausted `alloc`→`2`,
> `count`→`1`) confirming sim ≡ metal. **Remaining:** `arena` (carve-and-reset sub-allocation) is not
> yet built; a ring/pool `T` must be an integer scalar; a fault-on-full/empty variant (vs
> overwrite-oldest / sentinel) is a follow-up.

Handler frames for suspendable handlers (§5.2) are also statically sized and counted. The result:
**total RAM use is a compile-time constant** — but that claim is only true if the *stack* is bounded
too, so the model bounds it explicitly (D08):

- **Recursion is banned by default** (it is the one easy way to make stack depth unknowable); a
  bounded, annotated form may be allowed later, but the default keeps depth statically computable.
- **Local storage is bounded** — no variable-length arrays or unbounded locals; large buffers live
  in pools/arenas (above), not on the stack.
- **ISR nesting is accounted.** Because priorities are static (§5.5), the worst-case interrupt
  nesting depth is computable, and the stack budget includes it.
- **Suspended-handler frames are counted** as static allocations (one per reaction, sized to its
  largest live set across a yield), not as live stack.
- **Backend-generated frames count.** The C/LLVM lowering must not introduce dynamic stack
  (`alloca`, large temporaries); the SIR→backend contract (§6) bounds call-frame size so the summed
  stack high-water-mark is itself a compile-time number.

So the honest claim is: **statics + pools + handler frames + a bounded worst-case stack** are summed
at build time. Stack overflow is then a *budget* failure caught at link time, plus an MPU guard-page
on parts that have one — not a runtime mystery.

> **Status (implemented).** The RAM-budget gate's stack term is now **computed from the program**, not
> a flat 2048-byte stub: `worst_case_stack` sizes each reaction's frame from its SIR frame-locals
> (× a word + a fixed per-frame overhead) and sums, over distinct static priority levels, the largest
> frame at each level (+ a Cortex-M exception frame per level) plus a base context — the worst-case
> ISR nest, since a reaction cannot preempt one at its own level (non-reentrant, run-to-completion).
> **Recursion is banned**: the resolver rejects an op that re-enters itself on the active inline path
> (`§5.3/SIL-005`), which also keeps the inliner — and the bound — finite. **Measured bound (audit
> #35, P0-1a).** Metal builds now also compile with `-fcallgraph-info=su,da` (`.ci`) / `-fstack-usage`
> (`.su`) and `backend::stackinfo` folds the toolchain's *own* per-function frames over the
> recursion-banned (acyclic) call graph — `silicac` prints this `measured worst-case stack … B`
> beside the SIR estimate (e.g. blink: estimate 992 B vs measured 704 B). The `.ci` walk is the
> sound source; `.su` is a conservative fallback. **Enforced bound (audit #35, P0-1b).** On metal the
> *measured* number is the authoritative budget: after compile, `backend::stackinfo::enforce` folds it
> with the statics and **hard-errors** if `statics + worst-case stack > RAM`, or if any frame is
> non-static (alloca/VLA — impossible since recursion/VLAs are banned, so it signals an unsound bound).
> The SIR estimate remains a fast pre-compile fail and the host/unit-test fallback. **FP exception
> frame (audit #35 P7-2 / Finding B).** Hardware float is real (P6-8), so a float-using reaction on an
> FPU-bearing SoC can lazily stack a **104 B** FP exception frame (basic 32 B + S0–S15 + FPSCR) per
> preemption level, not the 64 B basic frame. Both the SIR estimate (`c::worst_case_stack`) and the
> measured bound (`stackinfo::measure`/`measure_su`) now reserve 104 B/level when `module.fpu`, else
> 64 B — closing an up-to-40 B/level under-count. Covered by
> `harness/stack_budget.sh` (healthy build reports a measured budget; an oversized program is rejected
> with no firmware emitted; a float program builds through the FPU-aware measured path) and the
> `stackinfo`/`metal_codegen` fixture tests (both frame sizes; the +40 B/level FPU delta).
> **ISR-entry coverage (issue #83).** The measured walk starts from `stackinfo::ISR_ENTRIES`, which had
> gone stale: it named the retired `SysTick_Handler` (P6-6) and omitted the real `TIMER1_IRQHandler`
> (`every`) and `TIMER2_IRQHandler` (tick) ISRs, so a `TIMER1 → __reaction_N` chain was excluded and the
> bound could pass an over-RAM image. It now lists the handlers the backends actually emit — TIMER1,
> TIMER2, GPIOTE, `__BUS`, and `__hardfault_decode` (the naked `HardFault_Handler` trampoline's real
> frame lives there, invisible to `-fcallgraph-info`'s call edges after P7-4b). Blink's measured budget
> rose 641 → 721 B (the previously-skipped TIMER1 frame). With this, **audit Finding 1 — the sound
> measured stack — is fully closed. Remaining:** the **frame-union** optimisation (overlapping
> disjoint-lifetime frames) is not yet applied — it can only make the budget smaller.

> **Status (implemented — flash / code-size budget, audit #35 P1-3).** Symmetric to RAM, metal builds
> now report **flash** usage for cost visibility: after link, `arm-none-eabi-size` (derived from the
> `cc` prefix) sizes the ELF and `silicac` prints `flash budget <.text+.rodata + .data> of <flash
> region> B` (e.g. blink 520 B of 1 MiB). `backend::c::{flash_region_size, parse_size, enforce_flash}`
> compute it; the linker's region check is the first-line enforcer of the hard limit (a too-small
> flash fails the link), with `enforce_flash` as the clean-message backstop (delete-the-ELF contract).
> Covered by `tests/flash_budget.rs` + `harness/flash_budget.sh` (healthy reports a budget; an
> oversized program is rejected with no firmware emitted).

**Frame *union* keeps the static cost affordable (Gemini SIL-005).** Allocating a separate frame for
every async handler would exhaust RAM on an 8–32 KB part, so the compiler does the opposite of
wasteful: from the static call-graph and priority map it computes which handler frames have
**disjoint lifetimes** — handlers that can never be live at the same time (a one-shot `boot` sequence
vs. the steady-state loop; two handlers at the same single-threaded priority that cannot preempt each
other) — and **overlaps their frames in a shared union** in the generated layout. This is the static
analogue of stack reuse: predictable *and* compact. It is an optimization over the accounting above,
not a change to it — the summed budget can only get smaller, never unknowable.

### 5.4 The three-layer fault model (execution view)

§4.4 defined the layers in type terms; here is how they execute:

- **Layer 1** discharges or propagates within a handler via `?`/`match`.
- **Layer 2** catches at the reaction boundary via the declared **disposition** (`retry`/`skip`/
  `safe`/`escalate`).
- **Layer 3** is the hardware trap path. The compiler emits, alongside debug info, two tables: an
  **address-ownership map** (which device claims each MMIO range; flash/RAM regions) and a
  **site map** (each code site → its enclosing handler, the device/op it touches, and the `when`
  state expected there). On a HardFault/bus/mem fault, the decoder reads the faulting address and PC
  and produces a language-level diagnosis: *"handler `pump_ctrl` wrote `valve.regs.CR` while valve
  was in state `closed`, which forbids it,"* or *"store to 0x4002_0000 — no device claims this
  address."* This is the same graph-aware information the agent uses to debug (§7.2), reused at fault
  time.

### 5.5 Atomicity / interrupt-safety as a language construct

State shared between an interrupt-driven `on` handler and an `every` handler — or between any two
reactions, now including a yielded handler and the reaction that runs while it is suspended — needs
protection. Silica makes this a **language construct, not manual `disable_irq`**.

Shared mutable state is declared as a `cell` (§3.4). The compiler builds the static **reaction↔cell
access graph**: which reactions read/write which cells, and at what priority each reaction runs. From
this it computes, per cell, the minimal critical section using a **priority-ceiling protocol**
(the same idea RTIC uses): access to a cell raises priority to the ceiling of all reactions touching
it, for the shortest possible span, masking exactly the interrupts that could race and no others.

```si
cell counter : u32 = 0

on tick.elapsed     { counter += 1 }        // compiler: this access needs the ceiling section
every 1s            { let c = 0
                      atomic { c = counter  counter = 0 }   // read-and-reset: ONE atomic step
                      report(c) }
```

The programmer writes neither locks nor interrupt masks. Because the access set is fully static,
the analysis is exact (no over-broad "disable all interrupts" hammer, no missed race). A cell only
touched by one reaction needs **no** critical section at all, and the compiler proves it. This is the
reactive-model-native answer to the classic shared-state-with-an-ISR problem, and it is *more*
necessary under suspension (§5.2), which is why Open Questions 1 and 3 are linked.

**Yield-aware ownership rules (D03).** Suspension makes the priority-ceiling section necessary but
*not sufficient*: a critical section that spans a `yields` would stall the scheduler, defeating the
whole point. So:

- **A cell borrow cannot cross a yield.** The ceiling section is confined to a single
  RTC segment (§5.2); the compiler rejects code that holds a cell reference across an `await`. Read
  the cell, yield, re-read after resume — the intervening writer is visible, by design.
- **Multi-statement atomic updates use an explicit construct** — `atomic { ... }` over one or more
  cells — which is checked to be yield-free and bounded, so "read-modify-write a pair of cells
  together" has one spelling instead of accidental tearing.
- **DMA-shared buffers are not cells.** A buffer handed to DMA needs *typed ownership transfer*
  (the handler gives up access until completion) plus cache-coherency/barrier handling (§4.2, D04),
  not a priority-ceiling section — masking interrupts does not stop a DMA engine.
- **NMI and hard-fault contexts are outside cell protection.** Priority ceiling masks maskable
  interrupts; an NMI or the Layer-3 fault path (§5.4) can run regardless, so state they share must
  be lock-free/single-word and is called out as such.

### 5.6 Safe state

Each device **declares its own safe state** (`safe_state = off` for a motor, `= open` for a relief
valve, `= sleep` for a sensor). On an unrecovered fault, the Layer-3 handler can **drive all devices
to their safe states before deciding what to do next**. The post-safe-state policy is **declarable**
(implemented as the program item `safe_policy = hold | reset`, audit A6: `hold` parks in the safe
state busy-feeding the watchdog; `reset` latches the fault record in `.noinit` and reboots via
SYSRESETREQ); per-device overrides are a future refinement.
Safe-state is a first-class part of a device type precisely because "what is safe" is device
knowledge (a motor off is safe; a valve *open* may be the safe one), not something a generic fault
handler can infer.

**Safe ops run in a degraded world, so they are constrained (D05).** The fault path may face a wedged
bus, a clock that is off, or already-corrupt RAM — so "drive everything to safe state" cannot rely on
the normal machinery. A `safe` op is therefore required to be **bounded** (a hard time/step cap),
**idempotent** (running it twice is harmless), **non-allocating**, and **preferably non-yielding**
(it should not depend on the scheduler it may be escaping). A safe op **may itself fail**, and the
device declares the fallback when it does (e.g. assert a hardware fail-safe line, or fall through to
reset). Crucially, software safe-state is the *second* line of defence: the design assumes
**hardware fail-safe** (pull-downs/biasing so the de-energized state is safe) and an independent
**watchdog** that forces a reset if the fault path itself hangs. Silica models and sequences the
software part; it does not pretend software alone makes a system safe.

**The hardware watchdog is a first-class part of the runtime (Gemini SIL-006).** A software-only
Layer-3 decoder cannot recover a CPU stuck in an interrupt storm, a livelock, or a wedged bus — so
the watchdog is not left to the programmer to remember. A board declares one as an ordinary device
(`watchdog : wdt at … { config { timeout = 100ms } }`, §3.3), and the **scheduler owns feeding it**:
the generated event loop emits the feed only on a clean return to the idle/dispatch point. The
consequence is deliberate — **a reaction that overruns its declared budget (`within …`, §4.5) starves
the watchdog and triggers a hardware master reset** rather than hanging silently. The feed is never
sprinkled through user code (that is how watchdogs get defeated — fed by the very loop that is stuck);
it is a property of the scheduler, like the critical sections of §5.5. v1 wires a single
system watchdog; windowed/multi-stage watchdogs are deferred-not-foreclosed (§10).

> **Status (implemented — `within` on metal).** Beyond the watchdog catching a handler that *never*
> returns to idle, a per-reaction `within <d>` deadline is now enforced on metal for yielding
> reactions when a watchdog is declared: the backend emits a `__deadline_N` countdown (in the TIMER2
> 1 ms tick) armed at the trigger entry, decremented on each tick, and disarmed when the frame returns
> to idle; an overrun latches `__deadline_missed`, which gates off the idle-loop watchdog feed →
> reset. This catches a handler that is merely *too slow* (would eventually complete), a tighter bound
> than "never idle". Proven on nRF52840 in Renode on both backends (`harness/deadline_reset.sh`: a
> `within 30ms` read over a ~50ms bus latches the flag; `within 80ms` does not). **Remaining:** it
> requires a declared watchdog (the reset path); non-yielding reactions are bounded by ISR
> run-to-completion (no mid-handler check); resolution is the 1 ms TIMER2 tick.
> **Enforceability is checked, not assumed (audit 2026-07-04 A17):** a metal build now REJECTS a
> `within` it cannot deliver (no watchdog, or a non-suspending reaction) and a non-coalesce
> `on overflow` policy on a non-suspending reaction — previously these compiled and were
> silently ignored on metal while the sim enforced them exactly.  Budgets are measured from
> dispatch (trigger entry), not event arrival.
> **Bounded-wait budgets are wall time (audit 2026-07-04 A18):** a `poll`/`await … within <d>`
> budget on metal is a TIMER2 1 µs CAPTURE delta — it was an iteration/wakeup count, so a
> "10 ms" poll actually spun ~10M iterations (seconds at 64 MHz) and a busy interrupt load
> burned await budgets early; a >2^32 ns budget also truncated.  Any bounded wait now keeps the
> tick timer running.  Fidelity boundary (§7.1): the zero-time sim checks a non-yielding poll's
> condition exactly once — hardware status bits that change mid-spin can satisfy a poll on metal
> that faults in sim.  Gate: `harness/poll_time.sh` (C and `BUILD=llvm`) — a 30 ms budget costs
> ~30 ms (heartbeat retention 121/150), not seconds.
> **Metal hardening batch (audit 2026-07-04 A19):** MemManage/BusFault/UsageFault vector to the
> Layer-3 decoder (same frame layout) and no vector slot holds address 0; the generated linker
> script aligns the `.data`/`.bss` copy/zero regions (`ALIGN(4)`); sub-millisecond watchdog
> timeouts are rejected (std `where timeout >= 1ms` + a backend belt — the ms reload register
> truncated them to an immediately-expiring 0); a 64-bit cell in an `await` condition is a
> compile error (the unsynchronised tick-ISR re-check can tear a two-word Cortex-M4 load).
> The I²C SR fault-bit map stays hard-coded until P8-C3 replaces the name-convention lowering
> with real controller op bodies.
>
> **Status (Layer-3 drive + policy + latch — audit 2026-07-04 A6).** The three §5.6 promises this
> section makes are now implemented on both backends. (1) **Layer 3 drives safe:** the HardFault
> decoder ends in `__enter_safe_state(kind, pc, addr, site)` — the single entry point every fault
> path funnels through (HardFault, typestate guard, overflow trap, `safe` disposition, event
> overflow) — instead of parking with the devices energized. (2) **The post-safe policy is
> declarable:** `safe_policy = hold | reset` at program level (default `hold`). `hold` now means
> hold — with a declared watchdog the hold loop keeps feeding it on a self-timed spin (no `wfi`:
> the degraded world may have no live timer, D05), so hold is no longer defeated by a watchdog
> reset; `reset` issues SYSRESETREQ after the drive. (3) **The fault survives the reboot:** a
> `.noinit` latch (NOLOAD, outside `.bss`) records `{kind, pc, addr, site}` under a magic word;
> the next boot copies it into the nm-readable `__fault_prev_*` record and clears the magic.
> Gate: `harness/safe_policy.sh` (C and `BUILD=llvm`) — a typestate-guard trip under each policy:
> hold parks fed (mock-watchdog expiry flag stays 0, latch armed, no reboot), reset reboots with
> `__fault_prev_kind = 2` visible after the restart. The per-device policy override and the sim's
> reboot model remain open (`SAFE-STATE RESET` is traced; the sim halts either way, §7.1).

---

## 6. Compilation & backend

### 6.1 The IR boundary

The compiler emits a narrow **intermediate form, Silica IR (SIR)**, and a *backend consumes it*.
This boundary exists from day one so that the C→LLVM transition is "swap one consumer," not "rewrite
the compiler." SIR is deliberately **below** any source-level sugar and **above** any target detail:

- handlers lowered to **explicit state machines** (suspension points resolved, frames sized);
- register accesses as **typed volatile loads/stores with explicit ordering** (no `volatile`
  keyword — it is a property of the op);
- the **device graph resolved** to concrete addresses; the **schedule and vector table** computed;
- the **memory layout** (pools, arenas, statics, frames) as concrete sizes/sections;
- faults as explicit control edges; `comptime` values already folded.

SIR is the contract. Everything below is "just" a printer/lowering from SIR.

> **Status (front-end structure — audit #35 P7-9a/b).** The AST→SIR front end is split along a stable
> **typed-AST→SIR boundary**: the `resolver` is now a module directory with three files.
> `resolver/lower.rs` (P7-9a) holds the lowering-utility layer — the SIR constructors
> (`reg_place`/`reg_load`/`lower_regs`/`lower_cast`), the AST→SIR type/op/const conversions, and the
> post-lowering cell/yield analysis. `resolver/typeck.rs` (P7-9b) holds the **typecheck pass** — the
> per-value/statement semantic gates: the time-kind checker (`instant`/`duration` algebra) and the
> value-type checker (widths/signs) with their mixed-sign, implicit-narrowing, and literal-range
> diagnostics. `resolver/mod.rs` is the driver: `use board` resolution, device/interface validation,
> and the `lower_*` orchestration that walks the AST and calls into both boundaries. The split took the
> 4.1 K-line monolith to a 3.2 K-line driver + a 0.6 K lowering module + a 0.3 K typecheck module,
> **behavior-identical** (the full suite is the gate) — the typecheck ↔ lowering seam is now explicit
> in the module structure.

### 6.2 C backend (first)

The first backend emits C — the fast path to real hardware and to design feedback. Each reaction
becomes a C function; the state-machine transform becomes a `switch` on an explicit state variable;
register accesses become `volatile` pointer writes with the required barriers; pools become static
arrays; the scheduler becomes a generated event loop plus NVIC configuration. The C is an
*implementation detail of a backend*, not a HAL the language sits on — there is no hand-written C
driver layer underneath Silica devices.

> **Risk flagged (see §12): the C backend's "purity" can be cosmetic.** If SIR quietly encodes
> C-isms (host `int`, libc assumptions, UNIX-y I/O), then "emit C first, LLVM later" becomes a trap
> rather than a stepping stone. **Guard:** SIR must be expressible in **LLVM with no libc and no C
> runtime**; C is merely one printer of SIR. Concretely, SIR uses only fixed-width types, explicit
> memory ops, and explicit control flow — nothing that *needs* a C semantic to be meaningful. The
> LLVM path (below) is the proof obligation that keeps the C backend honest.

> **Status (implemented — optimisation level, audit #35 P1-2).** Metal builds default to **`-Os`**
> (size — flash is the scarce embedded resource), not `-O1`. A `--opt <level>` CLI flag overrides it
> (e.g. `--opt 2`, `--opt z`): `backend::opt_override_flag` forms the `-O…` flag and `run()` drops the
> default `-O…` in its favour. Verified (`backend::tests`, and blink text size `-Os` 512 B vs `-O2`
> 552 B); `metal_vs_sim` Renode gate PASS at `-Os`.

The flip side of "C is just a printer" is that the printer must **dodge C's undefined behaviour**,
or the language's guarantees (checked overflow, fixed widths, ordered MMIO) leak away in codegen
(D09). The backend emits a strict freestanding subset:

- **Fixed-width types only** (`uint32_t` &c.) — never `int`/`long`; no reliance on host word size or
  integer-promotion rules.
- **Explicit checked arithmetic** — overflow checks are emitted as explicit compares; the backend
  never *relies on* signed-overflow wraparound (which is UB) and never leaves a trap-on-overflow op
  as a bare `+`.
- **No C bitfields** — register and bit-field access lowers to explicit mask/shift on volatile
  fixed-width pointers (§4.2, D04), because C bitfield layout and access width are
  implementation-defined.
- **Explicit barriers** — compiler barriers and hardware fences are emitted where the ordering model
  (§4.2) requires them, rather than trusting `volatile` alone (which orders volatile-vs-volatile but
  not volatile-vs-ordinary, and implies no hardware fence).
- **No libc, no dynamic initialization, no hidden runtime** — startup is generated (§6.4); there is
  no `__attribute__((constructor))`, no `malloc`, no static initializers that run before the
  generated reset path.

Each of these is also exactly what the LLVM backend (§6.3) does natively, which is why holding the C
backend to them keeps SIR honest instead of letting C-isms calcify.

### 6.3 LLVM backend

The LLVM backend is what makes "replace Zephyr" structurally real: full control of startup, no libc,
custom section placement, and direct lowering of SIR's typed memory ops to LLVM IR. Because SIR is
already target-neutral and below source sugar, the LLVM backend is a second *consumer* of the same
IR, validating §6.2's guard. Nothing in the language design above assumes C semantics; this is
checked in §10's foreclosure audit (LLVM, FFI, multicore all remain reachable).

> **Status (implemented — full metal parity with the C backend).** `backend/llvm.rs`
> (`LlvmBackend`) lowers SIR to **textual LLVM IR**, reachable via `silicac --emit-llvm` (orthogonal
> to `--target`). It is structurally independent of the C path — it shares no code with the C
> printer — so it is the standing proof that SIR is target-neutral and that the §6.2 guard is real
> rather than cosmetic. Two C-isms are absent by construction: the overflow trap (§4.3/SIL-004)
> lowers to `llvm.{u,s}{add,sub,mul}.with.overflow.iN` + a safe-state trap — **not**
> `__builtin_*_overflow` — and the emitted module references **no libc / C-runtime symbol**. On the
> host, `tests/llvm_canary.rs` asserts the IR shape hermetically (no toolchain needed).
>
> On `--target metal-nrf52840` the backend emits a **freestanding** module — `thumbv7em-none-eabi`,
> a generated `.vectors` table, a real `Reset_Handler` (`.data` copy / `.bss` zero, pin directions +
> pull-ups, peripheral config, `sys.start`), and the full reactive runtime — at **parity with the C
> backend**:
>
> - **Scheduler & events:** `every` → a **TIMER1** compare channel per reaction (`@TIMER1_IRQHandler`
>   re-arms `CC += period`); `on <pin>.falling` → GPIOTE/NVIC (`@GPIOTE_IRQHandler`);
>   `SirStmt::Critical` → **BASEPRI** raise/restore.
> - **Yields & buses:** a yielding (bus) reaction → an IRQ-driven segment state machine with
>   cross-yield temps + `__state`/`__retry`/`__faulted` as module globals; `@__BUS_IRQHandler`
>   resumes the owner; **multi-consumer arbitration** (a bounded per-bus waiter queue, priority-
>   ordered, gated on contention) mirrors the simulator oracle. **Claim atomicity (audit
>   2026-07-04 A3):** the claim→kick→owner-assign (and the waiter record) runs under a
>   conditional BASEPRI ceiling (`basepri_max`) at the contenders' max priority on both
>   backends — the unmasked check-then-kick was a TOCTOU race across the contenders' ISRs —
>   with the saved mask restored on every exit. Equal-priority grants tie-break to the
>   **lowest reaction id** on all three consumers (the sim previously used arrival order).
>   **Bus IRQ priority (audit A5):** the LLVM backend now programs the bus-completion line's
>   NVIC IPR byte to the max yielding reaction's ceiling, mirroring C — it was left at the
>   power-on default 0 (unmaskable by any BASEPRI), so a completion could resume a segment
>   inside another reaction's critical section; a canary asserts every enabled IRQ line has
>   an IPR store.
> - **Time, deadlines, watchdog:** `now()` reads a **TIMER2** uptime counter at 1 µs (CAPTURE channel
>   + a software wrap high word; SysTick is retired). The same TIMER2 1 ms tick runs the
>   `within`-deadline and `await` re-check countdowns and serves as the watchdog wake; the idle loop
>   feeds the hardware watchdog only on a clean return to idle.
> - **Faults & safe state:** `@__drive_safe` runs each device's safe sequence; the overflow trap, the
>   `Safe` disposition, and the typestate guard all route through it. `@HardFault_Handler` emits the
>   full Layer-3 decoder (parity with C): the region decode against the shared ownership table plus
>   the fault-time PC→site decode against the per-call-site site map.
> - **Numbers & data:** `ring<T,N>` (backing-store globals), `fixed<I,F>` mul/div (64-bit
>   intermediate, rescale, div0/overflow trap), and runtime `float` on the **FPU** (CPACR enabled at
>   reset; IEEE bits in `iN` bitcast around `fadd`/`fmul`, built `llc -mcpu=cortex-m4
>   -float-abi=hard`) — no soft-float libcalls.
> - **`poll`/`await`:** the non-yielding path carries a Layer-2 fault flow (`poll` a bounded
>   busy-wait, `await` a true frame suspend reusing the bus state machine).
> - **`host_io.print`:** on the host a libc-free inline itoa + raw `write` syscall; on metal, ARM
>   semihosting (`BKPT 0xAB` / SYS_WRITE0).
>
> The gates that hold this honest: `harness/llvm_metal.sh` (boot) and `harness/llvm_metal_sched.sh`
> (scheduler) run the LLVM path end-to-end on Renode, and every shared `harness/*.sh` gate takes a
> `BUILD=llvm` switch that re-runs the whole `sim ≡ metal` check through the LLVM backend — so the C
> and LLVM backends are continuously required to produce identical observable behaviour. Remaining
> follow-ups (shared with the C path): a priority-preserving resume (PendSV rather than the timer-tick
> context), and float comparisons / int↔float conversion / `f64` on the single-precision M4F.
> (The finer per-call-site Layer-3 site map shipped in P7-4 on both backends; see §4.1.)

### 6.4 Generated linker script, vector table, startup, `.data`/`.bss`

The typed hardware model already knows the memory map (flash/RAM origin+size), the IRQ table (from
`needs irq` relations and the interrupt-controller device), and the full static memory budget (§5.3).
Therefore these artifacts are **generated, not hand-written**:

- **Linker script** from `board.soc.memory` regions + computed section sizes.
- **Vector table** from the reset vector + the resolved `on <irq>` bindings.
- **Reset/startup** — set SP, copy `.data` from flash to RAM, zero `.bss`, run device init ops in
  dependency order, enter the scheduler.
- **`.data`/`.bss` init** from the typed statics and pool declarations.

All of these are `comptime` computations (§4.7) over the board type. Hand-editing a linker script is
not a supported workflow; changing the memory map means changing the board type, which re-derives
everything consistently.

### 6.5 Executable register access → MMIO lowering

A leaf device's `regs` lower to MMIO: a field write becomes read-modify-write of the owning register
at `base + offset`, as a volatile access with the register type's ordering. `CR1{ enable = 1,
rxneie = 1 }` lowers to a single load, mask/set, store. Multi-field writes coalesce; single-field
writes to a write-1-to-clear register lower correctly because the *register type* declares its
access semantics. The base address comes from the instance (`usart2 : uart at 0x4000_4400`), so the
same `uart` device type is reused at every instance address with no per-instance code.

### 6.6 Composed-device lowering

A composed op lowers to a **sequence of calls to the substrate device's ops**, which themselves
lower (recursively) until a leaf reaches MMIO. `bme280.read_temp()` → `i2c.read_reg24(...)` →
(controller leaf) register sequence → MMIO, with the `yields` points becoming state-machine
suspension/resume edges in SIR. This is the lowering-level statement of the §3.5 keystone and the
§3.5 caveat: composition is real and zero-HAL, but it is *transactions lowered to MMIO*, not direct
MMIO from the sensor.

---

## 7. Tooling

### 7.1 Host simulation as a first-class mode (incl. macOS & Windows)

Because a device is just `regs` + `ops`, on the host it is a **mock object implementing the same
`ops`** — no MMIO, no OS dependency. The simulator runs the *same* SIR-level program with device
ops dispatched to host models instead of memory-mapped registers. This is feasible **and portable to
macOS and Windows** *only if the runtime contains no UNIX-isms* — which is a first-class constraint
on the runtime, not an afterthought (it is the same constraint that keeps the language
embedded-native). Sim is where you develop blink+button before touching metal, and where CI runs.

The simulator is also the path to learning **graph-aware debug info**: the sim *is* a runtime that
knows full language-level state (which reactions exist, each device's `when` state, every cell's
value), so it is the natural place to prototype the debug model that the on-metal decoder (§5.4) and
the agent (§7.2) consume.

**The simulator is deterministic by default (D19).** "Same SIR-level program" only helps if a run is
reproducible, so the sim defines: a **virtual clock** that advances only when the program would wait
(no wall-clock dependence); **explicit event injection** (inputs, IRQs, bus responses arrive at
scripted virtual-time points, not whenever the host happens to schedule); a fixed, documented order
for simultaneous IRQs matching the scheduler's deterministic order (§5.1, D02); modelled **register
side-effects** (`w1c`/`rc`/reset values from §4.2, D04); and a first-class **fault-injection** API
keyed to each op's declared fault codes (§4.4, D14). Nondeterminism (jitter, random inputs, race
exploration) is available but **opt-in and seeded**, so a failing run is always replayable — which is
what makes the sim usable as CI and as the agent's debug loop rather than a flaky approximation.

> **The fidelity boundary (audit 2026-07-04 C5) — what the sim does NOT model.**  The default sim
> is **zero-time and non-preemptive**: a reaction body executes atomically at one virtual instant,
> so a higher-priority reaction "arriving during" a body runs *after* it — on metal it would
> preempt mid-body.  Consequences: (1) races that the §5.5 auto-criticals exist to prevent are
> invisible to the default sim — parity gates prove *outcomes*, not interleavings; (2) `poll`
> checks its condition once per activation rather than spinning in virtual time; (3) real
> controllers written against actual peripheral maps (e.g. `std/nrf_twi.si`) have **no host
> peripheral model** — their `await`s time out in sim and validation is Renode-only (the abstract
> `i2c_controller` remains the sim-modelled bus).
>
> **DMA / buffer ownership (audit E7 — design note only).**  EasyDMA-style pointer registers
> are confronted on paper in `docs/design-notes/dma-buffer-ownership.md`: `lend` (compiler-only,
> valid solely in `dma_ptr` register stores), hardware-owned flight windows spanning the
> suspension (single-owner buffer cells, statically enforced), compiler-clamped `dma_count`,
> RAM-placement rules, and the Renode-real gate story via the EasyDMA-native nRF models.
> The B6 block-op surface is unchanged — DMA is an implementation strategy of the same
> signature.  Implementation is P9 scope.
>
> **Tickless idle (audit E6, implemented) + the sleep roadmap.**  When the 1 ms TIMER2 tick's
> only consumers are `await`s and `within` deadlines, the tick ISR **self-disarms** once none
> is armed (INTENCLR) and any arming site re-enables it (capture → CC[0]+1 ms → INTENSET) — no
> permanent 1 ms wakeup; `harness/tickless.sh` proves the disarmed window AND awaits resolving
> across re-arms on both backends.  Gating never applies when `now()` (wrap bookkeeping) or a
> watchdog (wfi wake cadence) needs continuous ticks — pinned by tests.  Roadmap: nRF52840
> System ON idle is what `wfi` already gives; deeper states need (1) constant-latency vs
> low-power sub-mode selection, (2) TIMER→RTC migration for µA-class sleep (TIMERs stop in
> deep sleep; RTC runs off LFCLK at 8 µs resolution — a time-base trade the language must
> surface), (3) System OFF + RAM retention integration with the `.noinit` latch for
> wake-from-reset flows.  Each is post-P8 scope.
>
> **Sim assertions (audit E3, implemented):** `expect <cond> at <t>` inside a `sim` block
> asserts CELL state at a virtual instant (evaluated after same-instant reactions); a failed
> expectation renders a caret diagnostic at the source `expect` and fails the run (nonzero
> exit) — gate logic lives in the language, not shell greps.
>
> **The seeded interleaving mode** (`--sim --interleave <seed>`, `sim::run_seeded`) narrows (1):
> same-instant pops are seed-permuted (arrival jitter) and a same-instant **strictly-higher-
> priority** tick/event may preempt a running body at top-level statement boundaries — never
> inside a `critical{}`, which is one statement and atomic by construction.  For a well-formed
> program every seed must produce the same outcome (the auto-criticals guarantee it);
> `tests/interleave.rs` pins both directions — seed-invariance for a protected program, and a
> hand-built unprotected SIR module where seeds DO expose the lost update (proving the mode
> explores real races).

> **Status (audit D1, implemented).** Diagnostics are structured: `Diag { code (SIL-xxx where a
> named design rule applies), severity, span, labels, help }`, rendered as rustc-style caret
> excerpts by default and as JSON via `--error-format=json` (one object per diagnostic with
> file/line/column/span/code/help — the agent-facing form).  Lex errors carry line:col like
> every other stage.  Codes seeded on the named rules (SIL-003 buffer-by-reference, SIL-005
> recursion); the remaining catalogue grows opportunistically.
> **Std imports (audit E1):** `use std.<name>` at top level imports exactly that std file plus
> its STRUCTURALLY-derived dependencies (a device that `implements X` or declares `needs _: X`
> pulls the file defining interface `X` — derived by scanning std, so the compiler core still
> names no peripheral types, §2).  A module with no `use std.*` keeps the legacy
> implicit-global std as deprecated-compat.  Full user-module namespaces remain future work.
> **Parser recovery (audit D2):**
> the parser accumulates every diagnostic in one run, synchronizing to the next top-level item
> keyword after an error — one broken device no longer hides the rest of the file (the strict
> single-error entry remains for embedding).  **Typed-expression unification (audit D3):**
> one inference chain types every expression — binary operations JOIN both operand sides (the
> lhs-only rule missized `let x = a_u8 + b_u64` frame slots to 8 bits), op/fn calls carry their
> declared return types into every width/sign check (the `Flexible` escape valve no longer
> exempts them), and unannotated `let` bindings size from the checked value type while pure
> literals keep width-from-value inference (so `let t = byte + 200` still traps at 8 bits).
> **Perf/scoping batch (audit D4):** `atomic {}` blocks now have a child scope (a `let` inside
> no longer leaks out), and the cell/register-file sharing analyses are one-walk-per-reaction
> (the previous per-name rescans were O(reactions × cells × body) — ~2.3× end-to-end on a
> 2000-cell/200-reaction module, and the quadratic term is gone).  Residual: the resolver's
> save/restore arithmetic-context state remains (hygiene, not soundness — post-D3 the types it
> propagates are computed by the unified inference).
> **Paper-cuts batch (audit D5):** things that silently did the wrong thing now diagnose —
> comparison chaining is a parse error (`a < b < c` parsed as `(a<b) < c`); UTF-8 string
> literals decode correctly (multi-byte chars were Latin-1-mangled); `?` on a non-op errors;
> container capacities must const-fold (non-const N silently became capacity 0) and B3 consts
> now work as capacities; a typo'd `needs` wiring errors at the instance (it was silently
> dropped); constant needs values (`addr = 0x76`) wire as `NeedVal::Const`; named op-call
> arguments are rejected instead of dropped; non-const interface/provides property values
> error instead of vanishing from the `where` environment.
> **Container ergonomics (audit D6):** every container now carries its checked-idiom
> predicates — `ring.is_empty()/is_full()`, `pool.is_full()/is_empty()` (new) alongside
> `count()/cap()`, and `buffer/array.len()` with B1's `if` for bounds-checked access
> (`if i < a.len() { a.set(i, v) }`).  `pool.alloc()` keeps the bounded sentinel (= `cap`)
> rather than growing a fault surface: containers are not fallible device ops, and the
> sentinel is testable before OR after the call (`if !p.is_full() { … }`).  Container cells
> may omit the dead `= 0` initializer (`cell r : ring<u32, 4>`); scalars still require one.

### 7.2 Graph-aware debug info

The debugging goal: debug info carries the **reactive graph + device state**, so an
agent (or a human) debugs at the *language's* abstraction level — "reaction `pump_ctrl` is yielded
awaiting `i2c` while `valve` is `closed`" — rather than at register/PC level. The same tables that
power the Layer-3 fault decoder (§5.4) power this. Where useful, Silica leverages existing **MCP
servers** for GDB, serial, and logic-analyzer (Saleae) access, plus Cortex-M fault-register
knowledge, so the agent can correlate language-level state with bus traces and trap registers.

### 7.3 MCP / agentic integration

The structured-truth design (§2, §3.6) means an agent edits via **typed structured edits** (`set`/
`extend`/`remove`) validated the same way code is, not by emitting text diffs that may merge into
nonsense. The overlay mechanism is the agent's edit API. Combined with graph-aware debug info, the
agent's author→edit→debug loop runs entirely at the language's abstraction level.

### 7.4 Standard library as the agent's idiom corpus

The std lib is *also* the agent's worked-examples corpus — designing it **is** designing the agent's
idioms. Minimal v1: pool/arena allocator, ring buffer, fixed-capacity collections, fixed-point math,
and the canonical device types `uart`, `gpio`, `i2c`, `spi`, `timer` (and the interfaces they
implement). Every std-lib device is built from datasheets (§8), is un-privileged (§2), and
demonstrates one pattern cleanly, because the agent will learn the language *from these files*.

> **Status (implemented — escape-hatch metric, audit #35 P2-2).** Risk #4 said to *measure* how often
> escape hatches appear in the idiom corpus rather than assert it. `backend`-free `metrics::
> count_escape_hatches` (token-based, comment-safe) counts the strictness escape hatches — `<expr> as
> <type>` casts, the `+%`/`+|`/… wrap-sat ops, and (forward-compat, 0 today) `.raw`/`.le`/`.be` — and
> the `escape_audit` bin + `harness/escape_hatch_audit.sh` report them per file. Baseline: corpus
> total **11** (9 casts, 2 wrap/sat), with the **std lib at just 1** (the bme280 compensation cast).
> `tests/escape_hatch.rs` gates the std lib at ≤ 3 so a regression toward "escape-hatch everywhere"
> fails CI — a concrete, deterministic proxy for the agentic-native goal. **Agentic-eval harness
> (audit #35 P7-7a, risk #5).** The static corpus metric is now wrapped in a task runner: `eval::`
> loads an **author/edit/debug** task set from `crates/silicac/evals/` (each task a `prompt.md` +
> reference `solution.si`, plus a `before.si` for edit/debug) and `evaluate()` scores a *candidate*
> solution — does it compile (lex→parse→resolve), how many escape hatches does it use, and (for a
> debug task) was the `before` genuinely broken?  The `agentic_eval` bin + `tests/agentic_eval.rs` run
> the committed reference solutions (all compile; one legitimate `as u8` cast total) as the baseline.
> **Remaining (P7-7b):** run it on real agent output and report the `.raw`/escape-hatch frequency vs.
> this baseline.

### 7.5 Self-versioning

The spec, the std lib, and the agent-facing guidance **version together** (cf. version-matched
skills), so an agent never generates against a language version that no longer exists. A program
declares the language version it targets; the toolchain and the agent guidance for that version are
retrievable as a matched set. This is a correctness mechanism for agentic use, not just hygiene: it
removes "the model is writing valid v0.3 against a v0.5 compiler" as a failure mode.

---

## 8. Zephyr interop — port the facts, not the framework

**Goal (facts):** harvest Zephyr's DTS/bindings as a hardware-validated database of base addresses,
IRQ numbers, and clock topologies — free breadth, a bounded problem, and a good agentic task. A
mechanical **DTS→Silica transpiler** reads `.dts`/`.dtsi` + bindings and emits `board`/`soc` types
(§3.3): nodes with `reg`/`interrupts`/`clocks` become typed instances with `at`/`needs irq`/`needs
clock`; `compatible` strings map to Silica device types where one exists, and to a `raw`-backed
stub where one does not yet — **and every stub emits a diagnostic, never a silent pass-through**
(D10). The transpiler validates against the Silica type system, so a fact that does not type-check
(an IRQ with no controller, a clock with no source) surfaces as a diagnostic too.

**The transpiler runs the target's C preprocessor as phase 1 — and this does *not* violate the
no-preprocessor rule (Gemini SIL-007).** Real `.dts`/`.dtsi` lean on `#include`, `#define`, and
macro arithmetic, so the DTS *ingestion pipeline* is two-phase: `[raw .dts/.dtsi] → cpp -nostdinc
-undef -x assembler-with-cpp → [flat preprocessed DTS] → Silica DTS parser → [board .si AST]`. The
key distinction: §3.1 bans a preprocessor in **Silica source**; here `cpp` is run over **foreign
input** by an import tool, exactly the way one runs a parser over any other external format. Nothing
preprocessed survives into `.si` — the output is plain typed `board`/`soc` AST. This keeps the rule
("no include-order or macro semantics in the language") intact while acknowledging the reality that
the corpus we are harvesting *is* macro-laden.

**The DTS facts are much more than reg/irq/clock, so the supported subset is defined explicitly
(D10).** DTS also encodes `pinctrl` (pad mux — needed even for blink, §16/D16), `resets`, power
domains, GPIO flags, `interrupt-parent` chains, `#address-cells`/`#size-cells`, `aliases`, `chosen`
nodes, flash partitions, DMA channels, and bus-specific properties. The Phase-2 transpiler declares,
per property, whether it is **ingested** (mapped to a typed relation — `reg`, `interrupts`,
`clocks`, `pinctrl`, `resets`, power domains, GPIO flags, `interrupt-parent`, DMA channels, flash
partitions, `aliases`/`chosen`), **interpreted-then-discarded** (the cell-size meta-properties), or
**explicitly rejected with a diagnostic** (anything not yet modelled). The rule mirrors §2: *DTS is
data we ingest* — but ingestion is a typed, diagnosed mapping with a known coverage list, not a
best-effort scrape that silently drops what it does not understand.

**Non-goals (framework), explicitly.** Silica does **not** port: `DEVICE_DT_DEFINE` and the device
init-object model; init levels/priorities; function-pointer driver dispatch; Kconfig conditional
compilation. These encode the C/UNIX driver mental model and would quietly turn Silica into a skin
over Zephyr. Drivers are designed from **datasheets** — the real `regs`/`ops` source of truth — which
dovetails with a future datasheet-extraction pipeline. The line is sharp: *DTS is data we ingest;
the driver framework is a model we reject.*

> **Status (audit E5 — the SVD companion).** An `svd_import` binary (`silicac::svd`) reads a
> CMSIS-SVD subset (peripherals → registers → fields, `bitOffset`/`bitWidth` and `bitRange`
> forms) and emits Silica `device` declarations with `regs` blocks — topology comes from DTS,
> register maps from SVD.  The emitted text must PARSE as Silica (round-trip-tested); anything
> outside the subset (`derivedFrom`, `<dim>` arrays, non-8/16/32-bit registers) is a commented
> stub or a skip PLUS a diagnostic (§8/D10 — never a silent scrape).  Access/reset semantics
> (side effects, `w1c`) are not in SVD's subset and must be curated by hand — stated in the
> generated header.
>
> **Status (MVP — audit #35 P7-8a/b).** A `dts_import` binary (`silicac::dts`) parses a **flat** `.dts`
> subset and emits a `board`/`soc` skeleton. **Ingested:** the `model` → board name; the `soc` node's
> `compatible` part → soc name; `memory` nodes' `reg` → memory regions; a `clock-frequency` → the
> `clocks` block; `leds`/`buttons`/`keys` groups' `gpios = <&ctrl pin flags>` → typed pin bindings
> (`<label> : <ctrl-type>.pin = <ctrl>.pin(N) as output/input [pulling up/down]`, direction from the
> group and pull from the gpio flags); and device nodes' `compatible` → device instances. The
> `compatible`→type mapping is **data-driven from the std-lib `device` names** (never a hardcoded
> table — the compiler core stays free of peripheral names, §2); an unmatched `compatible` becomes a
> **commented stub *and* a diagnostic** (§8/D10 — no silent drops). The committed
> `crates/silicac/dts_examples/nrf52840dk.dts` **round-trips the real `nrf52840_dk` board**
> (`examples/blink_button_nrf52840.si`): soc + memory + 64 MHz clock + the `gpio0` instance + both LED
> and button pin bindings, all reconstructed from the DTS. **Remaining:** the `cpp` ingestion phase,
> `interrupts`/`interrupt-parent` chains, `pinctrl` pad-mux, and typed validation of the emitted board.

---

## 9. Open questions — recommendations & tradeoffs

### 9.1 Suspendable handlers?

**Recommendation: yes, but as run-to-completion *between explicit yield points* (§5.2).** A handler
never blocks the scheduler; it completes or `yields`, and suspension is visible in the op type.
**Why:** the device-composition keystone (§3.5) makes slow bus transactions first-class, and
busy-blocking on them under strict RTC starves the system. **Tradeoff:** requires the Embassy-style
state-machine transform in the compiler (§6.1) and creates reentrancy that the atomicity construct
(§5.5) must cover. Strict RTC would be simpler to compile and analyze, but would either forbid
composed slow-bus devices or force busy-waiting — both unacceptable given the long-term ceiling.
The chosen middle keeps each *segment* RTC-simple while making suspension explicit and typed.

### 9.2 Time as a type?

**Recommendation: yes — distinct `duration`/`instant`, unit-safe, with the representation chosen for
later WCET/deadline reasoning (§4.5).** **Why:** unit errors (`now() + 5`) become type errors at
zero runtime cost, and the tick domain falls naturally out of the typed clock topology. **How deep:**
ship unit-safety now; do **not** ship full WCET now, but **foreclosure-check** it — the
RTC-between-yields model makes the analyzable unit a handler segment (straight-line + bounded loops),
so WCET annotations can attach later without redesign. **Tradeoff:** distinct time types add a little
ceremony and some conversion friction at boundaries (you must say `.le`/`.be`, you must construct
durations from typed literals); the payoff is that an entire class of timing bugs is unrepresentable
and the door to schedulability analysis stays open.

### 9.3 Atomicity / interrupt-safety?

**Recommendation: a language construct — typed `cell`s with compiler-computed critical sections via
a priority-ceiling protocol (§5.5).** **Why:** the static reaction↔cell graph lets the compiler mask
*exactly* the racing interrupts for the *shortest* span — strictly better than a hand-written
`disable_irq` hammer, and it cannot be forgotten. The reactive model has room for this as a language
feature precisely because the full set of reactions and their priorities is static. **Tradeoff:**
the compiler must do the access-graph + ceiling analysis (modest), and shared state must be declared
as `cell` rather than an ordinary variable (a small, deliberate friction that makes sharing
visible). Manual critical sections are rejected as the default footgun; a `raw` escape exists for
the exotic case but is opt-in and greppable.

### 9.4 Compile-time evaluation?

**Recommendation: a bounded, total `comptime` sublanguage (§4.7).** **Why:** computed register
divisors, generated LUTs/tables, computed addresses, and — critically — **pool sizes** all need
compile-time computation; and the linker script/vector table/`.data`/`.bss` are themselves comptime
derivations of the board type (§6.4). **Interaction with the memory model:** `comptime`-ness is
exactly what keeps the model statically sized — a pool's `N` must be a comptime value, so allocation
remains analyzable. **Tradeoff:** keeping `comptime` *bounded* (no Turing-complete compile-time
computation) costs some expressiveness versus Zig-style unrestricted `comptime`, but unbounded
compile-time evaluation undermines the "statically knowable" promise and complicates the agentic
analysis. Bounded is the right call for the toy and does not foreclose loosening later.

### 9.5 Content-addressed code?

**Recommendation: confirm the lean — boring, regular *text* source now; content-addressing NOT
foreclosed.** **Why now:** text is what agents, humans, diff tools, and editors already handle; the
grammar is deliberately structured-edit-friendly (named entities, no positional refs, no
preprocessor) so the *benefits* of content-addressing (precise edits, stable identity) are largely
available without paying its tooling cost. **What keeps it un-foreclosed (the hard rule):**
**semantic identity must never depend on textual position or file layout.** Every entity is named;
overlays address named paths (§3.6); there is no include-order or preprocessor semantics. Given that
invariant, moving to a content-addressed store later is "change the storage/identity layer," not
"change the language." **Tradeoff:** we forgo, for now, the Unison/Zero benefits (no broken
references, trivial renaming, perfect caching); we accept ordinary text tooling's weaknesses in
exchange for ubiquity and simplicity. The invariant above is the entire cost of keeping the option
open, and it is cheap, so we pay it.

### 9.6 First prototype slice?

**Recommendation: build the `on`/`every` reactive core first**, in sim then on metal. **Why:** of
{effect/platform boundary, temporal reactive core, agent edit surface}, the reactive core is the
most *novel and instructive* — the declarative-hardware half is largely solved by the Devicetree
rework (§3.3/§3.6), and the agent edit surface (overlays) rides on the type system the core forces
us to build. Building the core first also surfaces the §5.2/§5.5 decisions against real code early,
where they are cheapest to revise. **Concrete minimal milestone:** *blink + button on one open
board, in sim then on metal, via the C backend* — `every 500ms` toggling an LED and `on
button.falling` toggling it too, with one shared `cell` exercising the atomicity construct. This
touches `gpio` and `timer` devices, the scheduler, the C backend, and generated startup/linker — a
true end-to-end vertical slice. **Tradeoff:** leading with the core defers the agent-edit and
FFI/platform-boundary stories, but those are additive over the core rather than foundational, so the
ordering minimizes rework.

---

## 10. Deferred — not foreclosed (register)

For each: it is *safe to defer* and *kept structurally possible* by an existing decision. None is
barred by the type system or memory model.

| Deferred capability | Safe to defer because… | Kept possible by… |
| --- | --- | --- |
| **Filesystem** | A toy needs no persistence; large surface, low novelty now. | It is a state machine over a block `device` — the same composition as SD-over-SPI (§3.5); buffers are bounded pools (§5.3). |
| **Networking / TCP-IP** | Full IP is huge; near-term we only need a protocol state machine (MQTT-SN/BLE-GATT), Golioth's layer. | Bounded-pool allocation (§5.3) covers reassembly/retransmit buffers; a NIC is an external `device`; protocol = a reactive state machine (§5.1). |
| **REPL / shell** | Not needed to prove the core; additive. | It is additive over the live object model; the external-DSL + simulator (§7.1) lineage already implies an interactive driver. |
| **FFI / calling C** | No vendor blobs in the toy's open-hardware scope. | Capabilities (§4.1) give a *clean typed boundary*; an `extern` device/op is a capability-gated edge, not a contaminating hole. SIR (§6.1) already separates language from target. |
| **Bootloader / DFU / OTA** | Out of scope for blink-class goals. | It is "a device that rewrites flash" — a flash `device` with `ops` (§4.1); generated startup (§6.4) already owns the memory map. |
| **Richer observability (metrics/trace UI)** | Manual printf is rejected; we want it *derived*, which needs the graph first. *Note (D13): a **minimal** structured trace ring is now Phase 0/1 (§11), not deferred — only the richer tooling is.* | It is **derived** from the reactive graph + graph-aware debug info (§7.2): events are structured (device+op+code), rendered host-side (no on-device text, §4.3). |
| **Multicore (AMP/SMP), DMA, cache coherency** | Single-core blink needs none of it. | DMA = "a device that does work asynchronously" → the same async/`yields` device shape as a completion event (§5.2); cores are capability boundaries (§4.1); SIR/LLVM (§6.3) does not assume single-core. |
| **MPU/NPU/DSP coprocessors** | Exotic; not needed to prove the model. | A coprocessor = hand-off + completion event → async-device shape (§5.2); access is capability-gated (§4.1). |
| **Secure enclaves / confidential computing** | No security model in the toy. | "A core with a capability boundary" — motivates keeping capabilities-in-the-type clean (§4.1); adding a boundary is a new capability, not a type-system retrofit. |

The recurring pattern is intentional: **almost every deferred item is an instance of the
device-composition keystone (§3.5), the bounded-pool memory model (§5.3), or the capability model
(§4.1)** — the three things designed conservatively up front precisely so the feature list can stay
short without foreclosing the ceiling.

---

## 11. Roadmap

Phases 0, 1, and 3 are **done** and Phase 2 is largely done; Phase 4+ stays demand-ordered. The
blow-by-blow record of every feature cluster (A–F, then P0–P7) — each its own branch + PR behind a
hard `cargo test` + Renode gate — lives in [`completion-backlog.md`](completion-backlog.md). The
summary:

**Phase 0 — first slice (the reactive core). _Done._** Runs **blink + button on one open board, in
sim and on metal** (§9.6): minimal grammar + parser; `device`/`board`/`program`/`on`/`every`/`cell`;
the leaf `gpio` and `timer` device types; the atomicity construct (§5.5); SIR + the C backend
(§6.2); generated startup/linker (§6.4); the host simulator (§7.1). Plus the two items the review
(D16/D13) correctly pulled forward because blink-on-metal needs them: a **minimal pin/pad model**
(pad mux, pull, direction) with **duplicate pin ownership a compile error**, and a **structured
trace ring buffer** (fault code, handler/device/event id, tick timestamp; text rendered host-side,
no on-device strings, §4.3 — status: the `.noinit` fault RECORD and its boot-time decode shipped
with P8-A6; **the on-metal ring shipped with P8-E4** — 32 × (µs timestamp, kind, arg) words at
`__trace_ring`/`__trace_idx`, recording reaction fires (fresh fires only for yielding reactions),
fault dispositions, safe-state entries, and timer catch-ups on BOTH backends; the host renders
(`harness/trace_ring.sh` reads the ring back from Renode RAM).  Timestamps read TIMER2 CAPTURE
and are 0 when no tick timer runs). The identical program runs in sim and on
the nRF52840, the LED blinks,
the button reaction shares one `cell` with the timer without a manual critical section, and a forced
fault shows up as a decoded trace record.

*Phase-0 validation matrix — the machine-checkable acceptance gates, now CI assertions:* (1) **no
dynamic allocation** — `.bss` + `.data` + computed pool/frame/stack sizes fit the program's RAM
footprint, with the stack bound *measured* from the toolchain call-graph (§5.3); (2) **deterministic
pin muxing** — two bindings to one physical pad is a *static error* (§3.3); (3) **barrier
insertion** — the emitted code carries the required `__DSB()`/`__DMB()`/`__ISB()` fences around each
register-write block and before IRQ enable (§4.2, §6.2).

**Phase 1 — composition + faults. _Done._** Interfaces, the `i2c`/`spi` controller leaf devices,
composed sensors (a BME280 over I²C with datasheet fixed-point compensation, a BMP280-style sensor
over SPI, §3.5), `yields`/suspension lowering (a real IRQ-driven state machine on metal, §5.2), and
the three-layer fault model incl. safe-state and the **scheduler-fed hardware watchdog** (§5.4–§5.6).
The keystone is proven against real silicon (Renode) on a genuinely awkward part (clock-stretching,
`w1c`/`pop_on_read` registers), per risk #7 (§12); multiple consumers sharing one bus are
priority-arbitrated with a bounded wait queue.

**Phase 2 — agent edit surface + facts. _Largely done._** Typed overlays (§3.6, compile-time
`set`/`remove`), `when`-typestate (§4.1), and the **DTS→Silica importer** (§8, an MVP that
round-trips a flat Devicetree subset into a `board`/`soc` skeleton via the `dts_import` tool) are
built. Remaining: the importer's `cpp` ingestion phase and interrupt/pinctrl coverage, graph-aware
debug info v1 from the simulator (§7.2), the agent overlay-edit *API* surface, and self-versioning
(§7.5).

**Phase 3 — LLVM backend. _Done._** A second consumer of SIR (§6.3) at **full metal parity** with
the C backend, validating the C-purity guard and making the "replace Zephyr" path structurally real.
No language changes were needed — the proof that none were.

**Phase 4+ — deferred items, demand-ordered.** Pull from §10 as real projects need them (protocol
state machine → flash/DFU → filesystem → richer observability), each as an *instance* of an existing
mechanism rather than a new one.

---

## 12. Biggest risks / where this could go wrong

Honest failure modes, roughly in order of how much they would hurt:

1. **The device-composition model proves inexpressive.** This is the keystone (§3.5); if real
   stacked devices (a sensor whose driver needs interleaved reads/writes with timing constraints, a
   bus with clock-stretching, an SD card's command/data state machine) don't fit "ops as transactions
   over a substrate," much of the design unwinds. *Mitigation:* prove it early (Phase 1) against
   genuinely awkward parts, not just a clean I²C temperature sensor; keep the `raw` escape and the
   `yields` model flexible. This is the single highest-leverage risk and the reason composition is
   designed first.
2. **The C backend's purity is cosmetic (§6.2).** If SIR absorbs C/UNIX semantics, "C now, LLVM
   later" becomes a tar pit and the embedded-native promise leaks. *Mitigation:* hold SIR to "must
   lower to LLVM with no libc"; treat the Phase-3 LLVM backend as a *standing proof obligation*, and
   ideally stub a thin LLVM lowering early to catch leakage before it calcifies.
3. **Scope creep toward becoming an RTOS too early.** The "replace Zephyr" ceiling is a foreclosure
   constraint, not a v1 target; chasing networking/filesystem/multicore before the core is solid
   would collapse the toy under its own weight. *Mitigation:* the §2 scope-vs-foreclosure rule and
   the §10 register exist precisely to let us say "deferred, and here's why it's still possible"
   instead of building it now.
4. **The overflow/units/no-text strictness becomes friction that pushes users to escape hatches.**
   If `raw`, `+%`, and explicit endianness are needed constantly, people route around the type
   system and the guarantees evaporate. *Mitigation:* make the *common* path ergonomic (good
   defaults, typed literals, fixed-point that "just works"), and measure how often escape hatches
   appear in the std lib — if the corpus is full of `.raw`, the defaults are wrong.
5. **Agentic-native is asserted, not validated.** "Good for agents" is a hypothesis until an agent
   actually authors/edits/debugs non-trivial Silica and we measure it. *Mitigation:* treat the std
   lib as the idiom corpus (§7.4) and the overlay API as the edit surface (§7.3) from Phase 2, and
   run real agentic loops against them as an evaluation, not a vibe. **Status (audit #35 P7-7a/b):**
   the agentic-eval harness (`silicac::eval`, §7.4) is built and *run on real agent output* — an
   author/edit/debug task set scored by the runner. The committed report (`crates/silicac/evals/
   REPORT.md`, regenerable via `cargo run --bin agentic_eval -- --report`) records the result: **4/4**
   agent submissions compile, **`.raw` frequency 0**, and total escape-hatch use is **1** (the single
   truncating `as` cast the debug task legitimately calls for) — i.e. the agent stays at the language's
   abstraction level rather than routing around the strictness defaults. Still a small task set;
   broadening it (more, harder programs; multiple agents) is the ongoing work.
6. **The "no privileged built-ins" purity costs more than it's worth.** Forcing `gpio`/`uart`/NVIC
   through the same `device`/`ops` machinery as exotic parts could make common things verbose.
   *Mitigation:* let the std lib carry the verbosity once so user code stays terse; revisit only if
   the common path is genuinely painful — but do not introduce a two-tier system, which would
   reintroduce exactly the "built-ins can do what your code can't" problem the design rejects.
7. **The embedded-correctness surface is large, and a clean abstraction can hide a wrong one.** The
   parts that make this a real embedded language — the register access model (§4.2), bus arbitration
   (§3.5), scheduler/queue semantics (§5.1), cell-across-yield rules (§5.5), time conversion and
   overrun (§4.5), stack accounting (§5.3), and the C-UB-free backend subset (§6.2) — are each a
   place where an elegant surface can quietly encode incorrect hardware behaviour (a clobbered
   `w1c` bit, a reordered DMA arm, a torn cell, drifting periods). This whole class is what an
   external review (the GPT-5.5 pass that prompted §§4.2/5.1/5.5/6.2 revisions) flagged as the
   biggest gap. *Mitigation:* treat these as **normative** parts of the spec, not prose; validate
   each against a genuinely awkward real part in Phase 0/1 (clock-stretching bus, w1c/rc status
   registers, an overrunning periodic) rather than only the clean happy path; and keep the simulator
   (§7.1) modelling the nasty side-effects so they are exercised in CI, not discovered on metal.

---

*End of design draft. This document versions with the language: spec, std lib, and agent-facing
guidance move together (§7.5).*
