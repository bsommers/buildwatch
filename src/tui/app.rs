//! TUI state and key handling. `App::handle_key` is pure: it changes the state and returns the
//! `Effect` (a call into `Core`) the run loop should perform. Destructive effects (kill, VM
//! stop, job cancel) only come out of a confirm dialog.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::data::{SessionItem, ViewData};
use crate::model::{AdapterId, HostId, HostView, JobId, JobRequest, LogChunk, SessionRef, VmOp};

/// The five screens (docs/PLAN.md section 11), switched with `1`-`5`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Overview,
    Host,
    Jobs,
    Vms,
    Sessions,
}

impl Screen {
    pub const ALL: [Screen; 5] = [
        Screen::Overview,
        Screen::Host,
        Screen::Jobs,
        Screen::Vms,
        Screen::Sessions,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Screen::Overview => "Overview",
            Screen::Host => "Host",
            Screen::Jobs => "Jobs",
            Screen::Vms => "VMs",
            Screen::Sessions => "Sessions",
        }
    }

    pub fn index(self) -> usize {
        match self {
            Screen::Overview => 0,
            Screen::Host => 1,
            Screen::Jobs => 2,
            Screen::Vms => 3,
            Screen::Sessions => 4,
        }
    }
}

/// A call into `Core` the run loop performs on behalf of a key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Probe every host now.
    Refresh,
    /// Suspend the terminal and run `ssh -t` (`Core::attach`).
    Attach {
        host: HostId,
        target: SessionRef,
    },
    Kill {
        host: HostId,
        target: SessionRef,
    },
    CancelJob(JobId),
    Vm {
        host: HostId,
        adapter: AdapterId,
        name: String,
        op: VmOp,
    },
    Submit(JobRequest),
}

/// Modal dialog over the current screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dialog {
    /// `y` runs `effect`; `n` or `Esc` drops it.
    Confirm {
        prompt: String,
        effect: Effect,
    },
    NewJob(NewJob),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewJobStage {
    Host,
    Recipe,
    Repo,
}

/// New-job picker: host, then recipe, then repo (or none).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewJob {
    pub stage: NewJobStage,
    pub host: Option<HostId>,
    pub recipe: Option<String>,
    pub options: Vec<String>,
    pub sel: usize,
}

/// Label of the "no repo" choice in the new-job picker.
pub const NO_REPO: &str = "(no repo)";

/// Lines kept in a log pane; older lines are dropped.
pub const LOG_LINES_MAX: usize = 5000;

/// A following job log. Reads continue from each chunk's `next_offset`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogPane {
    pub job: JobId,
    pub lines: Vec<String>,
    /// Text after the last newline.
    pub partial: String,
    pub next_offset: u64,
    pub eof: bool,
    /// Lines scrolled back from the end; 0 follows the tail.
    pub scroll_back: usize,
    pub error: Option<String>,
    /// Lines dropped from the front because of `LOG_LINES_MAX`.
    pub dropped: usize,
}

impl LogPane {
    pub fn new(job: JobId) -> Self {
        Self {
            job,
            lines: Vec::new(),
            partial: String::new(),
            next_offset: 0,
            eof: false,
            scroll_back: 0,
            error: None,
            dropped: 0,
        }
    }

    /// Append a chunk read from `self.next_offset`. A chunk for another offset (a late reply)
    /// is ignored. The next read starts at `chunk.next_offset`, never `offset + data.len()`.
    pub fn apply_chunk(&mut self, chunk: &LogChunk) -> bool {
        if chunk.offset != self.next_offset {
            return false;
        }
        self.error = None;
        let mut parts = chunk.data.split('\n');
        if let Some(first) = parts.next() {
            self.partial.push_str(first);
        }
        for p in parts {
            let line = std::mem::replace(&mut self.partial, p.to_string());
            self.lines.push(line);
        }
        if self.lines.len() > LOG_LINES_MAX {
            let n = self.lines.len() - LOG_LINES_MAX;
            self.lines.drain(..n);
            self.dropped += n;
        }
        self.next_offset = chunk.next_offset.max(chunk.offset);
        self.eof = chunk.eof;
        true
    }

