//! C backend — lowers SIR to a freestanding C source file.
//!
//! Design constraints (§6.2):
//!   - Fixed-width types only (`uint32_t`, `uint8_t`, etc.) — never bare `int`.
//!   - Explicit checked arithmetic (no reliance on signed-overflow UB).
//!   - No C bitfields.
//!   - Explicit barriers where needed.
//!   - No libc beyond what the host target explicitly needs (`stdio.h` for
//!     host_io, `time.h` / `unistd.h` for the `every` timer).
//!
//! Output is a single `.c` file.  The caller invokes `cc` to compile it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;

use crate::backend::Target;
use crate::layer3;
use crate::sir::*;

// ─── Entry point ─────────────────────────────────────────────────────────────

pub struct CBackend {
    buf: String,
    indent: usize,
    target: Target,
    /// device id → MMIO base address (populated at the start of `emit`).
    device_bases: HashMap<usize, u64>,
    /// device id → (register name → absolute MMIO address), for `BusXfer`
    /// lowering that resolves a controller's declared registers by name.
    device_regs: HashMap<usize, HashMap<String, u64>>,
    /// Names of module-level variables (cells + `let`s); used to tell a reaction
    /// temporary (needs a local C declaration) from a global.
    global_vars: HashSet<String>,
    /// Max reaction priority in the module, for the priority-ceiling → BASEPRI
    /// mapping (§5.5).
    max_priority: u8,
    /// §7.4 (audit E6): the 1ms tick self-disarms when only awaits/deadlines
    /// consume it and none is armed.
    tickless: bool,
    /// While emitting a yielding reaction's body on metal, the temps that live
    /// in its static frame struct (§5.2) and the struct's name, so var refs are
    /// rewritten `name` → `__rf_N.name` (they must survive the dispatcher
    /// returning between segments).  Empty/None otherwise.
    frame_vars: HashSet<String>,
    frame_name: Option<String>,
    /// The disposition of the reaction currently being emitted, so a `poll`
    /// timeout (§3.2) inside it routes to the right Layer-2 terminal.  None
    /// outside a reaction body.
    current_disposition: Option<SirDisposition>,
    /// Active `Critical` nesting depth (audit A2): early-exit disposition
    /// terminals emitted inside a critical must restore BASEPRI to the
    /// outermost saved baseline (`__bp_saved_0`) before leaving the reaction,
    /// or the raised mask leaks and permanently silences the masked IRQs.
    critical_depth: usize,
    /// Distinct width-checked-arithmetic shapes used in the module (§4.3); each
    /// gets a `static inline` helper emitted once in the preamble.
    arith_combos: HashSet<(SirArithOp, OverflowMode, u8, bool)>,
    fixed_combos: HashSet<(FixedArithOp, OverflowMode, u8, bool, u8)>,
    /// Ring cell name → (element bytes, capacity), for ring op codegen (§5.3).
    ring_info: HashMap<String, (u8, u32)>,
    /// Buffer cell name → capacity in bytes, for buffer op codegen (§5.3, P7-5a).
    buffer_info: HashMap<String, u32>,
    /// audit B5: array cells — (elem_bits, cap) per array var.
    array_info: HashMap<String, (u32, u32)>,
    /// Pool cell name → (element bytes, capacity), for pool op codegen (§5.3, P7-5b).
    pool_info: HashMap<String, (u8, u32)>,
    /// Yielding-reaction id → its `within <d>` deadline in TIMER2 base ticks
    /// (§4.5/§5.6).  Populated only when a watchdog exists (the reset mechanism);
    /// an overrun sets `__deadline_missed`, which stops the watchdog feed.
    deadline_ticks: HashMap<usize, u32>,
    /// Per-controller contender list (P6-9): reaction ids sharing a bus, sorted by
    /// priority desc.  Populated (entries with ≥2) only when the bus is contended;
    /// then the arbitration (waiter flag + priority grant) is emitted.  A
    /// single-consumer bus keeps the simpler single-owner path byte-for-byte.
    bus_contenders: HashMap<usize, Vec<(usize, u8)>>,
}

impl CBackend {
    pub fn new() -> Self {
        Self::with_target(Target::Host)
    }

    pub fn with_target(target: Target) -> Self {
        CBackend {
            buf: String::new(),
            indent: 0,
            target,
            device_bases: HashMap::new(),
            device_regs: HashMap::new(),
            global_vars: HashSet::new(),
            max_priority: 0,
            tickless: false,
            frame_vars: HashSet::new(),
            frame_name: None,
            current_disposition: None,
            critical_depth: 0,
            arith_combos: HashSet::new(),
            fixed_combos: HashSet::new(),
            ring_info: HashMap::new(),
            buffer_info: HashMap::new(),
            array_info: HashMap::new(),
            pool_info: HashMap::new(),
            deadline_ticks: HashMap::new(),
            bus_contenders: HashMap::new(),
        }
    }

    /// A C reference to a SIR var: prefixed with the current yielding-reaction
    /// frame (`__rf_N.name`) when `name` is one of its cross-yield temps, else
    /// the bare name (function-local or module global).
    fn var_ref(&self, name: &str) -> String {
        match &self.frame_name {
            Some(f) if self.frame_vars.contains(name) => format!("{}.{}", f, name),
            _ => name.to_string(),
        }
    }

    /// nRF52840 has 3 NVIC priority bits; priorities occupy the top 3 bits.
    const PRIO_SHIFT: u8 = 5;

    /// Map an abstract reaction priority (higher = more urgent) to a hardware
    /// BASEPRI/NVIC byte (lower number = more urgent), starting at level 1 so a
    /// ceiling is never 0 (BASEPRI 0 disables masking).  §5.5.
    fn basepri_byte(&self, our_priority: u8) -> u8 {
        // One shared mapping for both printers (audit C6).
        crate::backend::basepri_byte(our_priority, self.max_priority)
    }

    /// Emit a complete C translation unit from a `SirModule` and return it as
    /// a `String`.
    pub fn emit(mut self, module: &SirModule) -> String {
        for dev in &module.devices {
            if let Some(base) = dev.base_addr {
                self.device_bases.insert(dev.id, base);
                let regs = dev.regs.iter().map(|r| (r.name.clone(), base + r.offset)).collect();
                self.device_regs.insert(dev.id, regs);
            }
        }
        for v in &module.vars {
            if let SirType::Ring { elem_bytes, cap } = v.ty {
                self.ring_info.insert(v.name.clone(), (elem_bytes, cap));
            }
            if let SirType::Buffer { bytes } = v.ty {
                self.buffer_info.insert(v.name.clone(), bytes);
            }
            if let SirType::Array { elem_bytes, cap } = v.ty {
                self.array_info.insert(v.name.clone(), ((elem_bytes as u32) * 8, cap));
            }
            if let SirType::Pool { elem_bytes, cap } = v.ty {
                self.pool_info.insert(v.name.clone(), (elem_bytes, cap));
            }
        }
        self.global_vars = module.vars.iter().map(|v| v.name.clone()).collect();
        self.max_priority = module.reactions.iter().map(|r| r.priority).max().unwrap_or(0);
        // P6-9: per-controller contenders, recorded only for contended buses.
        for d in &module.devices {
            let c = bus_contenders(module, d.id);
            if c.len() >= 2 {
                self.bus_contenders.insert(d.id, c);
            }
        }
        self.arith_combos = collect_arith(module);
        self.fixed_combos = collect_fixed(module);
        match self.target {
            Target::Host => {
                self.emit_header(module);
                self.emit_newline();
                self.emit_globals(module);
                self.emit_arith_helpers();
                self.emit_now_helper(module);
                self.emit_newline();
                self.emit_reaction_fns(module);
                self.emit_newline();
                self.emit_main(module);
            }
            Target::MetalNrf52840 => {
                // §4.5/§5.6 — per-reaction `within` deadlines are enforced on
                // metal only when a watchdog exists (the reset mechanism): an
                // overrun stops the feed.  Yielding reactions only — a non-yielding
                // one runs to completion in its ISR and is bounded by construction.
                if module.watchdog_device.is_some() {
                    for r in &module.reactions {
                        if r.yields {
                            if let Some(ns) = r.deadline_ns {
                                let ticks = ns.div_ceil(1_000_000).max(1) as u32; // 1ms TIMER2 base
                                self.deadline_ticks.insert(r.id, ticks);
                            }
                        }
                    }
                }
                self.emit_header_metal(module);
                self.emit_newline();
                self.emit_globals(module);
                self.emit_now_helper(module);
                self.emit_deadline_state();
                // §7.4 (audit E6): tickless gating — legal only when the tick's
                // consumers are awaits/deadlines alone (now() needs the wrap
                // bookkeeping; a watchdog needs the wfi wake cadence).  Computed
                // HERE, before reactions emit, so suspend/arm sites see it.
                self.tickless = !module_uses_now(module)
                    && module.watchdog_device.is_none()
                    && (module.reactions.iter().any(|r| body_has_await(&r.body))
                        || module.reactions.iter().any(|r| r.deadline_ns.is_some()));
                if self.tickless {
                    let cap0 = TICK_TIMER_BASE + 0x040;
                    let cc0 = TICK_TIMER_BASE + 0x540;
                    let intenset = TICK_TIMER_BASE + 0x304;
                    self.line("/* tickless idle (audit E6): the 1ms tick ISR self-disarms when no await");
                    self.line("   is pending and no deadline is armed; arming re-enables it via this. */");
                    self.line("static void __tick_wake(void) {");
                    self.line(&format!("    *(volatile uint32_t *)0x{cap0:08x}UL = 1UL; /* CC[0] = live counter */"));
                    self.line(&format!("    *(volatile uint32_t *)0x{cc0:08x}UL = *(volatile uint32_t *)0x{cc0:08x}UL + {TICK_PERIOD_US}UL; /* next tick 1ms ahead */"));
                    self.line(&format!("    *(volatile uint32_t *)0x{intenset:08x}UL = 0x10000UL; /* INTENSET COMPARE[0] */"));
                    self.line("}");
                    self.emit_newline();
                }
                // P6-9: bus-contention waiter flags as standalone globals, declared
                // before the reaction fns so each reaction's claim-check can see the
                // others' flags (a frame-struct field would be a forward reference).
                if !self.bus_contenders.is_empty() {
                    self.line("/* §5.2 (P6-9) bus-contention waiter flags */");
                    for id in self.bus_grant_order() {
                        self.line(&format!("static volatile uint8_t __bus_waiting_{} = 0U;", id));
                    }
                }
                self.emit_newline();
                self.emit_drive_safe(module);
                self.emit_arith_helpers();
                self.emit_reaction_fns(module);
                self.emit_newline();
                self.emit_metal_startup(module);
            }
        }
        self.buf
    }

    // ── Preamble ─────────────────────────────────────────────────────────────

    fn emit_header(&mut self, module: &SirModule) {
        // Conditionally include host-only headers.  The scans must recurse into
        // nested statements: after cell analysis, intrinsics / `exit` can be
        // wrapped inside `Critical` (and `If`) bodies, so a top-level-only scan
        // would miss required includes and emit C that won't compile.
        let needs_stdio = module
            .reactions
            .iter()
            .any(|r| any_stmt(&r.body, &stmt_uses_stdio));
        let needs_timer = module.reactions.iter().any(|r| {
            matches!(r.trigger, SirTrigger::EveryNs(_))
        }) || module_uses_now(module); // `now()` needs the host monotonic clock (§4.5)
        let needs_exit = module
            .reactions
            .iter()
            .any(|r| any_stmt(&r.body, &|s| matches!(s, SirStmt::Exit(_))));

        self.line("/* Generated by silicac — do not edit.  §6.2 freestanding-C subset. */");
        // Request POSIX.1-2008 when we use nanosleep / clock_gettime / struct
        // timespec.  This must appear before any system header.
        if needs_timer {
            self.line("#define _POSIX_C_SOURCE 200809L");
        }
        self.line("#include <stdint.h>");

        // Audit A15: the __host_io_print helper below is emitted under
        // `needs_stdio || needs_timer` but uses fwrite/stdout — the include
        // must match the helper's gate, or a timer-only host program fails cc.
        if needs_stdio || needs_timer {
            self.line("#include <stdio.h>");
        }
        if needs_timer {
            self.line("#include <time.h>");
        }
        if needs_exit {
            self.line("#include <stdlib.h>");
        }
        if needs_stdio || needs_timer {
            self.line("");
            self.line("/* host_io intrinsic — §7.1 mock device */");
            self.line("static void __host_io_print(const uint8_t *s, uint32_t len) {");
            self.line("    /* fwrite/size_t are C library interface types, not SIR types (§6.2) */");
            self.line("    fwrite(s, 1U, (size_t)len, stdout);");
            self.line("}");
        }
        if needs_timer {
            self.line("");
            self.line("/* nanosleep helper — C library wrapper; time_t/long are POSIX interface types */");
            self.line("static void __host_sleep_ns(uint64_t ns) {");
            self.line("    struct timespec __ts;");
            self.line("    __ts.tv_sec  = (time_t)(ns / UINT64_C(1000000000));");
            self.line("    __ts.tv_nsec = (long)(ns % UINT64_C(1000000000));");
            self.line("    nanosleep(&__ts, (struct timespec *)0);");
            self.line("}");
            self.line("");
            self.line("/* monotonic-time helper — host target; §4.5/D15 fixed-rate scheduling */");
            self.line("static uint64_t __get_mono_ns(void) {");
            self.line("    struct timespec __ts;");
            self.line("    clock_gettime(CLOCK_MONOTONIC, &__ts);");
            self.line("    /* tv_sec/tv_nsec: POSIX interface types, cast to fixed-width (§6.2) */");
            self.line("    return (uint64_t)__ts.tv_sec * UINT64_C(1000000000)");
            self.line("         + (uint64_t)__ts.tv_nsec;");
            self.line("}");
        }
    }

    // ── Global variables (cells) ──────────────────────────────────────────────

    fn emit_globals(&mut self, module: &SirModule) {
        if module.vars.is_empty() {
            return;
        }
        self.line("/* program variables and cells */");
        // On metal, cells are touched by ISRs and must not be optimized away or
        // cached — emit them volatile (and it keeps the boot-test observable).
        let qualifier = if self.target == Target::MetalNrf52840 { "static volatile" } else { "static" };
        for var in &module.vars {
            // A bounded ring (§5.3): backing array + head/tail/count, counted in
            // the static RAM budget via SirType::Ring::byte_size.
            if let SirType::Ring { elem_bytes, cap } = var.ty {
                let elem = SirType::ring_elem_ctype(elem_bytes);
                self.line(&format!(
                    "{q} {e} __ring_{n}_buf[{c}]; {q} uint32_t __ring_{n}_head = 0, __ring_{n}_tail = 0, __ring_{n}_count = 0; /* ring<{e},{c}> */",
                    q = qualifier, e = elem, n = var.name, c = cap
                ));
                continue;
            }
            // A bounded byte buffer (§5.3, P7-5a): a fixed backing array, counted
            // in the static RAM budget via SirType::Buffer::byte_size.
            if let SirType::Buffer { bytes } = var.ty {
                self.line(&format!(
                    "{q} uint8_t __buf_{n}[{c}]; /* buffer<{c}> */",
                    q = qualifier, n = var.name, c = bytes
                ));
                continue;
            }
            // `array<T, N>` (§5.3, audit B5): a typed backing store, counted in
            // the static RAM budget via SirType::byte_size.
            if let SirType::Array { elem_bytes, cap } = var.ty {
                let elem = SirType::ring_elem_ctype(elem_bytes);
                self.line(&format!(
                    "{q} {e} __arr_{n}[{c}]; /* array<{e},{c}> */",
                    q = qualifier, e = elem, n = var.name, c = cap.max(1)
                ));
                continue;
            }
            // A bounded pool (§5.3, P7-5b): slot array + per-slot used flags + an
            // allocated count, all counted in the static RAM budget.
            if let SirType::Pool { elem_bytes, cap } = var.ty {
                let elem = SirType::ring_elem_ctype(elem_bytes);
                self.line(&format!(
                    "{q} {e} __pool_{n}_slot[{c}]; {q} uint8_t __pool_{n}_used[{c}]; {q} uint32_t __pool_{n}_count = 0; /* pool<{e},{c}> */",
                    q = qualifier, e = elem, n = var.name, c = cap
                ));
                continue;
            }
            let c_ty = var.ty.c_type();
            // Audit A11: a signed cell's folded-negative init (64-bit raw two's
            // complement) prints as its signed decimal at the declared width —
            // `int32_t t = -1;`, not an overflowing u64 literal.
            let c_init = match (var.ty.scalar_bits_signed(), &var.init) {
                (Some((w, true)), SirExpr::U64(n)) => {
                    let masked = if w >= 64 { *n } else { *n & ((1u64 << w) - 1) };
                    let v = if w >= 64 {
                        masked as i64
                    } else if (masked >> (w - 1)) & 1 == 1 {
                        (masked | !((1u64 << w) - 1)) as i64
                    } else {
                        masked as i64
                    };
                    format!("{v}")
                }
                _ => expr_to_c_literal(&var.init),
            };
            let comment = if var.is_cell { " /* cell */" } else { "" };
            let decl = format!("{} {} {} = {};{}", qualifier, c_ty, var.name, c_init, comment);
            self.line(&decl);
        }
        self.emit_newline();
    }

    // Emit the `static inline` helpers for every width-checked arithmetic shape
    // used in the module (§4.3 / SIL-004).
    fn emit_arith_helpers(&mut self) {
        if self.arith_combos.is_empty() && self.fixed_combos.is_empty() {
            return;
        }
        let mut combos: Vec<_> = self.arith_combos.iter().copied().collect();
        combos.sort_by_key(|(op, mode, w, s)| (*w, *s as u8, *op as u8, *mode as u8));
        self.line("/* §4.3 width-checked integer arithmetic (SIL-004): plain +/-/* trap on */");
        self.line("/* overflow; `+%`-family wrap, `+|`-family saturate, at the target width. */");
        // The trap helper is shared by integer arith and fixed mul/div (div-by-
        // zero and out-of-range results both trap to safe-state).
        let fixed_needs_trap = self
            .fixed_combos
            .iter()
            .any(|(op, m, ..)| *op == FixedArithOp::Div || *m == OverflowMode::Trap);
        if combos.iter().any(|(_, m, _, _)| *m == OverflowMode::Trap) || fixed_needs_trap {
            match self.target {
                Target::MetalNrf52840 => {
                    self.line("static void __silica_overflow_trap(void) {");
                    self.line("    __enter_safe_state(3U, 0U, 0U, 0U); /* overflow trap (§4.3, audit A6) */");
                    self.line("}");
                }
                Target::Host => {
                    self.line("static void __silica_overflow_trap(void) { __builtin_trap(); }");
                }
            }
        }
        for (op, mode, w, s) in combos {
            self.line(&arith_helper_def(op, mode, w, s));
        }
        // Fixed-point multiply/divide helpers (§4.3, P0-3c).
        let mut fixed: Vec<_> = self.fixed_combos.iter().copied().collect();
        fixed.sort_by_key(|(op, mode, w, s, f)| (*w, *s as u8, *op as u8, *mode as u8, *f));
        for (op, mode, w, s, f) in fixed {
            self.line(&fixed_helper_def(op, mode, w, s, f));
        }
        self.emit_newline();
    }

    /// Emit `__now_ns()` (§4.5) backing the `now()` expression, when used.  Host
    /// reads the POSIX monotonic clock; metal returns a TIMER2-driven uptime
    /// counter (1 ms resolution — the reactive scheduling granularity).
    fn emit_now_helper(&mut self, module: &SirModule) {
        if !module_uses_now(module) {
            return;
        }
        match self.target {
            Target::Host => {
                self.line("/* now() — current time, ns (§4.5) */");
                self.line("static uint64_t __now_ns(void) { return __get_mono_ns(); }");
            }
            Target::MetalNrf52840 => {
                // P6-6: `now()` reads the live 1 MHz TIMER2 counter (µs resolution)
                // via a CAPTURE channel, extended to 64 bits by a software wrap
                // high word the 1 ms tick maintains.  `__tick_last` is the previous
                // tick's counter sample (wrap detection); both are advanced by
                // `TIMER2_IRQHandler`.  Replaces the SysTick `__uptime_ns` (1 ms).
                let cap = TICK_TIMER_BASE + 0x040 + 4; // TASKS_CAPTURE[1]
                let cc = TICK_TIMER_BASE + 0x540 + 4; // CC[1]
                self.line("/* now() — live 1us TIMER2 counter + software wrap high word (§4.5/P6-6) */");
                self.line("static volatile uint32_t __now_high = 0U; /* counter wraps (each = 2^32 us) */");
                self.line("static volatile uint32_t __tick_last = 0U; /* prev tick counter (wrap detect) */");
                // Audit A7: the unsynchronised read had a torn window around
                // the 2^32 µs wrap (~71.6 min) — new-lo/old-high jumped time
                // back ~71 min (or forward, the other tear).  Seqlock read
                // (hi / lo / re-check hi, retry on change) + pending-wrap
                // inference: if the captured counter is below the last tick
                // sample, the counter wrapped but the (lowest-priority) 1 ms
                // tick hasn't bumped `__now_high` yet — account for it locally.
                self.line("static uint64_t __now_ns(void) {");
                self.indent += 1;
                self.line("uint32_t __hi, __lo, __last;");
                self.line("do { /* seqlock (audit A7) */");
                self.line("    __hi = __now_high;");
                self.line("    __last = __tick_last;");
                self.line(&format!("    *(volatile uint32_t *)0x{:08x}UL = 1UL; /* TASKS_CAPTURE[1] */", cap));
                self.line(&format!("    __lo = *(volatile uint32_t *)0x{:08x}UL; /* CC[1] (live us) */", cc));
                self.line("} while (__hi != __now_high);");
                self.line("if (__lo < __last) { __hi++; } /* wrap seen before the tick bumped it */");
                self.line("return (((uint64_t)__hi << 32) | (uint64_t)__lo) * UINT64_C(1000); /* us -> ns */");
                self.indent -= 1;
                self.line("}");
            }
        }
        self.emit_newline();
    }

