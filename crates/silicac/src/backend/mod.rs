pub mod c;
pub mod llvm;
pub mod stackinfo;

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
