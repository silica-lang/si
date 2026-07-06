//! §7.4 (audit 2026-07-04 E6) — tickless idle: the 1ms TIMER2 tick self-disarms
//! when its only consumers (awaits/deadlines) are idle, and arming re-enables
//! it.  Gating is NEVER applied when now()/watchdog need continuous ticks.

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

const BOARD: &str = r#"
board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
"#;

fn await_prog() -> String {
    format!(
        "{BOARD}program p {{ use board b as dev\n  cell ready : u32 = 0\n  cell done : u32 = 0\n  every 1000ms on fault skip {{ await ready == 1 within 200ms else fault nr\n    done = done + 1 }}\n  every 1050ms {{ ready = 1 }}\n}}\nsim s1 for p {{ run until 250ms }}"
    )
}

#[test]
fn awaits_only_programs_get_the_gated_tick_on_both_backends() {
    let sir = resolve_str(&await_prog());
    let cs = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(cs.contains("static void __tick_wake(void)"), "{cs}");
    assert!(cs.contains("__tick_wake(); /* tickless (audit E6): re-arm"), "{cs}");
    assert!(cs.contains("tickless: INTENCLR COMPARE[0] (audit E6)"), "{cs}");
    let ll = llvm::LlvmBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(ll.contains("define void @__tick_wake()"), "{ll}");
    assert!(ll.contains("call void @__tick_wake() ; tickless (audit E6)"), "{ll}");
    assert!(ll.contains("tickless: INTENCLR COMPARE[0] (audit E6)"), "{ll}");
}

#[test]
fn now_users_keep_the_permanent_tick() {
    // now() needs the wrap bookkeeping — gating must NOT apply.
    let src = format!(
        "{BOARD}program p {{ use board b as dev\n  cell ready : u32 = 0\n  cell t : u64 = 0\n  every 1000ms on fault skip {{ await ready == 1 within 200ms else fault nr\n    t = now() as u64 }}\n  every 1050ms {{ ready = 1 }}\n}}\nsim s1 for p {{ run until 250ms }}"
    );
    let sir = resolve_str(&src);
    let cs = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(!cs.contains("__tick_wake"), "now() forbids gating:\n{cs}");
    let ll = llvm::LlvmBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(!ll.contains("__tick_wake"), "{ll}");
}

#[test]
fn watchdog_users_keep_the_permanent_tick() {
    let src = format!(
        r#"{BOARD}board rig {{
  soc s {{ memory {{ flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }} clocks {{ sysclk : clock_source = 64MHz }} }}
  wdt0 : wdt at 0x4001_0000 {{ config {{ timeout = 100ms }} }}
}}
program p {{ use board rig as r
  cell ready : u32 = 0
  cell done : u32 = 0
  every 1000ms on fault skip {{ await ready == 1 within 200ms else fault nr
    done = done + 1 }}
  every 1050ms {{ ready = 1 }}
}}
sim s1 for p {{ run until 250ms }}"#
    );
    let sir = resolve_str(&src);
    let cs = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(!cs.contains("__tick_wake"), "the watchdog wake cadence forbids gating:\n{cs}");
}
