#![deny(unsafe_code)]

// Track A wp-a-perf-followups.md Lot 1.7: use jemalloc on Linux so
// the heap returns freed pages to the OS aggressively (paired with
// the MALLOC_CONF=dirty_decay_ms:0,muzzy_decay_ms:0 in the runtime
// Dockerfile). Eliminates the ~700 MiB of phantom Surch RSS that
// the glibc default left mapped after `_refresh` finalized the
// PostingsBuilder.
#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

use std::{env, error::Error};

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 7700;
const HELP: &str = "\
surch-api

Run the local Surch HTTP API server.

Environment:
  SURCH_HOST      Bind host, defaults to 127.0.0.1
  SURCH_PORT      Bind port, defaults to 7700
  SURCH_DATA_DIR  Persist indices under this directory and reopen them at
                  start (unset: in-memory only). See docs/ops/persistence.md
  SURCH_MEMORY_LIMIT_BYTES    Process memory budget for scroll sizing (bytes)
  SURCH_SEARCH_THREADS         Search workers (default: available CPU budget)
  SURCH_SEARCH_QUEUE_CAPACITY  Waiting HTTP requests (default: 1000)
  SURCH_SEARCH_QUEUE_BYTES     Waiting unit and admitted _msearch body bytes (default: 67108864)
  SURCH_SEARCH_QUEUE_MAX_WAIT_MS  Maximum HTTP queue wait in ms (default: 60000, 0: unlimited)
  SURCH_SEARCH_MAX_DURATION_MS Longest execution of one search, 0 for no limit (default: 60000)
  SURCH_SEARCH_MEMORY_LIMIT_BYTES Heap one search may hold per worker, 0 for no limit (default: 536870912)
  SURCH_BULK_THREADS           _bulk requests applied at once (default: available CPU budget)
  SURCH_BULK_QUEUE_CAPACITY    Waiting _bulk requests (default: 10000)
  SURCH_BULK_QUEUE_BYTES       Waiting _bulk body bytes (default: 268435456)
";

#[derive(Debug, Eq, PartialEq)]
enum RunMode {
    Serve,
    Help,
}

#[derive(Debug, Eq, PartialEq)]
struct ServerConfig {
    host: String,
    port: u16,
}

