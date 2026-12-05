//! Command-line front end (docs/PLAN.md section 11). Owned by WP10.
//!
//! `main.rs` calls `cli::main()`. Every command goes through `Core` (one-shots never call
//! `start_background` or `client_attached`); `tui` and `serve` hand an `Arc<Core>` to their
//! front ends. Commands that must work with a broken config (`config check`, `token new`,
//! `catalog show`) run without loading `Core`. Output goes through a [`Console`], so tests can
//! drive [`exec`] with a `Core` built on `FakeTransport` and capture stdout, stderr and prompts.
//!
//! Exit codes: 0 ok, 1 action failed, 2 usage or config error, 3 host unreachable.

pub mod args;
mod exec;
pub mod render;

use std::io::{BufRead, IsTerminal, Write};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;

use crate::core::Core;
use crate::error::{Error, Result};
use crate::paths::Paths;
pub use args::Cli;
use args::Command;
pub use exec::{exec, exec_local};

/// Where command output, warnings and confirmations go.
pub trait Console: Send {
    fn out(&mut self) -> &mut dyn Write;
    fn err(&mut self) -> &mut dyn Write;
    /// Ask a yes/no question; `Err` when nobody can answer (not a terminal).
    fn confirm(&mut self, prompt: &str) -> Result<bool>;
    /// Pause between log polls while following (2 s in production).
    fn follow_interval(&self) -> Duration {
        Duration::from_secs(2)
    }
}

/// The process's stdout / stderr; confirms on a terminal stdin only.
#[derive(Debug)]
pub struct StdConsole {
    out: std::io::Stdout,
    err: std::io::Stderr,
}

impl Default for StdConsole {
    fn default() -> Self {
        Self {
            out: std::io::stdout(),
            err: std::io::stderr(),
        }
    }
}

impl Console for StdConsole {
    fn out(&mut self) -> &mut dyn Write {
        &mut self.out
    }

    fn err(&mut self) -> &mut dyn Write {
        &mut self.err
    }

    fn confirm(&mut self, prompt: &str) -> Result<bool> {
        let stdin = std::io::stdin();
        if !stdin.is_terminal() {
            return Err(Error::Usage(format!(
                "{prompt}: stdin is not a terminal; pass --yes to confirm"
            )));
        }
        write!(self.err, "{prompt} [y/N] ")?;
        self.err.flush()?;
        let mut line = String::new();
        stdin.lock().read_line(&mut line)?;
        Ok(matches!(line.trim(), "y" | "Y" | "yes" | "YES" | "Yes"))
    }
}

/// In-memory console for tests: captured output, a scripted answer (`None` = not a terminal).
#[derive(Debug, Default)]
pub struct BufConsole {
    pub out: Vec<u8>,
    pub err: Vec<u8>,
    pub answer: Option<bool>,
    pub prompts: Vec<String>,
}

impl BufConsole {
    pub fn out_str(&self) -> String {
        String::from_utf8_lossy(&self.out).into_owned()
    }

    pub fn err_str(&self) -> String {
        String::from_utf8_lossy(&self.err).into_owned()
    }
}

impl Console for BufConsole {
    fn out(&mut self) -> &mut dyn Write {
        &mut self.out
    }

    fn err(&mut self) -> &mut dyn Write {
        &mut self.err
    }

    fn confirm(&mut self, prompt: &str) -> Result<bool> {
        self.prompts.push(prompt.to_string());
        self.answer.ok_or_else(|| {
            Error::Usage(format!(
                "{prompt}: stdin is not a terminal; pass --yes to confirm"
            ))
        })
    }

    fn follow_interval(&self) -> Duration {
        Duration::from_millis(1)
    }
}

/// Process entry point: parse args, set up logging, run, map errors to exit codes.
pub fn main() -> ExitCode {
    let cli = Cli::parse();
    init_tracing(cli.verbose);
    match run(cli) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("buildwatch: {e}");
            ExitCode::from(e.exit_code())
        }
    }
}

fn init_tracing(verbose: u8) {
    let default = match verbose {
        0 => "buildwatch=warn",
        1 => "buildwatch=info",
        _ => "buildwatch=debug",
    };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
}

/// Run one parsed command; returns the exit code.
pub fn run(cli: Cli) -> Result<u8> {
    let mut con = StdConsole::default();
    let paths = Paths::from_env()?;
    if let Some(r) = exec_local(&paths, &cli.command, &mut con) {
        return r;
    }
    let rt = runtime()?;
    match cli.command {
        Command::Tui => {
            let core = Arc::new(Core::load()?);
            let _guard = rt.enter();
            crate::tui::run(core)?;
            Ok(0)
        }
        Command::Serve { bind, token_file } => {
            let core = Arc::new(Core::load()?);
            let bind = bind.unwrap_or(core.config().web.bind);
            let token_file = match token_file {
                Some(f) => Some(f),
                None => match &core.config().web.token_file {
                    Some(f) => Some(crate::paths::expand_local_tilde(f)?),
                    None => None,
                },
            };
            rt.block_on(crate::web::serve(core, bind, token_file))?;
            Ok(0)
        }
        cmd => rt.block_on(async {
            let core = Core::load()?;
            exec(&core, cmd, &mut con).await
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buf_console_without_answer_refuses() {
        let mut c = BufConsole::default();
        let e = c.confirm("kill x?").unwrap_err();
        assert_eq!(e.exit_code(), 2);
        c.answer = Some(true);
        assert!(c.confirm("kill x?").unwrap());
        assert_eq!(c.prompts.len(), 2);
    }
}
