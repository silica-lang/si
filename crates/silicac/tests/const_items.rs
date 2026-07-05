//! §4.7 (audit 2026-07-04 B3) — top-level `const` items: named compile-time
//! constants (int / bool / duration / fixed-point decimal) that fold at
//! resolve time and read like the literal they name.

use silicac::sir::SirModule;
use silicac::{lexer, parser, resolver, sim};

fn resolve_str(src: &str) -> Result<SirModule, Vec<silicac::diag::Diag>> {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    resolver::resolve(&ast)
}

fn trace(src: &str) -> String {
    let sir = resolve_str(src).expect("resolve");
    sim::run(&sir).render(&sir)
}

const BOARD: &str = r#"
board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
"#;

#[test]
fn int_consts_fold_in_expressions_and_reference_each_other() {
    let t = trace(&format!(
        "const BASE = 40\nconst LIMIT = BASE + 2\n{BOARD}\nprogram p {{ use board b as dev\n  cell n : u32 = 0\n  every 100ms {{ n = LIMIT }} }}\nsim s1 for p {{ run until 150ms }}"
    ));
    assert!(t.contains("cell n = 42"), "{t}");
}

#[test]
fn consts_feed_for_bounds() {
    let t = trace(&format!(
        "const N = 5\n{BOARD}\nprogram p {{ use board b as dev\n  cell sum : u32 = 0\n  every 100ms {{ for i in 0..N {{ sum = sum + i }} }} }}\nsim s1 for p {{ run until 150ms }}"
    ));
    assert!(t.contains("cell sum = 10"), "{t}");
}

#[test]
fn fixed_consts_fold_at_the_use_site_scale() {
    // A decimal const behaves exactly like writing the decimal literal.
    let t = trace(&format!(
        "const HALF = 0.5\n{BOARD}\nprogram p {{ use board b as dev\n  cell x : fixed<16,16> = 3.0\n  cell out : u32 = 0\n  every 100ms {{ x = x - HALF\n    out = out + 1 }} }}\nsim s1 for p {{ run until 150ms }}"
    ));
    // 3.0 - 0.5 = 2.5 → Q16.16 raw 0x28000 = 163840.
    assert!(t.contains(&format!("cell x = {}", 163840)), "{t}");
}

#[test]
fn duration_consts_carry_the_duration_kind() {
    // now() - t0 > SLOW compiles (duration vs duration compare).
    let src = format!(
        "const SLOW = 5ms\n{BOARD}\nprogram p {{ use board b as dev\n  cell hits : u32 = 0\n  every 100ms {{ let t0 = now()\n    let dt = now() - t0\n    if dt > SLOW {{ hits = hits + 1 }} }} }}\nsim s1 for p {{ run until 150ms }}"
    );
    let sir = resolve_str(&src).expect("duration const must type as a duration");
    let t = sim::run(&sir).render(&sir);
    assert!(!t.contains("cell hits = 1"), "zero-time sim: dt is 0:\n{t}");
}

#[test]
fn non_constant_initialisers_and_duplicates_are_rejected() {
    let errs = resolve_str(&format!(
        "const X = Y\n{BOARD}\nprogram p {{ use board b as dev  cell n : u32 = 0  every 100ms {{ n = n + 1 }} }}"
    ))
    .expect_err("non-const init");
    assert!(errs.iter().any(|d| d.msg.contains("compile-time-constant initialiser")), "{errs:?}");

    let errs2 = resolve_str(&format!(
        "const X = 1\nconst X = 2\n{BOARD}\nprogram p {{ use board b as dev  cell n : u32 = 0  every 100ms {{ n = n + 1 }} }}"
    ))
    .expect_err("duplicate");
    assert!(errs2.iter().any(|d| d.msg.contains("duplicate const 'X'")), "{errs2:?}");
}

#[test]
fn annotated_int_consts_are_range_checked() {
    let errs = resolve_str(&format!(
        "const BIG : u8 = 300\n{BOARD}\nprogram p {{ use board b as dev  cell n : u32 = 0  every 100ms {{ n = n + 1 }} }}"
    ))
    .expect_err("range");
    assert!(errs.iter().any(|d| d.msg.contains("does not fit in a 8-bit")), "{errs:?}");
}

#[test]
fn the_std_bme280_constants_still_compute_25c() {
    // The std lib now names its calibration constants (the audit's flagship
    // "magic numbers" complaint); behavior is bit-identical.
    let t = trace(
        r#"
board sb {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  i2c0 : i2c_controller at 0x4000_3000 { needs { clock = soc.sysclk } }
  env  : bme280 { needs { bus = i2c0 } }
}
program p {
  use board sb as b
  let sensor = b.env
  cell centi : u32 = 0
  every 1000ms on fault skip {
    let c = sensor.read_temp_c()?
    let scaled = c * 100.0
    centi = scaled as u32
  }
}
sim s1 for p { run until 1500ms }
"#,
    );
    assert!(t.contains("cell centi = 2500"), "25.00°C via named consts:\n{t}");
}
