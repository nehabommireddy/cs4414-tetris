//! `tetris-server --mode async`: the async/await implementation (tokio).
//!
//! Task layout
//! -----------
//! * 1 accept loop.
//! * 1 task per TCP connection. It parses commands and, once the player is in
//!   a game, relays traffic: incoming `INPUT` lines go into the player's input
//!   slot, outgoing messages come from the game task over an mpsc channel.
//! * 1 task per game session. It owns the `Multiplayer` simulation and ticks
//!   on a `tokio::time::interval`. It never touches a socket, so a slow or
//!   stalled client can't delay the tick.
//! * 1 matchmaker task, which runs every `MATCHMAKE_INTERVAL` and pairs players
//!   using the shared `matchmaking::find_pair` (the same algorithm as the
//!   threaded and multi-process servers).
//! * 1 persistence task that writes the leaderboard to disk at most once per
//!   `SAVE_INTERVAL`, only if it changed (plus a final save on shutdown).
//! * 1 optional match-log writer task.
//!
//! Synchronization
//! ---------------
//! * `Lobby` (leaderboard + busy set + queue) sits behind one
//!   `std::sync::Mutex`. It is held only for short, purely in-memory critical
//!   sections and never across an `.await`, so it cannot block the runtime.
//!   Using one lock means the two Elo updates from a game are atomic with
//!   respect to `LEADERBOARD`.
//! * Each player's input slot is an `AtomicU8` (0 = empty). The connection
//!   task does `compare_exchange(EMPTY, action)`, so the first input wins and
//!   later ones are dropped. The game task does `swap(EMPTY)` on every tick.
//!   No lock is needed on this per-tick path.
//! * Disconnects are reported with an `AtomicBool` that the game task checks
//!   every tick.

use std::collections::{HashSet, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{self, MissedTickBehavior};

use crate::input::TetrisAction;
use crate::leaderboard::{Leaderboard, MatchResult};
use crate::matchmaking::{self, MatchmakingPlayer};
use crate::metrics::{self, MatchRecord, TickRecorder};
use crate::multiplayer::Multiplayer;
use crate::protocol::{action_to_char, invalid_data, parse_action, seed_bytes};
use crate::resources::Resources;
use crate::server_threads::ServerConfig;

const TICK: Duration = Duration::from_nanos(1_000_000_000 / 60);
const MATCHMAKE_INTERVAL: Duration = Duration::from_millis(50);
const SAVE_INTERVAL: Duration = Duration::from_secs(1);
/// Longest command line we accept; anything longer is treated as malformed.
const MAX_LINE: usize = 256;
/// Outgoing messages buffered per player (~4 s of frames). A client that
/// falls further behind than this is treated as disconnected.
const OUTBOX_CAPACITY: usize = 256;
/// A write that makes no progress for this long means the peer stopped reading.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const EMPTY_SLOT: u8 = 0;

pub fn run(config: ServerConfig) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    runtime.block_on(serve(config))
}

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

struct Lobby {
    leaderboard: Leaderboard,
    /// Usernames currently queued or in a game.
    busy: HashSet<String>,
    queue: VecDeque<Queued>,
    next_game_id: u64,
    /// Leaderboard changed since the last save.
    dirty: bool,
}

struct Queued {
    conn_id: u64,
    username: String,
    elo: f64,
    queued_at: Instant,
    assign: oneshot::Sender<Assignment>,
}

impl MatchmakingPlayer for Queued {
    fn username(&self) -> &str {
        &self.username
    }

    fn elo(&self) -> f64 {
        self.elo
    }

    fn queued_at(&self) -> Instant {
        self.queued_at
    }
}

struct Shared {
    lobby: Mutex<Lobby>,
    config: ServerConfig,
    /// Loaded once at startup; cloned per game (no disk I/O per game).
    resources: Resources,
    match_log: Option<mpsc::UnboundedSender<String>>,
    next_conn_id: AtomicU64,
    /// Serializes leaderboard writes (held across `.await`, hence tokio's mutex).
    save_lock: tokio::sync::Mutex<()>,
}

