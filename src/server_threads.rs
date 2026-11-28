use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::input::TetrisAction;
use crate::leaderboard::{Leaderboard, MatchResult};
use crate::multiplayer::Multiplayer;
use crate::protocol::{
    action_to_char, invalid_data, parse_action,
    read_line, seed_bytes, send_line,
};
use crate::resources::Resources;

const TICK_DURATION: Duration =
    Duration::from_nanos(1_000_000_000 / 60);

pub struct ServerConfig {
    pub resources: PathBuf,
    pub port: u16,
    pub trace_dir: Option<PathBuf>,
    pub max_game_ticks: usize,
    pub tick_stats: Option<PathBuf>,
    pub leaderboard_path: PathBuf,
}

struct WaitingPlayer {
    username: String,
    stream: TcpStream,
}

struct ServerState {
    leaderboard: Leaderboard,
    waiting: VecDeque<WaitingPlayer>,
    busy: HashSet<String>,
    next_game_id: u64,
}

type SharedState = Arc<Mutex<ServerState>>;

pub fn run(config: ServerConfig) -> io::Result<()> {
    let leaderboard =
        Leaderboard::load(&config.leaderboard_path)?;

    if let Some(dir) = &config.trace_dir {
        fs::create_dir_all(dir)?;
    }

    if let Some(dir) = &config.tick_stats {
        fs::create_dir_all(dir)?;
    }

    let state = Arc::new(Mutex::new(ServerState {
        leaderboard,
        waiting: VecDeque::new(),
        busy: HashSet::new(),
        next_game_id: 0,
    }));

    let listener = TcpListener::bind(("0.0.0.0", config.port))?;
    let config = Arc::new(config);

    println!("Server listening on port {}", config.port);

    let match_state = Arc::clone(&state);
    let match_config = Arc::clone(&config);

    thread::spawn(move || {
        matchmaking_loop(match_state, match_config);
    });

    for connection in listener.incoming() {
        match connection {
            Ok(stream) => {
                let state = Arc::clone(&state);
                let config = Arc::clone(&config);

                thread::spawn(move || {
                    if let Err(e) = handle_client(
                        stream, state, config,
                    ) {
                        eprintln!("Client error: {e}");
                    }
                });
            }

            Err(e) => eprintln!("Connection error: {e}"),
        }
    }

    Ok(())
}

fn handle_client(
    mut stream: TcpStream,
    state: SharedState,
    config: Arc<ServerConfig>,
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;

    let mut reader = BufReader::new(stream.try_clone()?);

    loop {
        let line = read_line(&mut reader)?;
        let fields: Vec<&str> = line.split_whitespace().collect();

        match fields.as_slice() {
            ["REGISTER", username] => {
                let registered = {
                    let mut state = state.lock().unwrap();

                    if state.leaderboard.register(username) {
                        state.leaderboard.save(
                            &config.leaderboard_path,
                        )?;

                        true
                    } else {
                        false
                    }
                };

                send_line(
                    &mut stream,
                    if registered { "OK" } else { "ERR" },
                )?;
            }

            ["LEADERBOARD"] => {
                let entries = {
                    let state = state.lock().unwrap();
                    state.leaderboard.lines()
                };

                send_line(
                    &mut stream,
                    &format!("LEADERBOARD {}", entries.len()),
                )?;

                for entry in entries {
                    send_line(&mut stream, &entry)?;
                }
            }

            ["MATCHMAKE", username] => {
                let accepted = {
                    let mut state = state.lock().unwrap();

                    if !state.leaderboard.contains(username)
                        || state.busy.contains(*username)
                    {
                        false
                    } else {
                        state.busy.insert(username.to_string());
                        true
                    }
                };

                if !accepted {
                    send_line(&mut stream, "ERR")?;
                    continue;
                }

                if let Err(e) = send_line(&mut stream, "QUEUING") {
                    state.lock().unwrap().busy.remove(*username);
                    return Err(e);
                }

                if let Err(e) = stream.set_nonblocking(true) {
                    state.lock().unwrap().busy.remove(*username);
                    return Err(e);
                }

                state.lock().unwrap().waiting.push_back(
                    WaitingPlayer {
                        username: username.to_string(),
                        stream,
                    },
                );

                // The matchmaking loop now owns this connection.
                return Ok(());
            }

            _ => send_line(&mut stream, "ERR")?,
        }
    }
}

fn disconnected(stream: &TcpStream) -> bool {
    let mut buffer = [0u8; 1];

    match stream.peek(&mut buffer) {
        Ok(0) => true,
        Ok(_) => false,

        Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
        Err(e) if e.kind() == io::ErrorKind::Interrupted => false,

        Err(_) => true,
    }
}

