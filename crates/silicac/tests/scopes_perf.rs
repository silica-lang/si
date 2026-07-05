//! Audit 2026-07-04 D4 — scoping correctness + analysis scaling:
//! `atomic {}` blocks get a child scope (the let-leak is closed), and the
//! cell/register analyses are one-walk-per-reaction (results identical).

use silicac::sir::SirModule;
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
fn atomic_lets_do_not_leak() {
    let errs = resolve_str(&format!(
        "{BOARD}program p {{ use board b as dev\n  cell counter : u32 = 0\n  cell out : u32 = 0\n  every 100ms {{ atomic {{ let snap = counter  counter = 0 }}\n    out = snap }}\n}}"
    ))
    .expect_err("`snap` must not escape the atomic block");
    assert!(errs.iter().any(|d| d.msg.contains("undefined variable 'snap'")), "{errs:?}");

    // The leak-free form (assign to an outer let) still works.
    let ok = resolve_str(&format!(
        "{BOARD}program p {{ use board b as dev\n  cell counter : u32 = 0\n  cell out : u32 = 0\n  every 100ms {{ let snap = 0\n    atomic {{ snap = counter  counter = 0 }}\n    out = snap }}\n}}\nsim s1 for p {{ run until 150ms }}"
    ));
    assert!(ok.is_ok(), "{:?}", ok.err());
}

#[test]
fn cell_analysis_is_identical_after_the_one_walk_rewrite() {
    // Three cells with distinct sharing shapes: private, shared-two, shared-three.
    let sir = resolve_str(&format!(
        r#"{BOARD}program p {{ use board b as dev
  cell private : u32 = 0
  cell pair    : u32 = 0
  cell trio    : u32 = 0
  every 100ms {{ private = private + 1  pair = pair + 1  trio = trio + 1 }}
  every 200ms {{ pair = pair + 2  trio = trio + 2 }}
  every 300ms {{ trio = trio + 3 }}
}}
sim s1 for p {{ run until 350ms }}"#
    ))
    .expect("resolve");
    let cell = |n: &str| sir.cells.iter().find(|c| c.name == n).unwrap();
    assert!(cell("private").single_owner);
    assert_eq!(cell("pair").touched_by, vec![0, 1], "deterministic order");
    assert_eq!(cell("trio").touched_by, vec![0, 1, 2]);
    assert_eq!(cell("trio").ceiling, 1);
}