impl Shared {
    fn lobby(&self) -> MutexGuard<'_, Lobby> {
        // A panic while holding the lock must not take the whole server down.
        self.lobby.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// One player's view of a running game.
struct Seat {
    input: AtomicU8,
    gone: AtomicBool,
}

impl Seat {
    fn new() -> Self {
        Self {
            input: AtomicU8::new(EMPTY_SLOT),
            gone: AtomicBool::new(false),
        }
    }

    fn take_input(&self) -> TetrisAction {
        match self.input.swap(EMPTY_SLOT, Ordering::AcqRel) {
            EMPTY_SLOT => TetrisAction::E,
            byte => byte_to_action(byte).unwrap_or(TetrisAction::E),
        }
    }

    fn is_gone(&self) -> bool {
        self.gone.load(Ordering::Acquire)
    }

    fn mark_gone(&self) {
        self.gone.store(true, Ordering::Release);
    }
}

#[derive(Clone, Copy)]
enum ServerMsg {
    Start { player: u8, seed: u128 },
    Frame { tick: u32, a0: u8, a1: u8 },
    GameOver(&'static str),
}

/// Handed to a queued connection when the matchmaker pairs it.
struct Assignment {
    seat: Arc<Seat>,
    outbox: mpsc::Receiver<ServerMsg>,
}

struct Player {
    username: String,
    elo: f64,
    waited: Duration,
    seat: Arc<Seat>,
    outbox: mpsc::Sender<ServerMsg>,
}

// ---------------------------------------------------------------------------
// Startup
// ---------------------------------------------------------------------------

async fn serve(config: ServerConfig) -> io::Result<()> {
    let leaderboard = Leaderboard::load(&config.leaderboard_path)?;
    let resources = Resources::load(&config.resources)
        .map_err(|e| invalid_data(&e.to_string()))?;

    for dir in [&config.trace_dir, &config.tick_stats].into_iter().flatten() {
        tokio::fs::create_dir_all(dir).await?;
    }

    let match_log = match &config.match_stats {
        Some(path) => Some(spawn_match_log_writer(path.clone()).await?),
        None => None,
    };

    let listener = TcpListener::bind(("0.0.0.0", config.port)).await?;
    println!("Async server listening on port {}", config.port);

    let shared = Arc::new(Shared {
        lobby: Mutex::new(Lobby {
            leaderboard,
            busy: HashSet::new(),
            queue: VecDeque::new(),
            next_game_id: 0,
            dirty: false,
        }),
        config,
        resources,
        match_log,
        next_conn_id: AtomicU64::new(0),
        save_lock: tokio::sync::Mutex::new(()),
    });

    tokio::spawn(matchmaker(Arc::clone(&shared)));
    tokio::spawn(persister(Arc::clone(&shared)));

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let shared = Arc::clone(&shared);
                    tokio::spawn(async move {
                        // Errors here are per-connection (peer reset, etc.)
                        // and are expected under load; don't spam stderr.
                        let _ = handle_connection(shared, stream).await;
                    });
                }
                Err(e) => {
                    // Typically EMFILE when out of file descriptors. Back off
                    // instead of spinning.
                    eprintln!("accept failed: {e}");
                    time::sleep(Duration::from_millis(10)).await;
                }
            },

            _ = &mut shutdown => {
                println!("Shutting down; saving leaderboard");
                shared.lobby().dirty = true;
                save_if_dirty(&shared).await?;
                return Ok(());
            }
        }
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

// ---------------------------------------------------------------------------
// Background tasks
// ---------------------------------------------------------------------------

async fn persister(shared: Arc<Shared>) {
    let mut interval = time::interval(SAVE_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        interval.tick().await;
        if let Err(e) = save_if_dirty(&shared).await {
            eprintln!("Leaderboard save failed: {e}");
        }
    }
}

async fn save_if_dirty(shared: &Shared) -> io::Result<()> {
    let _guard = shared.save_lock.lock().await;

    let contents = {
        let mut lobby = shared.lobby();
        if !lobby.dirty {
            return Ok(());
        }
        lobby.dirty = false;
        serde_json::to_string(&lobby.leaderboard).map_err(io::Error::other)?
    };

    let path = &shared.config.leaderboard_path;
    let temp_path = path.with_extension("tmp");
    let result = async {
        tokio::fs::write(&temp_path, contents).await?;
        tokio::fs::rename(&temp_path, path).await
    }
    .await;

    if result.is_err() {
        // Try again next round.
        shared.lobby().dirty = true;
    }

    result
}

