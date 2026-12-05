//! Command implementations on top of `Core` (docs/PLAN.md sections 10 and 11).

use std::collections::BTreeMap;
use std::path::Path;

use serde::Serialize;

use super::Console;
use super::args::{
    CatalogCmd, ClaudeCmd, Command, ConfigCmd, HostsCmd, JobCmd, TmuxCmd, TokenCmd, VmCmd, VmTarget,
};
use super::render::{self, clean};
use crate::config::{CheckFinding, CheckLevel};
use crate::core::{Core, DriveUntil};
use crate::error::{Error, Result, exit};
use crate::model::{
    AdapterId, ClaudeSession, HostId, HostView, Job, JobId, JobRequest, Os, Reach, SessionRef,
    Snapshot, VmActionResult, VmOp,
};
use crate::paths::Paths;

/// `hosts list --json` row: configured hosts (no addresses or users).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostEntry {
    pub id: HostId,
    pub os: Os,
    pub enabled: bool,
    pub monitor_only: bool,
    pub vm_adapters: Vec<AdapterId>,
}

fn json<T: Serialize + ?Sized>(con: &mut dyn Console, v: &T) -> Result<()> {
    let s = serde_json::to_string_pretty(v).map_err(|e| Error::Other(e.to_string()))?;
    writeln!(con.out(), "{s}")?;
    Ok(())
}

fn text(con: &mut dyn Console, s: &str) -> Result<()> {
    con.out().write_all(s.as_bytes())?;
    Ok(())
}

fn warn(con: &mut dyn Console, msg: impl std::fmt::Display) -> Result<()> {
    writeln!(con.err(), "buildwatch: {msg}")?;
    Ok(())
}

fn unreachable(e: &Error) -> bool {
    e.exit_code() == exit::UNREACHABLE
}

fn code(ok: bool) -> u8 {
    if ok { exit::OK } else { exit::ACTION_FAILED }
}

/// After a submit: when this one-shot owns the queue, run it until the job has launched on its
/// host (it keeps running there after we exit); warn if it could not start yet.
async fn drive_started(core: &Core, job: Job, con: &mut dyn Console) -> Result<Job> {
    if !core.is_job_owner() {
        return Ok(job);
    }
    let j = core
        .drive_jobs(&job.id, DriveUntil::Started, con.follow_interval())
        .await?;
    if j.state == crate::model::JobState::Queued {
        warn(
            con,
            format!(
                "job {} is still queued (class slot busy or host unreachable); it starts on the                  next job command, or in `buildwatch serve` / `buildwatch tui`",
                j.id
            ),
        )?;
    }
    Ok(j)
}

/// Commands that need no `Core` (and must work with a broken config). `None` for the rest.
pub fn exec_local(paths: &Paths, cmd: &Command, con: &mut dyn Console) -> Option<Result<u8>> {
    let r = match cmd {
        Command::Config(ConfigCmd::Check { json: j }) => config_check(paths, j.json, con),
        Command::Token(TokenCmd::New {
            file,
            force,
            json: j,
        }) => token_new(paths, file.as_deref(), *force, j.json, con),
        Command::Catalog(CatalogCmd::Show { json: j }) => catalog_show(paths, j.json, con),
        _ => return None,
    };
    Some(r)
}

fn config_check(paths: &Paths, as_json: bool, con: &mut dyn Console) -> Result<u8> {
    let findings = crate::config::check(paths);
    findings_out(&findings, as_json, con)?;
    let bad = findings.iter().any(|f| f.level == CheckLevel::Error);
    Ok(if bad { exit::USAGE } else { exit::OK })
}

fn findings_out(findings: &[CheckFinding], as_json: bool, con: &mut dyn Console) -> Result<()> {
    if as_json {
        return json(con, findings);
    }
    for f in findings {
        let level = match f.level {
            CheckLevel::Ok => "ok",
            CheckLevel::Warn => "warn",
            CheckLevel::Error => "error",
        };
        writeln!(con.out(), "{level:<5}  {}", clean(&f.message, 300))?;
    }
    Ok(())
}

