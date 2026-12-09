use std::collections::VecDeque;
use std::time::Instant;

pub trait MatchmakingPlayer {
    fn username(&self) -> &str;
    fn elo(&self) -> f64;
    fn queued_at(&self) -> Instant;
}

#[derive(Debug, Clone)]
pub struct QueuedPlayer {
    pub connection_id: u64,
    pub username: String,
    pub elo: f64,
    pub queued_at: Instant,
}

impl MatchmakingPlayer for QueuedPlayer {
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

pub fn enqueue<T: MatchmakingPlayer>(queue: &mut VecDeque<T>, player: T) -> bool {
    if queue
        .iter()
        .any(|queued| queued.username() == player.username())
    {
        return false;
    }

    queue.push_back(player);
    true
}

pub fn remove_username<T: MatchmakingPlayer>(queue: &mut VecDeque<T>, username: &str) -> bool {
    let original_len = queue.len();
    queue.retain(|player| player.username() != username);
    queue.len() != original_len
}

pub fn find_pair<T: MatchmakingPlayer>(queue: &mut VecDeque<T>, _now: Instant) -> Option<(T, T)> {
    if queue.len() < 2 {
        return None;
    }

    let oldest_index = queue
        .iter()
        .enumerate()
        .min_by_key(|(index, player)| (player.queued_at(), *index))
        .map(|(index, _)| index)?;
    let oldest_elo = queue.get(oldest_index)?.elo();

    let opponent_index = queue
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != oldest_index)
        .min_by(|(index_a, player_a), (index_b, player_b)| {
            (player_a.elo() - oldest_elo)
                .abs()
                .total_cmp(&(player_b.elo() - oldest_elo).abs())
                .then_with(|| index_a.cmp(index_b))
        })
        .map(|(index, _)| index)?;

    let (low_index, high_index) = if oldest_index < opponent_index {
        (oldest_index, opponent_index)
    } else {
        (opponent_index, oldest_index)
    };

    let high_player = queue.remove(high_index)?;
    let low_player = queue.remove(low_index)?;

    if oldest_index == low_index {
        Some((low_player, high_player))
    } else {
        Some((high_player, low_player))
    }
}

pub fn remove_connection(
    queue: &mut VecDeque<QueuedPlayer>,
    connection_id: u64,
) -> Option<QueuedPlayer> {
    let index = queue
        .iter()
        .position(|player| player.connection_id == connection_id)?;
    queue.remove(index)
}

#[cfg(test)]
mod tests {
    use super::{QueuedPlayer, enqueue, find_pair, remove_connection};
    use std::collections::VecDeque;
    use std::time::{Duration, Instant};

    fn player(connection_id: u64, username: &str, elo: f64, queued_at: Instant) -> QueuedPlayer {
        QueuedPlayer {
            connection_id,
            username: username.to_string(),
            elo,
            queued_at,
        }
    }

    #[test]
    fn pairs_oldest_player_with_closest_elo() {
        let now = Instant::now();
        let mut queue = VecDeque::new();
        enqueue(
            &mut queue,
            player(1, "oldest", 1000.0, now - Duration::from_secs(10)),
        );
        enqueue(&mut queue, player(2, "farther", 1200.0, now));
        enqueue(&mut queue, player(3, "closest", 1005.0, now));

        let (first, second) = find_pair(&mut queue, now).unwrap();

        assert_eq!(first.connection_id, 1);
        assert_eq!(second.connection_id, 3);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.front().unwrap().connection_id, 2);
    }

    #[test]
    fn connection_removal_returns_the_queued_player() {
        let now = Instant::now();
        let mut queue = VecDeque::new();
        enqueue(&mut queue, player(7, "bot", 1000.0, now));

        let removed = remove_connection(&mut queue, 7).unwrap();

        assert_eq!(removed.username, "bot");
        assert!(queue.is_empty());
    }

    #[test]
    fn matchmaking_waits_until_two_players_are_queued() {
        let now = Instant::now();
        let mut queue = VecDeque::new();
        enqueue(&mut queue, player(1, "solo", 1000.0, now));

        assert!(find_pair(&mut queue, now).is_none());
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn duplicate_usernames_cannot_enter_the_queue_twice() {
        let now = Instant::now();
        let mut queue = VecDeque::new();
        assert!(enqueue(&mut queue, player(1, "same-bot", 1000.0, now)));
        assert!(!enqueue(&mut queue, player(2, "same-bot", 1200.0, now)));
        assert_eq!(queue.len(), 1);
    }
}
