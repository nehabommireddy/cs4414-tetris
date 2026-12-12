use clap::{Parser, ValueEnum};
use std::io;
#[cfg(unix)]
use std::net::TcpStream;
use std::path::PathBuf;

#[cfg(unix)]
use p5_tetris::game_session;
#[cfg(unix)]
use p5_tetris::leaderboard::MatchResult;
use p5_tetris::server_async;
use p5_tetris::server_processes;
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

    /// Append one CSV line per finished game (queue times, Elo gap, result).
    #[arg(long)]
    match_stats: Option<PathBuf>,

    #[arg(long, hide = true)]
    internal_game_child: bool,

    #[arg(long, hide = true)]
    game_id: Option<u64>,
}

fn main() -> io::Result<()> {
    let args = Cli::parse();

    if args.internal_game_child {
        if !matches!(&args.mode, Mode::MultiProcess) {
            return Err(io::Error::other(
                "Internal game child must use multi-process mode",
            ));
        }
        return run_game_child(args);
    }

    if args.game_id.is_some() {
        return Err(io::Error::other(
            "--game-id is only valid for an internal game child",
        ));
    }

    let config = ServerConfig {
        resources: args.resources,
        port: args.port,
        trace_dir: args.trace_dir,
        max_game_ticks: args.max_game_ticks,
        tick_stats: args.tick_stats,
        leaderboard_path: args.leaderboard_path,
        match_stats: args.match_stats,
    };

    match args.mode {
        Mode::Threads => server_threads::run(config),

        Mode::MultiProcess => server_processes::run(config),

        Mode::Async => server_async::run(config),
    }
}

fn run_game_child(args: Cli) -> io::Result<()> {
    let game_id = args
        .game_id
        .ok_or_else(|| io::Error::other("Internal game child requires --game-id"))?;

    let config = ServerConfig {
        resources: args.resources,
        port: args.port,
        trace_dir: args.trace_dir,
        max_game_ticks: args.max_game_ticks,
        tick_stats: args.tick_stats,
        leaderboard_path: args.leaderboard_path,
        match_stats: args.match_stats,
    };

    #[cfg(unix)]
    {
        use std::os::fd::FromRawFd;

        // SAFETY: the parent starts this mode with TCP sockets mapped to fds 0
        // and 1; each descriptor is transferred to exactly one TcpStream.
        let mut player0 = unsafe { TcpStream::from_raw_fd(0) };
        let mut player1 = unsafe { TcpStream::from_raw_fd(1) };

        let exit_code = match game_session::run(&mut player0, &mut player1, game_id, &config) {
            Ok(MatchResult::Player0Win) => 0,
            Ok(MatchResult::Player1Win) => 10,
            Ok(MatchResult::Draw) => 20,
            Err(error) => {
                eprintln!("Game child failed: {error}");
                70
            }
        };

        std::process::exit(exit_code);
    }

    #[cfg(not(unix))]
    {
        let _ = (config, game_id);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "The multi-process game child requires Unix socket inheritance",
        ))
    }
}
