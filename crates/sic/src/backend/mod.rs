pub mod c;
pub mod llvm;
pub mod stackinfo;

use crate::sir::{SirModule, SirStmt};
use crate::backend::c::module_uses_now;

/// Which target a backend lowering is for.  Both targets are *consumers* of the
/// same SIR (§6.1); only the printer differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// Freestanding host program (Linux/macOS/Windows) — the existing path used
    /// by the simulator's C sibling and by `hello`/`blink`.
    Host,
    /// Bare-metal nRF52840 (Cortex-M4F): generated vector table, reset/startup,
    /// linker script, no libc (§6.2/§6.4).
    MetalNrf52840,
}

impl Target {
    /// The C compiler that should build this target's output by default.
    pub fn default_cc(self) -> &'static str {
        match self {
            Target::Host => "cc",
            Target::MetalNrf52840 => "arm-none-eabi-gcc",
        }
    }

    /// Extra compiler flags for this target.
    pub fn cc_flags(self) -> &'static [&'static str] {
        match self {
            Target::Host => &[],
            Target::MetalNrf52840 => &[
                "-mcpu=cortex-m4",
                "-mthumb",
                "-ffreestanding",
                "-nostdlib",
                "-nostartfiles",
                // Embedded default: optimise for size (flash is the scarce
                // resource); overridable with `--opt <level>` (audit #35 P1-2).
                "-Os",
                // Emit the toolchain's own stack accounting so the RAM budget
                // can be a *measured* bound, not a synthetic estimate (audit #35,
                // §5.3): `.ci` (per-function frames + call edges) and `.su`
                // (per-function frames) — parsed by `backend::stackinfo`.
                "-fstack-usage",
                "-fcallgraph-info=su,da",
            ],
        }
    }
}

