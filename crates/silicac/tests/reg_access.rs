//! §4.2/D04 — register access semantics (audit #35, P0-2a).
//!
//! Per-field access is threaded resolver→SIR→backend, and illegal directions
//! (writing `ro`, reading `wo`) are compile errors.  The codegen test proves a
//! `w1c` *field* inside an `rw` register reaches the backend as a single masked
//! write (no read-modify-write that would clobber its sibling status bits).

use silicac::backend::{c, Target};
use silicac::sim;
use silicac::sir::SirModule;
use silicac::{lexer, parser, resolver};

fn resolve_err(src: &str) -> Vec<String> {
    let tokens = lexer::lex(src).expect("lex");
    let ast = parser::parse(tokens).expect("parse");
    match resolver::resolve(&ast) {
        Ok(_) => panic!("expected a resolve error, got success"),
        Err(e) => e.iter().map(|d| d.msg.clone()).collect(),
    }
}

fn emit_metal(src: &str) -> String {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    let sir: SirModule = resolver::resolve(&ast)
        .unwrap_or_else(|e| panic!("resolve: {:?}", e.iter().map(|d| &d.msg).collect::<Vec<_>>()));
    c::CBackend::with_target(Target::MetalNrf52840).emit(&sir)
}

const BOARD: &str = r#"
board b {
  soc nrf52840 {
    memory { flash : region at 0x0 size 256K   ram : region at 0x2000_0000 size 64K }
    clocks { sysclk : clock_source = 64MHz }
  }
  dev0 : statusdev at 0x40000000
}
"#;

/// Wrap a `statusdev` device definition + a program that calls `op_name` so the
/// op body is actually lowered (uncalled ops are never lowered).
fn program(device: &str, op_name: &str) -> String {
    format!(
        "{device}\n{BOARD}\nprogram p {{\n  use board b as bb\n  let d = bb.dev0\n  on sys.start {{ d.{op_name}() }}\n}}\n"
    )
}

#[test]
fn writing_a_read_only_register_is_an_error() {
    let dev = "device statusdev { regs { R : reg32 at 0x0 access ro {} } ops { op bad() -> () { R = 1 } } }";
    let errs = resolve_err(&program(dev, "bad"));
    assert!(errs.iter().any(|e| e.contains("cannot write read-only register")), "{errs:?}");
}

#[test]
fn reading_a_write_only_register_is_an_error() {
    let dev = "device statusdev { regs { W : reg32 at 0x0 access wo {} } ops { op bad() -> u32 { return W } } }";
    let errs = resolve_err(&program(dev, "bad"));
    assert!(errs.iter().any(|e| e.contains("cannot read write-only register")), "{errs:?}");
}

#[test]
fn writing_a_read_only_field_is_an_error() {
    let dev = "device statusdev { regs { SR : reg32 at 0x0 access rw { st: bit[0] access ro } } ops { op bad() -> () { SR.st = 1 } } }";
    let errs = resolve_err(&program(dev, "bad"));
    assert!(errs.iter().any(|e| e.contains("cannot write read-only field")), "{errs:?}");
}

#[test]
fn reading_a_write_only_field_is_an_error() {
    let dev = "device statusdev { regs { CR : reg32 at 0x0 access rw { k: bit[0] access wo } } ops { op bad() -> u32 { return CR.k } } }";
    let errs = resolve_err(&program(dev, "bad"));
    assert!(errs.iter().any(|e| e.contains("cannot read write-only field")), "{errs:?}");
}

#[test]
fn rmw_of_a_read_to_clear_register_is_an_error() {
    // A field write to an `rc` register would read-modify-write — and the read
    // clears it — so it must be rejected.
    let dev = "device statusdev { regs { ST : reg32 at 0x0 access rc { f: bit[0] } } ops { op bad() -> () { ST.f = 1 } } }";
    let errs = resolve_err(&program(dev, "bad"));
    assert!(errs.iter().any(|e| e.contains("read-side-effect")), "{errs:?}");
}

#[test]
fn rmw_of_a_pop_on_read_register_is_an_error() {
    // The `pop_on_read` modifier marks a read side effect even on an `rw`
    // register — a partial (field) write still RMWs and must be rejected.
    let dev = "device statusdev { regs { ST : reg32 at 0x0 access rw pop_on_read { f: bit[0] } } ops { op bad() -> () { ST.f = 1 } } }";
    let errs = resolve_err(&program(dev, "bad"));
    assert!(errs.iter().any(|e| e.contains("read-side-effect")), "{errs:?}");
}

