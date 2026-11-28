use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;

use crate::protocol::valid_username;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayerStats {
    pub elo: f64,
    pub wins: u64,
    pub losses: u64,
    pub draws: u64,
}

impl Default for PlayerStats {
    fn default() -> Self {
        Self {
            elo: 1000.0,
            wins: 0,
            losses: 0,
            draws: 0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum MatchResult {
    Player0Win,
    Player1Win,
    Draw,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Leaderboard {
    players: HashMap<String, PlayerStats>,
}

impl Leaderboard {
    pub fn register(&mut self, username: &str) -> bool {
        if !valid_username(username)
            || self.players.contains_key(username)
        {
            return false;
        }

        self.players.insert(
            username.to_string(),
            PlayerStats::default(),
        );

        true
    }

    pub fn contains(&self, username: &str) -> bool {
        self.players.contains_key(username)
    }

    pub fn elo(&self, username: &str) -> Option<f64> {
        self.players.get(username).map(|player| player.elo)
    }

    pub fn update(
        &mut self,
        player0: &str,
        player1: &str,
        result: MatchResult,
    ) {
        if player0 == player1 {
            return;
        }

        let Some(elo0) = self.elo(player0) else {
            return;
        };

        let Some(elo1) = self.elo(player1) else {
            return;
        };

        let expected0 =
            1.0 / (1.0 + 10.0_f64.powf((elo1 - elo0) / 400.0));

        let expected1 = 1.0 - expected0;

        let (score0, score1) = match result {
            MatchResult::Player0Win => (1.0, 0.0),
            MatchResult::Player1Win => (0.0, 1.0),
            MatchResult::Draw => (0.5, 0.5),
        };

        let p0 = self.players.get_mut(player0).unwrap();

        p0.elo += 32.0 * (score0 - expected0);

        match result {
            MatchResult::Player0Win => p0.wins += 1,
            MatchResult::Player1Win => p0.losses += 1,
            MatchResult::Draw => p0.draws += 1,
        }

        let p1 = self.players.get_mut(player1).unwrap();

        p1.elo += 32.0 * (score1 - expected1);

        match result {
            MatchResult::Player0Win => p1.losses += 1,
            MatchResult::Player1Win => p1.wins += 1,
            MatchResult::Draw => p1.draws += 1,
        }
    }

    pub fn lines(&self) -> Vec<String> {
        let mut players: Vec<_> = self.players.iter().collect();

        players.sort_by(|a, b| {
            b.1.elo
                .total_cmp(&a.1.elo)
                .then_with(|| a.0.cmp(b.0))
        });

        players
            .iter()
            .enumerate()
            .map(|(i, (username, stats))| {
                format!(
                    "{} {} {:.0} {} {} {}",
                    i + 1,
                    username,
                    stats.elo,
                    stats.wins,
                    stats.losses,
                    stats.draws,
                )
            })
            .collect()
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        match fs::read_to_string(path) {
            Ok(contents) => {
                serde_json::from_str(&contents)
                    .map_err(io::Error::other)
            }

            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Ok(Self::default())
            }

            Err(e) => Err(e),
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let contents = serde_json::to_string(self)
            .map_err(io::Error::other)?;

        let temp_path = path.with_extension("tmp");

        fs::write(&temp_path, contents)?;
        fs::rename(temp_path, path)
    }
}