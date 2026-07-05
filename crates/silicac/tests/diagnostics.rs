//! §7.2 (audit 2026-07-04 D1) — structured diagnostics: stable codes,
//! caret/source-excerpt rendering, machine-consumable JSON, line:col
//! everywhere (including lex errors, which printed raw byte offsets).

use silicac::ast::Span;
use silicac::diag::{line_col, render_human, render_json, Diag};
use silicac::{lexer, parser, resolver};

fn resolve_errs(src: &str) -> Vec<Diag> {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    resolver::resolve(&ast).expect_err("expected errors")
}

const BOARD: &str = r#"
board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
"#;

#[test]
fn human_rendering_has_caret_line_and_help() {
    let src = format!(
        "{BOARD}program p {{ use board b as dev\n  cell n : u32 = 0\n  every 100ms {{ n = missing + 1 }}\n}}"
    );
    let errs = resolve_errs(&src);
    let d = errs.iter().find(|d| d.msg.contains("undefined variable")).expect("undefined diag");
    let out = render_human(d, &src, "prog.si");
    assert!(out.contains("error: undefined variable 'missing'"), "{out}");
    assert!(out.contains("--> prog.si:"), "{out}");
    assert!(out.contains("^^^^^^^"), "caret under the 7-char identifier:\n{out}");
    assert!(out.contains("= help: declare it first"), "{out}");
}

#[test]
fn design_rule_diagnostics_carry_stable_codes() {
    let src = format!(
        "fn spin(v: u32) -> u32 {{ return spin(v) }}\n{BOARD}program p {{ use board b as dev\n  cell n : u32 = 0\n  every 100ms {{ n = spin(1) }}\n}}"
    );
    let errs = resolve_errs(&src);
    let d = errs.iter().find(|d| d.msg.contains("recursive")).expect("recursion diag");
    assert_eq!(d.code, Some("SIL-005"));
    let out = render_human(d, &src, "prog.si");
    assert!(out.contains("error[SIL-005]:"), "{out}");
}

#[test]
fn json_rendering_is_complete_and_escaped() {
    let src = "cell x : u32 = \"quote\"".to_string();
    let d = Diag::new(Span::new(0, 4), "message with \"quotes\" and\nnewline")
        .with_code("SIL-004")
        .with_help("do the thing");
    let json = render_json(&[d], &src, "a\\b.si");
    assert!(json.starts_with('[') && json.ends_with(']'), "{json}");
    assert!(json.contains("\"code\":\"SIL-004\""), "{json}");
    assert!(json.contains("\\\"quotes\\\""), "escaped quotes: {json}");
    assert!(json.contains("\\n"), "escaped newline: {json}");
    assert!(json.contains("\"file\":\"a\\\\b.si\""), "escaped backslash: {json}");
    assert!(json.contains("\"line\":1,\"column\":1"), "{json}");
    assert!(json.contains("\"help\":\"do the thing\""), "{json}");
}

#[test]
fn lex_errors_map_to_line_col() {
    // A stray backtick on line 3, column 5.
    let src = "cell a\ncell b\nxy  `oops";
    let e = lexer::lex(src).expect_err("lex error");
    let (line, col) = line_col(src, e.offset);
    assert_eq!((line, col), (3, 5), "offset {} → 3:5", e.offset);
}

#[test]
fn parse_errors_render_with_carets_too() {
    let tokens = lexer::lex("program p {\n  every {\n}").expect("lex");
    let e = parser::parse(tokens).expect_err("parse error");
    let out = render_human(&e, "program p {\n  every {\n}", "prog.si");
    assert!(out.contains("--> prog.si:2:"), "parse errors carry line:col:\n{out}");
}
