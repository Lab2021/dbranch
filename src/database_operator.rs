use std::path::Path;

use tracing::{debug, info};

use crate::{
    config::Config,
    error::AppError,
    runtime::{RunSpec, Runtime},
};

pub trait DatabaseOperator {
    async fn create_database(&self, config: &Config, port: u16, name: &str)
    -> Result<(), AppError>;
    async fn delete_database(&self, config: &Config, name: &str) -> Result<(), AppError>;
    async fn stop_database(&self, config: &Config, name: &str) -> Result<(), AppError>;
    async fn is_container_running(&self, name: &str) -> Result<bool, AppError>;
    /// Idempotent: starts an existing stopped container, or creates a fresh
    /// one if none exists. The right primitive for Resume / Init flows.
    async fn start_or_create(&self, config: &Config, port: u16, name: &str)
    -> Result<(), AppError>;
    /// True if a container with this name exists (running or stopped).
    async fn container_exists(&self, name: &str) -> Result<bool, AppError>;
}

pub struct PostgresOperator {}

impl PostgresOperator {
    pub fn new() -> Self {
        Self {}
    }
}

const DBRANCH_NETWORK: &str = "dbranch-network";
const DEFAULT_DB_NAME: &str = "dbranch";

impl DatabaseOperator for PostgresOperator {
    async fn create_database(
        &self,
        config: &Config,
        port: u16,
        name: &str,
    ) -> Result<(), AppError> {
        info!(
            "Creating PostgreSQL database '{}' for project '{}' on port {}",
            name, config.name, port
        );

        ensure_network().await?;

        let volume_path = Path::new(&config.mount_point)
            .join(&config.name)
            .join(name)
            .join("data");

        std::fs::create_dir_all(&volume_path).map_err(|e| AppError::FileSystem {
            message: format!("Failed to create volume dir {:?}: {}", volume_path, e),
        })?;

        // Run the container as the host user so the bind-mounted volume is
        // writable without root chown gymnastics. Works on any host:
        // - Linux as the dev user: container writes show up as that user
        // - macOS / Docker Desktop: same — Docker Desktop's VM maps the uid
        // See https://github.com/docker-library/docs/tree/master/postgres#arbitrary---user-notes
        // for postgres image's arbitrary-user support.
        let uid = nix::unistd::Uid::current().as_raw();
        let gid = nix::unistd::Gid::current().as_raw();
        let user_arg = format!("{}:{}", uid, gid);

        // Normalize ownership of the volume dir BEFORE postgres starts.
        // Why this is required (and idempotent for fresh dirs):
        //   - `snapshot()` on macOS uses `clonefile(2)`, which preserves the
        //     source's uid/gid. If `main` was created by an earlier dBranch
        //     build that ran the container as `1000:1000` (or a previous
        //     user), the cloned branch inherits foreign ownership and the new
        //     `--user uid:gid` postgres can't read/write its PGDATA.
        //   - Same risk when the user moves data between machines.
        // The one-shot `alpine chown` runs as root inside the VM and can
        // always chown the bind mount, regardless of host-side permissions.
        normalize_ownership(&volume_path, uid, gid).await?;

        let pg = &config.postgres_config;
        let db_name = pg.database.as_deref().unwrap_or(DEFAULT_DB_NAME);
        let container_name = format!("{}_{}", config.name, name);

        // CoW-friendly tuning flags. Default config sets these so branches
        // share extents with `main` as long as possible; see `COW_TUNING_FLAGS`
        // and the README's "Performance: CoW efficiency" section.
        let tuning_args = crate::config::build_postgres_cli_args(pg);

        let runtime = Runtime::resolve();

        // External WAL is a Docker-only optimization. Postgres recycles WAL
        // segments by overwriting same-named 16 MB files, which dirties pages
        // inside the CoW snapshot constantly; bind-mounting pg_wal outside the
        // data dir keeps its extents shared with main.
        //
        // Apple's `container` mounts via virtiofs, where `initdb` cannot chmod
        // the bind-mount root ("Operation not permitted on
        // /var/lib/postgresql/wal"). So on the container backend we keep pg_wal
        // *inside* PGDATA — it rides along in the data-dir clone for branches.
        // The CoW WAL-churn cost is accepted there; correctness first.
        let use_external_wal = runtime == Runtime::Docker;

        // Two code paths converge on the same final layout when external WAL is
        // on (`pg_wal` is a symlink → /var/lib/postgresql/wal in the container):
        //   - First boot (no PG_VERSION yet): set POSTGRES_INITDB_ARGS so
        //     initdb does the right thing natively.
        //   - Existing data dir (branch snapshotted from main): re-route
        //     the just-cloned pg_wal via setup_external_wal_for_branch.
        let host_wal_dir = crate::config::wal_dir_for(&config.name, name);
        if use_external_wal {
            std::fs::create_dir_all(&host_wal_dir).map_err(|e| AppError::FileSystem {
                message: format!("Failed to create wal dir {:?}: {}", host_wal_dir, e),
            })?;
            // Normalise ownership so postgres can write the WAL files.
            normalize_ownership(&host_wal_dir, uid, gid).await?;
        }

        // PG_VERSION lives inside PGDATA (set by env above to
        // `/var/lib/postgresql/data/pgdata`), which corresponds to
        // `<volume_path>/pgdata` on the host. A fresh, never-initd dir
        // has no PG_VERSION; a snapshot from main always does.
        let is_first_init = !volume_path.join("pgdata").join("PG_VERSION").exists();
        if use_external_wal && !is_first_init {
            setup_external_wal_for_branch(&volume_path, &host_wal_dir)?;
        }

        debug!(
            "Setting up PostgreSQL container '{}' (user={}, db={}, volume={:?}, wal={:?}, uid={}, tuning_args={}, first_init={})",
            container_name,
            pg.user,
            db_name,
            volume_path,
            host_wal_dir,
            user_arg,
            tuning_args.len(),
            is_first_init,
        );

        let mut envs = vec![
            ("POSTGRES_USER".to_string(), pg.user.clone()),
            ("POSTGRES_PASSWORD".to_string(), pg.password.clone()),
            ("POSTGRES_DB".to_string(), db_name.to_string()),
            (
                "PGDATA".to_string(),
                "/var/lib/postgresql/data/pgdata".to_string(),
            ),
        ];

        // For a brand-new cluster, point initdb at the external WAL dir so
        // pg_wal is created there from the start (no symlink dance needed).
        if use_external_wal && is_first_init {
            envs.push((
                "POSTGRES_INITDB_ARGS".to_string(),
                format!("--waldir={}", crate::config::CONTAINER_WAL_DIR),
            ));
        }

        // Args appended after the image name. The official postgres image's
        // entrypoint forwards anything that isn't a recognised entrypoint
        // subcommand straight to the `postgres` binary, so our `-c key=value`
        // pairs land where we want them.
        let cmd = if tuning_args.is_empty() {
            Vec::new()
        } else {
            let mut cmd_vec = vec!["postgres".to_string()];
            cmd_vec.extend(tuning_args);
            cmd_vec
        };

        let mut volumes = vec![(
            volume_path.to_string_lossy().into_owned(),
            "/var/lib/postgresql/data".to_string(),
        )];
        if use_external_wal {
            volumes.push((
                host_wal_dir.to_string_lossy().into_owned(),
                crate::config::CONTAINER_WAL_DIR.to_string(),
            ));
        }

        let spec = RunSpec {
            image: &pg.image,
            name: &container_name,
            host_port: port,
            container_port: 5432,
            network: DBRANCH_NETWORK,
            user: &user_arg,
            volumes,
            envs,
            cmd,
        };

        let out = runtime
            .command()
            .args(runtime.run_args(&spec))
            .output()
            .await
            .map_err(|e| AppError::Docker {
                message: format!("Failed to run container {}: {}", container_name, e),
            })?;
        if !out.status.success() {
            return Err(AppError::Docker {
                message: format!(
                    "Failed to run container {}: {}",
                    container_name,
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            });
        }

        info!(
            "PostgreSQL container '{}' created successfully on port {}",
            container_name, port
        );

        Ok(())
    }

    async fn delete_database(&self, config: &Config, name: &str) -> Result<(), AppError> {
        let container_name = format!("{}_{}", config.name, name);
        info!("Deleting PostgreSQL container '{}'", container_name);

        let runtime = Runtime::resolve();

        let stop_output = runtime
            .command()
            .args(["stop", &container_name])
            .output()
            .await
            .map_err(|e| AppError::Docker {
                message: format!("Failed to stop container {}: {}", container_name, e),
            })?;

        if !stop_output.status.success() {
            debug!(
                "Container {} might already be stopped: {}",
                container_name,
                String::from_utf8_lossy(&stop_output.stderr).trim()
            );
        }

        let rm_output = runtime
            .command()
            .args(runtime.rm_args(&container_name))
            .output()
            .await
            .map_err(|e| AppError::Docker {
                message: format!("Failed to remove container {}: {}", container_name, e),
            })?;

        if !rm_output.status.success() {
            debug!(
                "Container {} might already be removed: {}",
                container_name,
                String::from_utf8_lossy(&rm_output.stderr).trim()
            );
        }

        // Clean up the per-branch external WAL dir (created by
        // `create_database`). Errors are non-fatal — the user can also
        // wipe `<dbranch_home>/wal/<project>/` by hand.
        let wal_dir = crate::config::wal_dir_for(&config.name, name);
        if wal_dir.exists() {
            if let Err(e) = std::fs::remove_dir_all(&wal_dir) {
                debug!("Failed to remove external WAL dir {:?}: {}", wal_dir, e);
            }
        }

        info!("PostgreSQL container '{}' deleted successfully", container_name);
        Ok(())
    }

    async fn stop_database(&self, config: &Config, name: &str) -> Result<(), AppError> {
        let container_name = format!("{}_{}", config.name, name);
        info!("Stopping PostgreSQL container '{}'", container_name);

        let runtime = Runtime::resolve();
        let stop_output = runtime
            .command()
            .args(["stop", &container_name])
            .output()
            .await
            .map_err(|e| AppError::Docker {
                message: format!("Failed to stop container {}: {}", container_name, e),
            })?;

        if !stop_output.status.success() {
            debug!(
                "Container {} might already be stopped: {}",
                container_name,
                String::from_utf8_lossy(&stop_output.stderr).trim()
            );
        } else {
            info!("Container {} stopped successfully", container_name);
        }

        Ok(())
    }

    async fn is_container_running(&self, name: &str) -> Result<bool, AppError> {
        debug!("Checking if container '{}' is running", name);
        Ok(Runtime::resolve().is_running(name).await)
    }

    async fn container_exists(&self, name: &str) -> Result<bool, AppError> {
        Ok(Runtime::resolve().exists(name).await)
    }

    async fn start_or_create(
        &self,
        config: &Config,
        port: u16,
        name: &str,
    ) -> Result<(), AppError> {
        let container = format!("{}_{}", config.name, name);

        if self.is_container_running(&container).await.unwrap_or(false) {
            debug!("Container '{}' already running; nothing to do", container);
            return Ok(());
        }

        if self.container_exists(&container).await.unwrap_or(false) {
            info!("Starting existing container '{}'", container);
            let runtime = Runtime::resolve();
            let out = runtime
                .command()
                .args(["start", &container])
                .output()
                .await
                .map_err(|e| AppError::Docker {
                    message: format!("Failed to start container {}: {}", container, e),
                })?;
            if !out.status.success() {
                return Err(AppError::Docker {
                    message: format!(
                        "Container {} did not start: {}",
                        container,
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                });
            }
            return Ok(());
        }

        self.create_database(config, port, name).await
    }
}

/// Runs `VACUUM (FREEZE, ANALYZE)` against the source branch's database
/// before a snapshot is taken. Two wins for CoW:
/// - FREEZE marks tuples as transaction-independent so subsequent `SELECT`s
///   on the clone don't update hint bits (which would dirty pages and
///   break extent sharing).
/// - ANALYZE refreshes planner statistics so the new branch starts with
///   fresh stats — minor compounding benefit.
///
/// Best-effort: returns Ok(()) silently if the source container isn't
/// running (no error to surface — caller can still snapshot the data dir).
/// Surfaces a clear AppError if vacuum itself fails so callers can decide
/// whether to proceed or abort.
pub async fn vacuum_freeze_branch(
    config: &Config,
    branch: &str,
) -> Result<(), AppError> {
    let container = format!("{}_{}", config.name, branch);
    let op = PostgresOperator::new();
    if !op.is_container_running(&container).await.unwrap_or(false) {
        debug!(
            "vacuum_freeze_branch: container '{}' not running; skipping",
            container
        );
        return Ok(());
    }

    let pg = &config.postgres_config;
    let db = pg.database.as_deref().unwrap_or(DEFAULT_DB_NAME);
    let user = &pg.user;

    info!(
        "Running VACUUM (FREEZE, ANALYZE) on '{}' before snapshot…",
        container
    );
    let start = std::time::Instant::now();
    let out = Runtime::resolve()
        .command()
        .args([
            "exec",
            &container,
            "psql",
            "-U",
            user,
            "-d",
            db,
            "-v",
            "ON_ERROR_STOP=1",
            // Three separate -c batches: VACUUM can't run inside an implicit
            // transaction (which psql wraps multi-statement `-c "...; ...;"`
            // in). The bookend CHECKPOINTs are critical — with our CoW tuning
            // (shared_buffers=256MB, synchronous_commit=off, autovacuum=off)
            // recently-written pages can sit in shared memory indefinitely.
            // snapshot::snapshot reads the data dir on disk — if dirty pages
            // never flush, the branch boots with stale (or empty) tables.
            "-c",
            "CHECKPOINT;",
            "-c",
            "VACUUM (FREEZE, ANALYZE);",
            "-c",
            "CHECKPOINT;",
        ])
        .output()
        .await
        .map_err(|e| AppError::Docker {
            message: format!("Failed to spawn vacuum for {}: {}", container, e),
        })?;

    if !out.status.success() {
        return Err(AppError::Database {
            message: format!(
                "VACUUM (FREEZE, ANALYZE) on '{}' failed: {}",
                container,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        });
    }
    info!("VACUUM completed in {:.1}s", start.elapsed().as_secs_f64());
    Ok(())
}

/// Polls `pg_isready` inside the container until the server accepts
/// connections, or gives up after `timeout`. Used before issuing the first
/// SQL command against a freshly-started container — otherwise `CREATE
/// EXTENSION` races initdb on cold start.
pub async fn wait_until_postgres_ready(
    container: &str,
    user: &str,
    db: &str,
    timeout: std::time::Duration,
) -> Result<(), AppError> {
    let start = std::time::Instant::now();
    // We probe via psql over TCP loopback INSIDE the container. The postgres
    // docker-entrypoint runs a transient bootstrap server on the Unix socket
    // during initdb — `pg_isready` (or any Unix-socket probe) returns OK
    // against that bootstrap server, which is the wrong target. Once the
    // bootstrap server shuts down and the real server starts, port 5432
    // begins accepting TCP — that's the signal we actually want.
    // Running an actual `SELECT 1` is the most robust check (some postgres
    // builds have pg_isready quirks); cost is one cheap round trip.
    loop {
        let out = Runtime::resolve()
            .command()
            .args([
                "exec",
                container,
                "psql",
                "-h",
                "127.0.0.1",
                "-p",
                "5432",
                "-U",
                user,
                "-d",
                db,
                "-tA",
                "-c",
                "SELECT 1",
            ])
            .output()
            .await
            .map_err(|e| AppError::Docker {
                message: format!("Failed to probe postgres in {}: {}", container, e),
            })?;
        if out.status.success() && String::from_utf8_lossy(&out.stdout).contains('1') {
            debug!(
                "Container '{}' accepts TCP connections after {:.1}s",
                container,
                start.elapsed().as_secs_f64()
            );
            // Tiny grace period — the entrypoint sometimes accepts one
            // connection just before applying its own post-init steps.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            return Ok(());
        }
        if start.elapsed() > timeout {
            return Err(AppError::Database {
                message: format!(
                    "Postgres in '{}' did not become ready within {:?}",
                    container, timeout
                ),
            });
        }
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    }
}

/// Runs `CREATE EXTENSION IF NOT EXISTS <name>;` for each extension listed
/// in `config.postgres_config.extensions`. Best-effort: errors on a single
/// extension are logged (not fatal) so a missing extension in the image
/// doesn't block the whole project bringing-up.
///
/// Only meaningful on the `main` branch right after `init-postgres`;
/// child branches snapshot main's catalog so they inherit the extensions.
pub async fn apply_extensions(config: &Config, branch: &str) -> Result<(), AppError> {
    let pg = &config.postgres_config;
    if pg.extensions.is_empty() {
        return Ok(());
    }
    let container = format!("{}_{}", config.name, branch);
    let db = pg.database.as_deref().unwrap_or(DEFAULT_DB_NAME);

    // Give the cluster a moment to finish initdb on first start.
    if let Err(e) = wait_until_postgres_ready(
        &container,
        &pg.user,
        db,
        std::time::Duration::from_secs(30),
    )
    .await
    {
        return Err(AppError::Database {
            message: format!("Cannot apply extensions: {}", e),
        });
    }

    for ext in &pg.extensions {
        let name = ext.trim();
        if name.is_empty() {
            continue;
        }
        // Identifier safety: the extension name is interpolated into SQL —
        // restrict to a conservative charset to refuse injection attempts.
        if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            tracing::warn!("Skipping suspicious extension name '{}'", name);
            continue;
        }
        let sql = format!("CREATE EXTENSION IF NOT EXISTS {};", name);
        info!("Creating extension '{}' in {}", name, container);
        let out = Runtime::resolve()
            .command()
            .args([
                "exec",
                &container,
                "psql",
                "-U",
                &pg.user,
                "-d",
                db,
                "-v",
                "ON_ERROR_STOP=1",
                "-c",
                &sql,
            ])
            .output()
            .await
            .map_err(|e| AppError::Docker {
                message: format!("Failed to run CREATE EXTENSION: {}", e),
            })?;
        if !out.status.success() {
            let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
            tracing::warn!(
                "CREATE EXTENSION {} failed in {}: {}",
                name,
                container,
                msg
            );
        }
    }
    Ok(())
}

/// Drops anything sitting at `<volume>/pgdata/pg_wal` (file, dir, or stale
/// symlink) and replaces it with a fresh symlink to the in-container WAL
/// bind-mount path. The actual WAL files are expected to already live in
/// `host_wal_dir` — branch-creation copies them there from the source's
/// external WAL dir via `snapshot::snapshot(src_wal, dest_wal)` BEFORE
/// calling this function.
fn setup_external_wal_for_branch(
    volume_path: &std::path::Path,
    _host_wal_dir: &std::path::Path,
) -> Result<(), AppError> {
    let pgdata = volume_path.join("pgdata");
    let pg_wal = pgdata.join("pg_wal");

    if !pgdata.exists() {
        return Ok(()); // Container will surface a clearer error on its own.
    }

    match std::fs::symlink_metadata(&pg_wal) {
        Ok(m) if m.file_type().is_symlink() => {
            std::fs::remove_file(&pg_wal).map_err(|e| AppError::FileSystem {
                message: format!("Failed to drop stale pg_wal symlink: {}", e),
            })?;
        }
        Ok(m) if m.is_dir() => {
            // Inherited an inline pg_wal from a snapshot of an OLD-style
            // main (pre-external-WAL). Postgres only needs these files
            // for recovery; we can copy them safely.
            //
            // We're already past the external-WAL upgrade path for new
            // projects, so this branch is mostly for back-compat. Move
            // contents into the external dir, then nuke the directory.
            let entries = std::fs::read_dir(&pg_wal).map_err(|e| AppError::FileSystem {
                message: format!("Failed to read pg_wal: {}", e),
            })?;
            for entry in entries {
                let entry = entry.map_err(|e| AppError::FileSystem {
                    message: format!("Failed to iterate pg_wal: {}", e),
                })?;
                let dest = _host_wal_dir.join(entry.file_name());
                let _ = std::fs::rename(entry.path(), &dest);
            }
            std::fs::remove_dir(&pg_wal).map_err(|e| AppError::FileSystem {
                message: format!("Failed to remove pg_wal dir: {}", e),
            })?;
        }
        Ok(_) => {
            return Err(AppError::FileSystem {
                message: format!("Unexpected file at {:?}; refusing to overwrite", pg_wal),
            });
        }
        Err(_) => { /* missing — just create the link */ }
    }

    std::os::unix::fs::symlink(crate::config::CONTAINER_WAL_DIR, &pg_wal).map_err(|e| {
        AppError::FileSystem {
            message: format!("Failed to symlink pg_wal: {}", e),
        }
    })?;
    debug!("pg_wal → {} (external WAL)", crate::config::CONTAINER_WAL_DIR);
    Ok(())
}

async fn ensure_network() -> Result<(), AppError> {
    let runtime = Runtime::resolve();
    // Surface a friendly "is the runtime installed/started?" error here, on
    // the funnel that every container creation passes through.
    runtime.preflight().await?;
    runtime.ensure_network(DBRANCH_NETWORK).await
}

/// Recursively chown a bind-mount path inside an ephemeral `alpine`
/// container (which runs as root and can therefore chown anything in the
/// mount, even files owned by foreign UIDs).
///
/// The call is idempotent — if ownership is already correct, `chown` is a
/// no-op. It typically completes in ~200ms once alpine is cached locally.
async fn normalize_ownership(
    host_path: &Path,
    uid: u32,
    gid: u32,
) -> Result<(), AppError> {
    // Apple's `container` bind-mounts host paths via virtiofs, which maps files
    // to the host user and refuses an in-VM chown ("Operation not permitted",
    // even as root). The mount is already writable as the host uid, so this
    // normalization is both unnecessary and impossible there. It only matters
    // for Docker Desktop, where `clonefile(2)` can preserve a foreign uid from
    // an older build and the one-shot chown fixes it up.
    if Runtime::resolve() == Runtime::Container {
        debug!(
            "Skipping ownership normalization of {} on the container runtime (virtiofs maps to host uid)",
            host_path.display()
        );
        return Ok(());
    }

    let host = host_path.to_string_lossy().into_owned();
    debug!("Normalizing ownership of {} to {}:{}", host, uid, gid);
    let out = Runtime::resolve()
        .command()
        .args([
            "run",
            "--rm",
            "--user",
            "0:0",
            "-v",
            &format!("{}:/data", host),
            "alpine:3",
            "chown",
            "-R",
            &format!("{}:{}", uid, gid),
            "/data",
        ])
        .output()
        .await
        .map_err(|e| AppError::Docker {
            message: format!("Failed to spawn alpine chown: {}", e),
        })?;
    if !out.status.success() {
        return Err(AppError::Docker {
            message: format!(
                "chown of {:?} failed (status {}): {}",
                host_path,
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        });
    }
    Ok(())
}
