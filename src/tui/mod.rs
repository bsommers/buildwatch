//! Terminal UI (docs/PLAN.md section 11): five screens switched with `1`-`5`, `?` help, `q` quit.
//! Owned by WP11.
//!
//! - `data`: `ViewData` (snapshot, freshness, pickers) and the row lists screens select from.
//! - `app`: state and pure key handling, producing `Effect`s (calls into `Core`).
//! - `view`: drawing, ASCII only.
//! - this file: the terminal, the event loop and effect execution.
//!
//! The TUI is a long-running owner: it calls `Core::start_background` (refused unless this
//! process owns the job index) and holds a `Core::client_attached` guard for its lifetime, so
//! polling continues while it runs. It redraws on `Core::subscribe` events and re-reads the
//! snapshot at least once a second so freshness ages without events.

pub mod app;
pub mod data;
pub mod view;

use std::io::Stdout;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event as TermEvent};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::broadcast::error::TryRecvError;

use crate::core::Core;
use crate::error::{Error, Result};
use crate::model::{JobId, LogChunk, VmActionResult};
pub use app::{App, Effect, Screen};
pub use data::ViewData;

/// How often the snapshot is re-read without events.
const DATA_TICK: Duration = Duration::from_secs(1);
/// How often a following log pane reads the next chunk.
const LOG_TICK: Duration = Duration::from_secs(2);
/// Key poll timeout (also the redraw latency for background results).
const INPUT_POLL: Duration = Duration::from_millis(200);
/// Upper bound for one snapshot read.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(5);

type Term = Terminal<CrosstermBackend<Stdout>>;

/// Run the TUI until the user quits. Starts `core.start_background()`; suspends the terminal
/// around `core.attach(...)`. Works with no tokio runtime (it builds one) or inside a
/// multi-thread runtime; a current-thread runtime is refused.
pub fn run(core: Arc<Core>) -> Result<()> {
    match Handle::try_current() {
        Ok(h) if h.runtime_flavor() == RuntimeFlavor::CurrentThread => Err(Error::Other(
            "the TUI needs a multi-thread tokio runtime (or none)".into(),
        )),
        Ok(h) => tokio::task::block_in_place(|| run_on(core, h)),
        Err(_) => {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            let h = rt.handle().clone();
            let r = run_on(core, h);
            rt.shutdown_timeout(Duration::from_secs(3));
            r
        }
    }
}

/// Results of background work, delivered to the UI loop.
#[derive(Debug)]
enum Outcome {
    Status(String),
    /// Data changed (an action finished); re-read the snapshot.
    Dirty,
    Log(JobId, std::result::Result<LogChunk, String>),
}

fn run_on(core: Arc<Core>, rt: Handle) -> Result<()> {
    let _client = core.client_attached();
    let handles = {
        let _enter = rt.enter();
        core.start_background()?
    };
    let mut events = core.subscribe();

    let r = TerminalGuard::enter().and_then(|mut term| {
        let r = event_loop(&core, &rt, &mut term, &mut events);
        term.leave();
        r
    });

    core.shutdown();
    let joined = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(3), futures::future::join_all(handles)).await
    });
    if joined.is_err() {
        tracing::debug!("background tasks did not stop within 3 s");
    }
    r
}

fn event_loop(
    core: &Arc<Core>,
    rt: &Handle,
    term: &mut TerminalGuard,
    events: &mut tokio::sync::broadcast::Receiver<crate::model::Event>,
) -> Result<()> {
    let (tx, rx) = mpsc::channel::<Outcome>();
    let mut app = App::new();
    let mut data = load(core, rt).unwrap_or_default();
    let mut last_load = Instant::now();
    let mut dirty = false;
    let mut log = LogFollow::default();

    loop {
        if dirty || last_load.elapsed() >= DATA_TICK {
            match load(core, rt) {
                Ok(d) => data = d,
                Err(e) => app.status = Some(format!("snapshot: {e}")),
            }
            last_load = Instant::now();
            dirty = false;
        }
        term.draw(&app, &data)?;

        if event::poll(INPUT_POLL)?
            && let TermEvent::Key(key) = event::read()?
            && let Some(effect) = app.handle_key(key, &data)
        {
            if let Effect::Attach { host, target } = effect {
                term.suspend();
                let r = core.attach(&host, &target);
                term.resume()?;
                app.status = Some(match r {
                    Ok(st) => format!("detached from {host} ({st})"),
                    Err(e) => format!("attach failed: {e}"),
                });
                dirty = true;
            } else {
                spawn_effect(core, rt, &tx, effect);
            }
        }
        if app.quit {
            return Ok(());
        }

        while let Ok(_) | Err(TryRecvError::Lagged(_)) = events.try_recv() {
            dirty = true;
        }
        while let Ok(o) = rx.try_recv() {
            match o {
                Outcome::Status(s) => app.status = Some(s),
                Outcome::Dirty => dirty = true,
                Outcome::Log(job, r) => log.done(&mut app, job, r),
            }
        }
        log.tick(&app, core, rt, &tx);
    }
}

/// Follows the open log pane: one read in flight, every `LOG_TICK`, at once while behind.
#[derive(Default)]
struct LogFollow {
    job: Option<JobId>,
    inflight: bool,
    last: Option<Instant>,
}

