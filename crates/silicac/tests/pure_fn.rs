//! §4.7 (audit 2026-07-04 B4) — pure `fn`: parameters + constants only,
//! inlined at call sites, non-suspending, recursion-banned.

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
fn a_fn_computes_and_returns() {
    let t = trace(&format!(
        "fn clamp_add(a: u32, b: u32) -> u32 {{\n  let s = a + b\n  if s > 100 {{ return 100 }}\n  return s\n}}\n{BOARD}\nprogram p {{ use board b as dev\n  cell x : u32 = 0\n  cell y : u32 = 0\n  every 100ms {{ x = clamp_add(30, 50)\n    y = clamp_add(70, 60) }} }}\nsim s1 for p {{ run until 150ms }}"
    ));
    assert!(t.contains("cell x = 80"), "{t}");
    assert!(t.contains("cell y = 100"), "{t}");
}

#[test]
fn fns_use_consts_and_loops_and_call_other_fns() {
    let t = trace(&format!(
        "const BIAS = 7\nfn twice(v: u32) -> u32 {{ return v + v }}\nfn poly(x: u32) -> u32 {{\n  let acc = BIAS\n  for i in 0..3 {{ acc = acc + twice(x) }}\n  return acc\n}}\n{BOARD}\nprogram p {{ use board b as dev\n  cell out : u32 = 0\n  every 100ms {{ out = poly(5) }} }}\nsim s1 for p {{ run until 150ms }}"
    ));
    // 7 + 3×(5+5) = 37
    assert!(t.contains("cell out = 37"), "{t}");
}

#[test]
fn fns_are_callable_from_device_op_bodies() {
    // The bme280 use case: pure helpers (compensate()) inside op bodies.
    let t = trace(&format!(
        "fn scale(raw: u32) -> u32 {{ return raw + 2 }}\ndevice adc {{\n  regs {{ DATA : reg32 at 0x00 access ro {{}} }}\n  ops {{ op read() -> u32 {{ return scale(DATA) }} }}\n}}\nboard b2 {{ soc s {{ memory {{ flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }} clocks {{ sysclk : clock_source = 64MHz }} }}\n  a0 : adc at 0x4000_9000\n}}\nprogram p {{ use board b2 as bb\n  let a = bb.a0\n  cell out : u32 = 0\n  every 100ms {{ out = a.read() }} }}\nsim s1 for p {{ run until 150ms }}"
    ));
    assert!(t.contains("cell out = 2"), "DATA=0 + 2:\n{t}");
}

#[test]
fn purity_is_enforced_by_scope_and_walks() {
    // A cell is not in scope inside a fn.
    let errs = resolve_str(&format!(
        "fn leak() -> u32 {{ return counter }}\n{BOARD}\nprogram p {{ use board b as dev\n  cell counter : u32 = 0\n  every 100ms {{ counter = leak() }} }}"
    ))
    .expect_err("cell access must be rejected");
    assert!(errs.iter().any(|d| d.msg.contains("undefined variable 'counter'")), "{errs:?}");

    // become / await are rejected at declaration.
    let errs2 = resolve_str(&format!(
        "fn bad() -> u32 {{ become ready\n  return 0 }}\n{BOARD}\nprogram p {{ use board b as dev  cell n : u32 = 0  every 100ms {{ n = bad() }} }}"
    ))
    .expect_err("become must be rejected");
    assert!(errs2.iter().any(|d| d.msg.contains("is pure")), "{errs2:?}");
}

#[test]
fn recursion_is_banned() {
    let errs = resolve_str(&format!(
        "fn spin(v: u32) -> u32 {{ return spin(v) }}\n{BOARD}\nprogram p {{ use board b as dev  cell n : u32 = 0  every 100ms {{ n = spin(1) }} }}"
    ))
    .expect_err("recursion must be rejected");
    assert!(errs.iter().any(|d| d.msg.contains("recursive")), "{errs:?}");
}

#[test]
fn arity_and_duplicates_are_diagnosed() {
    let errs = resolve_str(&format!(
        "fn f(a: u32) -> u32 {{ return a }}\n{BOARD}\nprogram p {{ use board b as dev  cell n : u32 = 0  every 100ms {{ n = f(1, 2) }} }}"
    ))
    .expect_err("arity");
    assert!(errs.iter().any(|d| d.msg.contains("takes 1 arg(s), got 2")), "{errs:?}");

    let errs2 = resolve_str(&format!(
        "fn g() -> u32 {{ return 1 }}\nfn g() -> u32 {{ return 2 }}\n{BOARD}\nprogram p {{ use board b as dev  cell n : u32 = 0  every 100ms {{ n = g() }} }}"
    ))
    .expect_err("duplicate");
    assert!(errs2.iter().any(|d| d.msg.contains("duplicate fn 'g'")), "{errs2:?}");
}

#[test]
fn fn_calls_compile_on_both_metal_backends() {
    let src = format!(
        "fn mix(a: u32, b: u32) -> u32 {{ return a + b }}\n{BOARD}\nprogram p {{ use board b as dev\n  cell out : u32 = 0\n  every 100ms {{ out = mix(out, 3) }} }}\nsim s1 for p {{ run until 150ms }}"
    );
    let sir = resolve_str(&src).expect("resolve");
    let c = silicac::backend::c::CBackend::with_target(silicac::backend::Target::MetalNrf52840).emit(&sir);
    assert!(c.contains("__fnr"), "inlined result temp present:\n{c}");
    let ll = silicac::backend::llvm::LlvmBackend::with_target(silicac::backend::Target::MetalNrf52840).emit(&sir);
    assert!(ll.contains("__fnr"), "{ll}");
}
