# Control Flow & Functions

Silica's straight-line core (audit 2026-07-04, cluster B) grew the four
constructs every real driver needs — each designed so the static WCET and
stack analyses stay exact.

## `if` / `else if` / `else`

The plain conditional. Arms are blocks; there is no ternary form.

```si
every 100ms {
  if mode == 2 {
    fast = fast + 1
  } else if mode == 1 {
    slow = slow + 1
  } else {
    idle = idle + 1
  }
}
```

Typestate interacts soundly: a `become` inside one arm only *proves* a state
at the join if **every** path establishes it (the branch meet is the
intersection of per-arm device states — see
[Devices, Interfaces & Capabilities](../types/devices.md)).

## `for` — the bounded loop

```si
for i in 0..5 { sum = sum + i }      // 0,1,2,3,4
for j in 1..=3 { sum = sum + j }     // inclusive end
```

Both bounds must be **compile-time constants** (literals or [`const`
items](../types/literals.md)), so the trip count is static: WCET is
`count × body`, the stack bound is unaffected, and trip counts above 65 536
are rejected. The induction variable is body-scoped (shadowing an outer
binding neither clobbers nor leaks), and the body may not suspend — loops
are straight-line bounded.

## `const` — named compile-time constants

```si
const BME280_ADDR     = 0x76
const BME280_REG_TEMP = 0xFA
const T0              = 21216.0     // a fixed-point decimal constant
const WINDOW          = 4
```

Top-level; int / bool / duration / fixed-decimal kinds; folded in declaration
order (a const may reference earlier consts). Consts work in expressions, as
`for` bounds, and as container capacities (`ring<u32, WINDOW>`). A decimal
const scales at each use site exactly like writing the literal — which is how
the std `bme280` names its calibration coefficients instead of sprinkling
magic numbers.

## `fn` — pure functions

```si
const V_MAX = 90

fn clamp(v: u32) -> u32 {
  if v > V_MAX { return V_MAX }
  return v
}
```

A `fn` is **pure by construction**: its scope contains only its parameters
and global consts — cells, registers, and devices are simply not visible, so
impure access is an undefined-variable error (and `become`/`await` are
rejected at declaration). Calls are inlined per site, recursion is banned
(the worst-case stack stays bounded), and early `return` works at any
nesting depth. Functions are callable from reactions *and* from device op
bodies — the datasheet-`compensate()` shape.

## What deliberately does not exist

`while`/unbounded loops (unbounded WCET), user pointers and address-of (see
the [DMA design note](https://github.com/silica-lang/si/blob/main/docs/design-notes/dma-buffer-ownership.md)),
recursion, and comparison chaining (`a < b < c` is a compile error — write
`a < b and b < c`).
