//! SVD→Silica importer (§8, audit 2026-07-04 E5) — the CMSIS-SVD companion to
//! the DTS importer (`dts.rs`): where DTS supplies board *topology* (base
//! addresses, memory), SVD supplies device *register maps*.  Reads a CMSIS-SVD
//! XML subset and emits Silica `device` declarations with `regs` blocks.
//!
//! Per §8/D10 the mapping is **typed and diagnosed, never a silent scrape**:
//! anything outside the supported subset (`derivedFrom` peripherals, `<dim>`
//! register arrays, non-8/16/32-bit registers) becomes a commented stub or a
//! skip *plus* a diagnostic — nothing is dropped without a trace.
//!
//! The XML reader is a minimal tag scanner (no dependencies, matching the DTS
//! spike): standard `pdsc`/`svd2rust`-style layouts parse; XML processing
//! instructions and comments are tolerated; namespaces/CDATA are out of scope.

/// One parsed SVD field.
#[derive(Debug, Clone)]
pub struct SvdField {
    pub name: String,
    pub bit_offset: u32,
    pub bit_width: u32,
}

/// One parsed SVD register.
#[derive(Debug, Clone)]
pub struct SvdRegister {
    pub name: String,
    pub offset: u64,
    pub size_bits: u32,
    /// `read-only` / `write-only` / `read-write` (SVD spelling).
    pub access: String,
    pub fields: Vec<SvdField>,
}

/// One parsed SVD peripheral.
#[derive(Debug, Clone)]
pub struct SvdPeripheral {
    pub name: String,
    pub base: u64,
    pub registers: Vec<SvdRegister>,
    /// `derivedFrom` attribute — unsupported, stubbed with a diagnostic.
    pub derived_from: Option<String>,
}

/// The import result: emitted Silica source + diagnostics (§8/D10).
#[derive(Debug)]
pub struct Import {
    pub source: String,
    pub diagnostics: Vec<String>,
}

// ─── Minimal XML scanning ─────────────────────────────────────────────────────

/// The inner text of every `<tag>…</tag>` block at any depth of `xml`,
/// shallow-first (a block's own nested same-name tags stay inside it).
fn blocks<'a>(xml: &'a str, tag: &str) -> Vec<(&'a str, &'a str)> {
    // Returns (attrs, inner) pairs.
    let open_a = format!("<{tag} ");
    let open_b = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < xml.len() {
        let (start, attr_start) = match (xml[pos..].find(&open_a), xml[pos..].find(&open_b)) {
            (Some(a), Some(b)) if a < b => (pos + a, true),
            (Some(a), None) => (pos + a, true),
            (_, Some(b)) => (pos + b, false),
            (None, None) => break,
        };
        let tag_end = match xml[start..].find('>') {
            Some(e) => start + e,
            None => break,
        };
        let attrs = if attr_start { &xml[start + open_a.len()..tag_end] } else { "" };
        let inner_start = tag_end + 1;
        let inner_end = match xml[inner_start..].find(&close) {
            Some(e) => inner_start + e,
            None => break,
        };
        out.push((attrs, &xml[inner_start..inner_end]));
        pos = inner_end + close.len();
    }
    out
}

/// The trimmed text of the FIRST `<tag>…</tag>` leaf in `xml`.
fn text<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    blocks(xml, tag).first().map(|(_, t)| t.trim())
}

fn num(s: &str) -> Option<u64> {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        t.parse().ok()
    }
}

// ─── Parse ───────────────────────────────────────────────────────────────────

