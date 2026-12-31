//! Whether a machine does more with two pieces at once than with one. A program
//! that uses the graphics card leaves it waiting while it prepares what comes
//! next, and another one can use it then. How much that gives depends on the
//! card, the system and the scene, so each machine tries it and measures. What
//! is best changes with the scene and with who else uses the machine, so it
//! tries again now and then, and at once if the pieces become slower.

use std::process::{Command, Stdio};

use crate::need::{Memory, spare};

/// Pieces to measure with one at a time, and then with two.
const ALONE: usize = 3;
const TOGETHER: usize = 6;
/// Pieces until it tries again. Each time that nothing changes, twice as many.
const AGAIN: [usize; 2] = [120, 960];
/// Pieces in a row that have to be slower, and by how much, to try before that.
const SLOWER: (usize, f64) = (4, 1.3);
/// A gain under this is not worth the memory.
const WORTH: f64 = 1.03;
/// What `sobras` is called with to say how much memory the cards have.
pub const CARDS: &str = "cards";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Alone,
    /// Somebody is looking at the memory.
    Asking,
    Together,
    Settled(bool),
}

/// What is known of the job in hand.
pub struct Pair {
    job: u64,
    stage: Stage,
    seconds: Vec<f64>,
    /// Seconds for a piece, one at a time, and with two once it settled.
    alone: f64,
    each: f64,
    /// The least that a piece alone has taken in this job.
    best: f64,
    /// Pieces since it settled, how many until it tries again, and how many of
    /// the last ones were slow.
    since: usize,
    until: usize,
    slow: usize,
}

/// What to do after a piece.
#[derive(Debug, PartialEq, Eq)]
pub enum Then {
    Nothing,
    /// See if there is memory for two. `slower` if a piece alone takes much
    /// longer than it did: then the scene is heavier, or somebody is there.
    Ask {
        slower: bool,
    },
}

impl Pair {
    pub fn new(job: u64) -> Self {
        Self {
            job,
            stage: Stage::Alone,
            seconds: Vec::new(),
            alone: 0.0,
            each: 0.0,
            best: f64::INFINITY,
            since: 0,
            until: AGAIN[0],
            slow: 0,
        }
    }

    /// The job that may have two pieces at once, if any.
    pub fn job(&self) -> Option<u64> {
        matches!(self.stage, Stage::Together | Stage::Settled(true)).then_some(self.job)
    }

    pub fn is_for(&self, job: u64) -> bool {
        self.job == job
    }

    /// Notes a piece that went well with as many `others` at its side from start
    /// to end.
    pub fn note(&mut self, others: usize, seconds: f64) -> Then {
        let (wanted, enough) = match self.stage {
            Stage::Alone => (0, ALONE),
            Stage::Together => (1, TOGETHER),
            Stage::Asking => return Then::Nothing,
            Stage::Settled(two) => {
                self.settled(if two { 1 } else { 0 } == others, seconds);
                return Then::Nothing;
            }
        };
        if others != wanted {
            return Then::Nothing;
        }
        self.seconds.push(seconds);
        if self.seconds.len() < enough {
            return Then::Nothing;
        }
        let each = self.seconds.drain(..).sum::<f64>() / enough as f64;
        if self.stage == Stage::Alone {
            self.alone = each;
            self.best = self.best.min(each);
            self.stage = Stage::Asking;
            return Then::Ask { slower: each > self.best * SLOWER.1 };
        }
        let faster = 2.0 / each > WORTH / self.alone;
        let (pieces, alone) = (if faster { "two pieces" } else { "one piece" }, self.alone);
        eprintln!("doing {pieces} at once: one takes {alone:.2} s, and two {each:.2} s");
        self.settle(faster, if faster { each } else { alone });
        Then::Nothing
    }

    /// A piece after it settled.
    fn settled(&mut self, comparable: bool, seconds: f64) {
        self.since += 1;
        if comparable {
            let slow = seconds > self.each * SLOWER.1;
            self.slow = if slow { self.slow + 1 } else { 0 };
        }
        if self.slow >= SLOWER.0 {
            self.until = AGAIN[0];
        } else if self.since < self.until {
            return;
        }
        self.stage = Stage::Alone;
    }

    fn settle(&mut self, two: bool, each: f64) {
        self.stage = Stage::Settled(two);
        self.each = each;
        (self.since, self.slow) = (0, 0);
        self.until = (self.until * 2).min(AGAIN[1]);
        self.seconds.clear();
    }

