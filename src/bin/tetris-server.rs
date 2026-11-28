use clap::{Parser, ValueEnum};
use std::io;
use std::path::PathBuf;

use p5_tetris::server_threads::{self, ServerConfig};

#[derive(Clone, ValueEnum)]
enum Mode {
    MultiProcess,
    Threads,
    Async,
}

#[derive(Parser)]
struct Cli {
    #[arg(long)]
    resources: PathBuf,

    #[arg(long)]
    port: u16,

    #[arg(long, value_enum)]
    mode: Mode,

    #[arg(long)]
    trace_dir: Option<PathBuf>,

    #[arg(long, default_value_t = 18000)]
    max_game_ticks: usize,

    #[arg(long)]
    tick_stats: Option<PathBuf>,

    #[arg(long, default_value = "leaderboard.json")]
    leaderboard_path: PathBuf,
}

fn main() -> io::Result<()> {
    let args = Cli::parse();

    let config = ServerConfig {
        resources: args.resources,
        port: args.port,
        trace_dir: args.trace_dir,
        max_game_ticks: args.max_game_ticks,
        tick_stats: args.tick_stats,
        leaderboard_path: args.leaderboard_path,
    };

    match args.mode {
        Mode::Threads => server_threads::run(config),

        Mode::MultiProcess => {
            Err(io::Error::other(
                "Multi-process server not implemented",
            ))
        }

        Mode::Async => {
            Err(io::Error::other(
                "Async server not implemented",
            ))
        }
    }
}