fn matchmaking_loop(
    state: SharedState,
    config: Arc<ServerConfig>,
) {
    loop {
        let pair = {
            let mut state = state.lock().unwrap();

            let mut i = 0;

            while i < state.waiting.len() {
                if disconnected(&state.waiting[i].stream) {
                    let player = state.waiting.remove(i).unwrap();
                    state.busy.remove(&player.username);
                } else {
                    i += 1;
                }
            }

            if state.waiting.len() >= 2 {
                let p0 = state.waiting.pop_front().unwrap();
                let p1 = state.waiting.pop_front().unwrap();

                let id = state.next_game_id;
                state.next_game_id += 1;

                Some((p0, p1, id))
            } else {
                None
            }
        };

        if let Some((p0, p1, id)) = pair {
            let state = Arc::clone(&state);
            let config = Arc::clone(&config);

            thread::spawn(move || {
                finish_game(p0, p1, id, state, config);
            });
        } else {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn finish_game(
    mut p0: WaitingPlayer,
    mut p1: WaitingPlayer,
    id: u64,
    state: SharedState,
    config: Arc<ServerConfig>,
) {
    let result = run_game(
        &mut p0.stream,
        &mut p1.stream,
        id,
        &config,
    );

    let mut state = state.lock().unwrap();

    match result {
        Ok(result) => {
            state.leaderboard.update(
                &p0.username,
                &p1.username,
                result,
            );

            if let Err(e) = state.leaderboard.save(
                &config.leaderboard_path,
            ) {
                eprintln!("Leaderboard save failed: {e}");
            }
        }

        Err(e) => eprintln!("Game error: {e}"),
    }

    state.busy.remove(&p0.username);
    state.busy.remove(&p1.username);
}

struct GameSocket<'a> {
    stream: &'a mut TcpStream,
    input_buffer: Vec<u8>,
    output_buffer: Vec<u8>,
    input: Option<TetrisAction>,
}

impl<'a> GameSocket<'a> {
    fn new(stream: &'a mut TcpStream) -> Self {
        Self {
            stream,
            input_buffer: Vec::new(),
            output_buffer: Vec::new(),
            input: None,
        }
    }

    fn receive_inputs(&mut self) -> io::Result<()> {
        let mut buffer = [0u8; 1024];

        // Limit work so a client cannot monopolize the game thread.
        for _ in 0..16 {
            match self.stream.read(&mut buffer) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Player disconnected",
                    ));
                }

                Ok(n) => {
                    self.input_buffer.extend_from_slice(&buffer[..n]);

                    while let Some(end) = self.input_buffer
                        .iter()
                        .position(|&b| b == b'\n')
                    {
                        let line: Vec<u8> =
                            self.input_buffer.drain(..=end).collect();

                        if let Ok(line) = std::str::from_utf8(&line) {
                            let fields: Vec<&str> =
                                line.split_whitespace().collect();

                            if let ["INPUT", action] = fields.as_slice() {
                                if self.input.is_none() {
                                    self.input = parse_action(action);
                                }
                            }
                        }
                    }

                    if self.input_buffer.len() > 4096 {
                        self.input_buffer.clear();
                    }
                }

                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    break;
                }

                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}

                Err(e) => return Err(e),
            }
        }

        Ok(())
    }

    fn take_input(&mut self) -> TetrisAction {
        self.input.take().unwrap_or(TetrisAction::E)
    }

    fn send(&mut self, message: &str) -> io::Result<()> {
        self.output_buffer.extend_from_slice(message.as_bytes());
        self.output_buffer.push(b'\n');

        if self.output_buffer.len() > 65536 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Client is not reading messages",
            ));
        }

        self.flush()
    }

    fn flush(&mut self) -> io::Result<()> {
        while !self.output_buffer.is_empty() {
            match self.stream.write(&self.output_buffer) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "Connection closed",
                    ));
                }

                Ok(n) => {
                    self.output_buffer.drain(..n);
                }

                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    break;
                }

                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}

                Err(e) => return Err(e),
            }
        }

        Ok(())
    }
}

