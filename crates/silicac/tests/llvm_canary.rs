//! §6.3/§12 — the LLVM-IR canary (audit #35 P2-1).
//!
//! A second, structurally independent SIR consumer.  These tests are hermetic:
//! they build SIR fixtures by hand and assert the *shape* of the emitted textual
//! LLVM IR — no LLVM toolchain required (the toolchain-backed end-to-end LLVM
//! gates live in `harness/llvm_metal.sh`, `harness/llvm_metal_sched.sh`, and the
//! `BUILD=llvm` mode of the shared metal harnesses).
//!
//! The two load-bearing structural claims:
//!   1. The overflow trap lowers to an LLVM intrinsic (`llvm.*.with.overflow.iN`
//!      + `llvm.trap`), proving it was never a C `__builtin`.
//!   2. The module references no libc / C-runtime symbol — SIR is target-neutral.

use silicac::backend::llvm::LlvmBackend;
use silicac::backend::Target;
use silicac::sir::*;

fn reaction(body: Vec<SirStmt>) -> SirReaction {
    SirReaction {
        id: 0,
        trigger: SirTrigger::SysStart,
        body,
        priority: 0,
        disposition: SirDisposition::Escalate,
        yields: false,
        deadline_ns: None,
        overflow: SirOverflow::Coalesce,
        when_state: vec![],
        locals: vec![],
    }
}

fn cell(name: &str, ty: SirType, init: u64) -> SirVar {
    SirVar { name: name.into(), ty, init: SirExpr::U64(init), is_cell: true }
}

fn module(vars: Vec<SirVar>, body: Vec<SirStmt>) -> SirModule {
    SirModule { vars, reactions: vec![reaction(body)], ..Default::default() }
}

/// No emitted canary may reference a libc / C-runtime symbol or a compiler
/// builtin — that is the entire point of a *second* backend (§6.1/§12).
fn assert_no_c_isms(ll: &str) {
    for needle in [
        "__builtin",
        "@printf",
        "@puts",
        "@putchar",
        "@write(",
        "@malloc",
        "@memcpy",
        "@fwrite",
        "@fflush",
    ] {
        assert!(!ll.contains(needle), "emitted IR leaks a C-ism `{}`:\n{}", needle, ll);
    }
}

#[test]
fn arithmetic_exit_lowers_to_pure_ir() {
    // result = a + b; exit(result)  — the runnable canary (a=20, b=22 → 42).
    let body = vec![
        SirStmt::Assign {
            target: SirPlace::Var("result".into()),
            value: SirExpr::Arith {
                op: SirArithOp::Add,
                mode: OverflowMode::Trap,
                width: 32,
                signed: false,
                lhs: Box::new(SirExpr::Load("a".into())),
                rhs: Box::new(SirExpr::Load("b".into())),
            },
        },
        SirStmt::Exit(SirExpr::Load("result".into())),
    ];
    let m = module(
        vec![cell("a", SirType::U32, 20), cell("b", SirType::U32, 22), cell("result", SirType::U32, 0)],
        body,
    );
    let ll = LlvmBackend::new().emit(&m);

    assert!(ll.contains("define i32 @main()"), "no main:\n{}", ll);
    assert!(ll.contains("@a = global i32 20"), "missing cell global:\n{}", ll);
    // The headline proof: trap = LLVM overflow intrinsic + llvm.trap, not C.
    assert!(ll.contains("@llvm.uadd.with.overflow.i32"), "trap not an LLVM intrinsic:\n{}", ll);
    assert!(ll.contains("call void @llvm.trap()"), "no llvm.trap:\n{}", ll);
    assert!(ll.contains("extractvalue { i32, i1 }"), "no overflow extract:\n{}", ll);
    assert!(ll.contains("br i1"), "no trap branch:\n{}", ll);
    assert!(ll.contains("unreachable"), "trap block must be unreachable:\n{}", ll);
    // exit(result) → ret i32 (the process exit code the harness reads back).
    assert!(ll.contains("ret i32"), "no ret:\n{}", ll);
    // The declares are emitted exactly once.
    assert_eq!(ll.matches("declare void @llvm.trap()").count(), 1, "trap declared more than once");
    assert_no_c_isms(&ll);
}

#[test]
fn signed_trap_uses_the_signed_intrinsic() {
    // A signed checked subtract picks `llvm.ssub.*`, not `llvm.usub.*`.
    let body = vec![SirStmt::Assign {
        target: SirPlace::Var("d".into()),
        value: SirExpr::Arith {
            op: SirArithOp::Sub,
            mode: OverflowMode::Trap,
            width: 16,
            signed: true,
            lhs: Box::new(SirExpr::Load("d".into())),
            rhs: Box::new(SirExpr::U64(1)),
        },
    }];
    let ll = LlvmBackend::new().emit(&module(vec![cell("d", SirType::S16, 0)], body));
    assert!(ll.contains("@llvm.ssub.with.overflow.i16"), "signed sub intrinsic:\n{}", ll);
    assert!(!ll.contains("llvm.usub"), "must not use unsigned intrinsic for signed op:\n{}", ll);
}

#[test]
fn wrap_is_plain_arith_and_saturate_is_a_select() {
    // wrap → bare `add iN`; saturate → with.overflow + `select i1`.
    let body = vec![
        SirStmt::Assign {
            target: SirPlace::Var("w".into()),
            value: SirExpr::Arith {
                op: SirArithOp::Add,
                mode: OverflowMode::Wrap,
                width: 8,
                signed: false,
                lhs: Box::new(SirExpr::Load("w".into())),
                rhs: Box::new(SirExpr::U64(100)),
            },
        },
        SirStmt::Assign {
            target: SirPlace::Var("s".into()),
            value: SirExpr::Arith {
                op: SirArithOp::Add,
                mode: OverflowMode::Saturate,
                width: 8,
                signed: false,
                lhs: Box::new(SirExpr::Load("s".into())),
                rhs: Box::new(SirExpr::U64(100)),
            },
        },
    ];
    let ll = LlvmBackend::new()
        .emit(&module(vec![cell("w", SirType::U8, 200), cell("s", SirType::U8, 200)], body));
    assert!(ll.contains("= add i8"), "wrap should be a plain add:\n{}", ll);
    assert!(ll.contains("select i1"), "saturate should clamp via select:\n{}", ll);
    // Wrap must NOT introduce a trap path.
    assert!(!ll.contains("@llvm.uadd.with.overflow.i8\n") || ll.contains("select i1"));
    assert_no_c_isms(&ll);
}

