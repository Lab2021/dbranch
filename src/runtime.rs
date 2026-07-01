//! Container runtime abstraction: Docker vs Apple's `container`.
//!
//! dBranch can drive either the `docker` CLI (default, any platform with a
//! Docker daemon) or Apple's [`container`](https://github.com/apple/container)
//! CLI (native on macOS 26 + Apple Silicon). The two CLIs are almost 1:1, so
//! most call-sites only need the right binary name via [`Runtime::command`].
//! This module concentrates the handful of real differences:
//!
//! | operation        | docker                              | container                  |
//! |------------------|-------------------------------------|----------------------------|
//! | logs N lines     | `logs --tail N`                     | `logs -n N`                |
//! | restart policy   | `--restart no`                      | (none — omitted)           |
//! | remove           | `rm -v`                             | `rm`                       |
//! | running status   | `inspect --format {{.State.Running}}` | parse `ls --format json` |
//! | stats JSON       | `{{json .}}` per line               | `--format json`            |
//!
//! `run`/`exec`/`stop`/`start`/`network ls|create` share identical syntax, so
//! call-sites build those args themselves and only borrow the binary.
//!
//! NOTE: Apple's `container inspect`/`stats`/`ls` JSON schema is not publicly
//! documented and `container` is not installable on the dev box used to write
//! this. The parsing for the `Container` backend is best-effort and flagged
//! with `VERIFY` comments — confirm field names against real output on a
//! macOS 26 / Apple Silicon machine.

use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::error::AppError;

/// The container runtime backend. Serialized into the registry as a lowercase
/// string (`"docker"` / `"container"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runtime {
    #[default]
    Docker,
    Container,
}

/// Parameters for launching a long-lived (detached) container. Mirrors the
/// subset of `docker run` flags dBranch actually uses.
pub struct RunSpec<'a> {
    pub image: &'a str,
    pub name: &'a str,
    pub host_port: u16,
    pub container_port: u16,
    pub network: &'a str,
    pub user: &'a str,
    /// `(host_path, container_path)` bind mounts.
    pub volumes: Vec<(String, String)>,
    /// `(key, value)` environment variables.
    pub envs: Vec<(String, String)>,
    /// Args appended after the image (e.g. `["postgres", "-c", "k=v"]`).
    pub cmd: Vec<String>,
}

impl Runtime {
    /// Resolves the active backend. Precedence:
    /// 1. `DBRANCH_RUNTIME` env var (`docker` | `container`)
    /// 2. the `runtime` field persisted in the registry
    /// 3. [`Runtime::Docker`] (default)
    ///
    /// Resolved per call so the Web UI toggle (which rewrites the registry)
    /// takes effect without restarting the server.
    pub fn resolve() -> Self {
        if let Ok(v) = std::env::var(crate::config::ENV_DBRANCH_RUNTIME) {
            match Runtime::from_label(&v) {
                Some(rt) => return rt,
                None => debug!(
                    "Ignoring unknown {}='{}' (expected docker|container)",
                    crate::config::ENV_DBRANCH_RUNTIME,
                    v
                ),
            }
        }
        crate::config::Registry::load()
            .map(|r| r.runtime)
            .unwrap_or_default()
    }

