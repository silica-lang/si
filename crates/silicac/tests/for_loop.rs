//! §3.1 (audit 2026-07-04 B2) — `for <var> in <start>..[=]<end>`: the bounded
//! loop.  Compile-time-constant bounds, static trip count, no suspension.

use silicac::sir::SirModule;
use silicac::{lexer, parser, resolver, sim};

fn resolve_str(src: &str) -> Result<SirModule, Vec<silicac::diag::Diag>> {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    resolver::resolve(&ast)
}

fn wrap(cells: &str, body: &str) -> String {
    format!(
        r#"
board b {{ soc s {{ memory {{ flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }} clocks {{ sysclk : clock_source = 64MHz }} }} }}
program p {{ use board b as dev
{cells}
  every 100ms {{ {body} }}
}}
sim p_sim for p {{ run until 150ms }}
"#
    )
}

#[test]
fn a_for_loop_iterates_its_static_range() {
    let sir = resolve_str(&wrap("  cell sum : u32 = 0", "for i in 0..5 { sum = sum + i }")).expect("resolve");
    let t = sim::run(&sir).render(&sir);
    assert!(t.contains("cell sum = 10"), "0+1+2+3+4 = 10:\n{t}");
}

#[test]
fn an_inclusive_range_includes_its_end() {
    let sir = resolve_str(&wrap("  cell sum : u32 = 0", "for i in 1..=3 { sum = sum + i }")).expect("resolve");
    let t = sim::run(&sir).render(&sir);
    assert!(t.contains("cell sum = 6"), "1+2+3 = 6:\n{t}");
}

#[test]
fn a_zero_trip_loop_emits_nothing_and_leaks_no_facts() {
    let sir = resolve_str(&wrap("  cell sum : u32 = 0", "for i in 5..5 { sum = sum + 1 }  sum = sum + 2")).expect("resolve");
    let t = sim::run(&sir).render(&sir);
    assert!(t.contains("cell sum = 2"), "{t}");
    assert!(!t.contains("cell sum = 1"), "{t}");
}

#[test]
fn non_constant_bounds_are_rejected() {
    let errs = resolve_str(&wrap("  cell n : u32 = 3\n  cell sum : u32 = 0", "for i in 0..n { sum = sum + 1 }"))
        .expect_err("runtime bound must be rejected");
    assert!(errs.iter().any(|d| d.msg.contains("compile-time constant")), "{errs:?}");
}

#[test]
fn oversized_trip_counts_are_rejected() {
    let errs = resolve_str(&wrap("  cell sum : u32 = 0", "for i in 0..100000 { sum = sum + 1 }"))
        .expect_err("100k trips must be rejected");
    assert!(errs.iter().any(|d| d.msg.contains("exceeds the 65536 bound")), "{errs:?}");
}

#[test]
fn a_suspending_loop_body_is_rejected() {
    let src = r#"
board demo {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  i2c0 : i2c_controller at 0x4000_3000 { needs { clock = soc.sysclk } }
  env  : bme280 { needs { bus = i2c0 } }
}
program p {
  use board demo as b
  let sensor = b.env
  cell sum : u32 = 0
  every 1000ms on fault skip {
    for i in 0..3 {
      let t = sensor.read_temp()?
      sum = sum + 1
    }
  }
}
"#;
    let errs = resolve_str(src).expect_err("a yielding loop body must be rejected");
    assert!(errs.iter().any(|d| d.msg.contains("may not suspend")), "{errs:?}");
}

#[test]
fn loop_var_scoping_shadows_and_restores() {
    // The induction var is body-scoped; an outer binding is restored after.
    let sir = resolve_str(&wrap(
        "  cell out : u32 = 0",
        "let i = 100\n    for i in 0..3 { out = out + i }\n    out = out + i",
    ))
    .expect("resolve");
    let t = sim::run(&sir).render(&sir);
    assert!(t.contains("cell out = 103"), "0+1+2 then +100:\n{t}");
}
