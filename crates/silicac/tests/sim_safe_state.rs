//! Phase 1b: safe-state (§5.6).  On an unrecovered fault, the `safe` disposition
//! drives every device to its declared safe state by running its bounded,
//! non-yielding `safe` op (real register writes via leaf op-body lowering).

use silicac::sir::SirModule;
use silicac::{lexer, parser, resolver, sim};

fn resolve_str(src: &str) -> Result<SirModule, Vec<silicac::diag::Diag>> {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    resolver::resolve(&ast)
}

const RIG: &str = r#"
device motor {
  regs { CTRL : reg32 at 0x00 access rw { enable: bit[0] } }
  states { running, off }
  safe_state = off
  ops {
    op run()  -> () { CTRL.enable = 1 }
    op safe() -> () { CTRL.enable = 0 }
  }
}
board rig {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  i2c0   : i2c_controller at 0x4000_3000 { needs { clock = soc.sysclk } }
  env    : bme280 { needs { bus = i2c0 } }
  motor0 : motor at 0x5001_0000
}
program ctrl {
  use board rig as r
  let sensor = r.env
  let m      = r.motor0
  on sys.start { m.run() }
  every 1000ms on fault safe { let t = sensor.read_temp()? }
}
sim ctrl_sim for ctrl {
  inject bus_fault nak times 1
  run until 1500ms
}
"#;

#[test]
fn safe_disposition_drives_the_actuator_to_its_safe_state() {
    let sir = resolve_str(RIG)
        .unwrap_or_else(|e| panic!("resolve: {:?}", e.iter().map(|d| &d.msg).collect::<Vec<_>>()));
    let lines: Vec<String> = sim::run(&sir).render(&sir).lines().map(str::to_string).collect();
    let joined = lines.join("\n");

    // The motor is energized at boot, then driven off when the sensor faults.
    assert!(joined.contains("write motor0.reg(0x0).bit(0) = 1"), "energized at boot:\n{joined}");
    assert!(joined.contains("disposition: safe (nak)"), "safe disposition fired:\n{joined}");
    assert!(joined.contains("write motor0.reg(0x0).bit(0) = 0"), "safe op de-energized the motor:\n{joined}");
    assert!(joined.contains("SAFE-STATE: motor0 -> off"), "driven to declared safe state:\n{joined}");

    // The de-energize must come after the energize (ordering).
    let on = lines.iter().position(|l| l.contains("bit(0) = 1")).unwrap();
    let off = lines.iter().position(|l| l.contains("bit(0) = 0")).unwrap();
    assert!(on < off, "safe drive must follow the energize");
}

#[test]
fn safe_state_without_a_safe_op_is_an_error() {
    let src = r#"
device m {
  regs { CTRL : reg32 at 0x00 access rw {} }
  safe_state = off
  ops { op run() -> () {} }
}
board rig { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } } m0 : m at 0x5001_0000 }
program p { use board rig as r  let x = r.m0  on sys.start { } }
"#;
    let errs = resolve_str(src).expect_err("expected a mismatched-safe-decl error");
    assert!(errs.iter().any(|e| e.msg.contains("declares `safe_state` but has no `safe` op")),
        "got: {:?}", errs.iter().map(|e| &e.msg).collect::<Vec<_>>());
}

#[test]
fn a_safe_op_may_not_yield_indirectly() {
    // The safe op isn't flagged `yields`, but its body calls a yielding bus op.
    let src = r#"
device evil {
  needs { bus : i2c }
  safe_state = off
  ops { op safe() -> () { let x = bus.read_reg(0, 0)? } }
}
board rig {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  i2c0 : i2c_controller at 0x4000_3000 { needs { clock = soc.sysclk } }
  d0   : evil { needs { bus = i2c0 } }
}
program p { use board rig as r  let x = r.d0  on sys.start { } }
"#;
    let errs = resolve_str(src).expect_err("expected an indirect-yield error");
    assert!(errs.iter().any(|e| e.msg.contains("may not yield, even indirectly")),
        "got: {:?}", errs.iter().map(|e| &e.msg).collect::<Vec<_>>());
}

#[test]
fn out_of_range_register_field_is_an_error() {
    let src = r#"
device d { regs { R : reg8 at 0x00 access rw { f : bit[12] } } }
program p { on sys.start { } }
"#;
    let errs = resolve_str(src).expect_err("expected an out-of-range field error");
    assert!(errs.iter().any(|e| e.msg.contains("does not fit in 8-bit register")),
        "got: {:?}", errs.iter().map(|e| &e.msg).collect::<Vec<_>>());
}

