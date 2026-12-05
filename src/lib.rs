//! buildwatch: watch and drive builds, VMs and agent sessions across a few machines over SSH.
//!
//! Module tree and ownership (docs/PLAN.md section 13). WP0 owns this file; later work packages
//! never edit it. A work package that owns a directory with a `mod.rs` it owns (cli, tui, web)
//! may add submodules there; everywhere else the file set below is fixed.
//!
//! | Module | Owner |
//! |---|---|
//! | `model`, `error`, `clock`, `paths`, `fsutil`, `redact`, `core` | WP0 |
//! | `transport` (mod.rs WP0; ssh, quote, fake WP1) | WP0 / WP1 |
//! | `config`, `catalog` (types frozen by WP0, bodies WP2) | WP2 |
//! | `probe` (types.rs WP0; mod.rs, parse_unix.rs WP3; parse_windows.rs WP4) | WP3 / WP4 |
//! | `sessions` (mod.rs WP0; tmux.rs, claude.rs WP5) | WP5 |
//! | `vm` (mod.rs WP0; adapters WP6) | WP6 |
//! | `collector`, `state` | WP7 |
//! | `jobs` (mod.rs WP0; queue, remote, store WP8) | WP8 |
//! | `export` (mod.rs WP0; build_tracker, gantt WP9) | WP9 |
//! | `cli` | WP10 |
//! | `tui` | WP11 |
//! | `web` | WP12 |

pub mod catalog;
pub mod cli;
pub mod clock;
pub mod collector;
pub mod config;
pub mod core;
pub mod error;
pub mod export;
pub mod fsutil;
pub mod jobs;
pub mod model;
pub mod paths;
pub mod probe;
pub mod redact;
pub mod sessions;
pub mod state;
pub mod transport;
pub mod tui;
pub mod vm;
pub mod web;

pub use crate::core::Core;
pub use crate::error::{Error, Result};