    /// Parses a backend label (`docker` | `container` | `apple`), accepting
    /// any case and surrounding whitespace.
    pub fn from_label(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "docker" => Some(Runtime::Docker),
            "container" | "apple" => Some(Runtime::Container),
            _ => None,
        }
    }

    /// True if `DBRANCH_RUNTIME` is set to a recognised value — in which case
    /// it overrides the persisted registry setting.
    pub fn env_override() -> bool {
        std::env::var(crate::config::ENV_DBRANCH_RUNTIME)
            .ok()
            .and_then(|v| Runtime::from_label(&v))
            .is_some()
    }

    /// The CLI binary name.
    pub fn bin(&self) -> &'static str {
        match self {
            Runtime::Docker => "docker",
            Runtime::Container => "container",
        }
    }

    /// A fresh async command for this backend's binary.
    pub fn command(&self) -> tokio::process::Command {
        tokio::process::Command::new(self.bin())
    }

    /// A fresh blocking command — used for the interactive `exec -it` psql
    /// shell, which must inherit the real TTY.
    pub fn command_blocking(&self) -> std::process::Command {
        std::process::Command::new(self.bin())
    }

    /// Args for `<bin> logs` returning the last `tail` lines. Docker spells the
    /// flag `--tail`; Apple's `container` spells it `-n`.
    pub fn logs_args(&self, container: &str, tail: usize) -> Vec<String> {
        let tail_flag = match self {
            Runtime::Docker => "--tail",
            Runtime::Container => "-n",
        };
        vec![
            "logs".into(),
            tail_flag.into(),
            tail.to_string(),
            container.into(),
        ]
    }

    /// Args to remove a (stopped) container. Docker also drops anonymous
    /// volumes with `-v`; `container` has no such flag (and we only use bind
    /// mounts, so there is nothing extra to clean).
    pub fn rm_args(&self, container: &str) -> Vec<String> {
        match self {
            Runtime::Docker => vec!["rm".into(), "-v".into(), container.into()],
            Runtime::Container => vec!["rm".into(), container.into()],
        }
    }

    /// Builds the full `run` argument vector for a detached container.
    /// Intentionally omits any `--restart` policy: `container` has none and
    /// "no" is already Docker's default.
    pub fn run_args(&self, spec: &RunSpec<'_>) -> Vec<String> {
        let mut a: Vec<String> = vec![
            "run".into(),
            "-d".into(),
            "--name".into(),
            spec.name.into(),
            "-p".into(),
            format!("{}:{}", spec.host_port, spec.container_port),
            "--network".into(),
            spec.network.into(),
            "-u".into(),
            spec.user.into(),
        ];
        for (host, cont) in &spec.volumes {
            a.push("-v".into());
            a.push(format!("{}:{}", host, cont));
        }
        for (k, v) in &spec.envs {
            a.push("-e".into());
            a.push(format!("{}={}", k, v));
        }
        a.push(spec.image.into());
        a.extend(spec.cmd.iter().cloned());
        a
    }

    /// Stats args for a single snapshot in JSON. Docker emits one JSON object
    /// per line via the `{{json .}}` template; `container` takes `--format
    /// json`. The respective parsers live in `docker_stats.rs`.
    pub fn stats_args(&self, containers: &[String]) -> Vec<String> {
        let mut a: Vec<String> = vec!["stats".into(), "--no-stream".into(), "--format".into()];
        match self {
            Runtime::Docker => a.push("{{json .}}".into()),
            Runtime::Container => a.push("json".into()),
        }
        a.extend(containers.iter().cloned());
        a
    }

    /// True if the named container exists *and* is currently running.
    pub async fn is_running(&self, name: &str) -> bool {
        match self {
            Runtime::Docker => {
                // `--format` is far more robust than substring-matching the
                // full inspect JSON: stdout is exactly "true\n" or "false\n".
                match self
                    .command()
                    .args(["inspect", "--format", "{{.State.Running}}", name])
                    .output()
                    .await
                {
                    Ok(o) if o.status.success() => {
                        String::from_utf8_lossy(&o.stdout).trim() == "true"
                    }
                    _ => false,
                }
            }
            Runtime::Container => {
                // `container ls` (without -a) lists only running containers,
                // so a name match means "running" without needing the inspect
                // schema. VERIFY: confirm the JSON key for the container name.
                match self
                    .command()
                    .args(["ls", "--format", "json"])
                    .output()
                    .await
                {
                    Ok(o) if o.status.success() => {
                        json_lists_container(&String::from_utf8_lossy(&o.stdout), name)
                    }
                    _ => false,
                }
            }
        }
    }

    /// True if a container with this name exists (running or stopped).
    pub async fn exists(&self, name: &str) -> bool {
        match self {
            Runtime::Docker => matches!(
                self.command().args(["inspect", name]).output().await,
                Ok(o) if o.status.success()
            ),
            Runtime::Container => {
                match self
                    .command()
                    .args(["ls", "-a", "--format", "json"])
                    .output()
                    .await
                {
                    Ok(o) if o.status.success() => {
                        json_lists_container(&String::from_utf8_lossy(&o.stdout), name)
                    }
                    _ => false,
                }
            }
        }
    }

    /// Ensures the user-defined network `net` exists, creating it if missing.
    /// `network ls`/`network create` share syntax across both backends.
    pub async fn ensure_network(&self, net: &str) -> Result<(), AppError> {
        let ls = self
            .command()
            .args(["network", "ls"])
            .output()
            .await
            .map_err(|e| AppError::Docker {
                message: format!("Failed to list {} networks: {}", self.bin(), e),
            })?;

        if ls.status.success() && String::from_utf8_lossy(&ls.stdout).contains(net) {
            debug!("{} network '{}' already exists", self.bin(), net);
            return Ok(());
        }

        debug!("Creating {} network '{}'", self.bin(), net);
        let out = self
            .command()
            .args(["network", "create", net])
            .output()
            .await
            .map_err(|e| AppError::Docker {
                message: format!("Failed to create {} network: {}", self.bin(), e),
            })?;
        if !out.status.success() {
            // Tolerate a lost race (another process created it first).
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !stderr.contains("already exists") {
                return Err(AppError::Docker {
                    message: format!(
                        "Failed to create {} network '{}': {}",
                        self.bin(),
                        net,
                        stderr.trim()
                    ),
                });
            }
        }
        Ok(())
    }

    /// Verifies the backend binary is usable, returning an actionable error if
    /// not. For the `container` backend the most common cause is a missing
    /// install or a stopped system service (`container system start`).
    pub async fn preflight(&self) -> Result<(), AppError> {
        match self.command().arg("--version").output().await {
            Ok(o) if o.status.success() => Ok(()),
            Ok(o) => Err(AppError::Docker {
                message: format!(
                    "`{} --version` failed: {}",
                    self.bin(),
                    String::from_utf8_lossy(&o.stderr).trim()
                ),
            }),
            Err(e) => {
                let hint = match self {
                    Runtime::Docker => {
                        "is Docker installed and the daemon running?".to_string()
                    }
                    Runtime::Container => format!(
                        "install Apple's `container` (macOS 26 + Apple Silicon) and run \
                         `container system start`. Original error: {}",
                        e
                    ),
                };
                Err(AppError::Docker {
                    message: format!("cannot run `{}` — {}", self.bin(), hint),
                })
            }
        }
    }
}

