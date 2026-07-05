//! §7.2 (audit 2026-07-04 D2) — parser recovery: one broken item no longer
//! hides the rest.  `parse_recovering` accumulates every diagnostic while
//! synchronizing to the next top-level item keyword.

use silicac::{lexer, parser};

#[test]
fn three_broken_items_yield_three_diagnostics() {
    let src = r#"
device broken1 {
  regs { X : reg32 at }
}

program broken2 {
  use board as
}

const BAD =

program fine {
  cell n : u32 = 0
  every 100ms { n = n + 1 }
}
"#;
    let tokens = lexer::lex(src).expect("lex");
    let (module, errs) = parser::parse_recovering(tokens);
    assert!(errs.len() >= 3, "expected ≥3 diagnostics, got {}: {errs:?}", errs.len());
    // …and the healthy trailing program still parsed.
    assert!(
        module.items.iter().any(|i| matches!(i, silicac::ast::Item::Program(p) if p.name.name == "fine")),
        "the good program after the broken items must survive recovery"
    );
    // Diagnostics are ordered by position and distinct.
    let spans: Vec<usize> = errs.iter().map(|e| e.span.start).collect();
    let mut sorted = spans.clone();
    sorted.sort_unstable();
    assert_eq!(spans, sorted, "diagnostics in source order: {spans:?}");
}

#[test]
fn recovery_terminates_on_pathological_input() {
    // A soup of unmatched braces and stray tokens must not loop.
    let src = "} } device { { { program p ] ] const = = fn ( board";
    let tokens = lexer::lex(src).expect("lex");
    let (_, errs) = parser::parse_recovering(tokens);
    assert!(!errs.is_empty());
}

#[test]
fn the_strict_entry_still_returns_the_first_error() {
    let src = "device broken1 { regs { X : reg32 at } }\nprogram broken2 { use board as }";
    let tokens = lexer::lex(src).expect("lex");
    let e = parser::parse(tokens).expect_err("strict parse errors");
    // The FIRST error, positionally.
    assert!(e.span.start < src.find("program broken2").unwrap(), "{e:?}");
}

#[test]
fn a_clean_module_reports_no_diagnostics() {
    let src = "program p { cell n : u32 = 0\n  every 100ms { n = n + 1 } }";
    let tokens = lexer::lex(src).expect("lex");
    let (module, errs) = parser::parse_recovering(tokens);
    assert!(errs.is_empty(), "{errs:?}");
    assert_eq!(module.items.len(), 1);
}
