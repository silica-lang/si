//! Name resolution and lowering to SIR.
//!
//! This pass walks the AST produced by the parser and:
//!
//! 1. Collects device/board/interface type declarations (incl. the std-lib).
//! 2. Resolves a program's `use board` into concrete [`SirDevice`] instances
//!    with a resolved register layout, and its pin bindings into typed pin
//!    references (with a duplicate-pad check — §3.3, Phase-0 gate #2).
//! 3. Lowers reactions: `every <dur>` → a periodic trigger, `on <pin>.<event>`
//!    → a resolved event source, pin ops (`led.set(x)`) → target-neutral
//!    register accesses (§6.5).
//! 4. Computes the static reaction↔cell access graph and the per-cell
//!    priority-ceiling critical sections (§5.5).
//! 5. Resolves a `sim` block's scripted injections to event ids (§7.1).
//!
//! Errors carry a [`Span`] (via [`Diag`]) so the caller can print
//! source-location context.

use std::collections::HashMap;

use crate::ast::*;
use crate::diag::Diag;
use crate::sir::*;

/// The typed-AST→SIR lowering-utility layer (audit #35 P7-9a): SIR constructors,
/// AST→SIR conversions, post-lowering analysis, and const-evaluation, extracted
/// from this driver into a stable boundary the resolver calls into.
mod lower;
use lower::*;

/// §4.7 (audit B3): the folded value of a top-level `const`.
#[derive(Debug, Clone, Copy)]
enum ConstDef {
    Int(u64),
    Bool(bool),
    /// Duration in ns — enters `const_eval` envs as an ns integer and carries
    /// `TimeKind::Duration` in expressions.
    Duration(u64),
    /// A fixed-point decimal literal: folds at each use site in the enclosing
    /// scale, exactly like writing the literal in place.
    Fixed { mantissa: u64, scale: u32 },
}

/// The typecheck pass (audit #35 P7-9b): the per-value/statement semantic gates
/// (time-kind + value-type checking) as `Resolver` methods in their own file,
/// behind the P7-9a lowering boundary.
mod typeck;

// ─── Error ────────────────────────────────────────────────────────────────────

/// Resolver diagnostics share the common [`Diag`] type with the parser.
pub type ResolveError = Diag;

// ─── Scope ────────────────────────────────────────────────────────────────────

/// What a name resolves to in the current scope.
#[derive(Debug, Clone)]
enum Binding {
    /// A local `let` variable (immutable).
    Local(String, SirType),
    /// A `cell` (shared mutable).
    Cell(String, SirType),
    /// A host-mode intrinsic device.
    IntrinsicDevice(IntrinsicDevice),
    /// A `use board <name> as <alias>` import.
    Board(String),
    /// A pin alias (`let led = board.led_user`).
    Pin(PinRef),
    /// A board device-instance alias (`let sensor = board.env`) — for composed
    /// devices whose ops are called (`sensor.read_temp()`).
    Device(InstanceRef),
    /// A device register, in scope inside that device's own op bodies (leaf
    /// MMIO): `OUT = 0` / `OUT.enable = 0` lowers to a `SirPlace::Reg`.
    Reg(RegInfo),
    /// A `use` alias pointing to another name.
    #[allow(dead_code)]
    Alias(Vec<String>),
}

/// A resolved reference to a board device instance.
#[derive(Debug, Clone)]
struct InstanceRef {
    device: usize,
    ty: String,
}

/// A device register (+ its fields), for lowering register references inside the
/// device's own op bodies to `SirPlace::Reg`.
#[derive(Debug, Clone)]
struct RegInfo {
    device: usize,
    offset: u64,
    width: u8,
    access: SirRegAccess,
    /// field name → (mask, shift, access).  Access is the field's own qualifier
    /// when it declares one, else the register's (§4.2/D04, audit #35 P0-2a) —
    /// so a `w1c` status bit inside an `rw` register lowers to a single masked
    /// write, not a read-modify-write that would clobber its siblings.
    fields: HashMap<String, (u64, u8, SirRegAccess)>,
    /// Reading the register has a side effect (`rc`, `pop_on_read`/`side_effect`,
    /// or any `rc` field), so an implicit read-modify-write of one field would
    /// disturb it (§4.2/D04, audit #35 P0-2b).
    read_side_effect: bool,
    /// The register carries `reserved` bits that must be preserved (§4.2, audit
    /// #35 P7-6b): a whole-register write of an arbitrary value is rejected, so
    /// the reserved bits are only ever touched by a field write's read-modify-
    /// write (which keeps them intact).
    reserved: bool,
}

/// What a device instance's `needs` relation resolves to.
#[derive(Debug, Clone)]
enum NeedVal {
    /// A reference to another device instance (e.g. `bus = i2c0`).
    Device(InstanceRef),
    /// A constant value (e.g. `addr = 0x76`).
    Const(u64),
}

#[derive(Debug, Clone, Copy)]
enum IntrinsicDevice {
    HostIo,
    Sys,
}

/// A resolved reference to one physical pin of a GPIO-like port instance.
#[derive(Debug, Clone)]
struct PinRef {
    /// `SirDevice` id of the owning port instance.
    port_device: usize,
    /// Pin index within the port.
    index: u8,
    dir: PinDir,
    /// The port's device *type* name, for looking up its regs / ops / emits.
    port_type: String,
}

/// Flat symbol table for one program.
struct Scope {
    bindings: HashMap<String, Binding>,
}

impl Scope {
    fn new() -> Self {
        Scope { bindings: HashMap::new() }
    }

    fn insert(&mut self, name: &str, binding: Binding) {
        self.bindings.insert(name.to_string(), binding);
    }

    fn lookup(&self, name: &str) -> Option<&Binding> {
        self.bindings.get(name)
    }
}

/// The resolved board context for one program.
#[derive(Clone)]
struct BoardContext {
    /// Pin-binding name → resolved pin reference (`led_user` → …).
    pins: HashMap<String, PinRef>,
    /// Instance name → device instance (`env` → bme280 #3) for composed devices.
    instances: HashMap<String, InstanceRef>,
    /// Whether this board's SoC declares an FPU (§4.1/§4.3), gating `float`.
    fpu: bool,
    /// The program's cells (name → type), for sim `expect` conditions (audit E3).
    cells: HashMap<String, SirType>,
}

// ─── Resolver ─────────────────────────────────────────────────────────────────

pub struct Resolver {
    errors: Vec<Diag>,
    /// Device *types* by name (std-lib + user), e.g. `gpio` → its `DeviceDef`.
    device_defs: HashMap<String, DeviceDef>,
    /// Interface declarations by name (`i2c` → its `InterfaceDef`).
    interfaces: HashMap<String, InterfaceDef>,
    /// Board declarations by name.
    boards: HashMap<String, BoardDef>,
    /// Device id → its resolved `needs` (`bus` → i2c0, `addr` → 0x76).
    instance_needs: HashMap<usize, HashMap<String, NeedVal>>,
    /// §7.1 (audit E3): lowered sim expectations.
    expectations: Vec<SirExpect>,
    /// Counter for fresh temporaries introduced by op inlining / `?`.
    tmp_counter: usize,
    /// Stack of result-locals for ops currently being inlined; `return X` in an
    /// op body binds the top.
    op_result: Vec<String>,
    /// §4.1/D07 static typestate: device id → its provable current state within
    /// the reaction being lowered (cleared at each reaction boundary).
    device_states: HashMap<usize, String>,
    /// Audit A4: SIR types of the current reaction's local temporaries (user
    /// `let`s, op-inline args/results, match temps), recorded at creation and
    /// attached to the `SirReaction` so the metal backends size declarations
    /// and cross-yield frame members correctly (64-bit locals used to be
    /// silently truncated to 32 bits).
    local_types: HashMap<String, SirType>,
    /// §5.6 (audit A6): a `safe_policy` declaration was seen (duplicates error).
    saw_safe_policy: bool,
    /// §5.6 (audit A6): the declared post-safe-state policy (default Hold).
    safe_policy: SirSafePolicy,
    /// §4.7 (audit B3): top-level `const` definitions, folded in declaration
    /// order.  Int/Bool/Duration feed `const_eval` environments; Fixed folds
    /// at each use site in the enclosing fixed-point scale (like a literal).
    const_defs: HashMap<String, ConstDef>,
    /// §4.7 (audit B4): pure functions, inlined at call sites.
    fns: HashMap<String, FnDecl>,
    /// Active pure-fn inline path — recursion is banned (§5.3/SIL-005).
    fn_inlining: Vec<String>,
    /// Early-return flags, parallel to `fn_inlining` (audit B4): inside a fn,
    /// every lowered statement is guarded on `!flag` so `return` short-circuits
    /// the remaining body (loops included).  Ops keep their straight-line
    /// return contract — flag-wrapping a bus op would break §5.2 segmentation.
    fn_ret_flags: Vec<String>,
    /// §4.1/D07 persistent typestate (audit #35 P2-2): device id → the state
    /// established during `on sys.start` (the boot-time, runs-first state writer).
    /// Non-`sys.start` reactions are seeded with this instead of starting from the
    /// declared initial state — so a device configured at boot is provably in its
    /// configured state in every later reaction.
    persistent_states: HashMap<usize, String>,
    /// (device id, op name) currently being inlined — the active call path.  A
    /// re-entry of the same entry is recursion, which is banned (§5.3/SIL-005)
    /// and would also hang the inliner.
    inlining: Vec<(usize, String)>,
    /// Set by `lower_result_match` just before lowering a `match`-scrutinee bus
    /// op-call: the local the `BusXfer` should bind its outcome **code index**
    /// to (§4.4/D14).  `lower_op_call` `take()`s it onto the emitted `BusXfer`'s
    /// `code_dst`, so the match reuses all of `lower_op_call`'s checks.
    pending_match_code: Option<String>,
    /// §4.1/D07 runtime typestate (audit P3-3): device id → (generated state-cell
    /// name, the device's declared states in index order).  Present only for
    /// stateful devices with a `when`-guarded op; every `become` writes the cell,
    /// and a `when S` call that isn't statically provable guards on it at runtime.
    device_state_cells: HashMap<usize, (String, Vec<String>)>,
    /// §4.1/D07 (audit P3-3): the set of `(device id, state)` that some op **call**
    /// in the program can establish (a called op whose `become` targets it).  A
    /// non-provable `when S` becomes a runtime guard only when `S` is establishable
    /// (could be set by another reaction at runtime); otherwise it stays a compile
    /// error (the op would be provably uncallable).
    established_states: std::collections::HashSet<(usize, String)>,

    // ── output accumulators ──
    devices: Vec<SirDevice>,
    events: Vec<SirEvent>,
    cells: Vec<CellInfo>,
    injections: Vec<SirInjection>,
    fault_injections: Vec<SirFaultInjection>,
    bus_fault_queue: Vec<String>,
    safe_seqs: Vec<SafeSeq>,
    watchdog_timeout_ns: Option<u64>,
    watchdog_device: Option<usize>,
    bus_hangs: u32,
    run_until_ns: Option<u64>,
    memory: Vec<SirRegion>,
    pins: Vec<SirPin>,
    core_hz: u64,

    /// Device id → device-type name (for reg/op/emit lookups).
    dev_types: HashMap<usize, String>,
    /// Result width + signedness for arithmetic currently being lowered, taken
    /// from the enclosing assignment/`let` target type (§4.3 overflow checks).
    /// Defaults to 32-bit unsigned (the implicit integer type).
    arith_width: u8,
    arith_signed: bool,
    /// Fractional bits of the enclosing fixed-point target, if any (§4.3 P0-3b):
    /// the scale a decimal/voltage literal (`0.5`, `3v3`) adopts.
    arith_frac: Option<u8>,
    /// Float width (32/64) of the enclosing target, if it is a `float` (P6-8):
    /// a decimal/int literal in this context lowers to a `FloatLit` and `+ - * /`
    /// route to `FloatArith`.  `None` outside a float context.
    arith_float: Option<u8>,
    /// Set once any built board declares an `fpu` (P6-8) — survives the
    /// `board_ctx.take()` so the metal reset handler can enable CPACR.
    any_fpu: bool,
    /// The board context for the program *currently* being resolved.
    board_ctx: Option<BoardContext>,
    /// Per-program board context, so a `sim` block resolves against its own
    /// program's board rather than whichever program was lowered last.
    program_ctx: HashMap<String, BoardContext>,
    /// Boards already built, so a board used by more than one program (or used
    /// twice) does not append its devices/memory/pins to the module twice.
    boards_built: HashMap<String, BoardContext>,
    /// Spans of type annotations already flagged as unknown/unsupported (audit
    /// #35 P7-3): a type can be resolved at more than one lowering site, so this
    /// keeps the hard error to one diagnostic per written annotation.
    reported_type_spans: std::collections::HashSet<Span>,
}

impl Default for Resolver {
    fn default() -> Self {
        Self::new()
    }
}

impl Resolver {
    pub fn new() -> Self {
        Resolver {
            errors: Vec::new(),
            device_defs: HashMap::new(),
            interfaces: HashMap::new(),
            boards: HashMap::new(),
            instance_needs: HashMap::new(),
            expectations: Vec::new(),
            tmp_counter: 0,
            op_result: Vec::new(),
            device_states: HashMap::new(),
            local_types: HashMap::new(),
            saw_safe_policy: false,
            safe_policy: SirSafePolicy::default(),
            const_defs: HashMap::new(),
            fns: HashMap::new(),
            fn_inlining: Vec::new(),
            fn_ret_flags: Vec::new(),
            persistent_states: HashMap::new(),
            inlining: Vec::new(),
            pending_match_code: None,
            device_state_cells: HashMap::new(),
            established_states: std::collections::HashSet::new(),
            devices: Vec::new(),
            events: Vec::new(),
            cells: Vec::new(),
            injections: Vec::new(),
            fault_injections: Vec::new(),
            bus_fault_queue: Vec::new(),
            safe_seqs: Vec::new(),
            watchdog_timeout_ns: None,
            watchdog_device: None,
            bus_hangs: 0,
            run_until_ns: None,
            memory: Vec::new(),
            pins: Vec::new(),
            core_hz: 0,
            arith_width: 32,
            arith_signed: false,
            arith_frac: None,
            arith_float: None,
            any_fpu: false,
            dev_types: HashMap::new(),
            board_ctx: None,
            program_ctx: HashMap::new(),
            boards_built: HashMap::new(),
            reported_type_spans: std::collections::HashSet::new(),
        }
    }

    /// Audit D5: a container capacity expression must const-fold (with the
    /// B3 const environment) to a positive integer — otherwise it silently
    /// became capacity 0 and every container op was a defined no-op.
    fn check_container_cap(&mut self, n: &Expr, span: Span) {
        match const_eval(n, &self.const_env()) {
            Some(ConstVal::Int(v)) if v > 0 => {}
            Some(ConstVal::Int(_)) => {
                self.err(span, "container capacity must be at least 1 (§5.3)");
            }
            _ => self.err(
                span,
                "container capacity must be a compile-time constant (§5.3, audit D5)",
            ),
        }
    }

    /// Audit D5: whether `?` is applicable — the inner expression is a call
    /// on a device/pin binding (a potentially fallible op).
    fn is_op_call_expr(&self, inner: &Expr, scope: &Scope) -> bool {
        if let ExprKind::Call { callee, .. } = &inner.kind {
            if let ExprKind::Field(dev_expr, _) = &callee.kind {
                if let Some(root) = expr_root_ident(dev_expr) {
                    return matches!(
                        scope.lookup(root),
                        Some(Binding::Device(_)) | Some(Binding::Pin(_))
                    );
                }
            }
        }
        false
    }

    /// §4.7 (audit B3): the `const_eval` environment of folded constants —
    /// ints, bools, and durations (as ns integers).
    fn const_env(&self) -> HashMap<String, ConstVal> {
        self.const_defs
            .iter()
            .filter_map(|(n, d)| match d {
                ConstDef::Int(v) | ConstDef::Duration(v) => Some((n.clone(), ConstVal::Int(*v))),
                ConstDef::Bool(b) => Some((n.clone(), ConstVal::Bool(*b))),
                ConstDef::Fixed { .. } => None,
            })
            .collect()
    }

    fn err(&mut self, span: Span, msg: impl Into<String>) {
        self.errors.push(Diag::new(span, msg));
    }

    /// §7.2 (audit D1): a diagnostic carrying a stable design-rule code
    /// (SIL-xxx) and an optional help suggestion.
    fn err_coded(&mut self, span: Span, code: &'static str, msg: impl Into<String>, help: Option<&str>) {
        let mut d = Diag::new(span, msg).with_code(code);
        if let Some(h) = help {
            d = d.with_help(h);
        }
        self.errors.push(d);
    }

    /// Audit A15: user identifiers are emitted verbatim into C and LLVM IR —
    /// a cell named `main` or `while` broke the build (or silently shadowed a
    /// runtime symbol).  Reject C keywords, load-bearing runtime names, and
    /// the compiler-reserved `__` prefix at declaration sites.
    fn check_ident_hazard(&mut self, name: &str, span: Span) {
        const C_KEYWORDS: &[&str] = &[
            "auto", "break", "case", "char", "const", "continue", "default", "do",
            "double", "else", "enum", "extern", "float", "for", "goto", "if",
            "inline", "int", "long", "register", "restrict", "return", "short",
            "signed", "sizeof", "static", "struct", "switch", "typedef", "union",
            "unsigned", "void", "volatile", "while",
        ];
        const RUNTIME: &[&str] = &["main", "Reset_Handler", "HardFault_Handler"];
        if name.starts_with("__") {
            self.err(span, format!("identifier '{name}' uses the compiler-reserved '__' prefix (audit A15)"));
        } else if C_KEYWORDS.contains(&name) || RUNTIME.contains(&name) {
            self.err(span, format!("identifier '{name}' collides with a C keyword or runtime symbol (audit A15)"));
        }
    }

