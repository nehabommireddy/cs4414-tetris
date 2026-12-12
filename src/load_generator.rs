//! Load generator for part 5.
//!
//! Runs N concurrent bots as tokio tasks inside one process. Each bot
//! repeatedly connects, sends MATCHMAKE, plays a full game over the real
//! protocol, disconnects, and then idles for an exponentially distributed
//! time before queueing again.
//!
//! Workload model: exponential idle times mean each bot's re-arrivals form a
//! Poisson process (memoryless). That is the standard model for independent
//! users. With `--target-active a`, the mean idle time adapts so that a
//! fraction `a` of the population is queued or playing at any moment:
//!     active = S / (S + I)  =>  I = S * (1 - a) / a,
//! where S is the running mean of (queue + game) time. Without it, a fixed
//! mean idle time is used.
//!
//! Output (in `--out <dir>`):
//! * `games-<prefix>.csv`: one line per attempted game (queue time, game
//!   duration, ticks seen, result, error).
//! * `status-<prefix>.csv`: every `--status-secs`, the number of idle, queued
//!   and playing bots. Used to show that ~80% of bots are active.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand::{Rng, SeedableRng};
use rand_xoshiro::Xoshiro256PlusPlus;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedReadHalf;
use tokio::sync::mpsc;
use tokio::time;

use crate::bot::{self, GoodBot, MultiPlayerBot};
use crate::multiplayer::Multiplayer;
use crate::protocol::{action_to_char, parse_action, seed_bytes};
use crate::resources::Resources;

// ---------------------------------------------------------------------------
// Bot skill tiers
// ---------------------------------------------------------------------------

/// Bots of very different strength, so that Elo spreads out and the
/// matchmaker has something to optimize.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    /// The full search bot from project 5.
    Pro,
    /// Same search, but 5% of moves are replaced by a random action.
    Strong,
    /// 15% random actions.
    Mid,
    /// 35% random actions.
    Weak,
    /// Always hard-drops (the project 5 BadBot).
    Dropper,
}

impl Tier {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "pro" => Self::Pro,
            "strong" => Self::Strong,
            "mid" => Self::Mid,
            "weak" => Self::Weak,
            "dropper" => Self::Dropper,
            _ => return None,
        })
    }

    fn mistake_rate(self) -> f64 {
        match self {
            Self::Pro => 0.0,
            Self::Strong => 0.05,
            Self::Mid => 0.15,
            Self::Weak => 0.35,
            Self::Dropper => 1.0,
        }
    }
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Pro => "pro",
            Self::Strong => "strong",
            Self::Mid => "mid",
            Self::Weak => "weak",
            Self::Dropper => "dropper",
        })
    }
}

/// Wraps the project 5 GoodBot. With probability `mistake_rate`, a move is
/// replaced by a random action, like a distracted or lower-skill player.
pub struct TieredBot {
    tier: Tier,
    inner: GoodBot,
    rng: Xoshiro256PlusPlus,
}

const RANDOM_ACTIONS: [bot::TetrisAction; 6] = [
    bot::TetrisAction::L,
    bot::TetrisAction::R,
    bot::TetrisAction::C,
    bot::TetrisAction::W,
    bot::TetrisAction::D,
    bot::TetrisAction::E,
];

impl TieredBot {
    pub fn new(tier: Tier, seed: u64) -> Self {
        Self {
            tier,
            inner: <GoodBot as MultiPlayerBot>::new(),
            rng: Xoshiro256PlusPlus::seed_from_u64(seed),
        }
    }

    pub fn next_move(
        &mut self,
        me: &bot::BoardState,
        me_garbage: &[bot::GarbageLine],
        opponent: &bot::BoardState,
        opponent_garbage: &[bot::GarbageLine],
    ) -> bot::TetrisAction {
        if self.tier == Tier::Dropper {
            return bot::TetrisAction::H;
        }
        if unit(&mut self.rng) < self.tier.mistake_rate() {
            let i = (self.rng.next_u32() as usize) % RANDOM_ACTIONS.len();
            return RANDOM_ACTIONS[i];
        }
        MultiPlayerBot::get_move(&mut self.inner, me, me_garbage, opponent, opponent_garbage)
    }
}

