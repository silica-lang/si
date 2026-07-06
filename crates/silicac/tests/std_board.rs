//! DX-3 — boards shipped in std (`std/boards/`).  A std board is OPT-IN: it
//! loads only via an explicit `use std.<board-file>` import (selective path),
//! which must also pull the device types the board instantiates structurally.
//! It is deliberately invisible to the implicit load-all path, so a program
//! that declares its own `board nrf52840_dk` inline keeps compiling (duplicate
//! board = compile error, audit A12).

use silicac::ast::Item;
use silicac::sir::SirModule;
use silicac::{lexer, parser, resolver};

/// Mirror main.rs's std selection (same shape as tests/modules.rs).
fn resolve_like_main(src: &str) -> Result<SirModule, Vec<silicac::diag::Diag>> {
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    let use_std: Vec<String> = ast
        .items
        .iter()
        .filter_map(|i| match i {
            Item::UseStd(n) => Some(n.name.clone()),
            _ => None,
        })
        .collect();
    let std_items = if use_std.is_empty() {
        silicac::load_std_items(&silicac::default_std_dir()).expect("std")
    } else {
        silicac::load_std_selected(&silicac::default_std_dir(), &use_std)
            .map_err(|e| vec![silicac::diag::Diag::new(silicac::ast::Span::new(0, 1), e)])?
    };
    ast.items.splice(0..0, std_items);
    resolver::resolve(&ast)
}

const BLINK: &str = r#"
program p { use board nrf52840_dk as dk
  let led = dk.led_user
  cell lit : bool = false
  every 500ms { lit = not lit
    led.set(lit) }
}
sim s1 for p { run until 600ms }
"#;

#[test]
fn use_std_board_resolves_and_pulls_its_devices() {
    // `use std.nrf52840_dk` loads the board file AND, structurally, nrf_gpio
    // (the device type its `gpio0` instance references) — nothing else named.
    let src = format!("use std.nrf52840_dk\n{BLINK}");
    resolve_like_main(&src).expect("std board + its device types must resolve");
}

#[test]
fn std_board_is_invisible_to_the_implicit_load_all_path() {
    // No `use std.*` → legacy load-all, which skips std/boards/ on purpose.
    // The board name must be unknown, not silently available.
    let errs = resolve_like_main(BLINK).expect_err("std boards are opt-in");
    assert!(
        errs.iter().any(|d| d.msg.contains("unknown board")),
        "{errs:?}"
    );
}

#[test]
fn inline_board_with_the_same_name_still_compiles() {
    // The whole point of opt-in: a program declaring its own `board
    // nrf52840_dk` (as ~28 metal examples do) must not collide with std's.
    let src = r#"
board nrf52840_dk {
  soc nrf52840 {
    memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }
    clocks { sysclk : clock_source = 64MHz }
  }
  gpio0 : nrf_gpio at 0x5000_0000
  led_user : nrf_gpio.pin = gpio0.pin(13) as output
}
program p { use board nrf52840_dk as dk
  let led = dk.led_user
  cell lit : bool = false
  every 500ms { lit = not lit
    led.set(lit) }
}
sim s1 for p { run until 600ms }
"#;
    resolve_like_main(src).expect("inline board must not collide with the std board");
}

#[test]
fn selective_load_without_the_board_file_pins_the_caveat() {
    // Selective loading does NOT dependency-track boards: naming some other
    // std file switches modes and the board stays unknown.  Pinned so the
    // caveat in std/boards/nrf52840_dk.si's header stays true.
    let src = format!("use std.nrf_gpio\n{BLINK}");
    let errs = resolve_like_main(&src).expect_err("board file must be named explicitly");
    assert!(
        errs.iter().any(|d| d.msg.contains("unknown board")),
        "{errs:?}"
    );
}

#[test]
fn std_board_extra_pins_resolve() {
    // The DK enrichment beyond the proven example body: LED2-4 / Button2-4.
    let src = r#"use std.nrf52840_dk
program p { use board nrf52840_dk as dk
  let led = dk.led4
  let button = dk.btn3
  cell lit : bool = false
  on button.falling { lit = not lit
    led.set(lit) }
}
sim s1 for p { run until 100ms }
"#;
    resolve_like_main(src).expect("led2-4/btn2-4 bindings must resolve");
}
