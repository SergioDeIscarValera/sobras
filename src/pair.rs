//! Whether a machine does more with two pieces at once than with one. A program
//! that uses the graphics card leaves it waiting while it prepares what comes
//! next, and another one can use it then. How much that gives depends on the
//! card, the system and the scene, so each machine tries it and measures.

use std::process::{Command, Stdio};

/// Pieces to measure with one at a time, and then with two.
const ALONE: usize = 3;
const TOGETHER: usize = 6;
/// A gain under this is not worth the memory.
const WORTH: f64 = 1.03;
/// Memory to leave for whoever uses the machine.
const SPARE: u64 = 1 << 30;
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
    /// Seconds for a piece, one at a time.
    alone: f64,
}

impl Pair {
    pub fn new(job: u64) -> Self {
        Self { job, stage: Stage::Alone, seconds: Vec::new(), alone: 0.0 }
    }

    /// The job that may have two pieces at once, if any.
    pub fn job(&self) -> Option<u64> {
        matches!(self.stage, Stage::Together | Stage::Settled(true)).then_some(self.job)
    }

    pub fn is_for(&self, job: u64) -> bool {
        self.job == job
    }

    /// Notes a piece that went well with as many `others` at its side from start
    /// to end. Returns whether it is time to ask if there is memory for two.
    pub fn note(&mut self, others: usize, seconds: f64) -> bool {
        let (wanted, enough) = match self.stage {
            Stage::Alone => (0, ALONE),
            Stage::Together => (1, TOGETHER),
            _ => return false,
        };
        if others != wanted {
            return false;
        }
        self.seconds.push(seconds);
        if self.seconds.len() < enough {
            return false;
        }
        let each = self.seconds.drain(..).sum::<f64>() / enough as f64;
        if self.stage == Stage::Alone {
            self.alone = each;
            self.stage = Stage::Asking;
            return true;
        }
        let faster = 2.0 / each > WORTH / self.alone;
        let (pieces, alone) = (if faster { "two pieces" } else { "one piece" }, self.alone);
        eprintln!("doing {pieces} at once: one takes {alone:.2} s, and two {each:.2} s");
        self.stage = Stage::Settled(faster);
        false
    }

    pub fn answer(&mut self, room: bool) {
        self.stage = if room { Stage::Together } else { Stage::Settled(false) };
    }

    /// A piece failed: maybe there was no memory for both after all.
    pub fn trouble(&mut self) {
        self.stage = Stage::Settled(false);
    }
}

/// Whether another program like this one fits in the machine.
pub fn room_for_another(program: u32) -> bool {
    use sysinfo::{Pid, ProcessesToUpdate, System};
    let Ok(mut system) = System::new() else { return false };
    system.refresh_memory();
    let program = Pid::from_u32(program);
    system.refresh_processes(ProcessesToUpdate::Some(&[program]), true);
    let Some(used) = system.process(program).map(|process| process.memory()) else { return false };
    if system.available_memory() < used + SPARE {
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
        assert!(!pair.note(0, 1.0) && !pair.note(0, 1.0));
        assert_eq!(pair.job(), None);
        assert!(pair.note(0, 1.0));
        assert!(!pair.note(0, 1.0));
        pair.answer(true);
        assert_eq!(pair.job(), Some(1));
        // The one that was alone for a while says nothing.
        pair.note(0, 0.1);
        (0..TOGETHER).for_each(|_| assert!(!pair.note(1, together)));
        pair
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
        assert!(!pair.note(0, 1.0) && pair.job().is_none());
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