async fn spawn_match_log_writer(
    path: std::path::PathBuf,
) -> io::Result<mpsc::UnboundedSender<String>> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent).await?;
    }

    let new_file = tokio::fs::metadata(&path).await.is_err();
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .await?;

    if new_file {
        file.write_all(metrics::MATCH_LOG_HEADER.as_bytes()).await?;
    }

    let (tx, mut rx) = mpsc::unbounded_channel::<String>();

    tokio::spawn(async move {
        let mut batch = String::new();
        while let Some(line) = rx.recv().await {
            batch.clear();
            batch.push_str(&line);
            while let Ok(more) = rx.try_recv() {
                batch.push_str(&more);
            }
            if let Err(e) = file.write_all(batch.as_bytes()).await {
                eprintln!("Match log write failed: {e}");
            }
        }
        let _ = file.flush().await;
    });

    Ok(tx)
}

// ---------------------------------------------------------------------------
// Connections
// ---------------------------------------------------------------------------

/// Cancel-safe line reader with a length cap.
struct LineReader {
    inner: OwnedReadHalf,
    buf: Vec<u8>,
    /// Currently skipping the remainder of an over-long line.
    discarding: bool,
}

impl LineReader {
    fn new(inner: OwnedReadHalf) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            discarding: false,
        }
    }

    /// Returns `Ok(None)` on EOF. An over-long line comes back as an empty
    /// string, which every caller treats as malformed.
    ///
    /// Cancel safety: the only `.await` is `read_buf`, which is cancel safe,
    /// and `buf` is only changed after a read completes. That makes this
    /// safe to use inside `tokio::select!`.
    async fn next_line(&mut self) -> io::Result<Option<String>> {
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=pos).collect();
                if std::mem::take(&mut self.discarding) {
                    return Ok(Some(String::new()));
                }
                let text = String::from_utf8_lossy(&line);
                return Ok(Some(text.trim_end_matches(['\r', '\n']).to_string()));
            }

            if self.buf.len() > MAX_LINE {
                self.buf.clear();
                self.discarding = true;
            }

            self.buf.reserve(128);
            if self.inner.read_buf(&mut self.buf).await? == 0 {
                return Ok(None);
            }
        }
    }
}

async fn write_text(writer: &mut OwnedWriteHalf, text: &[u8]) -> io::Result<()> {
    match time::timeout(WRITE_TIMEOUT, writer.write_all(text)).await {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "peer not reading")),
    }
}

async fn handle_connection(shared: Arc<Shared>, stream: TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let conn_id = shared.next_conn_id.fetch_add(1, Ordering::Relaxed);
    let (read_half, mut writer) = stream.into_split();
    let mut reader = LineReader::new(read_half);

    while let Some(line) = reader.next_line().await? {
        let fields: Vec<&str> = line.split_whitespace().collect();

        match fields.as_slice() {
            ["REGISTER", username] => {
                let ok = {
                    let mut lobby = shared.lobby();
                    let ok = lobby.leaderboard.register(username);
                    lobby.dirty |= ok;
                    ok
                };
                write_text(&mut writer, if ok { b"OK\n" } else { b"ERR\n" }).await?;
            }

            ["LEADERBOARD"] => {
                let entries = shared.lobby().leaderboard.lines();
                let mut text = format!("LEADERBOARD {}\n", entries.len());
                for entry in entries {
                    text.push_str(&entry);
                    text.push('\n');
                }
                write_text(&mut writer, text.as_bytes()).await?;
            }

            ["MATCHMAKE", username] => {
                let Some(assign_rx) = enqueue(&shared, conn_id, username) else {
                    write_text(&mut writer, b"ERR\n").await?;
                    continue;
                };

                if let Err(e) = write_text(&mut writer, b"QUEUING\n").await {
                    leave_queue(&shared, conn_id, username, assign_rx);
                    return Err(e);
                }

                let Some(assignment) =
                    wait_for_match(&shared, conn_id, username, &mut reader, assign_rx).await
                else {
                    return Ok(()); // disconnected while queued
                };

                if !relay_game(&mut reader, &mut writer, assignment).await? {
                    return Ok(()); // disconnected mid-game
                }
                // Game over: fall through and accept more commands.
            }

            _ => write_text(&mut writer, b"ERR\n").await?,
        }
    }

    Ok(())
}