impl LogFollow {
    fn done(&mut self, app: &mut App, job: JobId, r: std::result::Result<LogChunk, String>) {
        if self.job.as_ref() == Some(&job) {
            self.inflight = false;
        }
        let Some(pane) = app.log.as_mut().filter(|p| p.job == job) else {
            return;
        };
        match r {
            Ok(chunk) => {
                let progressed = chunk.next_offset > chunk.offset;
                if pane.apply_chunk(&chunk) && progressed && !pane.eof {
                    // More may be waiting: read again without the tick delay.
                    self.last = None;
                }
            }
            Err(e) => pane.error = Some(e),
        }
    }

    fn tick(&mut self, app: &App, core: &Arc<Core>, rt: &Handle, tx: &mpsc::Sender<Outcome>) {
        let open = app
            .log
            .as_ref()
            .map(|p| (p.job.clone(), p.next_offset, p.eof));
        if open.as_ref().map(|o| &o.0) != self.job.as_ref() {
            *self = Self {
                job: open.as_ref().map(|o| o.0.clone()),
                ..Self::default()
            };
        }
        let Some((job, offset, eof)) = open else {
            return;
        };
        if eof || self.inflight || self.last.is_some_and(|t| t.elapsed() < LOG_TICK) {
            return;
        }
        self.inflight = true;
        self.last = Some(Instant::now());
        let (core, tx) = (core.clone(), tx.clone());
        rt.spawn(async move {
            let r = core.job_log(&job, offset).await.map_err(|e| e.to_string());
            let _ = tx.send(Outcome::Log(job, r));
        });
    }
}

fn load(core: &Core, rt: &Handle) -> Result<ViewData> {
    rt.block_on(async {
        tokio::time::timeout(SNAPSHOT_TIMEOUT, ViewData::from_core(core))
            .await
            .map_err(|_| Error::Other("snapshot timed out".into()))?
    })
}

/// Run a non-interactive effect in the background; its result comes back as a status line.
fn spawn_effect(core: &Arc<Core>, rt: &Handle, tx: &mpsc::Sender<Outcome>, effect: Effect) {
    let (core, tx) = (core.clone(), tx.clone());
    rt.spawn(async move {
        let msg = run_effect(&core, effect).await;
        let _ = tx.send(Outcome::Status(msg));
        let _ = tx.send(Outcome::Dirty);
    });
}

/// Perform one non-interactive effect against `core`; returns the status line to show.
/// (`Attach` needs the terminal and is run by the event loop itself.)
pub async fn run_effect(core: &Core, effect: Effect) -> String {
    match effect {
        Effect::Refresh => match core.refresh(None).await {
            Ok(()) => "refreshed".into(),
            Err(e) => format!("refresh failed: {e}"),
        },
        Effect::Attach { host, .. } => format!("attach to {host} needs the terminal"),
        Effect::Kill { host, target } => match core.kill_session(&host, &target).await {
            Ok(r) if r.ok => format!("killed on {host}: {}", r.message),
            Ok(r) => format!("kill on {host} incomplete: {}", r.message),
            Err(e) => format!("kill failed: {e}"),
        },
        Effect::CancelJob(id) => match core.cancel_job(&id).await {
            Ok(j) => format!("job {id}: {}", view::job_marker(&j)),
            Err(e) => format!("cancel failed: {e}"),
        },
        Effect::Vm {
            host,
            adapter,
            name,
            op,
        } => match core.vm_action(&host, adapter, &name, op).await {
            Ok(VmActionResult::Report(r)) => format!("{name}: {}", r.message),
            Ok(VmActionResult::Job(j)) => format!("{} {name}: queued job {}", op.as_str(), j.id),
            Err(e) => format!("{} {name} failed: {e}", op.as_str()),
        },
        Effect::Submit(req) => match core.submit_job(req).await {
            Ok(j) => format!("queued job {} ({} on {})", j.id, j.recipe, j.host),
            Err(e) => format!("submit failed: {e}"),
        },
    }
}

/// Raw mode + alternate screen, restored on drop (and on panic, via the hook in `enter`).
struct TerminalGuard {
    term: Option<Term>,
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(
        std::io::stdout(),
        LeaveAlternateScreen,
        crossterm::cursor::Show
    );
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            prev(info);
        }));
        let mut g = Self { term: None };
        g.resume()?;
        Ok(g)
    }

    /// (Re)enter raw mode and the alternate screen, with a fully redrawn frame.
    fn resume(&mut self) -> Result<()> {
        enable_raw_mode()?;
        execute!(std::io::stdout(), EnterAlternateScreen)?;
        let mut t = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
        t.clear()?;
        self.term = Some(t);
        Ok(())
    }

    /// Give the terminal back to the shell (before `ssh -t`, and on exit).
    fn suspend(&mut self) {
        if let Some(mut t) = self.term.take() {
            let _ = t.show_cursor();
        }
        restore_terminal();
    }

    fn leave(&mut self) {
        self.suspend();
    }

    fn draw(&mut self, app: &App, data: &ViewData) -> Result<()> {
        if let Some(t) = self.term.as_mut() {
            t.draw(|f| view::draw(f, app, data))?;
        }
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if self.term.is_some() {
            self.suspend();
        }
    }
}
