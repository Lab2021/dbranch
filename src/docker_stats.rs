//! Live container resource stats via the runtime's `stats --no-stream`.
//!
//! Shared by the web route `GET /api/projects/:p/resources` and the CLI
//! command `dbranch resources`. Docker mixes prefix conventions: memory uses
//! binary units (KiB/MiB), network and block I/O use decimal (kB/MB). The
//! parsers below handle both. Apple's `container stats` JSON schema differs
//! and is parsed best-effort (see `parse_container_stats`).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::config::Config;
use crate::database_operator::{DatabaseOperator, PostgresOperator};
use crate::runtime::Runtime;

#[derive(Debug, Clone, Serialize)]
pub struct BranchResources {
    pub branch: String,
    pub container: String,
    pub cpu_pct: f64,
    pub mem_used_bytes: u64,
    pub mem_limit_bytes: u64,
    pub mem_pct: f64,
    pub net_rx_bytes: u64,
    pub net_tx_bytes: u64,
    pub block_read_bytes: u64,
    pub block_write_bytes: u64,
    pub pids: u32,
}

#[derive(Deserialize)]
struct DockerStatsLine {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "CPUPerc")]
    cpu_perc: String,
    #[serde(rename = "MemUsage")]
    mem_usage: String,
    #[serde(rename = "MemPerc")]
    mem_perc: String,
    #[serde(rename = "NetIO")]
    net_io: String,
    #[serde(rename = "BlockIO")]
    block_io: String,
    #[serde(rename = "PIDs")]
    pids: String,
}

/// Collects stats for every running branch in `cfg`. Stopped branches are
/// skipped (their stats would be zero and `docker stats` refuses dead names).
/// Returns an empty vec on any docker failure — callers should treat the
/// panel as "no data" rather than break the page.
pub async fn collect_resources(cfg: &Config) -> Vec<BranchResources> {
    let op = PostgresOperator::new();

    let mut running: Vec<(String, String)> = Vec::new();
    for branch in &cfg.branches {
        let container = format!("{}_{}", cfg.name, branch.name);
        if op.is_container_running(&container).await.unwrap_or(false) {
            running.push((branch.name.clone(), container));
        }
    }
    if running.is_empty() {
        return Vec::new();
    }

    let runtime = Runtime::resolve();
    let names: Vec<String> = running.iter().map(|(_, c)| c.clone()).collect();

    let mut by_container = match runtime {
        Runtime::Docker => docker_stats(&runtime, &names).await,
        Runtime::Container => container_stats(&runtime, &names).await,
    };

    let mut result = Vec::with_capacity(running.len());
    for (branch, container) in running {
        if let Some(mut r) = by_container.remove(&container) {
            r.branch = branch;
            result.push(r);
        }
    }
    result
}

/// Runs `docker stats --no-stream --format '{{json .}}'` once and parses it.
async fn docker_stats(runtime: &Runtime, names: &[String]) -> HashMap<String, BranchResources> {
    let out = match runtime
        .command()
        .args(runtime.stats_args(names))
        .output()
        .await
    {
        Ok(o) if o.status.success() => o,
        Ok(o) => {
            debug!(
                "docker stats exited {}: {}",
                o.status,
                String::from_utf8_lossy(&o.stderr).trim()
            );
            return HashMap::new();
        }
        Err(e) => {
            debug!("docker stats spawn failed: {}", e);
            return HashMap::new();
        }
    };
    parse_docker_stats(&String::from_utf8_lossy(&out.stdout))
}

