//! Stage-A on-metal backend: hermetic checks on the generated freestanding C,
//! the linker script, and the RAM-budget gate (no arm-none-eabi-gcc / Renode
//! needed — the end-to-end metal gates live in `harness/` and are documented in
//! the scope).

use silicac::backend::{c, Target};
use silicac::sir::SirModule;
use silicac::{lexer, parser, resolver};

const BOOT: &str = r#"
board nrf52840_dk {
  soc nrf52840 {
    memory {
      flash : region at 0x0 size 1024K
      ram   : region at 0x2000_0000 size 256K
    }
  }
}
program boot_test {
  use board nrf52840_dk as dev
  cell value : u32 = 7
  on sys.start { value = 42 }
}
"#;

fn compile(src: &str) -> SirModule {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = lexer::lex(src).expect("lex");
    let mut ast = parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    resolver::resolve(&ast)
        .unwrap_or_else(|e| panic!("resolve: {:?}", e.iter().map(|d| &d.msg).collect::<Vec<_>>()))
}

#[test]
fn linker_script_comes_from_board_memory() {
    let sir = compile(BOOT);
    let ld = c::emit_linker_script(&sir).expect("linker script");
    assert!(ld.contains("ORIGIN = 0x00000000, LENGTH = 1048576"), "flash region:\n{ld}");
    assert!(ld.contains("ORIGIN = 0x20000000, LENGTH = 262144"), "ram region:\n{ld}");
    assert!(ld.contains("ENTRY(Reset_Handler)"));
    assert!(ld.contains("_estack = ORIGIN(RAM) + LENGTH(RAM);"));
    assert!(ld.contains("_sidata = LOADADDR(.data);"));
}

#[test]
fn metal_c_is_freestanding_with_vectors_and_startup() {
    let sir = compile(BOOT);
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);

    // Generated startup pieces (§6.4).
    assert!(src.contains("section(\".vectors\")"), "vector table section");
    assert!(src.contains("void Reset_Handler(void)"));
    assert!(src.contains("&_sidata") && src.contains("&_edata"), ".data copy loop");
    assert!(src.contains("&_sbss") && src.contains("&_ebss"), ".bss zero loop");
    assert!(src.contains("__reaction_0();"), "sys.start dispatched from reset");
    assert!(src.contains("wfi"), "idle loop");
    assert!(src.contains("static volatile uint32_t value"), "cell is volatile on metal");

    // Freestanding: no libc / host runtime (§6.2).
    for forbidden in ["stdio.h", "stdlib.h", "nanosleep", "fwrite", "int main"] {
        assert!(!src.contains(forbidden), "metal C must not contain `{forbidden}`");
    }
}

#[test]
fn ram_budget_within_region() {
    let sir = compile(BOOT);
    let b = c::ram_budget(&sir).expect("budget");
    assert_eq!(b.statics, 4); // one u32 cell
    // The stack reserve is now the computed worst-case (§5.3), not a flat stub.
    assert_eq!(b.stack_reserve, c::worst_case_stack(&sir));
    assert!(b.stack_reserve >= 512, "at least the base context");
    assert_eq!(b.ram_size, 262144);
    assert!(b.used() < b.ram_size);
}

#[test]
fn emits_the_layer3_site_map_table() {
    // P7-4a: metal codegen emits a PC→(handler, when-state) site table — one
    // entry per reaction handler, carrying its `__reaction_<id>` symbol, id, and
    // (as a host-rendered comment) the device typestate it runs under.  A boot
    // `become` publishes `t = ready`, which the later `every` handler inherits.
    let src = r#"
device thermostat {
  regs {
    CTRL : reg32 at 0x00 access rw { enable: bit[0] }
    TEMP : reg32 at 0x04 access ro {}
  }
  states { idle, ready }
  ops {
    op power_on() -> () { CTRL.enable = 1  become ready }
    op read() when ready -> u32 { return TEMP }
  }
}
board dk {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  t : thermostat at 0x5000_0000
}
program app {
  use board dk as b
  let dev = b.t
  cell n : u32 = 0
  on sys.start { dev.power_on() }
  every 100ms { let v = dev.read()  n = v }
}
"#;
    let sir = compile(src);
    let out = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);

    assert!(out.contains("Layer-3 site map: PC -> (handler, when-state)"), "no site-map banner:\n{out}");
    assert!(out.contains("#define __SITE_COUNT 2U"), "expected 2 site entries:\n{out}");
    assert!(
        out.contains("static void (* const __site_fn[__SITE_COUNT])(void) = { __reaction_0, __reaction_1 };"),
        "site fn table missing handler entry pointers:\n{out}"
    );
    assert!(out.contains("static const uint32_t __site_rid[__SITE_COUNT] = { 0U, 1U };"), "site rid table missing:\n{out}");
    // sys.start establishes `t = ready` (via `power_on`), and the later `every`
    // handler inherits that boot-published state — both run under `t=ready`.
    assert!(
        out.contains("/* site[0] = __reaction_0 [sys.start] when { t=ready } */"),
        "sys.start site must carry the state it establishes:\n{out}"
    );
    assert!(
        out.contains("/* site[1] = __reaction_1 [every 100000000ns] when { t=ready } */"),
        "every-handler site must carry the inherited typestate t=ready:\n{out}"
    );
}

#[test]
fn hardfault_decoder_consumes_the_site_table() {
    // P7-4b: the HardFault decoder attributes the faulting PC to a handler site.
    // A naked trampoline recovers the exception-frame pointer (MSP/PSP per
    // EXC_RETURN bit 2) and tail-branches to `__hardfault_decode`, which reads the
    // stacked PC (frame[6]) and scans the site table for the nearest-below entry.
    let src = r#"
board dk {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
}
program app {
  use board dk as b
  cell n : u32 = 0
  every 100ms { n = n + 1 }
}
"#;
    let sir = compile(src);
    let out = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);

    // Naked trampoline recovering the frame + branching to the decoder.
    assert!(out.contains("__attribute__((naked)) void HardFault_Handler(void)"), "no naked trampoline:\n{out}");
    assert!(out.contains("mrseq r0, msp") && out.contains("mrsne r0, psp"), "trampoline must select MSP/PSP:\n{out}");
    assert!(out.contains("b __hardfault_decode"), "trampoline must branch to the decoder:\n{out}");
    // The decoder reads the stacked PC and records it.
    assert!(out.contains("void __hardfault_decode(uint32_t *__frame)"), "no decoder fn:\n{out}");
    assert!(out.contains("__frame[6]"), "decoder must read the stacked PC:\n{out}");
    assert!(out.contains("volatile uint32_t __fault_pc"), "no __fault_pc record:\n{out}");
    assert!(out.contains("volatile uint32_t __fault_site"), "no __fault_site record:\n{out}");
    // Nearest-below scan over the site table (consumes both tables).
    assert!(out.contains("__i < __SITE_COUNT"), "no site scan:\n{out}");
    assert!(
        out.contains("__fa <= __pc && __fa >= __best") && out.contains("__site = __site_rid[__i]"),
        "decoder must attribute PC to the owning site via nearest-below:\n{out}"
    );
}