impl ServerConfig {
    fn bind_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

fn server_config_from_env<I, K, V>(vars: I) -> Result<ServerConfig, std::num::ParseIntError>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str>,
    V: AsRef<str>,
{
    let mut host = DEFAULT_HOST.to_owned();
    let mut port = DEFAULT_PORT;

    for (key, value) in vars {
        match key.as_ref() {
            "SURCH_HOST" => host = value.as_ref().to_owned(),
            "SURCH_PORT" => port = value.as_ref().parse()?,
            _ => {}
        }
    }

    Ok(ServerConfig { host, port })
}

/// MVP L6: `SURCH_DATA_DIR` when set to a non-empty path.
fn data_dir_from_env<I, K, V>(vars: I) -> Option<std::path::PathBuf>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str>,
    V: AsRef<str>,
{
    vars.into_iter()
        .find(|(key, _)| key.as_ref() == surch_api::persist::DATA_DIR_ENV)
        .map(|(_, value)| value.as_ref().trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
}

fn run_mode_from_args<I, S>(args: I) -> RunMode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    if args
        .into_iter()
        .skip(1)
        .any(|arg| matches!(arg.as_ref(), "-h" | "--help"))
    {
        RunMode::Help
    } else {
        RunMode::Serve
    }
}

/// Default idle interval of the small-index auto-commit (ms).
const AUTO_COMMIT_INTERVAL_MS_DEFAULT: u64 = 1_000;
/// Default size bound of an auto-committed index (live documents).
const AUTO_COMMIT_MAX_DOCS_DEFAULT: u32 = 100_000;

/// MVP L6: with a data directory, commit small indices left with
/// uncommitted writes once they stay idle for one interval, so a single
/// acknowledged write (matchID's restore marker) survives a restart.
/// `SURCH_AUTO_COMMIT_INTERVAL_MS=0` disables it;
/// `SURCH_AUTO_COMMIT_MAX_DOCS` bounds the index size it applies to.
fn spawn_idle_auto_commit(app: &surch_api::state::AppState) -> Option<tokio::task::JoinHandle<()>> {
    app.data_dir()?;
    let interval_ms = env::var("SURCH_AUTO_COMMIT_INTERVAL_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(AUTO_COMMIT_INTERVAL_MS_DEFAULT);
    if interval_ms == 0 {
        return None;
    }
    let max_docs = env::var("SURCH_AUTO_COMMIT_MAX_DOCS")
        .ok()
        .and_then(|raw| raw.parse::<u32>().ok())
        .unwrap_or(AUTO_COMMIT_MAX_DOCS_DEFAULT);
    let app = app.clone();
    Some(tokio::spawn(async move {
        let mut previous = std::collections::BTreeMap::new();
        let mut ticker = tokio::time::interval(std::time::Duration::from_millis(interval_ms));
        loop {
            ticker.tick().await;
            let app = app.clone();
            let carried = std::mem::take(&mut previous);
            match tokio::task::spawn_blocking(move || {
                let mut carried = carried;
                app.auto_commit_idle_small_indices(&mut carried, max_docs);
                carried
            })
            .await
            {
                Ok(carried) => previous = carried,
                Err(error) => eprintln!("surch-api: idle auto-commit tick failed: {error}"),
            }
        }
    }))
}

/// Below this many open files a server says so when it starts. Elasticsearch
/// asks for as many.
const LOW_FILE_LIMIT: u64 = 65_535;
/// Files open whatever the indices: standard streams, sockets, runtime, and
/// what the commits and merges in progress open for a moment.
const FILES_BESIDE_INDICES: u64 = 200;

/// The soft limit of open files in the text of `/proc/self/limits`. `None` if
/// there is no limit.
fn soft_file_limit(limits: &str) -> Option<u64> {
    let line = limits
        .lines()
        .find_map(|line| line.strip_prefix("Max open files"))?;
    line.split_whitespace().next()?.parse().ok()
}

fn warn_of_a_low_file_limit() {
    let limits = std::fs::read_to_string("/proc/self/limits").unwrap_or_default();
    let Some(limit) = soft_file_limit(&limits).filter(|&limit| limit < LOW_FILE_LIMIT) else {
        return;
    };
    // A small idle index holds one file: its `_source`.
    let indices = limit.saturating_sub(FILES_BESIDE_INDICES);
    tracing::warn!(
        limit,
        indices,
        "the limit of open files is low: it leaves room for about {indices} small indices, \
         fewer with large ones or many connections; raise it to {LOW_FILE_LIMIT} \
         (docs/ops/file-descriptors.md)"
    );
}

// Install both handlers before serving any writes.
#[cfg(unix)]
fn shutdown_signal() -> std::io::Result<impl std::future::Future<Output = ()>> {
    use tokio::signal::unix::{signal, SignalKind};

    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = term.recv() => (),
            _ = interrupt.recv() => (),
        }
    })
}

#[cfg(not(unix))]
fn shutdown_signal() -> std::io::Result<impl std::future::Future<Output = ()>> {
    Ok(async { tokio::signal::ctrl_c().await.expect("Ctrl-C handler") })
}