/// Parses `docker stats --no-stream --format '{{json .}}'`: one JSON object
/// per line. Keyed by container name.
fn parse_docker_stats(stdout: &str) -> HashMap<String, BranchResources> {
    let mut by_container = HashMap::new();
    for line in stdout.lines().filter(|l| !l.is_empty()) {
        let parsed: DockerStatsLine = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let (mem_used, mem_limit) = parse_pair(&parsed.mem_usage).unwrap_or((0, 0));
        let (net_rx, net_tx) = parse_pair(&parsed.net_io).unwrap_or((0, 0));
        let (blk_r, blk_w) = parse_pair(&parsed.block_io).unwrap_or((0, 0));
        by_container.insert(
            parsed.name.clone(),
            BranchResources {
                branch: String::new(),
                container: parsed.name,
                cpu_pct: parse_pct(&parsed.cpu_perc).unwrap_or(0.0),
                mem_used_bytes: mem_used,
                mem_limit_bytes: mem_limit,
                mem_pct: parse_pct(&parsed.mem_perc).unwrap_or(0.0),
                net_rx_bytes: net_rx,
                net_tx_bytes: net_tx,
                block_read_bytes: blk_r,
                block_write_bytes: blk_w,
                pids: parsed.pids.parse().unwrap_or(0),
            },
        );
    }
    by_container
}

/// One row of `container stats --no-stream --format json` (verified against
/// `container` 1.0.0). Unlike `docker stats`, all metrics are raw numbers and
/// CPU is a *cumulative* microsecond counter — there is no instantaneous
/// percentage, so we derive it from two snapshots (see [`container_stats`]).
#[derive(Deserialize, Clone)]
struct ContainerStatsLine {
    id: String,
    #[serde(rename = "cpuUsageUsec", default)]
    cpu_usage_usec: u64,
    #[serde(rename = "memoryUsageBytes", default)]
    memory_usage_bytes: u64,
    #[serde(rename = "memoryLimitBytes", default)]
    memory_limit_bytes: u64,
    #[serde(rename = "networkRxBytes", default)]
    network_rx_bytes: u64,
    #[serde(rename = "networkTxBytes", default)]
    network_tx_bytes: u64,
    #[serde(rename = "blockReadBytes", default)]
    block_read_bytes: u64,
    #[serde(rename = "blockWriteBytes", default)]
    block_write_bytes: u64,
    #[serde(rename = "numProcesses", default)]
    num_processes: u32,
}

/// Collects `container stats` for the named containers. Apple's CLI reports a
/// cumulative `cpuUsageUsec` rather than a live percentage, so we take two
/// snapshots a short interval apart and compute CPU% from the delta. Memory,
/// network and block I/O come straight from the second snapshot.
async fn container_stats(runtime: &Runtime, names: &[String]) -> HashMap<String, BranchResources> {
    let first = match container_stats_snapshot(runtime, names).await {
        Some(v) => v,
        None => return HashMap::new(),
    };
    let t0 = Instant::now();
    let prev_cpu: HashMap<String, u64> = first
        .iter()
        .map(|l| (l.id.clone(), l.cpu_usage_usec))
        .collect();

    tokio::time::sleep(Duration::from_millis(300)).await;

    // If the second read fails, fall back to the first snapshot with CPU 0.
    let (second, elapsed_us) = match container_stats_snapshot(runtime, names).await {
        Some(v) => (v, t0.elapsed().as_micros() as f64),
        None => (first, 0.0),
    };

    let mut by_container = HashMap::new();
    for line in second {
        let cpu_pct = match prev_cpu.get(&line.id) {
            Some(&prev) if elapsed_us > 0.0 => {
                let delta = line.cpu_usage_usec.saturating_sub(prev) as f64;
                // % of one core; can exceed 100 on multi-core workloads, same
                // convention docker uses.
                (delta / elapsed_us) * 100.0
            }
            _ => 0.0,
        };
        let mem_pct = if line.memory_limit_bytes > 0 {
            (line.memory_usage_bytes as f64 / line.memory_limit_bytes as f64) * 100.0
        } else {
            0.0
        };
        by_container.insert(
            line.id.clone(),
            BranchResources {
                branch: String::new(),
                container: line.id,
                cpu_pct,
                mem_used_bytes: line.memory_usage_bytes,
                mem_limit_bytes: line.memory_limit_bytes,
                mem_pct,
                net_rx_bytes: line.network_rx_bytes,
                net_tx_bytes: line.network_tx_bytes,
                block_read_bytes: line.block_read_bytes,
                block_write_bytes: line.block_write_bytes,
                pids: line.num_processes,
            },
        );
    }
    by_container
}

