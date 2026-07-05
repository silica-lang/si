//! §5.3 (audit 2026-07-04 B5) — `array<T, N>`: fixed-size, element-typed,
//! bounds-guarded storage (get/set/len, buffer-style; OOB is a defined
//! no-op/0 pending the D6 container-ergonomics sweep).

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
sim p_sim for p {{ run until 150ms }}
"#
    )
}

#[test]
fn set_get_len_round_trip() {
    let t = trace(&wrap(
        "  cell a : array<u32, 4> = 0\n  cell out : u32 = 0\n  cell l : u32 = 0",
        "a.set(2, 42)\n    out = a.get(2)\n    l = a.len()",
    ));
    assert!(t.contains("cell out = 42"), "{t}");
    assert!(t.contains("cell l = 4"), "{t}");
}

#[test]
fn out_of_range_is_defined_not_ub() {
    let t = trace(&wrap(
        "  cell a : array<u32, 2> = 0\n  cell oob : u32 = 9",
        "a.set(5, 7)\n    oob = a.get(5)\n    a.set(0, 1)",
    ));
    assert!(t.contains("cell oob = 0"), "OOB get is 0:\n{t}");
}

#[test]
fn u64_elements_hold_wide_values() {
    // "Non-scalar container elements": 8-byte elements work (instant math).
    let t = trace(&wrap(
        "  cell stamps : array<u64, 2> = 0\n  cell wide : u32 = 0",
        "stamps.set(0, 4294967296)\n    let v = stamps.get(0)\n    if v > 4294967295 { wide = 1 }",
    ));
    assert!(t.contains("cell wide = 1"), "2^32 must survive the element:\n{t}");
}

#[test]
fn arrays_are_ram_budgeted_and_emitted_on_both_backends() {
    let src = wrap(
        "  cell a : array<u16, 8> = 0\n  cell out : u32 = 0",
        "a.set(1, 5)\n    out = a.get(1)",
    );
    let sir = resolve_str(&src).expect("resolve");
    // 8 × u16 = 16 bytes counted.
    let arr = sir.vars.iter().find(|v| v.name == "a").expect("array var");
    assert_eq!(arr.ty.byte_size(), 16);
    let c = silicac::backend::c::CBackend::with_target(silicac::backend::Target::MetalNrf52840).emit(&sir);
    assert!(c.contains("uint16_t __arr_a[8]"), "typed backing store:\n{c}");
    assert!(c.contains("if (__ai < 8U)"), "guarded store:\n{c}");
    let ll = silicac::backend::llvm::LlvmBackend::with_target(silicac::backend::Target::MetalNrf52840).emit(&sir);
    assert!(ll.contains("@__arr_a = global [8 x i16] zeroinitializer"), "{ll}");
    assert!(ll.contains("icmp ult i32"), "{ll}");
}

#[test]
fn shared_arrays_join_the_concurrency_graph() {
    // A13: the array cell is shared state — two reactions touching it get a
    // ceiling like any other cell.
    let src = r#"
board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
program p {
  use board b as dev
  cell a : array<u32, 4> = 0
  every 100ms { a.set(0, 1) }
  every 200ms { let v = a.get(0) }
}
sim p_sim for p { run until 250ms }
"#;
    let sir = resolve_str(src).expect("resolve");
    let info = sir.cells.iter().find(|c| c.name == "a").expect("array in cell analysis");
    assert!(!info.single_owner, "{info:?}");
}
