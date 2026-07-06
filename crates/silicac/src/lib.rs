//! `silicac` — the Silica language compiler library.
//!
//! The crate is split into a thin binary (`src/main.rs`, the CLI) and this
//! library, which holds the whole compiler pipeline so it can be driven from
//! integration tests in `tests/` as well as from the CLI:
//!
//!   source → [`lexer`] → [`parser`] → [`resolver`] → [`sir`] → consumer
//!
//! There are two SIR *consumers* (§6.1 — "SIR is the contract, backends are
//! just consumers"):
//!   - [`backend::c`] — emits a freestanding C translation unit (the
//!     metal-direction consumer);
//!   - [`sim`] — a deterministic host interpreter of SIR (the sim-direction
//!     consumer, §7.1).

// Many AST/SIR/resolver fields and variants are forward-looking stubs — parsed
// and stored for later lowering passes but not yet consumed.  Suppress the
// resulting dead_code noise so the output stays clean.
#![allow(dead_code)]

pub mod ast;
pub mod backend;
pub mod diag;
pub mod dts;
pub mod svd;
pub mod eval;
pub mod layer3;
pub mod lexer;
pub mod metrics;
pub mod parser;
pub mod resolver;
pub mod sim;
pub mod sir;

use std::path::{Path, PathBuf};

/// Default standard-library directory (`crates/silicac/std`), resolved at build
/// time.  Overridable on the CLI with `--std <dir>`.
pub fn default_std_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("std")
}

/// Lex and parse every `.si` file in `dir` (sorted for determinism) and return
/// their top-level items.  These are the un-privileged std-lib devices (§2,
/// §7.4): they flow into the module as ordinary `Item::Device` entries.
///
/// A missing directory yields an empty item list (the language core still
/// works for programs that declare their own devices inline).
/// §2 (audit E1): load ONLY the named std files plus their structural
/// dependencies.  Dependencies are DERIVED, not tabulated: a file that
/// `implements X` or declares `needs { _ : X }` depends on whichever std file
/// defines interface `X` — no peripheral names in the compiler core (§2).
///
/// Boards ship under `<dir>/boards/` and are reachable ONLY here (DX-3): an
/// explicit `use std.<board-file>` loads the board plus the device types its
/// instances reference.  `load_std_items` (the implicit load-all path) skips
/// `boards/` on purpose — a duplicate board name is a compile error (audit
/// A12), so opt-in is what keeps programs with same-named inline boards
/// compiling.
pub fn load_std_selected(dir: &Path, names: &[String]) -> Result<Vec<ast::Item>, String> {
    // Parse every std file once; record what it defines and references.
    struct StdFile {
        name: String,
        items: Vec<ast::Item>,
        defines: Vec<String>,
        references: Vec<String>,
    }
    let mut files: Vec<StdFile> = Vec::new();
    let mut paths: Vec<PathBuf> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().map(|e| e == "si").unwrap_or(false))
            .collect(),
        Err(_) => Vec::new(),
    };
    if let Ok(rd) = std::fs::read_dir(dir.join("boards")) {
        paths.extend(
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().map(|e| e == "si").unwrap_or(false)),
        );
    }
    paths.sort();
    for path in &paths {
        let src = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read std file '{}': {}", path.display(), e))?;
        let tokens = lexer::lex(&src).map_err(|e| format!("{}: {}", path.display(), e))?;
        let module = parser::parse(tokens).map_err(|e| format!("{}: {}", path.display(), e))?;
        let mut defines = Vec::new();
        let mut references = Vec::new();
        for item in &module.items {
            match item {
                ast::Item::Interface(i) => defines.push(i.name.name.clone()),
                ast::Item::Device(d) => {
                    // A device DEFINES its own name too (DX-3): board files
                    // reference device types by name, and that edge needs a
                    // definer to land on.
                    defines.push(d.name.name.clone());
                    for imp in &d.implements {
                        references.push(imp.name.clone());
                    }
                    if let Some(ns) = &d.sections.needs {
                        for nd in &ns.needs {
                            references.push(nd.ty.name.clone());
                        }
                    }
                }
                // A board REFERENCES the device type of every peripheral
                // instance (DX-3): `use std.nrf52840_dk` must pull nrf_gpio
                // along structurally, still with no peripheral names in the
                // compiler core.
                ast::Item::Board(b) => {
                    for inst in &b.instances {
                        references.push(inst.device_ty.name.clone());
                    }
                }
                _ => {}
            }
        }
        files.push(StdFile {
            name: path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            items: module.items,
            defines,
            references,
        });
    }

    // Closure over structural deps.
    let find = |n: &str| files.iter().position(|f| f.name == n);
    let mut wanted: Vec<usize> = Vec::new();
    let mut queue: Vec<usize> = Vec::new();
    for n in names {
        match find(n) {
            Some(i) => queue.push(i),
            None => {
                let avail: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
                return Err(format!("unknown std module '{n}' — available: {}", avail.join("/")));
            }
        }
    }
    while let Some(i) = queue.pop() {
        if wanted.contains(&i) {
            continue;
        }
        wanted.push(i);
        for r in &files[i].references {
            if files[i].defines.iter().any(|d| d == r) {
                continue; // defined in the same file
            }
            if let Some(j) = files.iter().position(|f| f.defines.iter().any(|d| d == r)) {
                queue.push(j);
            }
        }
    }
    // Definitions-first (files referencing nothing external first), then by name.
    wanted.sort_by_key(|&i| (files[i].references.len(), files[i].name.clone()));
    let mut items = Vec::new();
    let mut taken: Vec<usize> = wanted;
    taken.dedup();
    for i in taken {
        items.extend(files[i].items.clone());
    }
    Ok(items)
}

/// The legacy implicit-global path: every top-level `.si` file in `dir`.
/// Deliberately does NOT descend into `<dir>/boards/` (DX-3): std boards are
/// opt-in via `use std.<board-file>` so they can never collide with a
/// same-named board declared inline (duplicate board = compile error, A12).
pub fn load_std_items(dir: &Path) -> Result<Vec<ast::Item>, String> {
    let mut paths: Vec<PathBuf> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().map(|e| e == "si").unwrap_or(false))
            .collect(),
        Err(_) => return Ok(Vec::new()),
    };
    paths.sort();

    let mut items = Vec::new();
    for path in paths {
        let src = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read std file '{}': {}", path.display(), e))?;
        let tokens = lexer::lex(&src).map_err(|e| format!("{}: {}", path.display(), e))?;
        let module = parser::parse(tokens).map_err(|e| format!("{}: {}", path.display(), e))?;
        items.extend(module.items);
    }
    Ok(items)
}
