//! §11 Phase 0 (audit 2026-07-04 E4) — the on-metal structured trace ring:
//! 32 × (timestamp µs, kind, arg) words + a monotone index, no strings on
//! device (the host renders).  Behavioral proof: harness/trace_ring.sh reads
//! the ring back from Renode RAM on both backends.

use silicac::backend::{c, llvm, Target};
use silicac::sir::SirModule;
use silicac::{lexer, parser, resolver};

fn resolve_str(src: &str) -> SirModule {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    resolver::resolve(&ast).expect("resolve")
}

const PROG: &str = r#"
board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
program p {
  use board b as dev
  cell n : u32 = 0
  every 100ms { n = n + 1 }
}
sim s1 for p { run until 250ms }
"#;

#[test]
fn the_c_backend_emits_the_ring_and_all_four_kinds() {
    let sir = resolve_str(PROG);
    let out = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(out.contains("volatile uint32_t __trace_ring[__TRACE_N * 3U];"), "{out}");
    assert!(out.contains("volatile uint32_t __trace_idx"), "{out}");
    assert!(out.contains("__trace(1U, 0U); /* trace ring: fire"), "reaction fire:\n{out}");
    assert!(out.contains("__trace(3U, kind); /* trace ring: safe state"), "{out}");
    assert!(out.contains("__trace(4U, __si_ticks_skipped);"), "catch-up:\n{out}");
    // No strings anywhere near the ring — the host renders (§4.3).
    assert!(!out.contains("__trace(\""), "no on-device strings");
}

#[test]
fn the_llvm_backend_mirrors_the_ring() {
    let sir = resolve_str(PROG);
    let out = llvm::LlvmBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(out.contains("@__trace_ring = global [96 x i32] zeroinitializer"), "{out}");
    assert!(out.contains("define void @__trace(i32 %kind, i32 %arg)"), "{out}");
    assert!(out.contains("call void @__trace(i32 1, i32 0)"), "fire at dispatch:\n{out}");
    assert!(out.contains("call void @__trace(i32 3, i32 %kind)"), "safe state:\n{out}");
}

#[test]
fn yielding_reactions_trace_fresh_fires_only() {
    // A bus reaction: the fire trace lives in the case-0 (fresh) dispatch, so
    // resumes do not double-count.
    let src = r#"
board rig {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  i2c0 : i2c_controller at 0x4000_3000 { needs { clock = soc.sysclk } }
  env  : bme280 { needs { bus = i2c0 } }
}
program p { use board rig as r
  let sensor = r.env
  cell n : u32 = 0
  every 200ms on fault skip { let t = sensor.read_temp()?
    n = n + 1 }
}
sim s1 for p { run until 250ms }
"#;
    let sir = resolve_str(src);
    let cs = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(cs.contains("case 0U: __trace(1U, 0U);"), "fresh-fire only:\n{cs}");
    let ll = llvm::LlvmBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(ll.contains("; trace ring: fresh fire (audit E4)"), "{ll}");
}