#[test]
fn fpu_soc_reserves_the_larger_exception_frame() {
    // P7-2 / Finding B: hardware float is real (P6-8), so on an FPU-bearing SoC a
    // preempting reaction can lazily stack a 104 B FP exception frame, not the
    // 64 B basic frame.  The worst-case stack must reserve the extra 40 B/level or
    // it under-counts.  Same program, same reaction (one priority level) — only
    // the `fpu` soc line differs — so the reserve grows by exactly 40 B.
    let prog = |fpu: &str| {
        format!(
            r#"
board dk {{
  soc s {{
    memory {{ flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }}
    {fpu}
  }}
}}
program p {{
  use board dk as dev
  cell v : u32 = 0
  every 100ms {{ v = v + 1 }}
}}
"#
        )
    };
    let no_fpu = compile(&prog(""));
    let with_fpu = compile(&prog("fpu"));
    assert!(!no_fpu.fpu && with_fpu.fpu, "the fpu flag must track the soc declaration");
    let delta = c::worst_case_stack(&with_fpu) - c::worst_case_stack(&no_fpu);
    assert_eq!(delta, 40, "FPU must reserve 104-64 = 40 B more per reaction level");
}

#[test]
fn ram_budget_exceeded_is_an_error() {
    // A RAM region too small to hold even the reserved stack.
    let src = r#"
board tiny {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 16 } }
}
program p {
  use board tiny as dev
  cell a : u64 = 0
  on sys.start { a = 1 }
}
"#;
    let sir = compile(src);
    let err = c::ram_budget(&sir).expect_err("expected budget overflow");
    assert!(err.contains("RAM budget exceeded"), "got: {err}");
}

const GPIO: &str = r#"
board b {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } }
  gpio0 : nrf_gpio at 0x5000_0000
  led : nrf_gpio.pin = gpio0.pin(13) as output
}
program p {
  use board b as dev
  let led = dev.led
  on sys.start { led.set(true) }
}
"#;

#[test]
fn reg_access_lowers_to_ordered_mmio_with_barriers() {
    // Validation gate #3 (§4.2/§6.2): register access is a volatile masked
    // store bracketed by barriers, and output-pin direction is configured at
    // startup.
    let sir = compile(GPIO);
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);

    assert!(src.contains("#define __DMB()"), "barrier macro defined");
    // OUT register of gpio0 @ 0x5000_0000 + 0x504.
    assert!(src.contains("0x50000504UL"), "MMIO store to OUT:\n{src}");
    assert!(src.contains("volatile uint32_t *__p"), "volatile pointer access");
    assert!(src.contains("__DMB();"), "ordering barrier around the store");
    // Direction config writes DIR @ +0x514.
    assert!(src.contains("configure output pin directions"));
    assert!(src.contains("0x50000514UL"), "DIR config write:\n{src}");
}

const BLINK: &str = r#"
board b {
  soc s {
    memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }
    clocks { sysclk : clock_source = 64MHz }
  }
  gpio0 : nrf_gpio at 0x5000_0000
  led : nrf_gpio.pin = gpio0.pin(13) as output
}
program p {
  use board b as dev
  let led = dev.led
  cell lit : bool = false
  every 500ms { lit = not lit  led.set(lit) }
}
"#;

#[test]
fn every_lowers_to_timer_plan() {
    // §4.5 P1-4: `every` runs on TIMER1 at 1 MHz — 500 ms = 500_000 ticks
    // (exact, no 1 ms grid), one compare channel per reaction.
    let sir = compile(BLINK);
    let plan = c::timer_plan(&sir).expect("plan ok").expect("has periodic reactions");
    assert_eq!(plan.channels.len(), 1);
    assert_eq!(plan.channels[0].1, 500_000); // 500 ms / 1 µs tick
}

#[test]
fn every_emits_timer_handler_and_config() {
    // BLINK has no now()/deadline, so SysTick is OFF; `every` is on TIMER1.
    let sir = compile(BLINK);
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(src.contains("void TIMER1_IRQHandler(void)"), "TIMER1 handler:\n{src}");
    assert!(src.contains("25 TIMER1 (every)"), "TIMER1 in the vector table (IRQ9 → idx 25)");
    assert!(src.contains("(void *)&TIMER1_IRQHandler"), "vector entry");
    assert!(src.contains("= 500000UL; /* CC[0] = period"), "compare value = 500_000 ticks");
    assert!(src.contains(&format!("0x{:08x}UL = 1UL; /* TASKS_START", 0x4000_9000u64)), "TIMER1 started");
    assert!(src.contains("0xE000E100UL = 0x200UL"), "NVIC ISER0 enables IRQ9 (bit 9 = 0x200)");
    // No tick: BLINK uses neither now() nor a deadline (and SysTick is retired).
    assert!(!src.contains("void SysTick_Handler(void)"), "SysTick is retired (P6-6)");
    assert!(!src.contains("void TIMER2_IRQHandler(void)"), "no system tick needed for BLINK");
    assert!(src.contains("cpsie i"), "interrupts enabled");
}

#[test]
fn now_lowers_to_timer2_capture_and_retires_systick() {
    // P6-6: `now()` reads the live 1 µs TIMER2 counter via CAPTURE (not a SysTick
    // 1 ms accumulator); the 1 ms TIMER2 COMPARE tick maintains the wrap high word;
    // SysTick is fully retired (no handler, no SCS programming, no vector slot).
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&compile(
        r#"
        board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
        program p { use board b as dev   cell stamp : instant = 0   every 100ms { stamp = now() } }
        "#,
    ));
    // TIMER2 system tick handler + programming (1 ms COMPARE, IRQ10 → vector 26).
    assert!(src.contains("void TIMER2_IRQHandler(void)"), "no TIMER2 tick handler:\n{src}");
    assert!(src.contains("/* CC[0] = 1ms tick */"), "TIMER2 1ms compare not programmed:\n{src}");
    assert!(src.contains(&format!("0x{:08x}UL = 1UL; /* TASKS_START", 0x4000_a000u64)), "TIMER2 not started:\n{src}");
    assert!(src.contains("26 TIMER2 (system tick)"), "TIMER2 not in the vector table (IRQ10 → idx 26):\n{src}");
    // now() captures the live counter (TASKS_CAPTURE[1] → CC[1]) and scales µs→ns.
    assert!(src.contains("TASKS_CAPTURE[1]") && src.contains("CC[1] (live us)"), "now() must capture the live counter:\n{src}");
    assert!(src.contains("* UINT64_C(1000); /* us -> ns */"), "now() must scale us→ns:\n{src}");
    // SysTick is gone: no handler, no SCS RVR/CSR programming, no live vector slot.
    assert!(!src.contains("void SysTick_Handler(void)"), "SysTick handler must be retired:\n{src}");
    assert!(!src.contains("/* SYST_RVR */"), "SysTick SCS programming must be gone:\n{src}");
    assert!(!src.contains("__uptime_ns"), "the SysTick uptime accumulator must be gone:\n{src}");
    assert!(src.contains("15 SysTick (retired, P6-6)"), "slot 15 must be the default handler:\n{src}");
}

