//! A range of numbers that is cut while it is done, because nobody knows before
//! how much a machine does in a second. Each one starts with very little, and
//! then gets what it can do in a few seconds, and less near the end, so that
//! all of them end together.

use std::collections::{HashMap, VecDeque};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::id::Key;

/// Seconds that a piece should take: short, because it is lost if its machine
/// goes away, and longer if the command is slow to start.
const SECONDS: [f64; 2] = [2.0, 30.0];
/// How many times what it takes to start.
const STARTS: f64 = 50.0;
/// The same for the last pieces, which are small, and the least seconds of one:
/// each has to be asked for and told.
const FEWEST_STARTS: f64 = 2.0;
const LEAST: f64 = 0.02;
/// Those of a piece while somebody is with its first ones.
const EARLY: f64 = 0.2;
/// Until a piece of another size is done, nobody knows if a number takes long or
/// the command does. One this many times larger tells, if it does not take too long.
const TRY: u64 = 2;
const TOO_LONG: f64 = 15.0;
/// A piece may be this many times the largest that a machine has done.
const GROWTH: f64 = 64.0;

/// Numbers from one to another, without the last. They are written with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub from: u64,
    pub to: u64,
}

impl Span {
    pub fn count(&self) -> u64 {
        self.to - self.from
    }

    /// Takes the first ones, as many as there are up to `count`.
    pub fn take(&mut self, count: u64) -> Self {
        let middle = self.from + count.min(self.count());
        let first = Self { from: self.from, to: middle };
        self.from = middle;
        first
    }

    /// Splits it in two, or not if it is not longer than that.
    pub fn halves(mut self, count: u64) -> (Self, Option<Self>) {
        let first = self.take(count);
        (first, (self.count() > 0).then_some(self))
    }
}

impl fmt::Display for Span {
    fn fmt(&self, to: &mut fmt::Formatter) -> fmt::Result {
        write!(to, "{}..{}", self.from, self.to - 1)
    }
}

impl std::str::FromStr for Span {
    type Err = crate::Error;

    /// `1..1000`, with both, or `1000`, which are the first thousand from 0.
    fn from_str(text: &str) -> Result<Self> {
        let span = match text.split_once("..") {
            Some((from, to)) => {
                let last = number(to)?;
                Self { from: number(from)?, to: last.checked_add(1).ok_or("that is too far")? }
            }
            None => Self { from: 0, to: number(text)? },
        };
        if span.from >= span.to {
            return Err(format!("there is nothing in {text}").into());
        }
        Ok(span)
    }
}

/// Reads `1000`, `1_000`, `1e12` or `2^40`.
fn number(text: &str) -> Result<u64> {
    let plain = text.trim().replace('_', "");
    let whole = |text: &str| text.parse::<u64>().ok();
    let power = |base: u64, times: &str| base.checked_pow(times.parse().ok()?);
    let read = if let Some((base, times)) = plain.split_once('^') {
        whole(base).and_then(|base| power(base, times))
    } else if let Some((first, times)) = plain.split_once('e') {
        whole(first).and_then(|first| first.checked_mul(power(10, times)?))
    } else {
        whole(&plain)
    };
    read.ok_or_else(|| format!("{text} is not a whole number up to 2^64").into())
}

/// What a machine does in a second, with one piece among those it does at once.
#[derive(Clone, Copy)]
struct Pace {
    speed: f64,
    /// Seconds that a piece takes even if it is empty.
    start: f64,
    /// The smallest and the largest piece it has done, and what the first took.
    least: (u64, f64),
    most: u64,
    /// The seconds of the longest one.
    longest: f64,
}

/// The parts of the range that nobody has yet, and how fast each machine goes.
pub struct Slicer {
    gaps: VecDeque<Span>,
    paces: HashMap<Key, Pace>,
}

impl Slicer {
    /// Those that are `done` have to be in order.
    pub fn new(mut rest: Span, done: &[Span]) -> Self {
        let mut gaps = VecDeque::new();
        for done in done {
            gaps.push_back(rest.take(done.from.saturating_sub(rest.from)));
            rest.take(done.to.saturating_sub(rest.from));
        }
        gaps.push_back(rest);
        gaps.retain(|gap| gap.count() > 0);
        Self { gaps, paces: HashMap::new() }
    }

    /// How many numbers nobody has.
    pub fn rest(&self) -> u64 {
        self.gaps.iter().map(Span::count).sum()
    }

