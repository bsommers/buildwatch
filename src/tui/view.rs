//! Drawing. Everything on screen is plain ASCII (borders, markers, selection) so it reads in
//! any font: `[x]` ok/up, `[~]` in progress, `[!]` down/failed, `[?]` unknown, `[-]` stopped,
//! `[.]` queued. Section freshness is spelled out (`[stale]`, `[unknown]`).

use std::time::Duration;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::border;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Clear, Paragraph, Row, Table, TableState};

use super::app::{App, Dialog, NewJobStage, Screen};
use super::data::{SessionItem, ViewData};
use crate::model::{
    BuildKind, Freshness, HostView, Job, JobState, Metrics, Reach, Section, Timestamp, VmState,
};

/// ASCII box borders.
pub const ASCII_BORDER: border::Set<'static> = border::Set {
    top_left: "+",
    top_right: "+",
    bottom_left: "+",
    bottom_right: "+",
    vertical_left: "|",
    vertical_right: "|",
    horizontal_top: "-",
    horizontal_bottom: "-",
};

const SEL_SYMBOL: &str = "> ";

fn block(title: impl Into<String>) -> Block<'static> {
    Block::bordered()
        .border_set(ASCII_BORDER)
        .title(Line::from(format!(" {} ", title.into())))
}

fn sel_style() -> Style {
    Style::new().add_modifier(Modifier::REVERSED)
}

fn header_style() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

// ----- markers -----------------------------------------------------------------------------

pub fn reach_marker(r: &Reach) -> &'static str {
    match r {
        Reach::Up { .. } => "[x] up",
        Reach::Down { .. } => "[!] down",
        Reach::Unknown => "[?] unknown",
    }
}

pub fn job_marker(j: &Job) -> &'static str {
    match j.state {
        JobState::Queued => "[.] queued",
        JobState::Starting => "[~] starting",
        JobState::Running if j.waiting_for_lock => "[~] wait lock",
        JobState::Running => "[~] running",
        JobState::Succeeded => "[x] ok",
        JobState::Failed => "[!] failed",
        JobState::Cancelling => "[~] cancelling",
        JobState::Cancelled => "[-] cancelled",
        JobState::Lost => "[?] lost",
    }
}

pub fn vm_marker(s: VmState) -> &'static str {
    match s {
        VmState::Running => "[x] running",
        VmState::Stopped => "[-] stopped",
        VmState::Starting => "[~] starting",
        VmState::Stopping => "[~] stopping",
        VmState::Paused => "[-] paused",
        VmState::Unknown => "[?] unknown",
    }
}

/// Section title suffix for a freshness state.
pub fn fresh_tag(f: Freshness) -> &'static str {
    match f {
        Freshness::Fresh => "",
        Freshness::Stale => " [stale]",
        Freshness::Unknown => " [unknown]",
    }
}

pub fn fresh_word(f: Freshness) -> &'static str {
    match f {
        Freshness::Fresh => "fresh",
        Freshness::Stale => "stale",
        Freshness::Unknown => "unknown",
    }
}

fn marker_color(s: &str) -> Color {
    match s.get(..3) {
        Some("[x]") => Color::Green,
        Some("[!]") => Color::Red,
        Some("[~]") => Color::Yellow,
        Some("[?]") => Color::Magenta,
        _ => Color::Reset,
    }
}

fn fresh_color(f: Freshness) -> Color {
    match f {
        Freshness::Fresh => Color::Reset,
        Freshness::Stale => Color::Yellow,
        Freshness::Unknown => Color::Magenta,
    }
}

// ----- formatting --------------------------------------------------------------------------

/// `12s`, `5m`, `3h`, `2d`.
pub fn fmt_age(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86_400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    }
}

fn age(now: Timestamp, then: Timestamp) -> String {
    fmt_age(now.since(then))
}

const GIB: f64 = (1u64 << 30) as f64;

fn gib(b: u64) -> String {
    format!("{:.1}", b as f64 / GIB)
}

