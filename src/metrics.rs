//! Quality-of-service measurements shared by the server implementations.
//!
//! Design constraints (see project spec, part 5):
//! * Measuring must not perturb what is measured, so nothing is written to disk
//!   or stdout per tick. Tick timestamps are kept in memory and written once,
//!   after the game finishes.
//! * Timestamps use `Instant` (monotonic), never wall-clock time.
//! * Memory: each tick costs 4 bytes (`u32` microseconds since the first tick;
//!   a u32 covers ~71 minutes, far longer than the 5 minute game cap). A full
//!   18 000 tick game therefore costs ~70 KiB, versus ~280 KiB for a
//!   `Vec<Instant>` on Linux (16 bytes each). The vector grows on demand
//!   rather than being pre-sized to `max_game_ticks`, because most games end
//!   long before the cap and pre-sizing 10k concurrent games would waste
//!   hundreds of MB.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

/// Nominal tick rate; T = 1_000_000 / 60 us, computed as k*1e6/60 to avoid drift.
const TICKS_PER_SECOND: i64 = 60;

/// Records t_k for every tick k of one game.
pub struct TickRecorder {
    enabled: bool,
    start: Option<Instant>,
    offsets_us: Vec<u32>,
}

impl TickRecorder {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            start: None,
            offsets_us: Vec::new(),
        }
    }

    /// Call immediately after the tick loop wakes up, before any other work.
    #[inline]
    pub fn record(&mut self, now: Instant) {
        if !self.enabled {
            return;
        }

        let start = *self.start.get_or_insert(now);
        let offset = now.duration_since(start).as_micros();
        self.offsets_us.push(offset.min(u32::MAX as u128) as u32);
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn offsets_us(&self) -> &[u32] {
        &self.offsets_us
    }

    /// Renders the `<k> <i_k us> <l_k us>` file described in the spec.
    pub fn render(&self) -> String {
        render_tick_stats(&self.offsets_us)
    }
}

/// `offsets_us[k]` is t_k - t_0 in microseconds. Emits one line per k >= 1:
/// `k i_k l_k` where i_k = t_k - t_{k-1} and l_k = t_k - (t_0 + k*T).
pub fn render_tick_stats(offsets_us: &[u32]) -> String {
    let mut output = String::with_capacity(offsets_us.len() * 16);

    for k in 1..offsets_us.len() {
        let interval = offsets_us[k] as i64 - offsets_us[k - 1] as i64;
        let expected = (k as i64 * 1_000_000) / TICKS_PER_SECOND;
        let lateness = offsets_us[k] as i64 - expected;
        let _ = writeln!(output, "{k} {interval} {lateness}");
    }

    output
}

/// One finished game, as seen by the server's matchmaker.
pub struct MatchRecord<'a> {
    pub game_id: &'a str,
    pub player0: &'a str,
    pub player1: &'a str,
    /// Elo of each player at the moment they were matched.
    pub elo0: f64,
    pub elo1: f64,
    /// Time each player spent in the matchmaking queue.
    pub wait0: Duration,
    pub wait1: Duration,
    /// 0 = player 0 won, 1 = player 1 won, 0.5 = draw.
    pub outcome: &'static str,
    pub ticks: usize,
}

pub const MATCH_LOG_HEADER: &str =
    "game_id,player0,player1,elo0,elo1,expected0,fairness,wait0_ms,wait1_ms,outcome,ticks\n";

/// Pre-match fairness ("fun") in [0, 1]: 1 when the Elo model predicts a coin
/// flip, 0 when the outcome is a foregone conclusion.
/// fairness = 1 - 2 * |E_0 - 0.5|.
pub fn fairness(elo0: f64, elo1: f64) -> f64 {
    1.0 - 2.0 * (expected_score(elo0, elo1) - 0.5).abs()
}

pub fn expected_score(elo_a: f64, elo_b: f64) -> f64 {
    1.0 / (1.0 + 10f64.powf((elo_b - elo_a) / 400.0))
}

impl MatchRecord<'_> {
    pub fn csv_line(&self) -> String {
        format!(
            "{},{},{},{:.1},{:.1},{:.4},{:.4},{},{},{},{}\n",
            self.game_id,
            self.player0,
            self.player1,
            self.elo0,
            self.elo1,
            expected_score(self.elo0, self.elo1),
            fairness(self.elo0, self.elo1),
            self.wait0.as_millis(),
            self.wait1.as_millis(),
            self.outcome,
            self.ticks,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perfect_ticks_have_zero_lateness() {
        let offsets: Vec<u32> = (0..4).map(|k| (k * 1_000_000 / 60) as u32).collect();
        let text = render_tick_stats(&offsets);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines, ["1 16666 0", "2 16667 0", "3 16667 0"]);
    }

    #[test]
    fn late_tick_is_reported() {
        let text = render_tick_stats(&[0, 16_666, 40_000]);
        assert_eq!(text.lines().nth(1), Some("2 23334 6667"));
    }

    #[test]
    fn fairness_is_one_for_equal_elo() {
        assert!((fairness(1200.0, 1200.0) - 1.0).abs() < 1e-12);
        assert!(fairness(1000.0, 1800.0) < 0.05);
    }

    #[test]
    fn disabled_recorder_stores_nothing() {
        let mut recorder = TickRecorder::new(false);
        recorder.record(Instant::now());
        assert!(recorder.offsets_us().is_empty());
    }
}
