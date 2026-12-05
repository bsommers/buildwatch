//! Section parsers for Windows probe output (`probe/windows.ps1`). Owned by WP4.
//!
//! `metrics` and `procs` are single-line JSON documents written by `ConvertTo-Json`;
//! `claude_files` uses the same `<pid>\t<json>` rows as the Unix probe. Bodies end in `@end`
//! (`super::body_lines`); a body without it, or with an `@error` line, is a section error.

use serde::Deserialize;

use super::body_lines;
use super::types::{ClaudeFile, ParseError, ProcRow, section};
use crate::model::{Disk, Metrics};

/// Elapsed times above this (100 years) are garbage and read as 0.
const ELAPSED_MAX: u64 = 100 * 365 * 24 * 3600;
/// Max chars kept from one command line (the script already cuts at 600).
const CMD_MAX: usize = 1000;

#[derive(Deserialize)]
struct WinMetrics {
    cpus: u32,
    #[serde(default)]
    load_pct: Option<f64>,
    mem_total_kb: u64,
    mem_free_kb: u64,
    #[serde(default)]
    disks: Vec<WinDisk>,
}

#[derive(Deserialize)]
struct WinDisk {
    #[serde(default)]
    mount: Option<String>,
    #[serde(default)]
    total: Option<u64>,
    #[serde(default)]
    avail: Option<u64>,
}

#[derive(Deserialize)]
struct WinProc {
    pid: u32,
    #[serde(default)]
    ppid: u32,
    #[serde(default)]
    elapsed: Option<i64>,
    #[serde(default)]
    start: Option<String>,
    #[serde(default)]
    cmd: Option<String>,
}

/// The single JSON line of a section (the first line starting with `{` or `[`).
fn json_line<'a>(sec: &str, lines: &[&'a str]) -> Result<&'a str, ParseError> {
    lines
        .iter()
        .map(|l| l.trim())
        .find(|l| l.starts_with('{') || l.starts_with('['))
        .ok_or_else(|| ParseError::new(sec, "no JSON document"))
}

fn json_err(sec: &str, e: serde_json::Error) -> ParseError {
    ParseError::new(sec, format!("bad JSON: {e}"))
}

/// `Get-CimInstance Win32_OperatingSystem`, `Win32_Processor`, `Win32_LogicalDisk`; load is the
/// processor load percentage scaled to the cpu count.
pub fn parse_metrics(body: &str) -> Result<Metrics, ParseError> {
    let s = section::METRICS;
    let lines = body_lines(s, body)?;
    let m: WinMetrics = serde_json::from_str(json_line(s, &lines)?).map_err(|e| json_err(s, e))?;
    if m.cpus == 0 {
        return Err(ParseError::new(s, "no cpu count"));
    }
    let cpus = u16::try_from(m.cpus).unwrap_or(u16::MAX);
    let pct = m
        .load_pct
        .filter(|p| p.is_finite())
        .unwrap_or(0.0)
        .clamp(0.0, 100.0);
    let load = (pct / 100.0 * f64::from(cpus)) as f32;
    let mem_total = m.mem_total_kb.saturating_mul(1024);
    let disks = m
        .disks
        .into_iter()
        .filter_map(|d| {
            let mount = d.mount.filter(|m| !m.is_empty())?;
            let total = d.total.filter(|t| *t > 0)?;
            Some(Disk {
                mount: crate::redact::strip_control(&mount),
                total,
                avail: d.avail.unwrap_or(0).min(total),
            })
        })
        .collect();
    Ok(Metrics {
        load: [load; 3],
        cpus,
        mem_total,
        mem_avail: m.mem_free_kb.saturating_mul(1024).min(mem_total),
        disks,
    })
}

/// `Get-CimInstance Win32_Process` rows; `pgid` = `pid`.
pub fn parse_procs(body: &str) -> Result<Vec<ProcRow>, ParseError> {
    let s = section::PROCS;
    let lines = body_lines(s, body)?;
    let doc = json_line(s, &lines)?;
    // Parse loosely so one odd element does not discard the rest.
    let items: Vec<serde_json::Value> = match serde_json::from_str(doc) {
        Ok(serde_json::Value::Array(a)) => a,
        Ok(v @ serde_json::Value::Object(_)) => vec![v],
        Ok(_) => return Err(ParseError::new(s, "expected a JSON array")),
        Err(e) => return Err(json_err(s, e)),
    };
    let rows: Vec<ProcRow> = items
        .into_iter()
        .filter_map(|v| serde_json::from_value::<WinProc>(v).ok())
        .map(|p| {
            let elapsed = p.elapsed.unwrap_or(0).max(0) as u64;
            ProcRow {
                pid: p.pid,
                ppid: p.ppid,
                pgid: p.pid,
                elapsed_s: if elapsed > ELAPSED_MAX { 0 } else { elapsed },
                start: p.start.filter(|s| !s.is_empty()),
                start_ticks: None,
                args: crate::redact::truncate_chars(p.cmd.as_deref().unwrap_or(""), CMD_MAX),
                cwd: None,
            }
        })
        .collect();
    if rows.is_empty() {
        return Err(ParseError::new(s, "no process rows"));
    }
    Ok(rows)
}

/// `%USERPROFILE%\.claude\sessions\<pid>.json` files.
pub fn parse_claude_files(body: &str) -> Result<Vec<ClaudeFile>, ParseError> {
    super::parse_unix::parse_claude_files_in(section::CLAUDE_FILES, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_scales_load_and_converts_kb() {
        let body = r#"{"cpus":8,"load_pct":50,"mem_total_kb":1024,"mem_free_kb":512,"disks":[{"mount":"C:","total":100,"avail":40},{"mount":"","total":1,"avail":1}]}
@end
"#;
        let m = parse_metrics(body).unwrap();
        assert_eq!(m.load, [4.0; 3]);
        assert_eq!(m.mem_total, 1024 * 1024);
        assert_eq!(m.mem_avail, 512 * 1024);
        assert_eq!(m.disks.len(), 1);
    }

    #[test]
    fn null_load_reads_zero() {
        let body = "{\"cpus\":2,\"load_pct\":null,\"mem_total_kb\":1,\"mem_free_kb\":1,\"disks\":[]}\n@end\n";
        assert_eq!(parse_metrics(body).unwrap().load, [0.0; 3]);
    }

    #[test]
    fn procs_single_object_and_bad_elements() {
        let one = "{\"pid\":4,\"ppid\":0,\"elapsed\":3,\"start\":\"\",\"cmd\":\"System\"}\n@end\n";
        let r = parse_procs(one).unwrap();
        assert_eq!((r[0].pid, r[0].pgid, r[0].start.clone()), (4, 4, None));
        let mixed = "[{\"pid\":\"x\"},{\"pid\":9,\"cmd\":null,\"elapsed\":-5}]\n@end\n";
        let r = parse_procs(mixed).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!((r[0].elapsed_s, r[0].args.as_str()), (0, ""));
        assert!(parse_procs("[]\n@end\n").is_err());
        assert!(parse_procs("[{\"pid\":1}\n").is_err());
    }
}