    /// Declare the per-reaction `within`-deadline countdowns + the shared
    /// `__deadline_missed` flag (§4.5/§5.6).  Referenced by the trigger fns
    /// (arm), the TIMER2 tick handler (decrement), and the idle loop (gate the feed).
    fn emit_deadline_state(&mut self) {
        if self.deadline_ticks.is_empty() {
            return;
        }
        self.line("/* §4.5/§5.6 `within` deadline countdowns (TIMER2 ticks); overrun stops the watchdog feed */");
        let mut ids: Vec<usize> = self.deadline_ticks.keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            self.line(&format!("static volatile uint32_t __deadline_{} = 0U;", id));
        }
        self.line("static volatile uint32_t __deadline_missed = 0U;");
    }

    // ── Reaction functions ────────────────────────────────────────────────────

    fn emit_reaction_fns(&mut self, module: &SirModule) {
        for reaction in &module.reactions {
            self.emit_reaction_fn(reaction);
            self.emit_newline();
        }
    }

    fn emit_reaction_fn(&mut self, reaction: &SirReaction) {
        let fn_name = reaction_fn_name(reaction.id);
        let comment = trigger_comment(&reaction.trigger);
        // On metal a yielding reaction lowers to an IRQ-driven segment state
        // machine (§5.2): it suspends on each bus transaction so the scheduler
        // runs other work, and the bus-completion IRQ resumes it.  This replaces
        // the earlier bounded busy-wait, which could not interleave.
        // A bus transaction OR an `await` (P6-5) makes the reaction suspend, so it
        // lowers to the IRQ-driven segment state machine: bus segments resume on
        // the bus IRQ, await segments on the TIMER2 tick.
        if self.target == Target::MetalNrf52840 && (reaction.yields || body_has_await(&reaction.body)) {
            self.emit_yielding_reaction_metal(reaction, &fn_name, &comment);
            return;
        }
        self.line(&format!("/* {} */", comment));
        self.line(&format!("static void {}(void) {{", fn_name));
        self.indent += 1;
        if self.target == Target::MetalNrf52840 {
            self.line(&format!("__trace(1U, {}U); /* trace ring: fire (audit E4) */", reaction.id));
        }
        // Declare reaction-local temporaries (`__busN`, `__rN`, op-inlining
        // `__argN`, …) that the sim keeps in its activation frame; globals
        // (cells / module `let`s) are declared module-wide already.
        // Audit A4: sized from the resolver's recorded local types — a
        // 64-bit local (`instant`, `u64`) used to be silently truncated.
        // Audit A15: emitted for the HOST target too — it never declared
        // reaction locals at all, so a host `cc` build of any program with a
        // reaction-local `let` failed to compile (latent: host runs via --sim).
        let ltypes: std::collections::HashMap<&str, &SirType> =
            reaction.locals.iter().map(|(n, t)| (n.as_str(), t)).collect();
        for name in self.collect_reaction_temps(reaction) {
            self.line(&format!("{} {} = 0;", local_c_type(ltypes.get(name.as_str()).copied()), name));
        }
        // A non-yielding reaction can still fault via a `poll` timeout (§3.2); if
        // so, give it the fault flag + Layer-2 disposition (a `retry` disposition
        // wraps the body in a bounded loop, as the yielding path does).
        let has_poll = self.target == Target::MetalNrf52840 && body_has_poll(&reaction.body);
        if has_poll {
            self.line("uint8_t __faulted = 0U;");
            self.current_disposition = Some(reaction.disposition);
            let is_retry = matches!(reaction.disposition, SirDisposition::Retry { .. });
            if is_retry {
                self.line("for (uint32_t __retry = 0U; ; __retry++) {");
                self.indent += 1;
                self.line("__faulted = 0U;");
                // Audit A16: each attempt starts with fresh locals (sim parity).
                for name in self.collect_reaction_temps(reaction) {
                    self.line(&format!("{name} = 0;"));
                }
            }
            for stmt in &reaction.body {
                self.emit_stmt(stmt);
            }
            if is_retry {
                self.line("return; /* clean completion exits the retry loop */");
                self.indent -= 1;
                self.line("}");
            }
            self.current_disposition = None;
        } else {
            for stmt in &reaction.body {
                self.emit_stmt(stmt);
            }
        }
        self.indent -= 1;
        self.line("}");
    }

    /// Lower a yielding reaction to an IRQ-driven segment state machine (§5.2).
    /// The flat body is split at each top-level `BusXfer` into segments held in a
    /// static frame (`__rf_N`: segment state + retry counter + fault flag + every
    /// cross-yield temp — these must survive the dispatcher returning, so they
    /// live in the frame, not on the C stack).  Each transaction kicks the
    /// controller, enables its completion IRQ, and **returns**; the scheduler
    /// runs other reactions while it is in flight, and the bus IRQ handler
    /// re-enters the dispatcher at the next segment, which reads the result and
    /// continues.  A wedged bus never resumes, so the reaction stays in flight
    /// and the watchdog catches it (§5.6) — matching the simulator's `Hang`.
    fn emit_yielding_reaction_metal(&mut self, reaction: &SirReaction, fn_name: &str, comment: &str) {
        let n = reaction.id;
        let frame = format!("__rf_{}", n);

        // Segment the body at each top-level suspend point — a BusXfer (resumed by
        // the bus IRQ) or an `await` (resumed by the TIMER2 tick, P6-5).  Both are hoisted
        // to the top level by the resolver; a critical cannot span one.
        let segs = crate::backend::split_segments(&reaction.body);

        let has_await = body_has_await(&reaction.body);

        // Frame struct: dispatcher state + retry/fault + every cross-yield temp.
        // An await-suspending reaction also carries `__await` (1 = currently
        // suspended on an await, so the TIMER2 tick — not the bus IRQ — resumes it) and
        // `__await_deadline` (its `within` countdown, separate from the watchdog).
        let temps = self.collect_reaction_temps(reaction);
        // Audit A4: frame members sized from the recorded local types — a
        // 64-bit temp crossing a yield (`let t0 = now()` before a suspension)
        // used to be silently truncated to 32 bits.
        let ltypes: std::collections::HashMap<&str, &SirType> =
            reaction.locals.iter().map(|(n, t)| (n.as_str(), t)).collect();
        self.line(&format!("/* {} — IRQ-driven yielding reaction (§5.2) */", comment));
        self.line("static volatile struct {");
        self.indent += 1;
        self.line("uint32_t __state;   /* 0 = idle/ready; s = awaiting segment s's resume */");
        self.line("uint32_t __retry;");
        self.line("uint8_t  __faulted;");
        if has_await {
            self.line("uint8_t  __await;          /* 1 = suspended on an await (the TIMER2 tick resumes) */");
            self.line("uint32_t __await_deadline; /* await `within` countdown (TIMER2 ticks) */");
        }
        for t in &temps {
            self.line(&format!("{} {};", local_c_type(ltypes.get(t.as_str()).copied()), t));
        }
        self.indent -= 1;
        self.line(&format!("}} {} = {{0}};", frame));

        // Rewrite body var refs to frame members while emitting the dispatcher.
        self.frame_name = Some(frame.clone());
        self.frame_vars = temps.iter().cloned().collect();

        self.line(&format!("static void __react_{}_run(void) {{", n));
        self.indent += 1;
        self.line(&format!("switch ({}.__state) {{", frame));
        self.indent += 1;
        self.line(&format!("case 0U: __trace(1U, {n}U); {f}.__retry = 0U; {f}.__faulted = 0U; goto __seg_{n}_0;", f = frame, n = n));
        for s in 1..segs.len() {
            self.line(&format!("case {s}U: goto __seg_{n}_{s};", s = s, n = n));
        }
        self.line("default: return;");
        self.indent -= 1;
        self.line("}");

        for (i, (pre, xfer)) in segs.iter().enumerate() {
            // Segment label (labels sit at the dispatcher's brace level).
            self.indent -= 1;
            self.line(&format!("__seg_{}_{}:", n, i));
            self.indent += 1;
            // A resumed segment first reads the prior suspend point's result.
            // For an `await` (P6-5): re-evaluate the condition — resume on success,
            // fault on the elapsed `within` budget, else stay suspended.
            if i >= 1 {
                if let Some(SirStmt::Await { cond, .. }) = segs[i - 1].1 {
                    let c = self.emit_expr(cond);
                    self.line(&format!("if ({}) {{ {f}.__await = 0U; }} /* await resolved → resume (§5.2) */", c, f = frame));
                    self.line(&format!("else if ({f}.__await_deadline == 0U) {{ {f}.__faulted = 1U; {f}.__await = 0U;", f = frame));
                    self.indent += 1;
                    self.emit_disposition_frame(reaction.disposition, &frame, n);
                    self.indent -= 1;
                    self.line("}");
                    self.line("else { return; /* await still pending — wait for the next tick (§5.2) */ }");
                }
                if let Some(SirStmt::BusXfer { device, op, dst, propagate, code_dst, fault_codes, block_rx, .. }) = segs[i - 1].1 {
                    // P6-9: a granted waiter re-enters here — if it was waiting
                    // (never kicked), retry the kick of the prior segment now that
                    // the bus is free, instead of decoding a result that never came.
                    if self.bus_contenders.contains_key(device) {
                        self.line(&format!(
                            "if (__bus_waiting_{n}) {{ __bus_waiting_{n} = 0U; goto __kick_{n}_{p}; }} /* bus granted → retry kick (§5.2/P6-9) */",
                            n = n, p = i - 1
                        ));
                    }
                    let dref = self.var_ref(dst);
                    if let Some(code) = code_dst {
                        // `match` over the result (§4.4/D14): decode the outcome
                        // into the frame's code var; the following match if-chain
                        // dispatches on it — no disposition here (every outcome,
                        // including each fault, is handled by an arm or `_`).
                        let cref = self.var_ref(code);
                        for l in self.emit_bus_resume_match_metal(*device, op, &dref, &cref, fault_codes, &frame) {
                            self.line(&l);
                        }
                    } else {
                        for l in self.emit_bus_resume_metal(*device, op, &dref, &frame, block_rx) {
                            self.line(&l);
                        }
                        if *propagate {
                            self.line(&format!("if ({}.__faulted) {{", frame));
                            self.indent += 1;
                            self.emit_disposition_frame(reaction.disposition, &frame, n);
                            self.indent -= 1;
                            self.line("}");
                        }
                    }
                }
            }
            for &stmt in pre.iter() {
                self.emit_stmt(stmt);
            }
            // Terminate the segment: kick the next transaction (suspend on the
            // bus), arm the await (suspend until the TIMER2 tick), or, on the tail segment,
            // complete and become ready to fire again.
            if let Some(SirStmt::BusXfer { device, op, args, block_rx, .. }) = xfer {
                if self.bus_contenders.contains_key(device) {
                    // P6-9 contended bus: claim only if free + no higher-priority
                    // waiter; else record as a waiter and suspend.  The `__kick`
                    // label is the re-entry point a grant jumps back to.
                    //
                    // Audit A3: the whole claim→kick→owner-assign (or the waiter
                    // record) runs under a BASEPRI ceiling at the contenders' max
                    // priority — contenders execute in different-priority ISRs, so
                    // an unmasked check-then-kick is a TOCTOU race (a preemptor
                    // could claim and kick between them, and the resumed loser
                    // would corrupt the in-flight programming).  `BASEPRI_MAX`
                    // (conditional raise) so a tighter outer mask is never
                    // loosened; both exits restore the saved mask before return.
                    let claim = self.bus_claim_cond(*device, n);
                    let ceiling = self
                        .bus_contenders[device]
                        .iter()
                        .map(|&(_, p)| p)
                        .max()
                        .unwrap_or(0);
                    let bp = self.basepri_byte(ceiling);
                    self.line(&format!("__kick_{}_{}: ;", n, i));
                    self.line(&format!("{{ /* bus-claim critical: ceiling {} (BASEPRI_MAX 0x{:02x}; audit A3) */", ceiling, bp));
                    self.indent += 1;
                    self.line("uint32_t __bp_bus = __get_BASEPRI();");
                    self.line(&format!("__set_BASEPRI_MAX(0x{:02x}U);", bp));
                    self.line("__ISB();");
                    self.line(&format!("if ({}) {{", claim));
                    self.indent += 1;
                    for l in self.emit_bus_kick_metal(*device, op, args, n, block_rx) {
                        self.line(&l);
                    }
                    self.line(&format!("__bus_waiting_{} = 0U;", n));
                    self.line(&format!("{}.__state = {}U;", frame, i + 1));
                    self.line("__DMB();");
                    self.line("__set_BASEPRI(__bp_bus);");
                    self.line("return; /* claimed the bus (§5.2/P6-9) */");
                    self.indent -= 1;
                    self.line("} else {");
                    self.indent += 1;
                    self.line(&format!("__bus_waiting_{} = 1U;", n));
                    self.line(&format!("{}.__state = {}U;", frame, i + 1));
                    self.line("__DMB();");
                    self.line("__set_BASEPRI(__bp_bus);");
                    self.line("return; /* bus busy — wait for a grant (§5.2/P6-9) */");
                    self.indent -= 1;
                    self.line("}");
                    self.indent -= 1;
                    self.line("}");
                } else {
                    for l in self.emit_bus_kick_metal(*device, op, args, n, block_rx) {
                        self.line(&l);
                    }
                    self.line(&format!("{}.__state = {}U;", frame, i + 1));
                    self.line("return; /* suspend on the bus (§5.2) */");
                }
            } else if let Some(SirStmt::Await { within_ns, .. }) = xfer {
                // §5.2 (P6-5) — arm the `within` countdown (1ms TIMER2 ticks) and
                // suspend; the TIMER2 tick re-enters the dispatcher to re-check the cond.
                let ticks = within_ns.div_ceil(1_000_000).max(1);
                self.line(&format!("{f}.__await = 1U; {f}.__await_deadline = {t}U; {f}.__state = {s}U;", f = frame, t = ticks, s = i + 1));
                if self.tickless {
                    self.line("__tick_wake(); /* tickless (audit E6): re-arm the 1ms tick for this await */");
                }
                self.line("return; /* suspend on await (§5.2) */");
            } else {
                self.line(&format!("{}.__state = 0U; /* complete; ready to fire again */", frame));
                self.line("return;");
            }
        }
        self.indent -= 1;
        self.line("}");

        self.frame_name = None;
        self.frame_vars.clear();

        // Trigger entry (TIMER2 tick/GPIOTE/main): coalesce a re-fire that arrives
        // while a prior activation is still in flight (§5.1), as the sim does.
        self.line(&format!("void {}(void) {{", fn_name));
        self.indent += 1;
        // §5.1/D02 overflow policy when a re-fire arrives still-in-flight.  With a
        // single pending slot and no event payload, coalesce and drop-newest both
        // drop the re-fire; `fault` drives the system to its safe state.
        match reaction.overflow {
            SirOverflow::Coalesce => {
                self.line(&format!("if ({}.__state != 0U) return; /* coalesce: still in flight (§5.1) */", frame));
            }
            SirOverflow::DropNewest => {
                self.line(&format!("if ({}.__state != 0U) return; /* drop-newest: still in flight (§5.1/D02) */", frame));
            }
            SirOverflow::Fault => {
                self.line(&format!("if ({}.__state != 0U) {{ /* fault: event overflow (§5.1/D02) */", frame));
                self.indent += 1;
                self.line("__enter_safe_state(5U, 0U, 0U, 0U); /* event overflow → safe (§5.1/D02, audit A6) */");
                self.indent -= 1;
                self.line("}");
            }
        }
        // §4.5/§5.6 — arm this activation's `within` deadline (in TIMER2 ticks);
        // if it is still in flight when the countdown elapses, it overran.
        if let Some(ticks) = self.deadline_ticks.get(&n).copied() {
            self.line(&format!("__deadline_{} = {}U; /* arm `within` deadline (§4.5) */", n, ticks));
            if self.tickless {
                self.line("__tick_wake(); /* tickless (audit E6) */");
            }
        }
        self.line(&format!("__react_{}_run();", n));
        self.indent -= 1;
        self.line("}");
    }

    /// Layer-2 disposition at a resumed segment's propagated fault (§4.4/§5.4),
    /// the frame-state counterpart of `emit_disposition_terminal`.
    fn emit_disposition_frame(&mut self, disp: SirDisposition, frame: &str, n: usize) {
        if !matches!(disp, SirDisposition::Safe) {
            self.emit_basepri_unwind(); // audit A2 — see emit_basepri_unwind
        }
        match disp {
            SirDisposition::Retry { max } => {
                // Re-run from segment 0 (re-kicks the first transaction) without
                // resetting `__retry` (only a fresh fire, case 0, resets it).
                // Audit A16: zero the frame temps first — the sim clears locals
                // on retry (a re-run reads fresh state), so a stale temp read
                // before reassignment diverged on the metal retry path.
                let mut temps: Vec<&String> = self.frame_vars.iter().collect();
                temps.sort();
                let clears: String = temps
                    .iter()
                    .map(|t| format!("{frame}.{t} = 0; "))
                    .collect();
                self.line(&format!(
                    "if ({f}.__retry < {max}U) {{ {f}.__retry++; {f}.__faulted = 0U; {clears}goto __seg_{n}_0; }} /* audit A16: fresh locals */",
                    f = frame, max = max, n = n
                ));
                self.line("__enter_safe_state(6U, 0U, 0U, 0U); /* retries exhausted → Layer 3 (audit A8) */");
                let _ = frame;
            }
            SirDisposition::Skip => {
                self.line("__trace(2U, 0xFFFFFFFFU); /* trace ring: skip disposition (audit E4) */");
                self.line(&format!("{}.__state = 0U; return; /* skip: drop this activation */", frame))
            }
            SirDisposition::Safe => {
                self.line("__enter_safe_state(4U, 0U, 0U, 0U); /* safe disposition (§5.6, audit A6) */");
            }
            SirDisposition::Escalate => {
                // Audit A8: escalate now actually reaches Layer 3 (was a frame
                // reset + return — behaviorally `skip`, without even a trace).
                self.line("__enter_safe_state(6U, 0U, 0U, 0U); /* escalate → Layer 3 (§4.4, audit A8) */");
            }
        }
    }

    /// Reaction-local temporaries: every `SirPlace::Var` assignment target and
    /// `BusXfer` destination that is not a module-level global, in first-seen
    /// order (deduped).
    fn collect_reaction_temps(&self, reaction: &SirReaction) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        self.collect_temps_in(&reaction.body, &mut seen, &mut out);
        out
    }

    /// Recurse over a statement list (including `If`/`Critical` bodies) adding
    /// each non-global `Var` assignment target and `BusXfer` destination.
    fn collect_temps_in(&self, stmts: &[SirStmt], seen: &mut HashSet<String>, out: &mut Vec<String>) {
        for stmt in stmts {
            match stmt {
                SirStmt::Assign { target: SirPlace::Var(name), .. } => self.add_temp(name, seen, out),
                SirStmt::RingPop { dst, .. } => self.add_temp(dst, seen, out),
                SirStmt::PoolAlloc { dst, .. } => self.add_temp(dst, seen, out),
                SirStmt::BusXfer { dst, code_dst, .. } => {
                    self.add_temp(dst, seen, out);
                    if let Some(code) = code_dst {
                        self.add_temp(code, seen, out);
                    }
                }
                SirStmt::If { then, .. } => self.collect_temps_in(then, seen, out),
                SirStmt::For { var, body, .. } => {
                    self.add_temp(var, seen, out);
                    self.collect_temps_in(body, seen, out);
                }
                SirStmt::Critical { body, .. } => self.collect_temps_in(body, seen, out),
                _ => {}
            }
        }
    }

    fn add_temp(&self, name: &str, seen: &mut HashSet<String>, out: &mut Vec<String>) {
        if !self.global_vars.contains(name) && seen.insert(name.to_string()) {
            out.push(name.to_string());
        }
    }

    /// Resolve a bus controller's CR/SR/SA/RA/DR MMIO addresses (declared by
    /// name), or an `#error` line if the device has no base or is missing one.
    fn bus_regs_metal(&self, device: usize) -> Result<(u64, u64, u64, u64, u64), String> {
        let regs = self
            .device_regs
            .get(&device)
            .ok_or_else(|| format!("#error \"bus controller device {} has no MMIO base\"", device))?;
        let a = |name: &str| regs.get(name).copied();
        match (a("CR"), a("SR"), a("SA"), a("RA"), a("DR")) {
            (Some(cr), Some(sr), Some(sa), Some(ra), Some(dr)) => Ok((cr, sr, sa, ra, dr)),
            _ => Err(format!(
                "#error \"bus controller device {} is missing a CR/SR/SA/RA/DR register\"",
                device
            )),
        }
    }

    /// The controller's optional CNT (block length) register (audit B6).
    fn bus_cnt_reg(&self, device: usize) -> Option<u64> {
        self.device_regs.get(&device).and_then(|r| r.get("CNT")).copied()
    }

    /// Kick a `read_reg`/`write_reg` transaction over the controller's declared
    /// registers and enable its completion IRQ; the caller then suspends (sets
    /// the next state and returns).  Mirrors the write side of the simulator's
    /// bus servicing.  `n` is the owning reaction id (recorded in `__bus_owner`).
    /// The C condition under which reaction `n` may claim contended controller
    /// `device` (P6-9): the bus is free AND no strictly-higher-priority contender
    /// is already waiting (priority arbitration; ties favour the running reaction).
    fn bus_claim_cond(&self, device: usize, n: usize) -> String {
        let contenders = &self.bus_contenders[&device];
        let n_pri = contenders.iter().find(|(id, _)| *id == n).map(|(_, p)| *p).unwrap_or(0);
        let mut cond = "__bus_owner == -1".to_string();
        for (id, p) in contenders {
            if *id != n && *p > n_pri {
                cond.push_str(&format!(" && !__bus_waiting_{}", id));
            }
        }
        cond
    }

    /// Reaction ids that contend for any bus, highest-priority first (P6-9) — the
    /// order the bus IRQ grants a freed bus to a waiter.
    fn bus_grant_order(&self) -> Vec<usize> {
        let mut all: Vec<(usize, u8)> = Vec::new();
        for v in self.bus_contenders.values() {
            for &(id, p) in v {
                if !all.iter().any(|(i, _)| *i == id) {
                    all.push((id, p));
                }
            }
        }
        all.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        all.into_iter().map(|(id, _)| id).collect()
    }

    fn emit_bus_kick_metal(&self, device: usize, op: &str, args: &[SirExpr], n: usize, block_rx: &Option<(String, Box<SirExpr>)>) -> Vec<String> {
        let (cr, _sr, sa, ra, dr) = match self.bus_regs_metal(device) {
            Ok(t) => t,
            Err(e) => return vec![e],
        };
        let is_read = op == "read_reg" || op == "read_block";
        if !is_read && op != "write_reg" {
            return vec![format!("#error \"unsupported bus op '{}' (expected read_reg/write_reg/read_block)\"", op)];
        }
        // read_reg(addr, reg); write_reg(addr, reg, val).
        let addr_arg = args.first().map(|a| self.emit_expr(a)).unwrap_or_else(|| "0U".into());
        let reg_arg = args.get(1).map(|a| self.emit_expr(a)).unwrap_or_else(|| "0U".into());
        let val_arg = args.get(2).map(|a| self.emit_expr(a));

        let mut out = vec![format!("/* bus {} → kick + arm completion IRQ (§3.5/§5.2) */", op)];
        out.push(format!("*(volatile uint32_t *)0x{:08x}UL = (uint32_t)({}); /* SA */", sa, addr_arg));
        out.push(format!("*(volatile uint32_t *)0x{:08x}UL = (uint32_t)({}); /* RA */", ra, reg_arg));
        if let Some(val) = &val_arg {
            out.push(format!("*(volatile uint32_t *)0x{:08x}UL = (uint32_t)({}); /* DR (write) */", dr, val));
        }
        // §3.5/SIL-003 (audit B6): a block read programs the controller's CNT
        // with the byte count before the kick (0 = single word).
        if let Some((_, len)) = block_rx {
            if let Some(cnt) = self.bus_cnt_reg(device) {
                out.push(format!(
                    "*(volatile uint32_t *)0x{:08x}UL = (uint32_t)({}); /* CNT (block, audit B6) */",
                    cnt,
                    self.emit_expr(len)
                ));
            } else {
                out.push(format!("#error \"bus controller device {} has no CNT register for a block read (audit B6)\"", device));
            }
        }
        out.push("__DMB(); /* arm: SA/RA/DR committed before the CR kick */".into());
        let cr_kick = if is_read { "__I2C_CR_START | __I2C_CR_DIR_RD" } else { "__I2C_CR_START" };
        out.push(format!("*(volatile uint32_t *)0x{:08x}UL = ({}); /* CR: kick */", cr, cr_kick));
        // DSB so the kick is committed before its completion IRQ is enabled (P1-1).
        out.push("__DSB();".into());
        out.push(format!("__bus_owner = (int32_t){}; /* this reaction now owns the bus */", n));
        // Discard any stale completion-IRQ pending from the *previous* transaction (the
        // controller's IRQ line is level) before arming this one, else the fresh kick would
        // immediately re-take the prior pending and resume before this transfer completes
        // (audit P3-1 — without this a yielding `every` reaction fires only once on metal).
        out.push("__bus_irq_clear_pending();".into());
        out.push("__bus_irq_enable();".into());
        out
    }

    /// Read a completed transaction's result at the resumed segment: success →
    /// `dst` from DR (reads) or 0 (writes); a `done`-with-error or a non-`done`
    /// wake sets the frame's fault flag.  Mirrors the sim's bus outcome.
    fn emit_bus_resume_metal(&self, device: usize, op: &str, dst: &str, frame: &str, block_rx: &Option<(String, Box<SirExpr>)>) -> Vec<String> {
        let (_cr, sr, _sa, _ra, dr) = match self.bus_regs_metal(device) {
            Ok(t) => t,
            Err(e) => return vec![e],
        };
        let is_read = op == "read_reg";
        let mut out = vec!["{ /* bus completion: read result (§5.2) */".into()];
        out.push(format!("    uint32_t __sr = *(volatile uint32_t *)0x{:08x}UL; /* SR */", sr));
        // §3.5/SIL-003 (audit B6): a block read drains the controller's FIFO
        // into the buffer in ONE completion — n bounded by the buffer's cap.
        if let Some((buf, len)) = block_rx {
            let cap = self.buffer_info.get(buf).copied().unwrap_or(0);
            out.push("    if ((__sr & __I2C_SR_DONE) && !(__sr & __I2C_SR_ERR)) {".into());
            out.push(format!("        uint32_t __bn = (uint32_t)({});", self.emit_expr(len)));
            out.push(format!("        if (__bn > {cap}U) {{ __bn = {cap}U; }}"));
            out.push(format!(
                "        for (uint32_t __bi = 0U; __bi < __bn; __bi++) {{ __buf_{buf}[__bi] = (uint8_t)(*(volatile uint32_t *)0x{dr:08x}UL); }}"
            ));
            out.push(format!("        {} = 0U;", dst));
            out.push(format!("    }} else {{ {}.__faulted = 1U; }}", frame));
            out.push("}".into());
            return out;
        }
        if is_read {
            out.push("    if ((__sr & __I2C_SR_DONE) && !(__sr & __I2C_SR_ERR)) {".into());
            out.push(format!("        {} = *(volatile uint32_t *)0x{:08x}UL; /* DR (read result) */", dst, dr));
            out.push(format!("    }} else {{ {}.__faulted = 1U; }}", frame));
        } else {
            out.push(format!(
                "    if ((__sr & __I2C_SR_DONE) && !(__sr & __I2C_SR_ERR)) {{ {} = 0U; }} else {{ {}.__faulted = 1U; }}",
                dst, frame
            ));
        }
        out.push("}".into());
        out
    }

    /// Decode a completed transaction into an **outcome code** for a `match` over
    /// the result (§4.4/D14): `code = 0` on success (`dst` ← DR for reads, else
    /// 0), or `code = 1 + i` where `i` is the position of the matching declared
    /// fault code in `fault_codes`, decoded from the SR error bits (nak/arblost/
    /// timeout) — the named SR fields of `std/i2c_controller.si`.  The following
    /// match if-chain dispatches on `code`.  Mirrors the sim's outcome mapping.
    fn emit_bus_resume_match_metal(
        &self,
        device: usize,
        op: &str,
        dst: &str,
        code: &str,
        fault_codes: &[String],
        _frame: &str,
    ) -> Vec<String> {
        let (_cr, sr, _sa, _ra, dr) = match self.bus_regs_metal(device) {
            Ok(t) => t,
            Err(e) => return vec![e],
        };
        let is_read = op == "read_reg";
        let mut out = vec!["{ /* bus completion: decode outcome for `match` (§4.4/D14) */".into()];
        out.push(format!("    uint32_t __sr = *(volatile uint32_t *)0x{:08x}UL; /* SR */", sr));
        out.push("    if ((__sr & __I2C_SR_DONE) && !(__sr & __I2C_SR_ERR)) {".into());
        if is_read {
            out.push(format!("        {} = *(volatile uint32_t *)0x{:08x}UL; /* DR (read result) */", dst, dr));
        } else {
            out.push(format!("        {} = 0U;", dst));
        }
        out.push(format!("        {} = 0U; /* ok */", code));
        out.push("    }".into());
        // Each declared fault code → its SR bit (by name) and its 1-based index.
        for (i, fc) in fault_codes.iter().enumerate() {
            if let Some(bit) = i2c_fault_bit(fc) {
                out.push(format!(
                    "    else if (__sr & 0x{:x}U) {{ {} = {}U; {} = 0U; }} /* fault {} */",
                    bit, code, i + 1, dst, fc
                ));
            }
        }
        // Any other (non-done, no known error bit) completion: a generic fault →
        // falls through every arm to the `_` wildcard (sentinel ≠ any index).
        out.push(format!("    else {{ {} = 0xFFFFFFFFU; {} = 0U; }} /* unknown → `_` */", code, dst));
        out.push("}".into());
        out
    }

    /// Audit A2: a disposition terminal that leaves the reaction from *inside*
    /// an active critical section must first restore BASEPRI to the outermost
    /// saved baseline — an early `return`/`continue` past the critical epilogue
    /// would otherwise leak the raised mask and permanently silence every IRQ
    /// at or below the ceiling (the TIMER stops, the scheduler dies).
    fn emit_basepri_unwind(&mut self) {
        if self.critical_depth > 0 {
            self.line("__DMB();");
            self.line("__set_BASEPRI(__bp_saved_0); /* unwind active criticals (audit A2) */");
        }
    }

    /// Emit the terminal control flow for a Layer-2 disposition inside the
    /// `if (__faulted)` block of a propagated bus fault (§4.4/§5.4), mirroring
    /// the simulator's `dispose`.
    fn emit_disposition_terminal(&mut self, disp: SirDisposition) {
        if !matches!(disp, SirDisposition::Safe) {
            self.emit_basepri_unwind(); // Safe halts and never returns — no unwind
        }
        match disp {
            SirDisposition::Retry { max } => {
                self.line(&format!("if (__retry < {}U) continue; /* retry */", max));
                self.line("__enter_safe_state(6U, 0U, 0U, 0U); /* retries exhausted → Layer 3 (audit A8) */");
            }
            SirDisposition::Skip => {
                self.line("__trace(2U, 0xFFFFFFFFU); /* trace ring: skip disposition (audit E4) */");
                self.line("return; /* skip: drop this activation */");
            }
            SirDisposition::Safe => {
                self.line("__enter_safe_state(4U, 0U, 0U, 0U); /* safe disposition (§5.6, audit A6) */");
            }
            SirDisposition::Escalate => {
                // Audit A8: escalate now actually reaches Layer 3 — it was a
                // bare `return`, behaviorally identical to `skip` and silent.
                self.line("__enter_safe_state(6U, 0U, 0U, 0U); /* escalate → Layer 3 (§4.4, audit A8) */");
            }
        }
    }

    /// Emit `__drive_safe()` (§5.6): drive every device with a declared safe op
    /// to its safe state by running its bounded, non-yielding register writes.
    /// Reuses the ordered-MMIO store lowering.
    fn emit_drive_safe(&mut self, module: &SirModule) {
        // Emit the function whenever it can be called — a `safe` disposition
        // references it even if no device declares a safe state (in which case
        // the body is empty, matching the sim's no-op `drive_safe`).
        let has_safe_disp = module
            .reactions
            .iter()
            .any(|r| matches!(r.disposition, SirDisposition::Safe));
        // An overflow trap (§4.3) also drives the safe state, so the function
        // must exist whenever any arithmetic can trap.
        let has_arith_trap = self
            .arith_combos
            .iter()
            .any(|(_, m, _, _)| *m == OverflowMode::Trap);
        // A `fault` overflow policy (§5.1/D02) also drives the safe state on a
        // re-fire-while-in-flight, so the function must exist for it too.
        let has_overflow_fault = module
            .reactions
            .iter()
            .any(|r| r.overflow == SirOverflow::Fault);
        // A runtime typestate guard (§4.1/D07, audit P3-3) also drives the safe
        // state, so the function must exist whenever a `DriveSafe` is emitted.
        let has_drive_safe = module
            .reactions
            .iter()
            .any(|r| any_stmt(&r.body, &|s| matches!(s, SirStmt::DriveSafe)));
        // Audit A6: on metal the HardFault decoder always calls
        // `__enter_safe_state` → `__drive_safe`, so both are always emitted
        // there (empty drive body if no device declares a safe op).
        let _ = (has_safe_disp, has_arith_trap, has_overflow_fault, has_drive_safe);
        if self.target != Target::MetalNrf52840
            && module.safe_seqs.is_empty()
            && !has_safe_disp
            && !has_arith_trap
            && !has_overflow_fault
            && !has_drive_safe
        {
            return;
        }
        self.line("/* Safe-state drive (§5.6): bounded, non-yielding register writes. */");
        self.line("static void __drive_safe(void) {");
        self.indent += 1;
        for seq in &module.safe_seqs {
            self.line(&format!("/* device {} → safe state '{}' */", seq.device, seq.state));
            for stmt in &seq.body {
                self.emit_stmt(stmt);
            }
        }
        self.indent -= 1;
        self.line("}");
        self.emit_newline();
        if self.target == Target::MetalNrf52840 {
            self.emit_enter_safe_state(module);
        }
    }

    /// §5.6 (audit 2026-07-04 A6) — the single safe-state entry point every
    /// fault path funnels through: latch the fault in `.noinit` (survives
    /// reset), drive devices safe, then apply the declared post-safe policy.
    /// Kinds: 1 = HardFault (Layer 3), 2 = typestate guard, 3 = overflow trap,
    /// 4 = `safe` disposition, 5 = event-overflow `fault` policy, 6 = escalated
    /// Layer-2 fault (the default disposition, audit A8).
    fn emit_enter_safe_state(&mut self, module: &SirModule) {
        self.line("/* §5.6 fault latch (audit A6): .noinit survives reset; magic marks validity */");
        for f in ["magic", "kind", "pc", "addr", "site"] {
            self.line(&format!("__attribute__((section(\".noinit\"))) static volatile uint32_t __latch_{};", f));
        }
        self.line("/* previous boot's latched fault, copied from .noinit at reset (0 = clean boot) */");
        for f in ["kind", "pc", "addr", "site"] {
            self.line(&format!("volatile uint32_t __fault_prev_{} = 0U;", f));
        }
        let wdt_feed = module.watchdog_device.and_then(|wdt| {
            let regs = self.device_regs.get(&wdt)?;
            crate::backend::wdt_protocol(regs, module.watchdog_timeout_ns.unwrap_or(0)).map(|p| p.feed)
        });
        // §11 Phase 0 (audit E4): the structured trace ring — 32 entries of
        // (timestamp µs, kind, arg), no strings on device; the host renders.
        // Kinds: 1 = reaction fire (arg = reaction id), 2 = fault disposition
        // (arg = reaction id), 3 = safe state (arg = fault kind),
        // 4 = timer catch-up (arg = ticks skipped so far).
        self.line("#define __TRACE_N 32U");
        self.line("volatile uint32_t __trace_ring[__TRACE_N * 3U];");
        self.line("volatile uint32_t __trace_idx = 0U; /* monotonically increasing; slot = idx % N */");
        self.line("static void __trace(uint32_t kind, uint32_t arg) {");
        self.indent += 1;
        self.line(&format!(
            "*(volatile uint32_t *)0x{:08x}UL = 1UL; /* TIMER2 CAPTURE[1]: stamp */",
            TICK_TIMER_BASE + 0x040 + 4
        ));
        self.line(&format!(
            "uint32_t __t = *(volatile uint32_t *)0x{:08x}UL; /* CC[1] µs */",
            TICK_TIMER_BASE + 0x540 + 4
        ));
        self.line("uint32_t __slot = (__trace_idx % __TRACE_N) * 3U;");
        self.line("__trace_ring[__slot] = __t;");
        self.line("__trace_ring[__slot + 1U] = kind;");
        self.line("__trace_ring[__slot + 2U] = arg;");
        self.line("__trace_idx++;");
        self.indent -= 1;
        self.line("}");
        self.emit_newline();
        self.line("static void __enter_safe_state(uint32_t kind, uint32_t pc, uint32_t addr, uint32_t site) {");
        self.indent += 1;
        self.line("__asm__ volatile(\"cpsid i\" ::: \"memory\"); /* no further reactions */");
        self.line("__latch_kind = kind; __latch_pc = pc; __latch_addr = addr; __latch_site = site;");
        self.line("__latch_magic = 0x53414645UL; /* \"SAFE\" */");
        self.line("__trace(3U, kind); /* trace ring: safe state (audit E4) */");
        self.line("__DSB();");
        self.line("__drive_safe();");
        match module.safe_policy {
            SirSafePolicy::Reset => {
                self.line("/* safe_policy = reset: the latch is in .noinit — reboot cleanly (§5.6) */");
                self.line("__DSB();");
                self.line("*(volatile uint32_t *)0xE000ED0CUL = 0x05FA0004UL; /* SCB AIRCR: SYSRESETREQ */");
                self.line("for (;;) { }");
            }
            SirSafePolicy::Hold => {
                self.line("/* safe_policy = hold (default): park in the safe state.  Hold means HOLD — */");
                self.line("/* the watchdog (if any) is kept fed here, else it would force the reset */");
                self.line("/* the program explicitly did not ask for (§5.6, audit A6). */");
                if let Some((addr, val)) = wdt_feed {
                    // Feed on a self-timed spin, no `wfi`: the degraded world
                    // may have no live timer left to wake us (§5.6/D05), and
                    // hold is terminal.  ~10k spins ≈ sub-ms at 64 MHz — far
                    // inside any legal watchdog window (≤ 1s per the std wdt).
                    self.line(&format!("for (;;) {{ *(volatile uint32_t *)0x{:08x}UL = 0x{:x}UL; /* WDT feed (hold) */", addr, val));
                    self.line("           for (volatile uint32_t __i = 0U; __i < 10000U; __i++) { } }");
                } else {
                    self.line("for (;;) { __asm__ volatile(\"wfi\"); }");
                }
            }
        }
        self.indent -= 1;
        self.line("}");
        self.emit_newline();
    }

    fn emit_stmt(&mut self, stmt: &SirStmt) {
        match stmt {
            SirStmt::Intrinsic(intr) => self.emit_intrinsic(intr),
            // Audit B2: a statically-bounded loop — the induction var is a
            // declared reaction temp (collect_reaction_temps walks For).
            SirStmt::For { var, start, end, body } => {
                let v = self.var_ref(var);
                self.line(&format!("for ({v} = {start}U; {v} < {end}U; {v}++) {{"));
                self.indent += 1;
                for st in body {
                    self.emit_stmt(st);
                }
                self.indent -= 1;
                self.line("}");
            }
            SirStmt::Poll { cond, fault_code, within_ns } => match self.target {
                Target::MetalNrf52840 => {
                    // Bounded busy-wait (§3.2): spin until `cond` holds; on the
                    // budget elapsing, set `__faulted` and route to the
                    // reaction's Layer-2 disposition.  Does not yield.
                    // Audit A18: the budget is TIME (TIMER2 1 µs CAPTURE[3]
                    // deltas) — it was an ITERATION count, so a "10 ms" poll
                    // actually spun ~10M iterations (seconds at 64 MHz), and a
                    // >2^32 ns budget truncated through `{}UL`.  The unsigned
                    // subtraction rides the 32-bit counter wrap.
                    let c = self.emit_expr(cond);
                    let bound_us = (*within_ns / 1_000).clamp(1, u32::MAX as u64);
                    let cap3 = TICK_TIMER_BASE + 0x040 + 12; // TASKS_CAPTURE[3]
                    let cc3 = TICK_TIMER_BASE + 0x540 + 12; // CC[3]
                    self.line(&format!("{{ /* poll `{}` within {}ns: time-bounded busy-wait (§3.2, audit A18) */", fault_code, within_ns));
                    self.indent += 1;
                    self.line(&format!("*(volatile uint32_t *)0x{cap3:08x}UL = 1UL; /* TASKS_CAPTURE[3] */"));
                    self.line(&format!("uint32_t __t0 = *(volatile uint32_t *)0x{cc3:08x}UL; /* start (us) */"));
                    self.line(&format!("while (!({})) {{", c));
                    self.indent += 1;
                    self.line(&format!("*(volatile uint32_t *)0x{cap3:08x}UL = 1UL;"));
                    self.line(&format!("if ((uint32_t)(*(volatile uint32_t *)0x{cc3:08x}UL - __t0) > {bound_us}UL) {{ __faulted = 1U; break; }}"));
                    self.indent -= 1;
                    self.line("}");
                    self.indent -= 1;
                    self.line("}");
                    if let Some(disp) = self.current_disposition {
                        self.line("if (__faulted) {");
                        self.indent += 1;
                        self.emit_disposition_terminal(disp);
                        self.indent -= 1;
                        self.line("}");
                    }
                }
                Target::Host => self.line(&format!("/* host: sim services poll `{}` */", fault_code)),
            },
            SirStmt::Await { cond, fault_code, within_ns, recheck_ns } => match self.target {
                Target::MetalNrf52840 => {
                    // §5.2 — a suspending wait.  Top-level awaits lower to the
                    // frame state machine (P6-5); this arm covers a NESTED
                    // await (inside a match arm) as a bounded re-check loop.
                    // Audit A18: the budget is TIME (TIMER2 CAPTURE[3] deltas)
                    // — it was a count of wfi WAKEUPS, so a busy interrupt
                    // load burned the budget early.
                    let c = self.emit_expr(cond);
                    let _ = recheck_ns; // time-driven now (the sim still paces re-checks by it)
                    let bound_us = (*within_ns / 1_000).clamp(1, u32::MAX as u64);
                    let cap3 = TICK_TIMER_BASE + 0x040 + 12; // TASKS_CAPTURE[3]
                    let cc3 = TICK_TIMER_BASE + 0x540 + 12; // CC[3]
                    self.line(&format!("{{ /* await `{}` within {}ns: time-bounded re-check (§5.2, audit A18) */", fault_code, within_ns));
                    self.indent += 1;
                    self.line(&format!("*(volatile uint32_t *)0x{cap3:08x}UL = 1UL; /* TASKS_CAPTURE[3] */"));
                    self.line(&format!("uint32_t __t0 = *(volatile uint32_t *)0x{cc3:08x}UL; /* start (us) */"));
                    self.line(&format!("while (!({})) {{", c));
                    self.indent += 1;
                    self.line(&format!("*(volatile uint32_t *)0x{cap3:08x}UL = 1UL;"));
                    self.line(&format!("if ((uint32_t)(*(volatile uint32_t *)0x{cc3:08x}UL - __t0) > {bound_us}UL) {{ __faulted = 1U; break; }}"));
                    self.line("__asm__ volatile(\"wfi\"); /* yield to ISRs between re-checks */");
                    self.indent -= 1;
                    self.line("}");
                    self.indent -= 1;
                    self.line("}");
                    if let Some(disp) = self.current_disposition {
                        self.line("if (__faulted) {");
                        self.indent += 1;
                        self.emit_disposition_terminal(disp);
                        self.indent -= 1;
                        self.line("}");
                    }
                }
                Target::Host => self.line(&format!("/* host: sim services await `{}` */", fault_code)),
            },
            SirStmt::Assign { target, value } => match target {
                SirPlace::Var(name) => {
                    let val = self.emit_expr(value);
                    self.line(&format!("{} = {};", self.var_ref(name), val));
                }
                place @ SirPlace::Reg { device, reg_offset, .. } => {
                    match self.target {
                        Target::MetalNrf52840 => {
                            let stmt = self.emit_mmio_store(place, value);
                            for l in stmt {
                                self.line(&l);
                            }
                        }
                        Target::Host => {
                            // On the host the register has no MMIO meaning; the
                            // simulator (`--sim`) services this same SIR node.
                            self.line(&format!(
                                "/* host: no MMIO; sim services device {} reg 0x{:x} */",
                                device, reg_offset
                            ));
                        }
                    }
                }
            },
            SirStmt::RegWrite { device, reg_offset, width, writes } => match self.target {
                Target::MetalNrf52840 => {
                    for l in self.emit_mmio_store_multi(*device, *reg_offset, *width, writes) {
                        self.line(&l);
                    }
                }
                Target::Host => {
                    self.line(&format!(
                        "/* host: no MMIO; sim services device {} reg 0x{:x} (multi-field) */",
                        device, reg_offset
                    ));
                }
            },
            SirStmt::RingPush { ring, value } => {
                let v = self.emit_expr(value);
                let cap = self.ring_info.get(ring).map(|(_, c)| *c).unwrap_or(1).max(1);
                // Bounded ring (§5.3): on a full ring overwrite the oldest.
                self.line(&format!("{{ /* ring {}.push */", ring));
                self.indent += 1;
                self.line(&format!("if (__ring_{r}_count >= {cap}U) {{ __ring_{r}_head = (__ring_{r}_head + 1U) % {cap}U; __ring_{r}_count--; }}", r = ring, cap = cap));
                self.line(&format!("__ring_{r}_buf[__ring_{r}_tail] = ({v});", r = ring, v = v));
                self.line(&format!("__ring_{r}_tail = (__ring_{r}_tail + 1U) % {cap}U; __ring_{r}_count++;", r = ring, cap = cap));
                self.indent -= 1;
                self.line("}");
            }
            SirStmt::RingPop { ring, dst } => {
                let cap = self.ring_info.get(ring).map(|(_, c)| *c).unwrap_or(1).max(1);
                let d = self.var_ref(dst);
                self.line(&format!("{{ /* ring {}.pop */", ring));
                self.indent += 1;
                self.line(&format!("if (__ring_{r}_count > 0U) {{ {d} = __ring_{r}_buf[__ring_{r}_head]; __ring_{r}_head = (__ring_{r}_head + 1U) % {cap}U; __ring_{r}_count--; }} else {{ {d} = 0; }}", r = ring, d = d, cap = cap));
                self.indent -= 1;
                self.line("}");
            }
            SirStmt::ArraySet { arr, index, value } => {
                let (ebits, n) = self.array_info.get(arr).copied().unwrap_or((32, 0));
                let i = self.emit_expr(index);
                let v = self.emit_expr(value);
                let ety = SirType::ring_elem_ctype((ebits / 8).max(1) as u8);
                self.line(&format!(
                    "{{ /* array {}.set (audit B5) */ uint32_t __ai = (uint32_t)({i}); if (__ai < {n}U) {{ __arr_{a}[__ai] = ({e})({v}); }} }}",
                    arr, i = i, v = v, n = n, a = arr, e = ety
                ));
            }
            SirStmt::BufferSet { buffer, index, value } => {
                let i = self.emit_expr(index);
                let v = self.emit_expr(value);
                let n = self.buffer_info.get(buffer).copied().unwrap_or(0);
                // Bounded write (§5.3): an out-of-range index is a defined no-op.
                self.line(&format!("{{ /* buffer {}.set */ uint32_t __bi = (uint32_t)({i}); if (__bi < {n}U) {{ __buf_{b}[__bi] = (uint8_t)({v}); }} }}", buffer, i = i, v = v, n = n, b = buffer));
            }
            SirStmt::PoolAlloc { pool, dst } => {
                let d = self.var_ref(dst);
                let cap = self.pool_info.get(pool).map(|(_, c)| *c).unwrap_or(0);
                // Claim the first free slot; return the exhausted sentinel (cap)
                // when full (§5.3, a defined bounded allocation).
                self.line(&format!("{{ /* pool {}.alloc */", pool));
                self.indent += 1;
                self.line(&format!("{d} = {cap}U;", d = d, cap = cap));
                self.line(&format!("for (uint32_t __pi = 0U; __pi < {cap}U; __pi++) {{ if (!__pool_{p}_used[__pi]) {{ __pool_{p}_used[__pi] = 1U; __pool_{p}_count++; {d} = __pi; break; }} }}", p = pool, cap = cap, d = d));
                self.indent -= 1;
                self.line("}");
            }
            SirStmt::PoolFree { pool, handle } => {
                let h = self.emit_expr(handle);
                let cap = self.pool_info.get(pool).map(|(_, c)| *c).unwrap_or(0);
                self.line(&format!("{{ /* pool {}.free */ uint32_t __ph = (uint32_t)({h}); if (__ph < {cap}U && __pool_{p}_used[__ph]) {{ __pool_{p}_used[__ph] = 0U; __pool_{p}_count--; }} }}", pool, h = h, cap = cap, p = pool));
            }
            SirStmt::PoolSet { pool, handle, value } => {
                let h = self.emit_expr(handle);
                let v = self.emit_expr(value);
                let cap = self.pool_info.get(pool).map(|(_, c)| *c).unwrap_or(0);
                self.line(&format!("{{ /* pool {}.set */ uint32_t __ph = (uint32_t)({h}); if (__ph < {cap}U && __pool_{p}_used[__ph]) {{ __pool_{p}_slot[__ph] = ({v}); }} }}", pool, h = h, v = v, cap = cap, p = pool));
            }
            SirStmt::If { cond, then } => {
                let c = self.emit_expr(cond);
                self.line(&format!("if ({}) {{", c));
                self.indent += 1;
                for s in then {
                    self.emit_stmt(s);
                }
                self.indent -= 1;
                self.line("}");
            }
            SirStmt::Critical { ceiling, body } => match self.target {
                Target::MetalNrf52840 => {
                    // Priority-ceiling protocol (§5.5): raise BASEPRI to the
                    // ceiling so no cell-sharing reaction can preempt the access,
                    // then restore.  Masks exactly the racing interrupts.
                    let bp = self.basepri_byte(*ceiling);
                    let depth = self.critical_depth;
                    self.line(&format!("{{ /* critical-section: raise to ceiling {} (BASEPRI 0x{:02x}) */", ceiling, bp));
                    self.indent += 1;
                    self.line(&format!("uint32_t __bp_saved_{depth} = __get_BASEPRI();"));
                    // Audit A14: conditional raise — a structurally nested
                    // critical with a looser inner ceiling must never LOWER
                    // the active mask mid-section.
                    self.line(&format!("__set_BASEPRI_MAX(0x{:02x}U);", bp));
                    // §5.5: an ISB after `MSR BASEPRI` so the raised priority is in
                    // effect before the protected access (a DMB orders memory but
                    // does not guarantee the new mask is live for the next
                    // instructions — the RTIC pattern).
                    self.line("__ISB();");
                    self.critical_depth += 1;
                    for s in body {
                        self.emit_stmt(s);
                    }
                    self.critical_depth -= 1;
                    // Order the protected writes before lowering the mask.
                    self.line("__DMB();");
                    self.line(&format!("__set_BASEPRI(__bp_saved_{depth});"));
                    self.indent -= 1;
                    self.line("}");
                }
                Target::Host => {
                    // No interrupts to mask on the host; the simulator services
                    // the section. Keep it visible as a comment.
                    self.line(&format!("/* critical-section enter (ceiling {}) */", ceiling));
                    for s in body {
                        self.emit_stmt(s);
                    }
                    self.line("/* critical-section exit */");
                }
            },
            SirStmt::DeviceOp { device, op, .. } => match self.target {
                // The resolver currently inlines composed-device ops down to
                // register accesses / `BusXfer`, so this node is not emitted on
                // the keystone path.  If a non-inlined dispatch path ever does
                // emit it, refuse loudly rather than silently no-op on metal.
                Target::MetalNrf52840 => {
                    self.line(&format!("#error \"device op {} on device {} not yet lowered on metal\"", op, device));
                }
                Target::Host => {
                    self.line(&format!("/* host: sim services device {} op {} */", device, op));
                }
            },
            SirStmt::BusXfer { device, op, dst, .. } => {
                // On metal, a yielding reaction is lowered as a whole by
                // `emit_yielding_reaction_metal` (which handles the transaction
                // + disposition), so this arm is only reached on the host, where
                // the simulator (`--sim`) services the transfer (§7.1).
                self.line(&format!("/* host: sim services bus xfer device {} op {} -> {} */", device, op, dst));
            }
            SirStmt::Exit(code) => {
                let c = self.emit_expr(code);
                self.line(&format!("exit((int)({}));", c));
            }
            // §4.1/D07 runtime typestate guard failed (audit P3-3): drive safe +
            // halt — the metal counterpart of the sim's `drive_safe()`.
            SirStmt::DriveSafe => match self.target {
                Target::MetalNrf52840 => {
                    self.line("__enter_safe_state(2U, 0U, 0U, 0U); /* typestate guard (§4.1/D07, audit A6) */");
                }
                Target::Host => {
                    // Host has no safe-sequence emission; a typestate violation is
                    // a system-integrity fault → exit non-zero (mirrors the sim's
                    // halt).  §4.1/D07.
                    self.line("/* typestate precondition failed — system-integrity fault (§4.1/D07) */");
                    self.line("exit(70); /* EX_SOFTWARE */");
                }
            },
        }
    }

    fn emit_intrinsic(&mut self, intr: &SirIntrinsic) {
        // Metal (P6-7): host-io is ARM semihosting (BKPT 0xAB, SYS_WRITE0) — the
        // debug console Renode captures via its SemihostingUart.
        if self.target == Target::MetalNrf52840 {
            self.emit_intrinsic_metal(intr);
            return;
        }
        match intr {
            SirIntrinsic::HostIoPrintStr(s) => {
                // Emit a string as a static byte array, then call __host_io_print.
                // Escape the string for C.
                let escaped = c_escape_bytes(s.as_bytes());
                let len = s.len();
                let line = format!(
                    "__host_io_print((const uint8_t *)\"{}\" , {}U);",
                    escaped, len
                );
                self.line(&line);
            }
            SirIntrinsic::HostIoPrint(expr) => {
                // Generic: requires a (ptr, len) pair.  In Phase 0 only Bytes
                // literals reach here.
                match expr {
                    SirExpr::Bytes(bytes) => {
                        let escaped = c_escape_bytes(bytes);
                        let len = bytes.len();
                        let line = format!(
                            "__host_io_print((const uint8_t *)\"{}\" , {}U);",
                            escaped, len
                        );
                        self.line(&line);
                    }
                    _ => {
                        // A runtime value — print it as unsigned decimal (P6-4),
                        // matching the simulator's `host_io.print(<value>)` oracle.
                        let e = self.emit_expr(expr);
                        self.line(&format!("{{ char __b[24]; int __n = 0; uint64_t __v = (uint64_t)({}); do {{ __b[__n++] = (char)('0' + (__v % 10U)); __v /= 10U; }} while (__v); char __o[24]; for (int __i = 0; __i < __n; __i++) __o[__i] = __b[__n - 1 - __i]; __host_io_print((const uint8_t *)__o, (uint32_t)__n); }}", e));
                    }
                }
            }
            SirIntrinsic::HostIoFlush => {
                self.line("fflush(stdout);");
            }
        }
    }

    /// ARM semihosting `SYS_WRITE0` (op 0x04): write the NUL-terminated string at
    /// `ptr_expr` via `BKPT 0xAB` (r0=op, r1=ptr).  Host (Renode's SemihostingUart)
    /// services the breakpoint — no MMIO, no libc (P6-7).
    fn semihost_write0(&mut self, ptr_expr: &str) {
        self.line(&format!(
            "{{ register int __r0 __asm__(\"r0\") = 4; register const char *__r1 __asm__(\"r1\") = (const char *)({}); __asm__ volatile(\"bkpt 0xab\" : \"+r\"(__r0) : \"r\"(__r1) : \"memory\"); }}",
            ptr_expr
        ));
    }

    /// Metal host-io (P6-7): `host_io.print` → semihosting.  A string/bytes literal
    /// is a NUL-terminated C string literal; a runtime value is converted to
    /// unsigned decimal into a NUL-terminated buffer first (matching the sim).
    fn emit_intrinsic_metal(&mut self, intr: &SirIntrinsic) {
        match intr {
            SirIntrinsic::HostIoPrintStr(s) => {
                let escaped = c_escape_bytes(s.as_bytes());
                self.semihost_write0(&format!("\"{}\"", escaped));
            }
            SirIntrinsic::HostIoPrint(SirExpr::Bytes(bytes)) => {
                let escaped = c_escape_bytes(bytes);
                self.semihost_write0(&format!("\"{}\"", escaped));
            }
            SirIntrinsic::HostIoPrint(expr) => {
                // 32-bit decimal itoa (print values are u32) with a
                // quotient-derived remainder, so divide-by-10 lowers to a magic
                // multiply — no 64-bit soft-divmod (__aeabi_uldivmod) that
                // -nostdlib can't satisfy.
                let e = self.emit_expr(expr);
                self.line(&format!("{{ char __b[12]; int __n = 0; uint32_t __v = (uint32_t)({}); do {{ uint32_t __q = __v / 10U; __b[__n++] = (char)('0' + (__v - __q * 10U)); __v = __q; }} while (__v); char __o[13]; for (int __i = 0; __i < __n; __i++) __o[__i] = __b[__n - 1 - __i]; __o[__n] = 0;", e));
                self.indent += 1;
                self.semihost_write0("__o");
                self.indent -= 1;
                self.line("}");
            }
            // Semihosting writes immediately — flush is a no-op.
            SirIntrinsic::HostIoFlush => self.line("/* host_io.flush: semihosting writes immediately */"),
        }
    }

    // ── main() ────────────────────────────────────────────────────────────────

    fn emit_main(&mut self, module: &SirModule) {
        self.line("int main(void) {");
        self.indent += 1;

        // 1. Fire all SysStart reactions first (they run before the event loop).
        for reaction in &module.reactions {
            if matches!(reaction.trigger, SirTrigger::SysStart) {
                let call = format!("{}();", reaction_fn_name(reaction.id));
                self.line(&call);
            }
        }

        // 2. If there are no periodic reactions, we're done.
        let periodic: Vec<(usize, u64)> = module.reactions.iter()
            .filter_map(|r| if let SirTrigger::EveryNs(ns) = r.trigger {
                Some((r.id, ns))
            } else {
                None
            })
            .collect();

        if !periodic.is_empty() {
            self.emit_newline();

            // Declare one deadline variable per periodic reaction at function
            // scope so they survive across loop iterations.  Initialise each to
            // now + period (first fire time).
            //
            // Fixed-rate scheduling (§4.5/D15): the next deadline is always
            // advanced by the period from the *scheduled* time, not from when
            // the handler returns, so handler execution time does not accumulate
            // as drift.  Overruns are coalesced (§4.5/D15): if a handler misses
            // one or more ticks the scheduler drops them and advances to the
            // next future deadline rather than queueing catch-up firings.
            self.line("/* fixed-rate deadline tracking — §4.5/D15 */");
            for (id, ns) in &periodic {
                self.line(&format!(
                    "uint64_t __deadline_{} = __get_mono_ns() + {}ULL;",
                    id, ns
                ));
            }

            self.emit_newline();
            self.line("/* event loop */");
            self.line("for (;;) {");
            self.indent += 1;

            // Sleep until the nearest upcoming deadline.
            self.line("uint64_t __now = __get_mono_ns();");
            self.line("uint64_t __sleep_ns = 0ULL;");
            for (id, _) in &periodic {
                self.line(&format!("if (__deadline_{} > __now) {{", id));
                self.indent += 1;
                self.line(&format!("uint64_t __d = __deadline_{} - __now;", id));
                self.line("if (__sleep_ns == 0ULL || __d < __sleep_ns) __sleep_ns = __d;");
                self.indent -= 1;
                self.line("}");
            }
            self.line("if (__sleep_ns > 0ULL) __host_sleep_ns(__sleep_ns);");

            self.emit_newline();
            // Fire all due reactions; advance each deadline (coalescing overruns).
            self.line("__now = __get_mono_ns();");
            for (id, ns) in &periodic {
                self.line(&format!("if (__now >= __deadline_{}) {{", id));
                self.indent += 1;
                self.line(&format!("{}();", reaction_fn_name(*id)));
                // Advance by period until the deadline is in the future.
                // This drops any missed ticks (coalesce — §4.5/D15).
                self.line(&format!(
                    "do {{ __deadline_{} += {}ULL; }} while (__deadline_{} <= __now);",
                    id, ns, id
                ));
                self.indent -= 1;
                self.line("}");
            }

            self.indent -= 1;
            self.line("}");
        } else {
            self.line("return 0;");
        }

        self.indent -= 1;
        self.line("}");
    }

    // ── Metal (bare-metal nRF52840) ───────────────────────────────────────────

    /// Lower a `SirPlace::Reg` store to ordered volatile MMIO (§4.2/§6.2, gate
    /// #3).  A read/write register is a barrier-bracketed read-modify-write; a
    /// write-1-to-set/clear register writes the field directly (no RMW, so a
    /// status bit in the same register is never clobbered).
    fn emit_mmio_store(&self, place: &SirPlace, value: &SirExpr) -> Vec<String> {
        let SirPlace::Reg { device, reg_offset: offset, width, field_mask: mask, field_shift: shift, access } = place
        else {
            return vec!["#error \"internal: emit_mmio_store on a non-register place\"".into()];
        };
        let (device, offset, width, mask, shift, access) = (*device, *offset, *width, *mask, *shift, *access);
        // A missing base would silently write to 0x0; refuse instead.
        let Some(&base) = self.device_bases.get(&device) else {
            return vec![format!(
                "#error \"device {} has no MMIO base address (instance needs `at <addr>`)\"",
                device
            )];
        };
        let cty = match width {
            8 => "uint8_t",
            16 => "uint16_t",
            32 => "uint32_t",
            _ => return vec![format!("#error \"unsupported register width {} (expected 8/16/32)\"", width)],
        };
        let addr = base + offset;
        let v = self.emit_expr(value);
        // Field math is computed in uint32_t then narrowed to the register width.
        let field = format!("(((uint32_t)({}) << {}) & 0x{:x}UL)", v, shift, mask);
        let mut out = vec![format!("{{ /* MMIO store: device {} reg 0x{:x} ({}-bit, §4.2 ordered) */", device, offset, width)];
        out.push(format!("    volatile {ct} *__p = (volatile {ct} *)0x{:08x}UL;", addr, ct = cty));
        // §4.2/§6.2 (audit #35 P1-1): Cortex-M Device-memory accesses are kept in
        // program order by the architecture (and `volatile` stops compiler
        // reordering), so a barrier between same-peripheral accesses is redundant.
        // Emit a *single* trailing `__DMB()` as the ordering point of this device
        // write w.r.t. subsequent memory/peripheral accesses — not the old
        // before-and-after pair.
        match access {
            // write-1-to-clear / write-only: write just the field, no RMW.
            SirRegAccess::W1c | SirRegAccess::Wo => {
                out.push(format!("    *__p = ({ct})({field});", ct = cty, field = field));
                out.push("    __DMB();".into());
            }
            // read/write: read-modify-write the field, then one ordering barrier.
            _ => {
                out.push(format!("    {ct} __v = *__p;", ct = cty));
                out.push(format!("    __v = ({ct})(((uint32_t)__v & ~0x{:x}UL) | {field});", mask, ct = cty, field = field));
                out.push("    *__p = __v;".into());
                out.push("    __DMB();".into());
            }
        }
        out.push("}".into());
        out
    }

    /// Lower a `SirStmt::RegWrite` (multi-field) to ONE ordered volatile store
    /// (§4.2/§6.2, audit #35 P0-2c).  All fields are OR-combined; if none needs a
    /// read (every field is w1c/wo) it is a single masked write, else a single
    /// read-modify-write over the union mask — never one RMW per field.
    fn emit_mmio_store_multi(
        &self,
        device: usize,
        offset: u64,
        width: u8,
        writes: &[(u64, u8, SirRegAccess, SirExpr)],
    ) -> Vec<String> {
        let Some(&base) = self.device_bases.get(&device) else {
            return vec![format!(
                "#error \"device {} has no MMIO base address (instance needs `at <addr>`)\"",
                device
            )];
        };
        let cty = match width {
            8 => "uint8_t",
            16 => "uint16_t",
            32 => "uint32_t",
            _ => return vec![format!("#error \"unsupported register width {} (expected 8/16/32)\"", width)],
        };
        let addr = base + offset;
        // OR the fields into one value; union of the touched masks.
        let mut union_mask = 0u64;
        let mut terms = Vec::new();
        for (mask, shift, _access, value) in writes {
            union_mask |= *mask;
            let v = self.emit_expr(value);
            terms.push(format!("(((uint32_t)({}) << {}) & 0x{:x}UL)", v, shift, mask));
        }
        let combined = terms.join(" | ");
        // No read needed only when every field is a single-write kind (w1c/wo).
        let single_write = writes
            .iter()
            .all(|(_, _, a, _)| matches!(a, SirRegAccess::W1c | SirRegAccess::Wo));

        let mut out = vec![format!(
            "{{ /* MMIO multi-field store: device {} reg 0x{:x} ({}-bit, {} fields, §4.2 ordered) */",
            device, offset, width, writes.len()
        )];
        out.push(format!("    volatile {ct} *__p = (volatile {ct} *)0x{:08x}UL;", addr, ct = cty));
        // Single trailing barrier (P1-1) — see emit_mmio_store.
        if single_write {
            out.push(format!("    *__p = ({ct})({combined});", ct = cty, combined = combined));
            out.push("    __DMB();".into());
        } else {
            out.push(format!("    {ct} __v = *__p;", ct = cty));
            out.push(format!(
                "    __v = ({ct})(((uint32_t)__v & ~0x{:x}UL) | ({combined}));",
                union_mask, ct = cty, combined = combined
            ));
            out.push("    *__p = __v;".into());
            out.push("    __DMB();".into());
        }
        out.push("}".into());
        out
    }

    /// Emit a `SirExpr` as a C expression string.  Target-aware so that a
    /// `RegLoad` can resolve the owning device's MMIO base; recurses through
    /// `self` so a nested `RegLoad` (e.g. `reg + 1`) is lowered the same way.
    fn emit_expr(&self, expr: &SirExpr) -> String {
        match expr {
            SirExpr::Bool(b) => if *b { "1U".into() } else { "0U".into() },
            SirExpr::U64(n) => format!("{}ULL", n),
            // Audit A11: width/signedness-carrying ordered comparison — cast
            // both raw operands to the exact C type so `<` compares signed at
            // the declared width regardless of how the operand is stored.
            SirExpr::Cmp { op, width, signed, lhs, rhs } => {
                let cty = match (width, signed) {
                    (0..=8, true) => "int8_t",
                    (9..=16, true) => "int16_t",
                    (17..=32, true) => "int32_t",
                    (_, true) => "int64_t",
                    (0..=8, false) => "uint8_t",
                    (9..=16, false) => "uint16_t",
                    (17..=32, false) => "uint32_t",
                    (_, false) => "uint64_t",
                };
                let cop = match op {
                    SirBinOp::Lt => "<",
                    SirBinOp::Le => "<=",
                    SirBinOp::Gt => ">",
                    SirBinOp::Ge => ">=",
                    _ => "<", // resolver only emits ordered compares
                };
                format!("((({cty})({})) {cop} (({cty})({})))", self.emit_expr(lhs), self.emit_expr(rhs))
            }
            // Float (§4.3, P6-8): a literal as a typed C constant (round-trips via
            // Rust's shortest-exact formatting), arithmetic as plain C float ops.
            SirExpr::FloatLit { bits, width } => {
                if *width == 32 {
                    format!("((float){})", f32::from_bits(*bits as u32))
                } else {
                    format!("((double){})", f64::from_bits(*bits))
                }
            }
            SirExpr::FloatArith { op, lhs, rhs, .. } => {
                let o = match op {
                    SirBinOp::Add => "+",
                    SirBinOp::Sub => "-",
                    SirBinOp::Mul => "*",
                    SirBinOp::Div => "/",
                    _ => "+",
                };
                format!("({} {} {})", self.emit_expr(lhs), o, self.emit_expr(rhs))
            }
            SirExpr::Bytes(bytes) => {
                // Bytes as a cast-to-const-pointer string literal.
                let escaped = c_escape_bytes(bytes);
                format!("(const uint8_t *)\"{}\"", escaped)
            }
            SirExpr::Load(name) => self.var_ref(name),
            SirExpr::RegLoad { device, reg_offset, width, field_mask, field_shift, access, .. } => {
                // `read_clears` is metal-irrelevant: a volatile read clears the
                // register in hardware (§4.2/D04); only the sim needs to model it.
                self.emit_reg_load(*device, *reg_offset, *width, *field_mask, *field_shift, *access)
            }
            SirExpr::Not(inner) => format!("(!({}))", self.emit_expr(inner)),
            SirExpr::BinOp(op, lhs, rhs) => {
                let l = self.emit_expr(lhs);
                let r = self.emit_expr(rhs);
                let op_str = match op {
                    SirBinOp::Add => "+",
                    SirBinOp::Sub => "-",
                    SirBinOp::Mul => "*",
                    SirBinOp::Div => "/",
                    SirBinOp::Rem => "%",
                    SirBinOp::And => "&&",
                    SirBinOp::Or => "||",
                    SirBinOp::EqEq => "==",
                    SirBinOp::NotEq => "!=",
                    SirBinOp::Lt => "<",
                    SirBinOp::Le => "<=",
                    SirBinOp::Gt => ">",
                    SirBinOp::Ge => ">=",
                };
                format!("({} {} {})", l, op_str, r)
            }
            SirExpr::Arith { op, mode, width, signed, lhs, rhs } => {
                let l = self.emit_expr(lhs);
                let r = self.emit_expr(rhs);
                format!("{}({}, {})", arith_helper_name(*op, *mode, *width, *signed), l, r)
            }
            // `now()` — current time in ns (§4.5), from the monotonic source.
            SirExpr::Now => "__now_ns()".to_string(),
            // Explicit cast (§4.3): a C cast to the target fixed-width type does
            // the narrowing/widening/sign reinterpretation.
            SirExpr::Cast { inner, to_width, signed } => {
                let cty = format!("{}int{}_t", if *signed { "" } else { "u" }, to_width);
                format!("(({}){})", cty, self.emit_expr(inner))
            }
            // Fixed-point multiply/divide with rescale (§4.3, P0-3c) → helper.
            SirExpr::FixedArith { op, mode, frac_bits, width, signed, lhs, rhs } => {
                let name = fixed_helper_name(*op, *mode, *width, *signed, *frac_bits);
                format!("{}({}, {})", name, self.emit_expr(lhs), self.emit_expr(rhs))
            }
            // Fixed-point rescale (§4.3, P0-3a): shift the binary point in a
            // 64-bit (sign-aware) intermediate, then narrow to the target type.
            SirExpr::FixedCast { inner, shift, to_width, signed } => {
                let cty = format!("{}int{}_t", if *signed { "" } else { "u" }, to_width);
                let wide = if *signed { "int64_t" } else { "uint64_t" };
                let v = self.emit_expr(inner);
                let scaled = if *shift >= 0 {
                    format!("(({}){} << {})", wide, v, shift)
                } else {
                    format!("(({}){} >> {})", wide, v, -(*shift as i32))
                };
                format!("(({}){})", cty, scaled)
            }
            // Bounded-ring reads (§5.3).
            SirExpr::RingLen(r) => format!("__ring_{}_count", r),
            SirExpr::RingEmpty(r) => format!("(__ring_{}_count == 0U)", r),
            SirExpr::RingFull(r) => {
                let cap = self.ring_info.get(r).map(|(_, c)| *c).unwrap_or(1).max(1);
                format!("(__ring_{}_count >= {}U)", r, cap)
            }
            SirExpr::ArrayGet { arr, index, .. } => {
                let (_, n) = self.array_info.get(arr).copied().unwrap_or((32, 0));
                let i = self.emit_expr(index);
                format!("((uint32_t)({i}) < {n}U ? (uint64_t)__arr_{a}[(uint32_t)({i})] : 0U)", i = i, n = n, a = arr)
            }
            SirExpr::BufferGet { buffer, index } => {
                let i = self.emit_expr(index);
                let n = self.buffer_info.get(buffer).copied().unwrap_or(0);
                // Bounded read (§5.3): an out-of-range index reads as 0.
                format!("((uint32_t)({i}) < {n}U ? __buf_{b}[(uint32_t)({i})] : 0U)", i = i, n = n, b = buffer)
            }
            SirExpr::BufferLen(b) => {
                let n = self.buffer_info.get(b).copied().unwrap_or(0);
                format!("{n}U")
            }
            SirExpr::PoolGet { pool, handle } => {
                let h = self.emit_expr(handle);
                let cap = self.pool_info.get(pool).map(|(_, c)| *c).unwrap_or(0);
                // Bounded read (§5.3): out-of-range or unallocated reads 0.
                format!("((uint32_t)({h}) < {cap}U && __pool_{p}_used[(uint32_t)({h})] ? __pool_{p}_slot[(uint32_t)({h})] : 0U)", h = h, cap = cap, p = pool)
            }
            SirExpr::PoolCount(p) => format!("__pool_{}_count", p),
            SirExpr::PoolCap(p) => {
                let cap = self.pool_info.get(p).map(|(_, c)| *c).unwrap_or(0);
                format!("{cap}U")
            }
        }
    }

    /// Lower a `SirExpr::RegLoad` to a C expression: the read counterpart of
    /// `emit_mmio_store` (§4.2/§6.2).  On metal this is a volatile MMIO read
    /// masked and shifted to the field, matching the simulator exactly
    /// (`(reg & field_mask) >> field_shift`, `sim/mod.rs`).  A pure read is not
    /// a read-modify-write, so a `w1c` status bit in the same register is never
    /// disturbed; it needs no barrier in expression position.
    fn emit_reg_load(
        &self,
        device: usize,
        offset: u64,
        width: u8,
        mask: u64,
        shift: u8,
        access: SirRegAccess,
    ) -> String {
        match self.target {
            Target::Host => {
                // On the host the register has no MMIO meaning; the simulator
                // (`--sim`) services this same SIR node.  Mirror the host Store
                // arm: read as 0 with a visible note.
                format!("0U /* host: no MMIO; sim services device {} reg 0x{:x} */", device, offset)
            }
            Target::MetalNrf52840 => {
                let Some(&base) = self.device_bases.get(&device) else {
                    return format!(
                        "0U /* #error device {} has no MMIO base address (instance needs `at <addr>`) */",
                        device
                    );
                };
                let cty = match width {
                    8 => "uint8_t",
                    16 => "uint16_t",
                    32 => "uint32_t",
                    _ => return format!("0U /* #error unsupported register width {} (expected 8/16/32) */", width),
                };
                let addr = base + offset;
                // `Rc` (read-clears) registers have a read side effect; this
                // expression reads exactly once, matching the sim.
                let note = if matches!(access, SirRegAccess::Rc) { " /* Rc: read-clears */" } else { "" };
                format!(
                    "((((uint32_t)(*(volatile {ct} *)0x{addr:08x}UL)) & 0x{mask:x}UL) >> {shift}){note}",
                    ct = cty, addr = addr, mask = mask, shift = shift, note = note
                )
            }
        }
    }

    /// Emit the Layer-3 fault decoder (§5.4): the address-ownership table (no
    /// on-device strings — §4.3; the host renders labels from indices) plus a
    /// `HardFault_Handler` that reads BFAR, finds the owning region, and records
    /// `{addr, owner-index, pending}` to fixed RAM the harness reads back.
    fn emit_fault_decoder(&mut self, module: &SirModule) {
        let owners = layer3::ownership_map(module);
        self.emit_newline();
        self.line("/* Layer-3 fault decoder: address-ownership map (§5.4) */");
        if owners.is_empty() {
            self.line("#define __OWNER_COUNT 0U");
            self.line("static const uint32_t __owner_start[1] = {0U};");
            self.line("static const uint32_t __owner_end[1]   = {0U};");
        } else {
            self.line(&format!("#define __OWNER_COUNT {}U", owners.len()));
            let starts: Vec<String> = owners.iter().map(|r| format!("0x{:08x}U", r.start)).collect();
            let ends: Vec<String> = owners.iter().map(|r| format!("0x{:08x}U", r.end)).collect();
            self.line(&format!("static const uint32_t __owner_start[__OWNER_COUNT] = {{ {} }};", starts.join(", ")));
            self.line(&format!("static const uint32_t __owner_end[__OWNER_COUNT]   = {{ {} }};", ends.join(", ")));
            // Index → label, as a comment, for the host-side decoder.
            for (i, r) in owners.iter().enumerate() {
                self.line(&format!("/* owner[{}] = {} [0x{:08x}, 0x{:08x}) */", i, r.label, r.start, r.end));
            }
        }
        // Layer-3 site map: PC → (handler, when-state) (§5.4/§7.2, P7-4a).  The
        // table stores each reaction handler's entry address + id; the when-state
        // rides along as a host-rendered comment (no on-device strings, §4.3).
        // The fault-time PC decode that consumes this is P7-4b.
        let sites = layer3::site_map(module);
        self.line("/* Layer-3 site map: PC -> (handler, when-state) (§5.4/§7.2, P7-4a) */");
        if sites.is_empty() {
            self.line("#define __SITE_COUNT 0U");
            self.line("static void (* const __site_fn[1])(void) = {0};");
            self.line("static const uint32_t __site_rid[1] = {0U};");
        } else {
            self.line(&format!("#define __SITE_COUNT {}U", sites.len()));
            let fns: Vec<String> = sites.iter().map(|s| s.handler.clone()).collect();
            let rids: Vec<String> = sites.iter().map(|s| format!("{}U", s.reaction_id)).collect();
            self.line(&format!(
                "static void (* const __site_fn[__SITE_COUNT])(void) = {{ {} }};",
                fns.join(", ")
            ));
            self.line(&format!(
                "static const uint32_t __site_rid[__SITE_COUNT] = {{ {} }};",
                rids.join(", ")
            ));
            for (i, s) in sites.iter().enumerate() {
                let ws = if s.when_state.is_empty() {
                    "any".to_string()
                } else {
                    s.when_state.iter().map(|(d, st)| format!("{d}={st}")).collect::<Vec<_>>().join(", ")
                };
                self.line(&format!("/* site[{}] = {} [{}] when {{ {} }} */", i, s.handler, s.trigger, ws));
            }
        }
        self.line("/* fault record (read by the host decoder) — structured, no strings (§4.3) */");
        self.line("volatile uint32_t __fault_addr = 0U;");
        self.line("volatile uint32_t __fault_owner = 0xFFFFFFFFUL; /* index, or 0xFFFFFFFF = unclaimed/invalid */");
        self.line("volatile uint32_t __fault_cfsr = 0U;");
        self.line("volatile uint32_t __fault_pc = 0U;   /* stacked return address of the faulting instruction (P7-4b) */");
        self.line("volatile uint32_t __fault_site = 0xFFFFFFFFUL; /* owning reaction id, or 0xFFFFFFFF = unattributed (P7-4b) */");
        self.line("volatile uint32_t __fault_pending = 0U;");
        // P7-4b: the decoder proper takes the exception-frame pointer (recovered
        // by the naked trampoline below) so it can read the *stacked* PC — the
        // return address of the faulting instruction — and attribute it to a
        // handler site via a nearest-below scan over the site table.
        self.line("void __hardfault_decode(uint32_t *__frame) {");
        self.indent += 1;
        self.line("uint32_t __pc = __frame[6]; /* stacked PC (offset 24 in the exception frame) */");
        self.line("uint32_t __cfsr = *(volatile uint32_t *)0xE000ED28UL; /* SCB CFSR */");
        self.line("uint32_t __a = 0U;");
        self.line("uint32_t __o = 0xFFFFFFFFUL;");
        // BFAR holds the faulting address only when CFSR.BFARVALID (bit 15) is set;
        // otherwise it is stale/undefined, so don't attribute an address.
        self.line("if (__cfsr & 0x00008000UL) { /* BFARVALID */");
        self.indent += 1;
        self.line("__a = *(volatile uint32_t *)0xE000ED38UL; /* SCB BFAR */");
        self.line("for (uint32_t __i = 0U; __i < __OWNER_COUNT; __i++) {");
        self.indent += 1;
        self.line("if (__a >= __owner_start[__i] && __a < __owner_end[__i]) { __o = __i; break; }");
        self.indent -= 1;
        self.line("}");
        self.indent -= 1;
        self.line("}");
        // Attribute the faulting PC to the owning handler site: the greatest entry
        // address <= PC (nearest-below), consuming both site tables (§5.4/§7.2).
        self.line("uint32_t __site = 0xFFFFFFFFUL; uint32_t __best = 0U;");
        self.line("for (uint32_t __i = 0U; __i < __SITE_COUNT; __i++) {");
        self.indent += 1;
        self.line("uint32_t __fa = (uint32_t)(uintptr_t)__site_fn[__i];");
        self.line("if (__fa <= __pc && __fa >= __best) { __best = __fa; __site = __site_rid[__i]; }");
        self.indent -= 1;
        self.line("}");
        self.line("__fault_addr = __a; __fault_owner = __o; __fault_cfsr = __cfsr;");
        self.line("__fault_pc = __pc; __fault_site = __site; __fault_pending = 1U;");
        // Audit A6 (was: "safe-state drive is a later phase"): a Layer-3 fault
        // now drives every device to its safe state and applies the declared
        // §5.6 policy, carrying the decoded pc/addr/site into the .noinit latch.
        self.line("__enter_safe_state(1U, __pc, __a, __site); /* Layer 3 → safe (§5.4/§5.6, audit A6) */");
        self.indent -= 1;
        self.line("}");
        // The HardFault vector target is a naked trampoline: recover the active
        // stack pointer (MSP unless EXC_RETURN bit 2 selects PSP) as the frame
        // pointer in r0 and tail-branch to the decoder — no prologue disturbs the
        // exception frame before we read it.
        self.line("__attribute__((naked)) void HardFault_Handler(void) {");
        self.indent += 1;
        self.line("__asm volatile (");
        self.indent += 1;
        self.line("\"tst lr, #4\\n\"       /* EXC_RETURN bit 2: 0 = MSP, 1 = PSP */");
        self.line("\"ite eq\\n\"");
        self.line("\"mrseq r0, msp\\n\"");
        self.line("\"mrsne r0, psp\\n\"");
        self.line("\"b __hardfault_decode\\n\"");
        self.indent -= 1;
        self.line(");");
        self.indent -= 1;
        self.line("}");
    }

    fn emit_header_metal(&mut self, module: &SirModule) {
        self.line("/* Generated by silicac — do not edit.  Freestanding metal target (§6.2/§6.4). */");
        self.line("#include <stdint.h>");
        self.line("");
        self.line("/* Memory barriers (§4.2/§6.2): ordered MMIO + DMA/IRQ hand-off. */");
        self.line("#define __DSB() __asm__ volatile(\"dsb 0xf\" ::: \"memory\")");
        self.line("#define __DMB() __asm__ volatile(\"dmb 0xf\" ::: \"memory\")");
        self.line("#define __ISB() __asm__ volatile(\"isb 0xf\" ::: \"memory\")");
        self.line("");
        if module_has_bus_xfer(module) {
            self.line("/* I²C controller bit protocol (§3.5) — see std/i2c_controller.si.  The");
            self.line("   register *addresses* come from the device's declared regs; these are the");
            self.line("   bit conventions the bounded-poll `BusXfer` lowering encodes. */");
            self.line("#define __I2C_CR_START 0x1U          /* CR.start */");
            self.line("#define __I2C_CR_DIR_RD 0x2U         /* CR.dir = read */");
            self.line("#define __I2C_SR_DONE 0x1U           /* SR.done */");
            self.line("#define __I2C_SR_ERR 0xEU            /* SR.nak | arblost | timeout */");
            self.line("");
            self.line("/* Cooperative bus suspension (§5.2): the reaction that owns the in-flight");
            self.line("   transaction, and NVIC enable/disable for the controller's completion IRQ.");
            self.line("   A wedged bus never raises the IRQ → the owner stays in flight and the");
            self.line("   watchdog catches it (§5.6), matching the simulator's `Hang`. */");
            self.line("static volatile int32_t __bus_owner = -1;");
            self.line("#define __NVIC_ISER0 (*(volatile uint32_t *)0xE000E100UL)");
            self.line("#define __NVIC_ICER0 (*(volatile uint32_t *)0xE000E180UL)");
            self.line("#define __NVIC_ICPR0 (*(volatile uint32_t *)0xE000E280UL)");
            self.line("#define __BUS_IRQN 8U                /* nRF52840 SPI0/TWI0 line; the mock controller raises it (E1) */");
            self.line("static inline void __bus_irq_enable(void)  { __NVIC_ISER0 = (1UL << __BUS_IRQN); }");
            self.line("static inline void __bus_irq_disable(void) { __NVIC_ICER0 = (1UL << __BUS_IRQN); }");
            // The completion line is *level* (the controller holds it asserted until the next
            // transaction begins).  Across re-fires this leaves a stale NVIC pending after the
            // handler disables the line; arming the next transaction would then take it
            // spuriously (before the new transfer completes).  Clear pending at each kick so a
            // fresh transaction only fires on its own completion (§5.2, audit P3-1).
            self.line("static inline void __bus_irq_clear_pending(void) { __NVIC_ICPR0 = (1UL << __BUS_IRQN); }");
            self.line("");
        }
        self.line("/* BASEPRI access for priority-ceiling critical sections (§5.5). */");
        self.line("#define __set_BASEPRI(v) __asm__ volatile(\"msr basepri, %0\" :: \"r\"((uint32_t)(v)) : \"memory\")");
        self.line("/* Conditional raise: writes only if it tightens the mask (never loosens an outer ceiling; audit A3). */");
        self.line("#define __set_BASEPRI_MAX(v) __asm__ volatile(\"msr basepri_max, %0\" :: \"r\"((uint32_t)(v)) : \"memory\")");
        self.line("static inline uint32_t __get_BASEPRI(void) { uint32_t __r; __asm__ volatile(\"mrs %0, basepri\" : \"=r\"(__r)); return __r; }");
        self.line("");
        self.line("/* Symbols provided by the generated linker script (§6.4). */");
        self.line("extern uint32_t _estack;");
        self.line("extern uint32_t _sidata, _sdata, _edata, _sbss, _ebss;");
    }

    /// Emit the vector table + reset/startup (§6.4): copy `.data`, zero `.bss`,
    /// configure pins, run `sys.start`, program TIMER1 (`every`) and GPIOTE/NVIC
    /// (`on <pin>.falling`), then idle in WFI.  `every` is dispatched from
    /// `TIMER1_IRQHandler` (§4.5); `on` events from `GPIOTE_IRQHandler` (§4.1).
    ///
    /// GPIOTE/NVIC register details are nRF-specific and live in this nRF52840
    /// target (SIR stays neutral); SysTick/NVIC are at architectural SCS
    /// addresses.  Modelling GPIOTE as a std device with full event routing is a
    /// documented refinement.
    fn emit_metal_startup(&mut self, module: &SirModule) {
        const GPIOTE_BASE: u64 = 0x4000_6000;
        const GPIOTE_IRQN: usize = 6;
        const BUS_IRQN: usize = 8; // nRF52840 SPI0/TWI0 line (matches __BUS_IRQN)

        // The TIMER2 system tick (P6-6, replaces SysTick) is needed for `now()`
        // (its wrap high word), `within` deadline bookkeeping, await re-checks, and
        // — when a watchdog exists — the 1 ms wake cadence the idle-loop feed relies
        // on (without it the CPU could sleep past the watchdog timeout between
        // `every` fires).  `every` itself runs on TIMER1 (P1-4).
        let await_ids: Vec<usize> = {
            let mut v: Vec<usize> = module
                .reactions
                .iter()
                .filter(|r| body_has_await(&r.body))
                .map(|r| r.id)
                .collect();
            v.sort_unstable();
            v
        };
        // One shared condition for both printers (audit C6).
        let needs_tick = crate::backend::module_needs_tick(module);
        let timer = match timer_plan(module) {
            Ok(p) => p,
            Err(e) => {
                self.line(&format!("#error \"{}\"", e));
                None
            }
        };

        // Collect `on <pin>.falling` bindings → one GPIOTE channel per event.
        // (channel, port_base, pin, hw_priority_byte, [reaction ids])
        let mut events: Vec<(usize, u64, u8, u8, Vec<usize>)> = Vec::new();
        for ev in &module.events {
            let rs: Vec<usize> = module
                .reactions
                .iter()
                .filter(|r| matches!(r.trigger, SirTrigger::Event(e) if e == ev.id))
                .map(|r| r.id)
                .collect();
            if rs.is_empty() {
                continue;
            }
            let prio = module
                .reactions
                .iter()
                .filter(|r| rs.contains(&r.id))
                .map(|r| r.priority)
                .max()
                .unwrap_or(self.max_priority);
            let base = self.device_bases.get(&ev.device).copied().unwrap_or(0);
            events.push((events.len(), base, ev.pin_index.unwrap_or(0), self.basepri_byte(prio), rs));
        }

        self.line("/* default handler for unused vectors */");
        self.line("static void __default_handler(void) { for (;;) {} }");
        self.line("void Reset_Handler(void);");

        // Layer-3 fault decoder: address-ownership table + HardFault handler.
        self.emit_fault_decoder(module);

        // Audit A2: periods coalesced by the ISR overrun catch-up, observable
        // via nm/debugger (the on-metal trace ring is P8-E4).
        if needs_tick || timer.is_some() {
            self.emit_newline();
            self.line("static volatile uint32_t __si_ticks_skipped = 0U; /* overrun catch-up count (audit A2) */");
        }

        // TIMER2 system-tick handler (P6-6, replaces SysTick): a 1 ms COMPARE that
        // maintains the `now()` wrap high word + ticks down `within` deadlines and
        // suspended awaits.  Firing every 1 ms it also wakes `wfi` for the watchdog
        // feed.  (`now()` itself reads the live counter via CAPTURE — see __now_ns.)
        if needs_tick {
            self.emit_newline();
            let evt0 = TICK_TIMER_BASE + 0x140; // EVENTS_COMPARE[0]
            let cc0 = TICK_TIMER_BASE + 0x540; // CC[0]
            self.line("/* TIMER2 1ms tick: now() wrap + within-deadline/await countdown (§4.5/P6-6) */");
            self.line("void TIMER2_IRQHandler(void) {");
            self.indent += 1;
            self.line(&format!("if (*(volatile uint32_t *)0x{:08x}UL != 0U) {{", evt0));
            self.indent += 1;
            self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = 0U; /* clear EVENTS_COMPARE[0] */", evt0));
            self.line("__DSB();");
            // Re-arm with overrun catch-up (audit A2): nRF COMPARE fires on
            // *equality*, so a CC re-armed behind the live counter would stay
            // silent until the 32-bit wrap (~71 min).  Capture the counter into
            // this same CC (clobber-then-rewrite — no spare channel needed) and
            // advance the schedule by whole periods until it leads.
            let cap0 = TICK_TIMER_BASE + 0x040; // TASKS_CAPTURE[0]
            self.line(&format!("{{ uint32_t __cc = *(volatile uint32_t *)0x{cc0:08x}UL + {TICK_PERIOD_US}UL;"));
            self.line(&format!("  *(volatile uint32_t *)0x{cap0:08x}UL = 1UL; /* TASKS_CAPTURE[0]: CC[0] = live counter */"));
            self.line(&format!("  uint32_t __cnt = *(volatile uint32_t *)0x{cc0:08x}UL;"));
            self.line(&format!("  while ((int32_t)(__cc - __cnt) <= 0) {{ __cc += {TICK_PERIOD_US}UL; __si_ticks_skipped++; }}"));
                self.line("  if (__si_ticks_skipped != 0U) { __trace(4U, __si_ticks_skipped); } /* audit E4 */");
            self.line(&format!("  *(volatile uint32_t *)0x{cc0:08x}UL = __cc; /* CC[0] re-armed strictly ahead */ }}"));
            // now() 64-bit extension: sample the counter, bump the high word on a
            // 32-bit wrap (the 1 ms tick always catches the ~4295 s wrap).
            if module_uses_now(module) {
                let cap2 = TICK_TIMER_BASE + 0x040 + 8; // TASKS_CAPTURE[2]
                let cc2 = TICK_TIMER_BASE + 0x540 + 8; // CC[2]
                self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = 1UL; /* TASKS_CAPTURE[2] */", cap2));
                self.line(&format!("{{ uint32_t __c = *(volatile uint32_t *)0x{:08x}UL; /* CC[2] */", cc2));
                self.line("  if (__c < __tick_last) { __now_high++; } /* counter wrapped */");
                self.line("  __tick_last = __c; }");
            }
            // §4.5/§5.6 — tick down each armed `within` deadline.  A reaction that
            // is back to idle disarms; one still in flight when its countdown hits
            // zero overran → latch `__deadline_missed` (stops the watchdog feed).
            if !self.deadline_ticks.is_empty() {
                let mut ids: Vec<usize> = self.deadline_ticks.keys().copied().collect();
                ids.sort_unstable();
                for id in ids {
                    self.line(&format!(
                        "if (__rf_{id}.__state == 0U) {{ __deadline_{id} = 0U; }} else if (__deadline_{id} != 0U && --__deadline_{id} == 0U) {{ __deadline_missed = 1U; }}",
                    ));
                }
            }
            // §5.2 (P6-5) — re-check each await suspended on this 1ms tick: count
            // its `within` budget down, then re-enter the dispatcher (which resumes
            // on success, faults on a zero budget, or stays suspended).
            for id in &await_ids {
                self.line(&format!(
                    "if (__rf_{id}.__await != 0U) {{ if (__rf_{id}.__await_deadline != 0U) {{ --__rf_{id}.__await_deadline; }} __react_{id}_run(); }}",
                ));
            }
            if self.tickless {
                // §7.4 (audit E6): self-disarm when nothing needs the tick.
                let mut idle_terms: Vec<String> = await_ids
                    .iter()
                    .map(|id| format!("__rf_{id}.__await == 0U"))
                    .collect();
                let mut dids: Vec<usize> = self.deadline_ticks.keys().copied().collect();
                dids.sort_unstable();
                idle_terms.extend(dids.iter().map(|id| format!("__deadline_{id} == 0U")));
                let intenclr = TICK_TIMER_BASE + 0x308;
                self.line(&format!(
                    "if ({}) {{ *(volatile uint32_t *)0x{:08x}UL = 0x10000UL; /* tickless: INTENCLR COMPARE[0] (audit E6) */ }}",
                    idle_terms.join(" && "),
                    intenclr
                ));
            }
            self.indent -= 1;
            self.line("}");
            self.indent -= 1;
            self.line("}");
        }

        // TIMER1 handler: a free-running 1 MHz counter with one compare channel
        // per `every` reaction; on compare, re-arm (CC += period) and dispatch
        // (§4.5 P1-4).  Replaces the 1 ms-quantized SysTick prescaler.
        if let Some(plan) = &timer {
            self.emit_newline();
            self.line("/* every -> TIMER1 compare dispatch (§4.5, 1us ticks, exact period) */");
            self.line("void TIMER1_IRQHandler(void) {");
            self.indent += 1;
            for (idx, (id, ticks)) in plan.channels.iter().enumerate() {
                let evt = TIMER_BASE + 0x140 + 4 * idx as u64; // EVENTS_COMPARE[idx]
                let cc = TIMER_BASE + 0x540 + 4 * idx as u64; // CC[idx]
                self.line(&format!("if (*(volatile uint32_t *)0x{:08x}UL != 0U) {{", evt));
                self.indent += 1;
                self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = 0U; /* clear EVENTS_COMPARE[{}] */", evt, idx));
                self.line("__DSB();");
                // Re-arm with overrun catch-up (audit A2) — same technique as
                // the TIMER2 tick: capture the live counter into this CC and
                // advance the schedule by whole periods until it leads, else a
                // late ISR strands the channel until the 32-bit wrap (~71 min).
                let cap = TIMER_BASE + 0x040 + 4 * idx as u64; // TASKS_CAPTURE[idx]
                self.line(&format!("{{ uint32_t __cc = *(volatile uint32_t *)0x{cc:08x}UL + {ticks}UL;"));
                self.line(&format!("  *(volatile uint32_t *)0x{cap:08x}UL = 1UL; /* TASKS_CAPTURE[{idx}]: CC[{idx}] = live counter */"));
                self.line(&format!("  uint32_t __cnt = *(volatile uint32_t *)0x{cc:08x}UL;"));
                self.line(&format!("  while ((int32_t)(__cc - __cnt) <= 0) {{ __cc += {ticks}UL; __si_ticks_skipped++; }}"));
                self.line("  if (__si_ticks_skipped != 0U) { __trace(4U, __si_ticks_skipped); } /* audit E4 */");
                self.line(&format!("  *(volatile uint32_t *)0x{cc:08x}UL = __cc; /* CC[{idx}] re-armed strictly ahead */ }}"));
                self.line(&format!("{}();", reaction_fn_name(*id)));
                self.indent -= 1;
                self.line("}");
            }
            self.indent -= 1;
            self.line("}");
        }

        // GPIOTE handler: clear the channel event, dispatch the bound reactions.
        if !events.is_empty() {
            self.emit_newline();
            self.line("/* on <pin>.falling -> GPIOTE IRQ dispatch (§4.1) */");
            self.line("void GPIOTE_IRQHandler(void) {");
            self.indent += 1;
            for (ch, _base, _pin, _prio, rs) in &events {
                let events_in = GPIOTE_BASE + 0x100 + 4 * (*ch as u64);
                self.line(&format!("if (*(volatile uint32_t *)0x{:08x}UL != 0U) {{", events_in));
                self.indent += 1;
                self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = 0U; /* clear EVENTS_IN[{}] */", events_in, ch));
                // §4.2/P1-1: ensure the event clear reaches the peripheral before
                // dispatch/return, so the interrupt does not spuriously re-enter.
                self.line("__DSB();");
                for id in rs {
                    self.line(&format!("{}();", reaction_fn_name(*id)));
                }
                self.indent -= 1;
                self.line("}");
            }
            self.indent -= 1;
            self.line("}");
        }

        // Bus completion IRQ (§5.2): resume the in-flight reaction's dispatcher.
        // Only one transaction is in flight at a time, tracked by `__bus_owner`.
        let bus_reactions: Vec<usize> = module.reactions.iter().filter(|r| r.yields).map(|r| r.id).collect();
        if module_has_bus_xfer(module) && !bus_reactions.is_empty() {
            self.emit_newline();
            self.line("/* bus completion IRQ (§5.2): resume the in-flight reaction (§5.1 single owner) */");
            self.line("void __BUS_IRQHandler(void) {");
            self.indent += 1;
            self.line("__bus_irq_disable();");
            // §4.2/P1-1: DSB+ISB so the NVIC disable takes effect (no further
            // instances of this IRQ are taken) before the handler proceeds.
            self.line("__DSB();");
            self.line("__ISB();");
            self.line("int32_t __o = __bus_owner;");
            self.line("__bus_owner = -1;");
            self.line("switch (__o) {");
            self.indent += 1;
            for id in &bus_reactions {
                self.line(&format!("case {id}: __react_{id}_run(); break;", id = id));
            }
            self.line("default: break;");
            self.indent -= 1;
            self.line("}");
            // P6-9: the owner released the bus (didn't re-claim) → grant it to the
            // highest-priority waiter (it re-enters its dispatcher and retries the
            // now-free kick).  One grant per completion; the rest wait their turn.
            let grant = self.bus_grant_order();
            if !grant.is_empty() {
                self.line("if (__bus_owner == -1) {");
                self.indent += 1;
                let mut first = true;
                for id in &grant {
                    let kw = if first { "if" } else { "else if" };
                    self.line(&format!("{kw} (__bus_waiting_{id}) __react_{id}_run();", kw = kw, id = id));
                    first = false;
                }
                self.indent -= 1;
                self.line("}");
            }
            self.indent -= 1;
            self.line("}");
        }
        self.emit_newline();

        // Vector table: system exceptions + external IRQs up to the highest used.
        self.line("/* Cortex-M vector table — placed at flash base by the linker (§6.4). */");
        self.line("__attribute__((section(\".vectors\"), used))");
        self.line("const void *const __vectors[] = {");
        self.indent += 1;
        let mut entries: Vec<(String, String)> = vec![
            ("&_estack".into(), "0  initial SP".into()),
            ("Reset_Handler".into(), "1  reset".into()),
            ("__default_handler".into(), "2  NMI".into()),
            ("HardFault_Handler".into(), "3  HardFault".into()),
        ];
        // Audit A19: vectors 4-6 (MemManage/BusFault/UsageFault) route to the
        // HardFault decoder — same exception-frame layout, so the Layer-3
        // decode works if anything ever enables them via SHCSR; the reserved
        // slots take the default handler instead of vectoring to address 0.
        entries.push(("HardFault_Handler".into(), "4  MemManage → Layer-3 decode (audit A19)".into()));
        entries.push(("HardFault_Handler".into(), "5  BusFault → Layer-3 decode (audit A19)".into()));
        entries.push(("HardFault_Handler".into(), "6  UsageFault → Layer-3 decode (audit A19)".into()));
        for i in 7..=10 {
            entries.push(("__default_handler".into(), format!("{}  reserved (audit A19)", i)));
        }
        entries.push(("__default_handler".into(), "11 SVCall".into()));
        entries.push(("__default_handler".into(), "12 reserved (audit A19)".into()));
        entries.push(("__default_handler".into(), "13 reserved (audit A19)".into()));
        entries.push(("__default_handler".into(), "14 PendSV".into()));
        entries.push(("__default_handler".into(), "15 SysTick (retired, P6-6)".into()));
        // External IRQs (index 16 + n).  Extend to the highest line used by GPIOTE
        // (`on` events), the bus completion IRQ (yielding reactions), TIMER1
        // (`every`), or TIMER2 (the system tick, P6-6).
        let has_bus = module_has_bus_xfer(module) && !bus_reactions.is_empty();
        let max_irq = [
            (!events.is_empty()).then_some(GPIOTE_IRQN),
            has_bus.then_some(BUS_IRQN),
            timer.is_some().then_some(TIMER_IRQN),
            needs_tick.then_some(TICK_TIMER_IRQN),
        ]
        .into_iter()
        .flatten()
        .max();
        if let Some(maxq) = max_irq {
            for irq in 0..=maxq {
                let (sym, note) = if irq == GPIOTE_IRQN && !events.is_empty() {
                    ("GPIOTE_IRQHandler".to_string(), format!("{} GPIOTE", 16 + irq))
                } else if irq == TIMER_IRQN && timer.is_some() {
                    ("TIMER1_IRQHandler".to_string(), format!("{} TIMER1 (every)", 16 + irq))
                } else if irq == TICK_TIMER_IRQN && needs_tick {
                    ("TIMER2_IRQHandler".to_string(), format!("{} TIMER2 (system tick)", 16 + irq))
                } else if irq == BUS_IRQN && has_bus {
                    ("__BUS_IRQHandler".to_string(), format!("{} bus completion", 16 + irq))
                } else {
                    ("__default_handler".to_string(), format!("{} IRQ{}", 16 + irq, irq))
                };
                entries.push((sym, note));
            }
        }
        for (sym, comment) in &entries {
            let cast = if sym == "0" { "0".to_string() } else { format!("(void *)&{}", strip_amp(sym)) };
            self.line(&format!("{:<28} /* {} */", format!("{},", cast), comment));
        }
        self.indent -= 1;
        self.line("};");
        self.emit_newline();

        self.line("void Reset_Handler(void) {");
        self.indent += 1;
        self.line("/* copy .data (flash LMA -> RAM VMA) */");
        self.line("uint32_t *src = &_sidata, *dst = &_sdata;");
        self.line("while (dst < &_edata) { *dst++ = *src++; }");
        self.line("/* zero .bss */");
        self.line("for (dst = &_sbss; dst < &_ebss; ) { *dst++ = 0U; }");
        self.line("/* §5.6 (audit A6): consult the .noinit fault latch from the previous boot */");
        self.line("if (__latch_magic == 0x53414645UL) {");
        self.line("    __fault_prev_kind = __latch_kind; __fault_prev_pc = __latch_pc;");
        self.line("    __fault_prev_addr = __latch_addr; __fault_prev_site = __latch_site;");
        self.line("    __latch_magic = 0U;");
        self.line("}");
        // Enable the FPU (CP10/CP11 full access) before any float instruction runs
        // (§4.3, P6-8) — otherwise an FP op UsageFaults on Cortex-M4F.
        if module.fpu {
            self.line("/* enable the FPU: CPACR CP10/CP11 full access (§4.3) */");
            self.line("*(volatile uint32_t *)0xE000ED88UL |= (0xFUL << 20);");
            self.line("__DSB(); __ISB();");
        }
        self.emit_newline();

        // Device init: output-pin directions (§6.4).
        let outputs: Vec<&SirPin> = module.pins.iter().filter(|p| p.output).collect();
        if !outputs.is_empty() {
            self.line("/* configure output pin directions */");
            for pin in outputs {
                let place = SirPlace::Reg {
                    device: pin.device,
                    reg_offset: pin.dir_reg_offset,
                    width: pin.dir_reg_width,
                    field_mask: 1u64 << pin.index,
                    field_shift: pin.index,
                    access: SirRegAccess::Rw,
                };
                let value = SirExpr::Bool(true);
                for l in self.emit_mmio_store(&place, &value) {
                    self.line(&l);
                }
            }
            self.emit_newline();
        }

        // Input pins with a pull resistor → PIN_CNF (nRF: 0x700 + 4*pin).
        let pulls: Vec<&SirPin> = module.pins.iter().filter(|p| !p.output && p.pull_up).collect();
        if !pulls.is_empty() {
            self.line("/* configure input pins: connect buffer + pull-up (PIN_CNF) */");
            for pin in pulls {
                let base = self.device_bases.get(&pin.device).copied().unwrap_or(0);
                let addr = base + 0x700 + 4 * pin.index as u64;
                self.line(&format!(
                    "*(volatile uint32_t *)0x{:08x}UL = 0xCUL; /* PIN_CNF[{}]: input, pull-up */",
                    addr, pin.index
                ));
            }
            self.emit_newline();
        }

        let sys_start: Vec<usize> = module
            .reactions
            .iter()
            .filter(|r| matches!(r.trigger, SirTrigger::SysStart))
            .map(|r| r.id)
            .collect();
        if !sys_start.is_empty() {
            self.line("/* run sys.start reactions, in declaration order */");
            for id in sys_start {
                self.line(&format!("{}();", reaction_fn_name(id)));
            }
            self.emit_newline();
        }

        // Program TIMER2 as the system tick (P6-6, replaces SysTick): a 1 MHz/1 µs
        // free-running 32-bit counter (so `now()` reads it live via CAPTURE) with a
        // 1 ms COMPARE[0] interrupt for deadline/await/watchdog bookkeeping, at the
        // lowest urgency (it touches no cells, so it needs no ceiling priority).
        if needs_tick {
            let ipr = 0xE000_E400u64 + TICK_TIMER_IRQN as u64; // NVIC IPR byte
            self.line("/* TIMER2: 1MHz free-running system tick for now()/deadlines/awaits (§4.5/P6-6) */");
            self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = 0UL; /* MODE = Timer */", TICK_TIMER_BASE + 0x504));
            self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = 3UL; /* BITMODE = 32-bit */", TICK_TIMER_BASE + 0x508));
            self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = {}UL; /* PRESCALER (16MHz>>{} = 1MHz) */", TICK_TIMER_BASE + 0x510, TIMER_PRESCALER, TIMER_PRESCALER));
            self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = 1UL; /* TASKS_CLEAR */", TICK_TIMER_BASE + 0x00C));
            self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = {}UL; /* CC[0] = 1ms tick */", TICK_TIMER_BASE + 0x540, TICK_PERIOD_US));
            self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = 0x10000UL; /* INTENSET: COMPARE[0] (bit 16) */", TICK_TIMER_BASE + 0x304));
            self.line(&format!("*(volatile uint8_t *)0x{:08x}UL = 0xE0U; /* NVIC IPR IRQ{} (TIMER2) priority: lowest */", ipr, TICK_TIMER_IRQN));
            self.line(&format!("*(volatile uint32_t *)0xE000E100UL = 0x{:x}UL; /* NVIC ISER0: enable TIMER2 (IRQ{}) */", 1u64 << TICK_TIMER_IRQN, TICK_TIMER_IRQN));
            self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = 1UL; /* TASKS_START */", TICK_TIMER_BASE + 0x000));
            self.emit_newline();
        }

        // Program TIMER1 for `every` (§4.5 P1-4): 1 MHz free-running 32-bit
        // counter, one compare channel per reaction, COMPARE interrupts enabled.
        if let Some(plan) = &timer {
            self.line("/* TIMER1: 1MHz free-running, one compare channel per `every` (§4.5) */");
            self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = 0UL; /* MODE = Timer */", TIMER_BASE + 0x504));
            self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = 3UL; /* BITMODE = 32-bit */", TIMER_BASE + 0x508));
            self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = {}UL; /* PRESCALER (16MHz>>{} = 1MHz) */", TIMER_BASE + 0x510, TIMER_PRESCALER, TIMER_PRESCALER));
            self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = 1UL; /* TASKS_CLEAR */", TIMER_BASE + 0x00C));
            let mut intenset = 0u64;
            for (idx, (_id, ticks)) in plan.channels.iter().enumerate() {
                let cc = TIMER_BASE + 0x540 + 4 * idx as u64;
                self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = {}UL; /* CC[{}] = period (ticks) */", cc, ticks, idx));
                intenset |= 1u64 << (16 + idx);
            }
            self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = 0x{:x}UL; /* INTENSET: COMPARE[0..] */", TIMER_BASE + 0x304, intenset));
            let prio = crate::backend::irq_plan(module)
                .iter()
                .find(|p| p.irqn == crate::backend::TIMER1_IRQN)
                .map(|p| p.ipr)
                .unwrap_or(0);
            self.line(&format!("*(volatile uint8_t *)0x{:08x}UL = 0x{:02x}U; /* NVIC IPR IRQ{} (TIMER1) priority */", 0xE000_E400u64 + TIMER_IRQN as u64, prio, TIMER_IRQN));
            self.line(&format!("*(volatile uint32_t *)0xE000E100UL = 0x{:x}UL; /* NVIC ISER0: enable TIMER1 (IRQ{}) */", 1u64 << TIMER_IRQN, TIMER_IRQN));
            self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = 1UL; /* TASKS_START */", TIMER_BASE + 0x000));
            self.emit_newline();
        }

        // Configure GPIOTE channels + NVIC for `on` events (§4.1, §5.5).
        if !events.is_empty() {
            self.line("/* GPIOTE channels (falling edge) + NVIC enable for `on` events */");
            for (ch, base, pin, prio, _rs) in &events {
                let cfg = GPIOTE_BASE + 0x510 + 4 * (*ch as u64);
                let intenset = GPIOTE_BASE + 0x304;
                // CONFIG: MODE=event(1) | PSEL(pin) | POLARITY=HiToLo(2).  Port 0
                // for the slice's single GPIO instance (multi-port is a refinement).
                let port = if *base == 0x5000_0300 { 1u64 } else { 0u64 };
                let config = 1u64 | ((*pin as u64) << 8) | (port << 13) | (2u64 << 16);
                self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = 0x{:x}UL; /* GPIOTE CONFIG[{}] */", cfg, config, ch));
                self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = 0x{:x}UL; /* GPIOTE INTENSET IN[{}] */", intenset, 1u64 << ch, ch));
                let _ = prio; // per-event priorities feed the shared-line max below (audit A14)
            }
            // Audit A14: ONE IPR write at the most urgent contender (lowest
            // byte).  The per-event write in the loop was last-write-wins on
            // the single shared GPIOTE line — declaring a high-priority button
            // after a low-priority one silently demoted the whole line.
            if let Some(ipr) = crate::backend::irq_plan(module)
                .iter()
                .find(|p| p.irqn == crate::backend::GPIOTE_IRQN)
                .map(|p| p.ipr)
            {
                self.line(&format!(
                    "*(volatile uint8_t *)0x{:08x}UL = 0x{:02x}U; /* NVIC IPR IRQ{} (GPIOTE): most urgent contender (audit A14) */",
                    0xE000_E400u64 + GPIOTE_IRQN as u64, ipr, GPIOTE_IRQN
                ));
            }
            self.line(&format!("*(volatile uint32_t *)0xE000E100UL = 0x{:x}UL; /* NVIC ISER0: enable GPIOTE */", 1u64 << GPIOTE_IRQN));
            self.emit_newline();
        }

        // Bus completion IRQ priority (§5.5): resume the reaction at its own
        // level so its cell critical sections still mask the right interrupts.
        // The IRQ is *enabled per-transaction* by `__bus_irq_enable()`, not here.
        if module_has_bus_xfer(module) && !bus_reactions.is_empty() {
            let pb = crate::backend::irq_plan(module)
                .iter()
                .find(|p| p.irqn == crate::backend::BUS_IRQN)
                .map(|p| p.ipr)
                .unwrap_or(0);
            self.line(&format!(
                "*(volatile uint8_t *)0x{:08x}UL = 0x{:02x}U; /* NVIC IPR IRQ{}: bus completion priority */",
                0xE000_E400u64 + BUS_IRQN as u64,
                pb,
                BUS_IRQN
            ));
            self.emit_newline();
        }

        // Configure + start the system watchdog over its declared registers
        // (§5.6; audit C4): the protocol is derived from the register names —
        // nRF RR0/CRV/START (std/nrf_wdt.si, the real peripheral) or the
        // abstract CR/RLR/KR (std/watchdog.si).
        let wdt_feed = module.watchdog_device.and_then(|wdt| {
            let regs = self.device_regs.get(&wdt);
            let proto = match regs.and_then(|r| crate::backend::wdt_protocol(r, module.watchdog_timeout_ns.unwrap_or(0))) {
                Some(p) => p,
                None => {
                    self.line("#error \"watchdog device missing RR0/CRV/START or CR/RLR/KR registers (§5.6)\"");
                    return None;
                }
            };
            self.line("/* configure + start the system watchdog (§5.6) */");
            for (addr, val, what) in &proto.start {
                self.line(&format!("*(volatile uint32_t *)0x{:08x}UL = 0x{:x}UL; /* {} */", addr, val, what));
            }
            self.emit_newline();
            Some(proto.feed)
        });

        if needs_tick || timer.is_some() || !events.is_empty() || module_has_bus_xfer(module) {
            self.line("__DSB();");
            self.line("__asm__ volatile(\"cpsie i\"); /* enable interrupts */");
            // ISB so any interrupt unmasked above is recognised immediately (P1-1).
            self.line("__ISB();");
            self.emit_newline();
        }

        // Idle loop.  With a watchdog, feed it on a clean return to idle — only
        // when no yielding reaction is mid-transaction (§5.6).  A hung reaction
        // never reaches here (non-yielding → stuck in its ISR) or never goes idle
        // (yielding → frame state != 0), so it is not fed and the watchdog resets.
        if let Some((feed_addr, feed_val)) = wdt_feed {
            let yielding: Vec<usize> = module.reactions.iter().filter(|r| r.yields).map(|r| r.id).collect();
            let mut idle = if yielding.is_empty() {
                "1".to_string()
            } else {
                yielding.iter().map(|id| format!("__rf_{}.__state == 0U", id)).collect::<Vec<_>>().join(" && ")
            };
            // §4.5/§5.6 — a missed `within` deadline permanently stops the feed.
            if !self.deadline_ticks.is_empty() {
                idle = format!("!__deadline_missed && ({})", idle);
            }
            self.line("for (;;) {");
            self.indent += 1;
            self.line(&format!("if ({}) {{ *(volatile uint32_t *)0x{:08x}UL = 0x{:x}UL; }} /* feed on clean idle (gated on deadline, §4.5/§5.6) */", idle, feed_addr, feed_val));
            self.line("__asm__ volatile(\"wfi\");");
            self.indent -= 1;
            self.line("}");
        } else {
            self.line("for (;;) { __asm__ volatile(\"wfi\"); }");
        }
        self.indent -= 1;
        self.line("}");
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    fn line(&mut self, s: &str) {
        let indent = "    ".repeat(self.indent);
        self.buf.push_str(&indent);
        self.buf.push_str(s);
        self.buf.push('\n');
    }

    fn emit_newline(&mut self) {
        self.buf.push('\n');
    }
}