fn run_game(
    stream0: &mut TcpStream,
    stream1: &mut TcpStream,
    id: u64,
    config: &ServerConfig,
) -> io::Result<MatchResult> {
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos()
        .wrapping_add(id as u128);

    let mut resources = Resources::load(&config.resources)
        .map_err(|e| invalid_data(&e.to_string()))?;

    resources.config.random_seed = seed_bytes(seed);

    let mut game = Multiplayer::new(&resources)
        .map_err(|e| invalid_data(&e))?;

    let mut p0 = GameSocket::new(stream0);
    let mut p1 = GameSocket::new(stream1);

    let mut trace0 = String::new();
    let mut trace1 = String::new();

    let mut timestamps = Vec::new();

    let start0 = p0.send(&format!("GAME_START 0 {seed}")).is_ok();
    let start1 = p1.send(&format!("GAME_START 1 {seed}")).is_ok();

    let mut result = match connection_result(start0, start1) {
        Some(result) => result,
        None => MatchResult::Draw,
    };

    let mut connected = start0 && start1;

    let mut next_tick = Instant::now() + TICK_DURATION;

    for tick in 0..config.max_game_ticks {
        if !connected {
            break;
        }

        // Receive inputs while waiting for the next tick.
        loop {
            let alive0 =
                p0.receive_inputs().and_then(|_| p0.flush()).is_ok();

            let alive1 =
                p1.receive_inputs().and_then(|_| p1.flush()).is_ok();

            if let Some(outcome) = connection_result(alive0, alive1) {
                result = outcome;
                connected = false;
                break;
            }

            let now = Instant::now();

            if now >= next_tick {
                break;
            }

            thread::sleep(
                (next_tick - now).min(Duration::from_millis(1)),
            );
        }

        if !connected {
            break;
        }

        timestamps.push(Instant::now());

        let action0 = p0.take_input();
        let action1 = p1.take_input();

        game.step(action0, action1)
            .map_err(|e| invalid_data(&e))?;

        let a0 = action_to_char(action0);
        let a1 = action_to_char(action1);

        trace0.push(a0);
        trace1.push(a1);

        let frame = format!("FRAME {tick} {a0} {a1}");

        let alive0 = p0.send(&frame).is_ok();
        let alive1 = p1.send(&frame).is_ok();

        if let Some(outcome) = connection_result(alive0, alive1) {
            result = outcome;
            break;
        }

        if game.game_over() {
            result = match (
                game.p1_topped_out(),
                game.p2_topped_out(),
            ) {
                (true, true) => MatchResult::Draw,
                (true, false) => MatchResult::Player1Win,
                (false, true) => MatchResult::Player0Win,
                _ => MatchResult::Draw,
            };

            break;
        }

        next_tick += TICK_DURATION;
    }

    let (message0, message1) = match result {
        MatchResult::Player0Win => ("WIN", "LOSS"),
        MatchResult::Player1Win => ("LOSS", "WIN"),
        MatchResult::Draw => ("DRAW", "DRAW"),
    };

    let _ = p0.send(&format!("GAMEOVER {message0}"));
    let _ = p1.send(&format!("GAMEOVER {message1}"));

    // Give any pending final messages a chance to be sent.
    let deadline = Instant::now() + Duration::from_millis(100);

    while Instant::now() < deadline {
        let _ = p0.flush();
        let _ = p1.flush();

        if p0.output_buffer.is_empty()
            && p1.output_buffer.is_empty()
        {
            break;
        }

        thread::sleep(Duration::from_millis(1));
    }

    let game_id = format!("{seed}-{id}");

    if let Some(dir) = &config.trace_dir {
        let path = dir.join(format!("{game_id}.txt"));

        if let Err(e) = fs::write(
            path,
            format!("{trace0}\n{trace1}\n"),
        ) {
            eprintln!("Trace write failed: {e}");
        }
    }

    if let Some(dir) = &config.tick_stats {
        if let Err(e) = write_tick_stats(
            dir.join(format!("{game_id}.txt")),
            &timestamps,
        ) {
            eprintln!("Tick statistics write failed: {e}");
        }
    }

    Ok(result)
}

fn connection_result(
    alive0: bool,
    alive1: bool,
) -> Option<MatchResult> {
    match (alive0, alive1) {
        (true, true) => None,
        (true, false) => Some(MatchResult::Player0Win),
        (false, true) => Some(MatchResult::Player1Win),
        (false, false) => Some(MatchResult::Draw),
    }
}

fn write_tick_stats(
    path: PathBuf,
    timestamps: &[Instant],
) -> io::Result<()> {
    use std::fmt::Write as _;

    let mut output = String::new();

    for k in 1..timestamps.len() {
        let interval = timestamps[k]
            .duration_since(timestamps[k - 1])
            .as_micros();

        let elapsed = timestamps[k]
            .duration_since(timestamps[0])
            .as_micros() as i128;

        let expected =
            (k as i128 * 1_000_000) / 60;

        let lateness = elapsed - expected;

        let _ = writeln!(
            output,
            "{k} {interval} {lateness}",
        );
    }

    fs::write(path, output)
}