/// Resolve a `--opt <level>` CLI override into a `-O…` flag (audit #35 P1-2).
/// Accepts a bare level (`s`, `2`, `z`, `0`…) or a full flag (`-O2`); `None`
/// means "use the target default already in `cc_flags()`".
pub fn opt_override_flag(opt: Option<&str>) -> Option<String> {
    opt.map(|o| {
        let o = o.trim();
        if o.starts_with("-O") {
            o.to_string()
        } else {
            format!("-O{o}")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metal_defaults_to_size_opt() {
        assert!(Target::MetalNrf52840.cc_flags().contains(&"-Os"), "metal default is -Os");
        assert!(!Target::MetalNrf52840.cc_flags().contains(&"-O1"));
    }

    #[test]
    fn opt_override_forms_a_flag() {
        assert_eq!(opt_override_flag(Some("s")).as_deref(), Some("-Os"));
        assert_eq!(opt_override_flag(Some("2")).as_deref(), Some("-O2"));
        assert_eq!(opt_override_flag(Some("-O3")).as_deref(), Some("-O3"));
        assert_eq!(opt_override_flag(None), None);
    }
}

/// Audit 2026-07-04 A17 — declared-but-unenforceable semantics are a compile
/// error on the metal target, not a silent no-op.  Two cases the backends
/// cannot deliver today:
///  * `within <d>` needs (a) a declared watchdog — the reset mechanism the
///    deadline rides on — and (b) a suspending (yielding/await) reaction; a
///    non-yielding body runs to completion in its ISR with no mid-handler
///    check (§4.5/§5.6).
///  * a non-default `on overflow` policy (`drop_newest`/`fault`) needs the
///    yielding trigger entry's in-flight tracking; a non-yielding reaction
///    executes in zero scheduler-visible time and coalesces by construction
///    (§5.1/D02; the sim's zero-time boundary is documented in §7.1).
/// The host simulator enforces both exactly, so this check is metal-only.
// ─── The shared METAL PLAN (audit 2026-07-04 C6) ────────────────────────────
// The c.rs and llvm.rs printers must stay independent (that is the point of a
// canary backend), but the DECISIONS — which IRQs exist, their priorities,
// when the TIMER2 tick is needed, where suspension segments split — must be
// made ONCE.  H3 (LLVM's unprogrammed bus IPR) and the LLVM tick condition
// missing the `within`-deadline term (found while building this) are exactly
// the divergence class this kills: both printers now consume these functions.

/// nRF52840 IRQ lines the generated firmware uses (one place, both backends).
pub const GPIOTE_IRQN: u8 = 6;
pub const BUS_IRQN: u8 = 8;
pub const TIMER1_IRQN: u8 = 9;
pub const TICK_IRQN: u8 = 10;

/// Map an abstract reaction priority to the hardware BASEPRI/NVIC byte (§5.5):
/// 3 NVIC priority bits at the top of the byte, level starting at 1 so a
/// ceiling is never 0.  Audit A14: clamped to 7 levels (the resolver caps
/// priorities at 5; 0xE0 stays the TIMER2 tick's).
pub fn basepri_byte(prio: u8, max_priority: u8) -> u8 {
    let level = (max_priority.saturating_sub(prio) + 1).min(7);
    level << 5
}

/// Whether the 1 ms TIMER2 system tick must run (§4.5/P6-6): now(), `within`
/// deadlines, suspended-await re-checks, time-based poll/await budgets (A18),
/// and the watchdog wake cadence all depend on it.
pub fn module_needs_tick(module: &SirModule) -> bool {
    module_uses_now(module)
        || module.reactions.iter().any(|r| r.deadline_ns.is_some())
        || module.watchdog_device.is_some()
        || module.reactions.iter().any(|r| {
            crate::backend::c::body_has_poll(&r.body) || crate::backend::c::body_has_await(&r.body)
        })
}

/// One NVIC line's plan: priority byte + whether boot enables it (the bus IRQ
/// is enabled per-transaction instead).
pub struct IrqPlan {
    pub irqn: u8,
    pub ipr: u8,
    pub enable_at_boot: bool,
    pub what: &'static str,
}

/// The complete NVIC plan for a module, in emission order.
pub fn irq_plan(module: &SirModule) -> Vec<IrqPlan> {
    let max_priority = module.reactions.iter().map(|r| r.priority).max().unwrap_or(0);
    let mut plan = Vec::new();
    if module_needs_tick(module) {
        // The tick touches no cells: lowest urgency, fixed 0xE0.
        plan.push(IrqPlan { irqn: TICK_IRQN, ipr: 0xE0, enable_at_boot: true, what: "TIMER2 tick" });
    }
    let timer_prio = module
        .reactions
        .iter()
        .filter(|r| matches!(r.trigger, crate::sir::SirTrigger::EveryNs(_)))
        .map(|r| r.priority)
        .max();
    if let Some(p) = timer_prio {
        plan.push(IrqPlan {
            irqn: TIMER1_IRQN,
            ipr: basepri_byte(p, max_priority),
            enable_at_boot: true,
            what: "TIMER1 every",
        });
    }
    // GPIOTE is ONE shared line: its priority is the most urgent contender
    // (audit A14 — per-event last-write-wins silently demoted the line).
    let event_prio = module
        .reactions
        .iter()
        .filter(|r| matches!(r.trigger, crate::sir::SirTrigger::Event(_)))
        .map(|r| r.priority)
        .max();
    if let Some(p) = event_prio {
        plan.push(IrqPlan {
            irqn: GPIOTE_IRQN,
            ipr: basepri_byte(p, max_priority),
            enable_at_boot: true,
            what: "GPIOTE events",
        });
    }
    // Bus completion resumes the owner at its own level (§5.5); the line is
    // enabled per-transaction, never at boot.
    if module.reactions.iter().any(|r| r.yields) {
        let p = module.reactions.iter().filter(|r| r.yields).map(|r| r.priority).max().unwrap_or(max_priority);
        plan.push(IrqPlan {
            irqn: BUS_IRQN,
            ipr: basepri_byte(p, max_priority),
            enable_at_boot: false,
            what: "bus completion",
        });
    }
    plan
}

/// Segment a reaction body at each top-level suspend point — a `BusXfer`
/// (resumed by the bus IRQ) or an `await` (resumed by the TIMER2 tick, P6-5).
/// Both are hoisted to the top level by the resolver; a critical cannot span
/// one.  Returns `(leading statements, the suspension)` pairs; the final
/// segment has no suspension.
pub fn split_segments(body: &[SirStmt]) -> Vec<(Vec<&SirStmt>, Option<&SirStmt>)> {
    let mut segs: Vec<(Vec<&SirStmt>, Option<&SirStmt>)> = Vec::new();
    let mut cur: Vec<&SirStmt> = Vec::new();
    for stmt in body {
        if matches!(stmt, SirStmt::BusXfer { .. } | SirStmt::Await { .. }) {
            segs.push((std::mem::take(&mut cur), Some(stmt)));
        } else {
            cur.push(stmt);
        }
    }
    segs.push((cur, None));
    segs
}

/// §5.6 (audit C4): the watchdog feed/start protocol, derived from the device's
/// declared register NAMES.  Two supported maps:
///   * nRF52 (std/nrf_wdt.si): RR0/CRV/START(+RREN) — feed = RR0 <= 0x6E524635;
///     start = CRV <= timeout in 32768 Hz ticks, RREN <= 1, START <= 1.
///   * abstract (std/watchdog.si): CR/RLR/KR — feed = KR <= 0xAAAA;
///     start = RLR <= timeout ms, CR <= 1, KR <= feed.
pub struct WdtProtocol {
    /// (address, value) of one feed store.
    pub feed: (u64, u64),
    /// Boot-time start sequence: (address, value, comment).
    pub start: Vec<(u64, u64, &'static str)>,
}

pub fn wdt_protocol(
    regs: &std::collections::HashMap<String, u64>,
    timeout_ns: u64,
) -> Option<WdtProtocol> {
    if let (Some(rr0), Some(crv), Some(start)) = (regs.get("RR0"), regs.get("CRV"), regs.get("START")) {
        // 32768 ticks per second; Renode/hardware clamp CRV at a minimum of 15.
        let ticks = ((timeout_ns as u128) * 32_768 / 1_000_000_000).max(15) as u64;
        let mut seq = vec![(*crv, ticks, "WDT CRV: reload (32768 Hz ticks)")];
        if let Some(rren) = regs.get("RREN") {
            seq.push((*rren, 1, "WDT RREN: enable reload channel 0"));
        }
        seq.push((*start, 1, "WDT TASKS_START"));
        seq.push((*rr0, 0x6E52_4635, "WDT RR0: initial feed (key)"));
        return Some(WdtProtocol { feed: (*rr0, 0x6E52_4635), start: seq });
    }
    if let (Some(cr), Some(rlr), Some(kr)) = (regs.get("CR"), regs.get("RLR"), regs.get("KR")) {
        let ms = timeout_ns / 1_000_000;
        return Some(WdtProtocol {
            feed: (*kr, 0xAAAA),
            start: vec![
                (*rlr, ms, "WDT RLR: reload (ms)"),
                (*cr, 1, "WDT CR: start"),
                (*kr, 0xAAAA, "WDT KR: initial feed"),
            ],
        });
    }
    None
}

pub fn metal_enforceability(module: &crate::sir::SirModule) -> Vec<String> {
    use crate::sir::{SirOverflow, SirStmt};
    fn has_await(stmts: &[SirStmt]) -> bool {
        stmts.iter().any(|s| match s {
            SirStmt::Await { .. } => true,
            SirStmt::If { then, .. } => has_await(then),
            SirStmt::Critical { body, .. } => has_await(body),
            _ => false,
        })
    }
    let mut errs = Vec::new();
    // Audit A19: the metal watchdog reload register is programmed in whole
    // milliseconds — a sub-ms timeout truncates to RLR = 0 (immediate expiry).
    if let Some(ns) = module.watchdog_timeout_ns {
        if ns < 1_000_000 {
            errs.push(format!(
                "watchdog timeout {} ns is below the 1 ms metal reload granularity (RLR would be 0 — immediate expiry; audit A19)",
                ns
            ));
        }
    }
    for r in &module.reactions {
        let suspends = r.yields || has_await(&r.body);
        if r.deadline_ns.is_some() {
            if module.watchdog_device.is_none() {
                errs.push(format!(
                    "reaction #{}: `within` requires a declared watchdog on the metal target (the deadline's reset mechanism; §4.5/§5.6, audit A17)",
                    r.id
                ));
            }
            if !suspends {
                errs.push(format!(
                    "reaction #{}: `within` on a non-suspending reaction is not enforceable on metal — the body runs to completion in its ISR with no mid-handler check (§4.5, audit A17)",
                    r.id
                ));
            }
        }
        if !suspends && r.overflow != SirOverflow::Coalesce {
            errs.push(format!(
                "reaction #{}: `on overflow {}` is not enforceable for a non-suspending reaction on metal (it coalesces by construction; §5.1/D02, audit A17)",
                r.id,
                match r.overflow { SirOverflow::DropNewest => "drop_newest", _ => "fault" }
            ));
        }
    }
    errs
}