fn token_new(
    paths: &Paths,
    file: Option<&Path>,
    force: bool,
    as_json: bool,
    con: &mut dyn Console,
) -> Result<u8> {
    let path = file.map_or_else(|| paths.token_file(), Path::to_path_buf);
    crate::config::new_token_file(&path, force)?;
    if as_json {
        json(con, &serde_json::json!({ "path": path }))?;
    } else {
        writeln!(con.out(), "wrote {} (mode 0600)", path.display())?;
    }
    Ok(exit::OK)
}

fn catalog_show(paths: &Paths, as_json: bool, con: &mut dyn Console) -> Result<u8> {
    let hosts = match crate::catalog::show(paths) {
        Err(crate::catalog::CatalogError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::Usage(
                "no cached catalog; run `buildwatch catalog sync` first".into(),
            ));
        }
        r => r?,
    };
    if as_json {
        json(con, &hosts)?;
    } else {
        let rows: Vec<Vec<String>> = hosts
            .iter()
            .map(|h| {
                vec![
                    clean(&h.name, 64),
                    h.os.map_or("-".into(), |o| format!("{o:?}").to_lowercase()),
                    clean(&h.notes, 120),
                ]
            })
            .collect();
        text(con, &render::table(&["NAME", "OS", "NOTES"], &rows))?;
    }
    Ok(exit::OK)
}

/// Run one command against `core`. `tui` and `serve` are started by `cli::run` instead.
pub async fn exec(core: &Core, cmd: Command, con: &mut dyn Console) -> Result<u8> {
    if let Some(r) = exec_local(core.paths(), &cmd, con) {
        return r;
    }
    match cmd {
        Command::Status { host, json: j } => status(core, host.host.as_ref(), j.json, con).await,
        Command::Hosts(c) => hosts(core, c, con).await,
        Command::Catalog(CatalogCmd::Sync { write, json: j }) => {
            catalog_sync(core, write, j.json, con).await
        }
        Command::Vm(c) => vm(core, c, con).await,
        Command::Job(c) => job(core, c, con).await,
        Command::Tmux(c) => tmux(core, c, con).await,
        Command::Claude(c) => claude(core, c, con).await,
        Command::Doctor { json: j } => {
            let findings = core.doctor().await;
            findings_out(&findings, j.json, con)?;
            Ok(code(!findings.iter().any(|f| f.level == CheckLevel::Error)))
        }
        Command::Probe { record, json: j } => {
            let host = HostId::new(record[0].as_str())?;
            let files = core.probe_record(&host, Path::new(&record[1])).await?;
            if j.json {
                json(con, &files)?;
            } else {
                for f in &files {
                    writeln!(con.out(), "{}", clean(f, 300))?;
                }
            }
            Ok(exit::OK)
        }
        Command::Tui | Command::Serve { .. } => Err(Error::Usage(
            "tui and serve run through `buildwatch tui` / `buildwatch serve`".into(),
        )),
        Command::Config(_) | Command::Token(_) | Command::Catalog(CatalogCmd::Show { .. }) => {
            unreachable!("handled by exec_local")
        }
    }
}

// ----- status, hosts, catalog ----------------------------------------------------------------

/// Probe `host` (or every enabled host) now. Returns true when a requested host is down; with
/// one host, errors other than "unreachable" are returned.
async fn refresh(core: &Core, host: Option<&HostId>, con: &mut dyn Console) -> Result<bool> {
    let mut down = false;
    if let Err(e) = core.refresh(host).await {
        if !unreachable(&e) {
            return Err(e);
        }
        down = true;
    }
    for v in core.hosts(host)? {
        if let Reach::Down { error, .. } = &v.reach {
            down = true;
            warn(
                con,
                format!(
                    "{} unreachable ({}); showing last known data",
                    v.id,
                    clean(error, 160)
                ),
            )?;
        }
    }
    Ok(down)
}

fn exit_for(down: bool) -> u8 {
    if down { exit::UNREACHABLE } else { exit::OK }
}

