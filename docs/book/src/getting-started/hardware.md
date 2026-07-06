# Running on Hardware

> **How much of this is verified?** Everything *up to* the flashing step is verified
> continuously: every feature gate in [`harness/`](https://github.com/silica-lang/si/tree/main/harness)
> asserts `sim ≡ metal` against Renode's nRF52840 peripheral models in CI, for both
> backends. The **probe-rs path (Path A) has now been run on a physical nRF52840-DK**: on
> 2026-07-06, `examples/blink_std_nrf52840.si` and `examples/blink_button_nrf52840.si` were
> built with the C backend, flashed over the board's on-board J-Link, and confirmed on the
> hardware — LED1 blinks at ~1 Hz and pressing Button1 toggles it, so the timer (TIMER1) and
> the GPIOTE interrupt with its compiler-computed critical section both run on real silicon.
> Two caveats keep this honest: (1) it is a **one-time manual bring-up, not continuous
> hardware CI** — the ongoing `sim ≡ metal` guarantee is still Renode's; (2) it validates the
> **GPIO/timer/GPIOTE paths only**. Peripherals whose std bodies do not yet match the real
> nRF52840 register protocol — notably the watchdog and I²C/TWIM — are Renode-gated against
> *mock* models and are **not** expected to work on a physical board yet. The Nordic
> `nrfjprog` path (Path B) below is documented but not yet exercised on hardware. If you run
> any of this on your own board, [an issue report](https://github.com/silica-lang/si/issues)
> — success or failure — is valuable.

Target hardware: the **nRF52840-DK** (PCA10056), which has an on-board SEGGER J-Link
debug probe — plug the USB port marked *IMCU USB* into your machine and it enumerates as
a debugger + mass-storage device. Any nRF52840 board with an SWD probe works the same
way.

## What the image is

`silicac --target metal-nrf52840` emits a **whole-flash, bare-metal ELF**:

- The vector table sits at address `0x0` — the linker script is generated from the
  board's `soc.memory` (flash at `0x0`, size 1 MB), not hand-written.
- There is **no SoftDevice** and no BLE stack: flashing this image overwrites (or
  requires erasing) any Nordic SoftDevice resident in flash. Use `--chiperase` /
  a full erase, and expect radio functionality to be gone until you re-flash a
  SoftDevice-based firmware.
- It is freestanding — no libc, no flash bootloader expectations, nothing to relocate.

One caveat before you flash: `host_io.print` lowers to **ARM semihosting**, which is a
breakpoint the debug probe must service. That is how Renode runs the print-based gates —
but on a physical board *without an attached debug session*, a semihosting call stops
the core. Flash print-free programs (like the blink below) freely; run print-using
programs under a debugger.

## Build the image

```sh
silicac --target metal-nrf52840 examples/blink_button_nrf52840.si -o blink.elf

# Some flashers want Intel HEX rather than ELF:
arm-none-eabi-objcopy -O ihex blink.elf blink.hex
```

## Path A — probe-rs

[probe-rs](https://probe.rs) is a single open-source tool that speaks to the DK's
J-Link probe (and CMSIS-DAP, ST-Link, …) directly. Install it with the vendor's
installer script or `cargo install probe-rs-tools --locked`.

```sh
# Flash the ELF and run it (resets the core after programming)
probe-rs run --chip nRF52840_xxAA blink.elf

# Or: program without holding the debug session open
probe-rs download --chip nRF52840_xxAA blink.elf
probe-rs reset --chip nRF52840_xxAA

# Recovery: full chip erase (also clears a SoftDevice / APPROTECT lock-out)
probe-rs erase --chip nRF52840_xxAA --allow-erase-all
```

## Path B — Nordic command-line tools

`nrfjprog` (from Nordic's *nRF Command Line Tools*, which bundle the required SEGGER
J-Link software) takes the HEX file:

```sh
nrfjprog --program blink.hex --chiperase --verify -f NRF52 --reset

# If the chip was left access-port-protected (APPROTECT), unlock + erase first:
nrfjprog --recover
```

Note Nordic is migrating its tooling to `nrfutil device` (e.g.
`nrfutil device program --firmware blink.hex`); `nrfjprog` remains the widely-documented
path and both ship in the same vendor bundle today.

## What you should see

The same behaviour the [simulator](../tooling/simulator.md) and the Renode gate assert:

- **LED1** (P0.13) toggles every 500 ms.
- Pressing **Button1** (P0.11) toggles it too — same shared `lit` cell, protected by the
  compiler-computed critical section.

One physical-world detail the register-level trace doesn't show: the DK's LEDs are
**active-low** (driving P0.13 *high* turns LED1 *off*), so the LED blinks at exactly the
gated rate but phase-inverted relative to the `1 0 1 0 …` register sequence. The button
needs no configuration — the board definition already binds it `as input pulling up`.

If the LED does nothing: check you flashed with a full chip erase (a resident SoftDevice
at low flash addresses means your vector table did not land at `0x0`), and check the
board's power switch feeds the nRF section (`nRF ONLY` vs `DEFAULT` jumper on some DK
revisions).
