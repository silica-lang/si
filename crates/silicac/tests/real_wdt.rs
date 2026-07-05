//! Audit 2026-07-04 C4 — the REAL nRF52840 watchdog: std/nrf_wdt.si declares
//! the actual peripheral map and the backends derive the feed/start protocol
//! from the register NAMES (RR0/CRV/START = nRF; CR/RLR/KR = abstract).
//! Behavioral proof: harness/real_wdt.sh against Renode's own model.

use silicac::backend::{c, llvm, Target};
use silicac::sir::SirModule;
use silicac::{lexer, parser, resolver};

fn resolve_str(src: &str) -> Result<SirModule, Vec<silicac::diag::Diag>> {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    resolver::resolve(&ast)
}

fn prog(wdt_ty: &str) -> String {
    format!(
        r#"
board demo {{
  soc s {{ memory {{ flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }} clocks {{ sysclk : clock_source = 64MHz }} }}
  i2c0 : i2c_controller at 0x4000_3000 {{ needs {{ clock = soc.sysclk }} }}
  env  : bme280 {{ needs {{ bus = i2c0 }} }}
  wdt0 : {wdt_ty} at 0x4001_0000 {{ config {{ timeout = 50ms }} }}
}}
program app {{
  use board demo as b
  let sensor = b.env
  cell samples : u32 = 0
  every 100ms {{
    let t = sensor.read_temp()?
    samples = samples + 1
  }}
}}
sim app_sim for app {{ run until 350ms }}
"#
    )
}

#[test]
fn nrf_wdt_emits_the_real_protocol_on_both_backends() {
    let sir = resolve_str(&prog("nrf_wdt")).expect("resolve");
    let cs = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    // 50ms × 32768/1000 = 1638 = 0x666 ticks; key 0x6E524635; base 0x4001_0000.
    assert!(cs.contains("0x40010504UL = 0x666UL; /* WDT CRV"), "{cs}");
    assert!(cs.contains("0x40010508UL = 0x1UL; /* WDT RREN"), "{cs}");
    assert!(cs.contains("0x40010000UL = 0x1UL; /* WDT TASKS_START"), "{cs}");
    assert!(cs.contains("0x40010600UL = 0x6e524635UL"), "feed key:\n{cs}");
    // The idle feed targets RR0 with the key, not KR/0xAAAA.
    assert!(cs.contains("*(volatile uint32_t *)0x40010600UL = 0x6e524635UL; } /* feed on clean idle"), "{cs}");
    let ll = llvm::LlvmBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(ll.contains("WDT CRV"), "{ll}");
    assert!(ll.contains("1850885685"), "feed key (0x6E524635) in LLVM:\n{ll}");
}

#[test]
fn the_abstract_wdt_protocol_is_still_supported() {
    let sir = resolve_str(&prog("wdt")).expect("resolve");
    let cs = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(cs.contains("WDT RLR: reload (ms)"), "{cs}");
    assert!(cs.contains("0x40010008UL = 0xaaaaUL; /* WDT KR: initial feed */"), "{cs}");
}

#[test]
fn crv_respects_the_hardware_minimum() {
    // A 1ms window is 32.768 ticks → 32, above the hardware min 15; the helper
    // clamps anything shorter (sub-ms is already rejected by the where-bound).
    let src = prog("nrf_wdt").replace("timeout = 50ms", "timeout = 1ms");
    let sir = resolve_str(&src).expect("resolve");
    let cs = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(cs.contains("0x40010504UL = 0x20UL; /* WDT CRV"), "1ms → 32 ticks:\n{cs}");
}