#[test]
fn sub_microsecond_period_is_an_error() {
    // 500 ns is not a whole 1 µs TIMER tick (exact-or-error).  Note 1500us — once
    // an error on the 1 ms grid — is now VALID.
    let src = r#"
board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
program p { use board b as dev  every 500ns { } }
"#;
    let sir = compile(src);
    let err = c::timer_plan(&sir).expect_err("expected timing error");
    assert!(err.contains("whole"), "got: {err}");
}

#[test]
fn sub_millisecond_period_is_now_valid() {
    // 1500 µs was rejected by the old 1 ms SysTick grid; TIMER1 handles it.
    let src = r#"
board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
program p { use board b as dev  every 1500us { } }
"#;
    let plan = c::timer_plan(&compile(src)).expect("ok").expect("periodic");
    assert_eq!(plan.channels[0].1, 1_500); // 1500 µs at 1 µs/tick
}

#[test]
fn period_exceeding_the_32_bit_counter_is_an_error() {
    // 5000 s = 5e9 ticks at 1 MHz > 2^32-1.
    let src = r#"
board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
program p { use board b as dev  every 5000s { } }
"#;
    let err = c::timer_plan(&compile(src)).expect_err("expected overflow");
    assert!(err.contains("32-bit"), "got: {err}");
}

const BLINK_BTN: &str = r#"
board b {
  soc s {
    memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }
    clocks { sysclk : clock_source = 64MHz }
  }
  gpio0 : nrf_gpio at 0x5000_0000
  led_user : nrf_gpio.pin = gpio0.pin(13) as output
  btn_user : nrf_gpio.pin = gpio0.pin(11) as input pulling up
}
program p {
  use board b as dev
  let led = dev.led_user
  let button = dev.btn_user
  cell lit : bool = false
  every 500ms { lit = not lit  led.set(lit) }
  on button.falling { lit = not lit  led.set(lit) }
}
"#;

#[test]
fn on_event_emits_gpiote_handler_and_nvic_config() {
    let sir = compile(BLINK_BTN);
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);

    // GPIOTE IRQ handler + vector entry (#22 = 16 + GPIOTE IRQ 6).
    assert!(src.contains("void GPIOTE_IRQHandler(void)"));
    assert!(src.contains("22 GPIOTE"));
    assert!(src.contains("(void *)&GPIOTE_IRQHandler"));
    // GPIOTE channel config: event mode, pin 11, HiToLo polarity (0x20b01).
    assert!(src.contains("0x20b01UL"), "GPIOTE CONFIG:\n{src}");
    // NVIC enable of IRQ 6 (bit 6 = 0x40) + input pull-up (PIN_CNF).
    assert!(src.contains("0xE000E100UL = 0x40UL"), "NVIC ISER0");
    assert!(src.contains("PIN_CNF"), "input pull config");
}

#[test]
fn mmio_store_has_a_single_trailing_dmb() {
    // §4.2/P1-1: Device-memory accesses are architecturally ordered, so a store
    // emits ONE trailing __DMB() (the ordering point) — not the old before+after
    // pair.
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&compile(GPIO));
    let i = src.find("0x50000504UL").expect("OUT store"); // gpio0 OUT @ +0x504
    let block = &src[i..i + src[i..].find('}').expect("store block end")];
    assert_eq!(block.matches("__DMB();").count(), 1, "exactly one DMB per store:\n{block}");
}

#[test]
fn barriers_are_arm_conformant() {
    // §4.2/§5.5/P1-1: ISB after raising BASEPRI; DSB after clearing the GPIOTE
    // event before the handler returns; both barrier macros defined.
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&compile(BLINK_BTN));

    assert!(src.contains("#define __ISB()"), "ISB macro defined:\n{src}");
    // The priority-ceiling raise is followed by an ISB (not a DMB).
    let raise = src.find("__set_BASEPRI_MAX(0x20U)").expect("BASEPRI raise");
    let isb = src[raise..].find("__ISB();").expect("ISB after raise");
    let dmb = src[raise..].find("__DMB();").unwrap_or(usize::MAX);
    assert!(isb < dmb, "ISB must immediately follow the BASEPRI raise:\n{}", &src[raise..raise + 120]);
    // The GPIOTE handler clears its event and then DSBs before returning.
    let after = &src[src.find("void GPIOTE_IRQHandler(void)").expect("GPIOTE handler")..];
    let clr = after.find("clear EVENTS_IN").expect("event clear");
    assert!(after[clr..].contains("__DSB();"), "DSB after the event clear:\n{}", &after[..400]);
}

#[test]
fn shared_cell_critical_lowers_to_basepri_ceiling() {
    // `lit` is shared by the timer and the button (different priorities), so the
    // critical section masks to the ceiling via BASEPRI (§5.5).
    let sir = compile(BLINK_BTN);
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);

    assert!(src.contains("#define __set_BASEPRI"));
    assert!(src.contains("__bp_saved_0 = __get_BASEPRI()"), "save BASEPRI");
    assert!(src.contains("__set_BASEPRI_MAX(0x20U)"), "raise to ceiling (button prio; conditional, audit A14)");
    assert!(src.contains("__set_BASEPRI(__bp_saved_0)"), "restore BASEPRI");
    // Distinct interrupt priorities so the ceiling is meaningful: GPIOTE (button)
    // more urgent (0x20) than TIMER1 (the `every` timer, 0x40).
    assert!(src.contains("0x20U; /* NVIC IPR IRQ6 (GPIOTE): most urgent contender (audit A14) */"));
    assert!(src.contains("0x40U; /* NVIC IPR IRQ9 (TIMER1) priority */"));
}

