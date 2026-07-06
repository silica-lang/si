//! §8 (audit 2026-07-04 E5) — the SVD→Silica register-map importer: the
//! emitted `device` text must PARSE as Silica (the round-trip quality bar),
//! and everything outside the subset is diagnosed, never silently scraped.

use silicac::{lexer, parser, svd};

/// An nRF-flavored SVD snippet: a timer (tasks/events) + a register with
/// multi-bit fields + an unsupported 64-bit register + a derivedFrom periph.
const SVD: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<device>
  <name>TESTCHIP</name>
  <peripherals>
    <peripheral>
      <name>TIMER9</name>
      <baseAddress>0x40008000</baseAddress>
      <registers>
        <register>
          <name>TASKS_START</name>
          <addressOffset>0x000</addressOffset>
          <access>write-only</access>
        </register>
        <register>
          <name>INTENSET</name>
          <addressOffset>0x304</addressOffset>
          <access>read-write</access>
          <fields>
            <field>
              <name>COMPARE0</name>
              <bitOffset>16</bitOffset>
              <bitWidth>1</bitWidth>
            </field>
            <field>
              <name>PRESCALER</name>
              <bitRange>[11:8]</bitRange>
            </field>
            <field>
              <name>COMPARE1</name>
              <lsb>17</lsb>
              <msb>17</msb>
            </field>
            <field>
              <name>MODE2</name>
              <lsb>4</lsb>
              <msb>6</msb>
            </field>
          </fields>
        </register>
        <register>
          <name>WIDE</name>
          <addressOffset>0x400</addressOffset>
          <size>64</size>
        </register>
        <register>
          <name>CC[%s]</name>
          <addressOffset>0x540</addressOffset>
          <dim>6</dim>
          <dimIncrement>4</dimIncrement>
        </register>
      </registers>
    </peripheral>
    <peripheral derivedFrom="TIMER9">
      <name>TIMER10</name>
      <baseAddress>0x40009000</baseAddress>
    </peripheral>
  </peripherals>
</device>
"#;

#[test]
fn the_emitted_device_parses_as_silica() {
    let periphs = svd::parse(SVD).expect("parse");
    assert_eq!(periphs.len(), 2);
    let import = svd::to_silica(&periphs);
    // Round trip: lex + parse the emitted text.
    let tokens = lexer::lex(&import.source).expect("emitted text must lex");
    let module = parser::parse(tokens).expect("emitted text must parse");
    assert_eq!(module.items.len(), 1, "one device (the derived one is a stub)");
}

#[test]
fn registers_fields_and_access_map_correctly() {
    let periphs = svd::parse(SVD).expect("parse");
    let import = svd::to_silica(&periphs);
    let s = &import.source;
    assert!(s.contains("device timer9 {"), "{s}");
    assert!(s.contains("TASKS_START : reg32 at 0x000 access wo {  }"), "{s}");
    // prescaler exercises bitRange, compare1/mode2 the lsb/msb form Nordic's
    // real nrf52840.svd uses (imported as bit[0] before DX-6).
    assert!(s.contains("INTENSET : reg32 at 0x304 access rw { compare0: bit[16], prescaler: field[11:8], compare1: bit[17], mode2: field[6:4] }"), "{s}");
}

#[test]
fn dim_register_arrays_are_diagnosed_stubs() {
    // `CC[%s]` (<dim> array) must never reach the output as (invalid) Silica
    // syntax — before DX-6 it was emitted verbatim with no diagnostic.
    let periphs = svd::parse(SVD).expect("parse");
    let import = svd::to_silica(&periphs);
    assert!(
        import.diagnostics.iter().any(|d| d.contains("<dim>") && d.contains("CC[%s]")),
        "{:?}",
        import.diagnostics
    );
    assert!(import.source.contains("// CC[%s] at 0x540"), "{}", import.source);
    assert!(!import.source.contains("CC[%s] : reg32"), "{}", import.source);
}

#[test]
fn out_of_subset_constructs_are_diagnosed_not_scraped() {
    let periphs = svd::parse(SVD).expect("parse");
    let import = svd::to_silica(&periphs);
    assert!(
        import.diagnostics.iter().any(|d| d.contains("derivedFrom") && d.contains("TIMER10")),
        "{:?}",
        import.diagnostics
    );
    assert!(
        import.diagnostics.iter().any(|d| d.contains("64-bit") && d.contains("WIDE")),
        "{:?}",
        import.diagnostics
    );
    // The stub is visible in the output, commented.
    assert!(import.source.contains("// device timer10"), "{}", import.source);
}

#[test]
fn non_svd_input_is_a_clear_error() {
    let e = svd::parse("<html><body>nope</body></html>").expect_err("not SVD");
    assert!(e.contains("CMSIS-SVD"), "{e}");
}