    pub fn resolve_module(mut self, module: &Module) -> Result<SirModule, Vec<ResolveError>> {
        // ── Pre-pass: collect type declarations ──
        for item in &module.items {
            match item {
                // Audit A12: duplicate top-level definitions used to silently
                // last-win (the second `device foo` replaced the first).
                Item::Device(d) => {
                    if self.device_defs.insert(d.name.name.clone(), d.clone()).is_some() {
                        self.err(d.name.span, format!("duplicate device definition '{}' (audit A12)", d.name.name));
                    }
                }
                Item::Interface(i) => {
                    if self.interfaces.insert(i.name.name.clone(), i.clone()).is_some() {
                        self.err(i.name.span, format!("duplicate interface definition '{}' (audit A12)", i.name.name));
                    }
                }
                Item::Board(b) => {
                    if self.boards.insert(b.name.name.clone(), b.clone()).is_some() {
                        self.err(b.name.span, format!("duplicate board definition '{}' (audit A12)", b.name.name));
                    }
                }
                _ => {}
            }
        }

        // ── §4.7 (audit B4): collect pure functions. ──
        for item in &module.items {
            if let Item::Fn(f) = item {
                let name = f.name.name.clone();
                self.check_ident_hazard(&name, f.name.span);
                if self.fns.contains_key(&name) {
                    self.err(f.name.span, format!("duplicate fn '{name}' (audit A12)"));
                    continue;
                }
                // Purity (v1): no typestate transitions, no suspension.  Cells /
                // registers / devices are unreachable by construction — the
                // inline scope contains only the parameters (+ consts).
                fn purity_walk(stmts: &[Stmt], errs: &mut Vec<Diag>, fname: &str) {
                    for st in stmts {
                        match st {
                            Stmt::Become(_, sp) => errs.push(Diag::new(
                                *sp,
                                format!("fn '{fname}' is pure — `become` is a device-op transition (§4.7, audit B4)"),
                            )),
                            Stmt::Await { span, .. } => errs.push(Diag::new(
                                *span,
                                format!("fn '{fname}' is pure — it may not suspend (`await`) (§4.7, audit B4)"),
                            )),
                            Stmt::If { then_block, else_block, .. } => {
                                purity_walk(&then_block.stmts, errs, fname);
                                if let Some(e) = else_block {
                                    purity_walk(&e.stmts, errs, fname);
                                }
                            }
                            Stmt::For { body, .. } => purity_walk(&body.stmts, errs, fname),
                            Stmt::Atomic(b, _) => purity_walk(&b.stmts, errs, fname),
                            Stmt::Match { arms, .. } => {
                                for a in arms {
                                    purity_walk(&a.body.stmts, errs, fname);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                purity_walk(&f.body.stmts, &mut self.errors, &name);
                self.fns.insert(name, f.clone());
            }
        }

        // ── §4.7 (audit B3): fold top-level `const` items, in order — later
        //    consts may reference earlier ones. ──
        for item in &module.items {
            if let Item::Const(c) = item {
                let name = c.name.name.clone();
                self.check_ident_hazard(&name, c.name.span);
                if self.const_defs.contains_key(&name) {
                    self.err(c.name.span, format!("duplicate const '{name}' (audit A12)"));
                    continue;
                }
                // Int/Bool (through arithmetic over earlier consts) first…
                let env = self.const_env();
                let def = match const_eval(&c.init, &env) {
                    Some(ConstVal::Int(n)) => {
                        // A plain duration literal keeps its time kind.
                        if matches!(c.init.kind, ExprKind::DurationLit(_)) {
                            Some(ConstDef::Duration(n))
                        } else {
                            Some(ConstDef::Int(n))
                        }
                    }
                    Some(ConstVal::Bool(b)) => Some(ConstDef::Bool(b)),
                    // …then the literal kinds const_eval doesn't model.
                    None => match &c.init.kind {
                        ExprKind::FixedLit(m, sc) => Some(ConstDef::Fixed { mantissa: *m, scale: *sc }),
                        _ => None,
                    },
                };
                match def {
                    Some(d) => {
                        if let (Some(t), ConstDef::Int(n)) = (&c.ty, &d) {
                            let ann = self.resolve_type_expr_checked(t);
                            self.check_literal_range(
                                sirtype_valtype(&ann),
                                &Expr { kind: ExprKind::IntLit(*n), span: c.init.span },
                                c.init.span,
                            );
                        }
                        self.const_defs.insert(name, d);
                    }
                    None => self.err(
                        c.init.span,
                        format!("const '{name}' must have a compile-time-constant initialiser (int/bool/duration/decimal; §4.7, audit B3)"),
                    ),
                }
            }
        }

        // ── Apply typed overlays (§3.6) to their target boards, before any
        //    board is built — so the config `where`-check below validates the
        //    overlaid value, not the original. ──
        for item in &module.items {
            if let Item::Overlay(o) = item {
                self.apply_overlay(o);
            }
        }

        // ── Check `implements` conformance (§4.1/D18) + register layout ──
        for item in &module.items {
            if let Item::Device(d) = item {
                self.check_conformance(d);
                self.check_regs(d);
                self.check_states(d);
            }
        }

        let mut reactions: Vec<SirReaction> = Vec::new();
        let mut vars: Vec<SirVar> = Vec::new();

        // ── Resolve programs ──
        for item in &module.items {
            if let Item::Program(prog) = item {
                self.resolve_program(prog, &mut reactions, &mut vars);
            }
        }

        // ── Resolve sim scripts (after their program, reusing board context) ──
        for item in &module.items {
            if let Item::Sim(sim) = item {
                self.resolve_sim(sim);
            }
        }

        if self.errors.is_empty() {
            Ok(SirModule {
                reactions,
                vars,
                safe_policy: self.safe_policy,
                devices: self.devices,
                events: self.events,
                cells: self.cells,
                injections: self.injections,
                expectations: self.expectations,
                fault_injections: self.fault_injections,
                bus_fault_queue: self.bus_fault_queue,
                safe_seqs: self.safe_seqs,
                run_until_ns: self.run_until_ns,
                memory: self.memory,
                pins: self.pins,
                core_hz: self.core_hz,
                watchdog_timeout_ns: self.watchdog_timeout_ns,
                watchdog_device: self.watchdog_device,
                bus_hangs: self.bus_hangs,
                fpu: self.any_fpu,
            })
        } else {
            Err(self.errors)
        }
    }

    fn resolve_program(
        &mut self,
        prog: &ProgramDef,
        out: &mut Vec<SirReaction>,
        module_vars: &mut Vec<SirVar>,
    ) {
        let mut scope = Scope::new();
        scope.insert("sys", Binding::IntrinsicDevice(IntrinsicDevice::Sys));
        scope.insert("host_io", Binding::IntrinsicDevice(IntrinsicDevice::HostIo));

        let mut vars: Vec<SirVar> = Vec::new();

        // Audit A12: program-level names (cells, `let`s, `use` aliases) share
        // one namespace; a duplicate used to silently last-win — worse, the
        // first declaration's TYPE kept driving arithmetic width while the
        // second's binding was used, so a duplicate `cell x : u8` was checked
        // at the first `x`'s width and never trapped.
        let mut declared_names: HashMap<String, Span> = HashMap::new();
        let mut declare = |errs: &mut Vec<Diag>, name: &str, span: Span| {
            if declared_names.insert(name.to_string(), span).is_some() {
                errs.push(Diag::new(
                    span,
                    format!("duplicate declaration of '{name}' in this program (audit A12)"),
                ));
            }
            // Audit A15 (inline twin of check_ident_hazard — the closure can't
            // borrow self): reserved / hazardous identifiers.
            if name.starts_with("__") {
                errs.push(Diag::new(span, format!("identifier '{name}' uses the compiler-reserved '__' prefix (audit A15)")));
            } else if [
                "auto", "break", "case", "char", "const", "continue", "default", "do",
                "double", "else", "enum", "extern", "float", "for", "goto", "if",
                "inline", "int", "long", "register", "restrict", "return", "short",
                "signed", "sizeof", "static", "struct", "switch", "typedef", "union",
                "unsigned", "void", "volatile", "while", "main", "Reset_Handler",
                "HardFault_Handler",
            ]
            .contains(&name)
            {
                errs.push(Diag::new(span, format!("identifier '{name}' collides with a C keyword or runtime symbol (audit A15)")));
            }
        };

        // First pass: declarations.
        for item in &prog.items {
            match item {
                ProgramItem::SafePolicy(policy, span) => {
                    // §5.6 (audit A6): program-level post-safe-state policy.
                    if self.saw_safe_policy {
                        self.err(*span, "duplicate `safe_policy` declaration (§5.6)");
                    }
                    self.saw_safe_policy = true;
                    self.safe_policy = match policy {
                        SafePolicy::Hold => SirSafePolicy::Hold,
                        SafePolicy::Reset => SirSafePolicy::Reset,
                    };
                }
                ProgramItem::UseDecl(u) => {
                    declare(&mut self.errors, &u.alias.name, u.span);
                    self.resolve_use(u, &mut scope)
                }
                ProgramItem::LetDecl(l) => {
                    declare(&mut self.errors, &l.name.name, l.name.span);
                    // A `let` whose initialiser names a board pin / device instance
                    // is a compile-time alias, not storage.
                    if let Some(pin) = self.try_resolve_pin_expr(&l.init, &scope) {
                        scope.insert(&l.name.name, Binding::Pin(pin));
                    } else if let Some(inst) = self.try_resolve_instance_expr(&l.init, &scope) {
                        scope.insert(&l.name.name, Binding::Device(inst));
                    } else {
                        // An explicit annotation may name `float` → FPU-gate it.
                        let ty = match &l.ty {
                            Some(t) => {
                                let st = self.resolve_type_expr_checked(t);
                                self.float_needs_fpu(&st, t.span);
                                st
                            }
                            None => {
                                let scoped = self.expr_sirtype(&l.init, &scope);
                                if matches!(scoped, SirType::Fixed { .. }) {
                                    scoped
                                } else {
                                    infer_type_from_expr(&l.init)
                                }
                            }
                        };
                        let saved = self.save_arith();
                        self.set_arith_ty(&ty);
                        let init = self.lower_expr(&l.init, &scope);
                        self.restore_arith(saved);
                        scope.insert(&l.name.name, Binding::Local(l.name.name.clone(), ty.clone()));
                        vars.push(SirVar { name: l.name.name.clone(), ty, init, is_cell: false });
                    }
                }
                ProgramItem::CellDecl(c) => {
                    declare(&mut self.errors, &c.name.name, c.name.span);
                    let ty = self.resolve_type_expr_checked(&c.ty);
                    // §4.3: a cell's initialiser must fit its declared type.
                    self.check_literal_range(sirtype_valtype(&ty), &c.init, c.init.span);
                    self.float_needs_fpu(&ty, c.ty.span); // §4.3 FPU gate
                    let saved = self.save_arith();
                    self.set_arith_ty(&ty); // so a fixed cell's `3v3`/`0.5` init scales (P0-3b)
                    let init = self.lower_expr(&c.init, &scope);
                    self.restore_arith(saved);
                    scope.insert(&c.name.name, Binding::Cell(c.name.name.clone(), ty.clone()));
                    if let Some(ctx) = self.board_ctx.as_mut() {
                        ctx.cells.insert(c.name.name.clone(), ty.clone()); // audit E3
                    }
                    vars.push(SirVar { name: c.name.name.clone(), ty, init, is_cell: true });
                }
                ProgramItem::Reaction(_) => {}
            }
        }

        // P3-3: generate a runtime typestate cell per stateful device with a
        // `when`-guarded op, so a `when S` call that can't be statically proven
        // guards on the device's live state at runtime (→ safe state) instead of
        // being a conservative compile error (§4.1/D07).
        self.build_state_cells(&scope, &mut vars);

        // P3-3 pre-pass: collect the `(device, state)` pairs some op *call* can
        // establish, so a non-provable `when S` becomes a runtime guard only when
        // `S` is actually establishable at runtime (else it stays a compile error).
        for item in &prog.items {
            if let ProgramItem::Reaction(r) = item {
                self.collect_established(&r.body, &scope);
            }
        }

        // Second pass: lower reactions.
        let first = out.len();
        for item in &prog.items {
            if let ProgramItem::Reaction(r) = item {
                let id = out.len();
                if let Some(reaction) = self.lower_reaction(id, r, &scope, &vars) {
                    out.push(reaction);
                }
            }
        }

        // Cell concurrency analysis + critical-section insertion (§5.5).
        self.analyze_cells(&mut out[first..], &vars);

        // §5.5/D03: a cell borrow may not cross a yield.  In this lowering a
        // shared-cell access is wrapped in a `Critical` (a single straight-line
        // statement) and yields are hoisted out as separate `BusXfer`s, so a
        // `Critical` containing a `BusXfer` would be a yield inside a held
        // section — reject it (defensive; the lowering does not produce it).
        // A yielding op must sit at the reaction's top level in this slice: the
        // simulator's stepper splits segments only there.  Reject yields nested
        // in a critical section (§5.5/D03) or an `if` (fail fast — otherwise the
        // sim would silently skip the suspension).
        for r in &out[first..] {
            if critical_contains_yield(&r.body) {
                self.err(prog.span, "a cell critical section may not span a yield (§5.5/D03)");
            }
            if if_contains_yield(&r.body) {
                self.err(prog.span, "a yielding op inside `if` is not supported in this slice (§5.2: yields must be at the reaction top level)");
            }
            // §5.2 (P6-5): `await` is a suspend point too — it must sit at the
            // reaction top level (the segmenter splits there).
            if await_nested_in_block(&r.body) {
                self.err(prog.span, "`await` inside `if`/`atomic` is not supported in this slice (§5.2: a suspend point must be at the reaction top level)");
            }
        }

        module_vars.extend(vars);

        // Stash this program's board context so its `sim` block resolves against
        // the right board (the field is reused for the next program).
        if let Some(ctx) = self.board_ctx.take() {
            self.program_ctx.insert(prog.name.name.clone(), ctx);
        }
    }

    // ── use / board ───────────────────────────────────────────────────────────

    fn resolve_use(&mut self, u: &UseDecl, scope: &mut Scope) {
        match u.kind {
            UseKind::Board => {
                let board_name = u.path.last().map(|i| i.name.clone()).unwrap_or_default();
                if !self.boards.contains_key(&board_name) {
                    self.err(u.span, format!("unknown board '{}'", board_name));
                    return;
                }
                self.build_board(&board_name, u.span);
                scope.insert(&u.alias.name, Binding::Board(board_name));
            }
            UseKind::Plain => {
                if let Some(binding) = self.resolve_use_path(&u.path) {
                    scope.insert(&u.alias.name, binding);
                } else {
                    self.err(
                        u.span,
                        format!(
                            "cannot resolve use path '{}'",
                            u.path.iter().map(|i| i.name.as_str()).collect::<Vec<_>>().join(".")
                        ),
                    );
                }
            }
        }
    }

    fn resolve_use_path(&mut self, path: &[Ident]) -> Option<Binding> {
        match path.iter().map(|i| i.name.as_str()).collect::<Vec<_>>().as_slice() {
            ["host_io"] => Some(Binding::IntrinsicDevice(IntrinsicDevice::HostIo)),
            ["sys"] => Some(Binding::IntrinsicDevice(IntrinsicDevice::Sys)),
            _ => None,
        }
    }

    /// Apply a typed overlay (§3.6) to its target board, type-checking each edit.
    /// `set` overrides a config field (whose `where` constraint is then checked by
    /// `build_board` on the new value); `remove` deletes an instance/pin binding.
    fn apply_overlay(&mut self, o: &OverlayDef) {
        let target = o.target.name.clone();
        let Some(mut board) = self.boards.remove(&target) else {
            self.err(o.span, format!("overlay '{}' targets unknown board '{}'", o.name.name, target));
            return;
        };
        for edit in &o.edits {
            match edit {
                OverlayEdit::Set { path, value, span } => {
                    if path.len() != 3 || path[1].name != "config" {
                        self.err(*span, "overlay `set` path must be `<instance>.config.<field>` (§3.6)");
                        continue;
                    }
                    let inst_name = path[0].name.clone();
                    let field = path[2].name.clone();
                    let Some(inst) = board.instances.iter_mut().find(|i| i.name.name == inst_name) else {
                        self.err(*span, format!("overlay `set`: board '{target}' has no instance '{inst_name}'"));
                        continue;
                    };
                    let dev_ty = inst.device_ty.name.clone();
                    let is_field = self
                        .device_defs
                        .get(&dev_ty)
                        .and_then(|d| d.sections.config.as_ref())
                        .map(|c| c.fields.iter().any(|f| f.name.name == field))
                        .unwrap_or(false);
                    if !is_field {
                        self.err(*span, format!("overlay `set`: device '{dev_ty}' has no config field '{field}' (§3.6)"));
                        continue;
                    }
                    if let Some(slot) = inst.config.iter_mut().find(|(k, _)| k.name == field) {
                        slot.1 = value.clone();
                    } else {
                        inst.config.push((path[2].clone(), value.clone()));
                    }
                }
                OverlayEdit::Remove { path, span } => {
                    if path.len() != 1 {
                        self.err(*span, "overlay `remove` takes a single instance/binding name (§3.6)");
                        continue;
                    }
                    let name = path[0].name.clone();
                    let before = board.instances.len() + board.pin_bindings.len();
                    board.instances.retain(|i| i.name.name != name);
                    board.pin_bindings.retain(|p| p.name.name != name);
                    if before == board.instances.len() + board.pin_bindings.len() {
                        self.err(*span, format!("overlay `remove`: board '{target}' has no '{name}'"));
                    }
                }
            }
        }
        self.boards.insert(target, board);
    }

    /// Build a board's device instances + pin bindings, populate `self.devices`
    /// and the `BoardContext`, and run the duplicate-pad check.
    fn build_board(&mut self, board_name: &str, use_span: Span) {
        // If this board was already built (another program uses it), reuse its
        // context instead of appending its devices/memory/pins to the module
        // again.
        if let Some(ctx) = self.boards_built.get(board_name) {
            self.board_ctx = Some(ctx.clone());
            return;
        }
        let board = match self.boards.get(board_name) {
            Some(b) => b.clone(),
            None => return,
        };

        // SoC memory regions → linker script (§6.4).
        if let Some(soc) = &board.soc {
            for region in &soc.memory {
                self.memory.push(SirRegion {
                    name: region.name.name.clone(),
                    origin: region.at,
                    size: region.size,
                });
            }
            // Core clock → `every` tick lowering (§4.5).  Prefer a clock named
            // `sysclk`, else the first clock; only constant frequencies are read.
            let pick = soc
                .clocks
                .iter()
                .find(|c| c.name.name == "sysclk")
                .or_else(|| soc.clocks.first());
            if let Some(clk) = pick {
                if let ExprKind::IntLit(hz) = clk.init.kind {
                    self.core_hz = hz;
                }
            }
        }

        let mut pins: HashMap<String, PinRef> = HashMap::new();
        // instance name → SirDevice id
        let mut instance_ids: HashMap<String, usize> = HashMap::new();

        // Peripheral instances.
        for inst in &board.instances {
            let ty_name = inst.device_ty.name.clone();
            let regs = match self.device_defs.get(&ty_name) {
                Some(def) => lower_regs(def),
                None => {
                    self.err(
                        inst.span,
                        format!("instance '{}' has unknown device type '{}'", inst.name.name, ty_name),
                    );
                    Vec::new()
                }
            };
            if instance_ids.contains_key(&inst.name.name) {
                self.err(
                    inst.span,
                    format!("duplicate instance '{}' on this board (audit A12)", inst.name.name),
                );
                continue;
            }
            self.check_ident_hazard(&inst.name.name, inst.span); // audit A15
            let id = self.devices.len();
            self.devices.push(SirDevice {
                id,
                name: inst.name.name.clone(),
                base_addr: inst.at,
                // The compiler core does not special-case device types by name
                // (§2): the simulator models every device uniformly as a
                // register array, so no `kind` is derived from `ty_name`.
                kind: SirDeviceKind::Generic,
                regs,
            });
            self.dev_types.insert(id, ty_name);
            instance_ids.insert(inst.name.name.clone(), id);
        }

        // §3.2/§4.1 — enforce `where` constraints on config fields. Each field's
        // effective value (instance override, else device default) is bound, then
        // every constrained field's predicate is const-evaluated; anything that does
        // not evaluate to `true` is a compile error rather than a parsed-but-ignored
        // annotation.
        for inst in &board.instances {
            let Some(def) = self.device_defs.get(&inst.device_ty.name).cloned() else { continue };
            let Some(cfg) = def.sections.config.as_ref() else { continue };
            // Effective config environment (constants only).
            let mut env: HashMap<String, ConstVal> = HashMap::new();
            for f in &cfg.fields {
                let val_expr = inst
                    .config
                    .iter()
                    .find(|(k, _)| k.name == f.name.name)
                    .map(|(_, e)| e)
                    .or(f.default.as_ref());
                if let Some(e) = val_expr {
                    if let Some(v) = const_eval(e, &env) {
                        env.insert(f.name.name.clone(), v);
                    }
                }
            }
            for f in &cfg.fields {
                let Some(c) = &f.constraint else { continue };
                if !env.contains_key(&f.name.name) {
                    continue; // no concrete value (e.g. required field unset) — nothing to check
                }
                match const_eval(c, &env) {
                    Some(ConstVal::Bool(true)) => {}
                    Some(ConstVal::Bool(false)) => {
                        let span = inst
                            .config
                            .iter()
                            .find(|(k, _)| k.name == f.name.name)
                            .map(|(_, e)| e.span)
                            .unwrap_or(inst.span);
                        let shown = match env.get(&f.name.name) {
                            Some(ConstVal::Int(n)) => format!(" = {}", n),
                            _ => String::new(),
                        };
                        self.err(
                            span,
                            format!(
                                "instance '{}': config `{}`{} violates its `where` constraint (§4.1)",
                                inst.name.name, f.name.name, shown
                            ),
                        );
                    }
                    Some(ConstVal::Int(_)) => self.err(
                        c.span,
                        format!("`where` constraint on `{}` must be a boolean expression (§4.1)", f.name.name),
                    ),
                    None => {} // non-constant constraint — left unchecked, not a hard error
                }
            }
        }

        // Resolve each instance's `needs` relations (e.g. `bus = i2c0`) so a
        // composed device's op body can reach its substrate.  A `needs` typed by
        // an interface must be satisfied by an instance whose device implements
        // that interface (§4.1/D18).
        let instances: HashMap<String, InstanceRef> = instance_ids
            .iter()
            .map(|(name, &id)| {
                let ty = self.dev_types.get(&id).cloned().unwrap_or_default();
                (name.clone(), InstanceRef { device: id, ty })
            })
            .collect();
        for inst in &board.instances {
            let Some(&dev_id) = instance_ids.get(&inst.name.name) else { continue };
            let declared = self.device_defs.get(&inst.device_ty.name).and_then(|d| d.sections.needs.clone());
            let mut resolved: HashMap<String, NeedVal> = HashMap::new();
            for (need_name, wire) in &inst.needs {
                // Audit D5: constant wiring (`addr = 0x76`) → NeedVal::Const,
                // bound into the op scope like any other need.
                let path = match wire {
                    NeedWire::Const(v, _) => {
                        resolved.insert(need_name.name.clone(), NeedVal::Const(*v));
                        continue;
                    }
                    NeedWire::Path(p) => p,
                };
                let head = &path[0].name;
                if let Some(target) = instances.get(head) {
                    // If the need is interface-typed, check conformance (D18).
                    if let Some(ns) = &declared {
                        if let Some(nd) = ns.needs.iter().find(|n| n.name.name == need_name.name) {
                            let iface = nd.ty.name.clone();
                            if self.interfaces.contains_key(&iface) && !self.implements(&target.ty, &iface) {
                                self.err(
                                    inst.span,
                                    format!(
                                        "instance '{}': `{}` requires an `{}` provider, but '{}' (type '{}') does not implement it",
                                        inst.name.name, need_name.name, iface, head, target.ty
                                    ),
                                );
                            }
                            // §4.1/D18: check the `where` constraint over the
                            // provider's semantic properties.
                            if let Some(constraint) = nd.constraint.clone() {
                                self.check_need_properties(&inst.name.name, &need_name.name, &iface, &target.ty, &constraint, inst.span);
                            }
                        }
                    }
                    resolved.insert(need_name.name.clone(), NeedVal::Device(target.clone()));
                } else if head == "soc" {
                    // `clock = soc.sysclk`-style wiring: clock sources are
                    // structural (validated by the board), not instance refs.
                } else {
                    // Audit D5: a typo'd wiring target was silently dropped —
                    // the need stayed unwired and failed later, far away.
                    self.err(
                        inst.span,
                        format!(
                            "instance '{}': `{}` is wired to unknown instance '{}'",
                            inst.name.name, need_name.name, head
                        ),
                    );
                }
            }
            self.instance_needs.insert(dev_id, resolved);
        }

        // Identify the system watchdog (§5.6/SIL-006): the instance whose device
        // implements the `watchdog` interface (structural, not by name — §2).
        // Its `timeout` comes from the instance config or the device default.
        let mut wdt_seen = false;
        for inst in &board.instances {
            if !self.implements(&inst.device_ty.name, "watchdog") {
                continue;
            }
            if wdt_seen {
                self.err(inst.span, "more than one watchdog on the board; only one system watchdog is supported (§5.6)");
                continue;
            }
            wdt_seen = true;
            // Instance config `timeout` overrides the device default; if present
            // it must be a constant (don't silently fall back to the default).
            let from_inst = inst.config.iter().find(|(k, _)| k.name == "timeout").map(|(_, e)| {
                if let Some(n) = lit_int(&e.kind) { Some(n) } else {
                    self.err(e.span, "watchdog `timeout` must be a constant duration");
                    None
                }
            });
            let timeout = match from_inst {
                Some(v) => v, // instance set it (Some(n) or None after the error)
                None => self
                    .device_defs
                    .get(&inst.device_ty.name)
                    .and_then(|d| d.sections.config.as_ref())
                    .and_then(|c| c.fields.iter().find(|f| f.name.name == "timeout"))
                    .and_then(|f| f.default.as_ref())
                    .and_then(|e| lit_int(&e.kind)),
            };
            self.watchdog_timeout_ns = timeout;
            self.watchdog_device = instance_ids.get(&inst.name.name).copied();
        }

        // Lower each instance's safe op (§5.6), if its type declares one.
        // Iterate `board.instances` (a Vec) for a deterministic order (§7.1/D19),
        // not the `instances` HashMap.
        for inst in &board.instances {
            if let Some(target) = instances.get(&inst.name.name).cloned() {
                if let Some(seq) = self.lower_safe_seq(target.device, &target.ty) {
                    self.safe_seqs.push(seq);
                }
            }
        }

        // Pin bindings — with duplicate physical-pad detection (§3.3).
        let mut pad_owner: HashMap<(String, u64), (String, Span)> = HashMap::new();
        let mut claim_pad = |errs: &mut Vec<Diag>, port: &str, index: u64, owner: &str, span: Span| {
            if let Some((prev, _)) = pad_owner.get(&(port.to_string(), index)) {
                errs.push(Diag::new(
                    span,
                    format!(
                        "physical pad {}.pin({}) is already owned by '{}'; it cannot also be bound to '{}'",
                        port, index, prev, owner
                    ),
                ));
            } else {
                pad_owner.insert((port.to_string(), index), (owner.to_string(), span));
            }
        };

        for pb in &board.pin_bindings {
            claim_pad(&mut self.errors, &pb.port.name, pb.index, &pb.name.name, pb.span);
            match instance_ids.get(&pb.port.name) {
                Some(&dev_id) => {
                    let port_type = self
                        .dev_types
                        .get(&dev_id)
                        .cloned()
                        .unwrap_or_default();
                    // Audit A10: a pin index beyond the port width silently
                    // truncated through `as u8` and poked the wrong pad
                    // (`pin(261)` wrote bit 5).  Bound it by the port's data
                    // register width (31 when unknown — ports are ≤ 32 pins).
                    let max_pin = self
                        .find_dir_reg(&port_type)
                        .map(|(_, w)| (w as u64).max(1) - 1)
                        .unwrap_or(31)
                        .min(255);
                    if pb.index > max_pin {
                        self.err(
                            pb.span,
                            format!(
                                "pin index {} is out of range for port '{}' (max {}) (§3.3, audit A10)",
                                pb.index, pb.port.name, max_pin
                            ),
                        );
                        continue;
                    }
                    pins.insert(
                        pb.name.name.clone(),
                        PinRef { port_device: dev_id, index: pb.index as u8, dir: pb.dir, port_type: port_type.clone() },
                    );
                    // Record for generated startup pin configuration (§6.4).
                    if let Some((off, w)) = self.find_dir_reg(&port_type) {
                        self.pins.push(SirPin {
                            device: dev_id,
                            index: pb.index as u8,
                            output: pb.dir == PinDir::Output,
                            pull_up: pb.pull == Pull::Up,
                            dir_reg_offset: off,
                            dir_reg_width: w,
                        });
                    }
                }
                None => {
                    self.err(pb.span, format!("pin '{}' references unknown port '{}'", pb.name.name, pb.port.name));
                }
            }
        }

        // Pinmux pads also claim physical pads (same ownership rule).
        for mux in &board.pinctrl {
            for pa in &mux.pins {
                let owner = format!("{}.{}", mux.name.name, pa.role.name);
                claim_pad(&mut self.errors, &pa.port.name, pa.index, &owner, pa.span);
            }
        }

        let _ = use_span;
        let fpu = board.soc.as_ref().map(|s| s.fpu).unwrap_or(false);
        self.any_fpu |= fpu; // P6-8: survives board_ctx.take() for the CPACR enable
        let ctx = BoardContext { pins, instances, fpu, cells: HashMap::new() };
        self.boards_built.insert(board_name.to_string(), ctx.clone());
        self.board_ctx = Some(ctx);
    }

    /// If `expr` is `<board-alias>.<pin-binding>`, resolve it to a [`PinRef`].
    fn try_resolve_pin_expr(&mut self, expr: &Expr, scope: &Scope) -> Option<PinRef> {
        if let ExprKind::Field(base, field) = &expr.kind {
            if let Some(root) = expr_root_ident(base) {
                if let Some(Binding::Board(_)) = scope.lookup(root) {
                    if let Some(ctx) = &self.board_ctx {
                        return ctx.pins.get(&field.name).cloned();
                    }
                }
            }
        }
        None
    }

    /// If `expr` is `<board-alias>.<instance>`, resolve it to an [`InstanceRef`]
    /// (a composed/leaf device whose ops are called).
    fn try_resolve_instance_expr(&mut self, expr: &Expr, scope: &Scope) -> Option<InstanceRef> {
        if let ExprKind::Field(base, field) = &expr.kind {
            if let Some(root) = expr_root_ident(base) {
                if let Some(Binding::Board(_)) = scope.lookup(root) {
                    if let Some(ctx) = &self.board_ctx {
                        return ctx.instances.get(&field.name).cloned();
                    }
                }
            }
        }
        None
    }

    // ── Reactions & triggers ────────────────────────────────────────────────

    fn lower_reaction(
        &mut self,
        id: usize,
        r: &Reaction,
        scope: &Scope,
        vars: &[SirVar],
    ) -> Option<SirReaction> {
        let (trigger, default_prio) = match &r.trigger {
            Trigger::On(event_ref) => {
                let t = self.lower_event_trigger(event_ref, scope)?;
                let prio = match t {
                    SirTrigger::SysStart => 0,
                    _ => 2, // device/IRQ events outrank periodic timers (§5.1)
                };
                (t, prio)
            }
            Trigger::Every(dur) => (SirTrigger::EveryNs(dur.to_ns()), 1),
        };
        // §5.1 (audit E2): an explicit `priority <n>` overrides the
        // trigger-class default (parser bounds it to 0..=5 already).
        let priority = r.priority.unwrap_or(default_prio);
        // Audit A14: the BASEPRI encoding carries at most 6 application
        // priority levels (3 NVIC bits, 0xE0 reserved for the TIMER2 tick).
        // Derived priorities are 0..=2 today; this guards the E2 follow-up
        // (user-declared priorities) against silently aliasing ceilings.
        if priority > 5 {
            self.err(
                r.span,
                format!("reaction priority {priority} exceeds the 6 supported levels (0..=5; §5.5, audit A14)"),
            );
        }

        // §4.1/D07 + persistent typestate (audit #35 P2-2): a reaction starts
        // with each device in the state `on sys.start` left it (the boot-time,
        // runs-first writer), else its declared initial state.  `sys.start` runs
        // exactly once before the scheduler, so its end-state is a sound baseline
        // for every later reaction; this is the canonical "configure at boot,
        // use everywhere" pattern.  A `sys.start` reaction itself starts clean
        // (from the declared initial state) and *publishes* its end-state below.
        let is_sys_start = matches!(trigger, SirTrigger::SysStart);
        if is_sys_start {
            self.device_states.clear();
        } else {
            self.device_states = self.persistent_states.clone();
        }
        self.local_types.clear(); // audit A4: per-reaction local type table
        let body = self.lower_block(&r.body, scope, vars);
        if is_sys_start {
            // Publish the boot configuration so later reactions can rely on it.
            for (dev, state) in &self.device_states {
                self.persistent_states.insert(*dev, state.clone());
            }
        }
        let yields = body_yields(&body);
        let disposition = lower_disposition(&r.fault_disp);
        let deadline_ns = r.within.as_ref().map(|d| d.to_ns());
        let overflow = match r.overflow {
            Some(OverflowPolicy::DropNewest) => SirOverflow::DropNewest,
            Some(OverflowPolicy::Fault) => SirOverflow::Fault,
            _ => SirOverflow::Coalesce, // default (§5.1/D02)
        };
        // P7-4a: snapshot the device typestate this reaction provably runs under
        // (boot-published + any `become` established in the body), for the
        // Layer-3 site map.  Sorted by device id for deterministic codegen.
        let mut when_state: Vec<(usize, String)> =
            self.device_states.iter().map(|(d, s)| (*d, s.clone())).collect();
        when_state.sort_by_key(|(d, _)| *d);
        // Audit A4: hand the recorded local types to the backends, sorted for
        // deterministic codegen.
        let mut locals: Vec<(String, SirType)> = self.local_types.drain().collect();
        locals.sort_by(|a, b| a.0.cmp(&b.0));
        Some(SirReaction { id, trigger, body, priority, disposition, yields, deadline_ns, overflow, when_state, locals })
    }

    /// §4.1/D07 — validate a device's typestate declarations: every op `when S`
    /// and every `become X` must name a state the device declares.
    fn check_states(&mut self, d: &DeviceDef) {
        let declared: Vec<String> = d
            .sections
            .states
            .as_ref()
            .map(|s| s.states.iter().map(|i| i.name.clone()).collect())
            .unwrap_or_default();
        // Audit A12: duplicate state / op names in one device silently
        // last-won (`find_op` returned whichever the iteration order picked).
        if let Some(states) = &d.sections.states {
            let mut seen = std::collections::HashSet::new();
            for st in &states.states {
                if !seen.insert(st.name.clone()) {
                    self.err(st.span, format!("duplicate state '{}' in device '{}' (audit A12)", st.name, d.name.name));
                }
            }
        }
        if let Some(ops) = &d.sections.ops {
            let mut seen = std::collections::HashSet::new();
            for OpsItem::Op(op) in &ops.items {
                if !seen.insert(op.name.name.clone()) {
                    self.err(op.name.span, format!("duplicate op '{}' in device '{}' (audit A12)", op.name.name, d.name.name));
                }
            }
        }
        let Some(ops) = &d.sections.ops else { return };
        for OpsItem::Op(op) in &ops.items {
            if let Some(when) = &op.when {
                if !declared.contains(&when.name) {
                    self.err(when.span, format!(
                        "op '{}' is guarded `when {}`, but device '{}' declares no such state (§4.1)",
                        op.name.name, when.name, d.name.name
                    ));
                }
            }
            // Walk nested statements too — a `become` inside a `match` arm or
            // an `atomic` block is validated the same as a top-level one
            // (audit 2026-07-04 A1).
            fn walk_becomes<'a>(stmts: &'a [Stmt], out: &mut Vec<(&'a str, Span)>) {
                for stmt in stmts {
                    match stmt {
                        Stmt::Become(state, span) => out.push((&state.name, *span)),
                        Stmt::Atomic(b, _) => walk_becomes(&b.stmts, out),
                        Stmt::If { then_block, else_block, .. } => {
                            walk_becomes(&then_block.stmts, out);
                            if let Some(e) = else_block {
                                walk_becomes(&e.stmts, out);
                            }
                        }
                        Stmt::Match { arms, .. } => {
                            for a in arms {
                                walk_becomes(&a.body.stmts, out);
                            }
                        }
                        _ => {}
                    }
                }
            }
            let mut becomes = Vec::new();
            walk_becomes(&op.body.stmts, &mut becomes);
            for (state, span) in becomes {
                if !declared.iter().any(|s| s == state) {
                    self.err(span, format!(
                        "`become {}` in op '{}', but device '{}' declares no such state (§4.1)",
                        state, op.name.name, d.name.name
                    ));
                }
            }
        }
    }

    /// The device's provable current typestate (§4.1/D07): the tracked state if a
    /// `become` has run this reaction, else the type's declared initial state
    /// (the first listed), or `None` if the type declares no states.
    fn current_device_state(&self, device_id: usize, ty: &str) -> Option<String> {
        if let Some(s) = self.device_states.get(&device_id) {
            return Some(s.clone());
        }
        self.device_defs
            .get(ty)
            .and_then(|d| d.sections.states.as_ref())
            .and_then(|s| s.states.first())
            .map(|i| i.name.clone())
    }

    /// §4.1/D07 runtime typestate (audit P3-3): generate one `u32` state cell per
    /// stateful device with a `when`-guarded op, initialised to the initial state
    /// (index 0).  Recorded in `device_state_cells` for `become` writes + `when`
    /// guards during reaction lowering.
    fn build_state_cells(&mut self, scope: &Scope, vars: &mut Vec<SirVar>) {
        let mut seen = std::collections::HashSet::new();
        let mut insts: Vec<InstanceRef> = Vec::new();
        for b in scope.bindings.values() {
            if let Binding::Device(i) = b {
                if seen.insert(i.device) {
                    insts.push(i.clone());
                }
            }
        }
        insts.sort_by_key(|i| i.device); // deterministic cell order
        for inst in insts {
            let Some(def) = self.device_defs.get(&inst.ty) else { continue };
            let states: Vec<String> = def
                .sections
                .states
                .as_ref()
                .map(|s| s.states.iter().map(|i| i.name.clone()).collect())
                .unwrap_or_default();
            if states.is_empty() {
                continue;
            }
            let has_when = def.sections.ops.as_ref().is_some_and(|ops| {
                ops.items.iter().any(|it| {
                    let OpsItem::Op(o) = it;
                    o.when.is_some()
                })
            });
            if !has_when {
                continue;
            }
            let name = format!("__dev{}_state", inst.device);
            vars.push(SirVar {
                name: name.clone(),
                ty: SirType::U32,
                init: SirExpr::U64(0),
                is_cell: true,
            });
            self.device_state_cells.insert(inst.device, (name, states));
        }
    }

    /// §4.1/D07 (audit P3-3): record every `(device, state)` a device-op *call* in
    /// `block` can establish (a called op whose top-level `become` targets it),
    /// into `established_states`.  Recurses through nested statements/expressions.
    fn collect_established(&mut self, block: &Block, scope: &Scope) {
        for stmt in &block.stmts {
            self.collect_established_stmt(stmt, scope);
        }
    }

    fn collect_established_stmt(&mut self, stmt: &Stmt, scope: &Scope) {
        match stmt {
            Stmt::Let(l) => self.collect_established_expr(&l.init, scope),
            Stmt::Expr(e) => self.collect_established_expr(e, scope),
            Stmt::Poll { cond, .. } | Stmt::Await { cond, .. } => self.collect_established_expr(cond, scope),
            Stmt::If { cond, then_block, else_block, .. } => {
                self.collect_established_expr(cond, scope);
                self.collect_established(then_block, scope);
                if let Some(e) = else_block {
                    self.collect_established(e, scope);
                }
            }
            Stmt::For { start, end, body, .. } => {
                self.collect_established_expr(start, scope);
                self.collect_established_expr(end, scope);
                self.collect_established(body, scope);
            }
            Stmt::Atomic(b, _) => self.collect_established(b, scope),
            Stmt::Return(Some(e), _) => self.collect_established_expr(e, scope),
            Stmt::Exit(e, _) => self.collect_established_expr(e, scope),
            Stmt::Match { scrutinee, arms, .. } => {
                self.collect_established_expr(scrutinee, scope);
                for arm in arms {
                    self.collect_established(&arm.body, scope);
                }
            }
            Stmt::RegWrite { writes, .. } => {
                for (_, v) in writes {
                    self.collect_established_expr(v, scope);
                }
            }
            Stmt::Become(_, _) | Stmt::Return(None, _) => {}
        }
    }

    fn collect_established_expr(&mut self, expr: &Expr, scope: &Scope) {
        match &expr.kind {
            ExprKind::Call { callee, args, named } => {
                if let ExprKind::Field(dev_expr, method) = &callee.kind {
                    if let Some(root) = expr_root_ident(dev_expr) {
                        if let Some(Binding::Device(inst)) = scope.lookup(root).cloned() {
                            if let Some(op) = self.find_op(&inst.ty, &method.name) {
                                // All reachable targets, incl. conditional
                                // `become`s in match arms (audit A1).
                                let targets = op_become_targets(op);
                                for target in targets {
                                    self.established_states.insert((inst.device, target));
                                }
                            }
                        }
                    }
                }
                self.collect_established_expr(callee, scope);
                for a in args {
                    self.collect_established_expr(a, scope);
                }
                for (_, v) in named {
                    self.collect_established_expr(v, scope);
                }
            }
            ExprKind::Field(inner, _) | ExprKind::Not(inner) | ExprKind::Cast(inner, _) | ExprKind::Try(inner) => {
                self.collect_established_expr(inner, scope)
            }
            ExprKind::BinOp { lhs, rhs, .. }
            | ExprKind::Assign(lhs, rhs)
            | ExprKind::CompoundAssign(_, lhs, rhs) => {
                self.collect_established_expr(lhs, scope);
                self.collect_established_expr(rhs, scope);
            }
            _ => {}
        }
    }

    /// §4.1/§4.3 — `float`/`f64` is allowed only on a board whose SoC declares an
    /// `fpu` capability; otherwise it is a compile error (no silent soft-float).
    /// Resolve a type annotation at a *declaration* site (cell/local/param/cast
    /// target): map it to a SIR type and hard-error if it names an unknown type
    /// or a parsed-but-unlowered construct (audit #35 P7-3 / Finding C).  The
    /// error is deduped by span so a type resolved at more than one lowering site
    /// is only reported once.  Returns `u32` as a recovery placeholder on error.
    fn resolve_type_expr_checked(&mut self, ty: &TypeExpr) -> SirType {
        self.check_type_expr(ty);
        let mut resolved = resolve_type_expr(ty);
        // Audit D5: the pure resolver folds capacities with an EMPTY const
        // environment — a B3 const capacity (`ring<u32, CAP>`) resolved to 0.
        // Re-fold with the const env here (the checked path every declaration
        // uses).
        let refold = |n: &Expr, this: &mut Self| -> Option<u64> {
            match const_eval(n, &this.const_env()) {
                Some(ConstVal::Int(v)) => Some(v),
                _ => None,
            }
        };
        match (&mut resolved, &ty.kind) {
            (SirType::Ring { cap, .. }, TypeKind::Ring(_, n))
            | (SirType::Pool { cap, .. }, TypeKind::Pool(_, n))
            | (SirType::Array { cap, .. }, TypeKind::Array(_, n))
                if *cap == 0 =>
            {
                if let Some(v) = refold(n, self) {
                    *cap = v as u32;
                }
            }
            (SirType::Buffer { bytes }, TypeKind::Buffer(n)) if *bytes == 0 => {
                if let Some(v) = refold(n, self) {
                    *bytes = v as u32;
                }
            }
            _ => {}
        }
        resolved
    }

    /// Emit the P7-3 hard error for an unknown/unsupported type annotation
    /// (recursing into a `ring<T,N>` element).  Idempotent per span.
    fn check_type_expr(&mut self, ty: &TypeExpr) {
        match &ty.kind {
            TypeKind::Named(ident) => {
                // `buffer` (unsized) is a by-reference op-parameter type (§3.5,
                // audit B6).
                if ident.name == "buffer" {
                    return;
                }
                if primitive_sirtype(&ident.name).is_none() && self.reported_type_spans.insert(ty.span) {
                    self.err(
                        ty.span,
                        format!(
                            "unknown type `{}` — expected a built-in type \
                             (u8…u64/s8…s64, bool, bytes, instant, duration, \
                             float/f64, fixed<I,F>, ring<T,N>)",
                            ident.name
                        ),
                    );
                }
            }
            // Audit D5: a container capacity must fold to a positive constant
            // — non-const N silently became capacity 0 (every op a no-op).
            TypeKind::Buffer(n) => self.check_container_cap(n, ty.span),
            // Parsed by the grammar but not yet lowered — refuse rather than
            // silently treating them as `u32`.
            TypeKind::AnonEnum(_) => {
                if self.reported_type_spans.insert(ty.span) {
                    self.err(ty.span, "anonymous `enum { … }` types are not yet implemented");
                }
            }
            TypeKind::Ring(elem, n) | TypeKind::Pool(elem, n) | TypeKind::Array(elem, n) => {
                self.check_type_expr(elem);
                self.check_container_cap(n, ty.span);
            }
            TypeKind::Fixed(..) | TypeKind::Unit | TypeKind::Bytes => {}
        }
    }

    fn float_needs_fpu(&mut self, ty: &SirType, span: Span) {
        if matches!(ty, SirType::F32 | SirType::F64) {
            let fpu = self.board_ctx.as_ref().map(|c| c.fpu).unwrap_or(false);
            if !fpu {
                self.err(
                    span,
                    "`float` requires an FPU, but this program's SoC declares none (§4.3) — use `fixed<…>`, or add `fpu` to the soc on an FPU-bearing part",
                );
            }
        }
    }

    /// Build the register bindings for a device type (its `regs` + fields), to
    /// be put in scope inside that device's own op bodies (leaf MMIO).
    fn reg_infos(&self, device: usize, ty: &str) -> HashMap<String, RegInfo> {
        let mut m = HashMap::new();
        if let Some(def) = self.device_defs.get(ty) {
            if let Some(rs) = &def.sections.regs {
                for r in &rs.regs {
                    let reg_access = map_access(r.access);
                    let fields: HashMap<String, (u64, u8, SirRegAccess)> = r
                        .fields
                        .iter()
                        .map(|f| {
                            let (mask, shift) = bitspec_mask_shift(f.bits);
                            // A field's own `access` overrides the register's.
                            let access = f.access.map(map_access).unwrap_or(reg_access);
                            (f.name.name.clone(), (mask, shift, access))
                        })
                        .collect();
                    // Reading has a side effect if the register is rc, carries a
                    // pop_on_read/side_effect modifier, or any field is rc.
                    let read_side_effect = r.read_side_effect
                        || matches!(reg_access, SirRegAccess::Rc)
                        || fields.values().any(|(_, _, a)| matches!(a, SirRegAccess::Rc));
                    m.insert(
                        r.name.name.clone(),
                        RegInfo { device, offset: r.offset, width: r.width, access: reg_access, fields, read_side_effect, reserved: r.reserved },
                    );
                }
            }
        }
        m
    }

    /// The union of all fault codes declared by any op (interface or device),
    /// used to validate fault-injection scripts (§4.4/D14).
    fn declared_fault_codes(&self) -> std::collections::HashSet<String> {
        let mut codes = std::collections::HashSet::new();
        let iface_ops = self.interfaces.values().flat_map(|i| i.ops.iter());
        let dev_ops = self
            .device_defs
            .values()
            .filter_map(|d| d.sections.ops.as_ref())
            .flat_map(|s| s.items.iter().map(|OpsItem::Op(o)| o));
        for op in iface_ops.chain(dev_ops) {
            for c in &op.ret.fault_codes {
                codes.insert(c.name.clone());
            }
        }
        codes
    }

    /// Validate register field bit-specs against the register width (§4.2): a
    /// `bit[n]` or `field[hi:lo]` must fit in the register and have `hi >= lo`.
    fn check_regs(&mut self, d: &DeviceDef) {
        let Some(regs) = d.sections.regs.as_ref() else { return };
        for reg in &regs.regs {
            for f in &reg.fields {
                let bad = match f.bits {
                    BitSpec::Bit(n) => n as u16 >= reg.width as u16,
                    BitSpec::Range(hi, lo) => hi < lo || hi as u16 >= reg.width as u16,
                };
                if bad {
                    self.err(
                        f.span,
                        format!(
                            "field '{}' does not fit in {}-bit register '{}'",
                            f.name.name, reg.width, reg.name.name
                        ),
                    );
                }
            }
        }
    }

    /// §4.1/D18: const-evaluate an interface-need's `where` constraint against the
    /// provider's declared semantic properties (`provides <iface> { … }`), falling
    /// back to the interface's `property` defaults.  A false result — or a
    /// reference to a property the provider neither sets nor the interface
    /// defaults — is a compile error.
    #[allow(clippy::too_many_arguments)]
    fn check_need_properties(
        &mut self,
        inst_name: &str,
        need_name: &str,
        iface: &str,
        provider_ty: &str,
        constraint: &Expr,
        span: Span,
    ) {
        let mut env: HashMap<String, ConstVal> = HashMap::new();
        // 1. interface property defaults.
        if let Some(idef) = self.interfaces.get(iface) {
            let props: Vec<(String, Option<Expr>)> = idef
                .properties
                .iter()
                .map(|p| (p.name.name.clone(), p.default.clone()))
                .collect();
            for (name, def) in props {
                if let Some(def) = def {
                    match const_eval(&def, &HashMap::new()) {
                        Some(v) => {
                            env.insert(name, v);
                        }
                        // Audit D5: a non-const property value silently fell
                        // out of the environment (masquerading as "undeclared").
                        None => self.err(
                            def.span,
                            format!("interface `{iface}` property `{name}` default must be a compile-time constant (audit D5)"),
                        ),
                    }
                }
            }
        }
        // 2. the provider's declared values for this interface (override defaults).
        if let Some(dev) = self.device_defs.get(provider_ty) {
            let mut vals: Vec<(String, Expr)> = Vec::new();
            for block in &dev.sections.provides {
                if block.iface.name == iface {
                    for (k, vexpr) in &block.values {
                        vals.push((k.name.clone(), vexpr.clone()));
                    }
                }
            }
            for (k, vexpr) in vals {
                match const_eval(&vexpr, &HashMap::new()) {
                    Some(v) => {
                        env.insert(k, v);
                    }
                    None => self.err(
                        vexpr.span,
                        format!("`provides {iface}` value `{k}` must be a compile-time constant (audit D5)"),
                    ),
                }
            }
        }
        // 3. any property referenced but undeclared → error (typo / unsupported).
        let mut missing: Option<String> = None;
        collect_idents(constraint, &mut |name| {
            if missing.is_none() && !env.contains_key(name) {
                missing = Some(name.to_string());
            }
        });
        if let Some(prop) = missing {
            self.err(span, format!(
                "instance '{inst_name}': `{need_name}` constrains property `{prop}`, which the `{iface}` provider (type '{provider_ty}') does not declare (§4.1/D18)"
            ));
            return;
        }
        // 4. evaluate the constraint.
        match const_eval(constraint, &env) {
            Some(ConstVal::Bool(true)) => {}
            Some(ConstVal::Bool(false)) => self.err(span, format!(
                "instance '{inst_name}': the `{iface}` provider (type '{provider_ty}') does not satisfy the property constraint on `{need_name}` (§4.1/D18)"
            )),
            _ => self.err(span, format!(
                "instance '{inst_name}': the `where` constraint on `{need_name}` did not reduce to a boolean (§4.1/D18)"
            )),
        }
    }

    /// Does `ty` implement interface `iface` (a declared `implements`)?
    fn implements(&self, ty: &str, iface: &str) -> bool {
        self.device_defs
            .get(ty)
            .map(|d| d.implements.iter().any(|i| i.name == iface))
            .unwrap_or(false)
    }

    /// Check a device's `implements` claims against the interface op signatures
    /// (§4.1/D18): every interface op must have a matching device op with the
    /// same shape — name, arity, **`yields`**, and **fallibility** (a mismatch
    /// would break composition / fault propagation at runtime).
    fn check_conformance(&mut self, d: &DeviceDef) {
        // (name, arity, yields, fallible)
        let dev_ops: Vec<(&str, usize, bool, bool)> = d
            .sections
            .ops
            .as_ref()
            .map(|s| {
                s.items
                    .iter()
                    .map(|OpsItem::Op(o)| (o.name.name.as_str(), o.params.len(), o.yields, o.ret.fallible))
                    .collect()
            })
            .unwrap_or_default();
        for iface_name in &d.implements {
            // Snapshot the interface's op shapes so the immutable borrow is
            // released before reporting errors.
            let iface_ops: Vec<(String, usize, bool, bool)> = match self.interfaces.get(&iface_name.name) {
                Some(iface) => iface
                    .ops
                    .iter()
                    .map(|o| (o.name.name.clone(), o.params.len(), o.yields, o.ret.fallible))
                    .collect(),
                None => {
                    self.err(iface_name.span, format!("unknown interface '{}'", iface_name.name));
                    continue;
                }
            };
            for (opname, arity, iy, ifal) in &iface_ops {
                match dev_ops.iter().find(|(n, ..)| n == opname) {
                    None => self.err(
                        d.name.span,
                        format!(
                            "device '{}' implements '{}' but is missing op `{}`",
                            d.name.name, iface_name.name, opname
                        ),
                    ),
                    Some((_, a, dy, dfal)) if a != arity || dy != iy || dfal != ifal => self.err(
                        d.name.span,
                        format!(
                            "device '{}' op `{}` does not match interface '{}' (arity/yields/fallibility differ)",
                            d.name.name, opname, iface_name.name
                        ),
                    ),
                    Some(_) => {}
                }
            }
        }
    }

    fn lower_event_trigger(&mut self, event_ref: &EventRef, scope: &Scope) -> Option<SirTrigger> {
        let device_name = match expr_root_ident(&event_ref.device) {
            Some(n) => n,
            None => {
                self.err(event_ref.span, "event device must be a simple identifier");
                return None;
            }
        };
        let event_name = &event_ref.event.name;

        match scope.lookup(device_name).cloned() {
            Some(Binding::IntrinsicDevice(IntrinsicDevice::Sys)) => match event_name.as_str() {
                "start" => Some(SirTrigger::SysStart),
                other => {
                    self.err(event_ref.span, format!("unknown sys event '{}'; known: start", other));
                    None
                }
            },
            Some(Binding::Pin(pin)) => {
                let ev = self.resolve_pin_event(&pin, event_name, event_ref.span)?;
                Some(SirTrigger::Event(ev))
            }
            Some(_) => {
                self.err(event_ref.span, format!("'{}' is not an event-emitting device", device_name));
                None
            }
            None => {
                self.err(event_ref.span, format!("undefined device '{}'", device_name));
                None
            }
        }
    }

    /// Check that the pin's device type declares the named `emits` event, and
    /// intern a [`SirEvent`] for `(device, name, index)`.
    fn resolve_pin_event(&mut self, pin: &PinRef, event_name: &str, span: Span) -> Option<usize> {
        let declared = self
            .device_defs
            .get(&pin.port_type)
            .map(|d| d.sections.emits.iter().any(|e| e.name.name == event_name))
            .unwrap_or(false);
        if !declared {
            self.err(
                span,
                format!("device type '{}' does not emit event '{}'", pin.port_type, event_name),
            );
            return None;
        }
        Some(self.intern_event(pin.port_device, event_name, pin.index))
    }

    fn intern_event(&mut self, device: usize, name: &str, index: u8) -> usize {
        if let Some(ev) = self
            .events
            .iter()
            .find(|e| e.device == device && e.name == name && e.pin_index == Some(index))
        {
            return ev.id;
        }
        let id = self.events.len();
        self.events.push(SirEvent { id, name: name.to_string(), device, pin_index: Some(index) });
        id
    }

    // ── Statements & expressions ──────────────────────────────────────────────

    fn lower_block(&mut self, block: &Block, scope: &Scope, vars: &[SirVar]) -> Vec<SirStmt> {
        // Audit B4: inside a pure fn, guard every statement on the early-return
        // flag so a `return` short-circuits nested blocks and loop iterations.
        if let Some(flag) = self.fn_ret_flags.last().cloned() {
            let mut inner_scope = Scope::new();
            for (name, binding) in &scope.bindings {
                inner_scope.insert(name, binding.clone());
            }
            let mut out = Vec::new();
            for stmt in &block.stmts {
                let mut chunk = Vec::new();
                self.lower_stmt(stmt, &mut inner_scope, vars, &mut chunk);
                out.push(SirStmt::If {
                    cond: SirExpr::Not(Box::new(SirExpr::Load(flag.clone()))),
                    then: chunk,
                });
            }
            return out;
        }
        self.lower_block_plain(block, scope, vars)
    }

    fn lower_block_plain(&mut self, block: &Block, scope: &Scope, vars: &[SirVar]) -> Vec<SirStmt> {
        let mut local_scope = Scope::new();
        for (name, binding) in &scope.bindings {
            local_scope.insert(name, binding.clone());
        }
        let mut out = Vec::new();
        for stmt in &block.stmts {
            self.lower_stmt(stmt, &mut local_scope, vars, &mut out);
        }
        out
    }

    /// Build a binary-op SIR node.  Arithmetic ops (Add/Sub/Mul + their
    /// wrapping/saturating forms) become a width-checked [`SirExpr::Arith`] using
    /// the current target-type context; everything else stays an untyped `BinOp`.
    /// Like `make_binop`, but routes fixed-point `*` / `/` (whose operands are
    /// `fixed<I,F>`) to a rescaling `FixedArith` node (§4.3 P0-3c).  Add/sub on
    /// fixed stay raw integer arithmetic at the storage width.
    fn make_binop_typed(&self, op: BinOp, l: SirExpr, r: SirExpr, lhs: &Expr, rhs: &Expr, scope: &Scope) -> SirExpr {
        // Float operands (P6-8) take precedence: `+ - * /` route to FloatArith
        // (IEEE, no overflow trap).  Detect via either operand's type or the
        // enclosing float context (so `x * 2.0` with `x` float works).
        let float_w = match (self.expr_sirtype(lhs, scope), self.expr_sirtype(rhs, scope)) {
            (SirType::F32, _) | (_, SirType::F32) => Some(32u8),
            (SirType::F64, _) | (_, SirType::F64) => Some(64u8),
            _ => self.arith_float,
        };
        if let Some(width) = float_w {
            if let Some(fop) = float_binop(op) {
                return SirExpr::FloatArith { op: fop, width, lhs: Box::new(l), rhs: Box::new(r) };
            }
            // comparisons on floats fall through to the raw BinOp path below.
        }
        let fixed = match (self.expr_sirtype(lhs, scope), self.expr_sirtype(rhs, scope)) {
            (SirType::Fixed { int_bits, frac_bits, signed }, _)
            | (_, SirType::Fixed { int_bits, frac_bits, signed }) => Some((int_bits, frac_bits, signed)),
            _ => None,
        };
        if let Some((int_bits, frac_bits, signed)) = fixed {
            let width = SirType::fixed_storage_bits(int_bits, frac_bits) as u8;
            let mul = |mode| SirExpr::FixedArith {
                op: FixedArithOp::Mul, mode, frac_bits, width, signed,
                lhs: Box::new(l.clone()), rhs: Box::new(r.clone()),
            };
            match op {
                BinOp::Mul => return mul(OverflowMode::Trap),
                BinOp::MulWrap => return mul(OverflowMode::Wrap),
                BinOp::MulSat => return mul(OverflowMode::Saturate),
                BinOp::Div => {
                    return SirExpr::FixedArith {
                        op: FixedArithOp::Div, mode: OverflowMode::Trap, frac_bits, width, signed,
                        lhs: Box::new(l), rhs: Box::new(r),
                    }
                }
                _ => {} // add/sub/rem/compare → raw path below
            }
        }
        // Audit A11: ordered comparisons on signed operands (incl. signed
        // fixed-point at its storage width) carry width+sign so every consumer
        // compares identically.  Equality is sign-agnostic; unsigned ordered
        // compares keep the raw BinOp path unchanged.
        if matches!(op, BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge) {
            let cmp_ty = [self.expr_sirtype(lhs, scope), self.expr_sirtype(rhs, scope)]
                .into_iter()
                .find_map(|t| t.scalar_bits_signed().filter(|&(_, sg)| sg));
            let ctx_signed = self.arith_signed.then_some((self.arith_width as u32, true));
            if let Some((bits, _)) = cmp_ty.or(ctx_signed) {
                return SirExpr::Cmp {
                    op: ast_binop_to_sir(op),
                    width: bits.min(64) as u8,
                    signed: true,
                    lhs: Box::new(l),
                    rhs: Box::new(r),
                };
            }
        }
        self.make_binop(op, l, r)
    }

    /// Save the current arithmetic context (width, signed, fixed-frac, float).
    fn save_arith(&self) -> (u8, bool, Option<u8>, Option<u8>) {
        (self.arith_width, self.arith_signed, self.arith_frac, self.arith_float)
    }
    /// Raw fixed-point value of a decimal/voltage literal at the enclosing scale
    /// (default Q16.16): `round(mantissa * 2^F / 10^scale)` (§4.3 P0-3b).
    fn fixed_lit_raw(&self, mantissa: u64, scale: u32) -> u64 {
        let f = self.arith_frac.unwrap_or(16) as u32;
        // The lexer bounds fractional digits at 19 (audit A9); checked_pow is
        // belt-and-braces so an adversarial AST cannot panic here either.
        let pow10 = 10u128.checked_pow(scale).unwrap_or(u128::MAX);
        (((mantissa as u128) * (1u128 << f) + pow10 / 2) / pow10) as u64
    }
    /// Set the arithmetic context from a target type (so a fixed target's frac
    /// bits flow to any decimal/voltage literal in the initialiser, §4.3 P0-3b).
    fn set_arith_ty(&mut self, ty: &SirType) {
        let (w, s) = sirtype_ctx(ty);
        self.arith_width = w;
        self.arith_signed = s;
        self.arith_frac = sirtype_frac(ty);
        self.arith_float = match ty {
            SirType::F32 => Some(32),
            SirType::F64 => Some(64),
            _ => None,
        };
    }
    fn set_arith(&mut self, w: u8, s: bool, frac: Option<u8>) {
        self.arith_width = w;
        self.arith_signed = s;
        self.arith_frac = frac;
        self.arith_float = None;
    }
    fn restore_arith(&mut self, saved: (u8, bool, Option<u8>, Option<u8>)) {
        self.arith_width = saved.0;
        self.arith_signed = saved.1;
        self.arith_frac = saved.2;
        self.arith_float = saved.3;
    }

    fn make_binop(&self, op: BinOp, l: SirExpr, r: SirExpr) -> SirExpr {
        if let Some((aop, mode)) = arith_mode(op) {
            SirExpr::Arith {
                op: aop,
                mode,
                width: self.arith_width,
                signed: self.arith_signed,
                lhs: Box::new(l),
                rhs: Box::new(r),
            }
        } else {
            SirExpr::BinOp(ast_binop_to_sir(op), Box::new(l), Box::new(r))
        }
    }

    /// The `(width_bits, signed)` overflow context implied by an assignment
    /// target — a register field's width, or a cell/local's declared type.
    /// Float width (32/64) of an assignment place, if it is a `float` (P6-8) —
    /// so a decimal/int literal in the RHS lowers to a `FloatLit` and `+ - * /`
    /// route to `FloatArith`.
    fn place_float(&self, place: &SirPlace, scope: &Scope, vars: &[SirVar]) -> Option<u8> {
        if let SirPlace::Var(name) = place {
            let ty = vars
                .iter()
                .find(|v| &v.name == name)
                .map(|v| &v.ty)
                .or_else(|| match scope.lookup(name) {
                    Some(Binding::Local(_, ty)) | Some(Binding::Cell(_, ty)) => Some(ty),
                    _ => None,
                });
            return match ty {
                Some(SirType::F32) => Some(32),
                Some(SirType::F64) => Some(64),
                _ => None,
            };
        }
        None
    }

    fn place_ctx(&self, place: &SirPlace, scope: &Scope, vars: &[SirVar]) -> (u8, bool, Option<u8>) {
        match place {
            SirPlace::Reg { width, .. } => (*width, false, None),
            SirPlace::Var(name) => {
                let ty = vars
                    .iter()
                    .find(|v| &v.name == name)
                    .map(|v| &v.ty)
                    .or_else(|| match scope.lookup(name) {
                        Some(Binding::Local(_, ty)) | Some(Binding::Cell(_, ty)) => Some(ty),
                        _ => None,
                    });
                match ty {
                    Some(ty) => {
                        let (w, s) = sirtype_ctx(ty);
                        (w, s, sirtype_frac(ty))
                    }
                    None => (32, false, None),
                }
            }
        }
    }

    fn lower_stmt(&mut self, stmt: &Stmt, scope: &mut Scope, vars: &[SirVar], out: &mut Vec<SirStmt>) {
        match stmt {
            Stmt::Expr(expr) => self.lower_expr_stmt(expr, scope, vars, out),
            Stmt::Let(l) => {
                // §4.5 time-kind (so `let t = now()` is an instant) + §4.3
                // width/sign checks + FPU gate; an explicit annotation wins but is checked.
                let tk = self.time_kind(&l.init, scope);
                let init_vt = self.value_type(&l.init, scope);
                let ty = match &l.ty {
                    Some(t) => {
                        let ann = self.resolve_type_expr_checked(t);
                        self.check_assign_time(sirtype_time_kind(&ann), tk, l.init.span);
                        let annvt = sirtype_valtype(&ann);
                        self.check_assign_type(annvt, init_vt, l.init.span);
                        self.check_literal_range(annvt, &l.init, l.init.span);
                        self.float_needs_fpu(&ann, t.span); // §4.3 FPU gate
                        ann
                    }
                    None => time_kind_sirtype(tk).unwrap_or_else(|| {
                        // Audit D3: size the binding from the CHECKED value
                        // type — which now types calls from declared returns
                        // and joins both BinOp sides — so `let v = op()` is
                        // the op's type and `let w = a_u8 + b_u64` is 64-bit.
                        // Literals keep the width-from-value inference (so
                        // `let t = byte + 200` still traps at 8 bits).
                        match init_vt {
                            ValType::Int { width, signed } => sirtype_from_width_sign(width, signed),
                            ValType::Fixed { int_bits, frac_bits, signed } => {
                                SirType::Fixed { int_bits, frac_bits, signed }
                            }
                            ValType::Literal | ValType::Flexible => {
                                // Scope-aware inference picks up a fixed scale
                                // (§4.3 P0-3a); otherwise the literal inference.
                                let scoped = self.expr_sirtype(&l.init, scope);
                                if matches!(scoped, SirType::Fixed { .. }) {
                                    scoped
                                } else {
                                    infer_type_from_expr(&l.init)
                                }
                            }
                        }
                    }),
                };
                // §4.3: arithmetic in the initialiser is checked at the binding width.
                let saved = self.save_arith();
                self.set_arith_ty(&ty);
                let value = self.lower_expr_emit(&l.init, scope, vars, out);
                self.restore_arith(saved);
                self.local_types.insert(l.name.name.clone(), ty.clone()); // audit A4
                scope.insert(&l.name.name, Binding::Local(l.name.name.clone(), ty));
                out.push(SirStmt::Assign { target: SirPlace::Var(l.name.name.clone()), value });
            }
            Stmt::Atomic(block, span) => {
                // Lower the block into one critical section.  The ceiling is
                // filled in by `analyze_cells` (which knows cross-reaction cell
                // sharing); here we only emit the grouping + reject a yield.
                // Audit D4: the block gets a CHILD scope — a `let` inside
                // `atomic {}` no longer leaks into the enclosing body.
                let mut inner_scope = Scope::new();
                for (name, binding) in &scope.bindings {
                    inner_scope.insert(name, binding.clone());
                }
                let mut body = Vec::new();
                for s in &block.stmts {
                    self.lower_stmt(s, &mut inner_scope, vars, &mut body);
                }
                if body_yields(&body) || body.iter().any(|s| matches!(s, SirStmt::Await { .. })) {
                    self.err(
                        *span,
                        "an `atomic` block may not contain a yielding op or `await` (§5.5: a critical section cannot span a suspension)",
                    );
                }
                out.push(SirStmt::Critical { ceiling: 0, body });
            }
            Stmt::Poll { cond, within, fault_code, .. } => {
                // Bounded busy-wait, no suspension.  Lower the condition; the
                // metal backend turns `within` into a spin bound, the sim checks
                // it deterministically.
                let _ = self.time_kind(cond, scope); // §4.5 time-type the condition
                let _ = self.value_type(cond, scope); // §4.3 width/sign check
                let cond = self.lower_expr_emit(cond, scope, vars, out);
                out.push(SirStmt::Poll {
                    cond,
                    fault_code: fault_code.name.clone(),
                    within_ns: within.to_ns(),
                });
            }
            Stmt::Await { cond, within, fault_code, span } => {
                // Suspending bounded wait (§5.2): re-check on a cadence — a small
                // fraction of the budget — until `cond` holds or it elapses.
                // Audit A19: the condition is deliberately re-checked OUTSIDE
                // any critical (the wake-up pattern), in the TIMER2 tick's ISR
                // context on metal — a 64-bit cell there is two 32-bit loads
                // on Cortex-M4, so a concurrent writer could tear the read.
                // Reject 64-bit cells in await conditions.
                {
                    fn find_wide_cell<'a>(e: &Expr, this: &Resolver, scope: &Scope, vars: &'a [SirVar]) -> Option<String> {
                        match &e.kind {
                            ExprKind::Ident(id) => {
                                let wide = vars.iter().any(|v| {
                                    v.name == id.name
                                        && v.is_cell
                                        && matches!(v.ty.scalar_bits_signed(), Some((64, _)))
                                });
                                wide.then(|| id.name.clone())
                            }
                            ExprKind::BinOp { lhs, rhs, .. } => find_wide_cell(lhs, this, scope, vars)
                                .or_else(|| find_wide_cell(rhs, this, scope, vars)),
                            ExprKind::Not(i) | ExprKind::Neg(i) | ExprKind::Cast(i, _) | ExprKind::Try(i) => {
                                find_wide_cell(i, this, scope, vars)
                            }
                            _ => None,
                        }
                    }
                    if let Some(name) = find_wide_cell(cond, self, scope, vars) {
                        self.err(
                            *span,
                            format!(
                                "an `await` condition may not read the 64-bit cell '{name}' — the unsynchronised re-check in the tick ISR can tear a two-word load (§5.2, audit A19); compare a 32-bit cell instead"
                            ),
                        );
                    }
                }
                let cond = self.lower_expr_emit(cond, scope, vars, out);
                let within_ns = within.to_ns();
                let recheck_ns = (within_ns / 8).max(1_000); // ≥ 1µs cadence
                out.push(SirStmt::Await {
                    cond,
                    fault_code: fault_code.name.clone(),
                    within_ns,
                    recheck_ns,
                });
            }
            Stmt::If { cond, then_block, else_block, .. } => {
                // Audit B1: the plain conditional.  §4.5/§4.3 checks on the
                // condition, then lower onto SirStmt::If (which has no else)
                // via a captured condition temp: `if c {then}` + `if !c {else}`.
                let _ = self.time_kind(cond, scope);
                let _ = self.value_type(cond, scope);
                let c = self.fresh("if");
                self.local_types.insert(c.clone(), SirType::Bool); // audit A4
                let cv = self.lower_expr_emit(cond, scope, vars, out);
                out.push(SirStmt::Assign { target: SirPlace::Var(c.clone()), value: cv });
                // §4.1/D07 (audit A1): a `become` under either arm is
                // conditional — each arm lowers from the pre-if snapshot and
                // the post-if facts are the intersection.  A missing else arm
                // contributes the entry facts (the fall-through path).
                let entry_states = self.device_states.clone();
                let mut arm_states: Vec<HashMap<usize, String>> = Vec::new();
                self.device_states = entry_states.clone();
                let then = self.lower_block(then_block, scope, vars);
                arm_states.push(std::mem::take(&mut self.device_states));
                out.push(SirStmt::If { cond: SirExpr::Load(c.clone()), then });
                if let Some(eb) = else_block {
                    self.device_states = entry_states.clone();
                    let els = self.lower_block(eb, scope, vars);
                    arm_states.push(std::mem::take(&mut self.device_states));
                    out.push(SirStmt::If {
                        cond: SirExpr::Not(Box::new(SirExpr::Load(c))),
                        then: els,
                    });
                } else {
                    arm_states.push(entry_states.clone());
                }
                self.device_states = meet_device_states(arm_states, entry_states);
            }
            Stmt::For { var, start, end, inclusive, body, span } => {
                // Audit B2: a statically-bounded loop.  Both bounds must fold
                // at compile time — the trip count is exact, so WCET is
                // count × body and the stack bound is unaffected.
                let env: HashMap<String, ConstVal> = self.const_env();
                let fold = |e: &Expr, this: &mut Self, what: &str| -> Option<u64> {
                    match const_eval(e, &env) {
                        Some(ConstVal::Int(n)) => Some(n),
                        _ => {
                            this.err(
                                e.span,
                                format!("a `for` {what} bound must be a compile-time constant (§3.1, audit B2)"),
                            );
                            None
                        }
                    }
                };
                let (Some(s0), Some(mut e0)) = (fold(start, self, "start"), fold(end, self, "end")) else {
                    return;
                };
                if *inclusive {
                    let Some(next) = e0.checked_add(1) else {
                        self.err(*span, "`for` inclusive end overflows");
                        return;
                    };
                    e0 = next;
                }
                let count = e0.saturating_sub(s0);
                if count > 65_536 {
                    self.err(
                        *span,
                        format!("`for` trip count {count} exceeds the 65536 bound (a bounded loop must stay WCET-honest; §3.1, audit B2)"),
                    );
                    return;
                }
                // The induction var: a fresh-scoped u32 local bound to the
                // user's name inside the body.
                // Fresh storage for the induction var (audit B2): binding the
                // user's name to its own slot, so shadowing an outer `i`
                // neither clobbers it nor leaks the final loop value.
                let vname = var.name.clone();
                let storage = self.fresh("for");
                self.local_types.insert(storage.clone(), SirType::U32);
                let saved = scope.lookup(&vname).cloned();
                scope.insert(&vname, Binding::Local(storage.clone(), SirType::U32));
                // §4.1/D07: with a static trip count ≥ 1 the body runs
                // unconditionally, so its typestate facts stand; a zero-trip
                // loop's body never runs — restore the entry facts after
                // type-checking it (audit B2).
                let entry_states = self.device_states.clone();
                let lowered = self.lower_block(body, scope, vars);
                if count == 0 {
                    self.device_states = entry_states;
                }
                if let Some(b) = saved {
                    scope.insert(&vname, b);
                } else {
                    scope.bindings.remove(&vname);
                }
                // A loop body may not suspend: segmentation splits at TOP-LEVEL
                // suspension points only, so a yield inside a loop has no
                // resumable frame shape (§5.2).
                if body_yields(&lowered) || lowered.iter().any(|s| matches!(s, SirStmt::Await { .. })) {
                    self.err(*span, "a `for` body may not suspend (bus op / `await`) — loops are straight-line bounded (§5.2, audit B2)");
                    return;
                }
                if count == 0 {
                    return; // statically empty — body type-checked above, no code
                }
                out.push(SirStmt::For { var: storage, start: s0, end: e0, body: lowered });
            }
            Stmt::Become(state, span) => {
                // §4.1/D07 — a typestate transition on the device whose op body
                // is being inlined: record the static fact for the in-reaction
                // proof and, when the device has a runtime state cell, emit the
                // live write at the `become`'s actual position.  At reaction
                // level there is no device to transition — a compile error
                // (this was a silent no-op; audit 2026-07-04 A1).
                if let Some((device, _)) = self.inlining.last().cloned() {
                    self.device_states.insert(device, state.name.clone());
                    if let Some((cell, states)) = self.device_state_cells.get(&device).cloned() {
                        if let Some(idx) = states.iter().position(|s| s == &state.name) {
                            out.push(SirStmt::Assign {
                                target: SirPlace::Var(cell),
                                value: SirExpr::U64(idx as u64),
                            });
                        }
                    }
                } else {
                    self.err(
                        *span,
                        "`become` is only meaningful inside a device op body — a reaction has no device typestate to transition (§4.1/D07)",
                    );
                }
            }
            Stmt::Return(expr, _) => {
                // Inside an inlined op/fn body, `return X` binds the result
                // local; at the reaction top level it is a no-op.  In a pure
                // fn (audit B4) it also sets the early-return flag so the
                // remaining body is skipped.
                let target = self.op_result.last().cloned();
                if let (Some(e), Some(t)) = (expr, target) {
                    let val = self.lower_expr_emit(e, scope, vars, out);
                    out.push(SirStmt::Assign { target: SirPlace::Var(t), value: val });
                } else if let Some(e) = expr {
                    let _ = self.lower_expr_emit(e, scope, vars, out);
                }
                if let Some(flag) = self.fn_ret_flags.last().cloned() {
                    out.push(SirStmt::Assign { target: SirPlace::Var(flag), value: SirExpr::Bool(true) });
                }
            }
            Stmt::Exit(code, _) => {
                let val = self.lower_expr_emit(code, scope, vars, out);
                out.push(SirStmt::Exit(val));
            }
            Stmt::Match { scrutinee, arms, span } => {
                self.lower_match(scrutinee, arms, *span, scope, vars, out);
            }
            Stmt::RegWrite { reg, writes, span } => {
                self.lower_reg_write(reg, writes, *span, scope, vars, out);
            }
        }
    }

    /// Lower `REG{ a = .., b = .. }` to a single `SirStmt::RegWrite` (§4.2 P0-2c).
    fn lower_reg_write(
        &mut self,
        reg: &Ident,
        writes: &[(Ident, Expr)],
        span: Span,
        scope: &mut Scope,
        vars: &[SirVar],
        out: &mut Vec<SirStmt>,
    ) {
        let Some(Binding::Reg(ri)) = scope.lookup(&reg.name) else {
            self.err(reg.span, format!("'{}' is not a register", reg.name));
            return;
        };
        let (device, reg_offset, width, read_side_effect) =
            (ri.device, ri.offset, ri.width, ri.read_side_effect);
        // Resolve each field to (mask, shift, access) up front (immutable borrow
        // of scope) so we can then lower the value exprs (which need &mut self).
        let mut resolved = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut needs_rmw = false;
        for (field, _) in writes {
            match ri.fields.get(&field.name) {
                Some(&(mask, shift, access)) => {
                    if !seen.insert(field.name.clone()) {
                        self.err(field.span, format!("field '{}' written more than once in one `{}{{…}}`", field.name, reg.name));
                    }
                    if matches!(access, SirRegAccess::Ro) {
                        self.err(field.span, format!("cannot write read-only field '{}.{}' (§4.2)", reg.name, field.name));
                    }
                    if !matches!(access, SirRegAccess::W1c | SirRegAccess::Wo) {
                        needs_rmw = true;
                    }
                    resolved.push((mask, shift, access));
                }
                None => {
                    self.err(field.span, format!("register '{}' has no field '{}'", reg.name, field.name));
                    resolved.push((0, 0, SirRegAccess::Rw));
                }
            }
        }
        // A combined write that still needs a read (any non-w1c/wo field) must
        // not RMW a register whose read has a side effect (§4.2/D04, P0-2b).
        if needs_rmw && read_side_effect {
            self.err(span, format!(
                "register '{}' has a read-side-effect (rc/pop_on_read); a multi-field write that needs a read-modify-write would disturb it — write only w1c/wo fields, or the whole register, or `.raw` (§4.2)",
                reg.name
            ));
        }
        // Lower the value exprs at the register width.
        let saved = self.save_arith();
        self.set_arith(width, false, None);
        let sir_writes = writes
            .iter()
            .zip(resolved)
            .map(|((_, value), (mask, shift, access))| {
                let v = self.lower_expr_emit(value, scope, vars, out);
                (mask, shift, access, v)
            })
            .collect();
        self.restore_arith(saved);
        out.push(SirStmt::RegWrite { device, reg_offset, width, writes: sir_writes });
    }

    /// Lower `match <scrut> { <pat> => <body>, … }` (§4.4/D14) to a guarded
    /// if-chain, enforcing **totality**: exactly one `_` wildcard arm is required
    /// (no case may be silently unhandled).  Literal arms are mutually exclusive,
    /// so each is an independent `if __m == lit { … }`; the wildcard runs iff none
    /// matched (`__matched == 0`).
    fn lower_match(
        &mut self,
        scrutinee: &Expr,
        arms: &[MatchArm],
        span: Span,
        scope: &mut Scope,
        vars: &[SirVar],
        out: &mut Vec<SirStmt>,
    ) {
        // An `ok`/`fault` arm makes this a match over an op's *result* (§4.4/D14),
        // dispatched on the outcome code rather than the scrutinee's value.
        let is_result_match =
            arms.iter().any(|a| matches!(a.pattern, MatchPat::Ok(_) | MatchPat::Fault(_)));
        if is_result_match {
            self.lower_result_match(scrutinee, arms, span, scope, vars, out);
            return;
        }

        let wild_count = arms.iter().filter(|a| matches!(a.pattern, MatchPat::Wild)).count();
        if wild_count == 0 {
            self.err(span, "a `match` must be exhaustive — add a `_` arm (§4.4/D14)");
        } else if wild_count > 1 {
            self.err(span, "a `match` has more than one `_` arm");
        }

        let m = self.fresh("match");
        let matched = self.fresh("matched");
        let scrut_ty = self.expr_sirtype(scrutinee, scope);
        self.local_types.insert(m.clone(), scrut_ty); // audit A4
        let scrut_val = self.lower_expr_emit(scrutinee, scope, vars, out);
        out.push(SirStmt::Assign { target: SirPlace::Var(m.clone()), value: scrut_val });
        out.push(SirStmt::Assign { target: SirPlace::Var(matched.clone()), value: SirExpr::U64(0) });

        // §4.1/D07 (audit A1): a `become` inside an arm is *conditional* — each
        // arm lowers from the pre-match typestate snapshot, and the post-match
        // facts are the intersection across arms (only what every arm ends in
        // survives).  Exhaustiveness (the required `_` arm) makes the meet sound.
        let entry_states = self.device_states.clone();
        let mut arm_states: Vec<HashMap<usize, String>> = Vec::new();
        let mut wildcard: Option<&MatchArm> = None;
        let mut seen_lits: Vec<u64> = Vec::new();
        for arm in arms {
            match &arm.pattern {
                MatchPat::Wild => wildcard = Some(arm),
                MatchPat::Lit(lit) => {
                    if let Some(k) = lit_const(lit) {
                        if seen_lits.contains(&k) {
                            self.err(arm.span, format!("duplicate match arm for `{k}`"));
                        }
                        seen_lits.push(k);
                    } else {
                        self.err(arm.span, "match patterns must be integer or boolean literals");
                    }
                    let cond = SirExpr::BinOp(
                        SirBinOp::EqEq,
                        Box::new(SirExpr::Load(m.clone())),
                        Box::new(self.lower_expr(lit, scope)),
                    );
                    self.device_states = entry_states.clone();
                    let mut then = self.lower_block(&arm.body, scope, vars);
                    arm_states.push(std::mem::take(&mut self.device_states));
                    then.push(SirStmt::Assign {
                        target: SirPlace::Var(matched.clone()),
                        value: SirExpr::U64(1),
                    });
                    out.push(SirStmt::If { cond, then });
                }
                // `ok`/`fault` arms route to `lower_result_match`, so they never
                // reach the value-match path (guarded by `is_result_match`).
                MatchPat::Ok(_) | MatchPat::Fault(_) => {
                    self.err(arm.span, "`ok`/`fault` arms are only valid in a `match` over an op's result (§4.4/D14)");
                }
            }
        }
        if let Some(arm) = wildcard {
            self.device_states = entry_states.clone();
            let then = self.lower_block(&arm.body, scope, vars);
            arm_states.push(std::mem::take(&mut self.device_states));
            let cond = SirExpr::BinOp(
                SirBinOp::EqEq,
                Box::new(SirExpr::Load(matched.clone())),
                Box::new(SirExpr::U64(0)),
            );
            out.push(SirStmt::If { cond, then });
        }
        self.device_states = meet_device_states(arm_states, entry_states);
    }

    /// Lower `match <dev>.<op>(…) { ok [v] => …, fault <code> => …, … }` (§4.4/D14):
    /// a `match` over an op's **result**, dispatched on the outcome code rather
    /// than a value.  The op runs without propagating (`?`); the resumed
    /// transaction binds an outcome code index (`0` = ok, `1 + i` = the i-th
    /// declared fault code) which the lowered if-chain dispatches on.  Enforced
    /// **exhaustive**: every declared fault code (and `ok`) must be covered, or a
    /// `_` wildcard supplied.
    fn lower_result_match(
        &mut self,
        scrutinee: &Expr,
        arms: &[MatchArm],
        span: Span,
        scope: &mut Scope,
        vars: &[SirVar],
        out: &mut Vec<SirStmt>,
    ) {
        // The scrutinee must be a direct device-op call (no `?` — the match
        // handles faults itself).
        if matches!(scrutinee.kind, ExprKind::Try(_)) {
            self.err(span, "drop the `?` — a `match` over an op result handles its faults (§4.4/D14)");
        }
        let Some((_inst, op)) = self.resolve_op_call(scrutinee, scope) else {
            self.err(span, "a `match` with `ok`/`fault` arms requires a device-op call as its scrutinee (§4.4/D14)");
            return;
        };
        let op_name = op.name.name.clone();

        // Lower the scrutinee op-call, capturing its outcome code into a temp.
        // `lower_op_call` attaches `pending_match_code` to the *single* primitive
        // BusXfer it reaches — directly for a leaf bus op, or through inlining for
        // a **composed** op whose body wraps one bus transaction (e.g. a sensor
        // `read_temp` = `return bus.read_reg(...)?`), §3.5/§4.4 P3-2.
        let code = self.fresh("code");
        self.pending_match_code = Some(code.clone());
        let before = out.len();
        let val = self.lower_expr_emit(scrutinee, scope, vars, out);
        self.pending_match_code = None;

        // The matchable outcome rides exactly one bus transaction — the one that
        // consumed our `code`.  Its declared `fault_codes` are the runtime truth
        // (the leaf controller's), so exhaustiveness + arm indices come from it.
        let mut bus_count = 0usize;
        let mut fault_codes: Vec<String> = Vec::new();
        let mut carrier = false;
        for s in &out[before..] {
            if let SirStmt::BusXfer { code_dst, fault_codes: fc, .. } = s {
                bus_count += 1;
                if code_dst.as_deref() == Some(code.as_str()) {
                    fault_codes = fc.clone();
                    carrier = true;
                }
            }
        }
        if !carrier {
            self.err(span, format!("`match` over the result of '{}' is not supported — it performs no bus transaction with a matchable fault outcome (call it plainly, or use a value `match`) (§4.4/D14)", op_name));
            return;
        }
        if bus_count > 1 {
            self.err(span, format!("`match` over the result of '{}' is not yet supported — it performs {} bus transactions; only a single-transaction op carries one matchable outcome (§4.4/D14)", op_name, bus_count));
            return;
        }
        if fault_codes.is_empty() {
            self.err(span, format!("op '{}' declares no fault codes — there is nothing to `match` (use a plain call) (§4.4/D14)", op_name));
        }

        let value_tmp = self.fresh("okval");
        let ok_ty = self.resolve_type_expr_checked(&op.ret.ty);
        self.local_types.insert(value_tmp.clone(), ok_ty); // audit A4
        out.push(SirStmt::Assign { target: SirPlace::Var(value_tmp.clone()), value: val });

        let matched = self.fresh("matched");
        out.push(SirStmt::Assign { target: SirPlace::Var(matched.clone()), value: SirExpr::U64(0) });

        // §4.1/D07 (audit A1): the scrutinee op-call ran unconditionally (its
        // typestate facts are already in `device_states`), but each arm body is
        // conditional — snapshot here, meet across arms below.
        let entry_states = self.device_states.clone();
        let mut arm_states: Vec<HashMap<usize, String>> = Vec::new();

        // Exhaustiveness bookkeeping: every declared code + `ok` must be covered.
        let mut covered_ok = false;
        let mut covered: Vec<String> = Vec::new();
        let mut wildcard: Option<&MatchArm> = None;

        for arm in arms {
            match &arm.pattern {
                MatchPat::Wild => {
                    if wildcard.is_some() {
                        self.err(arm.span, "a `match` has more than one `_` arm");
                    }
                    wildcard = Some(arm);
                }
                MatchPat::Ok(bind) => {
                    if covered_ok {
                        self.err(arm.span, "duplicate `ok` arm");
                    }
                    covered_ok = true;
                    // Bind the returned value (if named) for this arm body only,
                    // then restore the prior binding (Scope is a flat table).
                    let saved = bind.as_ref().and_then(|n| scope.lookup(&n.name).cloned().map(|b| (n.name.clone(), b)));
                    let bound_name = bind.as_ref().map(|n| n.name.clone());
                    if let Some(name) = &bound_name {
                        let ret_ty = self.resolve_type_expr_checked(&op.ret.ty);
                        scope.insert(name, Binding::Local(value_tmp.clone(), ret_ty));
                    }
                    let cond = SirExpr::BinOp(
                        SirBinOp::EqEq,
                        Box::new(SirExpr::Load(code.clone())),
                        Box::new(SirExpr::U64(0)),
                    );
                    self.device_states = entry_states.clone();
                    let mut then = self.lower_block(&arm.body, scope, vars);
                    arm_states.push(std::mem::take(&mut self.device_states));
                    then.push(SirStmt::Assign { target: SirPlace::Var(matched.clone()), value: SirExpr::U64(1) });
                    out.push(SirStmt::If { cond, then });
                    // Restore: put back the shadowed binding, or remove ours.
                    if let Some((name, b)) = saved {
                        scope.insert(&name, b);
                    } else if let Some(name) = bound_name {
                        scope.bindings.remove(&name);
                    }
                }
                MatchPat::Fault(name) => {
                    let Some(idx) = fault_codes.iter().position(|c| c == &name.name) else {
                        self.err(name.span, format!("op '{}' cannot raise fault '{}' (declared: {}) (§4.4/D14)", op.name.name, name.name, fault_codes.join(", ")));
                        continue;
                    };
                    if covered.contains(&name.name) {
                        self.err(arm.span, format!("duplicate `fault {}` arm", name.name));
                    }
                    covered.push(name.name.clone());
                    let cond = SirExpr::BinOp(
                        SirBinOp::EqEq,
                        Box::new(SirExpr::Load(code.clone())),
                        Box::new(SirExpr::U64((idx + 1) as u64)),
                    );
                    self.device_states = entry_states.clone();
                    let mut then = self.lower_block(&arm.body, scope, vars);
                    arm_states.push(std::mem::take(&mut self.device_states));
                    then.push(SirStmt::Assign { target: SirPlace::Var(matched.clone()), value: SirExpr::U64(1) });
                    out.push(SirStmt::If { cond, then });
                }
                MatchPat::Lit(_) => {
                    self.err(arm.span, "a `match` over an op result takes `ok`/`fault`/`_` arms, not literal patterns (§4.4/D14)");
                }
            }
        }

        // Exhaustiveness: with no `_`, `ok` and every declared fault must appear.
        if wildcard.is_none() {
            let mut missing: Vec<String> = Vec::new();
            if !covered_ok {
                missing.push("ok".into());
            }
            for c in &fault_codes {
                if !covered.contains(c) {
                    missing.push(format!("fault {c}"));
                }
            }
            if !missing.is_empty() {
                self.err(span, format!("non-exhaustive `match` over op result — add {} (or a `_` arm) (§4.4/D14)", missing.join(", ")));
            }
        }
        if let Some(arm) = wildcard {
            self.device_states = entry_states.clone();
            let then = self.lower_block(&arm.body, scope, vars);
            arm_states.push(std::mem::take(&mut self.device_states));
            let cond = SirExpr::BinOp(
                SirBinOp::EqEq,
                Box::new(SirExpr::Load(matched.clone())),
                Box::new(SirExpr::U64(0)),
            );
            out.push(SirStmt::If { cond, then });
        }
        self.device_states = meet_device_states(arm_states, entry_states);
    }

    /// If `expr` is a direct device-instance op call (`<dev>.<op>(…)`), resolve
    /// and return the instance + op declaration.  Used by `lower_result_match`.
    fn resolve_op_call(&self, expr: &Expr, scope: &Scope) -> Option<(InstanceRef, OpDecl)> {
        let ExprKind::Call { callee, .. } = &expr.kind else { return None };
        let ExprKind::Field(dev_expr, method) = &callee.kind else { return None };
        let root = expr_root_ident(dev_expr)?;
        let Some(Binding::Device(inst)) = scope.lookup(root).cloned() else { return None };
        let op = self.find_op(&inst.ty, &method.name).cloned()?;
        Some((inst, op))
    }

    fn lower_expr_stmt(&mut self, expr: &Expr, scope: &mut Scope, vars: &[SirVar], out: &mut Vec<SirStmt>) {
        // §4.5 time-type + §4.3 width/sign checks over the whole statement (one pass each).
        let _ = self.time_kind(expr, scope);
        let _ = self.value_type(expr, scope);
        match &expr.kind {
            ExprKind::Assign(lhs, rhs) => {
                if let Some(place) = self.expr_to_place(lhs, scope) {
                    let (w, s, frac) = self.place_ctx(&place, scope, vars);
                    let saved = self.save_arith();
                    self.set_arith(w, s, frac);
                    self.arith_float = self.place_float(&place, scope, vars); // P6-8
                    let value = self.lower_expr_emit(rhs, scope, vars, out);
                    self.restore_arith(saved);
                    out.push(SirStmt::Assign { target: place, value });
                }
            }
            ExprKind::CompoundAssign(op, lhs, rhs) => {
                if let Some(place) = self.expr_to_place(lhs, scope) {
                    let (w, s, frac) = self.place_ctx(&place, scope, vars);
                    let saved = self.save_arith();
                    self.set_arith(w, s, frac);
                    self.arith_float = self.place_float(&place, scope, vars); // P6-8
                    let lhs_val = self.lower_expr(lhs, scope);
                    let rhs_val = self.lower_expr_emit(rhs, scope, vars, out);
                    let combined = self.make_binop_typed(*op, lhs_val, rhs_val, lhs, rhs, scope);
                    self.restore_arith(saved);
                    out.push(SirStmt::Assign { target: place, value: combined });
                }
            }
            ExprKind::Call { callee, args, named } => {
                // Audit D5: named arguments parsed and were silently DROPPED.
                if let Some((n, v)) = named.first() {
                    let sp = v.span;
                    let _ = n;
                    self.err(sp, "named arguments are not supported in op calls — pass positionally (audit D5)");
                }
                if let ExprKind::Field(dev_expr, method) = &callee.kind {
                    if let Some(device_name) = expr_root_ident(dev_expr) {
                        match scope.lookup(device_name).cloned() {
                            Some(Binding::IntrinsicDevice(IntrinsicDevice::HostIo)) => {
                                if let Some(s) = self.lower_host_io_call(method, args, scope) {
                                    out.push(s);
                                }
                                return;
                            }
                            Some(Binding::IntrinsicDevice(IntrinsicDevice::Sys)) => {
                                self.err(expr.span, "sys device has no callable ops");
                                return;
                            }
                            Some(Binding::Pin(pin)) => {
                                if let Some(s) = self.lower_pin_call(&pin, method, args, expr.span, scope) {
                                    out.push(s);
                                }
                                return;
                            }
                            Some(Binding::Device(inst)) => {
                                // op call as a statement: lower, discard the result.
                                self.lower_op_call(&inst, &method.name, args, false, expr.span, scope, vars, out);
                                return;
                            }
                            Some(Binding::Cell(cell, ty)) if matches!(ty, SirType::Ring { .. }) => {
                                self.lower_ring_stmt(&cell, &method.name, args, expr.span, scope, vars, out);
                                return;
                            }
                            Some(Binding::Cell(cell, ty)) if matches!(ty, SirType::Buffer { .. }) => {
                                self.lower_buffer_stmt(&cell, &method.name, args, expr.span, scope, vars, out);
                                return;
                            }
                            Some(Binding::Cell(cell, SirType::Array { elem_bytes, .. })) => {
                                self.lower_array_stmt(&cell, elem_bytes, &method.name, args, expr.span, scope, vars, out);
                                return;
                            }
                            Some(Binding::Cell(cell, ty)) if matches!(ty, SirType::Pool { .. }) => {
                                self.lower_pool_stmt(&cell, &method.name, args, expr.span, scope, vars, out);
                                return;
                            }
                            None => {
                                self.err(dev_expr.span, format!("undefined device '{}'", device_name));
                                return;
                            }
                            _ => {
                                self.err(dev_expr.span, format!("'{}' is not a callable device", device_name));
                                return;
                            }
                        }
                    }
                }
                self.err(expr.span, "unsupported call expression form");
            }
            _ => {
                let _ = self.lower_expr_emit(expr, scope, vars, out);
            }
        }
    }

    /// Like `lower_expr`, but may **emit statements** into `out` (for device-op
    /// calls, which lower to a `BusXfer` or to inlined op bodies) and returns the
    /// value expression to use.  Pure expressions delegate to `lower_expr`.
    fn lower_expr_emit(&mut self, expr: &Expr, scope: &mut Scope, vars: &[SirVar], out: &mut Vec<SirStmt>) -> SirExpr {
        match &expr.kind {
            // `<call>?` — fault propagates out of the enclosing op/reaction (§4.4).
            ExprKind::Try(inner) => {
                if let ExprKind::Call { callee, args, .. } = &inner.kind {
                    if let ExprKind::Field(dev_expr, method) = &callee.kind {
                        if let Some(root) = expr_root_ident(dev_expr) {
                            if let Some(Binding::Device(inst)) = scope.lookup(root).cloned() {
                                return self.lower_op_call(&inst, &method.name, args, true, expr.span, scope, vars, out);
                            }
                        }
                    }
                }
                // Audit D5: `?` on anything that is not a device-op call
                // silently passed the value through.
                self.err(
                    expr.span,
                    "`?` applies only to a fallible device-op call (§4.4) — this expression cannot fault",
                );
                self.lower_expr_emit(inner, scope, vars, out)
            }
            ExprKind::Call { callee, args, named } => {
                // Audit D5: named arguments parsed and were silently DROPPED.
                if let Some((_, v)) = named.first() {
                    self.err(v.span, "named arguments are not supported in op calls — pass positionally (audit D5)");
                }
                // §4.7 (audit B4): a bare-ident call to a declared pure fn
                // inlines here (now() stays the intrinsic; device ops below).
                if let ExprKind::Ident(fname) = &callee.kind {
                    if fname.name != "now" && self.fns.contains_key(&fname.name) {
                        return self.inline_fn_call(&fname.name, args, expr.span, scope, vars, out);
                    }
                }
                if let ExprKind::Field(dev_expr, method) = &callee.kind {
                    if let Some(root) = expr_root_ident(dev_expr) {
                        match scope.lookup(root).cloned() {
                            Some(Binding::Device(inst)) => {
                                return self.lower_op_call(&inst, &method.name, args, false, expr.span, scope, vars, out);
                            }
                            Some(Binding::Cell(cell, ty)) if matches!(ty, SirType::Ring { .. }) => {
                                return self.lower_ring_value(&cell, &method.name, args, expr.span, scope, vars, out);
                            }
                            Some(Binding::Cell(cell, ty)) if matches!(ty, SirType::Buffer { .. }) => {
                                return self.lower_buffer_value(&cell, &method.name, args, expr.span, scope, vars, out);
                            }
                            Some(Binding::Cell(cell, SirType::Array { elem_bytes, cap })) => {
                                return self.lower_array_value(&cell, elem_bytes, cap, &method.name, args, expr.span, scope, vars, out);
                            }
                            Some(Binding::Cell(cell, ty)) if matches!(ty, SirType::Pool { .. }) => {
                                return self.lower_pool_value(&cell, &method.name, args, expr.span, scope, vars, out);
                            }
                            _ => {}
                        }
                    }
                }
                self.lower_expr(expr, scope) // pin reads etc.
            }
            ExprKind::BinOp { op, lhs, rhs } => {
                let l = self.lower_expr_emit(lhs, scope, vars, out);
                let r = self.lower_expr_emit(rhs, scope, vars, out);
                self.make_binop_typed(*op, l, r, lhs, rhs, scope)
            }
            ExprKind::Not(inner) => SirExpr::Not(Box::new(self.lower_expr_emit(inner, scope, vars, out))),
            ExprKind::Neg(inner) => {
                // Audit A11: fold a literal to its two's complement (64-bit,
                // sign-extended — consumers mask to width); a runtime operand
                // lowers to `0 - x` in the arithmetic context, so `-x` traps
                // on `INT_MIN` by default (§4.3/SIL-004).
                if let ExprKind::IntLit(n) = inner.kind {
                    // Fold at the arithmetic-context width: consumers store
                    // width-masked raw (the sim's value domain), so -5 in an
                    // s32 context is 0xFFFFFFFB, not 64-bit-extended.
                    let w = self.arith_width.clamp(1, 64) as u32;
                    let raw = (n as i64).wrapping_neg() as u64;
                    let masked = if w >= 64 { raw } else { raw & ((1u64 << w) - 1) };
                    return SirExpr::U64(masked);
                }
                let v = self.lower_expr_emit(inner, scope, vars, out);
                SirExpr::Arith {
                    op: SirArithOp::Sub,
                    mode: OverflowMode::Trap,
                    width: self.arith_width,
                    signed: true,
                    lhs: Box::new(SirExpr::U64(0)),
                    rhs: Box::new(v),
                }
            }
            ExprKind::Cast(inner, ty) => {
                let from = self.expr_sirtype(inner, scope);
                let v = self.lower_expr_emit(inner, scope, vars, out);
                let to = self.resolve_type_expr_checked(ty);
                lower_cast(v, &from, &to)
            }
            _ => self.lower_expr(expr, scope),
        }
    }

    /// Lower a ring op used as a **statement** (§5.3): `r.push(v)` enqueues;
    /// `r.pop()` discards the dequeued value.
    /// Audit A4: a `ring.pop()` destination temp takes the ring's element
    /// width (an 8-byte element would otherwise truncate through the default
    /// 32-bit local).
    fn record_ring_elem_type(&mut self, dst: &str, cell: &str, vars: &[SirVar]) {
        if let Some(v) = vars.iter().find(|v| v.name == cell) {
            if let SirType::Ring { elem_bytes: 8, .. } = v.ty {
                self.local_types.insert(dst.to_string(), SirType::U64);
            }
        }
    }

    fn lower_ring_stmt(&mut self, cell: &str, method: &str, args: &[Expr], span: Span, scope: &mut Scope, vars: &[SirVar], out: &mut Vec<SirStmt>) {
        match method {
            "push" => {
                if args.len() != 1 {
                    self.err(span, "ring `push` takes exactly one argument");
                    return;
                }
                let value = self.lower_expr_emit(&args[0], scope, vars, out);
                out.push(SirStmt::RingPush { ring: cell.to_string(), value });
            }
            "pop" => {
                let dst = self.fresh("ringpop");
                self.record_ring_elem_type(&dst, cell, vars); // audit A4
                out.push(SirStmt::RingPop { ring: cell.to_string(), dst });
            }
            other => self.err(span, format!("ring has no op '{other}' (expected push/pop/len/is_empty/is_full)")),
        }
    }

    /// Lower a ring op used as a **value** (§5.3): `r.pop()` dequeues into a temp;
    /// `r.len()/is_empty()/is_full()` are pure reads.
    fn lower_ring_value(&mut self, cell: &str, method: &str, _args: &[Expr], span: Span, _scope: &mut Scope, _vars: &[SirVar], out: &mut Vec<SirStmt>) -> SirExpr {
        match method {
            "pop" => {
                let dst = self.fresh("ringpop");
                self.record_ring_elem_type(&dst, cell, _vars); // audit A4
                out.push(SirStmt::RingPop { ring: cell.to_string(), dst: dst.clone() });
                SirExpr::Load(dst)
            }
            "len" => SirExpr::RingLen(cell.to_string()),
            "is_empty" => SirExpr::RingEmpty(cell.to_string()),
            "is_full" => SirExpr::RingFull(cell.to_string()),
            "push" => {
                self.err(span, "ring `push` returns nothing — use it as a statement");
                SirExpr::U64(0)
            }
            other => {
                self.err(span, format!("ring has no op '{other}' (expected push/pop/len/is_empty/is_full)"));
                SirExpr::U64(0)
            }
        }
    }

    /// Lower a buffer op used as a **statement** (§5.3, P7-5a): `b.set(i, v)`
    /// writes the byte `v` at index `i` (a bounds-guarded, defined store).
    /// Lower an array op used as a **statement** (§5.3, audit B5): `a.set(i, v)`.
    #[allow(clippy::too_many_arguments)]
    fn lower_array_stmt(&mut self, cell: &str, _elem_bytes: u8, method: &str, args: &[Expr], span: Span, scope: &mut Scope, vars: &[SirVar], out: &mut Vec<SirStmt>) {
        match method {
            "set" => {
                if args.len() != 2 {
                    self.err(span, "array `set` takes exactly two arguments (index, value)");
                    return;
                }
                let index = self.lower_expr_emit(&args[0], scope, vars, out);
                let value = self.lower_expr_emit(&args[1], scope, vars, out);
                out.push(SirStmt::ArraySet { arr: cell.to_string(), index, value });
            }
            "get" | "len" => {
                self.err(span, format!("array `{method}` returns a value — use it in an expression"));
            }
            other => self.err(span, format!("array has no op '{other}' (expected set/get/len)")),
        }
    }

    /// Lower an array op used as a **value** (§5.3, audit B5): `a.get(i)` reads
    /// the element at `i` (0 out of range); `a.len()` is the fixed capacity.
    #[allow(clippy::too_many_arguments)]
    fn lower_array_value(&mut self, cell: &str, elem_bytes: u8, cap: u32, method: &str, args: &[Expr], span: Span, scope: &mut Scope, vars: &[SirVar], out: &mut Vec<SirStmt>) -> SirExpr {
        match method {
            "get" => {
                if args.len() != 1 {
                    self.err(span, "array `get` takes exactly one argument (index)");
                    return SirExpr::U64(0);
                }
                let index = self.lower_expr_emit(&args[0], scope, vars, out);
                SirExpr::ArrayGet {
                    arr: cell.to_string(),
                    index: Box::new(index),
                    elem_bits: elem_bytes.saturating_mul(8),
                }
            }
            "len" => SirExpr::U64(cap as u64),
            "set" => {
                self.err(span, "array `set` returns nothing — use it as a statement");
                SirExpr::U64(0)
            }
            other => {
                self.err(span, format!("array has no op '{other}' (expected set/get/len)"));
                SirExpr::U64(0)
            }
        }
    }

    fn lower_buffer_stmt(&mut self, cell: &str, method: &str, args: &[Expr], span: Span, scope: &mut Scope, vars: &[SirVar], out: &mut Vec<SirStmt>) {
        match method {
            "set" => {
                if args.len() != 2 {
                    self.err(span, "buffer `set` takes exactly two arguments (index, value)");
                    return;
                }
                let index = self.lower_expr_emit(&args[0], scope, vars, out);
                let value = self.lower_expr_emit(&args[1], scope, vars, out);
                out.push(SirStmt::BufferSet { buffer: cell.to_string(), index, value });
            }
            "get" | "len" => {
                self.err(span, format!("buffer `{method}` returns a value — use it in an expression"));
            }
            other => self.err(span, format!("buffer has no op '{other}' (expected set/get/len)")),
        }
    }

    /// Lower a buffer op used as a **value** (§5.3, P7-5a): `b.get(i)` reads the
    /// byte at `i` (0 if out of range); `b.len` is the fixed capacity.
    fn lower_buffer_value(&mut self, cell: &str, method: &str, args: &[Expr], span: Span, scope: &mut Scope, vars: &[SirVar], out: &mut Vec<SirStmt>) -> SirExpr {
        match method {
            "get" => {
                if args.len() != 1 {
                    self.err(span, "buffer `get` takes exactly one argument (index)");
                    return SirExpr::U64(0);
                }
                let index = self.lower_expr_emit(&args[0], scope, vars, out);
                SirExpr::BufferGet { buffer: cell.to_string(), index: Box::new(index) }
            }
            "len" => SirExpr::BufferLen(cell.to_string()),
            "set" => {
                self.err(span, "buffer `set` returns nothing — use it as a statement");
                SirExpr::U64(0)
            }
            other => {
                self.err(span, format!("buffer has no op '{other}' (expected set/get/len)"));
                SirExpr::U64(0)
            }
        }
    }

    /// Lower a pool op used as a **statement** (§5.3, P7-5b): `p.free(h)` /
    /// `p.set(h, v)`; a discarded `p.alloc()` still claims a slot.
    fn lower_pool_stmt(&mut self, cell: &str, method: &str, args: &[Expr], span: Span, scope: &mut Scope, vars: &[SirVar], out: &mut Vec<SirStmt>) {
        match method {
            "alloc" => {
                let dst = self.fresh("poolalloc");
                out.push(SirStmt::PoolAlloc { pool: cell.to_string(), dst });
            }
            "free" => {
                if args.len() != 1 {
                    self.err(span, "pool `free` takes exactly one argument (handle)");
                    return;
                }
                let handle = self.lower_expr_emit(&args[0], scope, vars, out);
                out.push(SirStmt::PoolFree { pool: cell.to_string(), handle });
            }
            "set" => {
                if args.len() != 2 {
                    self.err(span, "pool `set` takes exactly two arguments (handle, value)");
                    return;
                }
                let handle = self.lower_expr_emit(&args[0], scope, vars, out);
                let value = self.lower_expr_emit(&args[1], scope, vars, out);
                out.push(SirStmt::PoolSet { pool: cell.to_string(), handle, value });
            }
            "get" | "count" | "cap" => {
                self.err(span, format!("pool `{method}` returns a value — use it in an expression"));
            }
            other => self.err(span, format!("pool has no op '{other}' (expected alloc/free/set/get/count/cap/is_full/is_empty)")),
        }
    }

    /// Lower a pool op used as a **value** (§5.3, P7-5b): `p.alloc()` returns the
    /// claimed handle (or the exhausted sentinel = `cap`); `p.get(h)` reads a
    /// slot; `p.count()`/`p.cap()` are pure reads.
    fn lower_pool_value(&mut self, cell: &str, method: &str, args: &[Expr], span: Span, scope: &mut Scope, vars: &[SirVar], out: &mut Vec<SirStmt>) -> SirExpr {
        match method {
            "alloc" => {
                let dst = self.fresh("poolalloc");
                out.push(SirStmt::PoolAlloc { pool: cell.to_string(), dst: dst.clone() });
                SirExpr::Load(dst)
            }
            "get" => {
                if args.len() != 1 {
                    self.err(span, "pool `get` takes exactly one argument (handle)");
                    return SirExpr::U64(0);
                }
                let handle = self.lower_expr_emit(&args[0], scope, vars, out);
                SirExpr::PoolGet { pool: cell.to_string(), handle: Box::new(handle) }
            }
            "count" => SirExpr::PoolCount(cell.to_string()),
            "cap" => SirExpr::PoolCap(cell.to_string()),
            // Audit D6: exhaustion predicates, symmetric with ring's — so the
            // checked-alloc idiom is `if !p.is_full() { let h = p.alloc() … }`.
            "is_full" => SirExpr::Cmp {
                op: SirBinOp::Ge,
                width: 32,
                signed: false,
                lhs: Box::new(SirExpr::PoolCount(cell.to_string())),
                rhs: Box::new(SirExpr::PoolCap(cell.to_string())),
            },
            "is_empty" => SirExpr::Cmp {
                op: SirBinOp::EqEq,
                width: 32,
                signed: false,
                lhs: Box::new(SirExpr::PoolCount(cell.to_string())),
                rhs: Box::new(SirExpr::U64(0)),
            },
            "free" | "set" => {
                self.err(span, format!("pool `{method}` returns nothing — use it as a statement"));
                SirExpr::U64(0)
            }
            other => {
                self.err(span, format!("pool has no op '{other}' (expected alloc/free/set/get/count/cap/is_full/is_empty)"));
                SirExpr::U64(0)
            }
        }
    }

    /// Lower a composed/leaf device-op call (the keystone, §3.5).  A primitive
    /// (empty-bodied, `yields`) op is a bus transaction → `SirStmt::BusXfer`;
    /// an op with a body is **inlined** (params + `needs` substituted), recursing
    /// to the substrate.  Returns the result value.
    #[allow(clippy::too_many_arguments)] // inherent lowering context (call + scope/vars/out)
    fn lower_op_call(
        &mut self,
        inst: &InstanceRef,
        op_name: &str,
        args: &[Expr],
        propagate: bool,
        span: Span,
        scope: &mut Scope,
        vars: &[SirVar],
        out: &mut Vec<SirStmt>,
    ) -> SirExpr {
        let Some(op) = self.find_op(&inst.ty, op_name).cloned() else {
            self.err(span, format!("device type '{}' has no op '{}'", inst.ty, op_name));
            return SirExpr::U64(0);
        };
        // §4.1/D07 — static typestate check: a `when S` op is callable only when
        // the device is provably in state S (a dominating `become` in this
        // reaction's straight-line flow).  Otherwise it is a compile error.
        if let Some(required) = &op.when {
            let current = self.current_device_state(inst.device, &inst.ty);
            let provable = current.as_deref() == Some(required.name.as_str());
            if !provable {
                // Not statically proven in this reaction's straight-line flow
                // (e.g. the state is established in *another* reaction).  If the
                // state is one the device can actually reach, lower a RUNTIME
                // precondition guard on the device's live state cell — a mismatch
                // drives the safe state (§5.6) — instead of a compile error
                // (§4.1/D07, audit P3-3).  A state no op can establish is still a
                // compile error (the op would be uncallable).
                let establishable = self
                    .established_states
                    .contains(&(inst.device, required.name.clone()));
                match self.device_state_cells.get(&inst.device).cloned() {
                    Some((cell, states)) if establishable => {
                        let idx = states.iter().position(|s| s == &required.name).unwrap_or(0) as u64;
                        out.push(SirStmt::If {
                            cond: SirExpr::BinOp(
                                SirBinOp::NotEq,
                                Box::new(SirExpr::Load(cell)),
                                Box::new(SirExpr::U64(idx)),
                            ),
                            then: vec![SirStmt::DriveSafe],
                        });
                    }
                    // Not provable here and no reaction establishes the state →
                    // the op is provably uncallable: a compile error (§4.1/D07).
                    _ => self.err(
                        span,
                        format!(
                            "op '{}' requires device type '{}' to be in state '{}', but it is in state '{}' here and no reaction establishes '{}' — add a `become {}` before the call (§4.1/D07)",
                            op_name,
                            inst.ty,
                            required.name,
                            current.as_deref().unwrap_or("<unknown>"),
                            required.name,
                            required.name,
                        ),
                    ),
                }
            }
        }
        // The op's typestate transition is applied by its inlined `become`
        // statements (see `Stmt::Become` in `lower_stmt`): the static fact and
        // the runtime state-cell write land at the `become`'s actual position,
        // and a `become` under a `match` joins by intersection across arms
        // rather than being treated as unconditional (audit 2026-07-04 A1).
        if args.len() != op.params.len() {
            self.err(span, format!("op '{}' takes {} arg(s), got {}", op_name, op.params.len(), args.len()));
            return SirExpr::U64(0);
        }
        let arg_vals: Vec<SirExpr> = args.iter().map(|a| self.lower_expr_emit(a, scope, vars, out)).collect();

        // Primitive bus transaction: empty body + yields → serviced by the
        // substrate (sim bus model / metal MMIO).
        if op.body.stmts.is_empty() && op.yields {
            // §3.5/SIL-003 (audit B6): a `buffer`-typed parameter makes this a
            // BLOCK transaction — the matching argument must be a buffer cell
            // (bound by NAME, by reference), and the `n` argument that follows
            // it is the length.  One suspension fills the whole buffer.
            let mut block_rx: Option<(String, Box<SirExpr>)> = None;
            let mut scalar_args: Vec<SirExpr> = Vec::new();
            let mut arg_iter = arg_vals.into_iter();
            for (i, p) in op.params.iter().enumerate() {
                let is_buffer_param =
                    matches!(&p.ty.kind, TypeKind::Named(id) if id.name == "buffer");
                let v = arg_iter.next().unwrap_or(SirExpr::U64(0));
                if is_buffer_param {
                    // The lowered arg for a buffer cell is a Load of its name.
                    let Some(arg_expr) = args.get(i) else { continue };
                    let bound = match &arg_expr.kind {
                        ExprKind::Ident(id) => match scope.lookup(&id.name) {
                            Some(Binding::Cell(cell, SirType::Buffer { .. })) => Some(cell.clone()),
                            _ => None,
                        },
                        _ => None,
                    };
                    match bound {
                        Some(cell) => {
                            // The next scalar arg is the byte count.
                            let len = arg_iter.next().unwrap_or(SirExpr::U64(0));
                            block_rx = Some((cell, Box::new(len)));
                            break; // one block param per primitive (v1)
                        }
                        None => {
                            self.err_coded(
                                arg_expr.span,
                                "SIL-003",
                                "a `buffer` argument to a bus op must be a buffer<N> cell (passed by reference; §3.5, audit B6)",
                                Some("declare `cell buf : buffer<N> = 0` and pass `buf`"),
                            );
                            return SirExpr::U64(0);
                        }
                    }
                } else {
                    scalar_args.push(v);
                }
            }
            let dst = self.fresh("bus");
            let fault_codes = op.ret.fault_codes.iter().map(|c| c.name.clone()).collect();
            out.push(SirStmt::BusXfer {
                device: inst.device,
                op: op_name.to_string(),
                args: scalar_args,
                dst: dst.clone(),
                propagate,
                fault_codes,
                code_dst: self.pending_match_code.take(),
                block_rx,
            });
            return SirExpr::Load(dst);
        }

        // §5.3/SIL-005 — recursion is banned: a re-entry of an op already on the
        // active inline path is a compile error (and would otherwise hang the
        // inliner with no fixed stack bound).
        if self.inlining.iter().any(|(d, o)| *d == inst.device && o == op_name) {
            self.err_coded(
                span,
                "SIL-005",
                format!("op '{op_name}' is recursive — recursion is banned so the worst-case stack stays bounded (§5.3)"),
                Some("restructure the call chain so no op re-enters itself"),
            );
            return SirExpr::U64(0);
        }
        self.inlining.push((inst.device, op_name.to_string()));

        // Otherwise inline the op body with params + needs substituted.
        let mut inner = Scope::new();
        for ((p, v), arg_expr) in op.params.iter().zip(arg_vals).zip(args.iter()) {
            // §3.5 (audit B6): a `buffer` param aliases the caller's buffer
            // cell by name — pass-by-reference through composition.
            if matches!(&p.ty.kind, TypeKind::Named(id) if id.name == "buffer") {
                if let ExprKind::Ident(id) = &arg_expr.kind {
                    if let Some(Binding::Cell(cell, ty @ SirType::Buffer { .. })) =
                        scope.lookup(&id.name).map(|b| b.clone())
                    {
                        inner.insert(&p.name.name, Binding::Cell(cell, ty));
                        continue;
                    }
                }
                self.err(
                    arg_expr.span,
                    "a `buffer` argument must be a buffer<N> cell (passed by reference; §3.5, audit B6)",
                );
                continue;
            }
            let tmp = self.fresh("arg");
            out.push(SirStmt::Assign { target: SirPlace::Var(tmp.clone()), value: v });
            let p_ty = self.resolve_type_expr_checked(&p.ty);
            self.local_types.insert(tmp.clone(), p_ty.clone()); // audit A4
            inner.insert(&p.name.name, Binding::Local(tmp, p_ty));
        }
        if let Some(needs) = self.instance_needs.get(&inst.device).cloned() {
            for (name, val) in needs {
                match val {
                    NeedVal::Device(r) => inner.insert(&name, Binding::Device(r)),
                    NeedVal::Const(c) => {
                        let tmp = self.fresh("need");
                        out.push(SirStmt::Assign { target: SirPlace::Var(tmp.clone()), value: SirExpr::U64(c) });
                        inner.insert(&name, Binding::Local(tmp, SirType::U32));
                    }
                }
            }
        }
        // The device's own registers are in scope inside its op bodies (leaf MMIO).
        for (name, ri) in self.reg_infos(inst.device, &inst.ty) {
            inner.insert(&name, Binding::Reg(ri));
        }
        let result = self.fresh("r");
        let ret_ty = self.resolve_type_expr_checked(&op.ret.ty);
        self.local_types.insert(result.clone(), ret_ty); // audit A4
        out.push(SirStmt::Assign { target: SirPlace::Var(result.clone()), value: SirExpr::U64(0) });
        self.op_result.push(result.clone());
        for stmt in &op.body.stmts {
            self.lower_stmt(stmt, &mut inner, vars, out);
        }
        self.op_result.pop();
        self.inlining.pop();
        SirExpr::Load(result)
    }

    /// §4.7 (audit B4): inline a pure-fn call.  The inner scope holds ONLY the
    /// parameters (consts resolve via the global table), which is what makes
    /// the fn pure by construction: cells, registers, and devices are simply
    /// not in scope.  Recursion is banned; the body may not suspend.
    fn inline_fn_call(
        &mut self,
        name: &str,
        args: &[Expr],
        span: Span,
        scope: &mut Scope,
        vars: &[SirVar],
        out: &mut Vec<SirStmt>,
    ) -> SirExpr {
        let Some(f) = self.fns.get(name).cloned() else {
            return SirExpr::U64(0);
        };
        if args.len() != f.params.len() {
            self.err(span, format!("fn '{}' takes {} arg(s), got {}", name, f.params.len(), args.len()));
            return SirExpr::U64(0);
        }
        if self.fn_inlining.iter().any(|n| n == name) {
            self.err_coded(
                span,
                "SIL-005",
                format!("fn '{name}' is recursive — recursion is banned so the worst-case stack stays bounded (§5.3)"),
                Some("restructure so no fn calls itself, directly or transitively"),
            );
            return SirExpr::U64(0);
        }
        self.fn_inlining.push(name.to_string());
        // Args evaluate in the CALLER's scope, then bind as typed temps.
        let mut inner = Scope::new();
        for (p, a) in f.params.iter().zip(args) {
            let saved = self.save_arith();
            let p_ty = self.resolve_type_expr_checked(&p.1);
            self.set_arith_ty(&p_ty);
            let v = self.lower_expr_emit(a, scope, vars, out);
            self.restore_arith(saved);
            let tmp = self.fresh("fnarg");
            self.local_types.insert(tmp.clone(), p_ty.clone());
            out.push(SirStmt::Assign { target: SirPlace::Var(tmp.clone()), value: v });
            inner.insert(&p.0.name, Binding::Local(tmp, p_ty));
        }
        let result = self.fresh("fnr");
        let ret_ty = f.ret.as_ref().map(|t| self.resolve_type_expr_checked(t)).unwrap_or(SirType::U32);
        self.local_types.insert(result.clone(), ret_ty);
        out.push(SirStmt::Assign { target: SirPlace::Var(result.clone()), value: SirExpr::U64(0) });
        // Early-return flag: `return` sets it; every statement in the body
        // (at every nesting level, via lower_block's guard) is skipped once
        // it is set, so `if cond { return 100 }  return s` behaves.
        let ret_flag = self.fresh("fnret");
        self.local_types.insert(ret_flag.clone(), SirType::Bool);
        out.push(SirStmt::Assign { target: SirPlace::Var(ret_flag.clone()), value: SirExpr::Bool(false) });
        self.op_result.push(result.clone());
        self.fn_ret_flags.push(ret_flag.clone());
        let before = out.len();
        for stmt in &f.body.stmts {
            let mut chunk = Vec::new();
            self.lower_stmt(stmt, &mut inner, vars, &mut chunk);
            out.push(SirStmt::If {
                cond: SirExpr::Not(Box::new(SirExpr::Load(ret_flag.clone()))),
                then: chunk,
            });
        }
        self.fn_ret_flags.pop();
        self.op_result.pop();
        self.fn_inlining.pop();
        // Belt-and-braces (purity_walk rejects these at declaration): the
        // lowered body must not suspend.
        if body_yields(&out[before..]) || out[before..].iter().any(|s| matches!(s, SirStmt::Await { .. })) {
            self.err(span, format!("fn '{name}' may not suspend (§4.7, audit B4)"));
        }
        SirExpr::Load(result)
    }

    fn fresh(&mut self, prefix: &str) -> String {
        let n = self.tmp_counter;
        self.tmp_counter += 1;
        format!("__{}{}", prefix, n)
    }

    /// Lower a device instance's `safe` op (§5.6) into a statement sequence, with
    /// the device's registers + needs in scope.  Returns `None` if the device
    /// declares no `safe_state` / `safe` op.  A safe op must be **non-yielding**
    /// (it must not depend on the scheduler it may be escaping).
    fn lower_safe_seq(&mut self, device: usize, ty: &str) -> Option<SafeSeq> {
        let def = self.device_defs.get(ty)?.clone();
        let state = def.sections.safe_state.clone();
        let op = self.find_op(ty, "safe").cloned();
        // `safe_state` and a `safe` op go together (§5.6); one without the other
        // is a mistake, not silent no-op.
        match (&state, &op) {
            (None, None) => return None, // device has no safe behaviour
            (Some(_), None) => {
                self.err(def.name.span, format!("device '{}' declares `safe_state` but has no `safe` op (§5.6)", ty));
                return None;
            }
            (None, Some(o)) => {
                self.err(o.span, format!("device '{}' has a `safe` op but no `safe_state` (§5.6)", ty));
                return None;
            }
            (Some(_), Some(_)) => {}
        }
        let op = op.unwrap();
        if op.yields {
            self.err(op.span, "a `safe` op may not yield (§5.6: it must not depend on the scheduler)");
            return None;
        }
        let mut inner = Scope::new();
        // needs before regs — same order as `lower_op_call`, so name resolution
        // is consistent between safe and non-safe ops.
        if let Some(needs) = self.instance_needs.get(&device).cloned() {
            for (name, val) in needs {
                if let NeedVal::Device(r) = val {
                    inner.insert(&name, Binding::Device(r));
                }
            }
        }
        for (name, ri) in self.reg_infos(device, ty) {
            inner.insert(&name, Binding::Reg(ri));
        }
        let mut body = Vec::new();
        // Lower with the device on the inline path so a `become` in the safe op
        // resolves to this device — but outside any reaction, so the static
        // typestate facts it establishes must not leak: save/restore (audit A1).
        let saved_states = std::mem::take(&mut self.device_states);
        self.inlining.push((device, "safe".to_string()));
        for stmt in &op.body.stmts {
            self.lower_stmt(stmt, &mut inner, &[], &mut body);
        }
        self.inlining.pop();
        self.device_states = saved_states;
        // §5.6: a safe op must not yield even *indirectly* (via a yielding sub-op
        // that lowered to a bus transaction).
        if body_yields(&body) {
            self.err(op.span, "a `safe` op may not yield, even indirectly via a bus transaction (§5.6)");
            return None;
        }
        Some(SafeSeq { device, state: state.unwrap().name, body })
    }

    /// Lower a pin op call (`led.set(x)`) to a register access (§6.5).
    ///
    /// The op→register mapping is data-driven: a pin op with parameters is a
    /// *write* (targets the port's writable data register); a parameterless op
    /// returning a value is a *read* (its input register).  The bit is the
    /// bound pin index.  This keeps the register addresses as std-lib data and
    /// uses only the op's *shape* — the compiler core has no `gpio` knowledge.
    fn lower_pin_call(
        &mut self,
        pin: &PinRef,
        method: &Ident,
        args: &[Expr],
        span: Span,
        scope: &Scope,
    ) -> Option<SirStmt> {
        let op = self.find_op(&pin.port_type, &method.name).cloned();
        let op = match op {
            Some(o) => o,
            None => {
                self.err(span, format!("device type '{}' has no op '{}'", pin.port_type, method.name));
                return None;
            }
        };

        if op.params.is_empty() {
            // A read op as a statement has no effect; ignore (reads are used as
            // values, handled in `lower_expr`).
            self.err(span, format!("op '{}' returns a value; use it in an expression", method.name));
            return None;
        }

        // A write-shaped pin op takes exactly its argument; reject wrong arity
        // (and avoid indexing `args[0]` blindly).
        if args.len() != op.params.len() {
            self.err(
                span,
                format!(
                    "op '{}' takes {} argument(s), got {}",
                    method.name,
                    op.params.len(),
                    args.len()
                ),
            );
            return None;
        }

        // Write op → store the argument into the output register bit.
        let reg = match self.find_output_reg(&pin.port_type) {
            Some(r) => r,
            None => {
                self.err(span, format!("device type '{}' has no writable data register", pin.port_type));
                return None;
            }
        };
        let value = self.lower_expr(&args[0], scope);
        let place = SirPlace::Reg {
            device: pin.port_device,
            reg_offset: reg.0,
            width: reg.1,
            field_mask: 1u64 << pin.index,
            field_shift: pin.index,
            access: reg.2,
        };
        Some(SirStmt::Assign { target: place, value })
    }

    fn lower_host_io_call(&mut self, method: &Ident, args: &[Expr], scope: &Scope) -> Option<SirStmt> {
        match method.name.as_str() {
            "print" => {
                if args.len() != 1 {
                    self.err(method.span, "host_io.print takes exactly 1 argument");
                    return None;
                }
                if let ExprKind::StringLit(s) = &args[0].kind {
                    return Some(SirStmt::Intrinsic(SirIntrinsic::HostIoPrintStr(s.clone())));
                }
                let arg = self.lower_expr(&args[0], scope);
                Some(SirStmt::Intrinsic(SirIntrinsic::HostIoPrint(arg)))
            }
            "flush" => {
                if !args.is_empty() {
                    self.err(method.span, "host_io.flush takes no arguments");
                    return None;
                }
                Some(SirStmt::Intrinsic(SirIntrinsic::HostIoFlush))
            }
            other => {
                self.err(method.span, format!("unknown host_io op '{}'", other));
                None
            }
        }
    }

    fn lower_expr(&mut self, expr: &Expr, scope: &Scope) -> SirExpr {
        match &expr.kind {
            ExprKind::BoolLit(b) => SirExpr::Bool(*b),
            // Audit A11: unary minus — literal folds to two's complement; a
            // runtime operand lowers to `0 - x` in the arithmetic context.
            ExprKind::Neg(inner) => {
                if let ExprKind::IntLit(n) = inner.kind {
                    // Fold at the arithmetic-context width: consumers store
                    // width-masked raw (the sim's value domain), so -5 in an
                    // s32 context is 0xFFFFFFFB, not 64-bit-extended.
                    let w = self.arith_width.clamp(1, 64) as u32;
                    let raw = (n as i64).wrapping_neg() as u64;
                    let masked = if w >= 64 { raw } else { raw & ((1u64 << w) - 1) };
                    return SirExpr::U64(masked);
                }
                let v = self.lower_expr(inner, scope);
                SirExpr::Arith {
                    op: SirArithOp::Sub,
                    mode: OverflowMode::Trap,
                    width: self.arith_width,
                    signed: true,
                    lhs: Box::new(SirExpr::U64(0)),
                    rhs: Box::new(v),
                }
            }
            // In a float context an integer literal is a float (P6-8); a duration
            // literal is always ns (u64).
            ExprKind::IntLit(n) => match self.arith_float {
                Some(w) => SirExpr::FloatLit { bits: float_bits(*n as f64, w), width: w },
                None => SirExpr::U64(*n),
            },
            ExprKind::DurationLit(n) => SirExpr::U64(*n),
            // A decimal/voltage literal is a float in a float context (P6-8);
            // otherwise it adopts the enclosing fixed-point scale (default Q16.16):
            // raw = round(mantissa * 2^F / 10^scale) (§4.3 P0-3b).
            ExprKind::FixedLit(mantissa, scale) => match self.arith_float {
                Some(w) => {
                    let v = (*mantissa as f64) / 10f64.powi(*scale as i32);
                    SirExpr::FloatLit { bits: float_bits(v, w), width: w }
                }
                None => SirExpr::U64(self.fixed_lit_raw(*mantissa, *scale)),
            },
            ExprKind::StringLit(s) => SirExpr::Bytes(s.as_bytes().to_vec()),
            ExprKind::Ident(ident) => match scope.lookup(&ident.name) {
                Some(Binding::Local(name, _)) | Some(Binding::Cell(name, _)) => SirExpr::Load(name.clone()),
                // Whole-register read inside an op body.
                Some(Binding::Reg(ri)) => {
                    if matches!(ri.access, SirRegAccess::Wo) {
                        self.err(ident.span, format!("cannot read write-only register '{}' (§4.2)", ident.name));
                    }
                    reg_load(ri, full_mask(ri.width), 0, ri.access)
                }
                _ => {
                    // §4.7 (audit B3): a folded `const` reads like the literal
                    // it names — Int respects a float context, Fixed folds at
                    // the enclosing scale.
                    if let Some(def) = self.const_defs.get(&ident.name).copied() {
                        return match def {
                            ConstDef::Int(n) => match self.arith_float {
                                Some(w) => SirExpr::FloatLit { bits: float_bits(n as f64, w), width: w },
                                None => SirExpr::U64(n),
                            },
                            ConstDef::Duration(ns) => SirExpr::U64(ns),
                            ConstDef::Bool(b) => SirExpr::Bool(b),
                            ConstDef::Fixed { mantissa, scale } => {
                                SirExpr::U64(self.fixed_lit_raw(mantissa, scale))
                            }
                        };
                    }
                    self.errors.push(
                        Diag::new(ident.span, format!("undefined variable '{}'", ident.name))
                            .with_help("declare it first: `let x = …` (local), `cell x : u32 = …` (shared), or `const X = …` (top level)"),
                    );
                    SirExpr::Load(ident.name.clone())
                }
            },
            // `REG.field` read inside an op body.
            ExprKind::Field(base, field) => {
                if let ExprKind::Ident(reg) = &base.kind {
                    if let Some(Binding::Reg(ri)) = scope.lookup(&reg.name) {
                        if let Some(&(mask, shift, access)) = ri.fields.get(&field.name) {
                            if matches!(access, SirRegAccess::Wo) {
                                self.err(field.span, format!("cannot read write-only field '{}.{}' (§4.2)", reg.name, field.name));
                            }
                            return reg_load(ri, mask, shift, access);
                        }
                        self.err(field.span, format!("register '{}' has no field '{}'", reg.name, field.name));
                        return SirExpr::U64(0);
                    }
                }
                self.err(expr.span, "field expression not supported as a value here");
                SirExpr::U64(0)
            }
            ExprKind::Not(inner) => SirExpr::Not(Box::new(self.lower_expr(inner, scope))),
            ExprKind::Cast(inner, ty) => {
                let from = self.expr_sirtype(inner, scope);
                let v = self.lower_expr(inner, scope);
                let to = self.resolve_type_expr_checked(ty);
                lower_cast(v, &from, &to)
            }
            ExprKind::BinOp { op, lhs, rhs } => {
                let l = self.lower_expr(lhs, scope);
                let r = self.lower_expr(rhs, scope);
                self.make_binop_typed(*op, l, r, lhs, rhs, scope)
            }
            ExprKind::Assign(_lhs, rhs) => self.lower_expr(rhs, scope),
            ExprKind::CompoundAssign(_, _, rhs) => self.lower_expr(rhs, scope),
            ExprKind::Try(inner) => {
                // Audit D5: `?` is only meaningful on a fallible op call — on
                // anything else it silently passed the value through.
                if !self.is_op_call_expr(inner, scope) {
                    self.err(
                        expr.span,
                        "`?` applies only to a fallible device-op call (§4.4) — this expression cannot fault",
                    );
                }
                self.lower_expr(inner, scope)
            }
            ExprKind::Call { callee, args, named } => {
                // Audit D5: named arguments parsed and were silently DROPPED.
                if let Some((n, v)) = named.first() {
                    let sp = v.span;
                    let _ = n;
                    self.err(sp, "named arguments are not supported in op calls — pass positionally (audit D5)");
                }
                // `now()` — the current time as an `instant` (§4.5).
                if is_now_call(callee) {
                    if !args.is_empty() {
                        self.err(expr.span, "now() takes no arguments");
                    }
                    return SirExpr::Now;
                }
                // A pin *read* op used as a value (`pin.get()`).  Only a
                // read-shaped op (declared, parameterless) lowers to a register
                // read — using the op name and arity, so `led.set(true)` in
                // value position is diagnosed, not silently turned into a read.
                if let ExprKind::Field(dev_expr, method) = &callee.kind {
                    if let Some(root) = expr_root_ident(dev_expr) {
                        if let Some(Binding::Pin(pin)) = scope.lookup(root).cloned() {
                            match self.find_op(&pin.port_type, &method.name).cloned() {
                                None => {
                                    self.err(
                                        expr.span,
                                        format!("device type '{}' has no op '{}'", pin.port_type, method.name),
                                    );
                                    return SirExpr::U64(0);
                                }
                                Some(op) if !op.params.is_empty() || !args.is_empty() => {
                                    self.err(
                                        expr.span,
                                        format!("op '{}' is not a value-returning read op", method.name),
                                    );
                                    return SirExpr::U64(0);
                                }
                                Some(_) => {
                                    if let Some(reg) = self.find_input_reg(&pin.port_type) {
                                        return SirExpr::RegLoad {
                                            device: pin.port_device,
                                            reg_offset: reg.0,
                                            width: reg.1,
                                            field_mask: 1u64 << pin.index,
                                            field_shift: pin.index,
                                            access: reg.2,
                                            // A GPIO input read clears only if the input register is `rc`.
                                            read_clears: matches!(reg.2, SirRegAccess::Rc),
                                        };
                                    }
                                    self.err(
                                        expr.span,
                                        format!("device type '{}' has no readable input register", pin.port_type),
                                    );
                                    return SirExpr::U64(0);
                                }
                            }
                        }
                    }
                }
                self.err(expr.span, "call/field expression not supported as a value here");
                SirExpr::U64(0)
            }
        }
    }

    fn expr_to_place(&mut self, expr: &Expr, scope: &Scope) -> Option<SirPlace> {
        match &expr.kind {
            ExprKind::Ident(ident) => match scope.lookup(&ident.name) {
                Some(Binding::Local(name, _)) | Some(Binding::Cell(name, _)) => {
                    Some(SirPlace::Var(name.clone()))
                }
                // `REG = expr` — a whole-register write inside an op body.
                Some(Binding::Reg(ri)) => {
                    if matches!(ri.access, SirRegAccess::Ro) {
                        self.err(ident.span, format!("cannot write read-only register '{}' (§4.2)", ident.name));
                    }
                    // A whole-register write of an arbitrary value would clobber
                    // the reserved (undeclared) bits (§4.2, P7-6b) — require
                    // per-field writes, whose read-modify-write preserves them.
                    if ri.reserved {
                        self.err(ident.span, format!(
                            "register '{}' has `reserved` bits that must be preserved — write its named fields (a read-modify-write keeps the reserved bits intact) instead of the whole register (§4.2)",
                            ident.name
                        ));
                    }
                    Some(reg_place(ri, full_mask(ri.width), 0, ri.access))
                }
                _ => {
                    self.err(ident.span, format!("'{}' is not assignable", ident.name));
                    None
                }
            },
            // `REG.field = expr` — a register field write.
            ExprKind::Field(base, field) => {
                if let ExprKind::Ident(reg) = &base.kind {
                    if let Some(Binding::Reg(ri)) = scope.lookup(&reg.name) {
                        if let Some(&(mask, shift, access)) = ri.fields.get(&field.name) {
                            if matches!(access, SirRegAccess::Ro) {
                                self.err(field.span, format!("cannot write read-only field '{}.{}' (§4.2)", reg.name, field.name));
                            }
                            // A field write that lowers to a read-modify-write
                            // (rw/rc fields) must not RMW a register whose READ
                            // has a side effect — the implicit read would disturb
                            // it (§4.2/D04, P0-2b).  w1c/wo fields are single
                            // writes (no read), so they are fine.
                            if ri.read_side_effect && matches!(access, SirRegAccess::Rw | SirRegAccess::Rc) {
                                self.err(field.span, format!(
                                    "cannot write field '{}.{}' with a read-modify-write: register '{}' has a read-side-effect (rc/pop_on_read), so the implicit read would disturb it — write the whole register, use a w1c field, or `.raw` (§4.2)",
                                    reg.name, field.name, reg.name
                                ));
                            }
                            return Some(reg_place(ri, mask, shift, access));
                        }
                        self.err(field.span, format!("register '{}' has no field '{}'", reg.name, field.name));
                        return None;
                    }
                }
                self.err(expr.span, "expected an assignable place");
                None
            }
            _ => {
                self.err(expr.span, "expected an assignable place (variable name)");
                None
            }
        }
    }

    // ── Device-type register / op lookups (data-driven, §2) ───────────────────

    fn find_op<'a>(&'a self, ty: &str, name: &str) -> Option<&'a OpDecl> {
        let def = self.device_defs.get(ty)?;
        let ops = def.sections.ops.as_ref()?;
        ops.items.iter().find_map(|it| {
            let OpsItem::Op(o) = it;
            (o.name.name == name).then_some(o)
        })
    }

    /// The port's writable data register: `(offset, width, access)`.
    fn find_output_reg(&self, ty: &str) -> Option<(u64, u8, SirRegAccess)> {
        let def = self.device_defs.get(ty)?;
        let regs = def.sections.regs.as_ref()?;
        regs.regs
            .iter()
            .find(|r| matches!(r.access, RegAccess::Rw | RegAccess::Wo))
            .map(|r| (r.offset, r.width, map_access(r.access)))
    }

    /// The port's direction register: a writable register distinct from the
    /// output *data* register (for nrf_gpio: `DIR`, vs the `OUT` data reg).
    /// Heuristic for the slice — a faithful model would tag the register's role
    /// or drive direction from a device init op; documented as a Phase-1 swap.
    fn find_dir_reg(&self, ty: &str) -> Option<(u64, u8)> {
        let out = self.find_output_reg(ty)?;
        let def = self.device_defs.get(ty)?;
        let regs = def.sections.regs.as_ref()?;
        regs.regs
            .iter()
            .find(|r| matches!(r.access, RegAccess::Rw | RegAccess::Wo) && r.offset != out.0)
            .map(|r| (r.offset, r.width))
    }

    /// The port's readable input register: `(offset, width, access)`.
    fn find_input_reg(&self, ty: &str) -> Option<(u64, u8, SirRegAccess)> {
        let def = self.device_defs.get(ty)?;
        let regs = def.sections.regs.as_ref()?;
        regs.regs
            .iter()
            .find(|r| matches!(r.access, RegAccess::Ro))
            .map(|r| (r.offset, r.width, map_access(r.access)))
    }

    // ── Cell concurrency analysis (§5.5) ──────────────────────────────────────

    /// Build the static reaction↔cell access graph, compute each cell's
    /// priority ceiling, and wrap shared-cell accesses in `SirStmt::Critical`.
    fn analyze_cells(&mut self, reactions: &mut [SirReaction], vars: &[SirVar]) {
        let cell_names: Vec<String> =
            vars.iter().filter(|v| v.is_cell).map(|v| v.name.clone()).collect();
        // (Audit A13: no early return on empty cells — device register files
        // are analyzed as implicit shared resources below regardless.)

        // touched_by[cell] = reactions that read or write it; ceiling = max prio.
        // Audit D4 (M7): ONE walk per reaction body collecting every touched
        // name, intersected with the cell set — the previous per-cell rescans
        // were O(reactions × cells × body).
        let cell_set: std::collections::HashSet<&str> =
            cell_names.iter().map(|s| s.as_str()).collect();
        let mut touched: HashMap<String, Vec<usize>> = HashMap::new();
        let mut ceiling: HashMap<String, u8> = HashMap::new();
        for r in reactions.iter() {
            let mut names = std::collections::HashSet::new();
            collect_touched_names(&r.body, &mut names);
            for name in names {
                if cell_set.contains(name.as_str()) {
                    touched.entry(name.clone()).or_default().push(r.id);
                    let c = ceiling.entry(name).or_insert(0);
                    *c = (*c).max(r.priority);
                }
            }
        }
        // Deterministic ordering (the HashSet iteration above is not).
        for rs in touched.values_mut() {
            rs.sort_unstable();
        }

        // Shared = touched by ≥2 reactions → needs a critical section.
        let shared: HashMap<String, u8> = touched
            .iter()
            .filter(|(_, rs)| rs.len() >= 2)
            .map(|(name, _)| (name.clone(), ceiling[name]))
            .collect();

        // Audit A13: device register files are implicit shared resources.  A
        // read-modify-write field store racing ANY other store to the same
        // file loses updates (two reactions driving different pins of one
        // GPIO `OUT` register — the canonical blink+button shape — could drop
        // a pin write when one preempted the other between load and store; the
        // sim's serialized activations could never show it).  A device whose
        // register file is stored to by ≥ 2 reactions, at least one of them
        // RMW, gets a ceiling; every storing statement is wrapped.
        let mut dev_storers: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut dev_ceiling: HashMap<usize, u8> = HashMap::new();
        let mut dev_any_rmw: HashMap<usize, bool> = HashMap::new();
        let dev_ids: Vec<usize> = self.devices.iter().map(|d| d.id).collect();
        // Audit D4 (M7): one walk per reaction (was per-device rescans).
        let _ = &dev_ids;
        for r in reactions.iter() {
            let mut per_dev: HashMap<usize, (bool, bool)> = HashMap::new();
            collect_reg_stores(&r.body, &mut per_dev);
            let mut devs: Vec<usize> = per_dev.keys().copied().collect();
            devs.sort_unstable(); // deterministic ordering
            for d in devs {
                let (stores, rmw) = per_dev[&d];
                if stores {
                    dev_storers.entry(d).or_default().push(r.id);
                    let c = dev_ceiling.entry(d).or_insert(0);
                    *c = (*c).max(r.priority);
                    *dev_any_rmw.entry(d).or_default() |= rmw;
                }
            }
        }
        let shared_devs: HashMap<usize, u8> = dev_storers
            .iter()
            .filter(|(d, rs)| rs.len() >= 2 && dev_any_rmw.get(d).copied().unwrap_or(false))
            .map(|(d, _)| (*d, dev_ceiling[d]))
            .collect();

        // Wrap each shared-cell access in a priority-ceiling critical section.
        // An explicit `atomic { }` block is already a top-level `Critical` at this
        // point (lowering emits it with a placeholder ceiling); set its ceiling to
        // protect every cell it touches — the max priority among reactions that
        // touch any of them — rather than wrapping it again.
        for r in reactions.iter_mut() {
            let rprio = r.priority;
            let body = std::mem::take(&mut r.body);
            r.body = body
                .into_iter()
                .map(|stmt| match stmt {
                    SirStmt::Critical { body, .. } => {
                        let c_cells = cell_names
                            .iter()
                            .filter(|cell| stmts_touch_cell(&body, cell))
                            .filter_map(|cell| ceiling.get(cell).copied())
                            .max();
                        // Audit A13: an `atomic {}` protecting register stores
                        // takes the register-file ceiling too.
                        let c_devs = dev_ids
                            .iter()
                            .filter(|&&d| stmts_reg_store(&body, d).0)
                            .filter_map(|d| dev_ceiling.get(d).copied())
                            .max();
                        let c = c_cells.max(c_devs).unwrap_or(rprio);
                        SirStmt::Critical { ceiling: c, body }
                    }
                    stmt => {
                        let cell_ceil = shared
                            .iter()
                            .filter(|(cell, _)| stmt_touches_cell(&stmt, cell))
                            .map(|(_, &c)| c)
                            .max();
                        // Audit A13: statements storing to a shared register
                        // file get the same treatment as shared-cell touches.
                        let dev_ceil = shared_devs
                            .iter()
                            .filter(|(&d, _)| stmt_reg_store(&stmt, d).0)
                            .map(|(_, &c)| c)
                            .max();
                        match cell_ceil.max(dev_ceil) {
                            Some(c) => SirStmt::Critical { ceiling: c, body: vec![stmt] },
                            None => stmt,
                        }
                    }
                })
                .collect();
        }

        // Record the analysis (§5.5): single-owner cells proved section-free.
        for cell in &cell_names {
            let by = touched.get(cell).cloned().unwrap_or_default();
            self.cells.push(CellInfo {
                name: cell.clone(),
                ceiling: ceiling.get(cell).copied().unwrap_or(0),
                single_owner: by.len() == 1,
                touched_by: by,
            });
        }
    }

    // ── Sim script ────────────────────────────────────────────────────────────

    fn resolve_sim(&mut self, sim: &SimDef) {
        // Resolve against *this sim's* program's board context, not whichever
        // program happened to be lowered last.
        let ctx = match self.program_ctx.get(&sim.program.name) {
            Some(c) => c.clone(),
            None => {
                self.err(
                    sim.span,
                    format!("sim '{}' targets unknown program '{}'", sim.name.name, sim.program.name),
                );
                return;
            }
        };
        for inj in &sim.injections {
            // The sim references board pin-binding names directly (e.g.
            // `btn_user.falling`), resolved via the program's board context.
            let device_name = match expr_root_ident(&inj.event.device) {
                Some(n) => n.to_string(),
                None => {
                    self.err(inj.span, "injected event device must be a simple identifier");
                    continue;
                }
            };
            let pin = match ctx.pins.get(&device_name).cloned() {
                Some(p) => p,
                None => {
                    self.err(inj.span, format!("unknown pin '{}' in sim injection", device_name));
                    continue;
                }
            };
            if let Some(ev) = self.resolve_pin_event(&pin, &inj.event.event.name, inj.span) {
                self.injections.push(SirInjection { at_ns: inj.at.to_ns(), event: ev });
            }
        }
        for f in &sim.faults {
            self.fault_injections.push(SirFaultInjection { at_ns: f.at.to_ns(), addr: f.addr });
        }
        let declared = self.declared_fault_codes();
        for (code, times) in &sim.bus_faults {
            // Fault injection is keyed to declared codes (§4.4/D14): reject typos.
            if !declared.contains(&code.name) {
                self.err(code.span, format!("injected bus fault code '{}' is not declared by any op's `or fault{{...}}`", code.name));
            }
            for _ in 0..*times {
                self.bus_fault_queue.push(code.name.clone());
            }
        }
        self.bus_hangs += sim.bus_hangs;
        if let Some(d) = sim.run_until {
            self.run_until_ns = Some(d.to_ns());
        }
        // §7.1 (audit E3): `expect <cond> at <t>` — the condition is lowered
        // over the program's CELLS (a sim asserts shared state, not frame
        // locals).
        for (cond, at, span) in &sim.expects {
            let mut scope = Scope::new();
            for (name, ty) in &ctx.cells {
                scope.insert(name.as_str(), Binding::Cell(name.clone(), ty.clone()));
            }
            let lowered = self.lower_expr(cond, &scope);
            self.expectations.push(SirExpect {
                at_ns: at.to_ns(),
                cond: lowered,
                span_start: span.start,
                span_end: span.end,
            });
        }
    }
}

// ─── Public entry point ───────────────────────────────────────────────────────

pub fn resolve(module: &Module) -> Result<SirModule, Vec<ResolveError>> {
    Resolver::new().resolve_module(module)
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::lex;
    use crate::parser::parse;

    /// A self-contained gpio device + board prelude reused by the tests.
    const PRELUDE: &str = r#"
device gpio {
    regs {
        IDR : reg32 at 0x10 access ro {}
        ODR : reg32 at 0x14 access rw {}
    }
    needs { clock : clock_source }
    ops {
        op set(level: bool) -> () {}
        op get() -> bool {}
    }
    emits falling : event
}

board demo_board {
    soc demo_soc {
        clocks { sysclk : clock_source = 8MHz }
    }
    gpio_a : gpio at 0x4002_0000 { needs { clock = soc.sysclk } }
    gpio_c : gpio at 0x4002_0800 { needs { clock = soc.sysclk } }
    led_user : gpio.pin = gpio_a.pin(5)  as output
    btn_user : gpio.pin = gpio_c.pin(13) as input pulling up
}
"#;

    fn resolve_src(src: &str) -> Result<SirModule, Vec<ResolveError>> {
        let tokens = lex(src).expect("lex failed");
        let ast = parse(tokens).expect("parse failed");
        resolve(&ast)
    }

    fn count_criticals(stmts: &[SirStmt]) -> usize {
        stmts
            .iter()
            .map(|s| match s {
                SirStmt::Critical { body, .. } => 1 + count_criticals(body),
                SirStmt::If { then, .. } => count_criticals(then),
                _ => 0,
            })
            .sum()
    }

    #[test]
    fn blink_button_resolves_with_shared_cell() {
        let src = format!(
            "{PRELUDE}
program blink {{
    use board demo_board as dev
    let led = dev.led_user
    let button = dev.btn_user
    cell lit : bool = false
    every 500ms {{ lit = not lit  led.set(lit) }}
    on button.falling {{ lit = not lit  led.set(lit) }}
}}
sim blink_demo for blink {{
    inject btn_user.falling at 1200ms
    run until 3000ms
}}
"
        );
        let sir = resolve_src(&src).expect("resolve failed");

        // Two reactions: every (id 0) + on button.falling (id 1).
        assert_eq!(sir.reactions.len(), 2);
        assert!(matches!(sir.reactions[0].trigger, SirTrigger::EveryNs(500_000_000)));
        assert!(matches!(sir.reactions[1].trigger, SirTrigger::Event(_)));
        assert_eq!(sir.reactions[0].priority, 1);
        assert_eq!(sir.reactions[1].priority, 2);

        // `lit` is shared (touched by both), ceiling = button priority (2),
        // not a single owner (§5.5).
        let lit = sir.cells.iter().find(|c| c.name == "lit").expect("lit cell");
        assert_eq!(lit.ceiling, 2);
        assert!(!lit.single_owner);
        assert_eq!(lit.touched_by.len(), 2);

        // Both statements in each reaction touch `lit` → both wrapped in a
        // critical section.  (`lit = not lit` writes; `led.set(lit)` reads.)
        assert_eq!(count_criticals(&sir.reactions[0].body), 2);
        assert_eq!(count_criticals(&sir.reactions[1].body), 2);

        // The injection resolved to the same event the `on` reaction binds.
        assert_eq!(sir.injections.len(), 1);
        if let SirTrigger::Event(ev) = sir.reactions[1].trigger {
            assert_eq!(sir.injections[0].event, ev);
        }
        assert_eq!(sir.run_until_ns, Some(3_000_000_000));

        // The LED write lowered to a register access on the ODR (rw) register
        // at offset 0x14, bit 5 — a target-neutral MMIO node (§6.5).
        assert!(find_reg_write(&sir.reactions[0].body, 0x14, 5));
    }

    fn find_reg_write(stmts: &[SirStmt], offset: u64, bit: u8) -> bool {
        stmts.iter().any(|s| match s {
            SirStmt::Assign { target: SirPlace::Reg { reg_offset, field_shift, .. }, .. } => {
                *reg_offset == offset && *field_shift == bit
            }
            SirStmt::Critical { body, .. } => find_reg_write(body, offset, bit),
            _ => false,
        })
    }

    #[test]
    fn single_owner_cell_needs_no_critical_section() {
        let src = format!(
            "{PRELUDE}
program blink {{
    use board demo_board as dev
    let led = dev.led_user
    cell lit : bool = false
    every 500ms {{ lit = not lit  led.set(lit) }}
}}
"
        );
        let sir = resolve_src(&src).expect("resolve failed");
        let lit = sir.cells.iter().find(|c| c.name == "lit").expect("lit cell");
        assert!(lit.single_owner);
        assert_eq!(lit.touched_by.len(), 1);
        // No critical section is inserted for a proven single-owner cell.
        assert_eq!(count_criticals(&sir.reactions[0].body), 0);
    }

    #[test]
    fn duplicate_pad_is_a_compile_error() {
        // Two pin bindings claiming the same physical pad gpio_a.pin(5).
        let src = r#"
device gpio {
    regs { ODR : reg32 at 0x14 access rw {} }
    ops { op set(level: bool) -> () {} }
    emits falling : event
}
board demo_board {
    gpio_a : gpio at 0x4002_0000 {}
    led_user : gpio.pin = gpio_a.pin(5) as output
    other    : gpio.pin = gpio_a.pin(5) as output
}
program p {
    use board demo_board as dev
    let led = dev.led_user
}
"#;
        let errs = resolve_src(src).expect_err("expected a duplicate-pad error");
        assert!(
            errs.iter().any(|e| e.msg.contains("already owned")),
            "expected a duplicate-pad diagnostic, got: {:?}",
            errs.iter().map(|e| &e.msg).collect::<Vec<_>>()
        );
    }

    #[test]
    fn pin_write_with_wrong_arity_is_a_compile_error() {
        let src = format!(
            "{PRELUDE}
program p {{
    use board demo_board as dev
    let led = dev.led_user
    every 500ms {{ led.set() }}
}}
"
        );
        let errs = resolve_src(&src).expect_err("expected arity error");
        assert!(
            errs.iter().any(|e| e.msg.contains("op 'set' takes 1 argument(s), got 0")),
            "got: {:?}",
            errs.iter().map(|e| &e.msg).collect::<Vec<_>>()
        );
    }

    #[test]
    fn pin_write_used_as_a_value_is_a_compile_error() {
        // `led.set(true)` in value position must be diagnosed, not silently
        // lowered to an input-register read.
        let src = format!(
            "{PRELUDE}
program p {{
    use board demo_board as dev
    let led = dev.led_user
    every 500ms {{ let x = led.set(true) }}
}}
"
        );
        let errs = resolve_src(&src).expect_err("expected value-position error");
        assert!(
            errs.iter().any(|e| e.msg.contains("not a value-returning read op")),
            "got: {:?}",
            errs.iter().map(|e| &e.msg).collect::<Vec<_>>()
        );
    }

    #[test]
    fn unknown_event_is_a_compile_error() {
        let src = format!(
            "{PRELUDE}
program p {{
    use board demo_board as dev
    let button = dev.btn_user
    on button.rising {{ }}
}}
"
        );
        let errs = resolve_src(&src).expect_err("expected unknown-event error");
        assert!(errs.iter().any(|e| e.msg.contains("does not emit event 'rising'")));
    }

    /// §3.2/§4.1 — a `where` constraint on a config field is enforced at
    /// instantiation, not merely parsed and ignored.
    #[test]
    fn config_where_constraint_is_enforced() {
        let board = |speed: &str| {
            format!(
                r#"
device throttle {{
    regs {{ CR : reg32 at 0x00 access rw {{}} }}
    config {{ speed : u32 where speed <= 400_000 = 100_000 }}
    needs {{ clock : clock_source }}
}}
board b {{
    soc s {{ clocks {{ sysclk : clock_source = 8MHz }} }}
    t : throttle at 0x4000_0000 {{ config {{ speed = {speed} }} needs {{ clock = soc.sysclk }} }}
}}
program p {{ use board b as dev  on sys.start {{ }} }}
"#
            )
        };
        // Within the bound (boundary value): resolves cleanly.
        assert!(resolve_src(&board("400_000")).is_ok(), "in-range config should resolve");
        // Over the bound: a compile error naming the field and its constraint.
        let errs = resolve_src(&board("500_000")).expect_err("expected where-constraint violation");
        assert!(
            errs.iter().any(|e| e.msg.contains("where") && e.msg.contains("speed")),
            "expected a `where`-constraint violation on `speed`, got: {:?}",
            errs
        );
    }
}

