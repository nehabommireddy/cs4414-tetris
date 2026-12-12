use std::fs;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::input::TetrisAction;
use crate::leaderboard::MatchResult;
use crate::multiplayer::Multiplayer;
use crate::protocol::{action_to_char, invalid_data, parse_action, seed_bytes};
use crate::resources::Resources;
use crate::server_threads::ServerConfig;

const TICK_DURATION: Duration = Duration::from_nanos(1_000_000_000 / 60);

struct GameSocket<'a> {
    stream: &'a mut TcpStream,
    input_buffer: Vec<u8>,
    output_buffer: Vec<u8>,
    input: Option<TetrisAction>,
}

impl<'a> GameSocket<'a> {
    fn new(stream: &'a mut TcpStream) -> Self {
        Self {stream, input_buffer: Vec::new(), output_buffer: Vec::new(), input: None}
    }

    fn receive_inputs(&mut self) -> io::Result<()> {
        let mut buffer = [0u8; 1024];

        for _ in 0..16 {
            match self.stream.read(&mut buffer) {
                Ok(0) => {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Player disconnected",));
                }

                Ok(n) => {
                    self.input_buffer.extend_from_slice(&buffer[..n]);

                    while let Some(end) = self.input_buffer.iter().position(|&b| b == b'\n') {
                        let line: Vec<u8> = self.input_buffer.drain(..=end).collect();

                        if let Ok(line) = std::str::from_utf8(&line) {
                            let fields: Vec<&str> = line.split_whitespace().collect();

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

                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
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
                "Client fails to read messages",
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

                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }

        Ok(())
    }
}

pub fn run(stream0: &mut TcpStream, stream1: &mut TcpStream, id: u64, config: &ServerConfig) -> io::Result<MatchResult> {
    let seed = SystemTime::now().duration_since(UNIX_EPOCH).map_err(io::Error::other)?.as_nanos().wrapping_add(id as u128);
    let mut resources = Resources::load(&config.resources).map_err(|e| invalid_data(&e.to_string()))?;

    resources.config.random_seed = seed_bytes(seed);

    let mut game = Multiplayer::new(&resources).map_err(|e| invalid_data(&e))?;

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

        loop {
            let alive0 = p0.receive_inputs().and_then(|_| p0.flush()).is_ok();
            let alive1 = p1.receive_inputs().and_then(|_| p1.flush()).is_ok();

            if let Some(outcome) = connection_result(alive0, alive1) {
                result = outcome;
                connected = false;
                break;
            }

            let now = Instant::now();
            if now >= next_tick {
                break;
            }

            thread::sleep((next_tick - now).min(Duration::from_millis(1)));
        }

        if !connected {
            break;
        }

        timestamps.push(Instant::now());

        let action0 = p0.take_input();
        let action1 = p1.take_input();
        game.step(action0, action1).map_err(|e| invalid_data(&e))?;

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
            result = match (game.p1_topped_out(), game.p2_topped_out()) {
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

    let deadline = Instant::now() + Duration::from_millis(100);
    while Instant::now() < deadline {
        let _ = p0.flush();
        let _ = p1.flush();

        if p0.output_buffer.is_empty() && p1.output_buffer.is_empty() {
            break;
        }

        thread::sleep(Duration::from_millis(1));
    }

    let game_id = format!("{seed}-{id}");

    if let Some(dir) = &config.trace_dir {
        let path = dir.join(format!("{game_id}.txt"));
        if let Err(e) = fs::write(path, format!("{trace0}\n{trace1}\n")) {
            eprintln!("Trace write failed: {e}");
        }
    }

    if let Some(dir) = &config.tick_stats {
        if let Err(e) = write_tick_stats(dir.join(format!("{game_id}.txt")), &timestamps) {
            eprintln!("Tick statistics write failed: {e}");
        }
    }

    Ok(result)
}

fn connection_result(alive0: bool, alive1: bool) -> Option<MatchResult> {
    match (alive0, alive1) {
        (true, true) => None,
        (true, false) => Some(MatchResult::Player0Win),
        (false, true) => Some(MatchResult::Player1Win),
        (false, false) => Some(MatchResult::Draw),
    }
}

fn write_tick_stats(path: PathBuf, timestamps: &[Instant]) -> io::Result<()> {
    use std::fmt::Write as _;

    let mut output = String::new();
    for k in 1..timestamps.len() {
        let interval = timestamps[k].duration_since(timestamps[k - 1]).as_micros();
        let elapsed = timestamps[k].duration_since(timestamps[0]).as_micros() as i128;
        let expected = (k as i128 * 1_000_000) / 60;
        let lateness = elapsed - expected;
        let _ = writeln!(output, "{k} {interval} {lateness}");
    }

    fs::write(path, output)
}
