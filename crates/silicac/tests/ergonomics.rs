//! Audit 2026-07-04 D6 — container/idiom ergonomics.

use silicac::sir::SirModule;
use silicac::{lexer, parser, resolver, sim};

fn resolve_str(src: &str) -> Result<SirModule, Vec<silicac::diag::Diag>> {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    resolver::resolve(&ast)
}

const BOARD: &str = r#"
board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
"#;

#[test]
fn container_cells_may_omit_the_dead_initializer() {
    let sir = resolve_str(&format!(
        "{BOARD}program p {{ use board b as dev\n  cell r : ring<u32, 4>\n  cell buf : buffer<8>\n  cell pl : pool<u32, 2>\n  cell a : array<u16, 4>\n  cell n : u32 = 0\n  every 100ms {{ r.push(1)\n    n = r.len() }}\n}}\nsim s1 for p {{ run until 150ms }}"
    ))
    .expect("containers without initializers");
    let t = sim::run(&sir).render(&sir);
    assert!(t.contains("cell n = 1"), "{t}");

    // A scalar still requires one, with a helpful message.
    let tokens = lexer::lex(&format!("{BOARD}program p {{ cell n : u32 }}")).expect("lex");
    let e = parser::parse(tokens).expect_err("scalar needs init");
    assert!(e.msg.contains("scalar cell needs an initializer"), "{e:?}");
}

#[test]
fn pool_exhaustion_predicates_work() {
    let t = sim::run(
        &resolve_str(&format!(
            "{BOARD}program p {{ use board b as dev\n  cell pl : pool<u32, 2>\n  cell grabbed : u32 = 0\n  cell refused : u32 = 0\n  every 100ms {{ if pl.is_full() {{ refused = refused + 1 }} else {{ let h = pl.alloc()\n      grabbed = grabbed + 1 }} }}\n}}\nsim s1 for p {{ run until 450ms }}"
        ))
        .expect("resolve"),
    )
    .render(
        &resolve_str(&format!(
            "{BOARD}program p {{ use board b as dev\n  cell pl : pool<u32, 2>\n  cell grabbed : u32 = 0\n  cell refused : u32 = 0\n  every 100ms {{ if pl.is_full() {{ refused = refused + 1 }} else {{ let h = pl.alloc()\n      grabbed = grabbed + 1 }} }}\n}}\nsim s1 for p {{ run until 450ms }}"
        ))
        .expect("resolve"),
    );
    // 2 slots: ticks 1-2 alloc, ticks 3-4 refused.
    assert!(t.contains("cell grabbed = 2"), "{t}");
    assert!(t.contains("cell refused = 2"), "{t}");
}

#[test]
fn the_boot_init_typestate_idiom_proves_across_reactions() {
    // examples/typestate.si's shape: sys.start establishes `ready`; the
    // steady-state reaction's `when ready` call is statically proven.
    let src = r#"
device thermostat {
  regs { CTRL : reg32 at 0x00 access rw { enable: bit[0] }   TEMP : reg32 at 0x04 access ro {} }
  states { idle, ready }
  ops {
    op power_on() -> () { CTRL.enable = 1  become ready }
    op read() when ready -> u32 { return TEMP }
  }
}
board demo {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  t : thermostat at 0x5000_0000
}
program app {
  use board demo as b
  let dev = b.t
  cell samples : u32 = 0
  on sys.start { dev.power_on() }
  every 100ms { let v = dev.read()
    samples = samples + 1 }
}
sim s1 for app { run until 250ms }
"#;
    resolve_str(src).expect("boot-established state proves the steady-state guard");
    // And WITHOUT the boot reaction it is a compile error.
    let broken = src.replace("on sys.start { dev.power_on() }", "");
    let errs = resolve_str(&broken).expect_err("unproven when-guard");
    assert!(errs.iter().any(|d| d.msg.contains("ready") || d.msg.contains("state")), "{errs:?}");
}
