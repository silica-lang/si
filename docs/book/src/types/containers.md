# Bounded Containers

All storage in Silica is static (§5.3): the four container types are
fixed-capacity cells, counted in the RAM budget at compile time, with
**defined** out-of-range behavior (never UB) and predicates for every
checked idiom. Container cells may omit the initializer — they start
empty/zeroed by definition:

```si
cell log     : ring<u32, 8>        // bounded FIFO
cell frame   : buffer<6>           // raw bytes
cell samples : array<u16, 4>       // element-typed, indexed
cell slots   : pool<u32, 2>        // handle-allocated
```

## `ring<T, N>` — bounded FIFO

`push` (overwrites the oldest when full), `pop`, `len()`, `is_empty()`,
`is_full()`. Checked idiom: `if !log.is_full() { log.push(v) }`.

## `buffer<N>` — raw bytes

`set(i, v)` / `get(i)` / `len()`; out-of-range reads are 0, writes are
no-ops. Buffers pass **by reference** into bus ops (`rx: buffer` parameters)
— the [block-transfer](../language/composition.md) destination.

## `array<T, N>` — element-typed storage

Like `buffer` but with 1–8-byte scalar elements (`u64`, `fixed`, `instant`
values survive intact). `set`/`get`/`len`; with `for` and `if` this is the
lookup-table / sample-window workhorse:

```si
let sum = 0
for i in 0..4 { sum = sum + samples.get(i) }
avg = sum / samples.len()
```

Bounds-checked access is spelled directly: `if i < a.len() { a.set(i, v) }`.

## `pool<T, N>` — handle allocation

`alloc()` returns a slot handle, or the **sentinel `cap`** when exhausted (a
defined, testable value — containers are not fallible ops, so exhaustion is
a predicate, not a fault): `if !slots.is_full() { let h = slots.alloc() … }`.
Plus `free(h)`, `set(h, v)`, `get(h)`, `count()`, `cap()`, `is_empty()`.

## Capacities

Capacities must fold to a positive compile-time constant — a runtime `N` is
a compile error, and [`const` items](literals.md) work:
`cell r : ring<u32, WINDOW>`.