#[test]
fn w1c_field_in_a_pop_on_read_register_is_allowed() {
    // A `w1c` field is a single write (no read), so it is fine even when the
    // register has a read side effect — must resolve without error.
    let dev = "device statusdev { regs { ST : reg32 at 0x0 access rw pop_on_read { ack: bit[0] access w1c } } ops { op ok() -> () { ST.ack = 1 } } }";
    let tokens = lexer::lex(&program(dev, "ok")).expect("lex");
    let ast = parser::parse(tokens).expect("parse");
    assert!(resolver::resolve(&ast).is_ok(), "w1c field write should be allowed on a pop_on_read register");
}

#[test]
fn sim_models_read_to_clear() {
    // seed the rc register to 5; the first read returns 5 and CLEARS it, so the
    // second read returns 0.
    let dev = "device clr { regs { ST : reg32 at 0x0 access rc {} } ops { op seed(v: u32) -> () { ST = v }  op get() -> u32 { return ST } } }";
    let src = format!(
        "{dev}\n{BOARD}\nprogram p {{\n  use board b as bb\n  let d = bb.dev0\n  cell a : u32 = 0\n  cell c : u32 = 0\n  on sys.start {{ d.seed(5)  a = d.get()  c = d.get() }}\n}}\nsim s for p {{ run until 1ms }}\n"
    )
    .replace("dev0 : statusdev", "dev0 : clr");
    let tokens = lexer::lex(&src).expect("lex");
    let ast = parser::parse(tokens).expect("parse");
    let sir: SirModule = resolver::resolve(&ast)
        .unwrap_or_else(|e| panic!("resolve: {:?}", e.iter().map(|d| &d.msg).collect::<Vec<_>>()));
    let out = sim::run(&sir).render(&sir);
    assert!(out.contains("cell a = 5"), "first rc read returns the seeded value:\n{out}");
    assert!(out.contains("cell c = 0"), "second rc read returns 0 (read cleared it):\n{out}");
}

fn run_sim(dev: &str, dev_name: &str, body: &str, cells: &str) -> String {
    let src = format!(
        "{dev}\n{BOARD}\nprogram p {{\n  use board b as bb\n  let d = bb.dev0\n{cells}\n  on sys.start {{ {body} }}\n}}\nsim s for p {{ run until 1ms }}\n"
    )
    .replace("dev0 : statusdev", &format!("dev0 : {dev_name}"));
    let tokens = lexer::lex(&src).expect("lex");
    let ast = parser::parse(tokens).expect("parse");
    let sir: SirModule = resolver::resolve(&ast)
        .unwrap_or_else(|e| panic!("resolve: {:?}", e.iter().map(|d| &d.msg).collect::<Vec<_>>()));
    sim::run(&sir).render(&sir)
}

#[test]
fn rc_read_inside_a_poll_condition_clears_the_register() {
    // P7-6a: a read-to-clear register read buried in a `poll` condition clears it
    // too — so a later read sees 0 (matching metal, where the volatile read
    // clears in hardware).  Before P7-6a only assignment-RHS reads cleared, so a
    // condition read left the register stale.  `poll SR.rdy == 1` reads SR (rc);
    // once satisfied, SR must read back as 0.
    let dev = "device pdev { regs { SR : reg32 at 0x0 access rc { rdy: bit[0] } } ops { \
        op seed(v: u32) -> () { SR = v } \
        op wait() -> () or fault{timeout} { poll SR.rdy == 1 within 2ms else fault timeout } \
        op get() -> u32 { return SR } } }";
    let src = format!(
        "{dev}\n{BOARD}\nprogram p {{\n  use board b as bb\n  let d = bb.dev0\n  cell c : u32 = 9\n  every 1000ms on fault skip {{ d.seed(1)  d.wait()?  c = d.get() }}\n}}\nsim s for p {{ run until 1500ms }}\n"
    )
    .replace("dev0 : statusdev", "dev0 : pdev");
    let tokens = lexer::lex(&src).expect("lex");
    let ast = parser::parse(tokens).expect("parse");
    let sir: SirModule = resolver::resolve(&ast)
        .unwrap_or_else(|e| panic!("resolve: {:?}", e.iter().map(|d| &d.msg).collect::<Vec<_>>()));
    let out = sim::run(&sir).render(&sir);
    assert!(out.contains("poll — satisfied"), "poll should be satisfied (SR.rdy seeded to 1):\n{out}");
    assert!(out.contains("cell c = 0"), "the poll condition read must have cleared SR:\n{out}");
}