#[test]
fn metal_emits_layer3_fault_decoder() {
    // The metal target emits the address-ownership table + a HardFault handler
    // that reads BFAR and records the decoded owner (§5.4).
    let sir = compile(BLINK_BTN);
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);

    assert!(src.contains("void HardFault_Handler(void)"));
    assert!(src.contains("3  HardFault") && src.contains("(void *)&HardFault_Handler"), "vector entry");
    assert!(src.contains("__owner_start") && src.contains("__owner_end"), "ownership table");
    assert!(src.contains("0xE000ED38UL"), "reads SCB BFAR");
    assert!(src.contains("__fault_addr") && src.contains("__fault_owner"), "fault record");
    // gpio0's MMIO region is in the table (base 0x5000_0000).
    assert!(src.contains("0x50000000U"), "device region in ownership map");
}

#[test]
fn mmio_access_width_follows_register_width() {
    // An 8-bit register must lower to a `volatile uint8_t *` access, not uint32_t
    // (wrong size / misaligned MMIO otherwise).
    let src = r#"
device tiny {
  regs { CTRL : reg8 at 0x0 access rw {} }
  ops { op set(level: bool) -> () {} }
}
board b {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } }
  t0 : tiny at 0x4000_0000
  led : tiny.pin = t0.pin(2) as output
}
program p {
  use board b as dev
  let led = dev.led
  on sys.start { led.set(true) }
}
"#;
    let sir = compile(src);
    let out = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(out.contains("volatile uint8_t *__p"), "8-bit MMIO access:\n{out}");
    assert!(!out.contains("volatile uint32_t *__p = (volatile uint32_t *)0x40000000UL"),
        "must not use a 32-bit access for an 8-bit register");
}

#[test]
fn reg_load_lowers_to_volatile_masked_read() {
    // A register *read* (`button.get()` on an input pin) lowers to a volatile
    // MMIO load masked/shifted to the field — the read counterpart of the store
    // lowering, matching the simulator's `(reg & mask) >> shift` exactly. No
    // read-modify-write and no `0U` stub.
    let src = r#"
board b {
  soc s {
    memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }
    clocks { sysclk : clock_source = 64MHz }
  }
  gpio0 : nrf_gpio at 0x5000_0000
  btn : nrf_gpio.pin = gpio0.pin(11) as input pulling up
}
program p {
  use board b as dev
  let button = dev.btn
  cell state : bool = false
  every 500ms { state = button.get() }
}
"#;
    let sir = compile(src);
    let out = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    // IN register of gpio0 @ 0x5000_0000 + 0x510, pin 11 → mask 0x800, shift 11.
    assert!(out.contains("*(volatile uint32_t *)0x50000510UL"), "volatile MMIO read of IN:\n{out}");
    assert!(out.contains("& 0x800UL"), "field mask for pin 11:\n{out}");
    assert!(out.contains(">> 11"), "field shift for pin 11:\n{out}");
    // The metal stub must be gone.
    assert!(!out.contains("TODO(metal): MMIO load"), "RegLoad stub must be lowered:\n{out}");
}

const SENSOR: &str = r#"
board b {
  soc s {
    memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }
    clocks { sysclk : clock_source = 64MHz }
  }
  i2c0 : i2c_controller at 0x4000_3000 { needs { clock = soc.sysclk } }
  env  : bme280 { needs { bus = i2c0 } }
}
program app {
  use board b as bd
  let sensor = bd.env
  cell samples : u32 = 0
  every 1000ms on fault retry(max = 3) {
    let t = sensor.read_temp()?
    samples += 1
  }
}
"#;

#[test]
fn bus_xfer_lowers_to_irq_driven_segment_state_machine() {
    // A composed-device read (`sensor.read_temp()` → `i2c read_reg`) lowers to an
    // IRQ-driven segment state machine (§5.2): a static frame, a dispatcher that
    // kicks the transaction over the controller's *declared* registers
    // (CR/SR/SA/RA/DR, base 0x4000_3000) and suspends, and a bus IRQ that resumes
    // it.  No busy-wait — the scheduler runs other work while it is in flight.
    let sir = compile(SENSOR);
    let out = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    // A static frame holds the dispatcher state across the suspension.
    assert!(out.contains("static volatile struct {") && out.contains("} __rf_0 = {0};"), "frame struct:\n{out}");
    assert!(out.contains("static void __react_0_run(void)") && out.contains("switch (__rf_0.__state)"), "segment dispatcher:\n{out}");
    // Segment 0 kicks over the controller's declared register offsets…
    assert!(out.contains("0x40003008UL = (uint32_t)(118ULL); /* SA */"), "slave addr 0x76 to SA:\n{out}");
    assert!(out.contains("0x4000300cUL = (uint32_t)(250ULL); /* RA */"), "reg 0xFA to RA:\n{out}");
    assert!(out.contains("0x40003000UL = (__I2C_CR_START | __I2C_CR_DIR_RD)"), "CR kick (read):\n{out}");
    // …arms the completion IRQ, records the owner, and suspends.
    assert!(out.contains("__bus_owner = (int32_t)0;"), "records bus owner:\n{out}");
    assert!(out.contains("__bus_irq_enable();"), "arms completion IRQ:\n{out}");
    assert!(out.contains("__rf_0.__state = 1U;") && out.contains("return; /* suspend on the bus"), "suspend after kick:\n{out}");
    // The resumed segment reads the result; success requires `done` AND no error.
    assert!(out.contains("0x40003004UL; /* SR */"), "read SR on resume:\n{out}");
    assert!(out.contains("0x40003010UL; /* DR (read result) */"), "read DR on done:\n{out}");
    assert!(out.contains("(__sr & __I2C_SR_DONE) && !(__sr & __I2C_SR_ERR)"), "done-without-error success:\n{out}");
    assert!(out.contains("__DMB();"), "ordering barriers around the kick:\n{out}");
    // The trigger entry coalesces a re-fire while still in flight (§5.1).
    assert!(out.contains("if (__rf_0.__state != 0U) return; /* coalesce"), "coalesce guard:\n{out}");
    // The bus completion IRQ resumes the owner's dispatcher, and is vectored.
    assert!(out.contains("void __BUS_IRQHandler(void)") && out.contains("case 0: __react_0_run();"), "bus IRQ resumes owner:\n{out}");
    assert!(out.contains("__BUS_IRQHandler,") && out.contains("bus completion"), "bus IRQ vectored:\n{out}");
    // The old bounded busy-wait is gone.
    assert!(!out.contains("__I2C_POLL_BOUND") && !out.contains("__spins"), "busy-wait must be gone:\n{out}");
}

