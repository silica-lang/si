//! Audit 2026-07-04 A9 — the front end must be panic-clean on adversarial
//! source: oversized literals, pathological nesting, and malformed input all
//! produce diagnostics, never a crash.  (The cargo-fuzz target in `fuzz/`
//! drives the same lex→parse→resolve pipeline continuously; these are the
//! committed regressions for the crashes the audit found.)

use silicac::{lexer, parser, resolver};

/// Drive the full front end; the return value only says "diagnosed vs ok" —
/// the assertion is that we get HERE (no panic, no stack overflow).
fn front_end(src: &str) -> bool {
    let Ok(tokens) = lexer::lex(src) else { return false };
    let Ok(ast) = parser::parse(tokens) else { return false };
    resolver::resolve(&ast).is_ok()
}

fn wrap_program(body: &str) -> String {
    format!(
        r#"
board b {{ soc s {{ memory {{ flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }} clocks {{ sysclk : clock_source = 64MHz }} }} }}
program p {{ use board b as dev   cell n : u32 = 0   every 100ms {{ {body} }} }}
"#
    )
}

#[test]
fn oversized_duration_literal_is_a_diagnostic_not_a_panic() {
    // Was: 'attempt to multiply with overflow' in DurationUnit scaling.
    let src = wrap_program("n = n + 1").replace("every 100ms", "every 99999999999s");
    let err = lexer::lex(&src).expect_err("must be rejected");
    assert!(err.msg.contains("duration literal overflows"), "{}", err.msg);
}

#[test]
fn oversized_size_and_freq_literals_are_diagnostics() {
    // Was: multiply-with-overflow panics in the suffix scaling.
    for lit in ["999999999999999G", "999999999999999M", "99999999999999999999kHz", "999999999999GHz"] {
        let src = format!("board b {{ soc s {{ memory {{ flash : region at 0x0 size {lit} }} }} }} }}");
        assert!(lexer::lex(&src).is_err(), "`{lit}` must be rejected, not panic");
    }
}

#[test]
fn fixed_literal_with_too_many_fraction_digits_is_a_diagnostic() {
    // Was: `10u64.pow(scale)` overflow panic at ≥ 20 fractional digits.
    let src = wrap_program("let x = 1.00000000000000000001");
    let err = lexer::lex(&src).expect_err("must be rejected");
    assert!(err.msg.contains("fractional digits"), "{}", err.msg);
}

/// The compiler's real entry point runs on the main thread (8 MiB stack); the
/// 256-level guard is sized for that.  Rust TEST threads get 2 MiB, so the
/// deep cases run on a compiler-realistic stack.
fn on_main_sized_stack<F: FnOnce() + Send + 'static>(f: F) {
    std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(f)
        .expect("spawn")
        .join()
        .expect("no panic");
}

#[test]
fn deep_paren_nesting_is_a_diagnostic_not_a_stack_overflow() {
    // Was: unbounded recursive descent — 50k '(' crashed the process.
    on_main_sized_stack(|| {
        let deep = format!("let x = {}1{}", "(".repeat(50_000), ")".repeat(50_000));
        let src = wrap_program(&deep);
        let tokens = lexer::lex(&src).expect("lexes fine");
        let err = parser::parse(tokens).expect_err("must be rejected");
        assert!(err.msg.contains("nesting exceeds"), "{}", err.msg);
    });
}

#[test]
fn deep_not_chain_is_a_diagnostic_not_a_stack_overflow() {
    on_main_sized_stack(|| {
        let deep = format!("n = {} 1", "not ".repeat(50_000));
        let src = wrap_program(&deep);
        let tokens = lexer::lex(&src).expect("lexes fine");
        let err = parser::parse(tokens).expect_err("must be rejected");
        assert!(err.msg.contains("nesting exceeds"), "{}", err.msg);
    });
}

#[test]
fn reasonable_nesting_still_parses() {
    on_main_sized_stack(|| {
        let ok = format!("n = {}1{}", "(".repeat(100), ")".repeat(100));
        assert!(front_end(&wrap_program(&ok)), "100 levels must still parse");
    });
}

