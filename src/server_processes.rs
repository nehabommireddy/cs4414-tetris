use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, ExitStatus};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::process::{Command, Stdio};

use crate::leaderboard::{Leaderboard, MatchResult};
use crate::matchmaking::{self, QueuedPlayer};
use crate::server_threads::ServerConfig;

const MAX_LINE_BYTES: usize = 4096;

struct ServerState {
    leaderboard: Leaderboard,
    waiting: VecDeque<QueuedPlayer>,
    pending_matches: VecDeque<PendingMatch>,
    busy: HashSet<String>,
    next_connection_id: u64,
    next_game_id: u64,
}

struct PendingMatch {
    player0: QueuedPlayer,
    player1: QueuedPlayer,
}

struct ClientConnection {
    stream: TcpStream,
    input_buffer: Vec<u8>,
    output_buffer: Vec<u8>,
    matchmaking_username: Option<String>,
}

struct RunningGame {
    child: Child,
    player0: String,
    player1: String,
}

impl ClientConnection {
    fn new(stream: TcpStream) -> io::Result<Self> {
        stream.set_nodelay(true)?;
        stream.set_nonblocking(true)?;

        Ok(Self {
            stream,
            input_buffer: Vec::new(),
            output_buffer: Vec::new(),
            matchmaking_username: None,
        })
    }

    fn queue_line(&mut self, line: &str) {
        self.output_buffer.extend_from_slice(line.as_bytes());
        self.output_buffer.push(b'\n');
    }
}