fn commit_on_shutdown(app: &surch_api::state::AppState) -> std::io::Result<()> {
    if app.data_dir().is_none() {
        return Ok(());
    }
    let mut failed = false;
    for index in app.index_names() {
        if let Err(error) = app.refresh_index(&index) {
            eprintln!("surch-api: shutdown commit failed for {index}: {error}");
            failed = true;
        }
    }
    if failed {
        return Err(std::io::Error::other("shutdown commit failed"));
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    if run_mode_from_args(env::args()) == RunMode::Help {
        print!("{HELP}");
        return Ok(());
    }

    surch_api::telemetry::init_telemetry();
    warn_of_a_low_file_limit();

    let config = server_config_from_env(env::vars())?;
    let bind_addr = config.bind_addr();
    let listener = tokio::net::TcpListener::bind(&bind_addr).await?;

    // MVP L6 (`docs/ops/persistence.md`): opt-in data directory. Unset keeps
    // the historical in-memory engine bit-for-bit. Set, every committed
    // index is reopened from its manifest before the listener accepts a
    // request; any corrupt or version-mismatched file aborts the start.
    let shared = match data_dir_from_env(env::vars()) {
        Some(root) => {
            // Spill tempfiles on the data directory's filesystem: sealing a
            // segment then hard-links it into its index directory. Before the
            // indices are opened, which moves their small segments there.
            surch_index::postings::set_spill_dir(Some(root.join("tmp")));
            let app = surch_api::state::AppState::open_with_data_dir(&root).map_err(|error| {
                eprintln!(
                    "surch-api: cannot open {} {}: {error}",
                    surch_api::persist::DATA_DIR_ENV,
                    root.display()
                );
                error
            })?;
            eprintln!(
                "surch-api: data directory {} opened ({} indices)",
                root.display(),
                app.index_names().len()
            );
            surch_api::AppRouterState {
                app,
                ..Default::default()
            }
        }
        None => surch_api::AppRouterState::default(),
    };
    let signal = shutdown_signal()?;
    let app = shared.app.clone();
    let auto_commit = spawn_idle_auto_commit(&app);
    let slm_scheduler = surch_api::slm::scheduler::spawn(
        surch_api::slm::SchedulerConfig::default(),
        shared.slm_policies.clone(),
        shared.snapshot_repositories.clone(),
        shared.app.clone(),
    );

    eprintln!("surch-api listening on http://{}", listener.local_addr()?);
    let shutdown_app = app.clone();
    axum::serve(listener, surch_api::app_router_with_state(shared))
        .with_graceful_shutdown(async move {
            signal.await;
            shutdown_app.refuse_waiting_searches();
        })
        .await?;

    // All accepted HTTP requests have drained. Stop scheduling new work.
    // An already running idle commit serializes on the same store lock.
    drop(slm_scheduler);
    if let Some(task) = auto_commit {
        task.abort();
    }
    commit_on_shutdown(&app)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        data_dir_from_env, run_mode_from_args, server_config_from_env, soft_file_limit, RunMode,
    };

    #[test]
    fn soft_file_limit_is_the_first_column() {
        let limits = |soft: &str| {
            format!(
                "Limit                     Soft Limit           Hard Limit           Units     \n\
                 Max processes             127000               127000               processes \n\
                 Max open files            {soft}                 1048576              files     \n"
            )
        };
        assert_eq!(soft_file_limit(&limits("1024")), Some(1024));
        assert_eq!(soft_file_limit(&limits("unlimited")), None);
        assert_eq!(soft_file_limit(""), None);
    }

    #[test]
    fn data_dir_is_opt_in() {
        assert_eq!(data_dir_from_env(std::iter::empty::<(&str, &str)>()), None);
        assert_eq!(data_dir_from_env([("SURCH_DATA_DIR", "  ")]), None);
        assert_eq!(
            data_dir_from_env([("SURCH_DATA_DIR", "/var/lib/surch")]),
            Some(std::path::PathBuf::from("/var/lib/surch"))
        );
    }

    #[test]
    fn server_config_uses_default_loopback_address() {
        let config = server_config_from_env(std::iter::empty::<(&str, &str)>())
            .expect("default server config should be valid");

        assert_eq!(config.host, "127.0.0.1");
        assert_eq!(config.port, 7700);
        assert_eq!(config.bind_addr(), "127.0.0.1:7700");
    }

    #[test]
    fn server_config_uses_surch_host_and_port_env() {
        let config = server_config_from_env([("SURCH_HOST", "0.0.0.0"), ("SURCH_PORT", "17700")])
            .expect("configured server config should be valid");

        assert_eq!(config.host, "0.0.0.0");
        assert_eq!(config.port, 17700);
        assert_eq!(config.bind_addr(), "0.0.0.0:17700");
    }

    #[test]
    fn cli_help_request_is_detected_before_server_start() {
        assert_eq!(run_mode_from_args(["surch-api", "--help"]), RunMode::Help);
        assert_eq!(run_mode_from_args(["surch-api", "-h"]), RunMode::Help);
        assert_eq!(run_mode_from_args(["surch-api"]), RunMode::Serve);
    }
}