fn enqueue(
    shared: &Shared,
    conn_id: u64,
    username: &str,
) -> Option<oneshot::Receiver<Assignment>> {
    let mut lobby = shared.lobby();

    if lobby.busy.contains(username) {
        return None;
    }
    let elo = lobby.leaderboard.elo(username)?;

    let (tx, rx) = oneshot::channel();
    lobby.busy.insert(username.to_string());
    lobby.queue.push_back(Queued {
        conn_id,
        username: username.to_string(),
        elo,
        queued_at: Instant::now(),
        assign: tx,
    });

    Some(rx)
}

/// Removes a disconnected player from the queue. If the matchmaker already
/// paired them, it marks their seat as gone so the game forfeits them.
fn leave_queue(
    shared: &Shared,
    conn_id: u64,
    username: &str,
    mut assign_rx: oneshot::Receiver<Assignment>,
) {
    let mut lobby = shared.lobby();

    if let Some(index) = lobby.queue.iter().position(|q| q.conn_id == conn_id) {
        lobby.queue.remove(index);
        lobby.busy.remove(username);
        return;
    }
    drop(lobby);

    // The matchmaker sends assignments while holding the lobby lock, so if
    // we were not in the queue, the assignment is already in the channel.
    if let Ok(assignment) = assign_rx.try_recv() {
        assignment.seat.mark_gone();
    }
}

async fn wait_for_match(
    shared: &Shared,
    conn_id: u64,
    username: &str,
    reader: &mut LineReader,
    mut assign_rx: oneshot::Receiver<Assignment>,
) -> Option<Assignment> {
    loop {
        tokio::select! {
            assignment = &mut assign_rx => return assignment.ok(),

            line = reader.next_line() => match line {
                // Clients shouldn't talk while queued; ignore it.
                Ok(Some(_)) => continue,
                _ => {
                    leave_queue(shared, conn_id, username, assign_rx);
                    return None;
                }
            },
        }
    }
}

/// Forwards game traffic for one player. Returns `Ok(true)` once the game is
/// over and the client is still connected, and `Ok(false)` if it disconnected.
async fn relay_game(
    reader: &mut LineReader,
    writer: &mut OwnedWriteHalf,
    Assignment { seat, mut outbox }: Assignment,
) -> io::Result<bool> {
    let mut out = Vec::with_capacity(64);

    loop {
        tokio::select! {
            msg = outbox.recv() => {
                let Some(msg) = msg else {
                    return Ok(true); // game task finished and dropped the sender
                };

                // Send everything already waiting in one write: under load
                // this cuts the number of syscalls.
                out.clear();
                let mut game_over = format_msg(&mut out, msg);
                while let Ok(more) = outbox.try_recv() {
                    game_over |= format_msg(&mut out, more);
                }

                if let Err(e) = write_text(writer, &out).await {
                    seat.mark_gone();
                    return Err(e);
                }

                // Stop relaying right away. Any line the client sends after
                // GAMEOVER is a normal command, not an INPUT.
                if game_over {
                    return Ok(true);
                }
            }

            line = reader.next_line() => match line {
                Ok(Some(line)) => {
                    if let Some(byte) = parse_input_line(&line) {
                        // First input in the slot wins; later ones are dropped.
                        let _ = seat.input.compare_exchange(
                            EMPTY_SLOT, byte, Ordering::AcqRel, Ordering::Relaxed,
                        );
                    }
                }
                _ => {
                    seat.mark_gone();
                    return Ok(false);
                }
            },
        }
    }
}

fn parse_input_line(line: &str) -> Option<u8> {
    let mut fields = line.split_whitespace();
    match (fields.next(), fields.next(), fields.next()) {
        (Some("INPUT"), Some(action), None) => {
            parse_action(action).map(|a| action_to_char(a) as u8)
        }
        _ => None,
    }
}

fn byte_to_action(byte: u8) -> Option<TetrisAction> {
    let buf = [byte];
    parse_action(std::str::from_utf8(&buf).ok()?)
}

