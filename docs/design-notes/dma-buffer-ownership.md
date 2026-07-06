# DMA & buffer ownership — design note (D03, audit 2026-07-04 E7)

**Status: design note only.  Nothing here is implemented; implementation is
P9 scope.**  This note exists because EasyDMA-style pointer registers are the
first hardware feature that genuinely stresses Silica's "no pointers, no
aliasing, static everything" core — better to confront it on paper now than
to discover the model breaks when a real driver needs it.

## The problem

Modern peripherals (nRF52 EasyDMA, STM32 DMA streams, SAM PDC) do not move
bytes through a data register; they take a **RAM address + count** and bus-
master the transfer themselves:

```si-sketch
// (sketch: what an EasyDMA UARTE looks like in raw register terms)
device uarte {
  regs {
    RXD_PTR    : reg32 at 0x534 access rw {}   // a RAM ADDRESS — the problem
    RXD_MAXCNT : reg32 at 0x538 access rw {}
    RXD_AMOUNT : reg32 at 0x53C access ro {}
    TASKS_STARTRX : reg32 at 0x000 access wo {}
    EVENTS_ENDRX  : reg32 at 0x110 access rw {}
  }
}
```

Silica has **no address-of operator, no pointer type, and no aliasing** — by
design (§5.3): every byte of RAM is statically owned, and the whole§4/§5
soundness story (criticals from a static access graph, WCET from static
code) rests on it.  A `RXD_PTR` register punches four holes at once:

1. **Minting an address.**  Something must turn a buffer into a number the
   register accepts, without giving programs pointer arithmetic.
2. **Aliasing during flight.**  From `TASKS_STARTRX` until `EVENTS_ENDRX`,
   the PERIPHERAL owns the buffer.  A reaction that reads it mid-flight
   observes torn data; one that writes it corrupts the transfer.  The
   compiler's access-graph analysis knows nothing about this hardware-held
   reference — it is invisible aliasing, exactly what the language forbids.
3. **Lifetime.**  The buffer must outlive the transfer.  Silica cells are
   static, so lifetime is trivial — but only if the lent thing is a CELL:
   frame temporaries (which live in a reaction frame that resets on
   disposition/retry, A16) must never be lendable.
4. **Placement.**  EasyDMA reads Data RAM only: a flash-resident constant
   as a TX source silently transfers garbage on real silicon (a classic nRF
   bug).  The type system must know which memory a value lives in.

## The design (proposed)

### Principle: DMA is an implementation detail of the SAME op surface

B6 already fixed the language surface: `op read_block(addr, reg,
rx: buffer, n) yields` passes a buffer cell **by reference** through
composition, and one suspension moves the whole frame.  A DMA controller
implements the *identical signature* — callers cannot tell FIFO-drain from
EasyDMA, which is the point (§3.5: composed devices are substrate-blind).
No new call-site syntax.

### 1. Minting: `lend` is compiler-only, register-classified

A new register-field classification marks pointer registers:

```si-sketch
RXD_PTR    : reg32 at 0x534 access rw dma_ptr    // accepts ONLY a lent buffer
RXD_MAXCNT : reg32 at 0x538 access rw dma_count  // compiler-paired with the lend
```

Inside a device op body, the ONLY expression assignable to a `dma_ptr`
register is `lend <buffer-param>`; the compiler emits the address.  `lend`
of anything else — a local, an int, arithmetic — is a compile error.
`dma_count` registers accept only the compiler-clamped count
(`min(n, cap)`), never a raw user expression, so MAXCNT can never exceed
the lent buffer (the nRF buffer-overrun class).  Programs never see the
address as a value: `let p = lend rx` is an error — `lend` exists only in
`dma_ptr` store position.

### 2. Flight ownership: the lend spans suspension, statically

A lend begins at the `dma_ptr` store and ends at the op body's next
resume point (the `await` on the END event).  Between them the buffer is
**hardware-owned**:

```si-sketch
op read_block(addr: u32, reg: u32, rx: buffer, n: u32) yields {
  RXD_PTR    = lend rx          // ← rx becomes hardware-owned
  RXD_MAXCNT = n                //   (compiler clamps to rx.cap)
  TASKS_STARTRX = 1
  await EVENTS_ENDRX == 1 within 50ms else fault timeout
                                // ← rx returns to program ownership
  STOP = 1
}
```

Enforcement is static and cheap because op bodies are straight-line (§5.2):
between the lend and the await, any access to `rx` in the SAME body is a
compile error.  The dangerous aliasing is OTHER reactions touching the cell
mid-flight: the buffer cell joins the A13-style shared-resource analysis
with a new rule — a cell that is ever lent gets a **flight flag**; the
compiler wraps peer accesses in a guard (or, stricter and simpler v1:
a buffer cell passed to a DMA op may not be touched by any OTHER reaction
at all — single-owner enforced at compile time, no runtime cost, and it
matches how real drivers use DMA buffers anyway).

Dispositions interact: a `retry` that re-runs the handler while the
peripheral still owns the buffer would double-lend — the resolver must
force the op's fault path through the peripheral's STOP task first
(a `safe reclaim` obligation, mirroring D05's bounded safe ops).

### 3. Lifetime & placement

- Only **cells** are lendable (statics, in RAM by construction).  Buffer
  parameters already resolve to cells by B6's by-reference rule, so this
  falls out for free; a hypothetical future stack buffer must be rejected.
- The linker script already places all cells in Data RAM — placement is
  safe today.  If flash-resident `const` tables become lendable TX sources
  later, `lend` must check the SECTION, not just the type.
- Cortex-M4 (no dcache): a `DMB` before the kick and after the END event
  suffices — the §4.2 barrier machinery already does this shape.  A future
  M7 port needs clean/invalidate calls in the same two slots; the note is
  the reminder that `lend`/reclaim are where they belong.

### 4. Sim & gate story

The sim models a DMA op the same way it models B6 block reads: fill/drain
at completion time, one suspension (the §7.1 boundary already covers "no
mid-flight partial state").  The Renode gate story is REAL from day one:
Renode's nRF52840 UARTE/SPIM/TWIM models are EasyDMA-native, so the C3
methodology (real peripheral model + real sensor) extends directly —
`RXD_PTR` gets a real RAM address and Renode's model genuinely bus-masters
into it.

## What this buys / what it costs

Buys: zero-copy transfers, the real driver idiom for every modern nRF/STM32
peripheral, and it keeps all four language invariants (no user pointers, no
invisible aliasing, static ownership, static WCET).  Costs: one new register
classification, one keyword valid in exactly one position, a flight rule in
the sharing analysis, and a reclaim obligation on fault paths.  No surface
changes for callers.

## Deferred questions (P9)

- Double-buffering (`EASYDMA` list mode / ping-pong): likely two lends with
  an epoch flip at each END event — needs the flight flag to be per-buffer,
  not per-op.
- Scatter/gather lists: out of scope until a real driver demands it.
- `AMOUNT` (short reads): expose as the op's return value (`-> u32`), never
  as a raw register read from the caller side.