// ─── Free helpers ─────────────────────────────────────────────────────────────

fn reaction_fn_name(id: usize) -> String {
    format!("__reaction_{}", id)
}

/// The I²C controller's SR error bit for a declared fault code name (§4.4/D14),
/// matching the `SR { done:bit[0], nak:bit[1], arblost:bit[2], timeout:bit[3] }`
/// fields of `std/i2c_controller.si`.  `None` for a code with no decodable SR
/// bit (it then falls through to the `match`'s `_` arm on metal).
pub fn i2c_fault_bit(code: &str) -> Option<u32> {
    match code {
        "nak" => Some(0x2),
        "arblost" => Some(0x4),
        "timeout" => Some(0x8),
        _ => None,
    }
}

/// Strip a leading `&` (vector-table symbols are pre-formatted with one for
/// `_estack`; functions don't carry it).
fn strip_amp(s: &str) -> &str {
    s.strip_prefix('&').unwrap_or(s)
}

/// Does any statement in `stmts` (recursing into `Critical`/`If` bodies)
/// satisfy `pred`?
// ── Width-checked arithmetic helpers (§4.3 / SIL-004) ───────────────────────

/// The C type name for a `(width, signed)` scalar (`uint32_t`, `int8_t`, …).
fn arith_cint(width: u8, signed: bool) -> String {
    format!("{}int{}_t", if signed { "" } else { "u" }, width)
}

