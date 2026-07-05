//! §7.1 (audit 2026-07-04 E3) — sim `expect <cond> at <t>`: gate logic in the
//! language.  Conditions evaluate over the CELLS at the virtual instant,
//! after same-instant reactions; failures carry the source span.

use silicac::sir::SirModule;
use silicac::{lexer, parser, resolver, sim};

fn resolve_str(src: &str) -> Result<SirModule, Vec<silicac::diag::Diag>> {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    resolver::resolve(&ast)
}

const BOARD: &str = r#"
board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
"#;

#[test]
fn passing_expectations_leave_no_failures() {
    let sir = resolve_str(&format!(
        "{BOARD}program p {{ use board b as dev\n  cell n : u32 = 0\n  every 100ms {{ n = n + 1 }}\n}}\nsim s1 for p {{ expect n == 2 at 250ms\n  run until 300ms }}"
    ))
    .expect("resolve");
    let r = sim::run(&sir);
    assert!(r.expect_failures.is_empty(), "{:?}", r.expect_failures);
    assert!(r.render(&sir).contains("expect — ok"));
}

#[test]
fn failing_expectations_are_recorded_with_their_span() {
    let src = format!(
        "{BOARD}program p {{ use board b as dev\n  cell n : u32 = 0\n  every 100ms {{ n = n + 1 }}\n}}\nsim s1 for p {{ expect n == 99 at 250ms\n  run until 300ms }}"
    );
    let sir = resolve_str(&src).expect("resolve");
    let r = sim::run(&sir);
    assert_eq!(r.expect_failures.len(), 1);
    let (at, s0, s1) = r.expect_failures[0];
    assert_eq!(at, 250_000_000);
    assert!(&src[s0..s1].contains("expect n == 99"), "span points at the source expect");
}

#[test]
fn expectations_evaluate_after_same_instant_reactions() {
    // The tick at 200ms runs BEFORE the expect at 200ms (priority ordering):
    // n is already 2 when the assertion evaluates.
    let sir = resolve_str(&format!(
        "{BOARD}program p {{ use board b as dev\n  cell n : u32 = 0\n  every 100ms {{ n = n + 1 }}\n}}\nsim s1 for p {{ expect n == 2 at 200ms\n  run until 300ms }}"
    ))
    .expect("resolve");
    assert!(sim::run(&sir).expect_failures.is_empty());
}

#[test]
fn expect_conditions_see_only_cells() {
    let errs = resolve_str(&format!(
        "{BOARD}program p {{ use board b as dev\n  cell n : u32 = 0\n  every 100ms {{ let t = 1\n    n = n + t }}\n}}\nsim s1 for p {{ expect t == 1 at 250ms\n  run until 300ms }}"
    ))
    .expect_err("frame locals are not sim-visible");
    assert!(errs.iter().any(|d| d.msg.contains("undefined variable 't'")), "{errs:?}");
}