#[test]
fn host_io_is_a_raw_syscall_not_libc() {
    // The hello fixture (mirrors backend::c::emit_hello_world) — host-io lowers
    // to a raw `svc` syscall + a private string constant, never a libc symbol.
    let m = SirModule {
        reactions: vec![reaction(vec![SirStmt::Intrinsic(SirIntrinsic::HostIoPrintStr(
            "Hello, World!\n".into(),
        ))])],
        ..Default::default()
    };
    let ll = LlvmBackend::new().emit(&m);
    assert!(ll.contains("svc #0x80"), "host-io should be a raw syscall:\n{}", ll);
    assert!(ll.contains("private unnamed_addr constant"), "string should be a private constant:\n{}", ll);
    assert!(ll.contains("define i32 @main()"));
    assert!(ll.contains("ret i32 0"), "no-exit program returns 0:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn unsupported_constructs_are_signposted_not_silently_dropped() {
    // A construct outside the supported subset becomes a visible comment, never
    // invalid IR — the signpost for what a full LLVM backend would still need.
    // `DeviceOp` stays unsupported by design (the C backend `#error`s it on metal;
    // the resolver inlines composed ops to register/bus accesses before codegen).
    let body = vec![SirStmt::DeviceOp { device: 0, op: "frob".into(), args: vec![] }];
    let ll = LlvmBackend::new().emit(&module(vec![], body));
    assert!(ll.contains("; unsupported in llvm canary: DeviceOp"), "DeviceOp should be signposted:\n{}", ll);
    assert!(ll.contains("ret i32 0"));
}

// ─── P3-4a: extended scalar subset + control flow + reaction functions ────────

#[test]
fn if_lowers_to_branches() {
    // `if cond { out = 1 }` → a `br i1` over a then-block joining at endif.
    let body = vec![SirStmt::If {
        cond: SirExpr::BinOp(
            SirBinOp::EqEq,
            Box::new(SirExpr::Load("sel".into())),
            Box::new(SirExpr::U64(5)),
        ),
        then: vec![SirStmt::Assign {
            target: SirPlace::Var("out".into()),
            value: SirExpr::U64(1),
        }],
    }];
    let ll = LlvmBackend::new()
        .emit(&module(vec![cell("sel", SirType::U32, 5), cell("out", SirType::U32, 0)], body));
    assert!(ll.contains("br i1"), "no conditional branch:\n{}", ll);
    assert!(ll.contains("then") && ll.contains("endif"), "no then/endif blocks:\n{}", ll);
    assert!(ll.contains("br label %endif"), "then must join the end block:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn now_is_the_llvm_cycle_counter_not_libc() {
    let body = vec![SirStmt::Assign {
        target: SirPlace::Var("stamp".into()),
        value: SirExpr::Now,
    }];
    let ll = LlvmBackend::new().emit(&module(vec![cell("stamp", SirType::Instant, 0)], body));
    assert!(ll.contains("call i64 @llvm.readcyclecounter()"), "now() not the LLVM intrinsic:\n{}", ll);
    assert!(ll.contains("declare i64 @llvm.readcyclecounter()"), "intrinsic not declared:\n{}", ll);
    // Never a libc clock.
    assert!(!ll.contains("clock_gettime") && !ll.contains("@time"), "now() leaked a libc clock:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn signed_saturate_clamps_via_ashr() {
    // A signed saturating add clamps to INT_MAX/INT_MIN by the sign of lhs.
    let body = vec![SirStmt::Assign {
        target: SirPlace::Var("s".into()),
        value: SirExpr::Arith {
            op: SirArithOp::Add,
            mode: OverflowMode::Saturate,
            width: 16,
            signed: true,
            lhs: Box::new(SirExpr::Load("s".into())),
            rhs: Box::new(SirExpr::U64(1)),
        },
    }];
    let ll = LlvmBackend::new().emit(&module(vec![cell("s", SirType::S16, 0)], body));
    assert!(ll.contains("@llvm.sadd.with.overflow.i16"), "signed overflow intrinsic:\n{}", ll);
    assert!(ll.contains("ashr i16"), "signed saturate should clamp via ashr:\n{}", ll);
    assert!(ll.contains("select i1"), "saturate should select the clamp:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn non_sys_start_reactions_become_void_functions() {
    // A periodic reaction lowers to its own `@__reaction_N` (no scheduler yet);
    // `@main` (sys.start) and the reaction function coexist in one module.
    let mut m = module(
        vec![cell("out", SirType::U32, 0)],
        vec![SirStmt::Assign { target: SirPlace::Var("out".into()), value: SirExpr::U64(7) }],
    );
    let mut rx = reaction(vec![SirStmt::Assign {
        target: SirPlace::Var("out".into()),
        value: SirExpr::Arith {
            op: SirArithOp::Add,
            mode: OverflowMode::Wrap,
            width: 32,
            signed: false,
            lhs: Box::new(SirExpr::Load("out".into())),
            rhs: Box::new(SirExpr::U64(1)),
        },
    }]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    m.reactions.push(rx);
    let ll = LlvmBackend::new().emit(&m);
    assert!(ll.contains("define i32 @main()"), "main present:\n{}", ll);
    assert!(ll.contains("define void @__reaction_1()"), "reaction function:\n{}", ll);
    assert!(ll.contains("ret void"), "reaction returns void:\n{}", ll);
    assert_no_c_isms(&ll);
}

// ─── P3-4b: MMIO register access (volatile load/store) ────────────────────────

/// A module with one MMIO device (`base`) plus a sys.start `body`.
fn module_with_device(base: u64, vars: Vec<SirVar>, body: Vec<SirStmt>) -> SirModule {
    SirModule {
        vars,
        reactions: vec![reaction(body)],
        devices: vec![SirDevice {
            id: 0,
            name: "w".into(),
            base_addr: Some(base),
            kind: SirDeviceKind::Generic,
            regs: vec![],
        }],
        ..Default::default()
    }
}

#[test]
fn reg_store_is_a_volatile_rmw_at_the_absolute_address() {
    // CTRL.enable = 1 on a rw field → volatile load/modify/store at base+offset.
    let body = vec![SirStmt::Assign {
        target: SirPlace::Reg {
            device: 0,
            reg_offset: 0x00,
            width: 32,
            field_mask: 0x1,
            field_shift: 0,
            access: SirRegAccess::Rw,
        },
        value: SirExpr::U64(1),
    }];
    let ll = LlvmBackend::new().emit(&module_with_device(0x4000_5000, vec![], body));
    assert!(ll.contains("inttoptr i64 1073762304 to ptr"), "absolute address:\n{}", ll);
    assert!(ll.contains("load volatile i32"), "RMW read:\n{}", ll);
    assert!(ll.contains("store volatile i32"), "volatile store:\n{}", ll);
    assert!(ll.contains("or i32"), "RMW combine:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn write_only_field_stores_without_a_read() {
    // A `wo` field is written directly — no read-modify-write.
    let body = vec![SirStmt::Assign {
        target: SirPlace::Reg {
            device: 0,
            reg_offset: 0x08,
            width: 32,
            field_mask: 0x1,
            field_shift: 0,
            access: SirRegAccess::Wo,
        },
        value: SirExpr::U64(1),
    }];
    let ll = LlvmBackend::new().emit(&module_with_device(0x4000_5000, vec![], body));
    assert!(ll.contains("store volatile i32"), "volatile store:\n{}", ll);
    assert!(!ll.contains("load volatile"), "wo field must not read:\n{}", ll);
}

#[test]
fn reg_load_is_a_masked_shifted_volatile_load() {
    // last = DATA (a field at shift 4, mask 0xF0) → load volatile, and, lshr.
    let body = vec![SirStmt::Assign {
        target: SirPlace::Var("last".into()),
        value: SirExpr::RegLoad {
            device: 0,
            reg_offset: 0x04,
            width: 32,
            field_mask: 0xF0,
            field_shift: 4,
            access: SirRegAccess::Ro,
            read_clears: false,
        },
    }];
    let ll = LlvmBackend::new()
        .emit(&module_with_device(0x4000_5000, vec![cell("last", SirType::U32, 0)], body));
    assert!(ll.contains("inttoptr i64 1073762308 to ptr"), "base+offset address:\n{}", ll);
    assert!(ll.contains("load volatile i32"), "volatile read:\n{}", ll);
    assert!(ll.contains("and i32") && ll.contains("lshr i32"), "mask + shift:\n{}", ll);
    assert_no_c_isms(&ll);
}

// ─── P7-1: LLVM/C MMIO barrier parity (audit #35 Finding A) ────────────────────

#[test]
fn reg_store_is_followed_by_a_dmb_matching_the_c_backend() {
    // Every LLVM register `store volatile` must be followed by a single trailing
    // `dmb 0xf` ordering barrier — byte-for-byte parity with the C backend's
    // trailing `__DMB()` (which expands to `dmb 0xf`).  This is the one place the
    // risk-#2 "SIR is C-ism-free *at parity*" proof most needs to hold: without it
    // the two backends disagree on MMIO write ordering.
    use silicac::backend::c::CBackend;

    // A read/write field (read-modify-write store) and a write-only field (bare
    // store, no read) — both store shapes must carry the trailing barrier.
    let rmw = SirStmt::Assign {
        target: SirPlace::Reg {
            device: 0,
            reg_offset: 0x00,
            width: 32,
            field_mask: 0x1,
            field_shift: 0,
            access: SirRegAccess::Rw,
        },
        value: SirExpr::U64(1),
    };
    let wo = SirStmt::Assign {
        target: SirPlace::Reg {
            device: 0,
            reg_offset: 0x08,
            width: 32,
            field_mask: 0x1,
            field_shift: 0,
            access: SirRegAccess::Wo,
        },
        value: SirExpr::U64(1),
    };

    for (label, stmt) in [("rw", rmw), ("wo", wo)] {
        let m = module_with_device(0x4000_5000, vec![], vec![stmt]);
        let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

        // A `dmb 0xf` *immediately follows* the register store to the MMIO pointer
        // (the register store targets an `inttoptr` pointer `ptr %tN`; the later
        // `@__fault_*` decoder stores are not MMIO and correctly carry no barrier).
        let lines: Vec<&str> = ll.lines().collect();
        let reg_store = lines
            .iter()
            .position(|l| l.contains("store volatile i32") && l.contains(", ptr %"))
            .unwrap_or_else(|| panic!("{label}: no register store to an MMIO pointer:\n{ll}"));
        assert!(
            lines[reg_store + 1].contains("dmb 0xf"),
            "{label}: the register store must be immediately followed by a dmb:\n{ll}"
        );

        // Exactly one trailing DMB per store — parity with the C backend's single
        // trailing `__DMB();` invocation (the `#define __DMB()` line has no `;`).
        let llvm_dmb = ll.matches("dmb 0xf").count();
        let c = CBackend::with_target(Target::MetalNrf52840).emit(&m);
        let c_dmb = c.matches("__DMB();").count();
        assert_eq!(llvm_dmb, 1, "{label}: LLVM must emit exactly one trailing dmb per store:\n{ll}");
        assert_eq!(
            llvm_dmb, c_dmb,
            "{label}: LLVM/C trailing-barrier count must match (llvm={llvm_dmb}, c={c_dmb}):\n{ll}"
        );
    }
}

// ─── P7-4a: Layer-3 site map (PC → handler / when-state) ──────────────────────

#[test]
fn metal_emits_the_layer3_site_map_table() {
    // The LLVM metal backend emits the site table as handler entry-pointer +
    // reaction-id constants (when-state as a comment); the fault-time decode that
    // consumes it is P7-4b.
    let mut m = module(
        vec![cell("v", SirType::U32, 0)],
        vec![SirStmt::Assign { target: SirPlace::Var("v".into()), value: SirExpr::U64(1) }],
    );
    let mut rx = reaction(vec![SirStmt::Assign {
        target: SirPlace::Var("v".into()),
        value: SirExpr::U64(2),
    }]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    m.reactions.push(rx);
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    assert!(ll.contains("@__site_fn = constant [2 x ptr]"), "no site fn table:\n{}", ll);
    // sys.start (reaction 0) is inlined into @Reset_Handler; the `every` handler
    // keeps its own @__reaction_1 symbol.
    assert!(ll.contains("ptr @Reset_Handler") && ll.contains("ptr @__reaction_1"), "site table missing handler pointers:\n{}", ll);
    assert!(ll.contains("@__site_rid = constant [2 x i32] [i32 0, i32 1]"), "no site rid table:\n{}", ll);
    assert!(ll.contains("; site[1] = __reaction_1 [every 100000000ns]"), "no site comment:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn metal_hardfault_decoder_reads_stacked_pc_and_scans_sites() {
    // P7-4b: the LLVM HardFault decoder is a naked trampoline into
    // `@__hardfault_decode(ptr %frame)`, which reads the stacked PC (frame+24) and
    // scans the site tables (nearest-below) to record @__fault_site / @__fault_pc.
    let mut m = module(vec![cell("v", SirType::U32, 0)], vec![]);
    let mut rx = reaction(vec![SirStmt::Assign {
        target: SirPlace::Var("v".into()),
        value: SirExpr::U64(1),
    }]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    m.reactions.push(rx);
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    // Naked trampoline + separate decoder taking the frame pointer.
    assert!(ll.contains("define void @HardFault_Handler() naked noinline"), "no naked trampoline:\n{}", ll);
    assert!(ll.contains("mrseq r0, msp") && ll.contains("mrsne r0, psp"), "trampoline must select MSP/PSP:\n{}", ll);
    assert!(ll.contains("b __hardfault_decode"), "trampoline must branch to the decoder:\n{}", ll);
    assert!(ll.contains("define void @__hardfault_decode(ptr %frame)"), "no decoder fn:\n{}", ll);
    // Reads the stacked PC (frame index 6 = offset 24) and records it.
    assert!(ll.contains("getelementptr i32, ptr %frame, i32 6"), "decoder must read the stacked PC:\n{}", ll);
    assert!(ll.contains("store volatile i32") && ll.contains("@__fault_pc"), "no __fault_pc record:\n{}", ll);
    // Consumes both site tables + records the attributed site.
    assert!(ll.contains("getelementptr [2 x ptr], ptr @__site_fn"), "decoder must load site fn entries:\n{}", ll);
    assert!(ll.contains("@__site_rid") && ll.contains("@__fault_site"), "decoder must record the attributed site:\n{}", ll);
    assert!(ll.contains("select i1"), "nearest-below scan must use selects:\n{}", ll);
    assert_no_c_isms(&ll);
}

// ─── P3-4c: metal direction (vector table + Reset_Handler) ────────────────────

#[test]
fn metal_emits_a_freestanding_reset_handler_not_main() {
    // `--target metal-nrf52840 --emit-llvm`: a freestanding module that boots via
    // a `.vectors` table into `Reset_Handler` (runs sys.start, then idles) — no
    // `@main`, no host syscall.
    let body = vec![SirStmt::Assign {
        target: SirPlace::Var("value".into()),
        value: SirExpr::U64(42),
    }];
    let ll = LlvmBackend::with_target(Target::MetalNrf52840)
        .emit(&module(vec![cell("value", SirType::U32, 7)], body));
    assert!(ll.contains("target triple = \"thumbv7em-none-eabi\""), "no metal triple:\n{}", ll);
    assert!(ll.contains("@__vectors") && ll.contains("section \".vectors\""), "no vector table:\n{}", ll);
    // The table starts with the initial SP + reset vector (no `every` here, so it
    // is the 16-entry system table — no external IRQ slots).
    assert!(ll.contains("@__vectors = constant [16 x ptr]"), "system-only vector table:\n{}", ll);
    assert!(ll.contains("ptr @_estack,") && ll.contains("ptr @Reset_Handler,"), "vector table contents:\n{}", ll);
    assert!(ll.contains("define void @Reset_Handler()"), "no Reset_Handler:\n{}", ll);
    assert!(ll.contains("store i32 42, ptr @value"), "sys.start body not in reset:\n{}", ll);
    assert!(ll.contains("wfi"), "reset handler must idle:\n{}", ll);
    // Metal must NOT emit the host entry or a host syscall.
    assert!(!ll.contains("define i32 @main()"), "metal must not emit @main:\n{}", ll);
    assert!(!ll.contains("svc #"), "metal must not emit a host syscall:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn host_emit_is_unchanged_by_the_metal_path() {
    // The default (host) target still emits `@main` — the two directions coexist.
    let body = vec![SirStmt::Exit(SirExpr::U64(0))];
    let ll = LlvmBackend::new().emit(&module(vec![], body));
    assert!(ll.contains("define i32 @main()"), "host still emits main:\n{}", ll);
    assert!(!ll.contains("@Reset_Handler"), "host must not emit a reset handler:\n{}", ll);
}

// ─── P4-1: metal scheduler (every → TIMER1) ───────────────────────────────────

#[test]
fn metal_every_emits_a_timer_handler_and_full_vector_table() {
    // A periodic reaction → TIMER1 program in Reset_Handler + a TIMER1_IRQHandler
    // that calls the reaction fn; the vector table extends to the TIMER1 slot.
    let mut m = module(
        vec![cell("lit", SirType::Bool, 0)],
        vec![SirStmt::Assign { target: SirPlace::Var("lit".into()), value: SirExpr::Bool(true) }],
    );
    let mut rx = reaction(vec![SirStmt::Assign {
        target: SirPlace::Var("lit".into()),
        value: SirExpr::Not(Box::new(SirExpr::Load("lit".into()))),
    }]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(500_000_000);
    m.reactions.push(rx);
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    // Reset_Handler does real startup: a .data copy loop + interrupts enabled.
    assert!(ll.contains("define void @Reset_Handler()"), "no reset handler:\n{}", ll);
    assert!(ll.contains("icmp ult ptr") && ll.contains("@_edata"), "no .data copy loop:\n{}", ll);
    assert!(ll.contains("cpsie i"), "interrupts not enabled:\n{}", ll);
    // TIMER1 wired: handler re-arms CC and calls the periodic reaction.
    assert!(ll.contains("define void @TIMER1_IRQHandler()"), "no TIMER1 handler:\n{}", ll);
    assert!(ll.contains("call void @__reaction_1()"), "TIMER1 must call the reaction:\n{}", ll);
    // Full vector table reaching the TIMER1 slot (16+9 = index 25 → 26 entries).
    assert!(ll.contains("@__vectors = constant [26 x ptr]"), "vector table not extended to TIMER1:\n{}", ll);
    assert!(ll.contains("ptr @TIMER1_IRQHandler"), "TIMER1 not vectored:\n{}", ll);
    assert!(ll.contains("define void @__default_handler()"), "no default handler:\n{}", ll);
    assert_no_c_isms(&ll);
}

// ─── P4-2: metal events (GPIOTE) + BASEPRI critical sections ──────────────────

#[test]
fn metal_event_emits_gpiote_handler_and_basepri_critical() {
    // An `on <pin>.falling` reaction → a GPIOTE handler that calls it; a shared
    // cell access (Critical) → a BASEPRI raise/restore around the body.
    let mut m = module(
        vec![cell("lit", SirType::Bool, 0)],
        vec![SirStmt::Assign { target: SirPlace::Var("lit".into()), value: SirExpr::Bool(false) }],
    );
    let mut rx = reaction(vec![SirStmt::Critical {
        // ceiling ≤ max_priority (both reactions are priority 0 here).
        ceiling: 0,
        body: vec![SirStmt::Assign {
            target: SirPlace::Var("lit".into()),
            value: SirExpr::Not(Box::new(SirExpr::Load("lit".into()))),
        }],
    }]);
    rx.id = 1;
    rx.trigger = SirTrigger::Event(0);
    m.reactions.push(rx);
    m.events.push(SirEvent { id: 0, name: "falling".into(), device: 0, pin_index: Some(11) });
    m.devices.push(SirDevice {
        id: 0,
        name: "gpio0".into(),
        base_addr: Some(0x5000_0000),
        kind: SirDeviceKind::Gpio,
        regs: vec![],
    });
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    assert!(ll.contains("define void @GPIOTE_IRQHandler()"), "no GPIOTE handler:\n{}", ll);
    assert!(ll.contains("call void @__reaction_1()"), "GPIOTE must call the event reaction:\n{}", ll);
    assert!(ll.contains("ptr @GPIOTE_IRQHandler"), "GPIOTE not vectored:\n{}", ll);
    // BASEPRI raise + restore around the shared-cell access.
    assert!(ll.contains("msr basepri"), "no BASEPRI critical:\n{}", ll);
    assert!(ll.contains("mrs $0, basepri"), "BASEPRI not saved:\n{}", ll);
    assert_no_c_isms(&ll);
}

// ─── P4-3: metal yields state machine + bus IRQ ───────────────────────────────

#[test]
fn metal_yielding_reaction_emits_segment_machine_and_bus_irq() {
    // A bus transaction → an IRQ-driven segment state machine: a `@__react_N_run`
    // dispatcher (switch on a state global), a `@__BUS_IRQHandler` that resumes
    // the owner, and frame globals that survive the IRQ return.
    let mut m = module(vec![cell("samples", SirType::U32, 0)], vec![]);
    let mut rx = reaction(vec![
        SirStmt::BusXfer {
            device: 0,
            op: "read_reg".into(),
            args: vec![SirExpr::U64(0x76), SirExpr::U64(0xFA)],
            dst: "__bus".into(),
            propagate: true,
            fault_codes: vec!["nak".into()],
            code_dst: None,
        block_rx: None,
        },
        SirStmt::Assign {
            target: SirPlace::Var("samples".into()),
            value: SirExpr::BinOp(
                SirBinOp::Add,
                Box::new(SirExpr::Load("samples".into())),
                Box::new(SirExpr::U64(1)),
            ),
        },
    ]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(1_000_000_000);
    rx.yields = true;
    m.reactions.push(rx);
    let reg = |name: &str, off: u64| SirReg {
        name: name.into(),
        offset: off,
        width: 32,
        access: SirRegAccess::Rw,
        reset: 0,
    };
    m.devices.push(SirDevice {
        id: 0,
        name: "i2c0".into(),
        base_addr: Some(0x4000_3000),
        kind: SirDeviceKind::Generic,
        regs: vec![reg("CR", 0x0), reg("SR", 0x4), reg("SA", 0x8), reg("RA", 0xC), reg("DR", 0x10)],
    });
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    // Segment dispatcher + frame globals.
    assert!(ll.contains("define void @__react_1_run()"), "no dispatcher:\n{}", ll);
    assert!(ll.contains("switch i32") && ll.contains("@__rf_1_state"), "no state switch:\n{}", ll);
    assert!(ll.contains("@__rf_1_state = global i32 0"), "no frame state global:\n{}", ll);
    assert!(ll.contains("@__bus_owner = global i32 -1"), "no bus-owner global:\n{}", ll);
    // Bus kick (CR start) + resume (SR decode) + IRQ handler that resumes the owner.
    assert!(ll.contains("; CR kick"), "no bus kick:\n{}", ll);
    assert!(ll.contains("; SR"), "no SR resume decode:\n{}", ll);
    assert!(ll.contains("define void @__BUS_IRQHandler()"), "no bus IRQ handler:\n{}", ll);
    assert!(ll.contains("call void @__react_1_run()"), "IRQ must resume the owner:\n{}", ll);
    // The trigger entry coalesces a re-fire while in flight.
    assert!(ll.contains("define void @__reaction_1()"), "no trigger entry:\n{}", ll);
    // Bus IRQ is vectored (line 8 → index 24).
    assert!(ll.contains("ptr @__BUS_IRQHandler"), "bus IRQ not vectored:\n{}", ll);
    assert_no_c_isms(&ll);
}

// ─── P6-9: multi-consumer bus arbitration (priority-ordered, implicit) ─────────

#[test]
fn metal_shared_bus_arbitrates_priority_ordered() {
    // TWO reactions issuing a BusXfer on the SAME controller (device 0) contend for
    // it.  The emitted IR must arbitrate: a standalone `@__bus_waiting_N` flag per
    // contender, a claim gated on the bus being free AND no higher-priority waiter,
    // and a grant chain in the IRQ handler that resumes the highest-priority waiter.
    let busxfer = |dev: usize| SirStmt::BusXfer {
        device: dev,
        op: "read_reg".into(),
        args: vec![SirExpr::U64(0x76), SirExpr::U64(0xFA)],
        dst: "__bus".into(),
        propagate: true,
        fault_codes: vec!["nak".into()],
        code_dst: None,
        block_rx: None,
    };
    let mut m = module(vec![cell("sa", SirType::U32, 0), cell("sb", SirType::U32, 0)], vec![]);
    // Low-priority `every` (id 1, priority 1) and high-priority `on` (id 2, prio 2).
    let mut lo = reaction(vec![busxfer(0)]);
    lo.id = 1;
    lo.priority = 1;
    lo.trigger = SirTrigger::EveryNs(1_000_000_000);
    lo.yields = true;
    let mut hi = reaction(vec![busxfer(0)]);
    hi.id = 2;
    hi.priority = 2;
    hi.trigger = SirTrigger::EveryNs(2_000_000_000);
    hi.yields = true;
    m.reactions.push(lo);
    m.reactions.push(hi);
    let reg = |name: &str, off: u64| SirReg {
        name: name.into(),
        offset: off,
        width: 32,
        access: SirRegAccess::Rw,
        reset: 0,
    };
    m.devices.push(SirDevice {
        id: 0,
        name: "i2c0".into(),
        base_addr: Some(0x4000_3000),
        kind: SirDeviceKind::Generic,
        regs: vec![reg("CR", 0x0), reg("SR", 0x4), reg("SA", 0x8), reg("RA", 0xC), reg("DR", 0x10)],
    });
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    // A standalone waiter flag per contender (declared up front).
    assert!(ll.contains("@__bus_waiting_1 = global i32 0"), "no waiter flag for reaction 1:\n{}", ll);
    assert!(ll.contains("@__bus_waiting_2 = global i32 0"), "no waiter flag for reaction 2:\n{}", ll);
    // The low-priority reaction's claim is gated on the high-priority one not
    // waiting (priority arbitration): it loads `@__bus_waiting_2`.
    assert!(ll.contains("load volatile i32, ptr @__bus_waiting_2"), "low-prio claim must check the higher-prio waiter:\n{}", ll);
    // A waiting reaction records itself (store 1) and, when granted, clears the flag
    // (store 0) and retries its kick.
    assert!(ll.contains("store volatile i32 1, ptr @__bus_waiting_1") || ll.contains("store volatile i32 1, ptr @__bus_waiting_2"), "no waiter record:\n{}", ll);
    // Audit A3: the whole claim→kick→owner-assign runs under a conditional
    // BASEPRI ceiling (TOCTOU closed), and both exits restore the saved mask.
    assert!(ll.contains("msr basepri_max"), "claim must raise a conditional ceiling (audit A3):\n{}", ll);
    assert!(ll.contains("bus-claim ceiling (audit A3)"), "claim ceiling marker:\n{}", ll);
    // The IRQ handler grants a freed bus, highest-priority first: it resumes both
    // contenders' dispatchers from the grant chain.
    assert!(ll.contains("call void @__react_1_run()"), "grant must reach reaction 1:\n{}", ll);
    assert!(ll.contains("call void @__react_2_run()"), "grant must reach reaction 2:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn metal_single_consumer_bus_keeps_simple_owner_path() {
    // A bus used by ONE reaction must NOT emit any arbitration scaffolding — the
    // simpler single-owner path stays byte-for-byte (P6-9 is gated on contention).
    let mut m = module(vec![cell("samples", SirType::U32, 0)], vec![]);
    let mut rx = reaction(vec![SirStmt::BusXfer {
        device: 0,
        op: "read_reg".into(),
        args: vec![SirExpr::U64(0x76), SirExpr::U64(0xFA)],
        dst: "__bus".into(),
        propagate: true,
        fault_codes: vec!["nak".into()],
        code_dst: None,
        block_rx: None,
    }]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(1_000_000_000);
    rx.yields = true;
    m.reactions.push(rx);
    let reg = |name: &str, off: u64| SirReg { name: name.into(), offset: off, width: 32, access: SirRegAccess::Rw, reset: 0 };
    m.devices.push(SirDevice {
        id: 0,
        name: "i2c0".into(),
        base_addr: Some(0x4000_3000),
        kind: SirDeviceKind::Generic,
        regs: vec![reg("CR", 0x0), reg("SR", 0x4), reg("SA", 0x8), reg("RA", 0xC), reg("DR", 0x10)],
    });
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);
    assert!(!ll.contains("__bus_waiting"), "single-consumer bus must NOT emit arbitration:\n{}", ll);
}

// ─── P5-1/P6-6: metal TIMER2 system tick + µs now() ───────────────────────────

#[test]
fn metal_now_reads_timer2_capture_not_cycle_counter() {
    // On metal (P6-6), `now()` reads the live 1 µs TIMER2 counter via CAPTURE +
    // a software wrap high word, NOT the host `llvm.readcyclecounter` and NOT the
    // retired SysTick `@__uptime_ns`: Reset_Handler programs TIMER2, a
    // TIMER2_IRQHandler maintains the high word, and vector slot 26 points at it.
    let body = vec![SirStmt::Assign {
        target: SirPlace::Var("stamp".into()),
        value: SirExpr::Now,
    }];
    let mut m = module(vec![cell("stamp", SirType::Instant, 0)], vec![]);
    let mut rx = reaction(body);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    m.reactions.push(rx);
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    // The wrap high word + the TIMER2 tick handler that maintains it (no SysTick).
    assert!(ll.contains("@__now_high = global i32 0"), "no wrap high-word global:\n{}", ll);
    assert!(ll.contains("define void @TIMER2_IRQHandler()"), "no TIMER2 tick handler:\n{}", ll);
    assert!(!ll.contains("@SysTick_Handler"), "SysTick must be retired (P6-6):\n{}", ll);
    assert!(!ll.contains("@__uptime_ns"), "the SysTick uptime accumulator must be gone:\n{}", ll);
    // TIMER2 programmed in the reset (CC[0] = 1ms tick, COMPARE[0] interrupt).
    assert!(ll.contains("CC[0] = 1ms tick"), "TIMER2 tick not programmed:\n{}", ll);
    assert!(ll.contains("INTENSET COMPARE[0]"), "TIMER2 COMPARE[0] interrupt not enabled:\n{}", ll);
    // now() captures the live counter (TASKS_CAPTURE[1] + CC[1]) and scales µs→ns,
    // never the cycle counter, on metal.
    assert!(ll.contains("TASKS_CAPTURE[1]") && ll.contains("CC[1] (live us)"), "now() must capture the live counter:\n{}", ll);
    assert!(ll.contains("mul i64") && ll.contains("1000 ; us -> ns"), "now() must scale us→ns:\n{}", ll);
    assert!(!ll.contains("readcyclecounter"), "metal now() must not use the cycle counter:\n{}", ll);
    // Vector slot 26 (IRQ 10) = TIMER2; slot 15 (SysTick) is the default handler.
    assert!(ll.contains("ptr @TIMER2_IRQHandler"), "TIMER2 not vectored:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn host_now_still_uses_cycle_counter() {
    // The host path is unchanged: now() stays the LLVM cycle-counter intrinsic
    // (the metal TIMER2 lowering is metal-only).
    let body = vec![SirStmt::Assign {
        target: SirPlace::Var("stamp".into()),
        value: SirExpr::Now,
    }];
    let ll = LlvmBackend::new().emit(&module(vec![cell("stamp", SirType::Instant, 0)], body));
    assert!(ll.contains("call i64 @llvm.readcyclecounter()"), "host now() must keep the cycle counter:\n{}", ll);
    assert!(!ll.contains("@__now_high"), "host must not emit the metal wrap high word:\n{}", ll);
}

// ─── P5-2: drive_safe + overflow-trap safe-state + Safe disposition ────────────

#[test]
fn metal_overflow_trap_drives_safe_then_halts() {
    // On metal a trapping `+` routes to `@__silica_overflow_trap` → `@__drive_safe`
    // + halt (NOT the bare `llvm.trap` of the host path).
    let body = vec![SirStmt::Assign {
        target: SirPlace::Var("acc".into()),
        value: SirExpr::Arith {
            op: SirArithOp::Add,
            mode: OverflowMode::Trap,
            width: 8,
            signed: false,
            lhs: Box::new(SirExpr::Load("acc".into())),
            rhs: Box::new(SirExpr::U64(85)),
        },
    }];
    let mut m = module(vec![cell("acc", SirType::U8, 0)], vec![]);
    let mut rx = reaction(body);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    m.reactions.push(rx);
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    assert!(ll.contains("define void @__silica_overflow_trap()"), "no overflow-trap fn:\n{}", ll);
    assert!(ll.contains("define void @__drive_safe()"), "no drive_safe fn:\n{}", ll);
    assert!(ll.contains("call void @__silica_overflow_trap()"), "trap must call the trap fn:\n{}", ll);
    assert!(ll.contains("call void @__drive_safe()"), "trap fn must drive safe:\n{}", ll);
    // The overflow intrinsic still detects overflow; only the *trap target* changed.
    assert!(ll.contains("@llvm.uadd.with.overflow.i8"), "overflow not detected via intrinsic:\n{}", ll);
    assert!(!ll.contains("call void @llvm.trap()"), "metal trap must drive safe, not llvm.trap:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn host_overflow_trap_stays_llvm_trap() {
    // The host path is unchanged: a trapping `+` lowers to the `llvm.trap`
    // intrinsic (the P5-2 safe-state routing is metal-only).
    let body = vec![SirStmt::Assign {
        target: SirPlace::Var("acc".into()),
        value: SirExpr::Arith {
            op: SirArithOp::Add,
            mode: OverflowMode::Trap,
            width: 8,
            signed: false,
            lhs: Box::new(SirExpr::Load("acc".into())),
            rhs: Box::new(SirExpr::U64(85)),
        },
    }];
    let ll = LlvmBackend::new().emit(&module(vec![cell("acc", SirType::U8, 0)], body));
    assert!(ll.contains("call void @llvm.trap()"), "host trap must stay llvm.trap:\n{}", ll);
    assert!(!ll.contains("@__silica_overflow_trap"), "host must not emit the metal trap fn:\n{}", ll);
}

#[test]
fn metal_drive_safe_runs_the_safe_sequence_and_halts() {
    // A `DriveSafe` guard → `@__drive_safe` (which runs each device's safe-sequence
    // register writes) then mask-and-hold.
    let mut m = module(vec![], vec![]);
    let mut rx = reaction(vec![SirStmt::DriveSafe]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    m.reactions.push(rx);
    m.devices.push(SirDevice {
        id: 0,
        name: "motor".into(),
        base_addr: Some(0x5001_0000),
        kind: SirDeviceKind::Generic,
        regs: vec![],
    });
    // safe sequence: de-energize (clear enable bit 0 of the rw control reg).
    m.safe_seqs.push(SafeSeq {
        device: 0,
        state: "off".into(),
        body: vec![SirStmt::RegWrite {
            device: 0,
            reg_offset: 0,
            width: 32,
            writes: vec![(1, 0, SirRegAccess::Rw, SirExpr::U64(0))],
        }],
    });
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    assert!(ll.contains("define void @__drive_safe()"), "no drive_safe fn:\n{}", ll);
    assert!(ll.contains("safe state 'off'"), "drive_safe must label the safe state:\n{}", ll);
    assert!(ll.contains("store volatile i32"), "safe sequence must write the register:\n{}", ll);
    assert!(ll.contains("call void @__drive_safe()"), "DriveSafe must call drive_safe:\n{}", ll);
    assert!(ll.contains("cpsid i"), "must mask interrupts before driving safe:\n{}", ll);
    assert_no_c_isms(&ll);
}

// ─── P5-3: poll / await + non-yielding fault flow ─────────────────────────────

fn poll_reaction(stmt: SirStmt, disp: SirDisposition) -> SirReaction {
    let mut rx = reaction(vec![
        stmt,
        SirStmt::Assign {
            target: SirPlace::Var("done".into()),
            value: SirExpr::Arith {
                op: SirArithOp::Add,
                mode: OverflowMode::Wrap,
                width: 32,
                signed: false,
                lhs: Box::new(SirExpr::Load("done".into())),
                rhs: Box::new(SirExpr::U64(1)),
            },
        },
    ]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    rx.disposition = disp;
    rx
}

#[test]
fn metal_poll_lowers_to_a_bounded_spin_with_fault_disposition() {
    let poll = SirStmt::Poll {
        cond: SirExpr::BinOp(
            SirBinOp::EqEq,
            Box::new(SirExpr::Load("ready".into())),
            Box::new(SirExpr::U64(1)),
        ),
        fault_code: "timeout".into(),
        within_ns: 200_000,
    };
    let mut m = module(
        vec![cell("ready", SirType::U32, 1), cell("done", SirType::U32, 0)],
        vec![],
    );
    m.reactions.push(poll_reaction(poll, SirDisposition::Skip));
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    assert!(!ll.contains("; unsupported in llvm canary: Poll"), "poll still unsupported:\n{}", ll);
    assert!(ll.contains("%__faulted = alloca i8"), "no fault flag:\n{}", ll);
    assert!(ll.contains("icmp ugt i32"), "no bound check:\n{}", ll);
    assert!(ll.contains("store i8 1, ptr %__faulted"), "bound elapse must set faulted:\n{}", ll);
    // Skip disposition: the timeout returns without doing the post-poll work.
    assert!(ll.contains("ret void ; skip this activation"), "no skip disposition:\n{}", ll);
    // A busy-wait does NOT yield: no wfi in the poll reaction function itself.
    let from = ll.find("define void @__reaction_1()").unwrap();
    let react = &ll[from..from + ll[from..].find("\n}").unwrap()];
    assert!(!react.contains("wfi"), "poll must not wfi (it is a busy-wait):\n{}", react);
    assert_no_c_isms(&ll);
}

// (await on metal is now a true frame suspend — see
// `metal_await_lowers_to_a_frame_suspend_not_a_busy_wait` (P6-5); the old
// bounded-`wfi`-recheck shape it replaced is no longer emitted.)

#[test]
fn metal_poll_retry_disposition_wraps_the_body_in_a_retry_loop() {
    let poll = SirStmt::Poll {
        cond: SirExpr::BinOp(
            SirBinOp::EqEq,
            Box::new(SirExpr::Load("ready".into())),
            Box::new(SirExpr::U64(1)),
        ),
        fault_code: "timeout".into(),
        within_ns: 200_000,
    };
    let mut m = module(
        vec![cell("ready", SirType::U32, 1), cell("done", SirType::U32, 0)],
        vec![],
    );
    m.reactions.push(poll_reaction(poll, SirDisposition::Retry { max: 3 }));
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    // A retry disposition: bounded re-run loop with a counter compared to max.
    assert!(ll.contains("%__retry = alloca i32"), "no retry counter:\n{}", ll);
    assert!(ll.contains("icmp ult i32") && ll.contains(", 3"), "retry must compare against max:\n{}", ll);
    assert!(ll.contains("retryloop"), "no retry back-edge:\n{}", ll);
    assert_no_c_isms(&ll);
}

// ─── P5-4: within-deadline + watchdog ─────────────────────────────────────────

#[test]
fn metal_deadline_and_watchdog_are_wired() {
    // A yielding reaction with a `within` deadline + a board watchdog → deadline
    // countdown globals, an arm on the trigger entry, a SysTick decrement that
    // latches `@__deadline_missed`, watchdog config in the reset, and a feed
    // gated on the deadline.
    let mut m = module(vec![cell("samples", SirType::U32, 0)], vec![]);
    let mut rx = reaction(vec![
        SirStmt::BusXfer {
            device: 0,
            op: "read_reg".into(),
            args: vec![SirExpr::U64(0x76), SirExpr::U64(0xFA)],
            dst: "__bus".into(),
            propagate: true,
            fault_codes: vec!["nak".into()],
            code_dst: None,
        block_rx: None,
        },
        SirStmt::Assign {
            target: SirPlace::Var("samples".into()),
            value: SirExpr::BinOp(
                SirBinOp::Add,
                Box::new(SirExpr::Load("samples".into())),
                Box::new(SirExpr::U64(1)),
            ),
        },
    ]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    rx.yields = true;
    rx.deadline_ns = Some(30_000_000); // within 30ms
    m.reactions.push(rx);
    let reg = |name: &str, off: u64| SirReg {
        name: name.into(),
        offset: off,
        width: 32,
        access: SirRegAccess::Rw,
        reset: 0,
    };
    m.devices.push(SirDevice {
        id: 0,
        name: "i2c0".into(),
        base_addr: Some(0x4000_3000),
        kind: SirDeviceKind::Generic,
        regs: vec![reg("CR", 0x0), reg("SR", 0x4), reg("SA", 0x8), reg("RA", 0xC), reg("DR", 0x10)],
    });
    m.devices.push(SirDevice {
        id: 1,
        name: "wdt0".into(),
        base_addr: Some(0x4001_0000),
        kind: SirDeviceKind::Generic,
        regs: vec![reg("CR", 0x0), reg("RLR", 0x4), reg("KR", 0x8)],
    });
    m.watchdog_device = Some(1);
    m.watchdog_timeout_ns = Some(100_000_000); // 100ms
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    // Deadline state + arm (30ms → 30 ticks) on the trigger entry.
    assert!(ll.contains("@__deadline_1 = global i32 0"), "no deadline countdown:\n{}", ll);
    assert!(ll.contains("@__deadline_missed = global i32 0"), "no deadline-missed flag:\n{}", ll);
    assert!(ll.contains("store volatile i32 30, ptr @__deadline_1"), "deadline not armed on fire:\n{}", ll);
    // The TIMER2 tick decrements the deadline and latches the miss.
    assert!(ll.contains("load volatile i32, ptr @__rf_1_state"), "the tick must check the frame state:\n{}", ll);
    assert!(ll.contains("store volatile i32 1, ptr @__deadline_missed"), "overrun must latch the miss:\n{}", ll);
    // Watchdog configured in the reset + fed (0xAAAA = 43690), gated on the miss.
    assert!(ll.contains("WDT RLR: reload") && ll.contains("WDT CR: start"), "watchdog not configured:\n{}", ll);
    assert!(ll.contains("store volatile i32 43690") && ll.contains("feed on clean idle"), "no gated feed:\n{}", ll);
    assert!(ll.contains("load volatile i32, ptr @__deadline_missed"), "feed not gated on the deadline:\n{}", ll);
    assert!(ll.contains("ptr @TIMER2_IRQHandler"), "TIMER2 tick must be vectored (deadline/watchdog need it):\n{}", ll);
    assert!(!ll.contains("@SysTick_Handler"), "SysTick must be retired (P6-6):\n{}", ll);
    assert_no_c_isms(&ll);
}

// ─── P6-1: rings on the LLVM backend ──────────────────────────────────────────

#[test]
fn ring_lowers_to_backing_store_and_index_math() {
    // A `ring<u32,4>` cell → backing-array + head/tail/count globals; push/pop/len
    // become index arithmetic (no `; unsupported`).
    let mut m = module(vec![cell("out", SirType::U32, 0)], vec![]);
    m.vars.push(SirVar {
        name: "q".into(),
        ty: SirType::Ring { elem_bytes: 4, cap: 4 },
        init: SirExpr::U64(0),
        is_cell: true,
    });
    let mut rx = reaction(vec![
        SirStmt::RingPush { ring: "q".into(), value: SirExpr::U64(7) },
        SirStmt::RingPop { ring: "q".into(), dst: "v".into() },
        SirStmt::Assign { target: SirPlace::Var("out".into()), value: SirExpr::RingLen("q".into()) },
    ]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    m.reactions.push(rx);
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    // Backing store globals.
    assert!(ll.contains("@__ring_q_buf = global [4 x i32] zeroinitializer"), "no ring buffer:\n{}", ll);
    assert!(ll.contains("@__ring_q_head = global i32 0"), "no head:\n{}", ll);
    assert!(ll.contains("@__ring_q_count = global i32 0"), "no count:\n{}", ll);
    // Index math: push stores into buf via GEP, count/tail wrap with urem.
    assert!(ll.contains("getelementptr [4 x i32], ptr @__ring_q_buf"), "no GEP into ring:\n{}", ll);
    assert!(ll.contains("urem i32"), "no modulo wrap:\n{}", ll);
    // len reads count; nothing signposted unsupported.
    assert!(ll.contains("load i32, ptr @__ring_q_count"), "len must read count:\n{}", ll);
    assert!(!ll.contains("; unsupported in llvm canary: RingPush"), "RingPush should be lowered:\n{}", ll);
    assert!(!ll.contains("; unsupported in llvm canary: RingPop"), "RingPop should be lowered:\n{}", ll);
    assert!(!ll.contains("; unsupported expr in llvm canary: RingLen"), "RingLen should be lowered:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn ring_pop_is_bounded_with_an_empty_path() {
    // pop guards count > 0 and writes 0 on empty (the defined bounded behaviour).
    let mut m = module(vec![], vec![]);
    m.vars.push(SirVar {
        name: "q".into(),
        ty: SirType::Ring { elem_bytes: 4, cap: 2 },
        init: SirExpr::U64(0),
        is_cell: true,
    });
    let mut rx = reaction(vec![SirStmt::RingPop { ring: "q".into(), dst: "v".into() }]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    m.reactions.push(rx);
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);
    assert!(ll.contains("icmp ugt i32") && ll.contains("@__ring_q_count"), "pop must guard count>0:\n{}", ll);
    assert_no_c_isms(&ll);
}

// ─── P6-2: fixed-point on the LLVM backend ────────────────────────────────────

#[test]
fn fixed_mul_lowers_to_wide_intermediate_and_rescale() {
    // FixedArith Mul → 64-bit intermediate, ashr by frac, trap range-check (the
    // metal trap routes to @__silica_overflow_trap).
    let body = vec![SirStmt::Assign {
        target: SirPlace::Var("out".into()),
        value: SirExpr::FixedArith {
            op: FixedArithOp::Mul,
            mode: OverflowMode::Trap,
            frac_bits: 16,
            width: 32,
            signed: true,
            lhs: Box::new(SirExpr::Load("a".into())),
            rhs: Box::new(SirExpr::Load("b".into())),
        },
    }];
    let mut m = module(
        vec![cell("a", SirType::U32, 0), cell("b", SirType::U32, 0), cell("out", SirType::U32, 0)],
        vec![],
    );
    let mut rx = reaction(body);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    m.reactions.push(rx);
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    assert!(ll.contains("mul i64"), "fixed mul must use a 64-bit intermediate:\n{}", ll);
    assert!(ll.contains("ashr i64") && ll.contains(", 16"), "fixed mul must rescale by frac:\n{}", ll);
    assert!(ll.contains("call void @__silica_overflow_trap()"), "trap mode must route to safe-state:\n{}", ll);
    assert!(!ll.contains("; unsupported expr in llvm canary: FixedArith"), "FixedArith should be lowered:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn fixed_div_guards_divide_by_zero() {
    // FixedArith Div → shl-then-sdiv in 64-bit, with a divide-by-zero trap guard.
    let body = vec![SirStmt::Assign {
        target: SirPlace::Var("out".into()),
        value: SirExpr::FixedArith {
            op: FixedArithOp::Div,
            mode: OverflowMode::Wrap,
            frac_bits: 16,
            width: 32,
            signed: true,
            lhs: Box::new(SirExpr::Load("a".into())),
            rhs: Box::new(SirExpr::Load("b".into())),
        },
    }];
    let mut m = module(
        vec![cell("a", SirType::U32, 0), cell("b", SirType::U32, 0), cell("out", SirType::U32, 0)],
        vec![],
    );
    let mut rx = reaction(body);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    m.reactions.push(rx);
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    assert!(ll.contains("shl i64"), "fixed div must shift the dividend:\n{}", ll);
    assert!(ll.contains("sdiv i64"), "signed fixed div:\n{}", ll);
    assert!(ll.contains("icmp eq i64") && ll.contains("call void @__silica_overflow_trap()"), "div-by-zero must trap:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn fixed_cast_shifts_the_binary_point() {
    // FixedCast → sign-aware shift in a 64-bit intermediate, then narrow.
    let body = vec![SirStmt::Assign {
        target: SirPlace::Var("out".into()),
        value: SirExpr::FixedCast {
            inner: Box::new(SirExpr::Load("a".into())),
            shift: -16,
            to_width: 32,
            signed: false,
        },
    }];
    let ll = LlvmBackend::with_target(Target::MetalNrf52840)
        .emit(&module(vec![cell("a", SirType::U32, 0), cell("out", SirType::U32, 0)], body));
    assert!(ll.contains("lshr i64") && ll.contains(", 16"), "fixed cast must shift the binary point:\n{}", ll);
    assert!(!ll.contains("; unsupported expr in llvm canary: FixedCast"), "FixedCast should be lowered:\n{}", ll);
    assert_no_c_isms(&ll);
}

// ─── P6-3: LLVM HardFault fault-decoder parity ────────────────────────────────

#[test]
fn metal_emits_the_layer3_fault_decoder() {
    // The HardFault handler reads SCB CFSR/BFAR, finds the owning region from the
    // address-ownership table, and records the fault to fixed RAM (no on-device
    // strings — the host renders labels from indices).
    let mut m = module(vec![cell("lit", SirType::Bool, 0)], vec![]);
    let mut rx = reaction(vec![SirStmt::Assign {
        target: SirPlace::Var("lit".into()),
        value: SirExpr::Bool(true),
    }]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(500_000_000);
    m.reactions.push(rx);
    m.devices.push(SirDevice {
        id: 0,
        name: "gpio0".into(),
        base_addr: Some(0x5000_0000),
        kind: SirDeviceKind::Gpio,
        regs: vec![],
    });
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    // The decoder function + ownership table + fault record.
    assert!(ll.contains("define void @HardFault_Handler()"), "no HardFault decoder:\n{}", ll);
    assert!(ll.contains("@__owner_start = constant"), "no ownership-start table:\n{}", ll);
    assert!(ll.contains("@__owner_end = constant"), "no ownership-end table:\n{}", ll);
    assert!(ll.contains("@__fault_owner = global i32 -1"), "no fault-owner record:\n{}", ll);
    assert!(ll.contains("@__fault_pending = global i32 0"), "no fault-pending record:\n{}", ll);
    // Reads SCB CFSR (0xE000ED28 = 3758157096) + BFAR (0xE000ED38 = 3758157112).
    assert!(ll.contains("inttoptr i64 3758157096 to ptr"), "must read SCB CFSR:\n{}", ll);
    assert!(ll.contains("inttoptr i64 3758157112 to ptr"), "must read SCB BFAR:\n{}", ll);
    // BFARVALID gate (bit 15 = 32768) + the owner-range comparison.
    assert!(ll.contains("and i32") && ll.contains("32768"), "no BFARVALID check:\n{}", ll);
    assert!(ll.contains("icmp uge i32") && ll.contains("icmp ult i32"), "no owner-range check:\n{}", ll);
    // HardFault is vectored (slot 3).
    assert!(ll.contains("ptr @HardFault_Handler"), "HardFault not vectored:\n{}", ll);
    assert_no_c_isms(&ll);
}

// ─── P6-4: dynamic host_io.print (host) ───────────────────────────────────────

#[test]
fn dynamic_host_io_print_emits_decimal_itoa_not_libc() {
    // host_io.print(<value>) → an inline unsigned-decimal conversion (udiv/urem)
    // + the raw write syscall; never a libc printf/itoa, never `; unsupported`.
    let m = SirModule {
        vars: vec![cell("answer", SirType::U32, 0)],
        reactions: vec![reaction(vec![SirStmt::Intrinsic(SirIntrinsic::HostIoPrint(
            SirExpr::Load("answer".into()),
        ))])],
        ..Default::default()
    };
    let ll = LlvmBackend::new().emit(&m);
    assert!(ll.contains("udiv i64") && ll.contains("urem i64"), "no decimal itoa:\n{}", ll);
    assert!(ll.contains("add i64") && ll.contains(", 48"), "digits must be ASCII ('0'=48):\n{}", ll);
    assert!(ll.contains("svc #0x80"), "must write via the raw syscall:\n{}", ll);
    assert!(!ll.contains("; unsupported in llvm canary: dynamic host_io.print"), "should be lowered:\n{}", ll);
    assert_no_c_isms(&ll); // no @printf etc.
}

// ─── P6-5: await full D2 frame suspend ────────────────────────────────────────

#[test]
fn metal_await_lowers_to_a_frame_suspend_not_a_busy_wait() {
    // An await reaction → the IRQ-driven segment state machine: it suspends via
    // `@__rf_N_await` + `@__rf_N_await_deadline` and is resumed by the SysTick
    // re-check (which re-enters `@__react_N_run`), NOT the bounded wfi busy-wait.
    let mut m = module(
        vec![cell("ready", SirType::U32, 0), cell("done", SirType::U32, 0)],
        vec![],
    );
    let mut rx = reaction(vec![
        SirStmt::Await {
            cond: SirExpr::BinOp(
                SirBinOp::EqEq,
                Box::new(SirExpr::Load("ready".into())),
                Box::new(SirExpr::U64(1)),
            ),
            fault_code: "not_ready".into(),
            within_ns: 300_000_000,
            recheck_ns: 1_000_000,
        },
        SirStmt::Assign {
            target: SirPlace::Var("done".into()),
            value: SirExpr::BinOp(
                SirBinOp::Add,
                Box::new(SirExpr::Load("done".into())),
                Box::new(SirExpr::U64(1)),
            ),
        },
    ]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    rx.priority = 1;
    rx.disposition = SirDisposition::Skip;
    m.reactions.push(rx);
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    // Suspend state + the segment dispatcher.
    assert!(ll.contains("@__rf_1_await = global i32 0"), "no await suspend flag:\n{}", ll);
    assert!(ll.contains("@__rf_1_await_deadline = global i32 0"), "no await deadline:\n{}", ll);
    assert!(ll.contains("define void @__react_1_run()"), "no segment dispatcher:\n{}", ll);
    // The await terminator arms the suspend (within 300ms → 300 ticks).
    assert!(ll.contains("store volatile i32 1, ptr @__rf_1_await") && ll.contains("store volatile i32 300, ptr @__rf_1_await_deadline"), "await must arm + suspend:\n{}", ll);
    // The TIMER2 tick re-checks the suspended await and re-enters the dispatcher.
    assert!(ll.contains("load volatile i32, ptr @__rf_1_await") && ll.contains("call void @__react_1_run()"), "no tick await re-check:\n{}", ll);
    assert!(ll.contains("ptr @TIMER2_IRQHandler"), "TIMER2 tick must be vectored:\n{}", ll);
    assert!(!ll.contains("@SysTick_Handler"), "SysTick must be retired (P6-6):\n{}", ll);
    // It is NOT the old busy-recheck wfi loop on metal.
    let from = ll.find("define void @__react_1_run()").unwrap();
    let react = &ll[from..from + ll[from..].find("\n}").unwrap()];
    assert!(!react.contains("wfi"), "await must suspend (return), not wfi-spin:\n{}", react);
    assert_no_c_isms(&ll);
}

// ─── P6-8: runtime float arithmetic on metal ──────────────────────────────────

#[test]
fn metal_float_lowers_to_hardware_fp_with_fpu_enable() {
    // Float values flow as IEEE bits in an iN; arithmetic bitcasts to `float`,
    // computes (fadd), bitcasts back. The reset handler enables the FPU (CPACR).
    let mut m = module(vec![cell("acc", SirType::F32, 0)], vec![]);
    m.fpu = true;
    let mut rx = reaction(vec![SirStmt::Assign {
        target: SirPlace::Var("acc".into()),
        value: SirExpr::FloatArith {
            op: SirBinOp::Add,
            width: 32,
            lhs: Box::new(SirExpr::Load("acc".into())),
            rhs: Box::new(SirExpr::FloatLit { bits: 1069547520, width: 32 }), // 1.5f
        },
    }]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    m.reactions.push(rx);
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    // A float cell stores its IEEE bit pattern in an i32 slot.
    assert!(ll.contains("@acc = global i32"), "float cell should store i32 bits:\n{}", ll);
    // Arithmetic: bitcast to float, fadd, bitcast back.
    assert!(ll.contains("bitcast i32") && ll.contains("to float"), "no bitcast to float:\n{}", ll);
    assert!(ll.contains("fadd float"), "no hardware float add:\n{}", ll);
    assert!(ll.contains("bitcast float") && ll.contains("to i32"), "no bitcast back to bits:\n{}", ll);
    // The literal 1.5f appears as its bit pattern.
    assert!(ll.contains("1069547520"), "float literal bits missing:\n{}", ll);
    // The FPU is enabled in the reset handler (CPACR CP10/CP11).
    assert!(ll.contains("CPACR"), "FPU (CPACR) not enabled:\n{}", ll);
    assert!(!ll.contains("; unsupported expr in llvm canary: FloatArith"), "FloatArith should be lowered:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn host_float_path_has_no_fpu_enable() {
    // The FPU (CPACR) enable is metal-only; the host module never emits it.
    let mut m = module(vec![cell("acc", SirType::F32, 0)], vec![]);
    m.fpu = true;
    let ll = LlvmBackend::new().emit(&m);
    assert!(!ll.contains("CPACR"), "host must not emit the metal FPU enable:\n{}", ll);
}

// ─── P6-7: metal semihosting (host_io) ────────────────────────────────────────

#[test]
fn metal_host_io_uses_arm_semihosting() {
    // On metal, host_io.print lowers to ARM semihosting: a NUL-terminated string
    // constant + BKPT 0xAB with SYS_WRITE0 (op 4) in r0, the pointer in r1 — no
    // MMIO, no libc.  (Renode captures it via UART.SemihostingUart, harness P6-7.)
    let mut m = module(vec![cell("n", SirType::U32, 0)], vec![]);
    let mut rx = reaction(vec![
        SirStmt::Intrinsic(SirIntrinsic::HostIoPrintStr("hi".into())),
        SirStmt::Intrinsic(SirIntrinsic::HostIoPrint(SirExpr::Load("n".into()))),
    ]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    m.reactions.push(rx);
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    assert!(ll.contains("bkpt #0xab"), "no semihosting breakpoint:\n{}", ll);
    assert!(ll.contains("\"={r0},{r0},{r1},~{memory}\""), "wrong semihosting register binding:\n{}", ll);
    // String path: NUL-terminated constant ("hi\0").
    assert!(ll.contains("c\"\\68\\69\\00\""), "string not NUL-terminated for SYS_WRITE0:\n{}", ll);
    // Dynamic value path reuses the decimal itoa, then SYS_WRITE0.
    assert!(ll.contains("udiv i64") && ll.contains("urem i64"), "no decimal itoa for dynamic print:\n{}", ll);
    assert!(!ll.contains("host_io unsupported on metal"), "metal host_io should be lowered:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn metal_timer_rearm_has_overrun_catchup() {
    // Audit 2026-07-04 A2 — mirrors the C backend: the TIMER1 re-arm captures
    // the live counter (TASKS_CAPTURE onto the same CC) and loops the schedule
    // forward by whole periods (signed distance compare) until it strictly
    // leads, counting coalesced periods in @__si_ticks_skipped.
    let mut m = module(
        vec![cell("n", SirType::U32, 0)],
        vec![SirStmt::Assign { target: SirPlace::Var("n".into()), value: SirExpr::U64(1) }],
    );
    let mut rx = reaction(vec![SirStmt::Assign {
        target: SirPlace::Var("n".into()),
        value: SirExpr::U64(2),
    }]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(500_000_000);
    m.reactions.push(rx);
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);
    assert!(ll.contains("@__si_ticks_skipped = global i32 0"), "skip counter:\n{}", ll);
    assert!(ll.contains("TASKS_CAPTURE[0]: CC = live counter"), "capture in re-arm:\n{}", ll);
    assert!(ll.contains("icmp sle i32"), "signed catch-up compare:\n{}", ll);
    assert!(ll.contains("re-armed strictly ahead"), "catch-up store:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn metal_early_exit_dispositions_restore_basepri() {
    // Audit A2 — LLVM mirror of the BASEPRI-leak fix: a fault terminal that
    // `ret`s from inside a critical must first restore the outermost saved
    // basepri, or the raised mask leaks and the TIMER IRQs stay silenced.
    let mut m = module(
        vec![cell("shared", SirType::U32, 0)],
        vec![],
    );
    let mut rx = reaction(vec![SirStmt::Critical {
        ceiling: 1,
        body: vec![SirStmt::Poll {
            cond: SirExpr::BinOp(
                SirBinOp::EqEq,
                Box::new(SirExpr::Load("shared".into())),
                Box::new(SirExpr::U64(999999)),
            ),
            fault_code: "timeout".into(),
            within_ns: 10_000,
        }],
    }]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    rx.priority = 1;
    rx.disposition = SirDisposition::Skip;
    m.reactions.push(rx);
    // A second sharer so the critical is real on metal.
    let mut rx2 = reaction(vec![SirStmt::Assign {
        target: SirPlace::Var("shared".into()),
        value: SirExpr::U64(1),
    }]);
    rx2.id = 2;
    rx2.trigger = SirTrigger::EveryNs(1_000_000);
    rx2.priority = 1;
    m.reactions.push(rx2);
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);
    assert!(
        ll.contains("unwind criticals (audit A2)"),
        "fault terminal inside a critical must restore basepri:\n{}",
        ll
    );
    assert_no_c_isms(&ll);
}

#[test]
fn metal_sixty_four_bit_frame_temps_are_i64() {
    // Audit A4 — LLVM mirror: a 64-bit cross-yield temp gets an i64 frame
    // global (it used to be `global i32`, silently truncating instants).
    let mut m = module(vec![cell("ok", SirType::U32, 0)], vec![]);
    let mut rx = reaction(vec![
        SirStmt::Assign { target: SirPlace::Var("t0".into()), value: SirExpr::Now },
        SirStmt::BusXfer {
            device: 0,
            op: "read_reg".into(),
            args: vec![SirExpr::U64(0x76), SirExpr::U64(0xFA)],
            dst: "__bus".into(),
            propagate: false,
            fault_codes: vec![],
            code_dst: None,
        block_rx: None,
        },
        SirStmt::Assign { target: SirPlace::Var("ok".into()), value: SirExpr::Load("t0".into()) },
    ]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(500_000_000);
    rx.yields = true;
    rx.locals = vec![("t0".into(), SirType::Instant)];
    m.reactions.push(rx);
    let reg = |name: &str, off: u64| SirReg {
        name: name.into(),
        offset: off,
        width: 32,
        access: SirRegAccess::Rw,
        reset: 0,
    };
    m.devices.push(SirDevice {
        id: 0,
        name: "i2c0".into(),
        base_addr: Some(0x4000_3000),
        kind: SirDeviceKind::Generic,
        regs: vec![reg("CR", 0x0), reg("SR", 0x4), reg("SA", 0x8), reg("RA", 0xC), reg("DR", 0x10)],
    });
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);
    assert!(ll.contains("@__rf_1_t0 = global i64 0"), "instant frame temp must be i64:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn metal_every_enabled_irq_line_has_a_priority_store() {
    // Audit A5: the LLVM backend never programmed the bus-completion IRQ's
    // NVIC IPR byte — priority 0 is architecturally unmaskable by any BASEPRI,
    // so a bus completion could resume a yielding segment INSIDE another
    // reaction's §5.5 critical section (a live divergence from the C backend).
    // Canary: for every NVIC line the image enables, an IPR byte store exists.
    let busxfer = SirStmt::BusXfer {
        device: 0,
        op: "read_reg".into(),
        args: vec![SirExpr::U64(0x76), SirExpr::U64(0xFA)],
        dst: "__bus".into(),
        propagate: true,
        fault_codes: vec!["nak".into()],
        code_dst: None,
        block_rx: None,
    };
    let mut m = module(vec![cell("sa", SirType::U32, 0)], vec![]);
    let mut rx = reaction(vec![busxfer]);
    rx.id = 1;
    rx.priority = 1;
    rx.trigger = SirTrigger::EveryNs(1_000_000_000);
    rx.yields = true;
    m.reactions.push(rx);
    let reg = |name: &str, off: u64| SirReg {
        name: name.into(),
        offset: off,
        width: 32,
        access: SirRegAccess::Rw,
        reset: 0,
    };
    m.devices.push(SirDevice {
        id: 0,
        name: "i2c0".into(),
        base_addr: Some(0x4000_3000),
        kind: SirDeviceKind::Generic,
        regs: vec![reg("CR", 0x0), reg("SR", 0x4), reg("SA", 0x8), reg("RA", 0xC), reg("DR", 0x10)],
    });
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);

    // The bus line's IPR byte (0xE000E400 + IRQ8 = 0xE000E408) is programmed.
    assert!(ll.contains("NVIC IPR bus completion (audit A5)"), "bus IPR store missing:\n{}", ll);
    assert!(ll.contains("inttoptr i64 3758154760 to ptr"), "bus IPR address (0xE000E408) missing:\n{}", ll);

    // Generic pairing: every ISER enable in the image has a matching IPR store.
    for (enable, ipr) in [
        ("NVIC ISER enable TIMER2", "NVIC IPR TIMER2"),
        ("NVIC ISER enable TIMER1", "NVIC IPR TIMER1"),
        ("NVIC ISER enable GPIOTE", "NVIC IPR GPIOTE"),
        ("NVIC ISER enable bus IRQ", "IPR bus completion"),
    ] {
        if ll.contains(enable) {
            assert!(ll.contains(ipr), "enabled line `{enable}` has no IPR store `{ipr}`:\n{}", ll);
        }
    }
    assert_no_c_isms(&ll);
}

#[test]
fn metal_enter_safe_state_latches_and_applies_the_policy() {
    // Audit A6 — LLVM mirror: @__enter_safe_state latches to .noinit, the
    // HardFault decoder calls it with the decoded record, boot copies a valid
    // latch, and the (default) hold policy parks.
    let m = module(
        vec![cell("n", SirType::U32, 0)],
        vec![SirStmt::Assign { target: SirPlace::Var("n".into()), value: SirExpr::U64(1) }],
    );
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);
    assert!(ll.contains("define void @__enter_safe_state(i32 %kind, i32 %pc, i32 %addr, i32 %site)"), "entry point:\n{}", ll);
    assert!(ll.contains("@__latch_magic = global i32 0, section \".noinit\""), "latch in .noinit:\n{}", ll);
    assert!(ll.contains("call void @__enter_safe_state(i32 1, "), "Layer 3 → safe:\n{}", ll);
    // Boot copy compares against the same "SAFE" magic C uses (0x53414645).
    assert!(ll.contains("icmp eq i32") && ll.contains("1396786757"), "boot latch check:\n{}", ll);
    assert!(ll.contains("store volatile i32 1396786757, ptr @__latch_magic"), "latch arm:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn metal_now_fn_is_a_seqlock_with_wrap_inference() {
    // Audit A7 — LLVM mirror: `now()` calls the shared @__now_ns, which
    // seqlock-retries on a moved high word and infers a pending wrap.
    let m = module(
        vec![cell("stamp", SirType::Instant, 0)],
        vec![SirStmt::Assign { target: SirPlace::Var("stamp".into()), value: SirExpr::Now }],
    );
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);
    assert!(ll.contains("define i64 @__now_ns()"), "shared now fn:\n{}", ll);
    assert!(ll.contains("call i64 @__now_ns()"), "use sites call it:\n{}", ll);
    assert!(ll.contains("br i1 %same, label %infer, label %retry ; seqlock (audit A7)"), "seqlock retry:\n{}", ll);
    assert!(ll.contains("%wrapped = icmp ult i32 %lo, %last"), "wrap inference:\n{}", ll);
    assert!(ll.contains("%hiadj = select i1 %wrapped"), "adjusted high word:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn metal_escalate_disposition_enters_safe_state_kind6() {
    // Audit A8 — LLVM mirror: escalate (the default disposition) funnels
    // through @__enter_safe_state with kind 6 instead of a bare ret.
    let mut m = module(vec![cell("n", SirType::U32, 0)], vec![]);
    let mut rx = reaction(vec![SirStmt::Poll {
        cond: SirExpr::BinOp(
            SirBinOp::EqEq,
            Box::new(SirExpr::Load("n".into())),
            Box::new(SirExpr::U64(999_999)),
        ),
        fault_code: "timeout".into(),
        within_ns: 10_000,
    }]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    rx.disposition = SirDisposition::Escalate;
    m.reactions.push(rx);
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);
    assert!(
        ll.contains("call void @__enter_safe_state(i32 6, i32 0, i32 0, i32 0) ; escalate → Layer 3 (§4.4, audit A8)"),
        "escalate must reach Layer 3:\n{}",
        ll
    );
    assert_no_c_isms(&ll);
}

#[test]
fn metal_signed_compares_use_signed_predicates() {
    // Audit A11: `<` on signed operands must be `icmp slt` at the declared
    // width (it was `icmp ult` on raw values — diverging from the C backend).
    let mut m = module(
        vec![
            SirVar { name: "t".into(), ty: SirType::S32, init: SirExpr::U64((-1i64) as u64), is_cell: true },
            cell("hit", SirType::U32, 0),
        ],
        vec![],
    );
    let mut rx = reaction(vec![SirStmt::If {
        cond: SirExpr::Cmp {
            op: SirBinOp::Lt,
            width: 32,
            signed: true,
            lhs: Box::new(SirExpr::Load("t".into())),
            rhs: Box::new(SirExpr::U64(0)),
        },
        then: vec![SirStmt::Assign { target: SirPlace::Var("hit".into()), value: SirExpr::U64(1) }],
    }]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    m.reactions.push(rx);
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);
    assert!(ll.contains("icmp slt i32"), "signed predicate at width:\n{}", ll);
    // The folded-negative init is masked to the global's width (valid IR).
    assert!(ll.contains("@t = global i32 4294967295"), "masked init:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn metal_criticals_raise_via_basepri_max() {
    // Audit A14: §5.5 criticals use the conditional raise so a nested critical
    // with a looser ceiling can never LOWER the active mask mid-section.
    let mut m = module(vec![cell("shared", SirType::U32, 0)], vec![]);
    for id in [1usize, 2] {
        let mut rx = reaction(vec![SirStmt::Assign {
            target: SirPlace::Var("shared".into()),
            value: SirExpr::U64(id as u64),
        }]);
        rx.id = id;
        rx.priority = id as u8;
        rx.trigger = SirTrigger::EveryNs(100_000_000 * id as u64);
        m.reactions.push(rx);
    }
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);
    // hand-built SIR has no Critical nodes; emit one directly via a module that
    // the resolver would produce — assert on the raise text of the bus-claim
    // (A3) and the plain critical: both use basepri_max now.
    let _ = ll;
    let mut m2 = module(vec![cell("shared", SirType::U32, 0)], vec![]);
    let mut rx = reaction(vec![SirStmt::Critical {
        ceiling: 1,
        body: vec![SirStmt::Assign { target: SirPlace::Var("shared".into()), value: SirExpr::U64(1) }],
    }]);
    rx.id = 1;
    rx.priority = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    m2.reactions.push(rx);
    let ll2 = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m2);
    assert!(ll2.contains("msr basepri_max"), "critical raise must be conditional:\n{}", ll2);
    assert_no_c_isms(&ll2);
}

#[test]
fn metal_frame_temp_names_do_not_leak_into_later_reactions() {
    // Audit A15: a yielding reaction's frame temps were inserted `is_global`
    // and never evicted — a LATER non-yielding reaction reusing the same user
    // local name skipped its alloca and stored to `@x` (an undefined global:
    // invalid IR from valid source).
    let busxfer = SirStmt::BusXfer {
        device: 0,
        op: "read_reg".into(),
        args: vec![SirExpr::U64(0x76), SirExpr::U64(0xFA)],
        dst: "__bus".into(),
        propagate: false,
        fault_codes: vec![],
        code_dst: None,
        block_rx: None,
    };
    let mut m = module(vec![cell("out", SirType::U32, 0)], vec![]);
    // Yielding reaction 1 with local `x` crossing the yield.
    let mut r1 = reaction(vec![
        SirStmt::Assign { target: SirPlace::Var("x".into()), value: SirExpr::U64(7) },
        busxfer,
        SirStmt::Assign { target: SirPlace::Var("out".into()), value: SirExpr::Load("x".into()) },
    ]);
    r1.id = 1;
    r1.trigger = SirTrigger::EveryNs(1_000_000_000);
    r1.yields = true;
    m.reactions.push(r1);
    // Non-yielding reaction 2 with its own `x`.
    let mut r2 = reaction(vec![
        SirStmt::Assign { target: SirPlace::Var("x".into()), value: SirExpr::U64(9) },
        SirStmt::Assign { target: SirPlace::Var("out".into()), value: SirExpr::Load("x".into()) },
    ]);
    r2.id = 2;
    r2.trigger = SirTrigger::EveryNs(2_000_000_000);
    m.reactions.push(r2);
    let reg = |name: &str, off: u64| SirReg {
        name: name.into(), offset: off, width: 32, access: SirRegAccess::Rw, reset: 0,
    };
    m.devices.push(SirDevice {
        id: 0, name: "i2c0".into(), base_addr: Some(0x4000_3000),
        kind: SirDeviceKind::Generic,
        regs: vec![reg("CR", 0x0), reg("SR", 0x4), reg("SA", 0x8), reg("RA", 0xC), reg("DR", 0x10)],
    });
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);
    assert!(ll.contains("@__rf_1_x = global"), "frame temp for reaction 1:\n{}", ll);
    assert!(ll.contains("%x.addr = alloca"), "reaction 2 must get its own alloca:\n{}", ll);
    assert!(!ll.contains("store i32 9, ptr @x"), "no store to an undefined @x global:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn metal_retry_clears_frame_temps() {
    // Audit A16: the frame retry path zero-stores every cross-yield temp
    // before re-running segment 0 (the sim clears locals on retry — a stale
    // temp read before reassignment diverged on metal).
    let busxfer = SirStmt::BusXfer {
        device: 0,
        op: "read_reg".into(),
        args: vec![SirExpr::U64(0x76), SirExpr::U64(0xFA)],
        dst: "__bus".into(),
        propagate: true,
        fault_codes: vec!["nak".into()],
        code_dst: None,
        block_rx: None,
    };
    let mut m = module(vec![cell("out", SirType::U32, 0)], vec![]);
    let mut rx = reaction(vec![
        SirStmt::Assign { target: SirPlace::Var("t0".into()), value: SirExpr::U64(7) },
        busxfer,
        SirStmt::Assign { target: SirPlace::Var("out".into()), value: SirExpr::Load("t0".into()) },
    ]);
    rx.id = 1;
    rx.trigger = SirTrigger::EveryNs(100_000_000);
    rx.yields = true;
    rx.disposition = SirDisposition::Retry { max: 3 };
    m.reactions.push(rx);
    let reg = |name: &str, off: u64| SirReg {
        name: name.into(), offset: off, width: 32, access: SirRegAccess::Rw, reset: 0,
    };
    m.devices.push(SirDevice {
        id: 0, name: "i2c0".into(), base_addr: Some(0x4000_3000),
        kind: SirDeviceKind::Generic,
        regs: vec![reg("CR", 0x0), reg("SR", 0x4), reg("SA", 0x8), reg("RA", 0xC), reg("DR", 0x10)],
    });
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);
    assert!(ll.contains("ptr @__rf_1_t0 ; audit A16"), "retry must zero the frame temp:\n{}", ll);
    assert_no_c_isms(&ll);
}

#[test]
fn metal_vector_table_has_no_null_entries() {
    // Audit A19: fault vectors decode via HardFault; reserved slots take the
    // default handler — nothing vectors to address 0.
    let m = module(
        vec![cell("n", SirType::U32, 0)],
        vec![SirStmt::Assign { target: SirPlace::Var("n".into()), value: SirExpr::U64(1) }],
    );
    let ll = LlvmBackend::with_target(Target::MetalNrf52840).emit(&m);
    let table = ll.split("@__vectors").nth(1).expect("vector table");
    let table = table.split("section \".vectors\"").next().unwrap();
    assert!(!table.contains("ptr null"), "no null vectors:\n{}", table);
    assert!(table.matches("ptr @HardFault_Handler").count() >= 4, "fault vectors decode:\n{}", table);
    assert_no_c_isms(&ll);
}