/// Stable name for the helper implementing one arithmetic shape.
fn arith_helper_name(op: SirArithOp, mode: OverflowMode, width: u8, signed: bool) -> String {
    let o = match op {
        SirArithOp::Add => "add",
        SirArithOp::Sub => "sub",
        SirArithOp::Mul => "mul",
    };
    let m = match mode {
        OverflowMode::Trap => "trap",
        OverflowMode::Wrap => "wrap",
        OverflowMode::Saturate => "sat",
    };
    format!("__si_{}_{}_{}{}", o, m, if signed { "s" } else { "u" }, width)
}

/// The full `static inline` definition for one arithmetic helper.
fn arith_helper_def(op: SirArithOp, mode: OverflowMode, width: u8, signed: bool) -> String {
    let name = arith_helper_name(op, mode, width, signed);
    let t = arith_cint(width, signed);
    let ut = arith_cint(width, false);
    let (c_op, bop) = match op {
        SirArithOp::Add => ("+", "add"),
        SirArithOp::Sub => ("-", "sub"),
        SirArithOp::Mul => ("*", "mul"),
    };
    match mode {
        // Wrap: compute in the unsigned counterpart (defined two's-complement
        // wraparound) and reinterpret at the result type.
        OverflowMode::Wrap => format!(
            "static inline {t} {name}({t} a, {t} b) {{ return ({t})(({ut})a {c_op} ({ut})b); }}"
        ),
        // Trap: the default (SIL-004).  Overflow → safe-state.
        OverflowMode::Trap => format!(
            "static inline {t} {name}({t} a, {t} b) {{ {t} __r; \
             if (__builtin_{bop}_overflow(a, b, &__r)) __silica_overflow_trap(); return __r; }}"
        ),
        // Saturate: clamp to the type's min/max in the overflow direction.
        OverflowMode::Saturate => {
            let max = if signed {
                format!("({t})(((({ut})~(({ut})0)) >> 1))")
            } else {
                format!("({t})~(({ut})0)")
            };
            let min = if signed {
                format!("({t})(-__max - 1)")
            } else {
                format!("({t})0")
            };
            // Direction of a saturating overflow.
            let pos = if !signed {
                // unsigned: add/mul can only overflow high; sub only underflows.
                if op == SirArithOp::Sub { "0" } else { "1" }.to_string()
            } else {
                match op {
                    SirArithOp::Add | SirArithOp::Sub => "(a >= 0)".to_string(),
                    SirArithOp::Mul => "((a < 0) == (b < 0))".to_string(),
                }
            };
            format!(
                "static inline {t} {name}({t} a, {t} b) {{ {t} __r; \
                 if (__builtin_{bop}_overflow(a, b, &__r)) {{ {t} __max = {max}; {t} __min = {min}; \
                 __r = ({pos}) ? __max : __min; }} return __r; }}"
            )
        }
    }
}

