//! Audit 2026-07-04 D3 — one source of truth for expression types:
//! `expr_sirtype` joins BOTH operand sides (lhs-only typing missized locals),
//! and `value_type` derives call types from declared returns instead of the
//! `Flexible` escape valve (which exempted op results from sign checks).

use silicac::sir::{SirModule, SirType};
use silicac::{lexer, parser, resolver};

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
fn binop_locals_are_sized_from_the_join_of_both_sides() {
    // Pre-D3: `let wide = small + big` typed from the LHS only → an 8-bit
    // frame slot silently truncating the u64 result.
    let src = format!(
        "{BOARD}program p {{ use board b as dev\n  cell small : u8 = 1\n  cell big : u64 = 4294967296\n  cell out : u64 = 0\n  every 100ms {{ let wide = small as u64 + big\n    out = wide }}\n}}\nsim s1 for p {{ run until 150ms }}"
    );
    let sir = resolve_str(&src).expect("resolve");
    let locals = &sir.reactions[0].locals;
    let wide = locals.iter().find(|(n, _)| n == "wide").expect("wide local");
    assert!(matches!(wide.1, SirType::U64), "join must size the local: {locals:?}");

    // And the reversed order (wide on the right) too.
    let src2 = format!(
        "{BOARD}program p {{ use board b as dev\n  cell small : u8 = 1\n  cell big : u64 = 4294967296\n  cell out : u64 = 0\n  every 100ms {{ let wide = big + small as u64\n    out = wide }}\n}}\nsim s1 for p {{ run until 150ms }}"
    );
    let sir2 = resolve_str(&src2).expect("resolve");
    let wide2 = sir2.reactions[0].locals.iter().find(|(n, _)| n == "wide").expect("wide");
    assert!(matches!(wide2.1, SirType::U64));
}

#[test]
fn op_return_types_reach_the_sign_checks() {
    // An op declared to return s32 mixed with an unsigned cell: pre-D3 the
    // call was `Flexible` and the mixed-sign check was vacuous.
    let src = format!(
        r#"
device probe {{
  regs {{ DATA : reg32 at 0x00 access ro {{}} }}
  ops {{ op level() -> s32 {{ return DATA as s32 }} }}
}}
{BOARD}board b2 {{ soc s {{ memory {{ flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }} clocks {{ sysclk : clock_source = 64MHz }} }}
  p0 : probe at 0x4000_9000
}}
program p {{ use board b2 as bb
  let pr = bb.p0
  cell acc : u32 = 0
  every 100ms {{ let v = pr.level()
    acc = acc + v }}
}}
sim s1 for p {{ run until 150ms }}
"#
    );
    let errs = resolve_str(&src).expect_err("signed op result + unsigned cell must be diagnosed");
    assert!(
        errs.iter().any(|d| d.msg.contains("signed") || d.msg.contains("sign")),
        "{errs:?}"
    );
}

#[test]
fn pure_fn_results_are_typed_too() {
    // fn returning u64 feeding a u64 local: the local sizes correctly.
    let src = format!(
        "fn widen(x: u32) -> u64 {{ return x as u64 }}\n{BOARD}program p {{ use board b as dev\n  cell out : u64 = 0\n  every 100ms {{ let w = widen(7)\n    out = w }}\n}}\nsim s1 for p {{ run until 150ms }}"
    );
    let sir = resolve_str(&src).expect("resolve");
    let w = sir.reactions[0].locals.iter().find(|(n, _)| n == "w").expect("w");
    assert!(matches!(w.1, SirType::U64), "{:?}", sir.reactions[0].locals);
}