#[test]
fn propagated_bus_fault_lowers_to_the_reaction_disposition() {
    // On a propagated fault at the resumed segment, `retry(max = 3)` re-runs from
    // segment 0 (re-kicking the transaction) until the bounded retry count is
    // exhausted, then escalates — mirroring the simulator's `dispose`, but across
    // the IRQ-driven suspension rather than a busy loop.
    let sir = compile(SENSOR);
    let out = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    // The fault is detected in the resumed segment, guarded on the frame flag.
    assert!(out.contains("if (__rf_0.__faulted) {"), "fault guard on the frame flag:\n{out}");
    // Retry re-runs from segment 0 without resetting the retry counter.
    // Audit A16: the retry path zeroes the frame temps (fresh locals, sim
    // parity) before re-running segment 0.
    assert!(out.contains("if (__rf_0.__retry < 3U) { __rf_0.__retry++; __rf_0.__faulted = 0U; "), "bounded retry re-kicks:\n{out}");
    let retry_line = out.lines().find(|l| l.contains("__rf_0.__retry < 3U")).expect("retry line");
    assert!(retry_line.contains("goto __seg_0_0; } /* audit A16: fresh locals */"), "retry ends in the seg-0 goto:\n{retry_line}");
    assert!(out.contains("__enter_safe_state(6U, 0U, 0U, 0U); /* retries exhausted → Layer 3 (audit A8) */"), "Layer 3 after exhaustion:\n{out}");
}

#[test]
fn safe_disposition_drives_safe_state_on_metal() {
    // A `safe` disposition over a bus fault calls the emitted `__drive_safe`,
    // which runs each device's bounded safe-op register writes, then holds.
    let src = r#"
device motor {
  regs { CTRL : reg32 at 0x00 access rw { enable: bit[0] } }
  states { running, off }
  safe_state = off
  ops { op run() -> () { CTRL.enable = 1 }  op safe() -> () { CTRL.enable = 0 } }
}
board b {
  soc s {
    memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }
    clocks { sysclk : clock_source = 64MHz }
  }
  i2c0 : i2c_controller at 0x4000_3000 { needs { clock = soc.sysclk } }
  env  : bme280 { needs { bus = i2c0 } }
  m    : motor at 0x5001_0000
}
program app {
  use board b as bd
  let sensor = bd.env
  let mot = bd.m
  on sys.start { mot.run() }
  every 1000ms on fault safe { let t = sensor.read_temp()? }
}
"#;
    let sir = compile(src);
    let out = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(out.contains("static void __drive_safe(void)"), "drive_safe emitted:\n{out}");
    // The motor's safe op (CTRL.enable = 0) writes its MMIO @ 0x5001_0000.
    assert!(out.contains("(volatile uint32_t *)0x50010000UL"), "safe register write:\n{out}");
    assert!(out.contains("__drive_safe();"), "disposition calls drive_safe:\n{out}");
    assert!(out.contains("for (;;) { __asm__ volatile(\"wfi\"); }"), "hold after safe:\n{out}");
    // Interrupts must be masked BEFORE driving safe-state (no concurrent ISR);
    // the cpsid must precede the __drive_safe() call.
    let cpsid = out.find("cpsid i").expect("cpsid emitted");
    let drive = out.find("__drive_safe();").expect("drive_safe call");
    assert!(cpsid < drive, "interrupts masked before driving safe-state:\n{out}");
}

#[test]
fn safe_disposition_without_a_safe_device_still_defines_drive_safe() {
    // `on fault safe` with no device declaring a `safe_state` leaves `safe_seqs`
    // empty.  The disposition still calls `__drive_safe()`, so the function must
    // be defined (with an empty body) — otherwise the firmware fails to link.
    let src = r#"
board b {
  soc s {
    memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }
    clocks { sysclk : clock_source = 64MHz }
  }
  i2c0 : i2c_controller at 0x4000_3000 { needs { clock = soc.sysclk } }
  env  : bme280 { needs { bus = i2c0 } }
}
program app {
  use board b as bd
  let sensor = bd.env
  every 1000ms on fault safe { let t = sensor.read_temp()? }
}
"#;
    let sir = compile(src);
    let out = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(out.contains("static void __drive_safe(void)"), "drive_safe must be defined even with no safe_seqs:\n{out}");
    assert!(out.contains("__drive_safe();"), "disposition calls drive_safe:\n{out}");
}

#[test]
fn missing_mmio_base_is_a_hard_error() {
    // A device instance without `at <addr>` must not silently lower to address 0.
    let src = r#"
device tiny {
  regs { CTRL : reg32 at 0x0 access rw {} }
  ops { op set(level: bool) -> () {} }
}
board b {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } }
  t0 : tiny
  led : tiny.pin = t0.pin(2) as output
}
program p {
  use board b as dev
  let led = dev.led
  on sys.start { led.set(true) }
}
"#;
    let sir = compile(src);
    let out = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(out.contains("#error") && out.contains("no MMIO base address"),
        "expected a #error for the missing base:\n{out}");
}

#[test]
fn host_target_still_emits_hosted_main() {
    // The host path is unchanged: it still produces a libc `main`, proving the
    // target switch did not regress the existing consumer.
    let sir = compile(BOOT);
    let src = c::CBackend::with_target(Target::Host).emit(&sir);
    assert!(src.contains("int main(void)"));
    assert!(!src.contains("Reset_Handler"));
}

/// A composed sensor over the **SPI** bus (a second bus interface) lowers its
/// `BusXfer` through the same generic bounded-poll path as I²C — proving the
/// metal bus lowering is not special-cased to one interface (§3.5/D1).
const SENSOR_SPI: &str = r#"
device bmp280_spi {
  needs { bus : spi }
  ops {
    op read_temp() -> u32 or fault{timeout, overrun} yields {
      return bus.read_reg(0, 0xFA)?
    }
  }
}
board b {
  soc s {
    memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }
    clocks { sysclk : clock_source = 64MHz }
  }
  spi0 : spi_controller at 0x4000_3000 { needs { clock = soc.sysclk } }
  env  : bmp280_spi { needs { bus = spi0 } }
}
program app {
  use board b as bd
  let sensor = bd.env
  cell samples : u32 = 0
  every 1000ms on fault retry(max = 3) {
    let t = sensor.read_temp()?
    samples += 1
  }
}
"#;

