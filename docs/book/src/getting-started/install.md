# Installation & Build

Silica's compiler, `silicac`, is written in Rust. To build it you need a **Rust toolchain**
(`cargo`).

## Install the CLI

From a checkout of the repository, install `silicac` onto your `PATH` (`~/.cargo/bin`):

```sh
git clone https://github.com/silica-lang/si && cd si
cargo install --path crates/silicac --locked
```

This also installs the companion importer tools, `dts_import` and `svd_import` (see
[Targets & Codegen](../tooling/targets.md) and the importer docs).

Two things to know about the installed binary:

- **The rest of this book writes bare `silicac …` commands.** If you'd rather not
  install, every one of them works as `cargo run -- …` from the repository root instead.
- The default [standard-library](#standard-library-devices) location is resolved at
  *build* time to the checkout you installed from (`crates/silicac/std`). If you move or
  delete that checkout, point the installed binary at a std directory explicitly with
  `--std <dir>`.

## Build & run

If you're hacking on the compiler itself, skip the install and drive everything through
`cargo` directly:

```sh
# Build the compiler
cargo build

# Run the blink + button program in the deterministic simulator
cargo run -- --sim examples/blink_button.si

# Compile a host program to a native binary via the C backend
cargo run -- examples/hello.si -o /tmp/hello && /tmp/hello

# Build a bare-metal nRF52840 image via the C backend (needs arm-none-eabi-gcc)
cargo run -- --target metal-nrf52840 examples/blink_button_nrf52840.si -o blink.elf

# ...or via the LLVM backend — same metal target, independent codegen path (needs llc;
# emits blink.ll + blink.ld — see The Metal Toolchain for the assemble/link steps)
cargo run -- --target metal-nrf52840 --emit-llvm examples/blink_button_nrf52840.si -o blink

# Run the test suite
cargo test

# End-to-end "sim ≡ metal" gate (needs arm-none-eabi-gcc + Renode); BUILD=llvm for the LLVM path
RENODE=/path/to/renode ./harness/metal_vs_sim.sh
```

The metal-target and harness commands need a small cross toolchain (`arm-none-eabi-gcc`,
`llc`, Renode) — [The Metal Toolchain](toolchain.md) walks through installing and
verifying all of it on macOS and Linux.

## The `silicac` CLI

```
silicac <input.si> [-o <output>] [--emit-c] [--emit-llvm] [--sim] [--target host|metal-nrf52840] [--cc <compiler>] [--opt <level>] [--std <dir>]
```

- `-o <output>` — output path for the compiled binary or image.
- `--emit-c` — emit the generated C rather than a binary.
- `--emit-llvm` — use the [LLVM backend](../tooling/targets.md) (emit LLVM IR, or build the
  image through `llc`) instead of the C backend; orthogonal to `--target`.
- `--sim` — run the program in the deterministic [simulator](../tooling/simulator.md).
- `--target host|metal-nrf52840` — pick the [target](../tooling/targets.md); defaults to
  the host C backend.
- `--cc <compiler>` — choose the C compiler to invoke.
- `--opt <level>` — override the optimization level (metal defaults to `-Os`).
- `--std <dir>` — point at the standard-library directory (see below).

## Standard-library devices

The standard-library devices (for example `gpio`, `timer`) are authored in `.si` and loaded
from `crates/silicac/std` by default. Override the location with `--std <dir>`.

Once you have a build, head to [Your First Program](first-program.md).