/// Uniform sample in [0, 1).
fn unit(rng: &mut impl Rng) -> f64 {
    (rng.next_u64() >> 11) as f64 / (1u64 << 53) as f64
}

/// Exponential sample with the given mean.
fn exponential(rng: &mut impl Rng, mean: Duration) -> Duration {
    let u = unit(rng);
    mean.mul_f64(-(1.0 - u).ln())
}

// ---------------------------------------------------------------------------
// Configuration and shared counters
// ---------------------------------------------------------------------------

pub struct LoadConfig {
    pub server: String,
    pub resources: PathBuf,
    pub bots: usize,
    pub duration: Duration,
    /// Must be unique per load-generator instance (e.g. the VM name).
    pub prefix: String,
    pub tiers: Vec<Tier>,
    /// Fallback / fixed mean idle time between games.
    pub mean_idle: Duration,
    /// If set, adapt the mean idle time to keep this fraction of bots active.
    pub target_active: Option<f64>,
    /// Initial arrivals are spread uniformly over this window.
    pub ramp: Duration,
    pub out: PathBuf,
    pub status_interval: Duration,
    pub seed: u64,
}

#[derive(Default)]
struct Counters {
    queued: AtomicI64,
    playing: AtomicI64,
    games_ok: AtomicU64,
    games_err: AtomicU64,
    /// For adaptive idle time: sum and count of (queue + game) milliseconds.
    session_ms_sum: AtomicU64,
    session_count: AtomicU64,
}

struct Ctx {
    config: LoadConfig,
    resources: Resources,
    counters: Counters,
    deadline: Instant,
    records: mpsc::UnboundedSender<String>,
}

impl Ctx {
    fn mean_idle(&self) -> Duration {
        let Some(active) = self.config.target_active else {
            return self.config.mean_idle;
        };
        let count = self.counters.session_count.load(Ordering::Relaxed);
        if count < 10 {
            return self.config.mean_idle;
        }
        let mean_session =
            self.counters.session_ms_sum.load(Ordering::Relaxed) as f64 / count as f64;
        let idle_ms = mean_session * (1.0 - active) / active;
        Duration::from_millis(idle_ms.max(100.0) as u64)
    }
}

/// RAII counter: increments on creation, decrements on drop, so the counts
/// stay right on every early return.
struct Gauge<'a>(&'a AtomicI64);

impl<'a> Gauge<'a> {
    fn new(counter: &'a AtomicI64) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(counter)
    }
}

impl Drop for Gauge<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub async fn run(config: LoadConfig) -> io::Result<()> {
    let resources = Resources::load(&config.resources)
        .map_err(|e| io::Error::other(e.to_string()))?;
    tokio::fs::create_dir_all(&config.out).await?;

    let games_path = config.out.join(format!("games-{}.csv", config.prefix));
    let status_path = config.out.join(format!("status-{}.csv", config.prefix));

    let (records_tx, records_rx) = mpsc::unbounded_channel();
    let writer = tokio::spawn(csv_writer(
        games_path,
        "bot,tier,start_unix_ms,queue_ms,game_ms,ticks,player,result,error\n",
        records_rx,
    ));

    let started = Instant::now();
    let ctx = Arc::new(Ctx {
        deadline: started + config.duration,
        resources,
        counters: Counters::default(),
        records: records_tx,
        config,
    });

    let (status_tx, status_rx) = mpsc::unbounded_channel();
    let status_writer = tokio::spawn(csv_writer(
        status_path,
        "elapsed_s,bots,idle,queued,playing,active_frac,games_ok,games_err,mean_idle_s\n",
        status_rx,
    ));
    let reporter = tokio::spawn(report_status(Arc::clone(&ctx), started, status_tx));