#[test]
fn spi_bus_xfer_lowers_to_irq_driven_segment_state_machine() {
    let sir = compile(SENSOR_SPI);
    let out = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    // Same IRQ-driven segment lowering as i2c, over the spi controller's declared
    // registers: cs = 0 → SA; remote reg 0xFA (250) → RA; base 0x4000_3000.
    assert!(out.contains("static void __react_0_run(void)") && out.contains("switch (__rf_0.__state)"), "segment dispatcher:\n{out}");
    assert!(out.contains("0x40003008UL = (uint32_t)(0ULL); /* SA */"), "cs 0 to SA:\n{out}");
    assert!(out.contains("0x4000300cUL = (uint32_t)(250ULL); /* RA */"), "reg 0xFA to RA:\n{out}");
    assert!(out.contains("0x40003000UL = (__I2C_CR_START | __I2C_CR_DIR_RD)"), "CR kick (read):\n{out}");
    assert!(out.contains("__bus_irq_enable();") && out.contains("return; /* suspend on the bus"), "arms IRQ + suspends:\n{out}");
    assert!(out.contains("0x40003004UL; /* SR */"), "read SR on resume:\n{out}");
    assert!(out.contains("0x40003010UL; /* DR (read result) */"), "read DR on done:\n{out}");
    assert!(out.contains("void __BUS_IRQHandler(void)"), "bus IRQ handler emitted:\n{out}");
    // No busy-wait, no unlowered-device-op stub.
    assert!(!out.contains("__I2C_POLL_BOUND") && !out.contains("__spins"), "busy-wait must be gone:\n{out}");
    assert!(!out.contains("not yet lowered"), "no unlowered-device-op stub:\n{out}");
}

/// §5.6 (E5) — the system watchdog is configured + started at boot and fed on a
/// clean return to idle, gated on no yielding reaction being mid-transaction.
const WDT_SENSOR: &str = r#"
board b {
  soc s {
    memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K }
    clocks { sysclk : clock_source = 64MHz }
  }
  i2c0 : i2c_controller at 0x4000_3000 { needs { clock = soc.sysclk } }
  env  : bme280 { needs { bus = i2c0 } }
  wdt0 : wdt at 0x4001_0000 { config { timeout = 100ms } }
}
program app {
  use board b as bd
  let sensor = bd.env
  cell samples : u32 = 0
  every 1000ms { let t = sensor.read_temp()?  samples = samples + 1 }
}
"#;

#[test]
fn watchdog_is_configured_and_fed_only_when_idle_on_metal() {
    let sir = compile(WDT_SENSOR);
    let out = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    // Boot: reload (100ms) → RLR, start → CR, initial feed → KR, off base 0x4001_0000
    // (the abstract CR/RLR/KR protocol; values render in hex since audit C4).
    assert!(out.contains("0x40010004UL = 0x64UL; /* WDT RLR: reload (ms) */"), "reload from timeout:\n{out}");
    assert!(out.contains("0x40010000UL = 0x1UL; /* WDT CR: start */"), "start:\n{out}");
    assert!(out.contains("0x40010008UL = 0xaaaaUL; /* WDT KR: initial feed */"), "initial feed:\n{out}");
    // Idle loop feeds KR only when the yielding reaction's frame is idle (§5.6):
    // a hung/suspended reaction (state != 0) is never fed → the watchdog resets.
    assert!(out.contains("if (__rf_0.__state == 0U) { *(volatile uint32_t *)0x40010008UL = 0xaaaaUL; }"), "idle-gated feed:\n{out}");
}

#[test]
fn timer_rearm_has_overrun_catchup() {
    // Audit 2026-07-04 A2: nRF COMPARE fires on *equality* — a CC re-armed
    // behind the live counter stays silent until the 32-bit wrap (~71 min).
    // Both the TIMER1 per-channel re-arm and the TIMER2 1 ms tick must capture
    // the counter and advance the schedule by whole periods until it leads,
    // counting the coalesced periods in __si_ticks_skipped.
    let sir = compile(BLINK);
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(src.contains("__si_ticks_skipped"), "skip counter present:\n{src}");
    assert!(
        src.contains("TASKS_CAPTURE[0]: CC[0] = live counter"),
        "TIMER1 re-arm must capture the live counter:\n{src}"
    );
    assert!(
        src.contains("while ((int32_t)(__cc - __cnt) <= 0)"),
        "TIMER1 re-arm must catch up past the live counter:\n{src}"
    );

    // The TIMER2 1 ms tick gets the same treatment.
    let sir2 = compile(
        r#"
        board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
        program p { use board b as dev   cell stamp : instant = 0   every 100ms { stamp = now() } }
        "#,
    );
    let src2 = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir2);
    let tick_handler = src2.split("void TIMER2_IRQHandler").nth(1).expect("tick handler");
    let tick_handler = tick_handler.split("void TIMER1_IRQHandler").next().unwrap();
    assert!(
        tick_handler.contains("while ((int32_t)(__cc - __cnt) <= 0)"),
        "TIMER2 tick re-arm must catch up:\n{src2}"
    );
}

#[test]
fn every_period_beyond_signed_horizon_is_rejected() {
    // Audit A2: the catch-up compares signed 32-bit distance, so a period must
    // fit in i32 ticks (~35.8 min at 1 µs) — beyond that is a compile error,
    // not a silently mis-scheduled timer.
    let sir = compile(
        r#"
        board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
        program p { use board b as dev   cell n : u32 = 0   every 2148s { n = n + 1 } }
        "#,
    );
    let err = c::timer_plan(&sir).expect_err("2148s (> 2^31 us) must be rejected");
    assert!(err.contains("signed 32-bit horizon"), "err: {err}");
}

#[test]
fn early_exit_dispositions_restore_basepri() {
    // Audit A2 (discovered by the overrun gate): a poll/await fault whose
    // skip/escalate/retry terminal returns from *inside* a critical section
    // used to leak the raised BASEPRI, permanently masking the TIMER IRQs —
    // the scheduler died.  The terminal must unwind to the outermost saved
    // baseline before leaving the reaction.
    let sir = compile(
        r#"
        board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
        program p {
          use board b as dev
          cell shared : u32 = 0
          every 1ms { shared = shared + 1 }
          every 100ms on fault skip {
            poll shared == 999999 within 10us else fault timeout
          }
        }
        "#,
    );
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    // The poll condition reads a shared cell, so it sits inside a critical;
    // the skip return must be preceded by the unwind restore.
    let skip_pos = src.find("return; /* skip: drop this activation */").expect("skip terminal");
    let unwind = "__set_BASEPRI(__bp_saved_0); /* unwind active criticals (audit A2) */";
    let unwind_pos = src.find(unwind).expect("unwind restore present");
    assert!(unwind_pos < skip_pos, "unwind must precede the skip return:\n{src}");
}

