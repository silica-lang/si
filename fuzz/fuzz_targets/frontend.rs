//! Audit 2026-07-04 A9 — fuzz the whole front end: any byte sequence must
//! produce Ok or a Diag, never a panic, abort, or stack overflow.  The
//! committed regressions for previously-found crashes live in
//! `crates/sic/tests/adversarial.rs`.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(src) = std::str::from_utf8(data) else { return };
    let Ok(tokens) = sic::lexer::lex(src) else { return };
    let Ok(ast) = sic::parser::parse(tokens) else { return };
    let _ = sic::resolver::resolve(&ast);
});