pub fn run(config: ServerConfig) -> io::Result<()> {
    ensure_socket_handoff_supported()?;

    let leaderboard = Leaderboard::load(&config.leaderboard_path)?;

    if let Some(dir) = &config.trace_dir {
        fs::create_dir_all(dir)?;
    }
    if let Some(dir) = &config.tick_stats {
        fs::create_dir_all(dir)?;
    }

    let listener = TcpListener::bind(("0.0.0.0", config.port))?;
    listener.set_nonblocking(true)?;

    let mut state = ServerState {leaderboard, waiting: VecDeque::new(), pending_matches: VecDeque::new(),
        busy: HashSet::new(), next_connection_id: 0, next_game_id: 0};
    let mut clients = HashMap::new();
    let mut running_games = Vec::new();

    println!("Multi-process server, listening port: {}", config.port);

    loop {
        loop {
            match listener.accept() {
                Ok((stream, address)) => {
                    let connection_id = state.next_connection_id;
                    state.next_connection_id = connection_id
                        .checked_add(1)
                        .ok_or_else(|| io::Error::other("Connection ID space exhausted"))?;

                    match ClientConnection::new(stream) {
                        Ok(client) => {
                            println!("Connected with {address}");
                            clients.insert(connection_id, client);
                        }
                        Err(error) => {
                            eprintln!("Could not configure client {address}: {error}");
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }

        let connection_ids: Vec<u64> = clients.keys().copied().collect();
        for connection_id in connection_ids {
            let keep_connection = match clients.get_mut(&connection_id) {
                Some(client) => service_client(client, connection_id, &mut state, &config)?,
                None => continue,
            };

            if !keep_connection {
                clients.remove(&connection_id);
                handle_disconnect(connection_id, &clients, &mut state);
                create_pending_matches(&mut state);
            }
        }

        start_pending_matches(&mut state, &mut clients, &config, &mut running_games)?;
        reap_finished_games(&mut state, &config, &mut running_games)?;

        thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(unix)]
fn ensure_socket_handoff_supported() -> io::Result<()> {
    Ok(())
}

#[cfg(not(unix))]
fn ensure_socket_handoff_supported() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Multi-process mode requires Unix socket inheritance; run it on Linux",
    ))
}

fn service_client(
    client: &mut ClientConnection,
    connection_id: u64,
    state: &mut ServerState,
    config: &ServerConfig,
) -> io::Result<bool> {
    let mut buffer = [0u8; 1024];

    for _ in 0..16 {
        match client.stream.read(&mut buffer) {
            Ok(0) => return Ok(false),
            Ok(n) => client.input_buffer.extend_from_slice(&buffer[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Ok(false),
        }
    }

    while let Some(end) = client.input_buffer.iter().position(|&b| b == b'\n') {
        let mut line: Vec<u8> = client.input_buffer.drain(..=end).collect();
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }

        match std::str::from_utf8(&line) {
            Ok(line) => {
                handle_request(line, connection_id, state, config, client)?;
            }
            Err(_) => client.queue_line("ERR"),
        }
    }

    if client.input_buffer.len() > MAX_LINE_BYTES {
        return Ok(false);
    }

    for _ in 0..16 {
        if client.output_buffer.is_empty() {
            break;
        }

        match client.stream.write(&client.output_buffer) {
            Ok(0) => return Ok(false),
            Ok(n) => {
                client.output_buffer.drain(..n);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Ok(false),
        }
    }

    Ok(true)
}

fn handle_request(line: &str, connection_id: u64, state: &mut ServerState, config: &ServerConfig, client: &mut ClientConnection) -> io::Result<()> {
    let fields: Vec<&str> = line.split_whitespace().collect();

    match fields.as_slice() {
        ["REGISTER", username] => {
            if state.leaderboard.register(username) {
                state.leaderboard.save(&config.leaderboard_path)?;
                client.queue_line("OK");
            } else {
                client.queue_line("ERR");
            }
        }
        ["LEADERBOARD"] => {
            let entries = state.leaderboard.lines();
            client.queue_line(&format!("LEADERBOARD {}", entries.len()));
            for entry in entries {
                client.queue_line(&entry);
            }
        }
        ["MATCHMAKE", username] => {
            if client.matchmaking_username.is_some() || state.busy.contains(*username) {
                client.queue_line("ERR");
                return Ok(());
            }

            let Some(elo) = state.leaderboard.elo(username) else {
                client.queue_line("ERR");
                return Ok(());
            };

            let player = QueuedPlayer {connection_id, username: username.to_string(), elo, queued_at: Instant::now()};

            if !matchmaking::enqueue(&mut state.waiting, player) {
                client.queue_line("ERR");
                return Ok(());
            }

            state.busy.insert(username.to_string());
            client.matchmaking_username = Some(username.to_string());
            client.queue_line("QUEUING");
            create_pending_matches(state);
        }
        _ => client.queue_line("ERR"),
    }

    Ok(())
}

fn create_pending_matches(state: &mut ServerState) {
    while let Some((player0, player1)) = matchmaking::find_pair(&mut state.waiting, Instant::now())
    {
        state
            .pending_matches
            .push_back(PendingMatch { player0, player1 });
    }
}

fn start_pending_matches(state: &mut ServerState, clients: &mut HashMap<u64, ClientConnection>, config: &ServerConfig, running_games: &mut Vec<RunningGame>) -> io::Result<()> {
    loop {
        let Some(pending) = state.pending_matches.front() else {
            return Ok(());
        };
        let player0_id = pending.player0.connection_id;
        let player1_id = pending.player1.connection_id;

        if !clients.contains_key(&player0_id) || !clients.contains_key(&player1_id) {
            let pending = state.pending_matches.pop_front().unwrap();
            let (player0_connected, player1_connected) = (clients.contains_key(&pending.player0.connection_id), clients.contains_key(&pending.player1.connection_id));

            if player0_connected {
                if !matchmaking::enqueue(&mut state.waiting, pending.player0) {
                    return Err(io::Error::other(
                        "Could not retrieve the connected player to the matchmaking queue",
                    ));
                }
            } else {
                state.busy.remove(&pending.player0.username);
            }

            if player1_connected {
                if !matchmaking::enqueue(&mut state.waiting, pending.player1) {
                    return Err(io::Error::other(
                        "Could not retrieve the connected player to the matchmaking queue",
                    ));
                }
            } else {
                state.busy.remove(&pending.player1.username);
            }

            create_pending_matches(state);
            continue;
        }

        let clients_ready = clients.get(&player0_id).is_some_and(|client| client.output_buffer.is_empty())
            && clients.get(&player1_id).is_some_and(|client| client.output_buffer.is_empty());
        if !clients_ready {
            return Ok(());
        }

        let game_id = state.next_game_id;
        state.next_game_id = game_id.checked_add(1).ok_or_else(|| io::Error::other("Game ID space exhausted"))?;
        let pending = state.pending_matches.pop_front().unwrap();
        let player0 = clients.remove(&player0_id).unwrap();
        let player1 = clients.remove(&player1_id).unwrap();

        match spawn_game_child(player0.stream, player1.stream, game_id, config) {
            Ok(child) => running_games.push(RunningGame {child, player0: pending.player0.username, player1: pending.player1.username}),
            Err(error) => {
                eprintln!("Could not start the game child {game_id}: {error}");
                state.busy.remove(&pending.player0.username);
                state.busy.remove(&pending.player1.username);
            }
        }
    }
}

#[cfg(unix)]
fn spawn_game_child(player0: TcpStream, player1: TcpStream, game_id: u64, config: &ServerConfig,) -> io::Result<Child> {
    let executable = std::env::current_exe()?;
    let mut command = Command::new(executable);

    command
        .arg("--resources")
        .arg(&config.resources)
        .arg("--port")
        .arg(config.port.to_string())
        .arg("--mode")
        .arg("multi-process")
        .arg("--max-game-ticks")
        .arg(config.max_game_ticks.to_string())
        .arg("--leaderboard-path")
        .arg(&config.leaderboard_path)
        .arg("--internal-game-child")
        .arg("--game-id")
        .arg(game_id.to_string())
        .stdin(Stdio::from(OwnedFd::from(player0)))
        .stdout(Stdio::from(OwnedFd::from(player1)))
        .stderr(Stdio::inherit());

    if let Some(trace_dir) = &config.trace_dir {
        command.arg("--trace-dir").arg(trace_dir);
    }
    if let Some(tick_stats) = &config.tick_stats {
        command.arg("--tick-stats").arg(tick_stats);
    }

    command.spawn()
}

#[cfg(not(unix))]
fn spawn_game_child(player0: TcpStream, player1: TcpStream, _game_id: u64, _config: &ServerConfig) -> io::Result<Child> {
    drop((player0, player1));
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Multi-process socket inheritance is supported on Unix platforms",
    ))
}

fn reap_finished_games( state: &mut ServerState, config: &ServerConfig, running_games: &mut Vec<RunningGame>) -> io::Result<()> {
    let mut index = 0;
    while index < running_games.len() {
        let status = match running_games[index].child.try_wait()? {
            Some(status) => status,
            None => {
                index += 1;
                continue;
            }
        };

        let game = running_games.swap_remove(index);
        if let Some(result) = result_from_exit_status(status) {
            state.leaderboard.update(&game.player0, &game.player1, result);
            if let Err(error) = state.leaderboard.save(&config.leaderboard_path) {
                eprintln!("Failed to save leaderboard: {error}");
            }
        } else {
            eprintln!("Child game exited without result: {} vs {}",game.player0, game.player1);
        }

        state.busy.remove(&game.player0);
        state.busy.remove(&game.player1);
    }

    Ok(())
}

fn result_from_exit_status(status: ExitStatus) -> Option<MatchResult> {
    result_from_exit_code(status.code())
}

fn result_from_exit_code(code: Option<i32>) -> Option<MatchResult> {
    match code {
        Some(0) => Some(MatchResult::Player0Win),
        Some(10) => Some(MatchResult::Player1Win),
        Some(20) => Some(MatchResult::Draw),
        _ => None,
    }
}

fn handle_disconnect( connection_id: u64, clients: &HashMap<u64, ClientConnection>,state: &mut ServerState) {
    if let Some(player) = matchmaking::remove_connection(&mut state.waiting, connection_id) {
        state.busy.remove(&player.username);
    }

    let mut index = 0;
    while index < state.pending_matches.len() {
        let contains_connection = {
            let pending = &state.pending_matches[index];
            pending.player0.connection_id == connection_id || pending.player1.connection_id == connection_id
        };

        if !contains_connection {
            index += 1;
            continue;
        }

        let pending = state.pending_matches.remove(index).unwrap();
        let (disconnected, remaining) = if pending.player0.connection_id == connection_id {
            (pending.player0, pending.player1)
        } else {
            (pending.player1, pending.player0)
        };

        state.busy.remove(&disconnected.username);
        if clients.contains_key(&remaining.connection_id) {
            let remaining_username = remaining.username.clone();
            if !matchmaking::enqueue(&mut state.waiting, remaining) {
                state.busy.remove(&remaining_username);
                eprintln!("Could not requeue player after opponent disconnected");
            }
        } else {
            state.busy.remove(&remaining.username);
        }
    }
}