/// Collect every distinct arithmetic shape used in the module so each gets one
/// emitted helper.
fn collect_arith(module: &SirModule) -> HashSet<(SirArithOp, OverflowMode, u8, bool)> {
    let mut set = HashSet::new();
    for r in &module.reactions {
        collect_arith_stmts(&r.body, &mut set);
    }
    for v in &module.vars {
        collect_arith_expr(&v.init, &mut set);
    }
    for s in &module.safe_seqs {
        collect_arith_stmts(&s.body, &mut set);
    }
    set
}

type FixedCombo = (FixedArithOp, OverflowMode, u8, bool, u8);

/// Stable name for a fixed-point mul/div helper (§4.3, P0-3c).
fn fixed_helper_name(op: FixedArithOp, mode: OverflowMode, width: u8, signed: bool, frac: u8) -> String {
    let o = match op {
        FixedArithOp::Mul => "fixmul",
        FixedArithOp::Div => "fixdiv",
    };
    let m = match mode {
        OverflowMode::Trap => "trap",
        OverflowMode::Wrap => "wrap",
        OverflowMode::Saturate => "sat",
    };
    format!("__si_{}_{}_{}{}_f{}", o, m, if signed { "s" } else { "u" }, width, frac)
}

/// `static inline` definition for one fixed-point mul/div helper.  Computes in a
/// 64-bit intermediate (so a `width ≤ 32` product/quotient cannot overflow it),
/// rescales by `frac`, then applies the overflow mode at `width`.
fn fixed_helper_def(op: FixedArithOp, mode: OverflowMode, width: u8, signed: bool, frac: u8) -> String {
    let name = fixed_helper_name(op, mode, width, signed, frac);
    let t = arith_cint(width, signed);
    let wide = if signed { "int64_t" } else { "uint64_t" };
    let (lo, hi): (i128, i128) = if signed {
        (-(1i128 << (width as u32 - 1)), (1i128 << (width as u32 - 1)) - 1)
    } else {
        (0, (1i128 << width as u32) - 1)
    };
    // The rescaled raw value, in the 64-bit intermediate.
    let raw = match op {
        FixedArithOp::Mul => format!("(({wide})a * ({wide})b) >> {frac}"),
        FixedArithOp::Div => format!("((({wide})a) << {frac}) / ({wide})b"),
    };
    let guard_div0 = if op == FixedArithOp::Div { "if (b == 0) __silica_overflow_trap(); " } else { "" };
    match mode {
        OverflowMode::Wrap => format!(
            "static inline {t} {name}({t} a, {t} b) {{ {guard_div0}{wide} __r = {raw}; return ({t})__r; }}"
        ),
        OverflowMode::Trap => format!(
            "static inline {t} {name}({t} a, {t} b) {{ {guard_div0}{wide} __r = {raw}; \
             if (__r < ({wide}){lo} || __r > ({wide}){hi}) __silica_overflow_trap(); return ({t})__r; }}"
        ),
        OverflowMode::Saturate => format!(
            "static inline {t} {name}({t} a, {t} b) {{ {guard_div0}{wide} __r = {raw}; \
             if (__r > ({wide}){hi}) __r = ({wide}){hi}; else if (__r < ({wide}){lo}) __r = ({wide}){lo}; return ({t})__r; }}"
        ),
    }
}