/// Does the `container ls [-a] --format json` output list a container named
/// `name`? Apple's `container` uses the assigned `--name` as the container ID,
/// exposed as the top-level `"id"` of each array element (verified against
/// `container` 1.0.0). `ls` without `-a` only lists running containers, so a
/// match there means "running"; `ls -a` means "exists".
fn json_lists_container(stdout: &str, name: &str) -> bool {
    match serde_json::from_str::<serde_json::Value>(stdout) {
        Ok(serde_json::Value::Array(items)) => items
            .iter()
            .any(|it| it.get("id").and_then(|v| v.as_str()) == Some(name)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_serde_roundtrip() {
        assert_eq!(
            serde_json::to_string(&Runtime::Docker).unwrap(),
            "\"docker\""
        );
        assert_eq!(
            serde_json::to_string(&Runtime::Container).unwrap(),
            "\"container\""
        );
        assert_eq!(
            serde_json::from_str::<Runtime>("\"container\"").unwrap(),
            Runtime::Container
        );
    }

    #[test]
    fn logs_flag_differs_by_backend() {
        assert_eq!(
            Runtime::Docker.logs_args("proj_main", 100),
            vec!["logs", "--tail", "100", "proj_main"]
        );
        assert_eq!(
            Runtime::Container.logs_args("proj_main", 100),
            vec!["logs", "-n", "100", "proj_main"]
        );
    }

    #[test]
    fn rm_drops_volumes_only_on_docker() {
        assert_eq!(Runtime::Docker.rm_args("c"), vec!["rm", "-v", "c"]);
        assert_eq!(Runtime::Container.rm_args("c"), vec!["rm", "c"]);
    }

    #[test]
    fn run_args_have_no_restart_flag() {
        let spec = RunSpec {
            image: "postgres:17-alpine",
            name: "proj_main",
            host_port: 7000,
            container_port: 5432,
            network: "dbranch-network",
            user: "1000:1000",
            volumes: vec![("/h/data".into(), "/var/lib/postgresql/data".into())],
            envs: vec![("POSTGRES_USER".into(), "u".into())],
            cmd: vec!["postgres".into(), "-c".into(), "autovacuum=off".into()],
        };
        let args = Runtime::Docker.run_args(&spec);
        assert!(!args.iter().any(|a| a == "--restart"));
        assert!(args.contains(&"-d".to_string()));
        assert!(args.contains(&"7000:5432".to_string()));
        assert!(args.contains(&"/h/data:/var/lib/postgresql/data".to_string()));
        assert!(args.contains(&"POSTGRES_USER=u".to_string()));
        // image precedes the appended command
        let img = args.iter().position(|a| a == "postgres:17-alpine").unwrap();
        let cmd = args.iter().position(|a| a == "autovacuum=off").unwrap();
        assert!(img < cmd);
    }

    #[test]
    fn stats_format_differs_by_backend() {
        let names = vec!["a".to_string()];
        assert!(Runtime::Docker.stats_args(&names).contains(&"{{json .}}".to_string()));
        assert!(Runtime::Container.stats_args(&names).contains(&"json".to_string()));
    }

    #[test]
    fn json_container_match_array_of_objects() {
        let out = r#"[{"id":"proj_main","status":"running"},{"id":"proj_dev"}]"#;
        assert!(json_lists_container(out, "proj_main"));
        assert!(json_lists_container(out, "proj_dev"));
        assert!(!json_lists_container(out, "proj_other"));
    }
}
