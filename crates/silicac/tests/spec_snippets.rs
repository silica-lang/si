//! §7.5 (audit 2026-07-04 C2/H8) — the spec is the agent's corpus, so every
//! fenced ```si block in DESIGN.md and the book is COMPILED here:
//!
//!   * every block must lex;
//!   * a block that starts with a top-level item keyword must parse;
//!   * a block containing both a `board` and a `program` must fully resolve
//!     (with the std lib loaded).
//!
//! A deliberately-not-yet-implemented illustration uses the ```si-sketch
//! fence instead — visibly a sketch, and excluded here.  The audit found the
//! canonical snippets had drifted un-parseable (`fault f if … ->` arms, the
//! §3.5 `transfer` interface): this test makes that drift a CI failure.

use silicac::{lexer, parser, resolver};
use std::path::{Path, PathBuf};

fn snippet_files() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = vec![root.join("docs/DESIGN.md")];
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "md") {
                    out.push(p);
                }
            }
        }
    }
    walk(&root.join("docs/book/src"), &mut files);
    files
}

/// Extract (start_line, body) for every ```si block (exact `si` info string).
fn si_blocks(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut in_block = false;
    let mut body = String::new();
    let mut start = 0usize;
    for (i, line) in text.lines().enumerate() {
        let t = line.trim();
        if !in_block && t == "```si" {
            in_block = true;
            start = i + 1;
            body.clear();
        } else if in_block && t == "```" {
            in_block = false;
            out.push((start, body.clone()));
        } else if in_block {
            body.push_str(line);
            body.push('\n');
        }
    }
    out
}

const ITEM_STARTS: &[&str] =
    &["device", "interface", "board", "program", "const", "fn", "overlay", "sim"];

#[test]
fn every_spec_snippet_compiles_at_its_tier() {
    let std_items = silicac::load_std_items(&silicac::default_std_dir()).expect("std");
    let mut failures: Vec<String> = Vec::new();
    let mut counted = 0usize;

    for file in snippet_files() {
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        for (line, body) in si_blocks(&text) {
            counted += 1;
            let loc = format!("{}:{}", file.display(), line);
            // Tier 1: lex.
            let tokens = match lexer::lex(&body) {
                Ok(t) => t,
                Err(e) => {
                    failures.push(format!("{loc}: lex error: {}", e.msg));
                    continue;
                }
            };
            // Tier 2: parse, when the block is item-shaped.
            let first_word = body
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty() && !l.starts_with("//"))
                .and_then(|l| l.split_whitespace().next())
                .unwrap_or("");
            if !ITEM_STARTS.contains(&first_word) {
                continue; // an expression/statement fragment — lex-only tier
            }
            let ast = match parser::parse(tokens) {
                Ok(a) => a,
                Err(e) => {
                    failures.push(format!("{loc}: parse error: {}", e.msg));
                    continue;
                }
            };
            // Tier 3: resolve, when it is a whole program.
            let has_item = |kw: &str| {
                body.lines().any(|l| l.trim_start().starts_with(kw))
            };
            if has_item("program ") && has_item("board ") {
                let mut ast = ast;
                ast.items.splice(0..0, std_items.clone());
                if let Err(errs) = resolver::resolve(&ast) {
                    for d in errs.iter().take(3) {
                        failures.push(format!("{loc}: resolve error: {}", d.msg));
                    }
                }
            }
        }
    }
    assert!(counted >= 30, "snippet extraction looks broken (found {counted})");
    assert!(
        failures.is_empty(),
        "{} spec snippet failure(s) — fix the snippet or retag it ```si-sketch:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
