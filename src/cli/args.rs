//! clap definitions for every command in docs/PLAN.md section 11. Owned by WP10 (skeleton by
//! WP0). Every list command takes `--json` and prints `model.rs` types.

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::model::{AdapterId, HostId, JobId};

#[derive(Debug, Parser)]
#[command(name = "buildwatch", version, about, propagate_version = true)]
pub struct Cli {
    /// Log verbosity for stderr (overridden by RUST_LOG).
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    pub verbose: u8,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Copy, Default, Args)]
pub struct JsonFlag {
    /// Print JSON (model types) instead of a table.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Default, Args)]
pub struct HostFilter {
    /// Only this host.
    #[arg(long = "host", value_name = "H")]
    pub host: Option<HostId>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// One-shot snapshot of every host, then exit.
    Status {
        #[command(flatten)]
        host: HostFilter,
        #[command(flatten)]
        json: JsonFlag,
    },
    /// Configured hosts and reachability.
    #[command(subcommand)]
    Hosts(HostsCmd),
    /// Host catalog from a GitHub catalog repo (read-only).
    #[command(subcommand)]
    Catalog(CatalogCmd),
    /// VMs through their existing tools.
    #[command(subcommand)]
    Vm(VmCmd),
    /// Dispatched builds and verifies.
    #[command(subcommand)]
    Job(JobCmd),
    /// Remote tmux sessions.
    #[command(subcommand)]
    Tmux(TmuxCmd),
    /// Claude Code sessions.
    #[command(subcommand)]
    Claude(ClaudeCmd),
    /// Terminal UI.
    Tui,
    /// Local web UI and JSON API.
    Serve {
        /// Bind address (loopback only in v1).
        #[arg(long, value_name = "ADDR")]
        bind: Option<SocketAddr>,
        /// Bearer token file (required for a non-loopback bind, later).
        #[arg(long, value_name = "F")]
        token_file: Option<PathBuf>,
    },
    /// Web token management.
    #[command(subcommand)]
    Token(TokenCmd),
    /// Configuration.
    #[command(subcommand)]
    Config(ConfigCmd),
    /// Check ssh, the ControlPath dir and tools per host.
    Doctor {
        #[command(flatten)]
        json: JsonFlag,
    },
    /// Developer aids.
    Probe {
        /// Capture scrubbed probe fixtures from host H into DIR.
        #[arg(long, num_args = 2, value_names = ["H", "DIR"], required = true)]
        record: Vec<String>,
        #[command(flatten)]
        json: JsonFlag,
    },
}

#[derive(Debug, Subcommand)]
pub enum HostsCmd {
    List {
        #[command(flatten)]
        json: JsonFlag,
    },
    /// Reachability with timing.
    Check {
        host: Option<HostId>,
        #[command(flatten)]
        json: JsonFlag,
    },
}

#[derive(Debug, Subcommand)]
pub enum CatalogCmd {
    /// Fetch the catalog and suggest hosts.toml entries.
    Sync {
        /// Write hosts.toml (otherwise print the suggestion and diff only).
        #[arg(long)]
        write: bool,
        #[command(flatten)]
        json: JsonFlag,
    },
    /// Show the cached catalog.
    Show {
        #[command(flatten)]
        json: JsonFlag,
    },
}

#[derive(Debug, Clone, Args)]
pub struct VmTarget {
    pub host: HostId,
    pub adapter: AdapterId,
    pub vm: String,
}

#[derive(Debug, Subcommand)]
pub enum VmCmd {
    List {
        #[command(flatten)]
        host: HostFilter,
        #[command(flatten)]
        json: JsonFlag,
    },
    Start {
        #[command(flatten)]
        target: VmTarget,
        #[command(flatten)]
        json: JsonFlag,
    },
    Stop {
        #[command(flatten)]
        target: VmTarget,
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        json: JsonFlag,
    },
    Status {
        #[command(flatten)]
        target: VmTarget,
        #[command(flatten)]
        json: JsonFlag,
    },
}

#[derive(Debug, Subcommand)]
pub enum JobCmd {
    /// Queue RECIPE on host H.
    Run {
        host: HostId,
        recipe: String,
        #[arg(long, value_name = "R")]
        repo: Option<String>,
        /// Follow the log until the job ends.
        #[arg(long)]
        follow: bool,
        #[command(flatten)]
        json: JsonFlag,
    },
    List {
        #[command(flatten)]
        json: JsonFlag,
    },
    Cancel {
        id: JobId,
        #[command(flatten)]
        json: JsonFlag,
    },
    Log {
        id: JobId,
        /// Keep reading until the job ends.
        #[arg(short, long)]
        follow: bool,
        /// Print each chunk as a JSON `LogChunk` line.
        #[command(flatten)]
        json: JsonFlag,
    },
    /// Remove job dirs older than 14 days.
    Prune {
        #[command(flatten)]
        json: JsonFlag,
    },
}

#[derive(Debug, Subcommand)]
pub enum TmuxCmd {
    List {
        #[command(flatten)]
        host: HostFilter,
        /// Include buildwatch's own job sessions (`bw-<job id>`).
        #[arg(long)]
        all: bool,
        #[command(flatten)]
        json: JsonFlag,
    },
    Attach {
        host: HostId,
        session: String,
    },
    Kill {
        host: HostId,
        session: String,
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        json: JsonFlag,
    },
}

#[derive(Debug, Subcommand)]
pub enum ClaudeCmd {
    List {
        #[command(flatten)]
        host: HostFilter,
        #[command(flatten)]
        json: JsonFlag,
    },
    Attach {
        host: HostId,
        pid: u32,
    },
    Kill {
        host: HostId,
        pid: u32,
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        json: JsonFlag,
    },
}

#[derive(Debug, Subcommand)]
pub enum TokenCmd {
    /// Create a 0600 token file with 32 random bytes.
    New {
        #[arg(long, value_name = "F")]
        file: Option<PathBuf>,
        /// Overwrite an existing token file.
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        json: JsonFlag,
    },
}

#[derive(Debug, Subcommand)]
pub enum ConfigCmd {
    /// Parse config and hosts files, check permissions and references.
    Check {
        #[command(flatten)]
        json: JsonFlag,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn clap_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_every_command() {
        let cases: &[&[&str]] = &[
            &["status", "--host", "buildbox", "--json"],
            &["hosts", "list"],
            &["hosts", "check", "mac"],
            &["catalog", "sync", "--write"],
            &["catalog", "show"],
            &["vm", "list", "--host", "mac"],
            &["vm", "start", "mac", "tart", "sequoia"],
            &["vm", "stop", "buildbox", "lin-devvm", "dev1"],
            &["vm", "status", "mac", "win-devvm", "win11"],
            &[
                "job",
                "run",
                "buildbox",
                "verify",
                "--repo",
                "myproject",
                "--follow",
            ],
            &["job", "list", "--json"],
            &["job", "cancel", "20261204-1"],
            &["job", "log", "20261204-1", "-f"],
            &["job", "prune"],
            &["tmux", "list"],
            &["tmux", "list", "--all", "--host", "buildbox"],
            &["vm", "stop", "mac", "tart", "sequoia", "--yes", "--json"],
            &["tmux", "kill", "buildbox", "main", "--yes", "--json"],
            &["tmux", "attach", "buildbox", "main"],
            &["tmux", "kill", "buildbox", "main"],
            &["claude", "list", "--json"],
            &["claude", "attach", "buildbox", "4242"],
            &["claude", "kill", "buildbox", "4242", "--yes"],
            &["tui"],
            &["serve", "--bind", "127.0.0.1:8792"],
            &["token", "new"],
            &["config", "check"],
            &["doctor"],
            &["probe", "--record", "buildbox", "fixtures"],
        ];
        for args in cases {
            let argv = std::iter::once("buildwatch").chain(args.iter().copied());
            if let Err(e) = Cli::try_parse_from(argv) {
                panic!("{args:?}: {e}");
            }
        }
        assert!(Cli::try_parse_from(["buildwatch", "vm", "start", "mac", "destroy", "x"]).is_err());
        assert!(Cli::try_parse_from(["buildwatch", "tmux", "kill", "bad host", "s"]).is_err());
    }
}
