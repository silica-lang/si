//! §3.1 (audit 2026-07-04 B1) — `if <cond> { … } [else if … | else { … }]`:
//! the plain conditional.  Unlike `match` it needs no wildcard arm; the
//! typestate branch meet (A1) applies across both arms.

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

fn wrap(cells: &str, body: &str) -> String {
    format!(
        r#"
board b {{ soc s {{ memory {{ flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }} clocks {{ sysclk : clock_source = 64MHz }} }} }}
program p {{ use board b as dev
{cells}
  every 100ms {{ {body} }}
}}
sim p_sim for p {{ run until 350ms }}
"#
    )
}

#[test]
fn if_takes_the_then_branch_and_else_the_other() {
    let t = trace(&wrap(
        "  cell n : u32 = 0\n  cell evens : u32 = 0\n  cell odds : u32 = 0",
        "n = n + 1\n    if n == 2 { evens = evens + 1 } else { odds = odds + 1 }",
    ));
    assert!(t.contains("cell evens = 1"), "{t}");
    assert!(t.contains("cell odds = 2"), "{t}");
}

#[test]
fn else_if_chains_nest() {
    let t = trace(&wrap(
        "  cell n : u32 = 0\n  cell ones : u32 = 0\n  cell twos : u32 = 0\n  cell rest : u32 = 0",
        "n = n + 1\n    if n == 1 { ones = ones + 1 } else if n == 2 { twos = twos + 1 } else { rest = rest + 1 }",
    ));
    assert!(t.contains("cell ones = 1"), "{t}");
    assert!(t.contains("cell twos = 1"), "{t}");
    assert!(t.contains("cell rest = 1"), "{t}");
}

#[test]
fn if_without_else_falls_through() {
    let t = trace(&wrap(
        "  cell n : u32 = 0\n  cell hits : u32 = 0",
        "n = n + 1\n    if n == 2 { hits = hits + 1 }\n    n = n + 0",
    ));
    assert!(t.contains("cell hits = 1"), "{t}");
    assert!(!t.contains("cell hits = 2"), "{t}");
}

#[test]
fn no_wildcard_is_required_unlike_match() {
    // The whole point: `match` demands a `_` arm; `if` does not.
    let src = wrap("  cell n : u32 = 0", "if n == 0 { n = 1 }");
    assert!(resolve_str(&src).is_ok());
}

const TYPESTATE_RIG: &str = r#"
device thermostat {
  regs { CTRL : reg32 at 0x00 access rw { enable: bit[0] }  TEMP : reg32 at 0x04 access ro {} }
  states { idle, ready }
  ops {
    op power_on() -> () { CTRL.enable = 1  become ready }
    op read() when ready -> u32 { return TEMP }
  }
}
board demo {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  t : thermostat at 0x4000_5000
}
"#;

#[test]
fn a_become_in_only_one_if_arm_is_not_assumed() {
    // A1's branch meet applies to `if` exactly as to `match`: a conditional
    // init lowers a runtime guard, not a static certification.
    let src = format!(
        "{TYPESTATE_RIG}\nprogram p {{ use board demo as b\n  let dev = b.t\n  cell n : u32 = 0\n  every 100ms {{ if n == 1 {{ dev.power_on() }}\n    let v = dev.read()\n    n = n + 1 }} }}\nsim p_sim for p {{ run until 250ms }}"
    );
    let sir = resolve_str(&src).expect("resolve — runtime guard, not an error");
    let has_guard = sir.reactions.iter().any(|r| {
        fn walk(stmts: &[silicac::sir::SirStmt]) -> bool {
            use silicac::sir::SirStmt::*;
            stmts.iter().any(|s| match s {
                If { then, .. } => then.iter().any(|t| matches!(t, DriveSafe)) || walk(then),
                Critical { body, .. } => walk(body),
                _ => false,
            })
        }
        walk(&r.body)
    });
    assert!(has_guard, "conditional become must lower a runtime guard");
}

#[test]
fn a_become_in_both_if_arms_survives_the_meet() {
    let src = format!(
        "{TYPESTATE_RIG}\nprogram p {{ use board demo as b\n  let dev = b.t\n  cell n : u32 = 0\n  every 100ms {{ if n == 1 {{ dev.power_on() }} else {{ dev.power_on() }}\n    let v = dev.read()\n    n = n + 1 }} }}\nsim p_sim for p {{ run until 250ms }}"
    );
    let sir = resolve_str(&src).expect("resolve");
    let has_guard = sir.reactions.iter().any(|r| {
        fn walk(stmts: &[silicac::sir::SirStmt]) -> bool {
            use silicac::sir::SirStmt::*;
            stmts.iter().any(|s| match s {
                If { then, .. } => then.iter().any(|t| matches!(t, DriveSafe)) || walk(then),
                Critical { body, .. } => walk(body),
                _ => false,
            })
        }
        walk(&r.body)
    });
    assert!(!has_guard, "a fact common to both arms needs no guard");
}

#[test]
fn if_compiles_on_both_metal_backends() {
    let src = wrap(
        "  cell n : u32 = 0\n  cell hits : u32 = 0",
        "n = n + 1\n    if n == 2 { hits = hits + 1 } else { hits = hits + 0 }",
    );
    let sir = resolve_str(&src).expect("resolve");
    let c = silicac::backend::c::CBackend::with_target(silicac::backend::Target::MetalNrf52840).emit(&sir);
    assert!(c.contains("if ("), "{c}");
    let ll = silicac::backend::llvm::LlvmBackend::with_target(silicac::backend::Target::MetalNrf52840).emit(&sir);
    assert!(ll.contains("br i1"), "{ll}");
}