/// Runs `container stats --no-stream --format json` once, parsing the JSON
/// array. Returns `None` on spawn/exit failure so the caller can bail.
async fn container_stats_snapshot(
    runtime: &Runtime,
    names: &[String],
) -> Option<Vec<ContainerStatsLine>> {
    let out = match runtime
        .command()
        .args(runtime.stats_args(names))
        .output()
        .await
    {
        Ok(o) if o.status.success() => o,
        Ok(o) => {
            debug!(
                "container stats exited {}: {}",
                o.status,
                String::from_utf8_lossy(&o.stderr).trim()
            );
            return None;
        }
        Err(e) => {
            debug!("container stats spawn failed: {}", e);
            return None;
        }
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str::<Vec<ContainerStatsLine>>(stdout.trim()).ok()
}

/// Parses a byte-size string. Recognises both binary (KiB/MiB/...) and
/// decimal (kB/MB/...) suffixes since docker mixes them per metric.
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let split = s
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_digit() || *c == '.'))
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    let (num, suffix) = s.split_at(split);
    let n: f64 = num.parse().ok()?;
    let mult: f64 = match suffix.trim() {
        "B" | "" => 1.0,
        "kB" | "KB" => 1_000.0,
        "MB" => 1_000_000.0,
        "GB" => 1_000_000_000.0,
        "TB" => 1_000_000_000_000.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        "TiB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((n * mult) as u64)
}

pub fn parse_pct(s: &str) -> Option<f64> {
    s.trim().trim_end_matches('%').trim().parse::<f64>().ok()
}

/// Parses `"<a> / <b>"` (e.g. `"12.34MiB / 1.945GiB"`) → `(a_bytes, b_bytes)`.
pub fn parse_pair(s: &str) -> Option<(u64, u64)> {
    let mut parts = s.split('/');
    let a = parse_size(parts.next()?.trim())?;
    let b = parse_size(parts.next()?.trim())?;
    Some((a, b))
}

/// Pretty bytes for CLI output. Matches `fmt.bytes` in the JS UI.
pub fn fmt_bytes(n: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{} {}", n, UNITS[0])
    } else {
        format!("{:.1} {}", v, UNITS[i])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_size_binary_prefixes() {
        assert_eq!(parse_size("0B"), Some(0));
        assert_eq!(parse_size("1KiB"), Some(1024));
        assert_eq!(parse_size("12.5MiB").unwrap(), (12.5 * 1024.0 * 1024.0) as u64);
        assert_eq!(parse_size("2GiB").unwrap(), 2u64 * 1024 * 1024 * 1024);
    }

    #[test]
    fn parse_size_decimal_prefixes() {
        assert_eq!(parse_size("1kB"), Some(1000));
        assert_eq!(parse_size("1.5MB").unwrap(), 1_500_000);
        assert_eq!(parse_size("3GB").unwrap(), 3_000_000_000);
    }

    #[test]
    fn parse_size_rejects_garbage() {
        assert_eq!(parse_size(""), None);
        assert_eq!(parse_size("garbage"), None);
        assert_eq!(parse_size("12XB"), None);
    }

    #[test]
    fn parse_pct_works() {
        assert_eq!(parse_pct("12.34%").unwrap(), 12.34);
        assert_eq!(parse_pct("0%").unwrap(), 0.0);
        assert_eq!(parse_pct("garbage"), None);
    }

    #[test]
    fn parse_pair_handles_spacing() {
        let (a, b) = parse_pair("12.3MiB / 1.95GiB").unwrap();
        assert!(a > 12_000_000 && a < 13_000_000);
        assert!(b > 2_000_000_000 && b < 2_100_000_000);

        let (a, b) = parse_pair("1.2kB / 4.5MB").unwrap();
        assert_eq!(a, 1200);
        assert_eq!(b, 4_500_000);
    }

    #[test]
    fn fmt_bytes_smoke() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(1023), "1023 B");
        assert_eq!(fmt_bytes(1024), "1.0 KiB");
        assert_eq!(fmt_bytes(10 * 1024 * 1024), "10.0 MiB");
    }
}
