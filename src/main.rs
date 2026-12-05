//! buildwatch binary entry point. Owned by WP0; do not edit in later work packages.
//! All behaviour lives in the library (`buildwatch::cli::main`). See docs/PLAN.md.

fn main() -> std::process::ExitCode {
    buildwatch::cli::main()
}
