//! Audit 2026-07-04 D5 (M9) — the resolver paper-cuts batch: things that
//! silently did the wrong thing now diagnose.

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
fn comparison_chaining_is_a_parse_error() {
    let tokens = lexer::lex("program p { every 1s { let x = 1 < 2 < 3 } }").expect("lex");
    let e = parser::parse(tokens).expect_err("chaining must error");
    assert!(e.msg.contains("comparison chaining"), "{e:?}");
}

#[test]
fn utf8_string_literals_survive() {
    let tokens = lexer::lex(r#"program p { on sys.start { host_io.print("héllo → 世界 ✓") } }"#).expect("lex");
    let found = tokens.iter().any(|t| matches!(&t.inner, silicac::lexer::Token::StringLit(s) if s == "héllo → 世界 ✓"));
    assert!(found, "multi-byte chars must round-trip");
}

#[test]
fn question_mark_on_a_non_op_is_an_error() {
    let errs = resolve_str(&format!(
        "{BOARD}program p {{ use board b as dev\n  cell n : u32 = 0\n  every 100ms {{ let x = (n + 1)?\n    n = x }}\n}}"
    ))
    .expect_err("? on arithmetic");
    assert!(errs.iter().any(|d| d.msg.contains("`?` applies only")), "{errs:?}");
}

#[test]
fn non_const_container_capacity_is_an_error_and_const_capacity_works() {
    let errs = resolve_str(&format!(
        "{BOARD}program p {{ use board b as dev\n  cell n : u32 = 1\n  cell r : ring<u32, n> = 0\n  every 100ms {{ r.push(1) }}\n}}"
    ))
    .expect_err("runtime capacity");
    assert!(errs.iter().any(|d| d.msg.contains("compile-time constant")), "{errs:?}");

    // B3 consts now work as capacities — and the capacity actually LANDS
    // (the pure resolver used to fold it to 0 with an empty env).
    let sir = resolve_str(&format!(
        "const CAP = 4\n{BOARD}program p {{ use board b as dev\n  cell r : ring<u32, CAP> = 0\n  every 100ms {{ r.push(1) }}\n}}\nsim s1 for p {{ run until 150ms }}"
    ))
    .expect("const capacity resolves");
    let r = sir.vars.iter().find(|v| v.name == "r").unwrap();
    assert!(matches!(r.ty, silicac::sir::SirType::Ring { cap: 4, .. }), "{:?}", r.ty);
}

#[test]
fn unknown_needs_wiring_errors_at_the_instance() {
    let errs = resolve_str(
        r#"
board rig {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  env : bme280 { needs { bus = i2c_typo } }
}
program p { use board rig as r
  cell n : u32 = 0
  every 100ms { n = n + 1 }
}
"#,
    )
    .expect_err("typo'd wiring");
    assert!(
        errs.iter().any(|d| d.msg.contains("wired to unknown instance 'i2c_typo'")),
        "{errs:?}"
    );
}

#[test]
fn named_args_are_rejected_not_dropped() {
    let errs = resolve_str(
        r#"
device probe { regs { DATA : reg32 at 0x00 access ro {} } ops { op read() -> u32 { return DATA } } }
board b2 { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  p0 : probe at 0x4000_9000
}
program p { use board b2 as bb
  let pr = bb.p0
  cell n : u32 = 0
  every 100ms { n = pr.read(mode = 1) }
}
"#,
    )
    .expect_err("named args");
    assert!(errs.iter().any(|d| d.msg.contains("named arguments")), "{errs:?}");
}
