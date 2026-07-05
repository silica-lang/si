//! §3.5/SIL-003 (audit 2026-07-04 B6) — block bus transfer: `rx: buffer`
//! parameters pass by reference through composition, and ONE suspension moves
//! the whole multi-byte frame.

use silicac::sir::SirModule;
use silicac::{lexer, parser, resolver, sim};

fn resolve_str(src: &str) -> Result<SirModule, Vec<silicac::diag::Diag>> {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    resolver::resolve(&ast)
}

const PROG: &str = r#"
device envsense {
  needs { bus : i2c }
  ops {
    op sample(rx: buffer, n: u32) -> () or fault{nak, timeout, arblost} yields {
      return bus.read_block(0x76, 0xF7, rx, n)?
    }
  }
}
board sb {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  i2c0 : i2c_controller at 0x4000_3000 { needs { clock = soc.sysclk } }
  env  : envsense { needs { bus = i2c0 } }
}
program app {
  use board sb as b
  let sensor = b.env
  cell frame : buffer<6> = 0
  cell sum : u32 = 0
  every 200ms on fault skip {
    sensor.sample(frame, 6)?
    let s = 0
    for i in 0..6 { s = s + frame.get(i) }
    sum = s
  }
}
sim app_sim for app { run until 250ms }
"#;

#[test]
fn one_suspension_fills_the_whole_frame() {
    let sir = resolve_str(PROG).expect("resolve");
    let t = sim::run(&sir).render(&sir);
    // Exactly ONE suspend/resume pair per sample — never per byte (SIL-003).
    assert_eq!(t.matches("read_block() — suspend").count(), 1, "{t}");
    // The mock fills 0xB0..0xB5 → 1071.
    assert!(t.contains("cell sum = 1071"), "{t}");
}

#[test]
fn the_length_is_clamped_to_the_buffer_capacity() {
    let src = PROG.replace("sensor.sample(frame, 6)?", "sensor.sample(frame, 60)?");
    let sir = resolve_str(&src).expect("resolve");
    let t = sim::run(&sir).render(&sir);
    // Only 6 slots exist; the fill clamps and the sum stays 1071.
    assert!(t.contains("cell sum = 1071"), "{t}");
}

#[test]
fn a_non_buffer_argument_to_a_buffer_param_is_rejected() {
    let src = PROG.replace("sensor.sample(frame, 6)?", "sensor.sample(sum, 6)?");
    let errs = resolve_str(&src).expect_err("u32 cell is not a buffer");
    assert!(errs.iter().any(|d| d.msg.contains("must be a buffer<N> cell")), "{errs:?}");
}

#[test]
fn block_reads_emit_cnt_program_and_fifo_drain_on_both_backends() {
    let sir = resolve_str(PROG).expect("resolve");
    let c = silicac::backend::c::CBackend::with_target(silicac::backend::Target::MetalNrf52840).emit(&sir);
    assert!(c.contains("CNT (block, audit B6)"), "C kick programs CNT:\n{c}");
    assert!(c.contains("__buf_frame[__bi] = (uint8_t)"), "C resume drains into the buffer:\n{c}");
    let ll = silicac::backend::llvm::LlvmBackend::with_target(silicac::backend::Target::MetalNrf52840).emit(&sir);
    assert!(ll.contains("CNT (block, audit B6)"), "LLVM kick programs CNT:\n{ll}");
    assert!(ll.contains("DR (FIFO pop)"), "LLVM resume drains the FIFO:\n{ll}");
}