async fn status(
    core: &Core,
    host: Option<&HostId>,
    as_json: bool,
    con: &mut dyn Console,
) -> Result<u8> {
    let mut down = false;
    if let Err(e) = core.refresh(host).await {
        if !unreachable(&e) {
            return Err(e);
        }
        down = true;
    }
    let mut snap = match core.snapshot().await {
        Ok(s) => s,
        Err(e) => {
            warn(con, format!("jobs unavailable: {e}"))?;
            Snapshot {
                hosts: core
                    .hosts(None)?
                    .into_iter()
                    .map(|v| (v.id.clone(), v))
                    .collect(),
                jobs: Vec::new(),
                generated_at: core.now(),
            }
        }
    };
    if let Some(h) = host {
        snap.hosts.retain(|k, _| k == h);
        snap.jobs.retain(|j| &j.host == h);
    }
    down |= snap
        .hosts
        .values()
        .any(|v| matches!(v.reach, Reach::Down { .. }));
    if as_json {
        json(con, &snap)?;
        return Ok(exit_for(down));
    }
    let now = snap.generated_at;
    let fresh = core.freshness_all();
    // The TMUX column counts sessions as `tmux list` shows them (without `bw-<job id>`).
    let visible = core.tmux_sessions(host, false)?;
    let rows: Vec<(HostView, _)> = snap
        .hosts
        .values()
        .map(|v| {
            let mut v = v.clone();
            if let (Some(list), Some(shown)) = (v.tmux.value.as_mut(), visible.get(&v.id)) {
                *list = shown.clone();
            }
            let f = fresh.get(&v.id).copied();
            (v, f)
        })
        .collect();
    text(con, &render::hosts_table(&rows, now))?;
    text(con, &render::down_notes(&rows, now))?;
    let mut jobs = snap.jobs;
    jobs.sort_by_key(|j| j.queued_at);
    let (active, done): (Vec<Job>, Vec<Job>) =
        jobs.into_iter().partition(|j| !j.state.is_terminal());
    let mut shown = active;
    shown.extend(done.into_iter().rev().take(5).rev());
    if !shown.is_empty() {
        writeln!(con.out())?;
        text(con, &render::jobs_table(&shown, now))?;
    }
    Ok(exit_for(down))
}

async fn hosts(core: &Core, cmd: HostsCmd, con: &mut dyn Console) -> Result<u8> {
    match cmd {
        HostsCmd::List { json: j } => {
            let list: Vec<HostEntry> = core
                .config()
                .hosts
                .values()
                .map(|h| HostEntry {
                    id: h.id.clone(),
                    os: h.os,
                    enabled: h.enabled,
                    monitor_only: h.monitor_only,
                    vm_adapters: h.vm_adapters.clone(),
                })
                .collect();
            if j.json {
                json(con, &list)?;
            } else {
                let rows: Vec<Vec<String>> = list
                    .iter()
                    .map(|h| {
                        let mut flags = Vec::new();
                        if !h.enabled {
                            flags.push("disabled");
                        }
                        if h.monitor_only {
                            flags.push("monitor-only");
                        }
                        let vms: Vec<&str> = h.vm_adapters.iter().map(|a| a.as_str()).collect();
                        vec![
                            h.id.to_string(),
                            format!("{:?}", h.os).to_lowercase(),
                            flags.join(","),
                            vms.join(","),
                        ]
                    })
                    .collect();
                text(
                    con,
                    &render::table(&["HOST", "OS", "FLAGS", "VM ADAPTERS"], &rows),
                )?;
            }
            Ok(exit::OK)
        }
        HostsCmd::Check { host, json: j } => {
            let checks = core.check_hosts(host.as_ref()).await?;
            if j.json {
                json(con, &checks)?;
            } else {
                let rows: Vec<Vec<String>> = checks
                    .iter()
                    .map(|c| {
                        vec![
                            c.host.to_string(),
                            if c.reachable { "yes" } else { "no" }.into(),
                            c.rtt_ms.map_or("-".into(), |ms| format!("{ms}ms")),
                            c.error.as_deref().map_or(String::new(), |e| clean(e, 160)),
                        ]
                    })
                    .collect();
                text(
                    con,
                    &render::table(&["HOST", "REACHABLE", "RTT", "ERROR"], &rows),
                )?;
            }
            Ok(exit_for(checks.iter().any(|c| !c.reachable)))
        }
    }
}

