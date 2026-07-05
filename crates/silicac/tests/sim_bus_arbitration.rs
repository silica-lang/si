//! P6-9 (§5.2) — multi-consumer bus arbitration in the simulator (the oracle).
//!
//! Two reactions reading two sensors on the SAME I²C controller contend for the
//! one bus.  A low-priority `every` owns the bus first; a higher-priority button
//! contends mid-transfer, BLOCKS (joins the waiter queue), and is GRANTED the bus
//! the instant the first transfer completes — priority-ordered, no read lost.

use silicac::sir::SirModule;
use silicac::{lexer, parser, resolver, sim};

fn resolve_str(src: &str) -> SirModule {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    resolver::resolve(&ast)
        .unwrap_or_else(|e| panic!("resolve: {:?}", e.iter().map(|d| &d.msg).collect::<Vec<_>>()))
}

const PROG: &str = r#"
board demo {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  gpio0 : nrf_gpio at 0x5000_0000
  i2c0  : i2c_controller at 0x4000_3000 { needs { clock = soc.sysclk } }
  env_a : bme280 { needs { bus = i2c0 } }
  env_b : bme280 { needs { bus = i2c0 } }
  btn   : nrf_gpio.pin = gpio0.pin(11) as input pulling up
}
program app {
  use board demo as b
  let sensor_a = b.env_a
  let sensor_b = b.env_b
  let button   = b.btn
  cell sa : u32 = 0
  cell sb : u32 = 0
  every 1000ms { let t = sensor_a.read_temp()?   sa = sa + 1 }
  on button.falling { let t = sensor_b.read_temp()?   sb = sb + 1 }
}
sim app_sim for app {
  inject btn.falling at 1000001us
  run until 1100ms
}
"#;

fn lines(sir: &SirModule) -> Vec<String> {
    sim::run(sir).render(sir).lines().map(str::to_string).collect()
}

#[test]
fn contending_reactions_block_then_get_granted_priority_ordered() {
    let sir = resolve_str(PROG);
    let ls = lines(&sir);
    let joined = ls.join("\n");

    // The low-priority `every` (reaction#0) claims the bus first at 1000ms.
    assert!(
        ls.iter().any(|l| l.contains("bus i2c0.read_reg() — suspend") && l.contains("1000.000ms")),
        "the every reaction must claim the bus at 1000ms:\n{joined}"
    );
    // The higher-priority button (reaction#1) contends 1µs later and BLOCKS.
    assert!(joined.contains("BLOCKED reaction#1"), "the button must block on the busy bus:\n{joined}");
    // When the first transfer completes the bus is GRANTED to the waiter.
    assert!(joined.contains("GRANTED reaction#1"), "the waiter must be granted the freed bus:\n{joined}");
    // BLOCKED precedes GRANTED for that reaction.
    let blocked = ls.iter().position(|l| l.contains("BLOCKED reaction#1")).unwrap();
    let granted = ls.iter().position(|l| l.contains("GRANTED reaction#1")).unwrap();
    assert!(blocked < granted, "block must precede grant:\n{joined}");

    // BOTH reads complete — neither is lost (the whole point of arbitration).
    assert!(
        ls.iter().any(|l| l.contains("cell sa = 1")),
        "the every's read must complete (sa=1):\n{joined}"
    );
    assert!(
        ls.iter().any(|l| l.contains("cell sb = 1")),
        "the button's read must complete (sb=1):\n{joined}"
    );
}

#[test]
fn equal_priority_grant_ties_break_to_the_lowest_reaction_id() {
    // Audit A3: the sim used to grant equal-priority waiters in ARRIVAL order
    // while both metal backends grant the lowest reaction id — a silent
    // sim≠metal divergence at equal priorities.  Two same-priority buttons
    // contend while the bus is busy, the HIGHER-id one enqueues FIRST; the
    // grant must still go to the lowest id.
    let sir = resolve_str(
        r#"
board demo {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  gpio0 : nrf_gpio at 0x5000_0000
  i2c0  : i2c_controller at 0x4000_3000 { needs { clock = soc.sysclk } }
  env_a : bme280 { needs { bus = i2c0 } }
  env_b : bme280 { needs { bus = i2c0 } }
  env_c : bme280 { needs { bus = i2c0 } }
  btn_b : nrf_gpio.pin = gpio0.pin(11) as input pulling up
  btn_c : nrf_gpio.pin = gpio0.pin(12) as input pulling up
}
program app {
  use board demo as b
  let sensor_a = b.env_a
  let sensor_b = b.env_b
  let sensor_c = b.env_c
  let button_b = b.btn_b
  let button_c = b.btn_c
  cell sa : u32 = 0
  cell sb : u32 = 0
  cell sc : u32 = 0
  every 1000ms { let t = sensor_a.read_temp()?   sa = sa + 1 }
  on button_b.falling { let t = sensor_b.read_temp()?   sb = sb + 1 }
  on button_c.falling { let t = sensor_c.read_temp()?   sc = sc + 1 }
}
sim app_sim for app {
  inject btn_c.falling at 1000000500ns
  inject btn_b.falling at 1000001000ns
  run until 1100ms
}
"#,
    );
    let ls = lines(&sir);
    let joined = ls.join("\n");
    // Both buttons block while the every's transfer is in flight.
    assert!(joined.contains("BLOCKED reaction#2"), "btn_c (id 2) must block first:\n{joined}");
    assert!(joined.contains("BLOCKED reaction#1"), "btn_b (id 1) must block second:\n{joined}");
    // The freed bus goes to the LOWEST id (reaction#1) despite reaction#2
    // having enqueued first.
    let g1 = ls.iter().position(|l| l.contains("GRANTED reaction#1")).expect("grant #1");
    let g2 = ls.iter().position(|l| l.contains("GRANTED reaction#2")).expect("grant #2");
    assert!(g1 < g2, "equal-priority tie must break to the lowest reaction id:\n{joined}");
    // All three reads complete.
    for c in ["cell sa = 1", "cell sb = 1", "cell sc = 1"] {
        assert!(ls.iter().any(|l| l.contains(c)), "{c} missing:\n{joined}");
    }
}