#[test]
fn pop_on_read_register_read_clears_even_though_access_is_rw() {
    // P7-6a generalises the tracking from `rc`-only to any read-side-effect: a
    // `pop_on_read` register is `rw`, so the old `access == Rc` check missed it.
    let dev = "device pr { regs { ST : reg32 at 0x0 access rw pop_on_read {} } ops { \
        op seed(v: u32) -> () { ST = v } \
        op get() -> u32 { return ST } } }";
    let out = run_sim(
        dev,
        "pr",
        "d.seed(7)  a = d.get()  c = d.get()",
        "  cell a : u32 = 0\n  cell c : u32 = 9",
    );
    assert!(out.contains("cell a = 7"), "first read returns the seeded value:\n{out}");
    assert!(out.contains("cell c = 0"), "pop_on_read must clear on read (access is rw):\n{out}");
}

// ─── P7-6b: reserved-bit preservation + width= enforcement ────────────────────

#[test]
fn whole_register_write_to_a_reserved_register_is_an_error() {
    // A whole-register write would clobber the reserved (undeclared) bits — the
    // register must be written per-field (P7-6b).
    let dev = "device statusdev { regs { CFG : reg32 at 0x0 access rw reserved { en: bit[0] } } ops { op bad() -> () { CFG = 5 } } }";
    let errs = resolve_err(&program(dev, "bad"));
    assert!(errs.iter().any(|e| e.contains("reserved") && e.contains("preserved")), "{errs:?}");
}

#[test]
fn field_write_to_a_reserved_register_is_allowed_and_rmws() {
    // Writing a named field is fine: its read-modify-write reads the register,
    // changes only the field bits, and writes the rest (the reserved bits) back
    // unchanged (P7-6b).
    let dev = "device statusdev { regs { CFG : reg32 at 0x0 access rw reserved { en: bit[0] } } ops { op go() -> () { CFG.en = 1 } } }";
    let src = program(dev, "go");
    let tokens = lexer::lex(&src).expect("lex");
    let ast = parser::parse(tokens).expect("parse");
    assert!(resolver::resolve(&ast).is_ok(), "field write on a reserved register must be allowed");
    // The metal RMW masks off only the `en` bit, preserving everything else.
    let out = emit_metal(&src);
    assert!(out.contains("& ~0x1UL"), "field write must RMW-preserve reserved bits:\n{out}");
}

#[test]
fn width_not_matching_the_storage_type_is_an_error() {
    // `width = 8` on a `reg32` is an illegal narrowing of the bus access (P7-6b).
    let dev = "device statusdev { regs { CFG : reg32 at 0x0 access rw width = 8 { en: bit[0] } } ops { op x() -> () { CFG.en = 1 } } }";
    let src = program(dev, "x");
    let tokens = lexer::lex(&src).expect("lex");
    let err = parser::parse(tokens).expect_err("expected a width-mismatch parse error");
    assert!(err.msg.contains("width") && err.msg.contains("match"), "got: {}", err.msg);
}

#[test]
fn width_matching_the_storage_type_is_accepted() {
    let dev = "device statusdev { regs { CFG : reg32 at 0x0 access rw width = 32 { en: bit[0] } } ops { op x() -> () { CFG.en = 1 } } }";
    let src = program(dev, "x");
    let tokens = lexer::lex(&src).expect("lex");
    let ast = parser::parse(tokens).expect("parse");
    assert!(resolver::resolve(&ast).is_ok(), "width = 32 on a reg32 must be accepted");
}

#[test]
fn per_field_w1c_in_an_rw_register_lowers_to_a_single_write() {
    // A `w1c` field overriding its `rw` register: writing it must NOT read-
    // modify-write (which would clobber other status bits) — proving the
    // per-field access reaches the backend.
    let w1c = "device statusdev { regs { SR : reg32 at 0x0 access rw { flag: bit[0] access w1c } } ops { op clearflag() -> () { SR.flag = 1 } } }";
    let out = emit_metal(&program(w1c, "clearflag"));
    assert!(out.contains("0x40000000UL"), "store to SR:\n{out}");
    assert!(!out.contains("__v = *__p"), "w1c field must be a single write, not RMW:\n{out}");

    // Contrast: the same field with no override inherits `rw` → a real RMW.
    let rw = "device statusdev { regs { SR : reg32 at 0x0 access rw { flag: bit[0] } } ops { op clearflag() -> () { SR.flag = 1 } } }";
    let out_rw = emit_metal(&program(rw, "clearflag"));
    assert!(out_rw.contains("__v = *__p"), "plain rw field is a read-modify-write:\n{out_rw}");
}