    /// All lines including the unfinished last one.
    pub fn all_lines(&self) -> impl Iterator<Item = &str> {
        let partial = (!self.partial.is_empty()).then_some(self.partial.as_str());
        self.lines.iter().map(String::as_str).chain(partial)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    pub screen: Screen,
    /// Selected row per screen (`Overview` and `Host` share the selected host).
    pub sel: [usize; 5],
    /// Show buildwatch's own `bw-<job id>` tmux sessions.
    pub show_job_sessions: bool,
    pub help: bool,
    pub dialog: Option<Dialog>,
    pub log: Option<LogPane>,
    /// One-line message in the footer (last action result).
    pub status: Option<String>,
    pub quit: bool,
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    pub fn new() -> Self {
        Self {
            screen: Screen::Overview,
            sel: [0; 5],
            show_job_sessions: false,
            help: false,
            dialog: None,
            log: None,
            status: None,
            quit: false,
        }
    }

    /// Selected row on `screen`, clamped to `len` rows.
    pub fn selected(&self, screen: Screen, len: usize) -> usize {
        let i = if screen == Screen::Host {
            self.sel[0]
        } else {
            self.sel[screen.index()]
        };
        i.min(len.saturating_sub(1))
    }

    /// The selected host (Overview row, Host screen).
    pub fn host<'a>(&self, data: &'a ViewData) -> Option<&'a HostView> {
        let n = data.snapshot.hosts.len();
        data.host_at(self.selected(Screen::Host, n))
    }

    fn rows(&self, data: &ViewData) -> usize {
        match self.screen {
            Screen::Overview | Screen::Host => data.snapshot.hosts.len(),
            Screen::Jobs => data.snapshot.jobs.len(),
            Screen::Vms => data.vms().len(),
            Screen::Sessions => data.sessions(self.show_job_sessions).len(),
        }
    }

    fn move_sel(&mut self, data: &ViewData, delta: isize) {
        let len = self.rows(data);
        let slot = if self.screen == Screen::Host {
            0
        } else {
            self.screen.index()
        };
        let cur = self.selected(self.screen, len) as isize;
        let max = len.saturating_sub(1) as isize;
        self.sel[slot] = (cur + delta).clamp(0, max) as usize;
    }

    /// Handle one key. Returns the `Core` call to make, if any.
    pub fn handle_key(&mut self, key: KeyEvent, data: &ViewData) -> Option<Effect> {
        if key.kind != KeyEventKind::Press {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return None;
        }
        if self.help {
            self.help = false;
            return None;
        }
        if self.dialog.is_some() {
            return self.dialog_key(key, data);
        }
        if self.screen == Screen::Jobs && self.log.is_some() && self.log_key(key) {
            return None;
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char(c @ '1'..='5') => {
                self.screen = Screen::ALL[(c as u8 - b'1') as usize];
            }
            KeyCode::Tab => self.screen = Screen::ALL[(self.screen.index() + 1) % 5],
            KeyCode::BackTab => self.screen = Screen::ALL[(self.screen.index() + 4) % 5],
            KeyCode::Char('r') => {
                self.status = Some("refreshing all hosts".into());
                return Some(Effect::Refresh);
            }
            KeyCode::Up => self.move_sel(data, -1),
            KeyCode::Down => self.move_sel(data, 1),
            KeyCode::PageUp => self.move_sel(data, -10),
            KeyCode::PageDown => self.move_sel(data, 10),
            KeyCode::Home => self.move_sel(data, isize::MIN / 2),
            KeyCode::End => self.move_sel(data, isize::MAX / 2),
            _ => return self.screen_key(key, data),
        }
        None
    }

    fn screen_key(&mut self, key: KeyEvent, data: &ViewData) -> Option<Effect> {
        match (self.screen, key.code) {
            (Screen::Overview, KeyCode::Enter) => self.screen = Screen::Host,
            (Screen::Host, KeyCode::Left) => self.move_sel(data, -1),
            (Screen::Host, KeyCode::Right) => self.move_sel(data, 1),
            (Screen::Jobs, KeyCode::Char('n')) => self.open_new_job(data),
            (Screen::Jobs, KeyCode::Char('c')) => self.confirm_cancel(data),
            (Screen::Jobs, KeyCode::Enter) => {
                let jobs = data.jobs();
                if let Some(j) = jobs.get(self.selected(Screen::Jobs, jobs.len())) {
                    self.log = Some(LogPane::new(j.id.clone()));
                }
            }
            (Screen::Vms, KeyCode::Char('s')) => return self.vm_op(data, VmOp::Start),
            (Screen::Vms, KeyCode::Char('x')) => return self.vm_op(data, VmOp::Stop),
            (Screen::Vms, KeyCode::Char('v')) => return self.vm_op(data, VmOp::Status),
            (Screen::Sessions, KeyCode::Char('t')) => {
                self.show_job_sessions = !self.show_job_sessions;
            }
            (Screen::Sessions, KeyCode::Char('a')) => return self.attach(data),
            (Screen::Sessions, KeyCode::Char('k')) => self.confirm_kill(data),
            _ => {}
        }
        None
    }

    /// Keys of the log pane on the Jobs screen. True when consumed.
    fn log_key(&mut self, key: KeyEvent) -> bool {
        let Some(log) = self.log.as_mut() else {
            return false;
        };
        let total = log.lines.len() + usize::from(!log.partial.is_empty());
        match key.code {
            KeyCode::Esc => self.log = None,
            KeyCode::PageUp => log.scroll_back = (log.scroll_back + 10).min(total),
            KeyCode::PageDown => log.scroll_back = log.scroll_back.saturating_sub(10),
            KeyCode::End => log.scroll_back = 0,
            _ => return false,
        }
        true
    }

    fn dialog_key(&mut self, key: KeyEvent, data: &ViewData) -> Option<Effect> {
        let dialog = self.dialog.take()?;
        match dialog {
            Dialog::Confirm { prompt, effect } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => return Some(effect),
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.status = Some("cancelled".into());
                }
                _ => self.dialog = Some(Dialog::Confirm { prompt, effect }),
            },
            Dialog::NewJob(mut nj) => {
                let len = nj.options.len();
                match key.code {
                    KeyCode::Esc => self.status = Some("new job cancelled".into()),
                    KeyCode::Up => {
                        nj.sel = nj.sel.saturating_sub(1);
                        self.dialog = Some(Dialog::NewJob(nj));
                    }
                    KeyCode::Down => {
                        nj.sel = (nj.sel + 1).min(len.saturating_sub(1));
                        self.dialog = Some(Dialog::NewJob(nj));
                    }
                    KeyCode::Enter => return self.new_job_next(nj, data),
                    _ => self.dialog = Some(Dialog::NewJob(nj)),
                }
            }
        }
        None
    }

    fn new_job_next(&mut self, mut nj: NewJob, data: &ViewData) -> Option<Effect> {
        let choice = nj.options.get(nj.sel).cloned()?;
        match nj.stage {
            NewJobStage::Host => {
                let host = HostId::new(choice).ok()?;
                nj.host = Some(host);
                nj.stage = NewJobStage::Recipe;
                nj.options = data.recipes.clone();
                nj.sel = 0;
                self.dialog = Some(Dialog::NewJob(nj));
                None
            }
            NewJobStage::Recipe => {
                let host = nj.host.clone()?;
                nj.recipe = Some(choice);
                nj.stage = NewJobStage::Repo;
                nj.options = std::iter::once(NO_REPO.to_string())
                    .chain(data.repos.get(&host).into_iter().flatten().cloned())
                    .collect();
                nj.sel = 0;
                self.dialog = Some(Dialog::NewJob(nj));
                None
            }
            NewJobStage::Repo => {
                let repo = (choice != NO_REPO).then_some(choice);
                let req = JobRequest {
                    host: nj.host?,
                    recipe: nj.recipe?,
                    repo,
                };
                self.status = Some(format!("submitting {} on {}", req.recipe, req.host));
                Some(Effect::Submit(req))
            }
        }
    }

    fn open_new_job(&mut self, data: &ViewData) {
        if data.recipes.is_empty() {
            self.status = Some("no recipes configured".into());
            return;
        }
        let options: Vec<String> = data
            .hosts()
            .iter()
            .filter(|h| !h.monitor_only)
            .map(|h| h.id.to_string())
            .collect();
        if options.is_empty() {
            self.status = Some("no host accepts jobs (all monitor-only)".into());
            return;
        }
        // Preselect the host of the selected job, if it is offered.
        let jobs = data.jobs();
        let cur = jobs
            .get(self.selected(Screen::Jobs, jobs.len()))
            .map(|j| j.host.to_string());
        let sel = cur
            .and_then(|h| options.iter().position(|o| *o == h))
            .unwrap_or(0);
        self.dialog = Some(Dialog::NewJob(NewJob {
            stage: NewJobStage::Host,
            host: None,
            recipe: None,
            options,
            sel,
        }));
    }

    fn confirm_cancel(&mut self, data: &ViewData) {
        let jobs = data.jobs();
        let Some(j) = jobs.get(self.selected(Screen::Jobs, jobs.len())) else {
            return;
        };
        if j.state.is_terminal() {
            self.status = Some(format!("job {} has already ended", j.id));
            return;
        }
        self.dialog = Some(Dialog::Confirm {
            prompt: format!("Cancel job {} ({} on {})?", j.id, j.recipe, j.host),
            effect: Effect::CancelJob(j.id.clone()),
        });
    }

    fn vm_op(&mut self, data: &ViewData, op: VmOp) -> Option<Effect> {
        let vms = data.vms();
        let row = vms.get(self.selected(Screen::Vms, vms.len()))?;
        let (host, vm) = (row.host, row.vm);
        let allowed = match op {
            VmOp::Start => vm.caps.start,
            VmOp::Stop => vm.caps.stop,
            VmOp::Status => vm.caps.status,
        };
        if !allowed {
            self.status = Some(format!(
                "{} {}: {} not offered",
                vm.adapter,
                vm.name,
                op.as_str()
            ));
            return None;
        }
        if op != VmOp::Status && host.monitor_only {
            self.status = Some(format!("host {} is monitor-only", host.id));
            return None;
        }
        let effect = Effect::Vm {
            host: host.id.clone(),
            adapter: vm.adapter,
            name: vm.name.clone(),
            op,
        };
        if op == VmOp::Stop {
            self.dialog = Some(Dialog::Confirm {
                prompt: format!("Stop VM {} ({}) on {}?", vm.name, vm.adapter, host.id),
                effect,
            });
            return None;
        }
        self.status = Some(format!("{} {} on {}", op.as_str(), vm.name, host.id));
        Some(effect)
    }

    /// The selected session as (host, target, label).
    fn session_target(&self, data: &ViewData) -> Option<(HostId, SessionRef, String, bool)> {
        let rows = data.sessions(self.show_job_sessions);
        let row = rows.get(self.selected(Screen::Sessions, rows.len()))?;
        let host = row.host.id.clone();
        Some(match row.item {
            SessionItem::Tmux(s) => (
                host,
                SessionRef::Tmux {
                    name: s.name.clone(),
                },
                format!("tmux session {}", s.name),
                true,
            ),
            SessionItem::Claude(s) => (
                host,
                SessionRef::Claude { pid: s.pid },
                format!("Claude session pid {}", s.pid),
                s.tmux.is_some(),
            ),
        })
    }

    fn attach(&mut self, data: &ViewData) -> Option<Effect> {
        let (host, target, label, attachable) = self.session_target(data)?;
        if !attachable {
            self.status = Some(format!("{label} is not in tmux; cannot attach"));
            return None;
        }
        if data
            .snapshot
            .hosts
            .get(&host)
            .is_some_and(|h| h.monitor_only)
        {
            self.status = Some(format!("host {host} is monitor-only"));
            return None;
        }
        Some(Effect::Attach { host, target })
    }

    fn confirm_kill(&mut self, data: &ViewData) {
        let Some((host, target, label, _)) = self.session_target(data) else {
            return;
        };
        if data
            .snapshot
            .hosts
            .get(&host)
            .is_some_and(|h| h.monitor_only)
        {
            self.status = Some(format!("host {host} is monitor-only"));
            return;
        }
        self.dialog = Some(Dialog::Confirm {
            prompt: format!("Kill {label} on {host}?"),
            effect: Effect::Kill { host, target },
        });
    }
}