fn collect_fixed(module: &SirModule) -> HashSet<FixedCombo> {
    let mut set = HashSet::new();
    for r in &module.reactions {
        collect_fixed_stmts(&r.body, &mut set);
    }
    for v in &module.vars {
        collect_fixed_expr(&v.init, &mut set);
    }
    for s in &module.safe_seqs {
        collect_fixed_stmts(&s.body, &mut set);
    }
    set
}

fn collect_fixed_stmts(stmts: &[SirStmt], set: &mut HashSet<FixedCombo>) {
    for s in stmts {
        match s {
            SirStmt::Assign { value, .. } => collect_fixed_expr(value, set),
            SirStmt::RegWrite { writes, .. } => {
                writes.iter().for_each(|(_, _, _, v)| collect_fixed_expr(v, set));
            }
            SirStmt::If { cond, then } => {
                collect_fixed_expr(cond, set);
                collect_fixed_stmts(then, set);
            }
            SirStmt::Exit(e) => collect_fixed_expr(e, set),
            SirStmt::Critical { body, .. } => collect_fixed_stmts(body, set),
            SirStmt::Poll { cond, .. } | SirStmt::Await { cond, .. } => collect_fixed_expr(cond, set),
            SirStmt::DeviceOp { args, .. } | SirStmt::BusXfer { args, .. } => {
                args.iter().for_each(|a| collect_fixed_expr(a, set));
            }
            SirStmt::RingPush { value, .. } => collect_fixed_expr(value, set),
            SirStmt::Intrinsic(SirIntrinsic::HostIoPrint(e)) => collect_fixed_expr(e, set),
            _ => {}
        }
    }
}