    /// Notes what a machine took to do a piece.
    pub fn note(&mut self, key: Key, count: u64, seconds: f64) {
        let seconds = seconds.max(1e-6);
        let Some(pace) = self.paces.get_mut(&key) else {
            let speed = count as f64 / seconds;
            let pace =
                Pace { speed, start: 0.0, least: (count, seconds), most: count, longest: seconds };
            self.paces.insert(key, pace);
            return;
        };
        let (fewest, least) = pace.least;
        if count > fewest && seconds > least {
            let each = (seconds - least) / (count - fewest) as f64;
            pace.start = (least - each * fewest as f64).max(0.0);
        } else if count <= fewest {
            pace.least = (count, seconds.min(least));
        }
        // What a small piece takes is all start, and says nothing of the speed.
        let working = seconds - pace.start;
        if working > seconds / 4.0 {
            let speed = count as f64 / working;
            let sure = count <= pace.most && pace.start > 0.0;
            pace.speed = if sure { (pace.speed + speed) / 2.0 } else { speed };
        } else if count > pace.most {
            pace.speed = pace.speed.max(count as f64 / seconds);
        }
        pace.most = pace.most.max(count);
        pace.longest = pace.longest.max(seconds);
    }

    /// How many numbers to give to a machine, of the `left` that nobody has. `all` are those that may work in
    /// it, with the pieces that each one does at once, and whether it has any now.
    /// None if those that do would end it all before this one did the least that
    /// is worth it. Others do not count: all of them could wait for each other.
    pub fn count(
        &self,
        key: &Key,
        left: u64,
        all: impl Iterator<Item = (Key, usize, bool)>,
    ) -> Option<u64> {
        let Some(pace) = self.paces.get(key) else { return Some(1) };
        let (mut total, mut others, mut unknown) = (0.0, 0.0, false);
        for (other, pieces, busy) in all {
            let speed = self.paces.get(&other).map_or(0.0, |pace| pace.speed) * pieces as f64;
            total += speed;
            // What took nothing says nothing.
            let known = self.paces.get(&other).is_some_and(|pace| pace.longest > LEAST / 2.0);
            unknown |= busy && !known;
            others += if other == *key || !busy { 0.0 } else { speed };
        }
        let rest = left as f64;
        let (fewest, seconds) = pace.least;
        if fewest == pace.most && seconds < TOO_LONG {
            let more = if seconds < SECONDS[0] { GROWTH as u64 } else { TRY };
            // If there is a lot for all, and not at the end.
            let mine = (rest * pace.speed / total.max(pace.speed)) as u64;
            return Some(fewest.saturating_mul(more).min(mine).max(1).min(left.max(1)));
        }
        let least = (pace.start * FEWEST_STARTS).max(LEAST);
        if others > 0.0 && rest / others < pace.start + least.min(rest / pace.speed) {
            return None;
        }
        let enough = pace.speed * (pace.start * STARTS).clamp(SECONDS[0], SECONDS[1]);
        // Half of what is its part, because nobody knows how the others will go on.
        let part = rest * pace.speed / total.max(pace.speed) / 2.0;
        // Who answers first may be the slowest, and would take most of the range.
        let early = if unknown { pace.speed * EARLY } else { f64::INFINITY };
        let part = part.min(early);
        let count =
            enough.min(early).min(part.max(pace.speed * least)).min(pace.most as f64 * GROWTH);
        Some((count.max(1.0) as u64).min(left.max(1)))
    }

    /// Seconds that a piece of so many should take there, if it is known.
    pub fn seconds(&self, key: &Key, count: u64) -> Option<f64> {
        self.paces.get(key).map(|pace| pace.start + count as f64 / pace.speed)
    }

    /// The numbers that a machine does in this time, if it is known.
    pub fn within(&self, key: &Key, seconds: f64) -> Option<u64> {
        let pace = self.paces.get(key)?;
        Some(((pace.speed * (seconds - pace.start).max(0.0)) as u64).max(1))
    }