    /// Whether it may try with two.
    pub fn answer(&mut self, may: bool) {
        if may { self.stage = Stage::Together } else { self.settle(false, self.alone) }
    }

    /// A piece failed: maybe there was no memory for both after all.
    pub fn trouble(&mut self) {
        self.settle(false, self.alone.max(self.each));
    }
}

/// Whether another program like this one, that uses `memory`, fits in the machine.
pub fn room_for_another(memory: u64) -> bool {
    let Some((total, available)) = Memory::new().map(|mut now| now.read()) else { return false };
    if available < memory + spare(total) {
        return false;
    }
    // In a program of its own: the driver of a card stays in memory once loaded.
    let Ok(here) = std::env::current_exe() else { return false };
    let output = Command::new(here).arg(CARDS).stdin(Stdio::null()).output();
    output.is_ok_and(|output| fits(&String::from_utf8_lossy(&output.stdout)))
}

/// Reads a line for each card, with its memory and how much of it is free. One
/// is needed, and in all of them there has to be as much free as in use.
fn fits(cards: &str) -> bool {
    let fits = |line: &str| {
        let (total, free) = line.split_once(' ')?;
        let (total, free): (u64, u64) = (total.parse().ok()?, free.parse().ok()?);
        // What is in use was there before, or is of the first: a tenth more is spare.
        Some(free / 11 >= total.saturating_sub(free) / 10)
    };
    !cards.trim().is_empty() && cards.lines().all(|line| fits(line) == Some(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tried(together: f64) -> Pair {
        let mut pair = Pair::new(1);
        alone(&mut pair, 1.0, false);
        pair.answer(true);
        assert_eq!(pair.job(), Some(1));
        // The one that was alone for a while says nothing.
        pair.note(0, 0.1);
        (0..TOGETHER).for_each(|_| assert_eq!(pair.note(1, together), Then::Nothing));
        pair
    }

    /// Measures what is needed with one at a time.
    fn alone(pair: &mut Pair, seconds: f64, slower: bool) {
        for _ in 1..ALONE {
            assert_eq!(pair.note(0, seconds), Then::Nothing);
            assert_eq!(pair.job(), None);
        }
        assert_eq!(pair.note(0, seconds), Then::Ask { slower });
        // Until somebody answers.
        assert_eq!(pair.note(0, seconds), Then::Nothing);
    }

    #[test]
    fn tries_again_later_and_less_each_time() {
        let mut pair = tried(1.6);
        for _ in 1..2 * AGAIN[0] {
            pair.note(1, 1.6);
            assert_eq!(pair.job(), Some(1));
        }
        pair.note(1, 1.6);
        assert_eq!(pair.job(), None);
        alone(&mut pair, 1.0, false);
        pair.answer(false);
        (0..2 * AGAIN[0]).for_each(|_| assert_eq!(pair.note(0, 1.0), Then::Nothing));
        assert_eq!(pair.stage, Stage::Settled(false));
    }

    #[test]
    fn tries_at_once_when_the_pieces_become_slower() {
        let mut pair = tried(1.6);
        // One slow piece is nothing, nor one that had other company.
        for seconds in [3.0, 3.0, 3.0, 1.6, 3.0, 3.0, 3.0] {
            pair.note(1, seconds);
        }
        pair.note(0, 3.0);
        assert_eq!(pair.job(), Some(1));
        pair.note(1, 3.0);
        assert_eq!(pair.job(), None);
        alone(&mut pair, 1.5, true);
    }

    #[test]
    fn stays_with_what_is_faster() {
        assert_eq!(tried(1.6).job(), Some(1));
        assert_eq!(tried(1.99).job(), None);
        assert_eq!(tried(2.4).job(), None);
    }

    #[test]
    fn goes_back_to_one_when_something_fails() {
        let mut pair = tried(1.5);
        pair.trouble();
        assert_eq!(pair.job(), None);
        let mut pair = Pair::new(1);
        pair.answer(false);
        assert!(pair.note(0, 1.0) == Then::Nothing && pair.job().is_none());
    }

    #[test]
    fn needs_as_much_memory_free_as_in_use() {
        let gib = |total: u64, free: u64| format!("{} {}\n", total << 30, free << 30);
        assert!(fits(&gib(6, 4)));
        assert!(!fits(&gib(4, 2)) && fits(&gib(8, 5)));
        assert!(!fits(&(gib(6, 4) + &gib(4, 1))));
        assert!(!fits("") && !fits("no card\n"));
    }
}