/// Audit A13 helper: resolve with the std lib, expect success.
fn resolve_str(src: &str) -> SirModule {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    resolver::resolve(&ast)
        .unwrap_or_else(|e| panic!("resolve: {:?}", e.iter().map(|d| &d.msg).collect::<Vec<_>>()))
}

// ─── Audit A13: shared register files get priority-ceiling protection ────────

#[test]
fn two_reactions_on_one_port_get_a_register_file_ceiling() {
    // H4: reaction A (every, prio 1) sets pin 5, reaction B (button, prio 2)
    // sets pin 6 — same GPIO OUT register, NO shared cell.  B preempting A
    // between A's load and store lost B's pin write; the sim's serialized
    // activations never showed it.  Both RMW stores must now sit in a
    // priority-ceiling critical at the storers' max priority.
    let src = r#"
board nucleo {
  soc s { memory { flash : region at 0x0 size 512K   sram : region at 0x2000_0000 size 96K } clocks { sysclk : clock_source = 84MHz } }
  gpio_a : gpio at 0x4002_0000 { needs { clock = soc.sysclk } }
  gpio_c : gpio at 0x4002_0800 { needs { clock = soc.sysclk } }
  led1 : gpio.pin = gpio_a.pin(5)  as output
  led2 : gpio.pin = gpio_a.pin(6)  as output
  btn  : gpio.pin = gpio_c.pin(13) as input pulling up
}
program app {
  use board nucleo as b
  let l1 = b.led1
  let l2 = b.led2
  let button = b.btn
  every 500ms { l1.set(true) }
  on button.falling { l2.set(true) }
}
sim app_sim for app { inject btn.falling at 700ms  run until 1200ms }
"#;
    let sir = resolve_str(src);
    // Both reactions' pin stores are wrapped at the ceiling (prio 2).
    for r in &sir.reactions {
        let wrapped = r.body.iter().any(|s| matches!(
            s,
            silicac::sir::SirStmt::Critical { ceiling: 2, body } if !body.is_empty()
        ));
        assert!(wrapped, "reaction {} must wrap its shared-port store:\n{:#?}", r.id, r.body);
    }
    // And the sim still runs it (criticals are markers there).
    let trace = silicac::sim::run(&sir).render(&sir);
    assert!(trace.contains("critical-enter (ceiling 2)"), "{trace}");
}

#[test]
fn a_single_owner_port_stays_section_free() {
    // Mirror of the cells' single-owner proof: one reaction driving one port
    // gets NO register-file critical.
    let src = r#"
board nucleo {
  soc s { memory { flash : region at 0x0 size 512K   sram : region at 0x2000_0000 size 96K } clocks { sysclk : clock_source = 84MHz } }
  gpio_a : gpio at 0x4002_0000 { needs { clock = soc.sysclk } }
  led1 : gpio.pin = gpio_a.pin(5) as output
}
program app {
  use board nucleo as b
  let l1 = b.led1
  every 500ms { l1.set(true) }
}
sim app_sim for app { run until 1200ms }
"#;
    let sir = resolve_str(src);
    let r = &sir.reactions[0];
    assert!(
        !r.body.iter().any(|s| matches!(s, silicac::sir::SirStmt::Critical { .. })),
        "single-owner port must stay section-free:\n{:#?}",
        r.body
    );
}

#[test]
fn the_runtime_typestate_cell_is_in_the_concurrency_graph() {
    // Audit F7 also flagged the generated __dev*_state cell; it is a real
    // `is_cell` SirVar, so the cell analysis covers it — verify: two reactions
    // touching the same device's typestate share the cell with a ceiling.
    let src = r#"
device thermostat {
  regs { CTRL : reg32 at 0x00 access rw { enable: bit[0] }  TEMP : reg32 at 0x04 access ro {} }
  states { idle, ready }
  ops {
    op power_on() -> () { CTRL.enable = 1  become ready }
    op read() when ready -> u32 { return TEMP }
  }
}
board demo {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  t : thermostat at 0x4000_5000
}
program app {
  use board demo as b
  let dev = b.t
  cell n : u32 = 0
  every 50ms { dev.power_on() }
  every 100ms { let v = dev.read()  n = n + 1 }
}
sim app_sim for app { run until 250ms }
"#;
    let sir = resolve_str(src);
    let info = sir.cells.iter().find(|c| c.name.starts_with("__dev") && c.name.ends_with("_state"))
        .expect("state cell in the analysis");
    assert!(!info.single_owner, "state cell is shared by both reactions: {info:?}");
    assert!(info.touched_by.len() >= 2, "{info:?}");
}
