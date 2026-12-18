mod detector;
mod history;
mod monitor;
mod terminal;
mod trend;
mod view;
mod wire;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use history::History;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Parser)]
#[command(
    version,
    about = "Watch directional changes in UDP latency between two cooperating hosts."
)]
struct Cli {
    /// Local SQLite incident history (default: $XDG_STATE_HOME/nonius/history.sqlite).
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Answer timestamp probes; bind a reachable address for remote monitoring.
    Serve {
        #[arg(long, default_value = "127.0.0.1:4590")]
        bind: SocketAddr,
    },
    /// Probe a running Nonius responder. Stop with Ctrl-C.
    Monitor(Options),
    /// List completed incidents, newest first.
    Incidents {
        /// Lookback, e.g. 30m, 24h, 7d.
        #[arg(long,default_value="24h",value_parser=lookback)]
        since: i64,
        #[arg(long,default_value_t=50,value_parser=clap::value_parser!(u32).range(1..=10000))]
        limit: u32,
    },
}

#[derive(Args)]
struct Options {
    /// Hostname or IP, optionally with port (default 4590).
    peer: String,
    /// Probes per second.
    #[arg(long,default_value_t=5,value_parser=clap::value_parser!(u32).range(1..=100))]
    hz: u32,
    /// Stop after sending this many probes and draining replies.
    #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
    count: Option<u64>,
    /// Minimum spike threshold; raised automatically for noisy paths.
    #[arg(long,default_value_t=5,value_parser=clap::value_parser!(u32).range(1..=60000))]
    threshold_ms: u32,
    /// Require consecutive matching spike flags spanning this many ms before alerting.
    #[arg(long,default_value_t=0,value_parser=clap::value_parser!(u32).range(0..=60000))]
    min_duration_ms: u32,
    /// Show uncertain probes but omit them from alerts and history.
    #[arg(long)]
    skip_uncertain: bool,
    /// Also watch sustained increases in total transport time (experimental, 5 Hz only).
    #[arg(long,value_parser=clap::value_parser!(u32).range(4..=60000))]
    trend_ms: Option<u32>,
    /// Assumed maximum relative rate error of the clocks in parts per million.
    #[arg(long,default_value_t=200,value_parser=clap::value_parser!(u32).range(0..=100000))]
    ppm: u32,
    /// Deadline for each response.
    #[arg(long,default_value_t=1000,value_parser=clap::value_parser!(u64).range(1..=60000))]
    timeout_ms: u64,
    /// One line per probe, also the default when stdout isn't a terminal.
    #[arg(long, conflicts_with = "quiet")]
    plain: bool,
    /// Print an alert at the start and a summary at the end of each incident.
    #[arg(long)]
    quiet: bool,
    /// Remove older history on writes. At most 10,000 incidents across all peers.
    #[arg(long,default_value_t=7,value_parser=clap::value_parser!(u32).range(1..=3650))]
    retention_days: u32,
}

fn lookback(text: &str) -> Result<i64, String> {
    let unit = match text.chars().last() {
        Some('s') => 1,
        Some('m') => 60,
        Some('h') => 3600,
        Some('d') => 86400,
        _ => return Err("expected a duration like 30m, 24h or 7d".into()),
    };
    text[..text.len() - 1]
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(unit))
        .ok_or_else(|| "invalid duration".into())
}

fn epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn database(path: Option<PathBuf>) -> Result<History> {
    let path = match path {
        Some(p) => p,
        None => {
            let root = std::env::var_os("XDG_STATE_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| std::env::var_os("HOME").map(|v| PathBuf::from(v).join(".local/state")))
                .context("set HOME or pass --db PATH")?;
            root.join("nonius/history.sqlite")
        }
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    History::open(&path)
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    // Apply before starting the signal thread. Includes SQLite WAL and SHM.
    nix::sys::stat::umask(nix::sys::stat::Mode::S_IRWXG | nix::sys::stat::Mode::S_IRWXO);
    let stop = Arc::new(AtomicBool::new(false));
    let signal = stop.clone();
    ctrlc::set_handler(move || signal.store(true, Ordering::Relaxed))?;
    match cli.command {
        Command::Serve { bind } => wire::serve(bind, &stop),
        Command::Monitor(opts) => {
            if opts.trend_ms.is_some() && opts.hz != 5 {
                bail!("--trend-ms requires --hz 5");
            }
            if opts
                .trend_ms
                .is_some_and(|v| u64::from(v) >= opts.timeout_ms)
                || u64::from(opts.threshold_ms) >= opts.timeout_ms
            {
                bail!("thresholds must be below --timeout-ms or replies will expire before the threshold is reached");
            }
            if opts.peer.is_empty() {
                bail!("missing peer");
            }
            monitor::run(opts, database(cli.db)?, &stop)
        }
        Command::Incidents { since, limit } => {
            let db = database(cli.db)?;
            let events = db.list(epoch_secs() - since, limit as usize)?;
            if events.is_empty() {
                println!("No completed incidents in this period.");
            } else {
                println!("Ended (UTC)          Incident          Span      Peak   Peer");
                for event in events {
                    println!("{}", db.line(&event)?);
                }
            }
            Ok(())
        }
    }
}

fn main() -> Result<()> {
    match run() {
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe) =>
        {
            Ok(())
        }
        result => result,
    }
}
