//! `svd_import` — CMSIS-SVD→Silica register-map importer (§8, audit E5),
//! companion to `dts_import` (topology comes from DTS; register maps from SVD).
//!
//!   svd_import <chip.svd> [PERIPHERAL ...]
//!
//! Emits Silica `device` declarations for the named peripherals (all when
//! none are named) on stdout; diagnostics (§8/D10: typed and diagnosed,
//! never a silent scrape) go to stderr.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: svd_import <chip.svd> [PERIPHERAL ...]");
        std::process::exit(2);
    }
    let src = match std::fs::read_to_string(&args[0]) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("svd_import: cannot read '{}': {}", args[0], e);
            std::process::exit(1);
        }
    };
    let mut peripherals = match silicac::svd::parse(&src) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("svd_import: {}", e);
            std::process::exit(1);
        }
    };
    let filter: Vec<String> = args[1..].iter().map(|s| s.to_uppercase()).collect();
    if !filter.is_empty() {
        peripherals.retain(|p| filter.contains(&p.name.to_uppercase()));
        if peripherals.is_empty() {
            eprintln!("svd_import: no peripherals matched {:?}", filter);
            std::process::exit(1);
        }
    }
    let import = silicac::svd::to_silica(&peripherals);
    print!("{}", import.source);
    for d in &import.diagnostics {
        eprintln!("svd_import: note: {}", d);
    }
}
