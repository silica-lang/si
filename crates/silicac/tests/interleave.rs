//! §7.1 (audit 2026-07-04 C5) — the seeded interleaving-exploration mode:
//! same-instant higher-priority work may preempt a running reaction at
//! top-level statement boundaries (never inside a `critical{}`), as on metal.
//!
//! The invariant: for a WELL-FORMED program (the resolver's auto-computed
//! criticals protect every shared access) every seed produces the same
//! outcome.  The mode is proven DISCRIMINATING by a hand-built SIR module
//! whose shared-cell RMW is deliberately left unprotected: there, seeds
//! produce a lost update the serialized sim never shows.

use silicac::sir::*;
use silicac::{lexer, parser, resolver, sim};

fn resolve_str(src: &str) -> SirModule {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    resolver::resolve(&ast).expect("resolve")
}

/// Final rendered trace for a seed.
fn outcome(sir: &SirModule, seed: Option<u64>) -> String {
    sim::run_seeded(sir, seed).render(sir)
}

#[test]
fn a_protected_program_is_seed_invariant() {
    // A timer reaction (priority 1) and a button reaction (priority 2) RMW one
    // shared cell, with the injection COINCIDING with a tick — the resolver
    // wraps the shared accesses in criticals, so every interleaving seed must
    // agree with the serialized run on the final value.
    let sir = resolve_str(
        r#"
board b {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  gpio_c : gpio at 0x4002_0800 { needs { clock = soc.sysclk } }
  btn_user : gpio.pin = gpio_c.pin(13) as input pulling up
}
program p {
  use board b as dev
  let button = dev.btn_user
  cell shared : u32 = 0
  every 100ms { shared = shared + 1 }
  on button.falling { shared = shared + 10 }
}
sim s1 for p {
  inject btn_user.falling at 100ms
  inject btn_user.falling at 300ms
  run until 550ms
}
"#,
    );
    let baseline = sim::run_seeded(&sir, None).final_cell(&sir, "shared");
    assert_eq!(baseline, Some(25), "5 ticks + 2 presses × 10");
    for seed in [1u64, 7, 42, 0xDEAD, 0xBEEF, 12345, 999, 31337] {
        let got = sim::run_seeded(&sir, Some(seed)).final_cell(&sir, "shared");
        assert_eq!(got, Some(25), "seed {seed} diverged — protection lost");
    }
}

#[test]
fn the_mode_is_discriminating_on_an_unprotected_rmw() {
    // Hand-built SIR (bypassing the resolver's auto-criticals): reaction 0
    // (low priority) does a split load/store RMW of `c`; reaction 1 (high
    // priority) adds 10 in its own split RMW.  Serialized: 11 per tick pair.
    // Preempted between reaction 0's load and store: reaction 1's update is
    // LOST.  Some seed must expose it — that is the whole point of the mode.
    let low = SirReaction {
        id: 0,
        trigger: SirTrigger::EveryNs(100_000_000),
        body: vec![
            SirStmt::Assign { target: SirPlace::Var("t".into()), value: SirExpr::Load("c".into()) },
            SirStmt::Assign {
                target: SirPlace::Var("c".into()),
                value: SirExpr::BinOp(
                    SirBinOp::Add,
                    Box::new(SirExpr::Load("t".into())),
                    Box::new(SirExpr::U64(1)),
                ),
            },
        ],
        priority: 0,
        disposition: SirDisposition::Skip,
        yields: false,
        deadline_ns: None,
        overflow: SirOverflow::Coalesce,
        when_state: vec![],
        locals: vec![("t".into(), SirType::U32)],
    };
    let high = SirReaction {
        id: 1,
        trigger: SirTrigger::EveryNs(100_000_000),
        body: vec![SirStmt::Assign {
            target: SirPlace::Var("c".into()),
            value: SirExpr::BinOp(
                SirBinOp::Add,
                Box::new(SirExpr::Load("c".into())),
                Box::new(SirExpr::U64(10)),
            ),
        }],
        priority: 3,
        disposition: SirDisposition::Skip,
        yields: false,
        deadline_ns: None,
        overflow: SirOverflow::Coalesce,
        when_state: vec![],
        locals: vec![],
    };
    let sir = SirModule {
        vars: vec![SirVar { name: "c".into(), ty: SirType::U32, init: SirExpr::U64(0), is_cell: true }],
        reactions: vec![low, high],
        run_until_ns: Some(150_000_000),
        ..Default::default()
    };
    let serial = sim::run_seeded(&sir, None);
    let serial_c = serial.final_cell(&sir, "c");
    assert_eq!(serial_c, Some(11), "serialized: both updates land");
    let mut diverged = false;
    for seed in 1u64..64 {
        let r = sim::run_seeded(&sir, Some(seed));
        if r.final_cell(&sir, "c") != Some(11) {
            diverged = true;
            break;
        }
    }
    assert!(
        diverged,
        "no seed exposed the unprotected lost update — the interleaving mode is not exploring"
    );
}