#[test]
fn eof_errors_point_at_the_end_of_the_file() {
    let src = "program p {";
    let tokens = lexer::lex(src).expect("lex");
    let err = parser::parse(tokens).expect_err("unclosed program");
    assert!(err.span.start >= src.len() - 1, "EOF span must anchor at the end, got {:?}", err.span);
}

#[test]
fn assorted_garbage_never_panics() {
    // A tiny corpus of shapes that historically crashed or probe edge paths.
    for src in [
        "",
        "\u{0}",
        "program",
        "program p { every 1ms { } }",
        "every 340282366920938463463374607431768211455ns { }",
        "cell x : fixed<200,200> = 1.5",
        "program p { use board b as dev }",
        "board b { soc s { } }",
        "1v99999999999999999999",
    ] {
        let _ = front_end(src); // must not panic
    }
}

// ─── Audit A10: hardware-facing literals are range-checked, never truncated ──

fn parse_err(src: &str) -> String {
    let tokens = lexer::lex(src).expect("lex");
    parser::parse(tokens).expect_err("must be rejected").msg
}

#[test]
fn register_bit_index_beyond_63_is_rejected_not_truncated() {
    // Was: `bit[264]` compiled as bit 8 (264 as u8) — a typo'd field spec
    // silently poked the wrong hardware bit.
    let src = r#"
device d { regs { CTRL : reg32 at 0x00 access rw { en : bit[264] } } }
"#;
    let msg = parse_err(src);
    assert!(msg.contains("register bit index 264 is out of range"), "{msg}");
}

#[test]
fn register_field_bounds_beyond_63_are_rejected() {
    let src = r#"
device d { regs { CTRL : reg32 at 0x00 access rw { f : field[300:1] } } }
"#;
    let msg = parse_err(src);
    assert!(msg.contains("field high bit 300 is out of range"), "{msg}");
}

#[test]
fn pin_index_beyond_the_port_width_is_rejected_not_truncated() {
    // Was: `gpio0.pin(261)` silently wrote bit 5 (261 as u8 = 5).
    let src = r#"
board b {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  gpio0 : nrf_gpio at 0x5000_0000
  led : nrf_gpio.pin = gpio0.pin(261) as output
}
program p { use board b as dev  cell n : u32 = 0  every 100ms { n = n + 1 } }
"#;
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    let errs = resolver::resolve(&ast).expect_err("must be rejected");
    assert!(
        errs.iter().any(|d| d.msg.contains("pin index 261 is out of range")),
        "{errs:?}"
    );
}

#[test]
fn irq_line_beyond_nvic_range_is_rejected() {
    let src = r#"
board b { soc s { memory { flash : region at 0x0 size 1024K } irqs { x : irq_line = 4096 } } }
"#;
    let msg = parse_err(src);
    assert!(msg.contains("IRQ line 4096 is out of range"), "{msg}");
}

#[test]
fn fixed_type_wider_than_a_register_is_rejected() {
    // Was: fixed<200,200> silently truncated through u8 storage sizing.
    let msg = parse_err("program p { cell x : fixed<200,200> = 1.5 }");
    assert!(msg.contains("fixed<I,F> integer bits 200 is out of range"), "{msg}");
    let msg2 = parse_err("program p { cell x : fixed<40,40> = 1.5 }");
    assert!(msg2.contains("does not fit an integer register"), "{msg2}");
}

// ─── Audit A12: duplicate definitions are diagnostics, never last-win ────────

fn resolve_errs(src: &str) -> Vec<String> {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    match resolver::resolve(&ast) {
        Ok(_) => vec![],
        Err(e) => e.into_iter().map(|d| d.msg).collect(),
    }
}

