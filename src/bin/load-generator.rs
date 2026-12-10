use clap::Parser;
use std::path::PathBuf;
use std::time::Duration;

use p5_tetris::load_generator::{self, LoadConfig, Tier};

/// Run N concurrent Tetris bots against a server (part 5 workload).
#[derive(Parser)]
struct Cli {
    /// Server address, host:port.
    #[arg(long)]
    server: String,

    #[arg(long)]
    resources: PathBuf,

    /// Number of concurrent bots (N).
    #[arg(short = 'n', long)]
    bots: usize,

    /// Workload length in seconds (the spec requires >= 1800 for real runs).
    #[arg(long, default_value_t = 1800)]
    duration_secs: u64,

    /// Username prefix. Must be unique per load-generator instance/VM.
    #[arg(long, default_value = "lg")]
    prefix: String,

    /// Comma-separated skill tiers, assigned round-robin to bots.
    /// Options: pro, strong, mid, weak, dropper.
    #[arg(long, default_value = "pro,strong,mid,weak")]
    tiers: String,

    /// Mean idle time between games (exponential). Used as is when
    /// --target-active is 0, otherwise only until enough games have finished.
    #[arg(long, default_value_t = 5.0)]
    mean_idle_secs: f64,

    /// Target fraction of bots queued or playing; adapts the idle time.
    /// Set to 0 to disable and use a fixed --mean-idle-secs.
    #[arg(long, default_value_t = 0.8)]
    target_active: f64,

    /// Spread first arrivals uniformly over this many seconds.
    #[arg(long, default_value_t = 30)]
    ramp_secs: u64,

    /// Output directory for games-<prefix>.csv and status-<prefix>.csv.
    #[arg(long, default_value = "results/loadgen")]
    out: PathBuf,

    #[arg(long, default_value_t = 10)]
    status_secs: u64,

    #[arg(long, default_value_t = 4414)]
    seed: u64,

    /// Tokio worker threads (default: number of CPUs).
    #[arg(long)]
    threads: Option<usize>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Cli::parse();

    let tiers = args
        .tiers
        .split(',')
        .map(|t| Tier::parse(t.trim()).ok_or_else(|| format!("unknown tier {t:?}")))
        .collect::<Result<Vec<_>, _>>()?;
    if tiers.is_empty() {
        return Err("need at least one tier".into());
    }

    let config = LoadConfig {
        server: args.server,
        resources: args.resources,
        bots: args.bots,
        duration: Duration::from_secs(args.duration_secs),
        prefix: args.prefix,
        tiers,
        mean_idle: Duration::from_secs_f64(args.mean_idle_secs),
        target_active: (args.target_active > 0.0).then_some(args.target_active.min(0.99)),
        ramp: Duration::from_secs(args.ramp_secs),
        out: args.out,
        status_interval: Duration::from_secs(args.status_secs.max(1)),
        seed: args.seed,
    };

    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    if let Some(threads) = args.threads {
        builder.worker_threads(threads);
    }
    builder.build()?.block_on(load_generator::run(config))?;
    Ok(())
}