/// Appends `msg` to `out`. Returns true if it was GAMEOVER.
fn format_msg(out: &mut Vec<u8>, msg: ServerMsg) -> bool {
    use std::io::Write as _;
    let _ = match msg {
        ServerMsg::Start { player, seed } => writeln!(out, "GAME_START {player} {seed}"),
        ServerMsg::Frame { tick, a0, a1 } => {
            writeln!(out, "FRAME {tick} {} {}", a0 as char, a1 as char)
        }
        ServerMsg::GameOver(outcome) => writeln!(out, "GAMEOVER {outcome}"),
    };
    matches!(msg, ServerMsg::GameOver(_))
}

// ---------------------------------------------------------------------------
// Matchmaking
// ---------------------------------------------------------------------------

async fn matchmaker(shared: Arc<Shared>) {
    let mut interval = time::interval(MATCHMAKE_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        interval.tick().await;

        let now = Instant::now();
        let mut lobby = shared.lobby();

        while lobby.queue.len() >= 2 {
            let Some((q0, q1)) = matchmaking::find_pair(&mut lobby.queue, now) else {
                break;
            };

            let id = lobby.next_game_id;
            lobby.next_game_id += 1;

            let p0 = seat_player(q0, now);
            let p1 = seat_player(q1, now);
            tokio::spawn(run_game(Arc::clone(&shared), id, p0, p1));
        }
    }
}

/// Builds a player's seat and outbox and passes them to the connection task.
fn seat_player(queued: Queued, now: Instant) -> Player {
    let seat = Arc::new(Seat::new());
    let (tx, rx) = mpsc::channel(OUTBOX_CAPACITY);

    let assignment = Assignment {
        seat: Arc::clone(&seat),
        outbox: rx,
    };
    if queued.assign.send(assignment).is_err() {
        // The connection task is gone; it will lose by forfeit on tick 0.
        seat.mark_gone();
    }

    Player {
        waited: now.duration_since(queued.queued_at),
        username: queued.username,
        elo: queued.elo,
        seat,
        outbox: tx,
    }
}

// ---------------------------------------------------------------------------
// Game session
// ---------------------------------------------------------------------------

fn send(player: &Player, msg: ServerMsg) {
    // A full outbox means the client is more than OUTBOX_CAPACITY messages
    // behind. Treat it like a disconnect so it can't grow memory unboundedly.
    if player.outbox.try_send(msg).is_err() {
        player.seat.mark_gone();
    }
}

fn forfeit_result(p0: &Player, p1: &Player) -> Option<MatchResult> {
    match (p0.seat.is_gone(), p1.seat.is_gone()) {
        (false, false) => None,
        (false, true) => Some(MatchResult::Player0Win),
        (true, false) => Some(MatchResult::Player1Win),
        (true, true) => Some(MatchResult::Draw),
    }
}