    eprintln!(
        "load-generator: {} bots -> {} for {:?} (tiers: {})",
        ctx.config.bots,
        ctx.config.server,
        ctx.config.duration,
        ctx.config.tiers.iter().map(Tier::to_string).collect::<Vec<_>>().join(","),
    );

    let mut handles = Vec::with_capacity(ctx.config.bots);
    for index in 0..ctx.config.bots {
        let ctx = Arc::clone(&ctx);
        handles.push(tokio::spawn(async move { bot_loop(ctx, index).await }));
    }
    for handle in handles {
        let _ = handle.await;
    }

    reporter.abort();
    let games_ok = ctx.counters.games_ok.load(Ordering::Relaxed);
    let games_err = ctx.counters.games_err.load(Ordering::Relaxed);
    drop(ctx); // closes the records channel so the writer can finish
    let _ = writer.await;
    let _ = status_writer.await;

    eprintln!("load-generator: done, {games_ok} games ok, {games_err} failed");
    Ok(())
}

async fn csv_writer(
    path: PathBuf,
    header: &'static str,
    mut rx: mpsc::UnboundedReceiver<String>,
) {
    let mut file = match tokio::fs::File::create(&path).await {
        Ok(file) => file,
        Err(e) => {
            eprintln!("cannot create {}: {e}", path.display());
            return;
        }
    };
    let _ = file.write_all(header.as_bytes()).await;

    let mut batch = String::new();
    while let Some(line) = rx.recv().await {
        batch.clear();
        batch.push_str(&line);
        while let Ok(more) = rx.try_recv() {
            batch.push_str(&more);
        }
        if let Err(e) = file.write_all(batch.as_bytes()).await {
            eprintln!("write to {} failed: {e}", path.display());
        }
    }
    let _ = file.flush().await;
}

async fn report_status(ctx: Arc<Ctx>, started: Instant, out: mpsc::UnboundedSender<String>) {
    let mut interval = time::interval(ctx.config.status_interval);
    loop {
        interval.tick().await;
        let c = &ctx.counters;
        let queued = c.queued.load(Ordering::Relaxed).max(0);
        let playing = c.playing.load(Ordering::Relaxed).max(0);
        let bots = ctx.config.bots as i64;
        let idle = (bots - queued - playing).max(0);
        let active = (queued + playing) as f64 / bots.max(1) as f64;
        let ok = c.games_ok.load(Ordering::Relaxed);
        let err = c.games_err.load(Ordering::Relaxed);
        let mean_idle = ctx.mean_idle().as_secs_f64();
        let elapsed = started.elapsed().as_secs_f64();

        eprintln!(
            "[{elapsed:7.1}s] idle={idle} queued={queued} playing={playing} \
             active={:.0}% games_ok={ok} games_err={err} mean_idle={mean_idle:.1}s",
            active * 100.0
        );
        let _ = out.send(format!(
            "{elapsed:.1},{bots},{idle},{queued},{playing},{active:.4},{ok},{err},{mean_idle:.2}\n"
        ));
    }
}

// ---------------------------------------------------------------------------
// One bot
// ---------------------------------------------------------------------------

struct GameOutcome {
    queue: Duration,
    game: Duration,
    ticks: u64,
    player: u8,
    result: &'static str,
}

