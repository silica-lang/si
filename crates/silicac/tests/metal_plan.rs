//! Audit 2026-07-04 C6 — the shared metal plan: NVIC decisions (which IRQs,
//! what priorities, when the tick runs) are made ONCE in `backend::irq_plan`/
//! `module_needs_tick`, and both printers consume them.  This test is the
//! regression net: it extracts the actual IPR bytes from BOTH emissions and
//! asserts they agree with the plan — an H3-class divergence (one backend
//! deciding differently) fails here.

use silicac::backend::{c, irq_plan, llvm, module_needs_tick, Target};
use silicac::sir::SirModule;
use silicac::{lexer, parser, resolver};

fn resolve_str(src: &str) -> SirModule {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    resolver::resolve(&ast).expect("resolve")
}

/// A program exercising every IRQ class: every (TIMER1), on-event (GPIOTE),
/// a yielding bus op (bus IRQ), and now() + within (TIMER2 tick).
const FULL: &str = r#"
board rig {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  gpio_c : gpio at 0x4002_0800 { needs { clock = soc.sysclk } }
  btn : gpio.pin = gpio_c.pin(13) as input pulling up
  i2c0 : i2c_controller at 0x4000_3000 { needs { clock = soc.sysclk } }
  env  : bme280 { needs { bus = i2c0 } }
}
program app {
  use board rig as b
  let button = b.btn
  let sensor = b.env
  cell n : u32 = 0
  cell t : u64 = 0
  every 100ms within 50ms on fault skip {
    let v = sensor.read_temp()?
    n = n + v
  }
  on button.falling { t = now() as u64 }
}
sim s1 for app { run until 250ms }
"#;

/// Pull `IPR[irqn] = byte` writes out of an emission: C writes
/// `*(volatile uint8_t *)0xe000e40NUL = 0xXXU`, LLVM `store volatile i8 -?D,
/// ptr %tK` after `inttoptr i64 3758153728+N`.  Parse both robustly by
/// scanning for the IPR address constant.
fn c_ipr(out: &str, irqn: u8) -> Option<u8> {
    let addr = format!("0x{:08x}UL = 0x", 0xE000_E400u64 + irqn as u64);
    let at = out.find(&addr)?;
    let rest = &out[at + addr.len()..];
    let hex: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
    u8::from_str_radix(&hex, 16).ok()
}

fn llvm_ipr(out: &str, irqn: u8) -> Option<u8> {
    // m_store8 emits: %tN = inttoptr i64 <addr> to ptr \n store volatile i8 <val>, ptr %tN
    let addr = (0xE000_E400u64 + irqn as u64).to_string();
    let needle = format!("= inttoptr i64 {} to ptr", addr);
    let at = out.find(&needle)?;
    let rest = &out[at..];
    let store_at = rest.find("store volatile i8 ")?;
    let val_str: String = rest[store_at + "store volatile i8 ".len()..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    val_str.parse::<i16>().ok().map(|v| v as u8)
}

#[test]
fn both_backends_agree_with_the_shared_irq_plan() {
    let sir = resolve_str(FULL);
    let plan = irq_plan(&sir);
    assert!(module_needs_tick(&sir), "now()+within+await ⇒ tick");
    // All four lines planned.
    for irqn in [6u8, 8, 9, 10] {
        assert!(plan.iter().any(|p| p.irqn == irqn), "IRQ{irqn} missing from the plan");
    }
    let cs = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    let ll = llvm::LlvmBackend::with_target(Target::MetalNrf52840).emit(&sir);
    for p in &plan {
        let cv = c_ipr(&cs, p.irqn);
        let lv = llvm_ipr(&ll, p.irqn);
        assert_eq!(cv, Some(p.ipr), "C IPR for IRQ{} ({}) diverged from the plan", p.irqn, p.what);
        assert_eq!(lv, Some(p.ipr), "LLVM IPR for IRQ{} ({}) diverged from the plan", p.irqn, p.what);
    }
}

#[test]
fn a_deadline_only_program_gets_the_tick_on_both_backends() {
    // The divergence found while building C6: LLVM's tick condition was
    // missing the `within`-deadline term.
    let sir = resolve_str(
        r#"
board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
program p {
  use board b as dev
  cell n : u32 = 0
  every 100ms within 20ms { n = n + 1 }
}
sim s1 for p { run until 250ms }
"#,
    );
    assert!(module_needs_tick(&sir));
    let cs = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(cs.contains("TIMER2: 1MHz free-running system tick"), "{cs}");
    let ll = llvm::LlvmBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(
        llvm_ipr(&ll, 10).is_some(),
        "LLVM must program the TIMER2 tick for a deadline-only program (the C6 bugfix):\n{ll}"
    );
}
