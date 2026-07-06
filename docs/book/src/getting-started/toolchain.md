# The Metal Toolchain

Building for the host or running the [simulator](../tooling/simulator.md) needs nothing
beyond `silicac` (and a system C compiler). Targeting real metal — and proving `sim ≡
metal` in Renode — needs a small cross toolchain. This page is the one-stop setup guide.

## What you need, by task

| Task | Needs |
| --- | --- |
| `silicac --sim <file>` | nothing extra — the simulator is built into `silicac` |
| Host binary (default target) | a system C compiler (`cc`) |
| `--target metal-nrf52840` (C backend) | `arm-none-eabi-gcc` |
| `--target metal-nrf52840 --emit-llvm` | `llc` **and** `arm-none-eabi-gcc` (it still links the image) |
| `harness/*.sh` Renode gates | all of the above **plus** a [Renode](https://renode.io) install |

## macOS

**ARM GNU toolchain** — either of:

```sh
# Option A: Homebrew cask
brew install --cask gcc-arm-embedded
```

Option B, the official [Arm GNU Toolchain](https://developer.arm.com/Tools%20and%20Software/GNU%20Toolchain)
`.pkg` (15.2.Rel1 is what this project is developed against) — useful when you can't
(or don't want to) run the installer with sudo: expand the package payload in place
instead of installing it:

```sh
pkgutil --expand-full arm-gnu-toolchain-*.pkg "$HOME/arm-gnu-toolchain-15.2"
export PATH="$HOME/arm-gnu-toolchain-15.2/Payload/bin:$PATH"
```

The harness scripts auto-detect that exact `$HOME/arm-gnu-toolchain-15.2/Payload/bin`
location and prepend it to `PATH` themselves, so option B needs no shell-profile edits
to run the gates.

**LLVM (`llc`, only for `--emit-llvm`)**:

```sh
brew install llvm
```

Homebrew's LLVM is keg-only — `llc` lands in `/opt/homebrew/opt/llvm/bin`, which is *not*
on `PATH` by default. The harness scripts prepend that directory automatically; for
direct `silicac --emit-llvm` builds, add it to your `PATH` yourself.

**Renode** — download the macOS portable package from
[renode.io](https://renode.io/#downloads) (this project is developed against 1.16.1),
drag `Renode.app` wherever you like, and point the harness at the binary inside it:

```sh
export RENODE="$HOME/Renode.app/Contents/MacOS/renode"
```

## Linux

This is exactly what CI does nightly (see
[`.github/workflows/renode-smoke.yml`](https://github.com/silica-lang/si/blob/main/.github/workflows/renode-smoke.yml)),
so it's continuously tested on Ubuntu:

```sh
sudo apt-get install -y gcc-arm-none-eabi binutils-arm-none-eabi llvm mono-complete

curl -sSL "https://github.com/renode/renode/releases/download/v1.15.3/renode-1.15.3.linux-portable.tar.gz" \
  | tar -xz -C "$HOME"
export RENODE="$HOME/renode_1.15.3_portable/renode"
```

(`mono-complete` is Renode's runtime dependency on Linux.)

## Verify the setup

Build the canonical blink + button program for metal through **both** backends, then run
the end-to-end `sim ≡ metal` gate:

```sh
arm-none-eabi-gcc --version | head -1

# C backend — produces the flashable ELF directly
silicac --target metal-nrf52840 examples/blink_button_nrf52840.si -o blink.elf

# LLVM backend (same target, independent codegen path) — emits blink.ll + blink.ld;
# assemble and link the image yourself:
silicac --target metal-nrf52840 --emit-llvm examples/blink_button_nrf52840.si -o blink
llc blink.ll -filetype=obj -o blink.o
arm-none-eabi-gcc -mcpu=cortex-m4 -mthumb -nostdlib -nostartfiles -T blink.ld blink.o -o blink.elf

# The Renode gate: asserts the metal LED trace matches the simulator's
# (BUILD=llvm runs the llc + link steps above for you)
./harness/metal_vs_sim.sh
BUILD=llvm ./harness/metal_vs_sim.sh
```

Both gate runs should end with a `PASS` line comparing the LED sequences. Each harness
script self-SKIPs (exit 0 with a `SKIP:` message) when a tool is missing, so a silent
skip means a `PATH`/`RENODE` problem rather than a failure.

With the toolchain in place, continue to [Your First Program](first-program.md) — or, if
you have already run it in the simulator, on to the [hardware notes](../tooling/targets.md#the-metal-target).