async fn catalog_sync(
    core: &Core,
    write: bool,
    as_json: bool,
    con: &mut dyn Console,
) -> Result<u8> {
    let cfg = core.config();
    let Some(c) = &cfg.catalog else {
        return Err(Error::Usage(
            "catalog not configured ([catalog] in config.toml)".into(),
        ));
    };
    let report = crate::catalog::sync(c, cfg, core.paths(), write).await?;
    if as_json {
        json(con, &report)?;
        return Ok(exit::OK);
    }
    writeln!(con.out(), "# suggested hosts.toml")?;
    text(con, &report.suggested_toml)?;
    if report.diff.is_empty() {
        writeln!(con.out(), "\nhosts.toml is up to date")?;
    } else {
        writeln!(con.out(), "\n# diff against hosts.toml")?;
        text(con, &report.diff)?;
    }
    if report.written {
        writeln!(con.out(), "wrote {}", core.paths().hosts_file().display())?;
    } else if !report.diff.is_empty() {
        writeln!(con.out(), "(not written; pass --write to apply)")?;
    }
    Ok(exit::OK)
}

// ----- VMs ------------------------------------------------------------------------------------

async fn vm(core: &Core, cmd: VmCmd, con: &mut dyn Console) -> Result<u8> {
    let (target, op, yes, as_json) = match cmd {
        VmCmd::List { host, json: j } => {
            let down = refresh(core, host.host.as_ref(), con).await?;
            let mut map: BTreeMap<HostId, Vec<crate::model::Vm>> = BTreeMap::new();
            for v in core.hosts(host.host.as_ref())? {
                if let Some(vms) = v.vms.value {
                    map.insert(v.id, vms);
                }
            }
            if j.json {
                json(con, &map)?;
            } else {
                let rows: Vec<_> = map
                    .iter()
                    .flat_map(|(h, vms)| vms.iter().map(|v| (h.to_string(), v.clone())))
                    .collect();
                text(con, &render::vm_table(&rows))?;
            }
            return Ok(exit_for(down));
        }
        VmCmd::Start { target, json: j } => (target, VmOp::Start, true, j.json),
        VmCmd::Stop {
            target,
            yes,
            json: j,
        } => (target, VmOp::Stop, yes, j.json),
        VmCmd::Status { target, json: j } => (target, VmOp::Status, true, j.json),
    };
    let VmTarget { host, adapter, vm } = target;
    if !yes {
        let prompt = format!("stop VM {} ({adapter}) on {host}?", clean(&vm, 64));
        if !con.confirm(&prompt)? {
            writeln!(con.err(), "not stopped")?;
            return Ok(exit::ACTION_FAILED);
        }
    }
    let r = match core.vm_action(&host, adapter, &vm, op).await? {
        VmActionResult::Job(job) => {
            if !as_json {
                writeln!(
                    con.out(),
                    "queued job {} ({})",
                    job.id,
                    clean(&job.recipe, 80)
                )?;
            }
            VmActionResult::Job(drive_started(core, job, con).await?)
        }
        r => r,
    };
    if as_json {
        json(con, &r)?;
    }
    match r {
        VmActionResult::Report(rep) => {
            if !as_json {
                writeln!(con.out(), "{}", clean(&rep.message, 300))?;
            }
            Ok(code(rep.ok))
        }
        VmActionResult::Job(job) => {
            if !as_json {
                writeln!(con.out(), "job {}: {}", job.id, render::state_label(&job))?;
            }
            Ok(code(job.state != crate::model::JobState::Failed))
        }
    }
}

// ----- jobs -----------------------------------------------------------------------------------

