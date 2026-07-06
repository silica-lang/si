# Your First Program

This page walks through the two smallest Silica programs: a hello-world host program, and
the canonical blink + button reactive program.

The commands below use `silicac` directly — [install it](install.md#install-the-cli)
first, or substitute `cargo run -- …` from the repository root.

## Hello, Silica

The smallest example lives in [`examples/hello.si`](https://github.com/silica-lang/si/blob/main/examples/hello.si):

```si
program hello {
    on sys.start {
        host_io.print("Hello from Silica!\n")
        host_io.flush()
    }
}
```

Compile it through the host C backend and run it:

```sh
silicac examples/hello.si -o hello
./hello
```

A `program` is the top-level unit of execution. Everything a Silica program does is a
**reaction** to an event — here, `on sys.start { … }` runs once when the program starts.
There is no `main` and no implicit control flow; you describe *what reacts to what*.

## Blink + button

The canonical reactive-core program toggles an LED on a timer **and** on a button press,
sharing a single piece of state. This is
[`examples/blink_button_nrf52840.si`](https://github.com/silica-lang/si/blob/main/examples/blink_button_nrf52840.si) —
a **real** program for the nRF52840-DK, using the board definition shipped in the
standard library:

```si
use std.nrf52840_dk   // the std-shipped nRF52840-DK board

program blink {
  use board nrf52840_dk as dev

  let led    = dev.led_user
  let button = dev.btn_user

  cell lit : bool = false

  every 500ms       { lit = not lit; led.set(lit) }
  on button.falling { lit = not lit; led.set(lit) }   // shares `lit` — critical section auto-computed
}
```

Run it deterministically in the simulator — no hardware, no cross toolchain:

```sh
silicac --sim examples/blink_button_nrf52840.si
```

The *same source* builds into a flashable image once you have
[the metal toolchain](toolchain.md):

```sh
silicac --target metal-nrf52840 examples/blink_button_nrf52840.si -o blink.elf
```

[Running on Hardware](hardware.md) covers getting that image onto a physical DK.

### What each piece means

- **`use std.nrf52840_dk`** — loads the nRF52840-DK [board](../language/structure.md)
  (its SoC, memory, clocks, pins) from the standard library, plus the device types it
  uses. Std boards are opt-in: without this line the board name is unknown.
- **`program blink { … }`** — the top-level program named `blink`.
- **`use board nrf52840_dk as dev`** — binds that board under the local alias `dev`.
- **`let led = dev.led_user`** — an immutable binding to one of the board's typed pins
  (LED1, P0.13 on the DK).
- **`cell lit : bool = false`** — a `cell` is mutable reactive state. Unlike a hidden
  global, a cell is named, typed, and the compiler tracks exactly which reactions touch it.
  See [the reactive model](../language/reactive.md).
- **`every 500ms { … }`** — a periodic reaction; `500ms` is a typed [duration](../types/time.md).
  Here it runs every half second.
- **`on button.falling { … }`** — an event reaction that fires on the falling edge of the
  button pin (Button1, P0.11).

### The auto-computed critical section

Both reactions read and write `lit`. Because two reactions touch the *same* cell, the
compiler computes a **critical section automatically** — a priority-ceiling region, with no
`disable_irq` anywhere in the source. On metal it lowers to real BASEPRI masking; a cell
touched by only one reaction is *proven* section-free and needs no protection at all. The
details live in [atomicity](../execution/atomicity.md).

### Defining a board yourself

Boards don't have to come from std — a program file can declare its own.
[`examples/blink_button.si`](https://github.com/silica-lang/si/blob/main/examples/blink_button.si)
is the same reactive program with its board written inline (a *fictional* STM32-style
board named `nucleo_f401re`, used for illustration only — the shipped metal target is the
nRF52840). [Programs, Boards, SoCs & Devices](../language/structure.md) covers the board
syntax in full.

From here, dig into [the reactive model](../language/reactive.md) or browse the
[Examples Tour](../examples.md).