#[test]
fn contended_bus_claim_runs_under_a_basepri_ceiling() {
    // Audit A3: contenders execute in different-priority ISRs, so the
    // check-then-kick claim was a TOCTOU race — a preemptor could claim and
    // kick between the check and the kick, corrupting the in-flight
    // SA/RA/DR/CR programming.  The claim→kick→owner-assign (and the waiter
    // record) must run under a conditional BASEPRI ceiling, restored on both
    // exits.
    let sir = compile(
        r#"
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
"#,
    );
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(src.contains("bus-claim critical"), "claim critical marker:\n{src}");
    assert!(src.contains("__set_BASEPRI_MAX("), "conditional ceiling raise:\n{src}");
    // Both exits restore the saved mask before returning.
    for exit in ["return; /* claimed the bus (§5.2/P6-9) */", "return; /* bus busy — wait for a grant (§5.2/P6-9) */"] {
        for (i, _) in src.match_indices(exit) {
            let before = &src[i.saturating_sub(200)..i];
            assert!(
                before.contains("__set_BASEPRI(__bp_bus)"),
                "exit `{exit}` must restore BASEPRI first:\n{before}"
            );
        }
    }
}

#[test]
fn sixty_four_bit_locals_keep_their_width() {
    // Audit A4: reaction locals and cross-yield frame members are sized from
    // the resolver's recorded types.  An `instant` local (u64 ns) used to be
    // declared `uint32_t` on metal — `let t0 = now()` truncated, so
    // `now() - t0` misfired once uptime passed 2^32 ns (~4.3 s).
    let sir = compile(
        r#"
        board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
        program p {
          use board b as dev
          cell ticker : u32 = 0
          cell ok : u32 = 0
          every 100ms { ticker = ticker + 1 }
          every 500ms on fault skip {
            let t0 = now()
            await ticker > 0 within 50ms else fault timeout
            let dt = now() - t0
            match dt < 50ms { true => { ok = ok + 1 } _ => { } }
          }
        }
        "#,
    );
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    // The instants cross the await, so they are frame members — 64-bit.
    assert!(src.contains("uint64_t t0;"), "t0 frame member must be 64-bit:\n{src}");
    assert!(src.contains("uint64_t dt;"), "dt frame member must be 64-bit:\n{src}");
    // The recorded locals table reaches the SIR.
    let r = sir.reactions.iter().find(|r| r.locals.iter().any(|(n, _)| n == "t0")).expect("reaction with t0");
    assert!(r.locals.iter().any(|(n, t)| n == "t0" && matches!(t, silicac::sir::SirType::Instant)));
}

const SAFE_POLICY_PROG: &str = r#"
board demo {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  t : thermostat at 0x4000_5000
  wdt0 : wdt at 0x4001_0000 { config { timeout = 100ms } }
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
"#;

#[test]
fn layer3_and_guards_funnel_through_enter_safe_state() {
    // Audit A6: every fault path funnels through __enter_safe_state — latch in
    // .noinit, drive safe, apply the declared §5.6 policy.  The HardFault
    // decoder no longer just halts ("safe-state drive is a later phase").
    let sir = compile(SAFE_POLICY_PROG);
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    // The single entry point + .noinit latch + boot-time copy.
    assert!(src.contains("static void __enter_safe_state(uint32_t kind"), "entry point:\n{src}");
    assert!(src.contains("__attribute__((section(\".noinit\"))) static volatile uint32_t __latch_magic;"), "latch in .noinit:\n{src}");
    assert!(src.contains("if (__latch_magic == 0x53414645UL) {"), "boot latch copy:\n{src}");
    assert!(src.contains("__fault_prev_kind = __latch_kind"), "prev record copy:\n{src}");
    // The HardFault decoder drives safe with the decoded record.
    assert!(src.contains("__enter_safe_state(1U, __pc, __a, __site);"), "Layer 3 → safe:\n{src}");
    // The typestate guard uses kind 2.
    assert!(src.contains("__enter_safe_state(2U, 0U, 0U, 0U);"), "guard kind:\n{src}");
    // safe_policy = reset → SYSRESETREQ.
    assert!(src.contains("0xE000ED0CUL = 0x05FA0004UL"), "SYSRESETREQ:\n{src}");
    // The linker script carries the NOLOAD .noinit section.
    let ld = c::emit_linker_script(&sir).expect("ld");
    assert!(ld.contains(".noinit (NOLOAD)"), "noinit section:\n{ld}");
}

#[test]
fn hold_policy_keeps_feeding_a_declared_watchdog() {
    // Audit A6 (F11): `hold` used to be defeated by the watchdog — the halt
    // loop starved it and the system reset anyway.  With a declared watchdog,
    // the hold loop must keep feeding it (self-timed, no wfi — the degraded
    // world may have no live timer, §5.6/D05).
    let src_hold = SAFE_POLICY_PROG.replace("safe_policy = reset", "safe_policy = hold");
    let sir = compile(&src_hold);
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(src.contains("WDT feed (hold)"), "hold must feed the watchdog:\n{src}");
    assert!(!src.contains("0xE000ED0CUL = 0x05FA0004UL"), "hold must not reset:\n{src}");
}

#[test]
fn now_read_is_a_seqlock_with_wrap_inference() {
    // Audit A7: the unsynchronised hi/lo read had a torn window around the
    // 2^32 µs wrap (~71.6 min) — time jumped back ~71 min.  The read must
    // retry if the high word moved (seqlock) and locally account for a wrap
    // the lowest-priority tick hasn't recorded yet (`lo < __tick_last`).
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&compile(
        r#"
        board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
        program p { use board b as dev   cell stamp : instant = 0   every 100ms { stamp = now() } }
        "#,
    ));
    assert!(src.contains("do { /* seqlock (audit A7) */"), "seqlock retry loop:\n{src}");
    assert!(src.contains("} while (__hi != __now_high);"), "high-word recheck:\n{src}");
    assert!(src.contains("if (__lo < __last) { __hi++; }"), "pending-wrap inference:\n{src}");
}

#[test]
fn escalate_disposition_enters_safe_state_kind6() {
    // Audit A8: escalate on metal was a bare `return` (≡ skip, no trace).  It
    // must funnel through __enter_safe_state with kind 6.
    let sir = compile(
        r#"
        board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
        program p {
          use board b as dev
          cell n : u32 = 0
          every 100ms {
            poll n == 999999 within 10us else fault timeout
            n = n + 1
          }
        }
        "#,
    );
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(
        src.contains("__enter_safe_state(6U, 0U, 0U, 0U); /* escalate → Layer 3 (§4.4, audit A8) */"),
        "escalate must reach Layer 3:\n{src}"
    );
    assert!(!src.contains("return; /* escalate → Layer-3 */"), "old bare-return escalate gone:\n{src}");
}