async fn job(core: &Core, cmd: JobCmd, con: &mut dyn Console) -> Result<u8> {
    match cmd {
        JobCmd::Run {
            host,
            recipe,
            repo,
            follow,
            json: j,
        } => {
            let job = core.submit_job(JobRequest { host, recipe, repo }).await?;
            if !j.json {
                writeln!(con.out(), "queued job {} on {}", job.id, job.host)?;
            }
            if !follow {
                let job = drive_started(core, job, con).await?;
                if j.json {
                    json(con, &job)?;
                } else {
                    writeln!(con.out(), "job {}: {}", job.id, render::state_label(&job))?;
                }
                return Ok(code(job.state != crate::model::JobState::Failed));
            }
            // As the owner this process runs the queue while following; otherwise the owner
            // runs it and `drive_jobs` only waits for the end.
            let interval = con.follow_interval();
            let (driven, followed) = tokio::join!(
                core.drive_jobs(&job.id, DriveUntil::Terminal, interval),
                follow_log(core, &job.id, j.json, true, con)
            );
            driven?;
            followed?;
            let done = wait_terminal(core, &job.id, con).await?;
            if j.json {
                json(con, &done)?;
            } else {
                writeln!(con.err(), "job {}: {}", done.id, render::state_label(&done))?;
            }
            Ok(code(done.state == crate::model::JobState::Succeeded))
        }
        JobCmd::List { json: j } => {
            let mut jobs = core.jobs().await?;
            jobs.sort_by_key(|j| j.queued_at);
            if j.json {
                json(con, &jobs)?;
            } else {
                text(con, &render::jobs_table(&jobs, core.now()))?;
            }
            if core.is_job_owner() && jobs.iter().any(|j| !j.state.is_terminal()) {
                warn(
                    con,
                    "no `buildwatch serve` or `buildwatch tui` is running; states are as last \
                     recorded (any job command updates them)",
                )?;
            }
            Ok(exit::OK)
        }
        JobCmd::Cancel { id, json: j } => {
            let job = core.cancel_job(&id).await?;
            if j.json {
                json(con, &job)?;
            } else {
                writeln!(con.out(), "job {}: {}", job.id, render::state_label(&job))?;
            }
            Ok(exit::OK)
        }
        JobCmd::Log {
            id,
            follow,
            json: j,
        } => {
            core.job(&id).await?;
            follow_log(core, &id, j.json, follow, con).await?;
            Ok(exit::OK)
        }
        JobCmd::Prune { json: j } => {
            let r = core.prune_jobs().await?;
            if j.json {
                json(con, &r)?;
            } else {
                writeln!(
                    con.out(),
                    "removed {} job dirs on hosts, {} local index entries",
                    r.removed_remote,
                    r.removed_local
                )?;
                for e in &r.errors {
                    warn(con, clean(e, 300))?;
                }
            }
            Ok(code(r.errors.is_empty()))
        }
    }
}

/// Print the log from offset 0, always continuing from `next_offset`. Without `follow`, stops
/// when a read makes no progress; with it, waits `follow_interval` and stops at `eof`. With
/// `as_json` each chunk is one compact JSON line on stdout; in `job run --json --follow` the
/// text goes to stderr so stdout stays JSON (the final `Job`).
async fn follow_log(
    core: &Core,
    id: &JobId,
    as_json: bool,
    follow: bool,
    con: &mut dyn Console,
) -> Result<()> {
    let mut off = 0u64;
    loop {
        let c = core.job_log(id, off).await?;
        let progressed = c.next_offset != off;
        if as_json && !follow {
            let s = serde_json::to_string(&c).map_err(|e| Error::Other(e.to_string()))?;
            writeln!(con.out(), "{s}")?;
        } else if as_json {
            con.err().write_all(c.data.as_bytes())?;
        } else {
            con.out().write_all(c.data.as_bytes())?;
            con.out().flush()?;
        }
        off = c.next_offset;
        if c.eof || (!follow && !progressed) {
            return Ok(());
        }
        if !progressed {
            tokio::time::sleep(con.follow_interval()).await;
        }
    }
}

async fn wait_terminal(core: &Core, id: &JobId, con: &mut dyn Console) -> Result<Job> {
    loop {
        let j = core.job(id).await?;
        if j.state.is_terminal() {
            return Ok(j);
        }
        tokio::time::sleep(con.follow_interval()).await;
    }
}

// ----- sessions -------------------------------------------------------------------------------

