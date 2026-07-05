//! Audit 2026-07-04 A11 — signed correctness: unary minus, signed literal
//! range checks, and width/signedness-aware comparisons agreeing on every
//! consumer (metal parity is gated by `harness/signed_cmp.sh`).

use silicac::sir::SirModule;
use silicac::{lexer, parser, resolver, sim};

fn resolve_str(src: &str) -> Result<SirModule, Vec<silicac::diag::Diag>> {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    resolver::resolve(&ast)
}

fn wrap(body_cells: &str, body: &str) -> String {
    format!(
        r#"
board b {{ soc s {{ memory {{ flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }} clocks {{ sysclk : clock_source = 64MHz }} }} }}
program p {{ use board b as dev
{body_cells}
  every 100ms {{ {body} }}
}}
sim p_sim for p {{ run until 450ms }}
"#
    )
}

#[test]
fn a_negative_literal_initialises_a_signed_cell() {
    // `-5` was a parse error — signed types could not hold negative constants.
    let sir = resolve_str(&wrap("  cell t : s32 = -5", "t = t + 1")).expect("resolve");
    let trace = sim::run(&sir).render(&sir);
    // -5 + 1 = -4 — width-masked raw in the sim's value domain (0xFFFFFFFC).
    assert!(trace.contains("cell t = 4294967292"), "{trace}");
}

#[test]
fn signed_compare_agrees_with_c_semantics_in_the_sim() {
    // The audit's exact divergence: `t = -1; t < 0` was true on C-metal but
    // false in the sim (raw unsigned) and LLVM (`icmp ult`).
    let src = wrap(
        "  cell t : s32 = -1\n  cell neg_seen : u32 = 0\n  cell pos_seen : u32 = 0",
        "match t < 0 { true => { neg_seen = neg_seen + 1 } _ => { pos_seen = pos_seen + 1 } }  t = t + 1",
    );
    let sir = resolve_str(&src).expect("resolve");
    let trace = sim::run(&sir).render(&sir);
    assert!(trace.contains("cell neg_seen = 1"), "the -1 tick must compare signed:\n{trace}");
    assert!(trace.contains("cell pos_seen = 3"), "0,1,2 are non-negative:\n{trace}");
    assert!(!trace.contains("cell neg_seen = 2"), "only one negative tick:\n{trace}");
}

#[test]
fn sim_casts_to_signed_targets_sign_extend() {
    // `(s8)0xFF` is -1; the sim used to truncate without extending, so a
    // following widened compare diverged from the C backend.
    let src = wrap(
        "  cell v : u32 = 255\n  cell hit : u32 = 0",
        "let x = v as s8  match x < 0 { true => { hit = hit + 1 } _ => { } }",
    );
    let sir = resolve_str(&src).expect("resolve");
    let trace = sim::run(&sir).render(&sir);
    assert!(trace.contains("cell hit = 1"), "(s8)255 must be -1:\n{trace}");
}

#[test]
fn negating_a_declared_unsigned_value_is_rejected() {
    let errs = resolve_str(&wrap("  cell u : u32 = 5\n  cell t : s32 = 0", "t = -u"))
        .expect_err("must reject");
    assert!(errs.iter().any(|d| d.msg.contains("cannot negate an unsigned")), "{errs:?}");
}

#[test]
fn negative_literals_check_the_signed_lower_bound() {
    // -200 does not fit s8; -5 cannot be stored unsigned.
    let errs = resolve_str(&wrap("  cell t : s8 = -200", "t = t")).expect_err("s8 range");
    assert!(errs.iter().any(|d| d.msg.contains("does not fit in a 8-bit signed")), "{errs:?}");
    let errs2 = resolve_str(&wrap("  cell t : u32 = -5", "t = t")).expect_err("unsigned");
    assert!(errs2.iter().any(|d| d.msg.contains("cannot be stored in a 32-bit unsigned")), "{errs2:?}");
}

#[test]
fn negating_int_min_traps_at_runtime() {
    // `-x` lowers to `0 - x` in the trap-by-default context (§4.3/SIL-004).
    let src = wrap(
        "  cell t : s32 = -2147483648\n  cell after : u32 = 0",
        "t = -t  after = after + 1",
    );
    let sir = resolve_str(&src).expect("resolve");
    let trace = sim::run(&sir).render(&sir);
    assert!(trace.contains("OVERFLOW TRAP"), "-INT_MIN must trap:\n{trace}");
    assert!(!trace.contains("cell after = 1"), "the trap halts before `after`:\n{trace}");
}