const DUP_BOARD: &str = r#"
board demo { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
"#;

#[test]
fn duplicate_cells_are_rejected_not_width_confused() {
    // The audit's verified repro: `cell x : u32` + `cell x : u8` compiled with
    // NO diagnostic — and arithmetic on `x` was checked at u32 width, so the
    // u8 cell never trapped (300 without overflow), defeating SIL-004.
    let src = format!(
        "{DUP_BOARD}\nprogram p {{ use board demo as dev\n  cell x : u32 = 1\n  cell x : u8 = 200\n  every 100ms {{ x = x + 100 }} }}"
    );
    let errs = resolve_errs(&src);
    assert!(errs.iter().any(|m| m.contains("duplicate declaration of 'x'")), "{errs:?}");
}

#[test]
fn a_cell_shadowing_the_board_alias_is_rejected() {
    let src = format!(
        "{DUP_BOARD}\nprogram p {{ use board demo as b\n  cell b : u32 = 1\n  every 100ms {{ b = b + 1 }} }}"
    );
    let errs = resolve_errs(&src);
    assert!(errs.iter().any(|m| m.contains("duplicate declaration of 'b'")), "{errs:?}");
}

#[test]
fn duplicate_devices_boards_ops_states_and_instances_are_rejected() {
    // Top-level types: the second definition silently replaced the first.
    let src = format!(
        "device d1 {{ regs {{ CTRL : reg32 at 0x00 access rw {{}} }} }}\ndevice d1 {{ regs {{ OTHER : reg32 at 0x04 access rw {{}} }} }}\n{DUP_BOARD}\nprogram p {{ use board demo as dev  cell n : u32 = 0  every 100ms {{ n = n + 1 }} }}"
    );
    assert!(resolve_errs(&src).iter().any(|m| m.contains("duplicate device definition 'd1'")));

    // Ops + states within one device.
    let src2 = format!(
        "device d2 {{ regs {{ CTRL : reg32 at 0x00 access rw {{ en: bit[0] }} }} states {{ a, a }} ops {{ op go() -> () {{ CTRL.en = 1 }} op go() -> () {{ CTRL.en = 0 }} }} }}\n{DUP_BOARD}\nprogram p {{ use board demo as dev  cell n : u32 = 0  every 100ms {{ n = n + 1 }} }}"
    );
    let errs2 = resolve_errs(&src2);
    assert!(errs2.iter().any(|m| m.contains("duplicate state 'a'")), "{errs2:?}");
    assert!(errs2.iter().any(|m| m.contains("duplicate op 'go'")), "{errs2:?}");

    // Board instances.
    let src3 = format!(
        "device d3 {{ regs {{ CTRL : reg32 at 0x00 access rw {{}} }} }}\nboard bb {{ soc s {{ memory {{ flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }} clocks {{ sysclk : clock_source = 64MHz }} }}\n  x0 : d3 at 0x4000_0000\n  x0 : d3 at 0x4000_1000\n}}\nprogram p {{ use board bb as dev  cell n : u32 = 0  every 100ms {{ n = n + 1 }} }}"
    );
    assert!(resolve_errs(&src3).iter().any(|m| m.contains("duplicate instance 'x0'")));
}

// ─── Audit A15: hazardous identifiers are rejected, not pasted into C/IR ─────

#[test]
fn c_keywords_runtime_symbols_and_reserved_prefixes_are_rejected() {
    for (name, frag) in [
        ("while", "cell while : u32 = 0"),
        ("main", "cell main : u32 = 0"),
        ("__sneaky", "cell __sneaky : u32 = 0"),
    ] {
        let src = format!(
            "{DUP_BOARD}\nprogram p {{ use board demo as dev\n  {frag}\n  cell n : u32 = 0\n  every 100ms {{ n = n + 1 }} }}"
        );
        // `while`-as-ident may already fail at parse (keyword-free grammar
        // accepts it as Ident today); accept either a parse or resolve error.
        let tokens = lexer::lex(&src).expect("lex");
        match parser::parse(tokens) {
            Err(_) => continue, // rejected at parse — fine
            Ok(mut ast) => {
                let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
                ast.items.splice(0..0, std_items);
                let errs = resolver::resolve(&ast).expect_err(&format!("`{name}` must be rejected"));
                assert!(
                    errs.iter().any(|d| d.msg.contains("audit A15")),
                    "`{name}`: {errs:?}"
                );
            }
        }
    }
}