fn collect_fixed_expr(expr: &SirExpr, set: &mut HashSet<FixedCombo>) {
    match expr {
        SirExpr::FixedArith { op, mode, frac_bits, width, signed, lhs, rhs } => {
            set.insert((*op, *mode, *width, *signed, *frac_bits));
            collect_fixed_expr(lhs, set);
            collect_fixed_expr(rhs, set);
        }
        SirExpr::Not(i) | SirExpr::Cast { inner: i, .. } | SirExpr::FixedCast { inner: i, .. } => {
            collect_fixed_expr(i, set)
        }
        SirExpr::BinOp(_, l, r) => {
            collect_fixed_expr(l, set);
            collect_fixed_expr(r, set);
        }
        SirExpr::Arith { lhs, rhs, .. } => {
            collect_fixed_expr(lhs, set);
            collect_fixed_expr(rhs, set);
        }
        _ => {}
    }
}

fn collect_arith_stmts(stmts: &[SirStmt], set: &mut HashSet<(SirArithOp, OverflowMode, u8, bool)>) {
    for s in stmts {
        match s {
            SirStmt::For { body, .. } => collect_arith_stmts(body, set),
            SirStmt::Assign { value, .. } => collect_arith_expr(value, set),
            SirStmt::RegWrite { writes, .. } => {
                writes.iter().for_each(|(_, _, _, v)| collect_arith_expr(v, set));
            }
            SirStmt::If { cond, then } => {
                collect_arith_expr(cond, set);
                collect_arith_stmts(then, set);
            }
            SirStmt::Exit(e) => collect_arith_expr(e, set),
            SirStmt::Critical { body, .. } => collect_arith_stmts(body, set),
            SirStmt::Poll { cond, .. } => collect_arith_expr(cond, set),
            SirStmt::Await { cond, .. } => collect_arith_expr(cond, set),
            SirStmt::DeviceOp { args, .. } | SirStmt::BusXfer { args, .. } => {
                args.iter().for_each(|a| collect_arith_expr(a, set));
            }
            SirStmt::RingPush { value, .. } => collect_arith_expr(value, set),
            SirStmt::RingPop { .. } => {}
            SirStmt::ArraySet { index, value, .. } => {
                collect_arith_expr(index, set);
                collect_arith_expr(value, set);
            }
            SirStmt::BufferSet { index, value, .. } => {
                collect_arith_expr(index, set);
                collect_arith_expr(value, set);
            }
            SirStmt::PoolAlloc { .. } => {}
            SirStmt::PoolFree { handle, .. } => collect_arith_expr(handle, set),
            SirStmt::PoolSet { handle, value, .. } => {
                collect_arith_expr(handle, set);
                collect_arith_expr(value, set);
            }
            SirStmt::Intrinsic(SirIntrinsic::HostIoPrint(e)) => collect_arith_expr(e, set),
            SirStmt::Intrinsic(_) => {}
            SirStmt::DriveSafe => {}
        }
    }
}

fn collect_arith_expr(expr: &SirExpr, set: &mut HashSet<(SirArithOp, OverflowMode, u8, bool)>) {
    match expr {
        SirExpr::Not(i) => collect_arith_expr(i, set),
        SirExpr::BinOp(_, l, r) => {
            collect_arith_expr(l, set);
            collect_arith_expr(r, set);
        }
        SirExpr::Arith { op, mode, width, signed, lhs, rhs } => {
            set.insert((*op, *mode, *width, *signed));
            collect_arith_expr(lhs, set);
            collect_arith_expr(rhs, set);
        }
        SirExpr::Cast { inner, .. } | SirExpr::FixedCast { inner, .. } => collect_arith_expr(inner, set),
        SirExpr::FixedArith { lhs, rhs, .. } => {
            collect_arith_expr(lhs, set);
            collect_arith_expr(rhs, set);
        }
        _ => {}
    }
}

pub fn any_stmt(stmts: &[SirStmt], pred: &dyn Fn(&SirStmt) -> bool) -> bool {
    stmts.iter().any(|s| {
        pred(s)
            || match s {
                SirStmt::Critical { body, .. } => any_stmt(body, pred),
                SirStmt::If { then, .. } => any_stmt(then, pred),
                SirStmt::For { body, .. } => any_stmt(body, pred),
                _ => false,
            }
    })
}

fn stmt_uses_stdio(s: &SirStmt) -> bool {
    matches!(
        s,
        SirStmt::Intrinsic(SirIntrinsic::HostIoPrint(_))
            | SirStmt::Intrinsic(SirIntrinsic::HostIoPrintStr(_))
            | SirStmt::Intrinsic(SirIntrinsic::HostIoFlush)
    )
}

fn trigger_comment(trigger: &SirTrigger) -> String {
    match trigger {
        SirTrigger::SysStart => "reaction: on sys.start".into(),
        SirTrigger::EveryNs(ns) => format!("reaction: every {}ns", ns),
        SirTrigger::Event(id) => format!("reaction: on event {}", id),
    }
}

/// True if any expression in the module reads the clock via `now()` (§4.5) —
/// gates the `__now_ns()` helper and the metal uptime counter.
pub fn module_uses_now(module: &SirModule) -> bool {
    module.reactions.iter().any(|r| stmts_have_now(&r.body))
}

fn stmts_have_now(stmts: &[SirStmt]) -> bool {
    stmts.iter().any(|s| match s {
        SirStmt::For { body, .. } => stmts_have_now(body),
        SirStmt::Assign { value, .. } => expr_has_now(value),
        SirStmt::RegWrite { writes, .. } => writes.iter().any(|(_, _, _, v)| expr_has_now(v)),
        SirStmt::If { cond, then } => expr_has_now(cond) || stmts_have_now(then),
        SirStmt::Exit(e) => expr_has_now(e),
        SirStmt::Critical { body, .. } => stmts_have_now(body),
        SirStmt::Poll { cond, .. } => expr_has_now(cond),
        SirStmt::Await { cond, .. } => expr_has_now(cond),
        SirStmt::DeviceOp { args, .. } | SirStmt::BusXfer { args, .. } => args.iter().any(expr_has_now),
        SirStmt::RingPush { value, .. } => expr_has_now(value),
        SirStmt::RingPop { .. } => false,
        SirStmt::ArraySet { index, value, .. } => expr_has_now(index) || expr_has_now(value),
        SirStmt::BufferSet { index, value, .. } => expr_has_now(index) || expr_has_now(value),
        SirStmt::PoolAlloc { .. } => false,
        SirStmt::PoolFree { handle, .. } => expr_has_now(handle),
        SirStmt::PoolSet { handle, value, .. } => expr_has_now(handle) || expr_has_now(value),
        SirStmt::Intrinsic(SirIntrinsic::HostIoPrint(e)) => expr_has_now(e),
        SirStmt::Intrinsic(_) => false,
        SirStmt::DriveSafe => false,
    })
}

