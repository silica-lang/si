//! §5.1 (audit 2026-07-04 E2) — per-reaction `priority <n>`: an explicit
//! urgency override of the trigger-class defaults, flowing through the sim's
//! scheduler and the shared NVIC plan.

use silicac::backend::irq_plan;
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
fn declared_priorities_override_the_class_defaults() {
    let sir = resolve_str(&format!(
        "{BOARD}program p {{ use board b as dev\n  cell a : u32 = 0\n  cell c : u32 = 0\n  every 100ms priority 4 {{ a = a + 1 }}\n  every 100ms {{ c = c + 1 }}\n}}\nsim s1 for p {{ run until 150ms }}"
    ))
    .expect("resolve");
    assert_eq!(sir.reactions[0].priority, 4);
    assert_eq!(sir.reactions[1].priority, 1, "default stays");
}

#[test]
fn the_nvic_plan_uses_the_max_contender_per_shared_line() {
    let sir = resolve_str(&format!(
        "{BOARD}program p {{ use board b as dev\n  cell a : u32 = 0\n  cell c : u32 = 0\n  every 100ms priority 4 {{ a = a + 1 }}\n  every 100ms {{ c = c + 1 }}\n}}\nsim s1 for p {{ run until 150ms }}"
    ))
    .expect("resolve");
    let plan = irq_plan(&sir);
    let t1 = plan.iter().find(|p| p.irqn == 9).expect("TIMER1");
    // max_priority = 4; TIMER1 contender max = 4 → level 1 → 0x20.
    assert_eq!(t1.ipr, 0x20, "the shared line takes the MOST urgent contender");
}

#[test]
fn same_instant_scheduling_respects_declared_priority() {
    // Two 100ms reactions; the priority-4 one must run first at each instant
    // (the sim queue orders same-time items by priority).
    let sir = resolve_str(&format!(
        "{BOARD}program p {{ use board b as dev\n  cell order : u32 = 0\n  cell first : u32 = 0\n  every 100ms {{ order = order + 1\n    if order == 1 {{ first = 2 }} }}\n  every 100ms priority 4 {{ order = order + 1\n    if order == 1 {{ first = 1 }} }}\n}}\nsim s1 for p {{ run until 150ms }}"
    ))
    .expect("resolve");
    let t = sim::run(&sir).render(&sir);
    assert!(t.contains("cell first = 1"), "priority 4 fired first:\n{t}");
}

#[test]
fn out_of_range_priority_is_a_parse_error() {
    let tokens = lexer::lex("program p { every 1s priority 9 { } }").expect("lex");
    let e = parser::parse(tokens).expect_err("range");
    assert!(e.msg.contains("0..=5"), "{e:?}");
}