#[test]
fn gpiote_ipr_is_written_once_at_the_most_urgent_contender() {
    // Audit A14: the per-event IPR write inside the channel loop was
    // last-write-wins on the single shared GPIOTE line.  One write, at the
    // most urgent contender's byte (all events derive prio 2 today — the
    // hazard arms when E2 lands user priorities).
    let sir = compile(
        r#"
board nucleo {
  soc s { memory { flash : region at 0x0 size 512K   sram : region at 0x2000_0000 size 96K } clocks { sysclk : clock_source = 84MHz } }
  gpio_c : gpio at 0x4002_0800 { needs { clock = soc.sysclk } }
  b1 : gpio.pin = gpio_c.pin(12) as input pulling up
  b2 : gpio.pin = gpio_c.pin(13) as input pulling up
}
program app {
  use board nucleo as b
  let x = b.b1
  let y = b.b2
  cell n : u32 = 0
  cell m : u32 = 0
  on x.falling { n = n + 1 }
  on y.falling { m = m + 1 }
}
"#,
    );
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    let ipr_writes = src.matches("NVIC IPR IRQ6 (GPIOTE)").count();
    assert_eq!(ipr_writes, 1, "exactly one GPIOTE IPR write:\n{src}");
}

#[test]
fn host_c_declares_reaction_locals_and_matching_includes() {
    // Audit A15: the host target never declared reaction-local temps (a host
    // `cc` build of any program with a reaction-local failed), and the
    // __host_io_print helper was emitted under a wider gate than its
    // `#include <stdio.h>` (a timer-only program didn't compile either).
    let sir = compile(
        r#"
        board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
        program p { use board b as dev  cell n : u32 = 0  every 100ms { let x = n  n = x + 1 } }
        "#,
    );
    let src = c::CBackend::with_target(Target::Host).emit(&sir);
    assert!(src.contains("uint32_t x = 0;"), "host reaction-local declared:\n{src}");
    assert!(src.contains("#include <stdio.h>"), "stdio include matches the helper gate:\n{src}");
}

#[test]
fn unenforceable_within_and_overflow_policies_are_metal_errors() {
    // Audit A17 (M3): metal enforced `within` only for yielding reactions
    // with a declared watchdog, and non-coalesce overflow policies only in
    // yielding trigger entries — everything else was SILENTLY ignored.  The
    // metal build now rejects what it cannot deliver (the sim enforces both
    // exactly, so sim-only programs are unaffected).
    let sir = compile(
        r#"
        board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
        program p { use board b as dev  cell n : u32 = 0  every 100ms within 5ms { n = n + 1 } }
        "#,
    );
    let errs = silicac::backend::metal_enforceability(&sir);
    assert!(errs.iter().any(|m| m.contains("requires a declared watchdog")), "{errs:?}");
    assert!(errs.iter().any(|m| m.contains("non-suspending reaction is not enforceable")), "{errs:?}");

    // A non-coalesce policy on a non-suspending reaction is also rejected.
    let sir2 = compile(
        r#"
        board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
        program p { use board b as dev  cell n : u32 = 0  every 100ms on overflow fault { n = n + 1 } }
        "#,
    );
    let errs2 = silicac::backend::metal_enforceability(&sir2);
    assert!(errs2.iter().any(|m| m.contains("on overflow fault` is not enforceable")), "{errs2:?}");

    // The deliverable shape passes clean: yielding + watchdog + within.
    let sir3 = compile(
        r#"
        board demo {
          soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
          i2c0 : i2c_controller at 0x4000_3000 { needs { clock = soc.sysclk } }
          env  : bme280 { needs { bus = i2c0 } }
          wdt0 : wdt at 0x4001_0000 { config { timeout = 100ms } }
        }
        program p {
          use board demo as b
          let sensor = b.env
          cell samples : u32 = 0
          every 1000ms within 80ms on fault retry(max = 3) {
            let t = sensor.read_temp()?
            samples = samples + 1
          }
        }
        "#,
    );
    assert!(silicac::backend::metal_enforceability(&sir3).is_empty());
}

#[test]
fn a19_hardening_batch_shapes() {
    // Audit A19: fault vectors decode, reserved vectors take the default
    // handler (never address 0), the linker aligns the copy/zero regions, and
    // sub-ms watchdog timeouts are rejected.
    let sir = compile(BOOT);
    let src = c::CBackend::with_target(Target::MetalNrf52840).emit(&sir);
    assert!(src.contains("4  MemManage → Layer-3 decode (audit A19)"), "MemManage vector:\n{src}");
    assert!(src.contains("5  BusFault → Layer-3 decode (audit A19)"), "BusFault vector:\n{src}");
    assert!(src.contains("6  UsageFault → Layer-3 decode (audit A19)"), "UsageFault vector:\n{src}");
    assert!(!src.contains("(void *)0,"), "no vector points at address 0:\n{src}");

    let ld = c::emit_linker_script(&sir).expect("ld");
    assert!(ld.contains(".data : { . = ALIGN(4); _sdata = .;"), "aligned .data markers:\n{ld}");
    assert!(ld.contains(".bss  : { . = ALIGN(4); _sbss = .;"), "aligned .bss markers:\n{ld}");
}

#[test]
fn sub_millisecond_watchdog_timeouts_are_rejected() {
    // std where-constraint: timeout >= 1ms (the metal RLR is in whole ms; a
    // 500us timeout truncated to RLR=0 — an immediately-expiring watchdog).
    let src = r#"
board demo {
  soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } }
  wdt0 : wdt at 0x4001_0000 { config { timeout = 500us } }
}
program p { use board demo as b  cell n : u32 = 0  every 100ms { n = n + 1 } }
"#;
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = silicac::lexer::lex(src).expect("lex");
    let mut ast = silicac::parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    let errs = silicac::resolver::resolve(&ast).expect_err("500us watchdog must be rejected");
    assert!(errs.iter().any(|d| d.msg.contains("where")), "{errs:?}");
}

#[test]
fn await_conditions_reject_64_bit_cells() {
    // Audit A19: the await re-check runs unsynchronised in the tick ISR — a
    // 64-bit cell there is a torn two-word load on Cortex-M4.
    let src = r#"
board b { soc s { memory { flash : region at 0x0 size 1024K   ram : region at 0x2000_0000 size 256K } clocks { sysclk : clock_source = 64MHz } } }
program p {
  use board b as dev
  cell stamp : instant = 0
  cell ok : u32 = 0
  every 100ms { stamp = now() }
  every 500ms on fault skip {
    await stamp > 1ms within 50ms else fault timeout
    ok = ok + 1
  }
}
"#;
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let tokens = silicac::lexer::lex(src).expect("lex");
    let mut ast = silicac::parser::parse(tokens).expect("parse");
    ast.items.splice(0..0, std_items);
    let errs = silicac::resolver::resolve(&ast).expect_err("64-bit await cond must be rejected");
    assert!(errs.iter().any(|d| d.msg.contains("64-bit cell 'stamp'")), "{errs:?}");
}
