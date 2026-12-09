use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::{self, BufReader};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::game_session;
use crate::leaderboard::Leaderboard;
use crate::matchmaking::{self, MatchmakingPlayer};
use crate::protocol::{read_line, send_line};

pub struct ServerConfig {
    pub resources: PathBuf,
    pub port: u16,
    pub trace_dir: Option<PathBuf>,
    pub max_game_ticks: usize,
    pub tick_stats: Option<PathBuf>,
    pub leaderboard_path: PathBuf,
}

pub struct WaitingPlayer {
    pub username: String,
    pub elo: f64,
    pub queued_at: Instant,
    pub stream: TcpStream,
}

impl MatchmakingPlayer for WaitingPlayer {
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

struct ServerState {
    leaderboard: Leaderboard,
    waiting: VecDeque<WaitingPlayer>,
    busy: HashSet<String>,
    next_game_id: u64,
}

type SharedState = Arc<Mutex<ServerState>>;

pub fn run(config: ServerConfig) -> io::Result<()> {
    let leaderboard = Leaderboard::load(&config.leaderboard_path)?;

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
                    if let Err(e) = handle_client(stream, state, config) {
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
                        state.leaderboard.save(&config.leaderboard_path)?;
                        true
                    } else {
                        false
                    }
                };

                send_line(&mut stream, if registered { "OK" } else { "ERR" })?;
            }

            ["LEADERBOARD"] => {
                let entries = {
                    let state = state.lock().unwrap();
                    state.leaderboard.lines()
                };

                send_line(&mut stream, &format!("LEADERBOARD {}", entries.len()))?;
                for entry in entries {
                    send_line(&mut stream, &entry)?;
                }
            }

            ["MATCHMAKE", username] => {
                let elo = {
                    let mut state = state.lock().unwrap();
                    if state.busy.contains(*username) {
                        None
                    } else if let Some(elo) = state.leaderboard.elo(username) {
                        state.busy.insert(username.to_string());
                        Some(elo)
                    } else {
                        None
                    }
                };

                let Some(elo) = elo else {
                    send_line(&mut stream, "ERR")?;
                    continue;
                };

                if let Err(e) = send_line(&mut stream, "QUEUING") {
                    state.lock().unwrap().busy.remove(*username);
                    return Err(e);
                }

                if let Err(e) = stream.set_nonblocking(true) {
                    state.lock().unwrap().busy.remove(*username);
                    return Err(e);
                }

                state.lock().unwrap().waiting.push_back(WaitingPlayer {
                    username: username.to_string(),
                    elo,
                    queued_at: Instant::now(),
                    stream,
                });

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

fn matchmaking_loop(state: SharedState, config: Arc<ServerConfig>) {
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
                if let Some((p0, p1)) = matchmaking::find_pair(&mut state.waiting, Instant::now()) {
                    let id = state.next_game_id;
                    state.next_game_id += 1;
                    Some((p0, p1, id))
                } else {
                    None
                }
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
    let result = game_session::run(&mut p0.stream, &mut p1.stream, id, &config);
    let mut state = state.lock().unwrap();

    match result {
        Ok(result) => {
            state.leaderboard.update(&p0.username, &p1.username, result);
            if let Err(e) = state.leaderboard.save(&config.leaderboard_path) {
                eprintln!("Leaderboard save failed: {e}");
            }
        }
        Err(e) => eprintln!("Game error: {e}"),
    }

    state.busy.remove(&p0.username);
    state.busy.remove(&p1.username);
}