async fn run_game(shared: Arc<Shared>, id: u64, p0: Player, p1: Player) {
    let config = &shared.config;

    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        .wrapping_add(id as u128);

    let mut resources = shared.resources.clone();
    resources.config.random_seed = seed_bytes(seed);

    let mut game = match Multiplayer::new(&resources) {
        Ok(game) => Some(game),
        Err(e) => {
            eprintln!("Game {id}: failed to create game: {e}");
            None
        }
    };

    send(&p0, ServerMsg::Start { player: 0, seed });
    send(&p1, ServerMsg::Start { player: 1, seed });

    let tracing = config.trace_dir.is_some();
    let mut trace0 = String::new();
    let mut trace1 = String::new();
    let mut recorder = TickRecorder::new(config.tick_stats.is_some());

    let mut ticker = time::interval_at(time::Instant::now() + TICK, TICK);
    // Fixed-rate schedule: if a tick fires late, the following ticks catch
    // up instead of shifting everything later. This matches the
    // t_0 + k*T lateness definition and the threaded server's
    // `next_tick += T` loop.
    ticker.set_missed_tick_behavior(MissedTickBehavior::Burst);

    let mut result = MatchResult::Draw; // also the result at max_game_ticks
    let mut ticks_played = 0usize;

    if let Some(game) = game.as_mut() {
        for tick in 0..config.max_game_ticks {
            ticker.tick().await;
            recorder.record(Instant::now());

            if let Some(outcome) = forfeit_result(&p0, &p1) {
                result = outcome;
                break;
            }

            let action0 = p0.seat.take_input();
            let action1 = p1.seat.take_input();

            if let Err(e) = game.step(action0, action1) {
                eprintln!("Game {id}: step failed: {e}");
                break;
            }
            ticks_played += 1;

            let a0 = action_to_char(action0) as u8;
            let a1 = action_to_char(action1) as u8;
            if tracing {
                trace0.push(a0 as char);
                trace1.push(a1 as char);
            }

            let frame = ServerMsg::Frame { tick: tick as u32, a0, a1 };
            send(&p0, frame);
            send(&p1, frame);

            if game.game_over() {
                result = match (game.p1_topped_out(), game.p2_topped_out()) {
                    (true, false) => MatchResult::Player1Win,
                    (false, true) => MatchResult::Player0Win,
                    _ => MatchResult::Draw,
                };
                break;
            }

            if let Some(outcome) = forfeit_result(&p0, &p1) {
                result = outcome;
                break;
            }
        }
    }

    let (msg0, msg1, outcome) = match result {
        MatchResult::Player0Win => ("WIN", "LOSS", "0"),
        MatchResult::Player1Win => ("LOSS", "WIN", "1"),
        MatchResult::Draw => ("DRAW", "DRAW", "0.5"),
    };
    // Update the leaderboard and release both players *before* sending
    // GAMEOVER. A client that immediately sends LEADERBOARD or MATCHMAKE
    // then sees its new rating and isn't rejected as "already in a game".
    {
        let mut lobby = shared.lobby();
        lobby.leaderboard.update(&p0.username, &p1.username, result);
        lobby.busy.remove(&p0.username);
        lobby.busy.remove(&p1.username);
        lobby.dirty = true;
    }

    // try_send could fail on a full outbox, but GAMEOVER must not be lost
    // for a live client, so wait briefly for room.
    let _ = time::timeout(Duration::from_secs(1), p0.outbox.send(ServerMsg::GameOver(msg0))).await;
    let _ = time::timeout(Duration::from_secs(1), p1.outbox.send(ServerMsg::GameOver(msg1))).await;

    let game_id = format!("{seed}-{id}");

    if let Some(log) = &shared.match_log {
        let record = MatchRecord {
            game_id: &game_id,
            player0: &p0.username,
            player1: &p1.username,
            elo0: p0.elo,
            elo1: p1.elo,
            wait0: p0.waited,
            wait1: p1.waited,
            outcome,
            ticks: ticks_played,
        };
        let _ = log.send(record.csv_line());
    }

    let trace_path = config.trace_dir.as_ref().map(|d| d.join(format!("{game_id}.txt")));
    let stats_path = config.tick_stats.as_ref().map(|d| d.join(format!("{game_id}.txt")));

    if trace_path.is_some() || stats_path.is_some() {
        let _ = tokio::task::spawn_blocking(move || {
            if let Some(path) = trace_path {
                if let Err(e) = std::fs::write(path, format!("{trace0}\n{trace1}\n")) {
                    eprintln!("Trace write failed: {e}");
                }
            }
            if let Some(path) = stats_path {
                if let Err(e) = std::fs::write(path, recorder.render()) {
                    eprintln!("Tick statistics write failed: {e}");
                }
            }
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_well_formed_inputs() {
        assert_eq!(parse_input_line("INPUT L"), Some(b'L'));
        assert_eq!(parse_input_line("INPUT E"), Some(b'E'));
        assert_eq!(parse_input_line("INPUT X"), None);
        assert_eq!(parse_input_line("INPUT L R"), None);
        assert_eq!(parse_input_line("INPUT"), None);
        assert_eq!(parse_input_line("FRAME 0 L L"), None);
    }

    #[test]
    fn first_input_wins_and_slot_empties() {
        let seat = Seat::new();
        for byte in [b'L', b'R'] {
            let _ = seat.input.compare_exchange(EMPTY_SLOT, byte, Ordering::AcqRel, Ordering::Relaxed);
        }
        assert_eq!(seat.take_input(), TetrisAction::L);
        assert_eq!(seat.take_input(), TetrisAction::E);
    }
}