async fn tmux(core: &Core, cmd: TmuxCmd, con: &mut dyn Console) -> Result<u8> {
    match cmd {
        TmuxCmd::List { host, all, json: j } => {
            let down = refresh(core, host.host.as_ref(), con).await?;
            let map = core.tmux_sessions(host.host.as_ref(), all)?;
            if j.json {
                json(con, &map)?;
            } else {
                let rows: Vec<_> = map
                    .iter()
                    .flat_map(|(h, v)| v.iter().map(|s| (h.to_string(), s.clone())))
                    .collect();
                text(con, &render::tmux_table(&rows, core.now()))?;
            }
            Ok(exit_for(down))
        }
        TmuxCmd::Attach { host, session } => {
            core.refresh(Some(&host)).await?;
            attach(core, &host, &SessionRef::Tmux { name: session })
        }
        TmuxCmd::Kill {
            host,
            session,
            yes,
            json: j,
        } => {
            core.refresh(Some(&host)).await?;
            let listed = core
                .tmux_sessions(Some(&host), true)?
                .remove(&host)
                .unwrap_or_default()
                .into_iter()
                .any(|s| s.name == session);
            if !listed {
                return Err(Error::NotFound {
                    kind: "tmux session",
                    name: clean(&session, 64),
                });
            }
            let prompt = format!("kill tmux session {} on {host}?", clean(&session, 64));
            kill(
                core,
                &host,
                SessionRef::Tmux { name: session },
                &prompt,
                yes,
                j.json,
                con,
            )
            .await
        }
    }
}

async fn claude(core: &Core, cmd: ClaudeCmd, con: &mut dyn Console) -> Result<u8> {
    match cmd {
        ClaudeCmd::List { host, json: j } => {
            let down = refresh(core, host.host.as_ref(), con).await?;
            let map: BTreeMap<HostId, Vec<ClaudeSession>> = core
                .hosts(host.host.as_ref())?
                .into_iter()
                .map(|v| (v.id, v.claude.value.unwrap_or_default()))
                .collect();
            if j.json {
                json(con, &map)?;
            } else {
                let rows: Vec<_> = map
                    .iter()
                    .flat_map(|(h, v)| v.iter().map(|s| (h.to_string(), s.clone())))
                    .collect();
                text(con, &render::claude_table(&rows, core.now()))?;
            }
            Ok(exit_for(down))
        }
        ClaudeCmd::Attach { host, pid } => {
            core.refresh(Some(&host)).await?;
            attach(core, &host, &SessionRef::Claude { pid })
        }
        ClaudeCmd::Kill {
            host,
            pid,
            yes,
            json: j,
        } => {
            core.refresh(Some(&host)).await?;
            let s = core
                .host(&host)?
                .claude
                .value
                .unwrap_or_default()
                .into_iter()
                .find(|s| s.pid == pid)
                .ok_or_else(|| Error::NotFound {
                    kind: "claude session",
                    name: pid.to_string(),
                })?;
            let label = s.name.as_deref().unwrap_or("unnamed");
            let prompt = format!(
                "kill Claude session {} (pid {pid}, {}) on {host}?",
                clean(label, 40),
                clean(&s.cwd, 80)
            );
            kill(
                core,
                &host,
                SessionRef::Claude { pid },
                &prompt,
                yes,
                j.json,
                con,
            )
            .await
        }
    }
}

/// Interactive `ssh -t` in this terminal; ssh's own exit 255 means the host was unreachable.
fn attach(core: &Core, host: &HostId, target: &SessionRef) -> Result<u8> {
    let st = core.attach(host, target)?;
    Ok(match st.code() {
        Some(0) => exit::OK,
        Some(255) => exit::UNREACHABLE,
        _ => exit::ACTION_FAILED,
    })
}

async fn kill(
    core: &Core,
    host: &HostId,
    target: SessionRef,
    prompt: &str,
    yes: bool,
    as_json: bool,
    con: &mut dyn Console,
) -> Result<u8> {
    if !yes && !con.confirm(prompt)? {
        writeln!(con.err(), "not killed")?;
        return Ok(exit::ACTION_FAILED);
    }
    let r = core.kill_session(host, &target).await?;
    if as_json {
        json(con, &r)?;
    } else {
        writeln!(con.out(), "{}", clean(&r.message, 300))?;
    }
    Ok(code(r.ok))
}