fn mem_str(m: &Metrics) -> String {
    let used = m.mem_total.saturating_sub(m.mem_avail);
    format!("{}/{}G", gib(used), gib(m.mem_total))
}

fn pct_used(total: u64, avail: u64) -> u64 {
    if total == 0 {
        return 0;
    }
    total.saturating_sub(avail).saturating_mul(100) / total
}

/// Fullest disk, `87% /home`.
fn disk_str(m: &Metrics) -> String {
    m.disks
        .iter()
        .max_by_key(|d| pct_used(d.total, d.avail))
        .map(|d| format!("{}% {}", pct_used(d.total, d.avail), d.mount))
        .unwrap_or_else(|| "-".into())
}

fn metric<T>(s: &Section<T>, f: impl Fn(&T) -> String) -> String {
    s.value.as_ref().map_or_else(|| "-".into(), f)
}

/// Worst freshness of a host's sections.
fn worst(h: &crate::state::HostFreshness) -> Freshness {
    let all = [h.metrics, h.builds, h.tmux, h.claude, h.vms];
    if all.contains(&Freshness::Unknown) {
        Freshness::Unknown
    } else if all.contains(&Freshness::Stale) {
        Freshness::Stale
    } else {
        Freshness::Fresh
    }
}

fn cell_marker(s: &'static str) -> Span<'static> {
    Span::styled(s, Style::new().fg(marker_color(s)))
}

// ----- frame -------------------------------------------------------------------------------

/// Draw one frame.
pub fn draw(f: &mut Frame, app: &App, data: &ViewData) {
    let [tabs, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(f.area());
    draw_tabs(f, tabs, app, data);
    match app.screen {
        Screen::Overview => draw_overview(f, body, app, data),
        Screen::Host => draw_host(f, body, app, data),
        Screen::Jobs => draw_jobs(f, body, app, data),
        Screen::Vms => draw_vms(f, body, app, data),
        Screen::Sessions => draw_sessions(f, body, app, data),
    }
    draw_footer(f, footer, app, data);
    if let Some(d) = &app.dialog {
        draw_dialog(f, d);
    }
    if app.help {
        draw_help(f);
    }
}

/// Render to plain text (one line per row, trailing spaces trimmed). For snapshot tests.
pub fn render_text(app: &App, data: &ViewData, width: u16, height: u16) -> String {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut term = ratatui::Terminal::new(backend).expect("test backend");
    term.draw(|f| draw(f, app, data)).expect("draw");
    let buf = term.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        let mut line = String::new();
        for x in 0..buf.area.width {
            line.push_str(buf[(x, y)].symbol());
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn draw_tabs(f: &mut Frame, area: Rect, app: &App, data: &ViewData) {
    let mut spans = vec![Span::styled("buildwatch ", header_style())];
    for s in Screen::ALL {
        let label = format!("{} {}", s.index() + 1, s.title());
        if s == app.screen {
            spans.push(Span::styled(format!("[{label}]"), sel_style()));
        } else {
            spans.push(Span::raw(format!(" {label} ")));
        }
        spans.push(Span::raw(" "));
    }
    if data.polling_paused {
        spans.push(Span::styled(
            " polling paused",
            Style::new().fg(Color::Yellow),
        ));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_footer(f: &mut Frame, area: Rect, app: &App, _data: &ViewData) {
    let hints = match app.screen {
        Screen::Overview => "Enter host  r refresh",
        Screen::Host => "<- -> host  r refresh",
        Screen::Jobs if app.log.is_some() => "PgUp/PgDn scroll  End follow  Esc close log",
        Screen::Jobs => "n new  c cancel  Enter log",
        Screen::Vms => "s start  x stop  v status",
        Screen::Sessions => "a attach  k kill  t job sessions",
    };
    let mut spans = vec![Span::raw(format!("{hints}  ? help  q quit"))];
    if let Some(s) = &app.status {
        spans.push(Span::raw("  | "));
        spans.push(Span::styled(s.clone(), Style::new().fg(Color::Cyan)));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn table_state(sel: usize, len: usize) -> TableState {
    TableState::default().with_selected((len > 0).then_some(sel))
}

fn draw_table(
    f: &mut Frame,
    area: Rect,
    title: String,
    header: &[&'static str],
    widths: &[Constraint],
    rows: Vec<Row<'static>>,
    sel: Option<usize>,
) {
    let len = rows.len();
    let header = Row::new(header.iter().copied()).style(header_style());
    let table = Table::new(rows, widths.iter().copied())
        .header(header)
        .block(block(title))
        .column_spacing(1)
        .row_highlight_style(sel_style())
        .highlight_symbol(SEL_SYMBOL);
    match sel {
        Some(i) => f.render_stateful_widget(table, area, &mut table_state(i, len)),
        None => f.render_widget(table, area),
    }
}

// ----- 1 overview --------------------------------------------------------------------------

fn draw_overview(f: &mut Frame, area: Rect, app: &App, data: &ViewData) {
    let hosts = data.hosts();
    let rows = hosts
        .iter()
        .map(|h| {
            let fr = data.fresh(&h.id);
            let m = &h.metrics;
            let rtt = match h.reach {
                Reach::Up { rtt_ms } => format!("{rtt_ms}ms"),
                _ => "-".into(),
            };
            let vms = h.vms.value.as_ref().map_or_else(
                || "-".into(),
                |v| {
                    let up = v.iter().filter(|x| x.state == VmState::Running).count();
                    format!("{up}/{}", v.len())
                },
            );
            let claude = metric(&h.claude, |c| c.len().to_string());
            let w = worst(&fr);
            let mut name = h.id.to_string();
            if h.monitor_only {
                name.push_str(" (ro)");
            }
            Row::new(vec![
                Line::from(name),
                Line::from(cell_marker(reach_marker(&h.reach))),
                Line::from(rtt),
                Line::from(metric(m, |m| format!("{:.2}/{}", m.load[0], m.cpus))),
                Line::from(metric(m, mem_str)),
                Line::from(metric(m, disk_str)),
                Line::from(vms),
                Line::from(data.active_jobs(&h.id).to_string()),
                Line::from(claude),
                Line::from(Span::styled(fresh_word(w), Style::new().fg(fresh_color(w)))),
            ])
        })
        .collect();
    draw_table(
        f,
        area,
        format!("Hosts ({})", hosts.len()),
        &[
            "Host", "Reach", "RTT", "Load", "Mem", "Disk", "VMs", "Jobs", "Claude", "Data",
        ],
        &[
            Constraint::Length(14),
            Constraint::Length(11),
            Constraint::Length(6),
            Constraint::Length(9),
            Constraint::Length(12),
            Constraint::Length(12),
            Constraint::Length(5),
            Constraint::Length(4),
            Constraint::Length(6),
            Constraint::Length(7),
        ],
        rows,
        Some(app.selected(Screen::Overview, hosts.len())),
    );
}

// ----- 2 host ------------------------------------------------------------------------------

fn section_title<T>(name: &str, s: &Section<T>, fresh: Freshness, now: Timestamp) -> String {
    let seen = s
        .observed_at
        .map(|t| format!(", {} ago", age(now, t)))
        .unwrap_or_default();
    let err = if s.error.is_some() { " [error]" } else { "" };
    format!("{name}{}{err}{seen}", fresh_tag(fresh))
}

/// Placeholder line for a section with no rows.
fn empty_line<T>(s: &Section<T>) -> String {
    match (&s.value, &s.error) {
        (_, Some(e)) => format!("error: {e}"),
        (None, None) => "no data yet".into(),
        (Some(_), None) => "none".into(),
    }
}

fn draw_host(f: &mut Frame, area: Rect, app: &App, data: &ViewData) {
    let Some(h) = app.host(data) else {
        f.render_widget(
            Paragraph::new("no hosts configured").block(block("Host")),
            area,
        );
        return;
    };
    let now = data.now();
    let fr = data.fresh(&h.id);
    let [head, metrics, builds, vms, sess] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(5),
        Constraint::Min(4),
        Constraint::Min(4),
        Constraint::Min(4),
    ])
    .areas(area);

    let mut head_spans = vec![
        Span::styled(format!("{} ", h.id), header_style()),
        Span::raw(format!("({:?}) ", h.os).to_lowercase()),
        cell_marker(reach_marker(&h.reach)),
    ];
    match &h.reach {
        Reach::Up { rtt_ms } => head_spans.push(Span::raw(format!(" {rtt_ms}ms"))),
        Reach::Down {
            since,
            error,
            next_try,
        } => head_spans.push(Span::raw(format!(
            " for {}: {error} (retry in {})",
            age(now, *since),
            fmt_age(next_try.since(now))
        ))),
        Reach::Unknown => {}
    }
    if h.monitor_only {
        head_spans.push(Span::raw("  monitor-only"));
    }
    f.render_widget(Paragraph::new(Line::from(head_spans)), head);

    let mtext: Text = match &h.metrics.value {
        Some(m) => {
            let mut lines = vec![
                Line::from(format!(
                    "load {:.2} {:.2} {:.2} on {} cpus   mem {} used",
                    m.load[0],
                    m.load[1],
                    m.load[2],
                    m.cpus,
                    mem_str(m)
                )),
                Line::from(
                    m.disks
                        .iter()
                        .map(|d| {
                            format!(
                                "{} {}% of {}G",
                                d.mount,
                                pct_used(d.total, d.avail),
                                gib(d.total)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("   "),
                ),
            ];
            if let Some(e) = &h.metrics.error {
                lines.push(Line::from(format!("error: {e}")));
            }
            lines.into()
        }
        None => Line::from(empty_line(&h.metrics)).into(),
    };
    f.render_widget(
        Paragraph::new(mtext).block(block(section_title("Metrics", &h.metrics, fr.metrics, now))),
        metrics,
    );

    let build_rows: Vec<Row> = h
        .builds
        .value
        .iter()
        .flatten()
        .map(|b| {
            let kind = match b.kind {
                BuildKind::Cargo => "cargo",
                BuildKind::Verify => "verify",
                BuildKind::Flock => "flock",
                BuildKind::Script => "script",
            };
            Row::new(vec![
                kind.to_string(),
                b.pid.to_string(),
                fmt_age(Duration::from_secs(b.elapsed_s)),
                b.summary.clone(),
            ])
        })
        .collect();
    sub_table(
        f,
        builds,
        section_title("Builds", &h.builds, fr.builds, now),
        &["Kind", "Pid", "Time", "Command"],
        &[
            Constraint::Length(6),
            Constraint::Length(7),
            Constraint::Length(5),
            Constraint::Min(10),
        ],
        build_rows,
        &empty_line(&h.builds),
    );

    let vm_rows: Vec<Row> = h
        .vms
        .value
        .iter()
        .flatten()
        .map(|v| {
            Row::new(vec![
                Line::from(v.adapter.to_string()),
                Line::from(v.name.clone()),
                Line::from(cell_marker(vm_marker(v.state))),
                Line::from(v.detail.clone().unwrap_or_default()),
            ])
        })
        .collect();
    sub_table(
        f,
        vms,
        section_title("VMs", &h.vms, fr.vms, now),
        &["Adapter", "Name", "State", "Detail"],
        &[
            Constraint::Length(14),
            Constraint::Length(16),
            Constraint::Length(12),
            Constraint::Min(10),
        ],
        vm_rows,
        &empty_line(&h.vms),
    );

    let [tmux, claude] =
        Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)]).areas(sess);
    let tmux_rows: Vec<Row> = h
        .tmux
        .value
        .iter()
        .flatten()
        .filter(|s| app.show_job_sessions || !crate::sessions::tmux::is_job_session(&s.name))
        .map(|s| {
            Row::new(vec![
                s.name.clone(),
                format!("{}w", s.windows),
                if s.attached { "attached" } else { "detached" }.to_string(),
            ])
        })
        .collect();
    sub_table(
        f,
        tmux,
        section_title("tmux", &h.tmux, fr.tmux, now),
        &["Name", "Win", "State"],
        &[
            Constraint::Min(8),
            Constraint::Length(4),
            Constraint::Length(9),
        ],
        tmux_rows,
        &empty_line(&h.tmux),
    );
    let claude_rows: Vec<Row> = h
        .claude
        .value
        .iter()
        .flatten()
        .map(|c| {
            Row::new(vec![
                c.pid.to_string(),
                c.name.clone().unwrap_or_else(|| short_id(&c.session_id)),
                c.status.clone().unwrap_or_else(|| "-".into()),
                c.cwd.clone(),
            ])
        })
        .collect();
    sub_table(
        f,
        claude,
        section_title("Claude", &h.claude, fr.claude, now),
        &["Pid", "Name", "Status", "Cwd"],
        &[
            Constraint::Length(7),
            Constraint::Length(12),
            Constraint::Length(8),
            Constraint::Min(8),
        ],
        claude_rows,
        &empty_line(&h.claude),
    );
}

fn short_id(s: &str) -> String {
    s.chars().take(8).collect()
}

/// A table without selection; shows `empty` when it has no rows.
fn sub_table(
    f: &mut Frame,
    area: Rect,
    title: String,
    header: &[&'static str],
    widths: &[Constraint],
    rows: Vec<Row<'static>>,
    empty: &str,
) {
    if rows.is_empty() {
        f.render_widget(Paragraph::new(empty.to_string()).block(block(title)), area);
    } else {
        draw_table(f, area, title, header, widths, rows, None);
    }
}

// ----- 3 jobs ------------------------------------------------------------------------------

fn draw_jobs(f: &mut Frame, area: Rect, app: &App, data: &ViewData) {
    let (list, log) = if app.log.is_some() {
        let [a, b] =
            Layout::vertical([Constraint::Percentage(40), Constraint::Percentage(60)]).areas(area);
        (a, Some(b))
    } else {
        (area, None)
    };
    let now = data.now();
    let jobs = data.jobs();
    let rows: Vec<Row> = jobs
        .iter()
        .map(|j| {
            let time = match (j.started_at, j.ended_at) {
                (Some(s), Some(e)) => fmt_age(e.since(s)),
                (Some(s), None) => age(now, s),
                (None, _) => format!("q {}", age(now, j.queued_at)),
            };
            let marker = job_marker(j);
            Row::new(vec![
                Line::from(j.host.to_string()),
                Line::from(j.id.to_string()),
                Line::from(j.recipe.clone()),
                Line::from(j.repo.clone().unwrap_or_else(|| "-".into())),
                Line::from(cell_marker(marker)),
                Line::from(time),
                Line::from(j.exit_code.map_or_else(|| "-".into(), |c| c.to_string())),
                Line::from(j.note.clone().unwrap_or_default()),
            ])
        })
        .collect();
    let active = jobs.iter().filter(|j| !j.state.is_terminal()).count();
    draw_table(
        f,
        list,
        format!("Jobs ({active} active, {} total)", jobs.len()),
        &[
            "Host", "Id", "Recipe", "Repo", "State", "Time", "Exit", "Note",
        ],
        &[
            Constraint::Length(10),
            Constraint::Length(20),
            Constraint::Length(12),
            Constraint::Length(10),
            Constraint::Length(14),
            Constraint::Length(6),
            Constraint::Length(4),
            Constraint::Min(6),
        ],
        rows,
        Some(app.selected(Screen::Jobs, jobs.len())),
    );
    if let (Some(area), Some(pane)) = (log, &app.log) {
        let state = if pane.eof { "ended" } else { "following" };
        let mut title = format!("Log {} ({state}, offset {})", pane.job, pane.next_offset);
        if pane.scroll_back > 0 {
            title.push_str(&format!(", {} lines up", pane.scroll_back));
        }
        if let Some(e) = &pane.error {
            title.push_str(&format!(" [error: {e}]"));
        }
        let lines: Vec<&str> = pane.all_lines().collect();
        let height = area.height.saturating_sub(2) as usize;
        let end = lines.len().saturating_sub(pane.scroll_back);
        let start = end.saturating_sub(height);
        let text: Vec<Line> = lines[start..end]
            .iter()
            .map(|l| Line::from(l.to_string()))
            .collect();
        f.render_widget(Paragraph::new(text).block(block(title)), area);
    }
}

// ----- 4 VMs -------------------------------------------------------------------------------

fn draw_vms(f: &mut Frame, area: Rect, app: &App, data: &ViewData) {
    let vms = data.vms();
    let rows: Vec<Row> = vms
        .iter()
        .map(|r| {
            let caps = [
                (r.vm.caps.start, "start"),
                (r.vm.caps.stop, "stop"),
                (r.vm.caps.status, "status"),
            ]
            .iter()
            .filter(|(ok, _)| *ok)
            .map(|(_, n)| *n)
            .collect::<Vec<_>>()
            .join(",");
            let caps = if r.host.monitor_only {
                "status (ro host)".to_string()
            } else {
                caps
            };
            Row::new(vec![
                Line::from(r.host.id.to_string()),
                Line::from(r.vm.adapter.to_string()),
                Line::from(r.vm.name.clone()),
                Line::from(cell_marker(vm_marker(r.vm.state))),
                Line::from(caps),
                Line::from(Span::styled(
                    fresh_word(r.fresh),
                    Style::new().fg(fresh_color(r.fresh)),
                )),
                Line::from(r.vm.detail.clone().unwrap_or_default()),
            ])
        })
        .collect();
    let missing: Vec<String> = data
        .hosts()
        .iter()
        .filter(|h| h.vms.value.is_none())
        .map(|h| format!("{}{}", h.id, fresh_tag(data.fresh(&h.id).vms)))
        .collect();
    let mut title = format!("VMs ({})", vms.len());
    if !missing.is_empty() {
        title.push_str(&format!(", no data: {}", missing.join(" ")));
    }
    draw_table(
        f,
        area,
        title,
        &[
            "Host", "Adapter", "Name", "State", "Actions", "Data", "Detail",
        ],
        &[
            Constraint::Length(10),
            Constraint::Length(14),
            Constraint::Length(16),
            Constraint::Length(12),
            Constraint::Length(17),
            Constraint::Length(7),
            Constraint::Min(6),
        ],
        rows,
        Some(app.selected(Screen::Vms, vms.len())),
    );
}

// ----- 5 sessions --------------------------------------------------------------------------

fn draw_sessions(f: &mut Frame, area: Rect, app: &App, data: &ViewData) {
    let now = data.now();
    let rows_data = data.sessions(app.show_job_sessions);
    let rows: Vec<Row> = rows_data
        .iter()
        .map(|r| {
            let (kind, name, info, place) = match r.item {
                SessionItem::Tmux(s) => (
                    "tmux",
                    s.name.clone(),
                    format!(
                        "{}w {}",
                        s.windows,
                        if s.attached { "attached" } else { "detached" }
                    ),
                    format!("up {}", age(now, s.created)),
                ),
                SessionItem::Claude(c) => (
                    "claude",
                    c.name.clone().unwrap_or_else(|| format!("pid {}", c.pid)),
                    c.status.clone().unwrap_or_else(|| "-".into()),
                    match &c.tmux {
                        Some(p) => format!("tmux {p}  {}", c.cwd),
                        None => format!("no tmux  {}", c.cwd),
                    },
                ),
            };
            Row::new(vec![
                Line::from(r.host.id.to_string()),
                Line::from(kind),
                Line::from(name),
                Line::from(info),
                Line::from(Span::styled(
                    fresh_word(r.fresh),
                    Style::new().fg(fresh_color(r.fresh)),
                )),
                Line::from(place),
            ])
        })
        .collect();
    let hidden = data.hidden_job_sessions();
    let title = if app.show_job_sessions {
        format!("Sessions ({}, job sessions shown)", rows_data.len())
    } else if hidden > 0 {
        format!(
            "Sessions ({}, {hidden} bw-* job sessions hidden, t shows)",
            rows_data.len()
        )
    } else {
        format!("Sessions ({})", rows_data.len())
    };
    draw_table(
        f,
        area,
        title,
        &["Host", "Kind", "Name", "Info", "Data", "Where"],
        &[
            Constraint::Length(10),
            Constraint::Length(6),
            Constraint::Length(24),
            Constraint::Length(14),
            Constraint::Length(7),
            Constraint::Min(10),
        ],
        rows,
        Some(app.selected(Screen::Sessions, rows_data.len())),
    );
}

// ----- overlays ----------------------------------------------------------------------------

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}

fn draw_dialog(f: &mut Frame, d: &Dialog) {
    match d {
        Dialog::Confirm { prompt, .. } => {
            let w = (prompt.len() as u16 + 6).max(30);
            let area = centered(f.area(), w, 5);
            f.render_widget(Clear, area);
            let text = vec![
                Line::from(prompt.clone()),
                Line::from(""),
                Line::from("[y] yes    [n] no"),
            ];
            f.render_widget(Paragraph::new(text).block(block("Confirm")), area);
        }
        Dialog::NewJob(nj) => {
            let (title, what) = match nj.stage {
                NewJobStage::Host => ("New job: host".to_string(), "host"),
                NewJobStage::Recipe => (
                    format!(
                        "New job on {}: recipe",
                        nj.host.as_ref().map_or("", |h| h.as_str())
                    ),
                    "recipe",
                ),
                NewJobStage::Repo => (
                    format!(
                        "New job {} on {}: repo",
                        nj.recipe.as_deref().unwrap_or(""),
                        nj.host.as_ref().map_or("", |h| h.as_str())
                    ),
                    "repo",
                ),
            };
            let h = (nj.options.len() as u16 + 4).min(16);
            let area = centered(f.area(), 50, h);
            f.render_widget(Clear, area);
            let mut lines: Vec<Line> = nj
                .options
                .iter()
                .enumerate()
                .map(|(i, o)| {
                    if i == nj.sel {
                        Line::from(Span::styled(format!("{SEL_SYMBOL}{o}"), sel_style()))
                    } else {
                        Line::from(format!("  {o}"))
                    }
                })
                .collect();
            if lines.is_empty() {
                lines.push(Line::from(format!("no {what} available")));
            }
            lines.push(Line::from("Enter choose  Esc cancel"));
            f.render_widget(Paragraph::new(lines).block(block(title)), area);
        }
    }
}

const HELP: &[&str] = &[
    "1-5 / Tab   switch screen: Overview Host Jobs VMs Sessions",
    "Up/Down     select   PgUp/PgDn/Home/End jump",
    "r           refresh all hosts now",
    "Overview    Enter opens the selected host",
    "Host        Left/Right previous/next host",
    "Jobs        n new job, c cancel (confirm), Enter follow log",
    "            log: PgUp/PgDn scroll, End follow, Esc close",
    "VMs         s start, x stop (confirm), v status",
    "Sessions    a attach (ssh -t), k kill (confirm),",
    "            t show/hide buildwatch bw-* job sessions",
    "q / Ctrl-C  quit        ? this help (any key closes)",
    "",
    "Markers: [x] up/ok  [~] in progress  [!] down/failed",
    "         [?] unknown  [-] stopped  [.] queued",
    "Data: fresh | stale (older than 3 polls) | unknown",
];

fn draw_help(f: &mut Frame) {
    let area = centered(f.area(), 64, HELP.len() as u16 + 2);
    f.render_widget(Clear, area);
    let lines: Vec<Line> = HELP.iter().map(|l| Line::from(*l)).collect();
    f.render_widget(Paragraph::new(lines).block(block("Help")), area);
}

/// Freshness of a host's sections as one word, for the overview.
pub fn host_data_word(data: &ViewData, h: &HostView) -> &'static str {
    fresh_word(worst(&data.fresh(&h.id)))
}