    /// Takes as many as that, or those up to the next that is done. None if there are none.
    pub fn take(&mut self, count: u64) -> Option<Span> {
        let first = self.gaps.front_mut()?;
        let taken = first.take(count);
        if first.count() == 0 {
            self.gaps.pop_front();
        }
        Some(taken)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::Id;

    const FAST: Key = Id([1; 32]);
    const SLOW: Key = Id([2; 32]);

    #[test]
    fn what_is_done_of_a_range_is_not_given() {
        let span = |from, to| Span { from, to };
        let mut slicer = Slicer::new(span(0, 100), &[span(0, 10), span(10, 20), span(50, 60)]);
        assert_eq!(slicer.rest(), 70);
        assert_eq!(slicer.take(25), Some(span(20, 45)));
        assert_eq!(slicer.take(25), Some(span(45, 50)));
        assert_eq!(slicer.take(u64::MAX), Some(span(60, 100)));
        assert_eq!((slicer.take(1), slicer.rest()), (None, 0));
        assert_eq!(Slicer::new(span(5, 9), &[span(5, 9)]).rest(), 0);
    }

    #[test]
    fn nobody_takes_much_until_the_others_are_known() {
        let mut slicer = Slicer::new(Span { from: 0, to: 1 << 30 }, &[]);
        for count in [1, 64, 4096, 1 << 18] {
            slicer.note(SLOW, count, count as f64 / 1e8);
        }
        let count = |slicer: &Slicer, busy| {
            let all = [(SLOW, 1, true), (FAST, 1, busy)];
            slicer.count(&SLOW, 1 << 30, all.into_iter()).unwrap()
        };
        assert!(count(&slicer, true) <= 20_000_000);
        // One that does nothing may never do.
        assert_eq!(count(&slicer, false), 1 << 24);
    }

    #[test]
    fn reads_the_ways_to_write_a_range() {
        let read = |text: &str| text.parse::<Span>().map(|span| (span.from, span.to));
        assert_eq!(read("1..100").unwrap(), (1, 101));
        assert_eq!(read("1e12").unwrap(), (0, 1_000_000_000_000));
        assert_eq!(read("2^40..2^41").unwrap(), (1 << 40, (1 << 41) + 1));
        assert_eq!(read("1_000").unwrap(), (0, 1000));
        for wrong in ["9..1", "0", "a..b", "1.5e3", "1e20", "0..18446744073709551615", "-1..5"] {
            assert!(read(wrong).is_err(), "{wrong}");
        }
        assert_eq!("7..9".parse::<Span>().unwrap().to_string(), "7..9");
    }

    /// Two machines do a range, each with its speed and what it takes to start.
    /// Returns the seconds, those that each one worked, and the pieces.
    fn race(count: u64, machines: [(Key, f64, f64); 2]) -> (f64, [f64; 2], usize) {
        let mut slicer = Slicer::new(Span { from: 0, to: count }, &[]);
        let (mut clock, mut worked, mut pieces) = ([0.0f64; 2], [0.0f64; 2], 0);
        let mut hand: [Option<(u64, f64)>; 2] = [None; 2];
        let mut done = 0;
        loop {
            let at = if clock[0] <= clock[1] { 0 } else { 1 };
            let (key, speed, start) = machines[at];
            if let Some((count, seconds)) = hand[at].take() {
                slicer.note(key, count, seconds);
                done += count;
            }
            let busy = |other: usize| hand[other].is_some();
            let all = machines.iter().enumerate().map(|(other, one)| (one.0, 1, busy(other)));
            let given = slicer.count(&key, slicer.rest(), all).filter(|_| slicer.rest() > 0);
            let Some(given) = given else {
                if clock[1 - at].is_infinite() {
                    assert_eq!(done, count);
                    let end = worked[0].max(worked[1]);
                    return (end, worked, pieces);
                }
                clock[at] = f64::INFINITY;
                continue;
            };
            let given = slicer.take(given).map_or(0, |span| span.count());
            let seconds = start + given as f64 / speed;
            (hand[at], pieces) = (Some((given, seconds)), pieces + 1);
            clock[at] += seconds;
            worked[at] += seconds;
        }
    }

    #[test]
    fn machines_that_differ_a_hundred_times_end_together() {
        for (starts, most) in [([0.001, 0.001], 1.01), ([0.05, 0.05], 1.06), ([0.3, 0.02], 1.15)] {
            let machines = [(FAST, 1e9, starts[0]), (SLOW, 1e7, starts[1])];
            let (end, worked, pieces) = race(30_000_000_000, machines);
            let ideal = 30_000_000_000.0 / 1.01e9;
            assert!(end < ideal * most, "{starts:?}: {end} s in place of {ideal}");
            assert!(pieces < 200, "{pieces}");
            assert!((worked[0] - worked[1]).abs() < 1.5, "{worked:?}");
        }
    }

    #[test]
    fn a_command_that_is_slow_to_start_is_not_a_number_that_takes_long() {
        let machines = [(FAST, 300.0, 3.0), (SLOW, 1000.0, 0.5)];
        let (end, _, pieces) = race(100_000, machines);
        assert!(end < 100_000.0 / 1300.0 * 1.25, "{end}");
        assert!(pieces < 40, "{pieces}");
    }

    #[test]
    fn two_that_are_slow_to_start_do_not_wait_for_each_other() {
        let mut slicer = Slicer::new(Span { from: 0, to: 1000 }, &[]);
        for key in [FAST, SLOW] {
            slicer.note(key, 1, 0.5);
            slicer.note(key, 100_000, 1.5);
        }
        let count =
            |busy| slicer.count(&FAST, 1000, [(FAST, 1, false), (SLOW, 1, busy)].into_iter());
        assert_eq!(count(true), None);
        assert_eq!(count(false), Some(1000));
    }

    #[test]
    fn one_number_may_take_long() {
        let (end, _, pieces) = race(40, [(FAST, 0.5, 0.0), (SLOW, 0.25, 0.0)]);
        assert!(end < 40.0 / 0.75 + 5.0, "{end}");
        assert!(pieces >= 35, "{pieces}");
    }

    #[test]
    fn a_span_is_split_without_losing_a_number() {
        let span = Span { from: 5, to: 15 };
        assert_eq!(span.halves(4), (Span { from: 5, to: 9 }, Some(Span { from: 9, to: 15 })));
        assert_eq!(span.halves(10), (span, None));
        assert_eq!(span.halves(99), (span, None));
    }
}
