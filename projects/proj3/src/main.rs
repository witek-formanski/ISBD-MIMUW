use std::env;
use std::net::IpAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use proj3::{Database, api};
use tokio::net::TcpListener;

const USAGE: &str = "\
Usage: proj3 [--host ADDRESS] [--port PORT] [--data-dir DIRECTORY] [--parallel-queries N]

Options (and environment variables used when an option is not given):
  --host ADDRESS          address to listen on (ISBD_HOST, default 127.0.0.1)
  --port PORT             port to listen on (ISBD_PORT, default 8080)
  --data-dir DIRECTORY    where tables are stored (ISBD_DATA_DIR, default ./isbd-data)
  --parallel-queries N    queries executed at the same time, others wait
                          (ISBD_PARALLEL_QUERIES, default: number of CPUs, at least 2)";

struct Config {
    host: IpAddr,
    port: u16,
    data_dir: PathBuf,
    parallel_queries: usize,
}

impl Config {
    fn load() -> Result<Self, String> {
        let mut host = env::var("ISBD_HOST").unwrap_or_else(|_| "127.0.0.1".into());
        let mut port = env::var("ISBD_PORT").unwrap_or_else(|_| "8080".into());
        let mut data_dir = env::var_os("ISBD_DATA_DIR").unwrap_or_else(|| "isbd-data".into());
        let mut parallel_queries = env::var("ISBD_PARALLEL_QUERIES").ok();
        let mut args = env::args_os().skip(1);
        while let Some(arg) = args.next() {
            let mut value = || {
                args.next()
                    .ok_or_else(|| format!("missing value for {}", arg.to_string_lossy()))
            };
            match arg.to_str() {
                Some("--host") => host = value()?.to_string_lossy().into_owned(),
                Some("--port") => port = value()?.to_string_lossy().into_owned(),
                Some("--data-dir") => data_dir = value()?,
                Some("--parallel-queries") => {
                    parallel_queries = Some(value()?.to_string_lossy().into_owned());
                }
                Some("-h" | "--help") => {
                    println!("{USAGE}");
                    std::process::exit(0);
                }
                _ => return Err(format!("unknown argument {}", arg.to_string_lossy())),
            }
        }
        Ok(Self {
            host: host
                .parse()
                .map_err(|_| format!("invalid host address '{host}'"))?,
            port: port.parse().map_err(|_| format!("invalid port '{port}'"))?,
            data_dir: data_dir.into(),
            parallel_queries: match parallel_queries {
                None => Database::default_parallel_queries(),
                Some(value) => match value.parse() {
                    Ok(count) if count > 0 => count,
                    _ => return Err(format!("invalid number of parallel queries '{value}'")),
                },
            },
        })
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let config = match Config::load() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("Error: {error}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(config).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(config: Config) -> std::io::Result<()> {
    let data_dir = config.data_dir.clone();
    let parallel_queries = config.parallel_queries;
    let database = tokio::task::spawn_blocking(move || Database::open(data_dir, parallel_queries))
        .await
        .map_err(std::io::Error::other)??;
    let listener = TcpListener::bind((config.host, config.port)).await?;
    eprintln!(
        "Listening on http://{}, data directory {}, up to {} queries at once",
        listener.local_addr()?,
        config.data_dir.display(),
        config.parallel_queries
    );
    axum::serve(listener, api::router(Arc::new(database)))
        .with_graceful_shutdown(shutdown_signal())
        .await
}

/// Ctrl+C or SIGTERM (`docker stop`).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
    eprintln!("Shutting down");
}
