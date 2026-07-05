//! §2 (audit 2026-07-04 E1) — explicit std imports: `use std.<name>` loads
//! ONLY that file plus its STRUCTURALLY-derived dependencies (a file
//! `implements X`/`needs _: X` depends on the file defining interface `X`;
//! no peripheral names live in the compiler core).  A module with no
//! `use std.*` keeps the legacy implicit-global std (deprecated-compat).

use silicac::ast::Item;
use silicac::sir::SirModule;
use silicac::{lexer, parser, resolver};

/// Mirror main.rs's std selection.
fn resolve_like_main(src: &str) -> Result<SirModule, Vec<silicac::diag::Diag>> {
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    let use_std: Vec<String> = ast
        .items
        .iter()
        .filter_map(|i| match i {
            Item::UseStd(n) => Some(n.name.clone()),
            _ => None,
        })
        .collect();
    let std_items = if use_std.is_empty() {
        silicac::load_std_items(&silicac::default_std_dir()).expect("std")
    } else {
        silicac::load_std_selected(&silicac::default_std_dir(), &use_std)
            .map_err(|e| vec![silicac::diag::Diag::new(silicac::ast::Span::new(0, 1), e)])?
    };
    ast.items.splice(0..0, std_items);
    resolver::resolve(&ast)
}

const RIG: &str = r#"
board rig {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  i2c0 : i2c_controller at 0x4000_3000 { needs { clock = soc.sysclk } }
  env  : bme280 { needs { bus = i2c0 } }
}
program p { use board rig as r
  let sensor = r.env
  cell n : u32 = 0
  every 100ms on fault skip { let t = sensor.read_temp()?
    n = n + 1 }
}
sim s1 for p { run until 150ms }
"#;

#[test]
fn transitive_deps_come_along() {
    // bme280 implements/needs nothing visible without the i2c interface and
    // the controller file — `use std.bme280` + `use std.i2c_controller` must
    // pull `i2c` structurally.
    let src = format!("use std.bme280\nuse std.i2c_controller\n{RIG}");
    resolve_like_main(&src).expect("structural deps must load i2c");
}

#[test]
fn selective_imports_hide_the_rest_of_std() {
    // Only gpio imported → bme280/i2c_controller are unknown device types.
    let src = format!("use std.gpio\n{RIG}");
    let errs = resolve_like_main(&src).expect_err("bme280 must be invisible");
    assert!(
        errs.iter().any(|d| d.msg.contains("unknown device type")),
        "{errs:?}"
    );
}

#[test]
fn unknown_std_module_is_a_helpful_error() {
    let src = format!("use std.nonexistent\n{RIG}");
    let errs = resolve_like_main(&src).expect_err("unknown module");
    assert!(errs[0].msg.contains("unknown std module 'nonexistent'"), "{errs:?}");
    assert!(errs[0].msg.contains("available:"), "{errs:?}");
}

#[test]
fn legacy_implicit_std_still_works() {
    resolve_like_main(RIG).expect("no use std.* → implicit-global std (compat)");
}

#[test]
fn non_std_use_paths_are_rejected_at_parse() {
    let tokens = lexer::lex("use foo.bar\nprogram p { cell n : u32 = 0\n every 1s { n = n + 1 } }").expect("lex");
    let e = parser::parse(tokens).expect_err("only std imports");
    assert!(e.msg.contains("use std.<name>"), "{e:?}");
}