async fn bot_loop(ctx: Arc<Ctx>, index: usize) {
    let tier = ctx.config.tiers[index % ctx.config.tiers.len()];
    let username = format!("{}-{}-{}", ctx.config.prefix, tier, index);
    let mut rng = Xoshiro256PlusPlus::seed_from_u64(ctx.config.seed ^ (index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));

    // Spread initial arrivals so we don't start with a thundering herd.
    let ramp_ms = ctx.config.ramp.as_millis() as u64;
    if ramp_ms > 0 {
        time::sleep(Duration::from_millis(rng.next_u64() % ramp_ms)).await;
    }

    // REGISTER: ERR is fine; it means the name exists from an earlier run.
    let mut registered = false;
    for attempt in 0..10 {
        match register(&ctx.config.server, &username).await {
            Ok(()) => {
                registered = true;
                break;
            }
            Err(_) => time::sleep(Duration::from_millis(200 << attempt.min(5))).await,
        }
    }
    if !registered {
        eprintln!("{username}: could not reach server to register");
        return;
    }

    while Instant::now() < ctx.deadline {
        let start_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let game_seed = rng.next_u64();

        match play_one(&ctx, &username, tier, game_seed).await {
            Ok(outcome) => {
                ctx.counters.games_ok.fetch_add(1, Ordering::Relaxed);
                let session = outcome.queue + outcome.game;
                ctx.counters.session_ms_sum.fetch_add(session.as_millis() as u64, Ordering::Relaxed);
                ctx.counters.session_count.fetch_add(1, Ordering::Relaxed);
                let _ = ctx.records.send(format!(
                    "{username},{tier},{start_unix_ms},{},{},{},{},{},\n",
                    outcome.queue.as_millis(),
                    outcome.game.as_millis(),
                    outcome.ticks,
                    outcome.player,
                    outcome.result,
                ));
            }
            Err(e) => {
                ctx.counters.games_err.fetch_add(1, Ordering::Relaxed);
                let reason = e.to_string().replace(',', ";");
                let _ = ctx.records.send(format!(
                    "{username},{tier},{start_unix_ms},,,,,,{reason}\n"
                ));
                // Back off a little so a dead server isn't hammered.
                time::sleep(Duration::from_millis(500)).await;
            }
        }

        let remaining = ctx.deadline.saturating_duration_since(Instant::now());
        let idle = exponential(&mut rng, ctx.mean_idle()).min(remaining);
        time::sleep(idle).await;
    }
}

async fn register(server: &str, username: &str) -> io::Result<()> {
    let stream = TcpStream::connect(server).await?;
    stream.set_nodelay(true)?;
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::with_capacity(256, read);

    write.write_all(format!("REGISTER {username}\n").as_bytes()).await?;
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    Ok(()) // OK or ERR (already registered) are both fine
}

async fn read_msg(reader: &mut BufReader<OwnedReadHalf>, line: &mut String) -> io::Result<()> {
    line.clear();
    if reader.read_line(line).await? == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "server closed connection"));
    }
    let trimmed = line.trim_end_matches(['\r', '\n']).len();
    line.truncate(trimmed);
    Ok(())
}

fn protocol_error(what: &str, got: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("{what}: got {got:?}"))
}

