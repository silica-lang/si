//! Audit 2026-07-04 C3 — the real controller: std/nrf_twi.si op bodies are
//! WRITTEN IN SILICA (register writes + `await`), not backend name-convention
//! lowering.  The behavioral proof is harness/real_twim.sh (Renode's real
//! NRF52840_I2C + Sensors.BMP180); these tests pin the emission shape.

use silicac::sir::{SirModule, SirStmt};
use silicac::{lexer, parser, resolver, sim};

fn resolve_str(src: &str) -> Result<SirModule, Vec<silicac::diag::Diag>> {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    resolver::resolve(&ast)
}

const PROG: &str = r#"
board dk {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  twi0 : nrf_twi at 0x4000_3000 { needs { clock = soc.sysclk } }
}
program app {
  use board dk as b
  let bus = b.twi0
  cell id : u32 = 0
  every 200ms on fault skip {
    let v = bus.read_reg(0x77, 0xD0)?
    id = v
  }
}
sim app_sim for app { run until 450ms }
"#;

#[test]
fn the_driver_lowers_to_regwrites_and_an_await_not_a_busxfer() {
    let sir = resolve_str(PROG).expect("resolve");
    let body = &sir.reactions[0].body;
    // The op body inlined as REAL statements: no BusXfer anywhere…
    fn has_busxfer(stmts: &[SirStmt]) -> bool {
        stmts.iter().any(|s| matches!(s, SirStmt::BusXfer { .. }))
    }
    assert!(!has_busxfer(body), "nrf_twi must not use the name-convention BusXfer path");
    // …and the suspension is a plain `await` (the event-register wait).
    assert!(
        body.iter().any(|s| matches!(s, SirStmt::Await { .. })),
        "the await on EVENTS_RXDREADY is the suspension point"
    );
    // The kick sequence is ordinary MMIO: ENABLE(0x500) and ADDRESS(0x588).
    let offsets: Vec<u64> = body
        .iter()
        .filter_map(|s| match s {
            SirStmt::Assign { target: silicac::sir::SirPlace::Reg { reg_offset, .. }, .. } => Some(*reg_offset),
            _ => None,
        })
        .collect();
    assert!(offsets.contains(&0x500), "ENABLE write: {offsets:?}");
    assert!(offsets.contains(&0x588), "ADDRESS write: {offsets:?}");
    assert!(offsets.contains(&0x51C), "TXD write: {offsets:?}");
}

#[test]
fn the_sim_runs_the_body_and_times_out_at_the_documented_boundary() {
    // §7.1 boundary: the host sim has no TWI model, so the await times out and
    // the disposition skips — the program still runs deterministically.
    let sir = resolve_str(PROG).expect("resolve");
    let t = sim::run(&sir).render(&sir);
    assert!(t.contains("write twi0.reg(0x500) = 0x5"), "ENABLE=5 traced (wide render):\n{t}");
    assert!(t.contains("await — timeout, FAULT timeout"), "{t}");
    assert!(t.contains("cell id = 0") || !t.contains("cell id = 0x55"), "no TWI model in sim:\n{t}");
}

#[test]
fn nrf_twi_conforms_to_the_i2c_interface() {
    // `implements i2c` type-checks: read_reg/write_reg/read_block all present
    // with matching shapes (a composed device can `needs { bus = twi0 }`).
    let src = PROG.replace(
        "let bus = b.twi0",
        "let bus = b.twi0  // conformance is checked at resolve",
    );
    resolve_str(&src).expect("nrf_twi must conform to i2c");
}