#[test]
fn a_safe_op_may_not_yield() {
    let src = r#"
device bad {
  regs { CTRL : reg32 at 0x00 access rw {} }
  safe_state = off
  ops { op safe() -> () yields }
}
board rig {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } }
  d0 : bad at 0x5001_0000
}
program p { use board rig as r  let x = r.d0  on sys.start { } }
"#;
    let errs = resolve_str(src).expect_err("expected a safe-op-yields error");
    assert!(
        errs.iter().any(|e| e.msg.contains("`safe` op may not yield")),
        "got: {:?}", errs.iter().map(|e| &e.msg).collect::<Vec<_>>()
    );
}

// ─── §5.6 post-safe policy (audit 2026-07-04 A6) ─────────────────────────────

#[test]
fn safe_policy_reset_is_recorded_in_the_trace() {
    // The sim has no reboot model, so `safe_policy = reset` is recorded (and
    // the run halts either way) — the metal reboot is gated by
    // harness/safe_policy.sh.
    let src = r#"
board demo {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  t : thermostat at 0x4000_5000
}
device thermostat {
  regs { CTRL : reg32 at 0x00 access rw { enable: bit[0] }  TEMP : reg32 at 0x04 access ro {} }
  states { idle, ready }
  safe_state = idle
  ops {
    op power_on() -> () { CTRL.enable = 1  become ready }
    op read() when ready -> u32 { return TEMP }
    op safe() -> () { CTRL.enable = 0 }
  }
}
program app {
  use board demo as b
  safe_policy = reset
  let dev = b.t
  cell ticks : u32 = 0
  every 1000ms { dev.power_on() }
  every 100ms { let v = dev.read()  ticks = ticks + 1 }
}
sim app_sim for app { run until 350ms }
"#;
    let sir = resolve_str(src).expect("resolve");
    let joined = sim::run(&sir).render(&sir);
    assert!(joined.contains("SAFE-STATE: t -> idle"), "safe drive first:\n{joined}");
    assert!(joined.contains("SAFE-STATE RESET (safe_policy = reset"), "policy recorded:\n{joined}");
}

#[test]
fn duplicate_safe_policy_is_rejected() {
    let src = r#"
board demo { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
program app {
  use board demo as b
  safe_policy = hold
  safe_policy = reset
  cell n : u32 = 0
  every 100ms { n = n + 1 }
}
"#;
    let errs = resolve_str(src).expect_err("duplicate must error");
    assert!(errs.iter().any(|d| d.msg.contains("duplicate `safe_policy`")), "{errs:?}");
}

#[test]
fn default_escalate_reaches_layer3_and_drives_safe() {
    // Audit A8 (§4.4): the DEFAULT disposition is escalate, documented as
    // "never silently dropped" — it used to trace and continue (behaviorally
    // `skip`).  An unhandled fault now reaches Layer 3: devices drive safe and
    // the run stops, so a permanently-NAKing sensor can't feed stale data
    // forever.
    let src = r#"
device motor {
  regs { CTRL : reg32 at 0x00 access rw { enable: bit[0] } }
  states { running, off }
  safe_state = off
  ops {
    op run()  -> () { CTRL.enable = 1 }
    op safe() -> () { CTRL.enable = 0 }
  }
}
board rig {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  i2c0   : i2c_controller at 0x4000_3000 { needs { clock = soc.sysclk } }
  env    : bme280 { needs { bus = i2c0 } }
  motor0 : motor at 0x5001_0000
}
program ctrl {
  use board rig as r
  let sensor = r.env
  let m      = r.motor0
  cell n : u32 = 0
  on sys.start { m.run() }
  every 100ms {
    let t = sensor.read_temp()?
    n = n + 1
  }
}
sim ctrl_sim for ctrl {
  inject bus_fault nak times 1
  run until 500ms
}
"#;
    let sir = resolve_str(src).expect("resolve");
    let joined = sim::run(&sir).render(&sir);
    // The unhandled NAK escalates to Layer 3 …
    assert!(joined.contains("escalate (nak) → Layer 3"), "escalate must reach Layer 3:\n{joined}");
    // … which drives the motor to its safe state …
    assert!(joined.contains("SAFE-STATE: motor0 -> off"), "Layer 3 must drive safe:\n{joined}");
    // … and the system does NOT keep running on stale data (first read faults
    // at 100ms → n never increments).
    assert!(!joined.contains("cell n = 1"), "the run must stop at the escalated fault:\n{joined}");
}
