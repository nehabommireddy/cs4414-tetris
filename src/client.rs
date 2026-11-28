use std::io::{self, BufReader};
use std::net::TcpStream;

use crate::bot::MultiPlayerBot;
use crate::input::TetrisAction;
use crate::multiplayer::Multiplayer;
use crate::protocol::{
    action_to_char, invalid_data, parse_action,
    read_line, seed_bytes, send_line,
};
use crate::resources::Resources;

pub struct Client {
    stream: TcpStream,
    reader: BufReader<TcpStream>,
}

impl Client {
    pub fn connect(server_addr: &str) -> io::Result<Self> {
        let stream = TcpStream::connect(server_addr)?;
        stream.set_nodelay(true)?;

        let reader = BufReader::new(stream.try_clone()?);

        Ok(Self { stream, reader })
    }

    pub fn register(&mut self, username: &str) -> io::Result<()> {
        send_line(
            &mut self.stream,
            &format!("REGISTER {username}"),
        )?;

        let response = read_line(&mut self.reader)?;

        if response == "OK" {
            Ok(())
        } else {
            Err(invalid_data("Registration failed"))
        }
    }

    pub fn leaderboard(&mut self) -> io::Result<Vec<String>> {
        send_line(&mut self.stream, "LEADERBOARD")?;

        let response = read_line(&mut self.reader)?;
        let fields: Vec<&str> = response.split_whitespace().collect();

        if fields.len() != 2 || fields[0] != "LEADERBOARD" {
            return Err(invalid_data("Invalid leaderboard response"));
        }

        let count = fields[1]
            .parse::<usize>()
            .map_err(|_| invalid_data("Invalid leaderboard count"))?;

        let mut entries = Vec::new();

        for _ in 0..count {
            entries.push(read_line(&mut self.reader)?);
        }

        Ok(entries)
    }

    pub fn matchmake(
        mut self,
        username: &str,
    ) -> io::Result<GameConnection> {
        send_line(
            &mut self.stream,
            &format!("MATCHMAKE {username}"),
        )?;

        let response = read_line(&mut self.reader)?;

        if response != "QUEUING" {
            return Err(invalid_data("Matchmaking failed"));
        }

        let response = read_line(&mut self.reader)?;
        let fields: Vec<&str> = response.split_whitespace().collect();

        if fields.len() != 3 || fields[0] != "GAME_START" {
            return Err(invalid_data("Invalid GAME_START"));
        }

        let player_id = fields[1]
            .parse::<usize>()
            .map_err(|_| invalid_data("Invalid player ID"))?;

        if player_id > 1 {
            return Err(invalid_data("Invalid player ID"));
        }

        let seed = fields[2]
            .parse::<u128>()
            .map_err(|_| invalid_data("Invalid seed"))?;

        Ok(GameConnection {
            client: self,
            player_id,
            seed,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameResult {
    Win,
    Loss,
    Draw,
}

pub struct GameConnection {
    client: Client,
    player_id: usize,
    seed: u128,
}

impl GameConnection {
    pub fn play<B: MultiPlayerBot>(
        mut self,
        mut bot: B,
        resources: &mut Resources,
    ) -> io::Result<GameResult> {
        resources.config.random_seed = seed_bytes(self.seed);

        let mut game = Multiplayer::new(resources)
            .map_err(|e| invalid_data(&e))?;

        let mut expected_tick = 0;

        self.send_move(&mut bot, &game)?;

        loop {
            let response = read_line(&mut self.client.reader)?;
            let fields: Vec<&str> =
                response.split_whitespace().collect();

            match fields.as_slice() {
                ["FRAME", tick, p0, p1] => {
                    let tick = tick
                        .parse::<usize>()
                        .map_err(|_| invalid_data("Invalid tick"))?;

                    if tick != expected_tick {
                        return Err(invalid_data("Unexpected tick"));
                    }

                    let action0 = parse_action(p0)
                        .ok_or_else(|| invalid_data("Invalid action"))?;

                    let action1 = parse_action(p1)
                        .ok_or_else(|| invalid_data("Invalid action"))?;

                    game.step(action0, action1)
                        .map_err(|e| invalid_data(&e))?;

                    expected_tick += 1;

                    if !game.game_over() {
                        self.send_move(&mut bot, &game)?;
                    }
                }

                ["GAMEOVER", "WIN"] => {
                    return Ok(GameResult::Win);
                }

                ["GAMEOVER", "LOSS"] => {
                    return Ok(GameResult::Loss);
                }

                ["GAMEOVER", "DRAW"] => {
                    return Ok(GameResult::Draw);
                }

                _ => {
                    return Err(invalid_data("Unexpected server message"));
                }
            }
        }
    }

    fn send_move<B: MultiPlayerBot>(
        &mut self,
        bot: &mut B,
        game: &Multiplayer<'_>,
    ) -> io::Result<()> {
        let p0_state = game.p1().board_state();
        let p1_state = game.p2().board_state();

        let p0_garbage = game.p1_garbage();
        let p1_garbage = game.p2_garbage();

        let action = if self.player_id == 0 {
            bot.get_move(
                &p0_state,
                &p0_garbage,
                &p1_state,
                &p1_garbage,
            )
        } else {
            bot.get_move(
                &p1_state,
                &p1_garbage,
                &p0_state,
                &p0_garbage,
            )
        };

        let action = action_to_char(TetrisAction::from(action));

        send_line(
            &mut self.client.stream,
            &format!("INPUT {action}"),
        )
    }
}