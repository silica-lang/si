//! Shared diagnostic type (§7.2, audit 2026-07-04 D1).
//!
//! The lexer, parser, and resolver all report span-tagged diagnostics as
//! [`Diag`]: a stable machine code (`SIL-xxx`) where one exists, a severity,
//! the primary span, optional extra labelled spans, and an optional `help`.
//! Two renderers live here so every consumer (CLI, tests, agents) shares
//! them: [`render_human`] (caret + source excerpt, rustc-style) and
//! [`render_json`] (one JSON object per diagnostic, machine-consumable via
//! `--error-format=json`).

use crate::ast::Span;

/// Diagnostic severity.  Errors abort the pipeline; warnings do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

/// A single diagnostic anchored to a source span.
#[derive(Debug, Clone)]
pub struct Diag {
    pub span: Span,
    pub msg: String,
    /// Stable machine code (`"SIL-004"`) when the diagnostic corresponds to a
    /// named design rule; `None` for ordinary type/shape errors.
    pub code: Option<&'static str>,
    pub severity: Severity,
    /// Secondary labelled spans ("first defined here", …).
    pub labels: Vec<(Span, String)>,
    /// A concrete suggestion, rendered as `= help: …`.
    pub help: Option<String>,
}

impl Diag {
    pub fn new(span: Span, msg: impl Into<String>) -> Self {
        Diag {
            span,
            msg: msg.into(),
            code: None,
            severity: Severity::Error,
            labels: Vec::new(),
            help: None,
        }
    }

    pub fn with_code(mut self, code: &'static str) -> Self {
        self.code = Some(code);
        self
    }

    pub fn with_help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }

    pub fn with_label(mut self, span: Span, label: impl Into<String>) -> Self {
        self.labels.push((span, label.into()));
        self
    }

    pub fn warning(mut self) -> Self {
        self.severity = Severity::Warning;
        self
    }
}

impl std::fmt::Display for Diag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "error at {}..{}: {}", self.span.start, self.span.end, self.msg)
    }
}

/// Byte offset → 1-based (line, column).
pub fn line_col(src: &str, offset: usize) -> (usize, usize) {
    let clamped = offset.min(src.len());
    let mut line = 1;
    let mut col = 1;
    for (i, ch) in src.char_indices() {
        if i >= clamped {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

/// Human renderer: rustc-style caret excerpt.
///
/// ```text
/// error[SIL-004]: message
///   --> prog.si:12:5
///    |
/// 12 | counter = counter + 1
///    |     ^^^^^
///    = help: …
/// ```
pub fn render_human(diag: &Diag, src: &str, path: &str) -> String {
    let (line, col) = line_col(src, diag.span.start);
    let sev = match diag.severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
    };
    let head = match diag.code {
        Some(c) => format!("{sev}[{c}]: {}", diag.msg),
        None => format!("{sev}: {}", diag.msg),
    };
    let mut out = format!("{head}\n  --> {path}:{line}:{col}\n");
    if let Some(text) = src.lines().nth(line - 1) {
        let gutter = format!("{line}");
        let pad = " ".repeat(gutter.len());
        let width = diag
            .span
            .end
            .saturating_sub(diag.span.start)
            .clamp(1, text.len().saturating_sub(col - 1).max(1));
        out.push_str(&format!("{pad} |\n{gutter} | {text}\n{pad} | {}{}\n", " ".repeat(col - 1), "^".repeat(width)));
        for (lspan, label) in &diag.labels {
            let (ll, lc) = line_col(src, lspan.start);
            out.push_str(&format!("{pad} = note: {label} ({path}:{ll}:{lc})\n"));
        }
        if let Some(h) = &diag.help {
            out.push_str(&format!("{pad} = help: {h}\n"));
        }
    }
    out
}

/// JSON renderer: one array of objects — `{"severity","code","message","file",
/// "line","column","span":{"start","end"},"help"}` — for `--error-format=json`.
/// Hand-rolled (no serde dependency); strings are escaped per RFC 8259.
pub fn render_json(diags: &[Diag], src: &str, path: &str) -> String {
    fn esc(s: &str) -> String {
        let mut o = String::with_capacity(s.len() + 2);
        for c in s.chars() {
            match c {
                '"' => o.push_str("\\\""),
                '\\' => o.push_str("\\\\"),
                '\n' => o.push_str("\\n"),
                '\r' => o.push_str("\\r"),
                '\t' => o.push_str("\\t"),
                c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
                c => o.push(c),
            }
        }
        o
    }
    let items: Vec<String> = diags
        .iter()
        .map(|d| {
            let (line, col) = line_col(src, d.span.start);
            let code = match d.code {
                Some(c) => format!("\"{}\"", esc(c)),
                None => "null".into(),
            };
            let help = match &d.help {
                Some(h) => format!("\"{}\"", esc(h)),
                None => "null".into(),
            };
            let sev = match d.severity {
                Severity::Error => "error",
                Severity::Warning => "warning",
            };
            format!(
                "{{\"severity\":\"{sev}\",\"code\":{code},\"message\":\"{}\",\"file\":\"{}\",\"line\":{line},\"column\":{col},\"span\":{{\"start\":{},\"end\":{}}},\"help\":{help}}}",
                esc(&d.msg),
                esc(path),
                d.span.start,
                d.span.end
            )
        })
        .collect();
    format!("[{}]", items.join(","))
}