fn expr_has_now(e: &SirExpr) -> bool {
    match e {
        SirExpr::Now => true,
        // Audit E6 (found by the tickless tests): `now() as u64` — a
        // Cast-wrapped Now — escaped this walker entirely, so a cast-only
        // program got NO tick and no wrap bookkeeping.
        SirExpr::Not(i) | SirExpr::Cast { inner: i, .. } | SirExpr::FixedCast { inner: i, .. } => {
            expr_has_now(i)
        }
        SirExpr::BinOp(_, l, r)
        | SirExpr::Arith { lhs: l, rhs: r, .. }
        | SirExpr::Cmp { lhs: l, rhs: r, .. } => expr_has_now(l) || expr_has_now(r),
        SirExpr::BufferGet { index, .. } | SirExpr::ArrayGet { index, .. } => expr_has_now(index),
        _ => false,
    }
}

/// True if any reaction body contains a yielding bus transaction.
fn module_has_bus_xfer(module: &SirModule) -> bool {
    module
        .reactions
        .iter()
        .any(|r| r.body.iter().any(|s| matches!(s, SirStmt::BusXfer { .. })))
}

/// True if any statement in `stmts` (recursively, through `if`/critical bodies)
/// is a `poll` — i.e. the reaction can fault via a poll timeout (§3.2).
pub fn body_has_poll(stmts: &[SirStmt]) -> bool {
    // `await` shares the bounded-fault wrapper (`__faulted` → disposition) on the
    // *host* / non-yielding path; on metal an await is a suspend segment instead.
    stmts.iter().any(|s| match s {
        SirStmt::Poll { .. } | SirStmt::Await { .. } => true,
        SirStmt::If { then, .. } => body_has_poll(then),
        SirStmt::For { body, .. } => body_has_poll(body),
        SirStmt::Critical { body, .. } => body_has_poll(body),
        _ => false,
    })
}

/// True if the reaction body contains an `await` (a suspend point, P6-5).  On
/// metal such a reaction is lowered as a yielding segment state machine (resumed
/// by the TIMER2 tick), not the bounded busy-recheck.  The resolver hoists await to the
/// top level, so a flat scan suffices.
pub fn body_has_await(stmts: &[SirStmt]) -> bool {
    stmts.iter().any(|s| matches!(s, SirStmt::Await { .. }))
}

/// True if the reaction body contains a yielding bus transfer (a bus segment) —
/// distinguishes bus-suspending reactions (resumed by the bus IRQ) from
/// await-suspending ones (resumed by the TIMER2 tick).
pub fn body_has_bus(stmts: &[SirStmt]) -> bool {
    stmts.iter().any(|s| matches!(s, SirStmt::BusXfer { .. }))
}

/// The reactions that issue a `BusXfer` on controller `device` (P6-9), as
/// `(reaction_id, priority)` sorted by priority descending then id ascending —
/// the arbitration order when the bus frees.
/// Audit A4: C type for a reaction-local / frame temp.  64-bit types keep
/// their width (`uint64_t`/`int64_t`) — an `instant` local used to truncate —
/// while narrower scalars stay the historical `uint32_t` (a narrow value in a
/// wider local is safe; only the 64→32 truncation was a bug).
fn local_c_type(ty: Option<&SirType>) -> &'static str {
    match ty.and_then(|t| t.scalar_bits_signed()) {
        Some((64, true)) => "int64_t",
        Some((64, false)) => "uint64_t",
        _ => "uint32_t",
    }
}

pub fn bus_contenders(module: &SirModule, device: usize) -> Vec<(usize, u8)> {
    let mut v: Vec<(usize, u8)> = module
        .reactions
        .iter()
        .filter(|r| r.body.iter().any(|s| matches!(s, SirStmt::BusXfer { device: d, .. } if *d == device)))
        .map(|r| (r.id, r.priority))
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    v
}

/// True if any controller is shared by ≥2 reactions (P6-9) — only then is the
/// per-bus arbitration (waiter flag + priority grant) emitted; a single-consumer
/// bus keeps the simpler single-owner path byte-for-byte.
pub fn module_has_bus_contention(module: &SirModule) -> bool {
    module
        .devices
        .iter()
        .any(|d| bus_contenders(module, d.id).len() >= 2)
}

fn expr_to_c_literal(expr: &SirExpr) -> String {
    match expr {
        SirExpr::Bool(b) => if *b { "1U".into() } else { "0U".into() },
        SirExpr::U64(n) => format!("{}ULL", n),
        // Float cell initializer (P6-8): a typed C float constant.
        SirExpr::FloatLit { bits, width } => {
            if *width == 32 {
                format!("((float){})", f32::from_bits(*bits as u32))
            } else {
                format!("((double){})", f64::from_bits(*bits))
            }
        }
        _ => "0".into(),
    }
}

/// Escape a byte slice into a C string literal body (no surrounding quotes).
fn c_escape_bytes(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len());
    for &b in bytes {
        match b {
            b'\n' => s.push_str("\\n"),
            b'\t' => s.push_str("\\t"),
            b'\r' => s.push_str("\\r"),
            b'\\' => s.push_str("\\\\"),
            b'"' => s.push_str("\\\""),
            0x20..=0x7e => s.push(b as char),
            // Fixed-width 3-digit octal, not `\xNN`: a C `\x` escape greedily
            // consumes *all* following hex digits, so `\xA9` before an ASCII
            // hex digit would merge into one larger value and corrupt the byte
            // stream.  An octal escape consumes at most 3 digits, so emitting
            // exactly 3 is unambiguous regardless of the next character.
            _ => {
                let _ = write!(s, "\\{:03o}", b);
            }
        }
    }
    s
}

// ─── Metal: linker script + RAM budget (§6.4, §5.3) ──────────────────────────

// ── Worst-case stack analysis (§5.3/SIL-005) ────────────────────────────────
// Reactions and ops never recurse (the resolver bans it), so the call graph is
// acyclic and the worst-case stack is a compile-time sum.  We over-approximate
// soundly from the SIR: each reaction's frame = its frame-local count × a word
// plus a fixed per-frame overhead; the worst-case ISR nesting stacks at most one
// frame per *distinct* static priority level (a reaction cannot preempt one at
// its own level — non-reentrant, run-to-completion), so the bound is the sum of
// the largest frame at each level, plus an exception frame per level and a base.

/// Machine word (Cortex-M, AAPCS) — each spilled local rounds up to this.
const STACK_WORD: u64 = 4;
/// Per active handler frame: saved registers + call args + spill headroom.
const FRAME_OVERHEAD: u64 = 96;
/// Cortex-M hardware exception stack frame pushed per nesting level, without FP
/// context (basic frame is 32 B; 64 B is the conservative no-FPU value).
const EXC_FRAME: u64 = 64;
/// Exception frame with FP context stacked: 32 B basic + S0–S15 + FPSCR +
/// reserved = 104 B.  Used when the SoC has an FPU (P6-8/P7-2 Finding B) so the
/// SIR estimate stays consistent with the measured `stackinfo` bound.
const EXC_FRAME_FP: u64 = 104;
/// Base context (main / startup / idle loop) plus headroom.
const STACK_BASE: u64 = 512;

#[derive(Debug, Clone, Copy)]
pub struct RamBudget {
    pub statics: u64,
    pub stack_reserve: u64,
    pub ram_size: u64,
}

impl RamBudget {
    pub fn used(&self) -> u64 {
        self.statics + self.stack_reserve
    }
}

/// Compute the static RAM footprint and check it against the RAM region
/// (validation gate #1, §5.3).  No dynamic allocation exists in the language, so
/// the total is `statics + reserved stack`; exceeding the region is an error.
pub fn ram_budget(module: &SirModule) -> Result<RamBudget, String> {
    let ram = module
        .memory
        .iter()
        .find(|r| r.is_ram())
        .ok_or("no RAM region found in board.soc.memory")?;
    // Model the generated C layout conservatively: lay statics out in declaration
    // order, aligning each to its natural alignment (so a u8 before a u64 incurs
    // the padding the C compiler would), so the gate doesn't undercount.
    let mut off = 0u64;
    for v in &module.vars {
        let size = v.ty.byte_size();
        let align = size.max(1); // scalars: align == size (1/2/4/8); Bytes/ptr = 4
        off = off.div_ceil(align) * align;
        off += size;
    }
    let statics = off;
    let stack = worst_case_stack(module);
    let budget = RamBudget { statics, stack_reserve: stack, ram_size: ram.size };
    if budget.used() > budget.ram_size {
        return Err(format!(
            "RAM budget exceeded: {} B (statics {} + worst-case stack {}) > {} B region '{}'",
            budget.used(), statics, stack, ram.size, ram.name
        ));
    }
    Ok(budget)
}

/// The flash/code region size from `board.soc.memory` — the ceiling for the
/// flash budget gate (audit #35 P1-3).  `None` if no flash region is declared.
pub fn flash_region_size(module: &SirModule) -> Option<u64> {
    module.memory.iter().find(|r| !r.is_ram()).map(|r| r.size)
}

/// Parse Berkeley-format `arm-none-eabi-size <elf>` output into `(text, data,
/// bss)` bytes (audit #35 P1-3).  Looks for the numeric data row under the
/// `text data bss …` header.
pub fn parse_size(output: &str) -> Option<(u64, u64, u64)> {
    for line in output.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 3 {
            if let (Ok(t), Ok(d), Ok(b)) =
                (cols[0].parse::<u64>(), cols[1].parse::<u64>(), cols[2].parse::<u64>())
            {
                return Some((t, d, b));
            }
        }
    }
    None
}

/// Enforce the flash/code-size budget (audit #35 P1-3), symmetric to the RAM
/// gate.  Flash footprint = `.text+.rodata` (`text`) + the `.data` LMA (`data`,
/// copied to RAM at startup); `.bss` is RAM-only.  Returns the bytes used or an
/// error when the firmware does not fit the flash region.
pub fn enforce_flash(text: u64, data: u64, flash_size: u64) -> Result<u64, String> {
    let used = text.saturating_add(data);
    if used > flash_size {
        return Err(format!(
            "flash budget exceeded: {} B (.text+.rodata {} + .data {}) > {} B flash region",
            used, text, data, flash_size
        ));
    }
    Ok(used)
}

/// The worst-case stack high-water mark (§5.3/SIL-005), in bytes.  A sound
/// over-approximation from the SIR: the sum, over distinct static priority
/// levels, of the largest reaction frame at that level (+ an exception frame),
/// plus a base context.  Recursion would make this unbounded, so it is banned in
/// the resolver.
pub fn worst_case_stack(module: &SirModule) -> u64 {
    let globals: HashSet<&str> = module.vars.iter().map(|v| v.name.as_str()).collect();
    // FP context (104 B) is stacked per preemption level on an FPU-bearing SoC
    // (P7-2); otherwise the conservative 64 B basic frame.
    let exc_frame = if module.fpu { EXC_FRAME_FP } else { EXC_FRAME };
    // Largest frame seen at each distinct priority level.
    let mut by_level: BTreeMap<u8, u64> = BTreeMap::new();
    for r in &module.reactions {
        let mut frame = HashSet::new();
        count_frame_vars(&r.body, &globals, &mut frame);
        let bytes = frame.len() as u64 * STACK_WORD + FRAME_OVERHEAD + exc_frame;
        let slot = by_level.entry(r.priority).or_insert(0);
        *slot = (*slot).max(bytes);
    }
    STACK_BASE + by_level.values().sum::<u64>()
}

/// Count a reaction's distinct frame-local slots (assignment targets + bus
/// destinations that are not module globals), recursing into `if`/critical.
fn count_frame_vars<'a>(stmts: &'a [SirStmt], globals: &HashSet<&str>, seen: &mut HashSet<&'a str>) {
    for s in stmts {
        match s {
            SirStmt::Assign { target: SirPlace::Var(n), .. } if !globals.contains(n.as_str()) => {
                seen.insert(n.as_str());
            }
            SirStmt::BusXfer { dst, .. } => {
                seen.insert(dst.as_str());
            }
            SirStmt::If { then, .. } => count_frame_vars(then, globals, seen),
            SirStmt::Critical { body, .. } => count_frame_vars(body, globals, seen),
            _ => {}
        }
    }
}

// ─── Metal: `every` → hardware TIMER compare (§4.5, audit #35 P1-4) ───────────

/// Default core clock for the nRF52840 if the board declares none.
pub const NRF52840_CORE_HZ: u64 = 64_000_000;
/// The system tick period — 1 ms (the reactive-scheduling granularity for
/// `within` deadlines + await re-checks + the watchdog wake cadence).  Since
/// P6-6 this is a TIMER2 COMPARE channel, not SysTick.
pub const TICK_PERIOD_NS: u64 = 1_000_000;
/// The 1 ms tick in TIMER ticks (1 µs each) — the COMPARE auto-rearm step.
pub const TICK_PERIOD_US: u64 = TICK_PERIOD_NS / 1_000;

/// nRF52840 TIMER1 — drives `every` (TIMER0/IRQ8 collides with the bus IRQ).
pub const TIMER_BASE: u64 = 0x4000_9000;
pub const TIMER_IRQN: usize = 9;

/// nRF52840 TIMER2 — the system tick base since P6-6: a free-running 1 MHz/1 µs
/// 32-bit counter giving `now()` µs resolution (read live via CAPTURE) plus a
/// 1 ms COMPARE interrupt that drives deadline/await/watchdog bookkeeping.
/// Retires SysTick; TIMER0/IRQ8 collides with the bus, TIMER1 drives `every`.
pub const TICK_TIMER_BASE: u64 = 0x4000_A000;
pub const TICK_TIMER_IRQN: usize = 10;
/// PCLK16M (16 MHz) prescaled by 2^4 → a 1 MHz / 1 µs-resolution timer.
pub const TIMER_PRESCALER: u64 = 4;
pub const TIMER_HZ: u64 = 16_000_000 >> TIMER_PRESCALER; // 1_000_000
/// Compare channels available on TIMER1 (one `every` reaction each).
pub const TIMER_CHANNELS: usize = 4;

#[derive(Debug, Clone)]
pub struct TimerPlan {
    /// `(reaction_id, period_ticks)` per `every` reaction — one CC channel each.
    pub channels: Vec<(usize, u64)>,
}

/// Plan the TIMER programming for the module's `every` reactions (§4.5 P1-4).
/// `Ok(None)` if there are none.  Period→ticks is **exact-or-error** against the
/// 1 µs TIMER tick (no 1 ms grid); errors on a sub-µs period, a period beyond
/// the 32-bit counter, or more `every` reactions than compare channels.
pub fn timer_plan(module: &SirModule) -> Result<Option<TimerPlan>, String> {
    let everys: Vec<(usize, u64)> = module
        .reactions
        .iter()
        .filter_map(|r| match r.trigger {
            SirTrigger::EveryNs(ns) => Some((r.id, ns)),
            _ => None,
        })
        .collect();
    if everys.is_empty() {
        return Ok(None);
    }
    if everys.len() > TIMER_CHANNELS {
        return Err(format!(
            "{} `every` reactions exceed TIMER1's {} compare channels (§4.5)",
            everys.len(),
            TIMER_CHANNELS
        ));
    }
    let ns_per_tick = 1_000_000_000 / TIMER_HZ; // 1000 ns at 1 MHz
    let mut channels = Vec::new();
    for (id, ns) in everys {
        if ns % ns_per_tick != 0 {
            return Err(format!(
                "`every` period {} ns is not a whole {} ns TIMER tick (§4.5 exact-or-error)",
                ns, ns_per_tick
            ));
        }
        let ticks = ns / ns_per_tick;
        if ticks == 0 {
            return Err(format!("`every` period {} ns is shorter than one TIMER tick", ns));
        }
        // Bound at 2^31-1 (not 2^32-1): the ISR's overrun catch-up compares
        // scheduled-vs-captured with signed 32-bit distance (audit A2), which is
        // only well-defined while a period fits in i32 (~35.8 min at 1 µs).
        if ticks > i32::MAX as u64 {
            return Err(format!(
                "`every` period {} ns ({} ticks) exceeds the TIMER's signed 32-bit horizon (max ~35 min; §4.5, audit A2)",
                ns, ticks
            ));
        }
        channels.push((id, ticks));
    }
    Ok(Some(TimerPlan { channels }))
}

/// The abstract priority of the module's periodic (`every`) reactions, used to
/// set the TIMER IRQ priority for the ceiling protocol (§5.5).
pub fn timer_priority(module: &SirModule) -> Option<u8> {
    module
        .reactions
        .iter()
        .filter(|r| matches!(r.trigger, SirTrigger::EveryNs(_)))
        .map(|r| r.priority)
        .max()
}

/// Generate the linker script from the board's memory regions (§6.4).
pub fn emit_linker_script(module: &SirModule) -> Result<String, String> {
    let flash = module
        .memory
        .iter()
        .find(|r| !r.is_ram())
        .ok_or("no flash/code region found in board.soc.memory")?;
    let ram = module
        .memory
        .iter()
        .find(|r| r.is_ram())
        .ok_or("no RAM region found in board.soc.memory")?;

    let mut s = String::new();
    let _ = writeln!(s, "/* Generated by silicac from board.soc.memory (§6.4) — do not edit. */");
    let _ = writeln!(s, "MEMORY");
    let _ = writeln!(s, "{{");
    let _ = writeln!(s, "  FLASH (rx) : ORIGIN = 0x{:08x}, LENGTH = {}", flash.origin, flash.size);
    let _ = writeln!(s, "  RAM  (rwx) : ORIGIN = 0x{:08x}, LENGTH = {}", ram.origin, ram.size);
    let _ = writeln!(s, "}}");
    let _ = writeln!(s, "ENTRY(Reset_Handler)");
    let _ = writeln!(s, "_estack = ORIGIN(RAM) + LENGTH(RAM);");
    let _ = writeln!(s, "SECTIONS");
    let _ = writeln!(s, "{{");
    let _ = writeln!(s, "  .vectors : {{ KEEP(*(.vectors)) }} > FLASH");
    let _ = writeln!(s, "  .text    : {{ *(.text*) *(.rodata*) }} > FLASH");
    let _ = writeln!(s, "  _sidata = LOADADDR(.data);");
    let _ = writeln!(s, "  .data : {{ . = ALIGN(4); _sdata = .; *(.data*) . = ALIGN(4); _edata = .; }} > RAM AT > FLASH");
    let _ = writeln!(s, "  .bss  : {{ . = ALIGN(4); _sbss = .; *(.bss*) *(COMMON) . = ALIGN(4); _ebss = .; }} > RAM");
    // §5.6 fault latch (audit A6): NOLOAD + outside _sbss.._ebss so startup
    // neither loads nor zeroes it — it must survive a reset.
    let _ = writeln!(s, "  .noinit (NOLOAD) : {{ . = ALIGN(4); *(.noinit) }} > RAM");
    // Freestanding firmware has no stack unwinder; drop ARM EHABI unwind tables
    // (the LLVM backend's `llc` emits `.ARM.exidx`, which would otherwise pull in
    // `__aeabi_unwind_cpp_pr0` — no libc here).  Harmless for the C backend too.
    let _ = writeln!(s, "  /DISCARD/ : {{ *(.ARM.exidx*) *(.ARM.extab*) }}");
    let _ = writeln!(s, "}}");
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c_escape_basics() {
        assert_eq!(c_escape_bytes(b"Hello\n"), "Hello\\n");
        assert_eq!(c_escape_bytes(b"say \"hi\""), "say \\\"hi\\\"");
    }

    #[test]
    fn c_escape_nonprintable_uses_fixed_octal() {
        // 0xA9 followed by an ASCII hex digit must NOT use `\xNN` (which would
        // greedily merge into one escape).  Fixed 3-digit octal is unambiguous.
        assert_eq!(c_escape_bytes(&[0xA9, b'A']), "\\251A");
        assert_eq!(c_escape_bytes(&[0x00, b'1']), "\\0001");
    }

    #[test]
    fn includes_stdio_for_print_nested_in_critical() {
        // After cell analysis a print can live inside a `Critical` body; the
        // header scan must recurse to still include <stdio.h> + the helper.
        let module = SirModule {
            reactions: vec![SirReaction {
                id: 0,
                trigger: SirTrigger::SysStart,
                body: vec![SirStmt::Critical {
                    ceiling: 1,
                    body: vec![SirStmt::Intrinsic(SirIntrinsic::HostIoPrintStr("hi\n".into()))],
                }],
                priority: 0,
                disposition: SirDisposition::Escalate,
                yields: false,
                deadline_ns: None,
                overflow: SirOverflow::Coalesce,
                when_state: vec![],
        locals: vec![],
            }],
            ..Default::default()
        };
        let c = CBackend::new().emit(&module);
        assert!(c.contains("#include <stdio.h>"), "missing stdio include for nested print");
        assert!(c.contains("__host_io_print"), "missing host_io helper for nested print");
    }

    #[test]
    fn emit_hello_world() {
        let module = SirModule {
            reactions: vec![SirReaction {
                id: 0,
                trigger: SirTrigger::SysStart,
                body: vec![SirStmt::Intrinsic(SirIntrinsic::HostIoPrintStr(
                    "Hello, World!\n".into(),
                ))],
                priority: 0,
                disposition: SirDisposition::Escalate,
                yields: false,
                deadline_ns: None,
                overflow: SirOverflow::Coalesce,
                when_state: vec![],
        locals: vec![],
            }],
            ..Default::default()
        };
        let c = CBackend::new().emit(&module);
        assert!(c.contains("__host_io_print"));
        assert!(c.contains("Hello, World!\\n"));
        assert!(c.contains("int main(void)"));
        assert!(c.contains("__reaction_0();"));
    }
}