/// Parse the SVD subset: peripherals with base addresses, registers with
/// offsets/sizes/access, fields with offset/width.
pub fn parse(xml: &str) -> Result<Vec<SvdPeripheral>, String> {
    let mut out = Vec::new();
    let periphs = blocks(xml, "peripheral");
    if periphs.is_empty() {
        return Err("no <peripheral> elements found — is this a CMSIS-SVD file?".into());
    }
    for (attrs, p) in periphs {
        let name = text(p, "name").unwrap_or("UNNAMED").to_string();
        let base = text(p, "baseAddress").and_then(num).unwrap_or(0);
        let derived_from = attrs
            .split_whitespace()
            .find_map(|a| a.strip_prefix("derivedFrom=\"").map(|v| v.trim_end_matches('"').to_string()));
        let mut registers = Vec::new();
        for (_, r) in blocks(p, "register") {
            let rname = text(r, "name").unwrap_or("UNNAMED").to_string();
            let offset = text(r, "addressOffset").and_then(num).unwrap_or(0);
            let size_bits = text(r, "size").and_then(num).unwrap_or(32) as u32;
            let access = text(r, "access").unwrap_or("read-write").to_string();
            let mut fields = Vec::new();
            for (_, f) in blocks(r, "field") {
                let fname = text(f, "name").unwrap_or("f").to_string();
                // One of SVD's three field-position forms: bitRange [msb:lsb],
                // lsb/msb element pairs (what Nordic's nrf52840.svd uses), or
                // bitOffset/bitWidth.
                let (off, width) = if let Some(range) = text(f, "bitRange") {
                    let inner = range.trim_start_matches('[').trim_end_matches(']');
                    let mut it = inner.split(':');
                    let msb: u32 = it.next().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
                    let lsb: u32 = it.next().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
                    (lsb, msb.saturating_sub(lsb) + 1)
                } else if let (Some(lsb), Some(msb)) =
                    (text(f, "lsb").and_then(num), text(f, "msb").and_then(num))
                {
                    (lsb as u32, (msb as u32).saturating_sub(lsb as u32) + 1)
                } else {
                    (
                        text(f, "bitOffset").and_then(num).unwrap_or(0) as u32,
                        text(f, "bitWidth").and_then(num).unwrap_or(1) as u32,
                    )
                };
                fields.push(SvdField { name: fname, bit_offset: off, bit_width: width });
            }
            registers.push(SvdRegister { name: rname, offset, size_bits, access, fields });
        }
        out.push(SvdPeripheral { name, base, registers, derived_from });
    }
    Ok(out)
}

// ─── Emit ────────────────────────────────────────────────────────────────────

/// A Silica-safe lowercase identifier.
fn ident(s: &str) -> String {
    let mut o: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
        .collect();
    if o.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        o.insert(0, '_');
    }
    o
}

/// Emit Silica `device` declarations.  Diagnosed, never silently scraped.
pub fn to_silica(peripherals: &[SvdPeripheral]) -> Import {
    let mut diagnostics = Vec::new();
    let mut out = String::new();
    out.push_str("// Generated by svd_import (§8, audit E5) — review before use:\n");
    out.push_str("// register access/reset semantics (side effects, w1c) are NOT in SVD's\n");
    out.push_str("// subset here and must be curated by hand.\n\n");
    for p in peripherals {
        if let Some(df) = &p.derived_from {
            diagnostics.push(format!(
                "peripheral {}: derivedFrom=\"{}\" is not supported — emitted as a commented stub",
                p.name, df
            ));
            out.push_str(&format!(
                "// device {} at 0x{:08x}: derivedFrom \"{}\" — flatten it upstream or copy the base device\n\n",
                ident(&p.name),
                p.base,
                df
            ));
            continue;
        }
        out.push_str(&format!("// peripheral {} at 0x{:08x}\n", p.name, p.base));
        out.push_str(&format!("device {} {{\n  regs {{\n", ident(&p.name)));
        for r in &p.registers {
            // `<dim>` register arrays keep their `%s` placeholder name in the
            // parsed subset — diagnose them as stubs, never emit the
            // placeholder as (invalid) Silica syntax.
            if r.name.contains("%s") {
                diagnostics.push(format!(
                    "register {}.{}: <dim> register arrays are unsupported — emitted as a commented stub",
                    p.name, r.name
                ));
                out.push_str(&format!(
                    "    // {} at 0x{:03x}: <dim> register array — expand by hand\n",
                    r.name, r.offset
                ));
                continue;
            }
            let width_kw = match r.size_bits {
                8 => "reg8",
                16 => "reg16",
                32 => "reg32",
                other => {
                    diagnostics.push(format!(
                        "register {}.{}: {}-bit registers are unsupported — skipped",
                        p.name, r.name, other
                    ));
                    out.push_str(&format!("    // {} at 0x{:03x}: unsupported {}-bit width\n", r.name, r.offset, other));
                    continue;
                }
            };
            let access = match r.access.as_str() {
                "read-only" => "ro",
                "write-only" => "wo",
                "read-write" => "rw",
                other => {
                    diagnostics.push(format!(
                        "register {}.{}: access '{}' mapped conservatively to rw",
                        p.name, r.name, other
                    ));
                    "rw"
                }
            };
            let fields: Vec<String> = r
                .fields
                .iter()
                .map(|f| {
                    if f.bit_width == 1 {
                        format!("{}: bit[{}]", ident(&f.name), f.bit_offset)
                    } else {
                        format!("{}: field[{}:{}]", ident(&f.name), f.bit_offset + f.bit_width - 1, f.bit_offset)
                    }
                })
                .collect();
            out.push_str(&format!(
                "    {} : {} at 0x{:03x} access {} {{ {} }}\n",
                r.name,
                width_kw,
                r.offset,
                access,
                fields.join(", ")
            ));
        }
        out.push_str("  }\n}\n\n");
    }
    Import { source: out, diagnostics }
}