async fn play_one(ctx: &Ctx, username: &str, tier: Tier, seed: u64) -> io::Result<GameOutcome> {
    let stream = TcpStream::connect(&ctx.config.server).await?;
    stream.set_nodelay(true)?;
    let (read, mut write) = stream.into_split();
    // Small buffer: frames are ~16 bytes, and with thousands of bots per
    // process the default 8 KiB per connection adds up.
    let mut reader = BufReader::with_capacity(512, read);
    let mut line = String::with_capacity(64);

    // Some servers release a player's "in a game" flag slightly after sending
    // GAMEOVER, so an immediate requeue can get a transient ERR. Retry for a
    // short while before counting it as a failure.
    let matchmake = format!("MATCHMAKE {username}\n");
    let mut attempts = 0;
    loop {
        write.write_all(matchmake.as_bytes()).await?;
        read_msg(&mut reader, &mut line).await?;
        match line.as_str() {
            "QUEUING" => break,
            "ERR" if attempts < 20 => {
                attempts += 1;
                time::sleep(Duration::from_millis(100)).await;
            }
            _ => return Err(protocol_error("expected QUEUING", &line)),
        }
    }

    let queued_at = Instant::now();
    let (player, game_seed) = {
        let _queued = Gauge::new(&ctx.counters.queued);
        // Give up on the queue a while after the workload ends, so the
        // generator can exit even if this bot ends up unpaired.
        let give_up = ctx.deadline + Duration::from_secs(60);
        tokio::select! {
            r = read_msg(&mut reader, &mut line) => r?,
            _ = time::sleep_until(give_up.into()) => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "never matched"));
            }
        }
        let mut fields = line.split_whitespace();
        match (fields.next(), fields.next(), fields.next()) {
            (Some("GAME_START"), Some(p), Some(s)) => {
                let p: u8 = p.parse().map_err(|_| protocol_error("bad player id", &line))?;
                let s: u128 = s.parse().map_err(|_| protocol_error("bad seed", &line))?;
                (p, s)
            }
            _ => return Err(protocol_error("expected GAME_START", &line)),
        }
    };
    let queue = queued_at.elapsed();

    let _playing = Gauge::new(&ctx.counters.playing);
    let game_started = Instant::now();

    let mut resources = ctx.resources.clone();
    resources.config.random_seed = seed_bytes(game_seed);
    let mut game = Multiplayer::new(&resources).map_err(io::Error::other)?;
    let mut bot = TieredBot::new(tier, seed);
    let mut ticks = 0u64;
    let mut out = String::with_capacity(16);

    send_move(&mut write, &mut out, &mut bot, &game, player).await?;

    loop {
        read_msg(&mut reader, &mut line).await?;
        let mut fields = line.split_whitespace();

        match (fields.next(), fields.next(), fields.next(), fields.next()) {
            (Some("FRAME"), Some(_tick), Some(a0), Some(a1)) => {
                let a0 = parse_action(a0).ok_or_else(|| protocol_error("bad action", &line))?;
                let a1 = parse_action(a1).ok_or_else(|| protocol_error("bad action", &line))?;
                game.step(a0, a1).map_err(io::Error::other)?;
                ticks += 1;
                if !game.game_over() {
                    send_move(&mut write, &mut out, &mut bot, &game, player).await?;
                }
            }
            (Some("GAMEOVER"), Some(result), None, None) => {
                let result = match result {
                    "WIN" => "win",
                    "LOSS" => "loss",
                    "DRAW" => "draw",
                    _ => return Err(protocol_error("bad GAMEOVER", &line)),
                };
                return Ok(GameOutcome {
                    queue,
                    game: game_started.elapsed(),
                    ticks,
                    player,
                    result,
                });
            }
            _ => return Err(protocol_error("unexpected message", &line)),
        }
    }
}

async fn send_move(
    write: &mut tokio::net::tcp::OwnedWriteHalf,
    out: &mut String,
    bot: &mut TieredBot,
    game: &Multiplayer<'_>,
    player: u8,
) -> io::Result<()> {
    let p0 = game.p1().board_state();
    let p1 = game.p2().board_state();
    let g0 = game.p1_garbage();
    let g1 = game.p2_garbage();

    let action = if player == 0 {
        bot.next_move(&p0, &g0, &p1, &g1)
    } else {
        bot.next_move(&p1, &g1, &p0, &g0)
    };

    out.clear();
    out.push_str("INPUT ");
    out.push(action_to_char(crate::input::TetrisAction::from(action)));
    out.push('\n');
    write.write_all(out.as_bytes()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exponential_has_roughly_the_right_mean() {
        let mut rng = Xoshiro256PlusPlus::seed_from_u64(1);
        let mean = Duration::from_secs(10);
        let n = 20_000;
        let total: f64 = (0..n).map(|_| exponential(&mut rng, mean).as_secs_f64()).sum();
        let avg = total / n as f64;
        assert!((avg - 10.0).abs() < 0.5, "mean was {avg}");
    }

    #[test]
    fn tiers_round_trip() {
        for name in ["pro", "strong", "mid", "weak", "dropper"] {
            assert_eq!(Tier::parse(name).unwrap().to_string(), name);
        }
    }
}
