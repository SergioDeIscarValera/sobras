//! Decides who does what. It knows nothing of networks or clocks: it is told
//! what happened and when, so that every way of failing can be tested.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use crate::check::{Answer, agreed, judge, may};
use crate::id::{Hash, Key};
use crate::items::{Items, WORDS, words};
use crate::need::Need;
use crate::plan::{self, Hand, Move};
use crate::programs::BLENDER;
use crate::protocol::{
    Finished, Job, Left, Machine, Outcome, Part, Piece, PieceId, Printed, Program, Said,
};
use crate::span::{Slicer, Span};
use crate::store::Named;
use crate::trail::{Known, Trail, unread};

/// After this long without a word a machine is gone, and so is whoever waited for a job
/// and hung up.
pub const GONE: Duration = Duration::from_secs(10);
/// The most that the pieces of one message say, in bytes. Only one may be longer.
const MOST_TOLD: usize = 1 << 20;
/// Bytes a second of a network so slow that a machine is waited for longer.
const LEAST_RATE: usize = 1 << 20;
/// A job is kept for this long if whoever waits for it is not heard: it may be hours of
/// work, and the network may come back.
pub const AWAY: Duration = Duration::from_secs(300);
/// What one in a team has besides: if it goes, all of them begin again, and a model that takes a
/// minute to open is worth more than these seconds.
const TOGETHER: Duration = Duration::from_secs(30);
/// How long a machine that ran out of memory waits to open a program again. The next time it
/// waits twice as long.
const REST: Duration = Duration::from_secs(60);
/// When its connection breaks, it has only this long to call again.
const RETURN: Duration = Duration::from_secs(3);
/// How much sooner another has to end a piece to take it from who holds it.
const SOONER: f64 = 1.2;
/// A piece that takes down this many machines is not given to one more.
const MOST_LOSSES: u8 = 5;
/// While a result travels, others wait for its message, and so does the question
/// for more work: a machine may need what comes next this many trips before.
const TRIPS: f64 = 3.0;
/// Hiding the distance is not worth less than this part of the time of a piece.
const WORTH: f64 = 0.005;
/// Pieces that a machine may have waiting.
const MOST_WAITING: f64 = 1000.0;
/// After a failure for being too many, this many turns go well before one more is tried.
const MOST_CARE: usize = 4;
/// Seconds that it should take to do a piece of a range again. If the machine
/// that has to is slow, it is given a smaller one.
const AGAIN: f64 = 5.0;
/// As many results as fit well in one message.
const BATCH: usize = 1000;
/// What pieces gave before they ended, and waits for somebody to take it.
const MOST_PARTS: usize = 100_000;
/// How much longer a piece takes each time that the pieces at once are twice as many,
/// until it is measured. Graphics cards gave from 1.2 to 1.5 with a language model.
const SLOWER: f64 = 1.4;

/// What a byte of a conversation costs to read, where a word to write is 1. A model of 1.7B
/// read 300 words a second on an integrated card and wrote 11, of some 5 bytes each.
const READING: f64 = 1.0 / 140.0;

/// A machine that takes this many times what it did is slowed down by something.
const SLOWED: f64 = 1.5;

/// Seconds to start a long piece in another machine, until it is seen.
const START: f64 = 10.0;

/// Seconds to open the command of an open job in a machine, until one is measured.
const OPENING: f64 = 5.0;

/// An open job that nobody attends gets a machine of another one after this many times
/// what it takes to open it. One of them goes in opening the other, so with two that are
/// asked without a pause three parts of four are work.
const TURN: f64 = 4.0;

/// Seconds that a piece of size 1 takes in a machine, by how many it does at once:
/// one, two or three, from four to seven, and so on.
#[derive(Default)]
struct Paces {
    known: [Option<f64>; 12],
    /// When the first piece that counts ended. The others that had begun by then waited, like
    /// it, for what a program does only once, as to make ready what runs in the card.
    first: Option<Instant>,
    /// Whether one that began later has ended, and when and how long the last one took.
    sure: bool,
    last: Option<(Instant, Duration)>,
}

/// What was measured this long ago may be no longer true, if it is also this many times what
/// a piece takes: to try again what is slow must cost little.
const OLD: Duration = Duration::from_secs(60);
const OLD_TIMES: u32 = 50;

impl Paces {
    fn place(&self, at_once: usize) -> usize {
        (at_once.max(1).ilog2() as usize).min(self.known.len() - 1)
    }

    fn note(&mut self, at_once: usize, seconds: f64) {
        let place = self.place(at_once);
        let pace = self.known[place].get_or_insert(seconds);
        *pace += (seconds - *pace) / 4.0;
    }

    /// Notes a piece that has just ended and took this. What was known before the first ones
    /// that count, or is old, is forgotten.
    fn end(&mut self, at_once: usize, each: f64, took: Duration, now: Instant) {
        let began = now.checked_sub(took).unwrap_or(now);
        let later = self.first.is_some_and(|first| began >= first);
        if self.first.is_none() || later && !self.sure || self.sure && self.doubts(now) {
            self.known = Default::default();
        }
        self.first.get_or_insert(now);
        self.sure |= later;
        self.last = Some((now, took));
        self.note(at_once, each);
    }

    /// Whether the machine deserves another try before it is taken for slow.
    fn doubts(&self, now: Instant) -> bool {
        let old = |(last, took): (Instant, Duration)| now - last > OLD.max(took * OLD_TIMES);
        !self.sure || self.last.is_some_and(old)
    }

    /// What it should take with so many. If it never had them, from the nearest known.
    fn with(&self, at_once: usize) -> f64 {
        let place = self.place(at_once);
        let known = self.known.iter().enumerate().filter_map(|(at, pace)| Some((at, (*pace)?)));
        let nearest = known.min_by_key(|(at, _)| at.abs_diff(place));
        let each = self.slower().unwrap_or(SLOWER);
        nearest.map_or(f64::INFINITY, |(at, pace)| pace * each.powi(place as i32 - at as i32))
    }

    /// How much longer a piece takes here each time that they are twice as many, once it was
    /// measured with few and with more: the same if they fit, and twice if they go in a line.
    fn slower(&self) -> Option<f64> {
        let known = || self.known.iter().enumerate().filter_map(|(at, pace)| Some((at, (*pace)?)));
        let ((few, least), (many, most)) = (known().next()?, known().next_back()?);
        let each = (most / least).powf(1.0 / (many.checked_sub(few).filter(|it| *it > 0)? as f64));
        Some(each.clamp(1.0, 2.0))
    }
}

struct Seat {
    machine: Machine,
    /// Whether it takes no more for now.
    paused: bool,
    /// When it will be given up for lost.
    until: Instant,
    holding: HashMap<PieceId, Held>,
    /// How many it has been given.
    given: u64,
    /// The job of which it does two pieces at once.
    paired: Option<u64>,
    /// Memory that it has for pieces.
    room: u64,
    /// Pieces it has just ended, and may still name until it knows we know.
    ended: HashSet<PieceId>,
    /// What it was doing when it was given up for lost, if it still does it.
    before: Vec<(PieceId, Held)>,
    /// The open jobs whose command it has, with or without pieces.
    opened: Vec<u64>,
    /// What slows it down, as it says.
    slow: Vec<String>,
}

/// A piece in the hands of a machine, which starts them in the order it got them.
struct Held {
    order: u64,
    /// None once its command ended.
    threads: usize,
    /// Whether they are the same for all those of its job.
    shared: bool,
    /// When it was given, if it had to open the command of an open job.
    opens: Option<Instant>,
    /// When it was given, or when it left the last checkpoint that says something, and the
    /// part that was done by then.
    last: (Instant, f64),
    /// The part that was done when it was given, and when that was.
    first: (Instant, f64),
    /// How many of its job the machine had then, with this one.
    among: usize,
}

impl Seat {
    /// The threads that its pieces need. More than it has, if some wait.
    fn load(&self) -> usize {
        let each = self.holding.iter().map(|(id, held)| (id.job, held.shared, held.threads));
        once(each).sum()
    }

    /// Whether the command of an open job is there, and nothing else is being opened that
    /// could close it.
    fn has_open(&self, job: u64) -> bool {
        let others = self.holding.iter().filter(|(id, _)| id.job != job);
        self.opened.contains(&job) && others.into_iter().all(|(_, held)| held.opens.is_none())
    }

    /// The pieces of these that have not ended, waiting or not.
    fn active(&self, job: u64) -> usize {
        self.holding.iter().filter(|(id, held)| id.job == job && held.threads > 0).count()
    }
}

/// Small, because a job may have a million pieces.
#[derive(Clone, Default)]
struct Progress {
    tries: u32,
    losses: u8,
    queued: bool,
    finished: bool,
    /// Whether another machine has to do it too.
    twice: bool,
    /// Its place in the list of hosts.
    last_host: Option<u32>,
}

struct Saved {
    left: Left,
    /// Whether somebody went on from it already, and whether whoever waits for the job
    /// was told.
    used: bool,
    told: bool,
}

struct Work {
    job: Job,
    queue: VecDeque<usize>,
    pieces: Vec<Progress>,
    /// If it is a range: what each piece does, how many were cut again and so
    /// are nothing now, and what is left to cut.
    spans: Vec<Span>,
    void: usize,
    slicer: Option<Slicer>,
    /// What whoever waits for the job has not seen yet.
    finished: VecDeque<Finished>,
    /// How many it has seen before those, and the files they made.
    seen: usize,
    made: Vec<Hash>,
    hosts: Vec<String>,
    /// Seconds that a piece of size 1 takes in each machine, lately.
    pace: HashMap<Key, f64>,
    /// The same by how many it does at once, if its command does several.
    paces: HashMap<Key, Paces>,
    /// The size of a piece, lately.
    size: f64,
    /// The least seconds that its command took to open, if it is an open job.
    opening: Option<f64>,
    /// Since when it has pieces in the queue and nobody takes one.
    ignored: Option<Instant>,
    /// What its pieces were seen to use in each machine, and the most memory in any.
    needs: HashMap<Key, Need>,
    memory: u64,
    /// The most pieces at once for the machines where more went wrong, and how
    /// many went well since then.
    most: HashMap<Key, (usize, usize)>,
    /// What the pieces that came later are about, until they are done.
    added: HashMap<usize, String>,
    /// What those share with others, and what each machine has read of it.
    trails: HashMap<usize, Trail>,
    known: HashMap<Key, Known>,
    /// Pieces that failed with others at their side, and what `most` was there.
    /// If they fail again it was not for the company.
    doubts: HashMap<usize, (Key, Option<usize>)>,
    /// The machines where each piece failed.
    failed_on: HashMap<usize, HashSet<Key>>,
    /// What each machine gave for the pieces that wait for another to do them too.
    answers: HashMap<usize, Vec<Answer>>,
    /// What each machine did, and how much of it is for another to do too.
    shares: HashMap<Key, (u64, u64)>,
    /// The last that each piece left to go on from there, until it is done.
    saved: HashMap<usize, Saved>,
    /// Seconds that a whole piece takes in each machine, by what its checkpoints say, and
    /// those that it takes to start.
    wholes: HashMap<Key, f64>,
    start: Option<f64>,
    /// The least of those seconds in each machine, and whether it takes many more now.
    best: HashMap<Key, (f64, bool)>,
    /// What nobody was told yet of the machines, and all that was.
    notes: Vec<String>,
    noted: HashSet<String>,
    /// Pieces that moved: the machines that had them, and for how many seconds.
    moved: HashMap<usize, Vec<(String, f64)>>,
    /// The machine that each of these is for, and since when.
    meant: HashMap<usize, (Key, Instant)>,
    /// Machines that cannot do this job, and why.
    unable: HashMap<Key, String>,
    /// Those of them that may try again, when, and how long they wait each time.
    resting: HashMap<Key, (Option<Instant>, Duration)>,
    /// What its pieces say, if they are followed and nobody was told yet.
    lines: BTreeMap<usize, Said>,
    /// What they have given before they end, that nobody was told yet.
    parts: Vec<Part>,
    /// When it will be given up, if nobody asks for it before.
    until: Instant,
}

/// The files that a piece left in the store.
fn made(outcome: &Outcome) -> impl Iterator<Item = Hash> {
    let (files, printed) = match outcome {
        Outcome::Ended { output, errors, files, .. } => (&files[..], Some([output, errors])),
        _ => (&[][..], None),
    };
    let printed = printed.into_iter().flatten().filter_map(|printed| match printed {
        Printed::Stored(blob) => Some(blob.hash),
        Printed::Text(_) => None,
    });
    files.iter().map(|file| file.blob.hash).chain(printed)
}

impl Work {
    /// The threads that a piece takes in a machine.
    fn threads_in(&self, number: u64, key: &Key, seat: &Seat) -> usize {
        let all = seat.machine.threads;
        if let Some(threads) = self.job.threads {
            return threads.clamp(1, all);
        }
        if self.job.lanes > 0 {
            return all;
        }
        if seat.paired == Some(number) {
            return (all / 2).max(1);
        }
        let need = self.needs.get(key).filter(|_| self.job.measured);
        need.map_or(all, |need| need.threads(all))
    }

    /// The pieces that a machine can do at once.
    fn at_once(&self, number: u64, key: &Key, seat: &Seat) -> usize {
        if self.job.lanes > 0 {
            return self.job.lanes;
        }
        let threads = seat.machine.threads / self.threads_in(number, key, seat);
        let memory = seat.room.checked_div(self.memory).unwrap_or(u64::MAX) as usize;
        let most = self.most.get(key).map_or(usize::MAX, |(most, _)| *most);
        threads.min(memory).min(most).max(1)
    }

    /// The command of a piece, and what it is about.
    fn words(&self, index: usize) -> (Vec<String>, String) {
        let command = self.job.command.iter();
        let Some(span) = self.spans.get(index) else {
            let added = self.added.get(&index);
            let item = added.map_or_else(|| self.job.items.get(index), String::as_str);
            // Whoever sent it checked that they can be cut.
            let fill = |word: &String| match word.as_str() {
                WORDS => words(item).unwrap_or_default(),
                _ => vec![word.replace("{}", item)],
            };
            return (command.flat_map(fill).collect(), item.into());
        };
        let (from, to) = (span.from.to_string(), (span.to - 1).to_string());
        let fill = |word: &String| word.replace("{from}", &from).replace("{to}", &to);
        (command.map(fill).collect(), span.to_string())
    }

    /// Whether there is something to give.
    fn is_open(&self) -> bool {
        !self.queue.is_empty() || self.rest() > 0
    }

    /// Whether a piece of an open job is one of those it came with. There is one for each
    /// machine, so that all of them open its command before anybody waits.
    fn is_first(&self, index: usize) -> bool {
        self.job.open && index < self.job.items.len()
    }

    /// The pieces that wait and any machine may take.
    fn asked(&self) -> usize {
        self.queue.iter().filter(|index| !self.is_first(**index)).count()
    }

    fn opening(&self) -> f64 {
        self.opening.unwrap_or(OPENING)
    }

    /// Numbers of the range that are in no piece yet.
    fn rest(&self) -> u64 {
        self.slicer.as_ref().map_or(0, |slicer| slicer.rest())
    }

    /// The pieces it will have, or one more than now if nobody knows.
    fn total(&self) -> usize {
        self.pieces.len() - self.void + usize::from(self.rest() > 0 || self.job.open)
    }

    /// The part of a piece that is not done.
    fn left(&self, index: usize) -> f64 {
        self.saved.get(&index).map_or(1.0, |saved| 1.0 - saved.left.at)
    }

    /// Whether it has to be given as it was, and not cut.
    fn is_whole(&self, index: usize) -> bool {
        self.pieces[index].tries > 0
            || self.doubts.contains_key(&index)
            || self.saved.contains_key(&index)
            || self.answers.contains_key(&index)
    }

    /// Whether what a machine is given now is for another to do too, so that it
    /// is a part of all that each one does. If it is, how many numbers at most.
    fn is_for_two(&mut self, key: &Key, count: u64, others: &[Key]) -> Option<u64> {
        if self.job.check <= 0.0 {
            return None;
        }
        let (all, twice) = self.shares.entry(*key).or_default();
        let due = *twice as f64 + count as f64 / 2.0 <= self.job.check * (*all + count) as f64;
        let within = |other| self.slicer.as_ref()?.within(other, AGAIN);
        let most = others.iter().filter_map(within).max().unwrap_or(count).min(count);
        let count = if due { most } else { count };
        *all += count;
        *twice += if due { count } else { 0 };
        due.then_some(count)
    }

    /// Whether a machine is the one to do again a piece that another did. One
    /// that is much slower than others leaves it to them, or all of them would
    /// wait for it at the end.
    fn may_check(&self, index: usize, key: &Key, able: &[Key]) -> bool {
        let Some(answers) = self.answers.get(&index) else { return true };
        let seconds = |key: &Key| {
            let span = self.spans.get(index)?;
            self.slicer.as_ref()?.seconds(key, span.count())
        };
        let mine = seconds(key).unwrap_or(0.0);
        let faster = |other: &Key| {
            may(answers, other, able) && seconds(other).is_some_and(|other| other * 2.0 < mine)
        };
        may(answers, key, able) && !able.iter().any(faster)
    }

    /// Ends a piece with what several machines gave for it.
    fn conclude(&mut self, index: usize) {
        let Some(answers) = self.answers.remove(&index) else { return };
        let verdict = judge(answers);
        for key in verdict.wrong {
            self.unable.insert(key, "it gave a wrong result".into());
        }
        self.ran_on(index, &verdict.host);
        self.finish(index, verdict.result);
        if let Some(finished) = self.finished.back_mut() {
            finished.checked = Some(verdict.checked);
        }
    }

    /// Makes a piece of a range, which nobody has yet.
    fn add(&mut self, span: Span, like: Progress) -> usize {
        self.spans.push(span);
        self.pieces.push(Progress { queued: false, ..like });
        self.pieces.len() - 1
    }

    /// Takes a piece from the queue to give no more than `count` numbers of it.
    /// The rest waits for another. Both are new, because a machine given up for
    /// lost may still come back with the whole.
    fn shorten(&mut self, position: usize, count: u64) -> Option<usize> {
        let index = self.take(position)?;
        let (first, Some(rest)) = self.spans[index].halves(count) else { return Some(index) };
        let like = self.pieces[index].clone();
        self.pieces[index].finished = true;
        self.void += 1;
        let first = self.add(first, like.clone());
        let rest = self.add(rest, like);
        self.enqueue(rest, true);
        Some(first)
    }

    fn ran_on(&mut self, index: usize, host: &str) {
        let place = self.hosts.iter().position(|known| known == host).unwrap_or_else(|| {
            self.hosts.push(host.into());
            self.hosts.len() - 1
        });
        self.pieces[index].last_host = Some(place as u32);
    }

    /// Puts a piece back, first in line if somebody already waited for it.
    fn enqueue(&mut self, index: usize, first: bool) {
        let piece = &mut self.pieces[index];
        if piece.queued || piece.finished {
            return;
        }
        piece.queued = true;
        if first { self.queue.push_front(index) } else { self.queue.push_back(index) }
    }

    fn take(&mut self, position: usize) -> Option<usize> {
        let index = self.queue.remove(position)?;
        self.pieces[index].queued = false;
        Some(index)
    }

    fn unqueue(&mut self, index: usize) {
        if self.pieces[index].queued {
            let position = self.queue.iter().position(|&queued| queued == index);
            position.and_then(|position| self.take(position));
        }
    }

    fn finish(&mut self, index: usize, result: Result<Outcome, String>) {
        self.unqueue(index);
        let piece = &mut self.pieces[index];
        piece.finished = true;
        let host = piece.last_host.map(|place| self.hosts[place as usize].clone());
        let span = self.spans.get(index).copied();
        let tries = piece.tries;
        let moved = self.moved.remove(&index).unwrap_or_default();
        let checked = None;
        self.finished.push_back(Finished { index, span, host, tries, result, checked, moved });
        self.failed_on.remove(&index);
        self.added.remove(&index);
        self.saved.remove(&index);
        self.trails.remove(&index);
    }

    fn lose(&mut self, index: usize) {
        let piece = &mut self.pieces[index];
        piece.losses += 1;
        if piece.losses < MOST_LOSSES {
            self.enqueue(index, true);
        } else if self.answers.contains_key(&index) {
            self.conclude(index);
        } else {
            self.finish(index, Err(format!("{MOST_LOSSES} machines went away while they did it")));
        }
    }
}

struct Absent {
    machine: Machine,
    since: Instant,
    /// What it was doing.
    held: Vec<(PieceId, Held)>,
}

#[derive(Default)]
pub struct Board {
    seats: HashMap<Key, Seat>,
    /// The machines that went silent. The network may come back, and what they have done
    /// until then is still good.
    absent: HashMap<Key, Absent>,
    /// Those of them that may still come back in time to do what nobody else can.
    lately: Vec<Key>,
    jobs: BTreeMap<u64, Work>,
    last_job: u64,
}

impl Board {
    /// Numbers its jobs from here on. A result that was on its way when the
    /// coordinator restarted must not pass for one of a new job.
    pub fn starting_at(last_job: u64) -> Self {
        Self { last_job, ..Self::default() }
    }

    pub fn join(&mut self, key: Key, machine: Machine, now: Instant) {
        if self.seats.get(&key).is_some_and(|seat| seat.machine.run != machine.run) {
            self.leave(key);
        }
        let before = self.absent.remove(&key).filter(|absent| absent.machine.run == machine.run);
        self.seats.entry(key).and_modify(|seat| seat.until = now + GONE).or_insert_with(|| Seat {
            before: before.map(|absent| absent.held).unwrap_or_default(),
            machine,
            until: now + GONE,
            holding: HashMap::new(),
            given: 0,
            paired: None,
            paused: false,
            room: u64::MAX,
            ended: HashSet::new(),
            opened: Vec::new(),
            slow: Vec::new(),
        });
    }

    /// Its connection broke: it was switched off, or the network blinked.
    pub fn hung_up(&mut self, key: Key, now: Instant) {
        if let Some(seat) = self.seats.get_mut(&key) {
            seat.until = seat.until.min(now + RETURN);
        }
    }

    /// Takes a machine off, and puts what it was doing back in the queue.
    pub fn leave(&mut self, key: Key) {
        self.take_off(key);
        self.absent.remove(&key);
    }

    /// The same, and returns it with what it was doing.
    fn take_off(&mut self, key: Key) -> Option<(Machine, Vec<(PieceId, Held)>)> {
        let seat = self.seats.remove(&key)?;
        let mut held: Vec<_> = seat.holding.into_iter().collect();
        held.sort_unstable_by_key(|(_, held)| held.order);
        let mut load = 0;
        let fits = |(_, held): &&(PieceId, Held)| {
            load += held.threads;
            load <= seat.machine.threads
        };
        let started = held.iter().take_while(fits).count();
        // Backwards, because each one goes to the front of the queue.
        for (position, (id, _)) in held.iter().enumerate().rev() {
            match self.jobs.get_mut(&id.job) {
                Some(work) if work.pieces[id.index].finished => {}
                Some(work) if position < started => work.lose(id.index),
                // It was waiting: whatever took the machine down, it was not this.
                Some(work) => work.enqueue(id.index, true),
                None => {}
            }
        }
        held.truncate(started);
        let bound = self.binds(&key);
        for job in held.iter().map(|(id, _)| id.job).chain(bound).collect::<Vec<_>>() {
            if self.jobs.get(&job).is_some_and(|work| !work.job.team.is_empty()) {
                self.disband(job, &format!("{} went away", seat.machine.host));
            }
        }
        Some((seat.machine, held))
    }

    /// Gives back to a machine that was lost a piece that it never stopped doing.
    fn resume(&mut self, key: Key, id: PieceId, held: Held) {
        let Some(work) = self.jobs.get_mut(&id.job) else { return };
        // Somebody else did it, or it was cut in smaller ones.
        if work.pieces[id.index].finished {
            return;
        }
        work.unqueue(id.index);
        // Whoever took it began later, and is told to stop.
        for seat in self.seats.values_mut() {
            seat.holding.remove(&id);
        }
        let Some(seat) = self.seats.get_mut(&key) else { return };
        work.pieces[id.index].losses = work.pieces[id.index].losses.saturating_sub(1);
        work.ran_on(id.index, &seat.machine.host);
        seat.holding.insert(id, Held { order: seat.given, ..held });
        seat.given += 1;
    }

    pub fn submit(&mut self, mut job: Job, now: Instant) -> u64 {
        self.last_job += 1;
        let saved = std::mem::take(&mut job.saved).into_iter();
        let saved = saved.map(|(index, left)| (index, Saved { left, used: false, told: true }));
        // A range has pieces once they are cut.
        let count = if job.split.is_some() { 0 } else { job.items.len() };
        let work = Work {
            queue: (0..count).collect(),
            pieces: vec![Progress { queued: true, ..Default::default() }; count],
            spans: Vec::new(),
            void: 0,
            slicer: job.split.map(|split| Slicer::new(split, &job.done)),
            finished: VecDeque::new(),
            seen: 0,
            made: Vec::new(),
            hosts: Vec::new(),
            pace: HashMap::new(),
            paces: HashMap::new(),
            size: 1.0,
            opening: None,
            ignored: None,
            needs: HashMap::new(),
            memory: 0,
            most: HashMap::new(),
            added: HashMap::new(),
            trails: HashMap::new(),
            known: HashMap::new(),
            doubts: HashMap::new(),
            failed_on: HashMap::new(),
            answers: HashMap::new(),
            shares: HashMap::new(),
            saved: saved.collect(),
            wholes: HashMap::new(),
            start: None,
            best: HashMap::new(),
            notes: Vec::new(),
            noted: HashSet::new(),
            moved: HashMap::new(),
            meant: HashMap::new(),
            unable: HashMap::new(),
            resting: HashMap::new(),
            lines: BTreeMap::new(),
            parts: Vec::new(),
            until: now + AWAY,
            job,
        };
        self.jobs.insert(self.last_job, work);
        self.last_job
    }

    /// The machines of a job that is for a team, if these are of it.
    pub fn team(&self, job: u64, some: &[Key]) -> Option<Vec<Key>> {
        let team = &self.jobs.get(&job)?.job.team;
        some.iter().all(|key| team.contains(key)).then(|| team.clone())
    }

    /// Ends a job that is for a team: without one of them the others can do nothing.
    fn disband(&mut self, job: u64, reason: &str) {
        let Some(work) = self.jobs.get_mut(&job) else { return };
        for index in 0..work.pieces.len() {
            if !work.pieces[index].finished {
                work.finish(index, Err(reason.into()));
            }
        }
        // If it was open there is nobody to take more.
        work.job.open = false;
        for seat in self.seats.values_mut() {
            seat.holding.retain(|id, _| id.job != job);
        }
    }

    /// Whether a job that is open has this machine in its team. It does nothing else then:
    /// another command would take the memory that it lends.
    fn binds(&self, key: &Key) -> Option<u64> {
        let mut jobs = self.jobs.iter();
        jobs.find(|(_, work)| work.job.open && work.job.team.contains(key)).map(|(job, _)| *job)
    }

    /// Whether others of a team wait for this machine.
    fn teams(&self, key: &Key) -> bool {
        let held = self.seats.get(key).into_iter().flat_map(|seat| seat.holding.keys());
        let mut jobs = held.filter_map(|id| self.jobs.get(&id.job));
        jobs.any(|work| !work.job.team.is_empty()) || self.binds(key).is_some()
    }

    pub fn inputs(&self, job: u64) -> Option<&Vec<Named>> {
        self.jobs.get(&job).map(|work| &work.job.inputs)
    }

    /// More items for a job that is open, after the first `from`: those that it has
    /// already were said twice. Returns false if there is no such job.
    pub fn add(&mut self, job: u64, from: usize, items: &Items, trails: Vec<Trail>) -> bool {
        let Some(work) = self.jobs.get_mut(&job).filter(|work| work.job.open) else { return false };
        let known = work.pieces.len().saturating_sub(from);
        let mut trails = trails.into_iter().skip(known);
        for item in known..items.len() {
            let index = work.pieces.len();
            work.trails.extend(trails.next().map(|trail| (index, trail)));
            work.pieces.push(Progress::default());
            work.added.insert(index, items.get(item).into());
            work.enqueue(index, false);
            work.ignored.get_or_insert_with(Instant::now);
        }
        self.give_up_impossible();
        true
    }

    /// Ends pieces of an open job that nobody waits for. Who has them is told to leave them.
    pub fn forget(&mut self, job: u64, pieces: &[usize]) {
        let Some(work) = self.jobs.get_mut(&job).filter(|work| work.job.open) else { return };
        for &index in pieces {
            if work.pieces.get(index).is_some_and(|piece| !piece.finished) {
                work.finish(index, Err("nobody waits for it".into()));
                for seat in self.seats.values_mut() {
                    seat.holding.remove(&PieceId { job, index });
                }
            }
        }
    }

    pub fn has(&self, job: u64) -> bool {
        self.jobs.contains_key(&job)
    }

    pub fn cancel(&mut self, job: u64) {
        self.jobs.remove(&job);
        for seat in self.seats.values_mut() {
            seat.holding.retain(|id, _| id.job != job);
        }
    }

    /// Notes what a machine says it holds, or returns false if it has to join.
    pub fn hear(&mut self, key: Key, holding: &[PieceId], now: Instant) -> bool {
        let Some(seat) = self.seats.get_mut(&key) else { return false };
        seat.until = now + GONE;
        let holding: HashSet<&PieceId> = holding.iter().collect();
        for (id, held) in std::mem::take(&mut seat.before) {
            if holding.contains(&id) {
                self.resume(key, id, held);
            }
        }
        let Some(seat) = self.seats.get_mut(&key) else { return false };
        seat.ended.retain(|id| holding.contains(id));
        // It was given these and does not have them: the answer never arrived.
        let missing: Vec<PieceId> =
            seat.holding.keys().filter(|id| !holding.contains(id)).copied().collect();
        for id in missing {
            seat.holding.remove(&id);
            // It did nothing wrong, so this is not one of its losses.
            if let Some(work) = self.jobs.get_mut(&id.job) {
                work.enqueue(id.index, true);
            }
        }
        true
    }

    /// Notes the open jobs whose command a machine has.
    pub fn keeps(&mut self, key: Key, jobs: &[u64]) {
        let Some(seat) = self.seats.get_mut(&key) else { return };
        seat.opened = jobs.to_vec();
        let host = seat.machine.host.clone();
        // The others of a team wait for a command that ended.
        if let Some(job) = self.binds(&key).filter(|job| !jobs.contains(job))
            && let Some(work) = self.jobs.get(&job)
            && let Some(place) = work.job.team.iter().position(|one| *one == key)
            && work.pieces[place].finished
        {
            self.disband(job, &format!("what {host} had open for the team ended"));
        }
    }

    /// Notes whether a machine takes more work.
    pub fn pause(&mut self, key: Key, paused: bool) {
        if let Some(seat) = self.seats.get_mut(&key) {
            seat.paused = paused;
        }
    }

    /// Notes the job of which a machine does two pieces at once, and the memory it has.
    pub fn tune(&mut self, key: Key, paired: Option<u64>, room: u64) {
        let Some(seat) = self.seats.get_mut(&key) else { return };
        seat.room = room;
        if seat.paired == paired {
            return;
        }
        let before = std::mem::replace(&mut seat.paired, paired);
        // Each piece takes about twice as long, until its own time says better.
        for (number, slower) in [(before, 0.5), (paired, 2.0)] {
            let Some(number) = number else { continue };
            if let Some(work) = self.jobs.get_mut(&number) {
                work.pace.entry(key).and_modify(|pace| *pace *= slower);
            }
            self.resize(key, number);
        }
    }

    /// Notes the last line that a piece has printed.
    pub fn say(&mut self, key: Key, id: PieceId, line: String) {
        let Some(seat) = self.seats.get(&key).filter(|seat| seat.holding.contains_key(&id)) else {
            return;
        };
        if let Some(work) = self.jobs.get_mut(&id.job) {
            let said = Said { index: id.index, host: seat.machine.host.clone(), line };
            work.lines.insert(id.index, said);
        }
    }

    /// Notes what a piece left to go on from there, if it has to.
    /// Nothing of it is lost if it moves now to another machine, so this is when it may.
    pub fn save(
        &mut self,
        key: Key,
        id: PieceId,
        files: Vec<Named>,
        at: Option<f64>,
        now: Instant,
    ) {
        let Some(seat) = self.seats.get_mut(&key) else { return };
        let host = &seat.machine.host;
        let held = seat.holding.get_mut(&id);
        let (Some(held), Some(work)) = (held, self.jobs.get_mut(&id.job)) else { return };
        let (since, before) = held.last;
        let every = now.saturating_duration_since(since).as_secs_f64();
        let at = at.map_or(before, |at| at.clamp(before, 1.0));
        work.saved.insert(id.index, Saved { left: Left { files, at }, used: false, told: false });
        // If nobody says it there is nothing to compare. Guessing it by what others took
        // was no better in 120 simulated pools.
        if at <= before {
            return;
        }
        held.last = (now, at);
        // The first time has in it what it took to start.
        let whole = every / (at - before);
        if since == held.first.0 {
            work.wholes.entry(key).or_insert(whole);
        } else {
            work.wholes.insert(key, whole);
            let (given, from) = held.first;
            let all = now.saturating_duration_since(given).as_secs_f64();
            work.start = Some((all - (at - from) * whole).max(0.0));
            let (best, slow) = work.best.entry(key).or_insert((whole, false));
            *best = best.min(whole);
            let was = std::mem::replace(slow, whole > *best * SLOWED);
            if *slow && !was {
                let part = *best / whole * 100.0;
                work.notes.push(format!("{host} goes at {part:.0} % of the speed that it had"));
            }
        }
        self.rearrange(key, id, every, now);
    }

    /// Takes a piece from a machine, if all of them end before with it in another place.
    fn rearrange(&mut self, key: Key, id: PieceId, every: f64, now: Instant) {
        let Some(work) = self.jobs.get(&id.job) else { return };
        // One of those that two do goes on from nowhere, and would lose it all.
        if work.pieces[id.index].twice {
            return;
        }
        let pace = |key: &Key| work.wholes.get(key).or_else(|| work.pace.get(key)).copied();
        let known: Vec<f64> = self.seats.keys().filter_map(pace).collect();
        let usual = known.iter().sum::<f64>() / known.len() as f64;
        let (mut keys, mut hands) = (Vec::new(), Vec::new());
        for (other, seat) in &self.seats {
            let mut doing = seat.holding.iter();
            let doing = (doing.next(), doing.next());
            let left = match doing {
                (None, _) if seat.paused || !fits(work, other, &seat.machine) => continue,
                (None, _) => 0.0,
                (Some((its, held)), None) if its.job == id.job && held.threads > 0 => {
                    let (since, at) = held.last;
                    let since = now.saturating_duration_since(since).as_secs_f64();
                    // It is still at work, so something is left.
                    (1.0 - at - since / pace(other).unwrap_or(usual)).max(0.01)
                }
                // Those that do several at once share the machine as they can.
                _ => continue,
            };
            keys.push(*other);
            hands.push(Hand { pace: pace(other).unwrap_or(usual), left });
        }
        let Some(me) = keys.iter().position(|one| *one == key) else { return };
        let waiting: Vec<f64> = work.queue.iter().map(|index| work.left(*index)).collect();
        let start = work.start.unwrap_or(START);
        let Some(to) = plan::leaves(&hands, me, &waiting, start, every) else { return };
        let Some(seat) = self.seats.get_mut(&key) else { return };
        let Some(held) = seat.holding.remove(&id) else { return };
        let host = seat.machine.host.clone();
        let Some(work) = self.jobs.get_mut(&id.job) else { return };
        let seconds = now.saturating_duration_since(held.first.0).as_secs_f64();
        work.moved.entry(id.index).or_default().push((host, seconds));
        if let Move::To(place) = to {
            work.meant.insert(id.index, (keys[place], now));
        }
        work.enqueue(id.index, false);
    }

    /// Notes something that a piece gives before it ends.
    pub fn give(&mut self, key: Key, id: PieceId, from: usize, text: String) {
        let Some(seat) = self.seats.get(&key).filter(|seat| seat.holding.contains_key(&id)) else {
            return;
        };
        // If nobody takes them they are lost, and come again when the piece ends.
        if let Some(work) = self.jobs.get_mut(&id.job)
            && work.parts.len() < MOST_PARTS
        {
            let host = seat.machine.host.clone();
            work.parts.push(Part { index: id.index, host, from, text });
        }
    }

    /// What the pieces of a job have given since the last time.
    pub fn parts(&mut self, job: u64) -> Vec<Part> {
        self.jobs.get_mut(&job).map(|work| std::mem::take(&mut work.parts)).unwrap_or_default()
    }

    /// Notes what slows a machine down.
    pub fn slow(&mut self, key: Key, why: Vec<String>) {
        if let Some(seat) = self.seats.get_mut(&key) {
            seat.slow = why;
        }
    }

    /// What slows down the machines that are in a job, each thing once.
    pub fn notes(&mut self, job: u64) -> Vec<String> {
        let Some(work) = self.jobs.get_mut(&job) else { return Vec::new() };
        let its = |seat: &&Seat| seat.holding.keys().any(|id| id.job == job);
        for seat in self.seats.values().filter(its) {
            for why in &seat.slow {
                let note = format!("{}: {why}", seat.machine.host);
                if work.noted.insert(note.clone()) {
                    work.notes.push(note);
                }
            }
        }
        std::mem::take(&mut work.notes)
    }

    /// What the pieces of a job have left to go on from there since the last time.
    pub fn saved(&mut self, job: u64) -> Vec<(usize, Left)> {
        let Some(work) = self.jobs.get_mut(&job) else { return Vec::new() };
        let new = work.saved.iter_mut().filter(|(_, saved)| !saved.told);
        new.map(|(index, saved)| {
            saved.told = true;
            (*index, saved.left.clone())
        })
        .collect()
    }

    /// What the pieces of a job have said since the last time.
    pub fn lines(&mut self, job: u64) -> Vec<Said> {
        let lines = self.jobs.get_mut(&job).map(|work| std::mem::take(&mut work.lines));
        lines.into_iter().flat_map(BTreeMap::into_values).collect()
    }

    /// Notes what the pieces of a job were seen to use in a machine.
    pub fn need(&mut self, key: Key, number: u64, need: Need) {
        let Some(work) = self.jobs.get_mut(&number) else { return };
        work.memory = work.memory.max(need.memory);
        let before = work.needs.get(&key).copied();
        let known = before.unwrap_or_default().with(need);
        if before != Some(known) {
            work.needs.insert(key, known);
            self.resize(key, number);
            if known.card && !before.is_some_and(|before| before.card) {
                self.compare_cards(number);
            }
        }
    }

    /// Tells once if the pieces of a job are in cards that do not round the same: two runs of a
    /// training that are to be compared could differ for that.
    fn compare_cards(&mut self, number: u64) {
        let Some(work) = self.jobs.get_mut(&number) else { return };
        let blender = work.job.program.as_ref().is_some_and(|program| program.name == BLENDER);
        // What stays open answers questions, or calculates with whole numbers.
        if work.job.warm || blender {
            return;
        }
        let of = |own: bool| {
            let cards = work.needs.iter().filter(|(_, need)| need.card);
            let hosts = cards.filter_map(|(key, _)| self.seats.get(key)).map(|seat| &seat.machine);
            let mut hosts: Vec<&str> = hosts
                .filter(|machine| machine.bf16 == Some(own))
                .map(|machine| &machine.host[..])
                .collect();
            hosts.sort_unstable();
            hosts.join(" and ")
        };
        let (with, without) = (of(true), of(false));
        if !with.is_empty() && !without.is_empty() {
            let note = format!(
                "the cards of {with} calculate in bf16 and those of {without} only imitate it: \
                 compare the trainings of one kind, or use --on"
            );
            if work.noted.insert("bf16".into()) {
                work.notes.push(note);
            }
        }
    }

    /// Counts again the threads of what a machine has in hand.
    fn resize(&mut self, key: Key, number: u64) {
        let (Some(seat), Some(work)) = (self.seats.get_mut(&key), self.jobs.get(&number)) else {
            return;
        };
        let threads = work.threads_in(number, &key, seat);
        let held = seat.holding.iter_mut().filter(|(id, _)| id.job == number);
        held.filter(|(_, held)| held.threads > 0).for_each(|(_, held)| held.threads = threads);
    }

    /// Which of the pieces a machine holds are no longer wanted from it.
    pub fn unwanted(&self, key: Key, holding: &[PieceId]) -> Vec<PieceId> {
        let wanted = |id: &PieceId| {
            let seat = self.seats.get(&key);
            seat.is_some_and(|seat| seat.holding.contains_key(id) || seat.ended.contains(id))
        };
        holding.iter().filter(|id| !wanted(id)).copied().collect()
    }

    /// The command of a piece ended, and its threads can take another.
    pub fn exited(&mut self, key: Key, id: PieceId) {
        if let Some(held) = self.seats.get_mut(&key).and_then(|seat| seat.holding.get_mut(&id)) {
            held.threads = 0;
        }
    }

    /// What a machine can start now, and what it will need before an answer
    /// can reach it again.
    pub fn fill(&mut self, key: Key, trip: f64, now: Instant) -> Vec<Piece> {
        let (mut pieces, mut told) = (Vec::new(), 0);
        self.hand(key, usize::MAX, false, now, &mut told, &mut pieces);
        self.relieve(key, now);
        self.hand(key, usize::MAX, false, now, &mut told, &mut pieces);
        self.hand(key, self.ahead(key, trip), true, now, &mut told, &mut pieces);
        if let Some(seat) = self.seats.get_mut(&key) {
            // Nothing else is heard of it while this gets there.
            seat.until =
                seat.until.max(now + GONE + Duration::from_secs((told / LEAST_RATE) as u64));
        }
        pieces
    }

    /// Gives a machine so many pieces, or those that it takes if they are less. What they say
    /// travels with them, as the images that somebody asks about: the rest goes once it has
    /// got these, and is on the way while it does the first.
    fn hand(
        &mut self,
        key: Key,
        most: usize,
        early: bool,
        now: Instant,
        told: &mut usize,
        to: &mut Vec<Piece>,
    ) {
        for _ in 0..most {
            if *told >= MOST_TOLD {
                break;
            }
            let Some(piece) = self.next(key, early, now) else { break };
            let words = piece.command.iter().chain(&piece.item);
            *told += words.map(String::len).sum::<usize>();
            to.push(piece);
        }
    }

    /// Takes for a machine that has room, when nothing waits, pieces that others hold and would
    /// end later: because they are slow, or because they are still getting what they need.
    fn relieve(&mut self, key: Key, now: Instant) {
        let Some(seat) = self.seats.get(&key).filter(|seat| !seat.paused) else { return };
        for (&number, work) in &self.jobs {
            let job = &work.job;
            // Those of the other kinds are few and long, or somebody waits for each.
            let many = job.lanes > 0 && !job.open && job.team.is_empty() && work.slicer.is_none();
            let Some(pace) = work.pace.get(&key).filter(|_| many && work.queue.is_empty()) else {
                continue;
            };
            let room = work.at_once(number, &key, seat).saturating_sub(seat.active(number));
            if room == 0 || !fits(work, &key, &seat.machine) || self.late(&key, number, work) {
                continue;
            }
            let mine = pace * work.size * SOONER;
            let others = self.seats.iter().filter(|(other, _)| **other != key);
            let held = others.flat_map(|(other, seat)| {
                let held = seat.holding.iter().filter(|(id, _)| id.job == number);
                held.map(move |(id, held)| (*other, *id, held.first.0))
            });
            let mut held: Vec<_> = held
                .filter(|(_, id, _)| !work.pieces[id.index].twice)
                .filter_map(|(other, id, since)| {
                    let gone = now.saturating_duration_since(since).as_secs_f64();
                    // Of one that ended none yet, as much as it took until now.
                    let left = work.pace.get(&other).map_or(gone, |pace| pace * work.size - gone);
                    (left > mine).then_some((left, other, id, gone))
                })
                .collect();
            if held.is_empty() {
                continue;
            }
            held.sort_by(|one, other| other.0.total_cmp(&one.0).then(other.2.cmp(&one.2)));
            for (_, other, id, gone) in held.into_iter().take(room) {
                let Some(seat) = self.seats.get_mut(&other) else { continue };
                seat.holding.remove(&id);
                let host = seat.machine.host.clone();
                let Some(work) = self.jobs.get_mut(&number) else { continue };
                work.moved.entry(id.index).or_default().push((host, gone));
                work.enqueue(id.index, false);
            }
            return;
        }
    }

    /// How many pieces to send to a machine that has no room for them yet.
    fn ahead(&self, key: Key, trip: f64) -> usize {
        let Some(seat) = self.seats.get(&key) else { return 0 };
        let mut jobs = self.jobs.iter();
        let open = |(_, work): &(&u64, &Work)| work.is_open() && fits(work, &key, &seat.machine);
        let Some((&number, work)) = jobs.find(open) else { return 0 };
        // Until one has ended, nobody knows how long they take.
        let Some(pace) = work.pace.get(&key) else { return 0 };
        let pace = pace * work.size;
        let at_once = |key: &Key, seat: &Seat| work.at_once(number, key, seat) as f64;
        let threads = work.threads_in(number, &key, seat);
        let next = self.cut(&key, number, work).flatten();
        let next = next.and_then(|count| work.slicer.as_ref()?.seconds(&key, count));
        let pace = next.unwrap_or(pace);
        let mine = at_once(&key, seat) / pace;
        let able = self.seats.iter().filter(|(other, seat)| fits(work, other, &seat.machine));
        let all: f64 = able
            .map(|(other, seat)| {
                let its = work.pace.get(other).map_or(pace, |pace| pace * work.size);
                at_once(other, seat) / its
            })
            .sum();
        // A range is cut as it is given: what is left always gives for all.
        let queue = if work.rest() > 0 { f64::INFINITY } else { work.queue.len() as f64 };
        // Near the end, what waits here would be done sooner by another.
        if trip < pace * WORTH || queue / all < pace {
            return 0;
        }
        let wanted =
            (TRIPS * trip * mine).ceil().min(queue * mine / all).min(MOST_WAITING) as usize;
        let waiting = seat.load().saturating_sub(seat.machine.threads).div_ceil(threads);
        // Or for memory, with threads to spare.
        let short = seat.active(number).saturating_sub(work.at_once(number, &key, seat));
        let waiting = waiting.max(short);
        // By handfuls: one at a time, each would need its own message.
        if waiting * 2 > wanted { 0 } else { wanted - waiting }
    }

    /// The numbers to give to a machine of what is left of a range. Of an inner
    /// None there is no limit, and an outer one is that it should have no more.
    fn cut(&self, key: &Key, number: u64, work: &Work) -> Option<Option<u64>> {
        let Some(slicer) = &work.slicer else { return Some(None) };
        let able = self.seats.iter().filter(|(other, seat)| fits(work, other, &seat.machine));
        let all = able.map(|(other, seat)| {
            (*other, work.at_once(number, other, seat), seat.active(number) > 0)
        });
        let returned: u64 = work.queue.iter().map(|&index| work.spans[index].count()).sum();
        slicer.count(key, slicer.rest() + returned, all).map(Some)
    }

    /// Whether those already in a job would end all that is left before this
    /// machine did one piece: then it would only make everybody wait for it.
    fn late(&self, key: &Key, number: u64, work: &Work) -> bool {
        let Some(pace) = work.pace.get(key) else { return false };
        let (mut speed, mut hands) = (0.0, 0.0);
        for (other, seat) in self.seats.iter().filter(|(other, _)| *other != key) {
            if let Some(pace) = work.pace.get(other)
                && seat.holding.keys().any(|id| id.job == number)
            {
                let at_once = work.at_once(number, other, seat) as f64;
                hands += at_once;
                speed += at_once / pace;
            }
        }
        // They have to end what they have in hand first.
        speed > 0.0 && (work.queue.len() as f64 + hands) / speed < *pace
    }

    /// The first place in the queue of what a machine should do, giving each piece to the
    /// one that would take the least with what it has by then. One that did nothing yet
    /// starts with one, and only if the others are full: it has to open its command.
    fn chosen(&self, key: &Key, number: u64, work: &Work, now: Instant) -> Option<usize> {
        let mut rivals: Vec<_> = self
            .seats
            .iter()
            .filter(|(other, _)| work.job.team.first().is_none_or(|head| head == *other))
            .filter(|(other, seat)| {
                let free = seat.load() == 0 || seat.active(number) > 0 || seat.has_open(number);
                (*other == key || !seat.paused && free) && fits(work, other, &seat.machine)
            })
            .map(|(other, seat)| {
                let paces = work.paces.get(other);
                let most = paces.map_or(1, |_| work.at_once(number, other, seat));
                // To change the command of a machine costs to open this one, and maybe to
                // open again one that it had.
                let had = seat.opened.iter().filter_map(|had| self.jobs.get(had));
                let had = had.map(Work::opening).fold(0.0, f64::max);
                let here = seat.opened.contains(&number);
                let price = if here { 0.0 } else { work.opening() + had };
                let known = work.known.get(other).filter(|_| here);
                (other, paces, seat.active(number), most, (price, known))
            })
            .collect();
        let all = rivals.iter().filter_map(|(_, paces, ..)| *paces);
        let least = all.map(|paces| paces.with(1)).fold(f64::INFINITY, f64::min);
        for (place, index) in work.queue.iter().enumerate() {
            if work.is_first(*index) {
                continue;
            }
            let trail = work.trails.get(index);
            type Rival<'a> = (&'a Key, Option<&'a Paces>, usize, usize, (f64, Option<&'a Known>));
            let pace = |(_, paces, active, ..): &Rival| {
                paces.map_or(f64::INFINITY, |paces| paces.with(active + 1))
            };
            let takes = |rival: &Rival| {
                let (_, paces, active, _, (price, known)) = rival;
                // One that is not known well is tried with one, as if it were the best.
                let tries = *active == 0 && paces.is_some_and(|paces| paces.doubts(now));
                let pace = if tries { pace(rival).min(least) } else { pace(rival) };
                let reads = trail.map_or(0.0, |trail| f64::from(unread(trail, *known)) * READING);
                // Once it is open for one, it is for the next.
                pace * (work.size + reads) + if *active == 0 { *price } else { 0.0 }
            };
            let room = rivals.iter_mut().filter(|(_, _, active, most, _)| active < most);
            let best = room.min_by(|one, other| {
                // Of two that are the same, this one: if both left it, nobody would do it.
                let same = takes(one).total_cmp(&takes(other));
                let same = same.then(pace(one).total_cmp(&pace(other)));
                same.then((other.0 == key).cmp(&(one.0 == key)))
            })?;
            if best.0 == key {
                return Some(place);
            }
            best.2 += 1;
        }
        None
    }

    /// Whether a machine with an open job has to leave it for another open one that nobody
    /// attends, because all those that could are busy. The one with the least to end does.
    fn yields(&self, key: &Key, number: u64) -> bool {
        self.jobs.iter().any(|(&other, work)| {
            let long = || Duration::from_secs_f64(work.opening() * TURN);
            let here = self.seats.get(key).is_some_and(|seat| seat.opened.contains(&other));
            if other == number || here || !work.job.open || work.asked() == 0 {
                return false;
            }
            let able = self.seats.iter().filter(|(_, seat)| !seat.paused);
            let able = able.filter(|(key, seat)| fits(work, key, &seat.machine));
            let least = able.min_by_key(|(key, seat)| (seat.holding.len(), **key));
            let mine = self.jobs.get(&number).and_then(|work| work.ignored);
            // Of two that wait the first one goes, or each would leave it to the other.
            work.ignored.is_some_and(|since| {
                since.elapsed() > long() && mine.is_none_or(|mine| since < mine)
            }) && least.is_some_and(|(least, _)| least == key)
        })
    }

    /// The next piece for a machine, if it has room for one or takes it `early`.
    fn next(&mut self, key: Key, early: bool, now: Instant) -> Option<Piece> {
        let seat = self.seats.get(&key)?;
        let free = seat.machine.threads.saturating_sub(seat.load());
        let bound = self.binds(&key);
        for (&number, work) in &self.jobs {
            if bound.is_some_and(|bound| bound != number)
                || !work.is_open()
                || !fits(work, &key, &seat.machine)
            {
                continue;
            }
            let Some(count) = self.cut(&key, number, work) else { continue };
            let new = work.job.open && !work.paces.contains_key(&key) && seat.active(number) == 0;
            let first = new && work.queue.iter().any(|index| work.is_first(*index));
            let mut chosen = None;
            if work.job.open {
                chosen = self.chosen(&key, number, work, now).filter(|_| !first);
                if chosen.is_none() && !first || self.yields(&key, number) {
                    continue;
                }
            } else if work.slicer.is_none() && self.late(&key, number, work) {
                continue;
            }
            let threads = work.threads_in(number, &key, seat);
            let full = || seat.active(number) >= work.at_once(number, &key, seat);
            // Two open jobs take turns, see `yields`, unless it has the command of both.
            let open = |id: &PieceId| self.jobs.get(&id.job).is_some_and(|work| work.job.open);
            let beside = work.job.open && seat.holding.keys().all(open);
            let joins =
                work.job.lanes > 0 && seat.active(number) > 0 || beside && seat.has_open(number);
            if !early && (threads > free && !joins || full()) {
                if beside {
                    continue;
                }
                // Later jobs wait too, or small ones would keep this one out for ever.
                return None;
            }
            let mut able: Vec<Key> = able(&self.seats, work).collect();
            if !work.job.team.is_empty() {
                // Each piece has its machine.
                able.retain(|one| *one == key);
            }
            let others = || able.iter().filter(|other| **other != key);
            // A piece that failed here goes elsewhere, if there is an elsewhere.
            let suits = |index: &usize| {
                work.is_first(*index) == first
                    && work
                        .job
                        .team
                        .get(*index)
                        .or(work.job.team.first())
                        .is_none_or(|one| *one == key)
                    && work.failed_on.get(index).is_none_or(|failed| {
                        !failed.contains(&key) || others().all(|other| failed.contains(other))
                    })
                    && work.may_check(*index, &key, &able)
                    && work
                        .meant
                        .get(index)
                        .is_none_or(|(to, since)| *to == key || since.elapsed() > RETURN)
            };
            let chosen = chosen.filter(|place| suits(&work.queue[*place]));
            let position = if work.job.checkpoint.is_empty() {
                chosen.or_else(|| work.queue.iter().position(suits))
            } else {
                // The one with the most left, and of those that are the same the first.
                let places = (0..work.queue.len()).rev();
                places.filter(|place| suits(&work.queue[*place])).max_by(|one, other| {
                    let left = |place: &usize| work.left(work.queue[*place]);
                    left(one).total_cmp(&left(other))
                })
            };
            if position.is_none() && (work.rest() == 0 || count.is_none()) {
                continue;
            }
            let host = seat.machine.host.clone();
            let others: Vec<Key> = others().copied().collect();
            let work = self.jobs.get_mut(&number)?;
            let known = position.map(|position| work.queue[position]);
            let new = known.is_none_or(|index| !work.pieces[index].twice && !work.is_whole(index));
            let there = match known {
                Some(index) => work.spans.get(index).map_or(1, |span| span.count()),
                None => work.rest(),
            };
            let given = count.unwrap_or(there).min(there);
            let twice = if new { work.is_for_two(&key, given, &others) } else { None };
            let count = twice.map_or(count, |twice| count.map(|_| twice));
            let index = match (position, count) {
                // One that failed stays as it is, or nobody would see it fail again.
                (Some(position), Some(count)) if !work.is_whole(work.queue[position]) => {
                    work.shorten(position, count)?
                }
                (Some(position), _) => work.take(position)?,
                (None, count) => {
                    let span = work.slicer.as_mut()?.take(count?)?;
                    work.add(span, Progress::default())
                }
            };
            work.pieces[index].twice |= twice.is_some();
            let id = PieceId { job: number, index };
            work.ran_on(index, &host);
            let (command, item) = work.words(index);
            // What two machines have to do, each does whole.
            let whole = work.pieces[index].twice;
            let saved = work.saved.get_mut(&index).filter(|_| !whole).map(|saved| {
                saved.used = true;
                saved.left.files.clone()
            });
            let from = saved.as_ref().map_or(0.0, |_| 1.0 - work.left(index));
            work.meant.remove(&index);
            let piece = Piece {
                id,
                command,
                item: work.job.warm.then_some(item),
                program: work.job.program.clone(),
                // Whoever lends its card to the first of a team has no use for them.
                inputs: !work.job.inputs.is_empty()
                    && !(work.job.open && index > 0 && index < work.job.team.len()),
                pairs: work.job.pairs && work.job.threads.is_none(),
                threads,
                measured: work.job.measured && !work.needs.contains_key(&key),
                memory: work.memory,
                env: work.job.env.clone(),
                skip: work.job.skip.clone(),
                checkpoint: work.job.checkpoint.clone(),
                saved: saved.unwrap_or_default(),
                follow: work.job.follow,
                shared: work.job.lanes > 0,
                stays: work.job.open,
                team: !work.job.team.is_empty(),
            };
            work.ignored = (piece.stays && work.asked() > 0).then(Instant::now);
            let seat = self.seats.get_mut(&key)?;
            let opens = (piece.stays && !seat.opened.contains(&number)).then(Instant::now);
            if opens.is_some() {
                work.known.remove(&key);
            }
            if let Some(trail) = work.trails.get(&index) {
                work.known.entry(key).or_default().note(trail);
            }
            // The machine says later if the others are still there.
            if opens.is_some() || !piece.stays {
                seat.opened = piece.stays.then_some(number).into_iter().collect();
            }
            let held = Held {
                order: seat.given,
                threads,
                shared: piece.shared,
                opens,
                last: (now, from),
                first: (now, from),
                among: seat.active(number) + 1,
            };
            seat.holding.insert(id, held);
            seat.given += 1;
            seat.ended.remove(&id);
            return Some(piece);
        }
        None
    }

    pub fn done(&mut self, key: Key, id: PieceId, outcome: Outcome) {
        self.done_at(key, id, outcome, Instant::now());
    }

    fn done_at(&mut self, key: Key, id: PieceId, outcome: Outcome, now: Instant) {
        let (mut held, mut opens, mut from, mut among) = (false, None, 0.0, 0);
        let host = self.seats.get_mut(&key).map(|seat| {
            let piece = seat.holding.remove(&id);
            held = piece.is_some();
            from = piece.as_ref().map_or(0.0, |piece| piece.first.1);
            among = piece.as_ref().map_or(0, |piece| piece.among);
            opens = piece.and_then(|piece| piece.opens);
            if held {
                seat.ended.insert(id);
            }
            seat.machine.host.clone()
        });
        let Some(work) = self.jobs.get_mut(&id.job) else { return };
        // A machine given up for lost may still finish first. The work is good.
        if work.pieces.get(id.index).is_none_or(|piece| piece.finished) {
            return;
        }
        // To who answers for an open one, one question that fails is not the end.
        let first = id.index < work.job.team.len();
        if first || !work.job.open && !work.job.team.is_empty() {
            let reason = match &outcome {
                Outcome::Ended { code: 0, .. } => None,
                Outcome::Ended { code, .. } => Some(format!("ended with {code}")),
                Outcome::Squeezed { .. } => Some("ran out of memory".into()),
                Outcome::Unable(reason) => Some(format!("could not do it: {reason}")),
            };
            let host = host.unwrap_or_default();
            work.ran_on(id.index, &host);
            work.pieces[id.index].tries += 1;
            match (reason, outcome) {
                (None, outcome) => work.finish(id.index, Ok(outcome)),
                (Some(reason), outcome) => {
                    // What the one that failed printed says more.
                    if matches!(outcome, Outcome::Ended { .. }) {
                        work.finish(id.index, Ok(outcome));
                    }
                    self.disband(id.job, &format!("{host} {reason}"));
                }
            }
            return;
        }
        let elsewhere = self.seats.values().any(|seat| seat.holding.contains_key(&id));
        if work.is_first(id.index) && !matches!(outcome, Outcome::Ended { code: 0, .. }) {
            // It was for this machine, and nobody waits for it.
            let result = match outcome {
                Outcome::Unable(reason) => {
                    work.unable.insert(key, reason.clone());
                    Err(reason)
                }
                outcome => Ok(outcome),
            };
            work.finish(id.index, result);
            return self.give_up_impossible();
        }
        let beside = self.seats.get(&key).map_or(0, |seat| seat.active(id.job));
        match outcome {
            Outcome::Squeezed { memory, alone } => {
                work.memory = work.memory.max(memory);
                if alone {
                    let reason = "it runs out of memory with what it has open";
                    let reason = format!("{reason}: a piece took {}", gib(memory));
                    // Those that it did at once all stop.
                    if work.job.warm && !work.unable.contains_key(&key) {
                        // Whoever uses the machine may close what they had open.
                        let rest = work.resting.get(&key).map_or(REST, |(_, rest)| *rest * 2);
                        work.resting.insert(key, (Some(now + rest), rest));
                        let host = host.unwrap_or_default();
                        work.notes.push(format!("{host} rests for a while: {reason}"));
                    }
                    work.unable.insert(key, reason);
                }
                // With others at its side, knowing how much it takes is enough.
                if !elsewhere {
                    work.enqueue(id.index, true);
                }
            }
            Outcome::Unable(reason) => {
                work.unable.insert(key, reason);
                if !elsewhere {
                    work.enqueue(id.index, true);
                }
            }
            Outcome::Ended { code, seconds, size, need, .. } => {
                let crowded = work.job.measured && beside > 0;
                if code != 0 && crowded && !work.doubts.contains_key(&id.index) {
                    // Maybe they did not fit together: it gets another chance for free.
                    let most = work.most.get(&key).map(|(most, _)| *most);
                    work.doubts.insert(id.index, (key, most));
                    // If there are more than that, they are from before it was known.
                    if most.is_none_or(|most| beside < most) {
                        work.most.insert(key, (beside.div_ceil(2), 0));
                    }
                    if !elsewhere {
                        work.enqueue(id.index, true);
                    }
                    return;
                }
                if let Some((there, most)) = work.doubts.remove(&id.index)
                    && code != 0
                {
                    match most {
                        Some(most) => work.most.insert(there, (most, 0)),
                        None => work.most.remove(&there),
                    };
                }
                if code == 0
                    && let Some((most, well)) = work.most.get_mut(&key)
                {
                    *well += 1;
                    if *well > *most * MOST_CARE {
                        (*most, *well) = (*most + 1, 0);
                    }
                }
                if code == 0
                    && let (Some(slicer), Some(span)) = (&mut work.slicer, work.spans.get(id.index))
                {
                    slicer.note(key, span.count(), seconds);
                }
                let seconds = seconds.max(1e-4);
                if let Some(opens) = opens {
                    let took = (opens.elapsed().as_secs_f64() - seconds).max(0.0);
                    work.opening = Some(work.opening.map_or(took, |least| least.min(took)));
                }
                let size = if size > 0.0 { size } else { 1.0 };
                // Of one that went on from a checkpoint, what it would take whole.
                let each = seconds / size / (1.0 - from).max(0.01);
                if work.pace.is_empty() {
                    work.size = size;
                }
                work.size += (size - work.size) / 8.0;
                let pace = work.pace.entry(key).or_insert(each);
                *pace += (each - *pace) / 8.0;
                if work.job.lanes > 0 && code == 0 {
                    let (first, paces) = (work.is_first(id.index), &mut work.paces);
                    let paces = paces.entry(key).or_default();
                    // Some programs do them in a line: the last one waits for all, and ends
                    // alone. So it counts the most that it had beside, before or after.
                    let among = among.max(beside + 1);
                    // The first question only asks whether it is open.
                    if first {
                        paces.note(among, each);
                    } else {
                        paces.end(among, each, Duration::from_secs_f64(seconds), now);
                    }
                }
                let answers = work.answers.get(&id.index);
                if (code == 0 && work.pieces[id.index].twice) || answers.is_some() {
                    // The same answer may arrive twice.
                    let known = answers.into_iter().flatten().any(|answer| answer.key == key);
                    if held || !known {
                        let host = host.unwrap_or_else(|| key.short());
                        let answers = work.answers.entry(id.index).or_default();
                        answers.push(Answer { key, host, outcome });
                        if agreed(answers).is_some() {
                            work.conclude(id.index);
                            for seat in self.seats.values_mut() {
                                seat.holding.remove(&id);
                            }
                        } else if !elsewhere {
                            work.enqueue(id.index, true);
                        }
                    }
                    if let Some(need) = need {
                        self.need(key, id.job, need);
                    }
                    self.give_up_impossible();
                    return;
                }
                if let Some(host) = host {
                    work.ran_on(id.index, &host);
                }
                let tries = &mut work.pieces[id.index].tries;
                *tries += 1;
                if code == 0 || *tries > work.job.retries {
                    work.finish(id.index, Ok(outcome));
                    // Nobody else needs to go on with it.
                    for seat in self.seats.values_mut() {
                        seat.holding.remove(&id);
                    }
                } else {
                    work.failed_on.entry(id.index).or_default().insert(key);
                    // If it got no further, what it started from may be what is wrong.
                    if work.saved.get(&id.index).is_some_and(|saved| saved.used) {
                        work.saved.remove(&id.index);
                    }
                    if !elsewhere {
                        work.enqueue(id.index, false);
                    }
                }
                if let Some(need) = need {
                    self.need(key, id.job, need);
                }
            }
        }
        self.give_up_impossible();
    }

    /// Ends the pieces that no machine here can do, instead of waiting for ever.
    fn give_up_impossible(&mut self) {
        let broken = |(number, work): (&u64, &Work)| {
            let lacks = |(index, key): (usize, &Key)| {
                let seat = self.seats.get(key);
                let reason = match seat {
                    Some(seat) if fits(work, key, &seat.machine) => return None,
                    Some(seat) => format!("{}: {}", seat.machine.host, lack(work, &seat.machine)),
                    None => "a machine of the team is not here".into(),
                };
                let over = work.pieces.get(index)?.finished && !work.job.open;
                (!over).then_some(reason)
            };
            Some((*number, work.job.team.iter().enumerate().find_map(lacks)?))
        };
        let broken: Vec<_> = self.jobs.iter().filter_map(broken).collect();
        broken.iter().for_each(|(job, reason)| self.disband(*job, reason));
        for work in self.jobs.values_mut() {
            if !work.answers.is_empty() {
                // Those that wait for another machine, and there is none.
                let able: Vec<Key> = able(&self.seats, work).collect();
                let alone = |(index, answers): (&usize, &Vec<Answer>)| {
                    let waits = work.pieces[*index].queued;
                    (waits && !able.iter().any(|key| may(answers, key, &able))).then_some(*index)
                };
                let alone: Vec<usize> = work.answers.iter().filter_map(alone).collect();
                alone.into_iter().for_each(|index| work.conclude(index));
            }
            let away = |key| self.absent.get(key).is_some_and(|one| fits(work, key, &one.machine));
            let nobody = !self.seats.is_empty()
                && !self.seats.iter().any(|(key, seat)| fits(work, key, &seat.machine))
                && !self.lately.iter().any(away);
            if nobody && work.is_open() {
                let mut reasons: Vec<String> = self
                    .seats
                    .iter()
                    .map(|(key, seat)| {
                        let reason = work.unable.get(key).cloned();
                        let reason = reason.unwrap_or_else(|| lack(work, &seat.machine));
                        format!("{}: {reason}", seat.machine.host)
                    })
                    .collect();
                reasons.sort();
                let reason = format!("no machine can do it ({})", reasons.join("; "));
                while let Some(rest) = work.slicer.as_mut().and_then(|slicer| slicer.take(u64::MAX))
                {
                    let index = work.add(rest, Progress::default());
                    work.enqueue(index, false);
                }
                while let Some(index) = work.take(0) {
                    work.finish(index, Err(reason.clone()));
                }
            }
        }
    }

    /// Forgets the machines and the watchers that went silent. Returns the machines.
    pub fn sweep(&mut self, now: Instant) -> Vec<(Key, Machine)> {
        let gone: Vec<(Key, Machine)> = self
            .seats
            .iter()
            .filter(|(key, seat)| {
                now > seat.until && (now > seat.until + TOGETHER || !self.teams(key))
            })
            .map(|(key, seat)| (*key, seat.machine.clone()))
            .collect();
        for (key, _) in &gone {
            // It may be only the network.
            if let Some((machine, held)) = self.take_off(*key) {
                self.absent.insert(*key, Absent { machine, since: now, held });
            }
        }
        for work in self.jobs.values_mut() {
            for (key, (until, _)) in &mut work.resting {
                if until.take_if(|until| now > *until).is_some() {
                    work.unable.remove(key);
                }
            }
        }
        self.lately.clear();
        let lately = |absent: &&Absent| now.saturating_duration_since(absent.since) < AWAY;
        self.lately.extend(self.absent.iter().filter(|(_, one)| lately(one)).map(|(key, _)| *key));
        let abandoned: Vec<u64> = self
            .jobs
            .iter()
            .filter(|(_, work)| now > work.until)
            .map(|(number, _)| *number)
            .collect();
        for job in abandoned {
            self.cancel(job);
        }
        self.give_up_impossible();
        gone
    }

    /// Whoever waits for a job hung up. If it is still there, it asks again soon.
    pub fn unwatched(&mut self, job: u64, now: Instant) {
        if let Some(work) = self.jobs.get_mut(&job) {
            work.until = work.until.min(now + GONE);
        }
    }

    /// Whether there is anything to tell of a job after the first `seen`, and
    /// whether it is as much as there will be, or as fits.
    pub fn news(&mut self, job: u64, seen: usize, now: Instant) -> Option<(bool, bool)> {
        let work = self.jobs.get_mut(&job)?;
        work.until = now + AWAY;
        let known = work.seen + work.finished.len();
        let new = known.saturating_sub(seen);
        let some = new > 0 || !work.parts.is_empty();
        Some((some, new >= BATCH || known == work.total()))
    }

    /// What finished in a job after the first `seen`, how many run now, and how
    /// many there will be.
    pub fn watch(
        &mut self,
        job: u64,
        seen: usize,
        now: Instant,
    ) -> Option<(Vec<Finished>, usize, usize)> {
        let work = self.jobs.get_mut(&job)?;
        work.until = now + AWAY;
        while work.seen < seen
            && let Some(old) = work.finished.pop_front()
        {
            work.seen += 1;
            work.made.extend(old.result.iter().flat_map(made));
        }
        let total = work.total();
        let news = work.finished.iter().take(BATCH).cloned().collect();
        let mine = |seat: &Seat| seat.holding.keys().filter(|id| id.job == job).count();
        Some((news, self.seats.values().map(mine).sum(), total))
    }

    /// Each machine with its pieces in hand, what slows it down, and whether it takes no more
    /// work: it does not want it, or it is in a team for as long as its job is open.
    pub fn machines(&self) -> impl Iterator<Item = (Key, &Machine, usize, &[String], bool)> {
        let about = move |(key, seat): (&Key, _)| {
            let seat: &Seat = seat;
            let paused = seat.paused || self.binds(key).is_some();
            (*key, &seat.machine, seat.holding.len(), &seat.slow[..], paused)
        };
        self.seats.iter().map(about)
    }

    /// The files of the jobs that are still open.
    pub fn needed(&self) -> HashSet<Hash> {
        let mut needed = HashSet::new();
        for work in self.jobs.values() {
            needed.extend(work.job.inputs.iter().map(|input| input.blob.hash));
            needed.extend(&work.made);
            let saved = work.saved.values().flat_map(|saved| &saved.left.files);
            needed.extend(saved.map(|file| file.blob.hash));
            needed.extend(
                work.finished.iter().flat_map(|finished| finished.result.iter().flat_map(made)),
            );
            let answers = work.answers.values().flatten();
            needed.extend(answers.flat_map(|answer| made(&answer.outcome)));
        }
        needed
    }
}

/// What pieces take, with their job: those that share a command take it once.
pub fn once<T: Copy + Default + Ord>(
    pieces: impl Iterator<Item = (u64, bool, T)>,
) -> impl Iterator<Item = T> {
    let mut shared = HashMap::<u64, T>::new();
    let mut each = Vec::new();
    for (job, shares, takes) in pieces {
        if shares {
            let most = shared.entry(job).or_default();
            *most = takes.max(*most);
        } else {
            each.push(takes);
        }
    }
    each.into_iter().chain(shared.into_values())
}

/// The machines that can do a job.
fn able(seats: &HashMap<Key, Seat>, work: &Work) -> impl Iterator<Item = Key> {
    let able = seats.iter().filter(|(key, seat)| fits(work, key, &seat.machine));
    able.map(|(key, _)| *key)
}

fn fits(work: &Work, key: &Key, machine: &Machine) -> bool {
    let program = work.job.program.as_ref();
    let hosts = &work.job.hosts;
    (hosts.is_empty() || hosts.contains(&machine.host))
        && work.job.os.as_ref().is_none_or(|os| *os == machine.os)
        && program.is_none_or(|program| has(machine, program))
        && (work.memory <= machine.memory || work.pace.contains_key(key))
        && !work.unable.contains_key(key)
        && (work.job.team.is_empty() || work.job.team.contains(key))
}

pub fn has(machine: &Machine, program: &Program) -> bool {
    machine.programs.get(&program.name).is_some_and(|versions| versions.contains(&program.version))
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB of memory", bytes as f64 / (1u64 << 30) as f64)
}

/// What a machine lacks to do a job.
fn lack(work: &Work, machine: &Machine) -> String {
    if !work.job.hosts.is_empty() && !work.job.hosts.contains(&machine.host) {
        return "it was not asked for".into();
    }
    match &work.job.program {
        Some(program) if !has(machine, program) => match machine.programs.get(&program.name) {
            Some(versions) if !versions.is_empty() => {
                let versions: Vec<_> = versions.iter().map(String::as_str).collect();
                format!("it has {} {}", program.name, versions.join(" and "))
            }
            _ => format!("it has no {}", program.name),
        },
        _ if work.job.os.as_ref().is_some_and(|os| *os != machine.os) => {
            format!("it runs {}", machine.os)
        }
        _ => format!("it takes {}, and it can lend {}", gib(work.memory), gib(machine.memory)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::Id;
    use crate::protocol::Checked;
    use crate::store::Blob;

    const A: Key = Id([1; 32]);
    const B: Key = Id([2; 32]);

    fn machine(host: &str, os: &str) -> Machine {
        let (host, os, programs) = (host.into(), os.into(), BTreeMap::new());
        Machine {
            host,
            os,
            threads: 8,
            run: 1,
            programs,
            port: 0,
            memory: 16 << 30,
            near: None,
            bf16: None,
        }
    }

    fn job(items: usize, threads: Option<usize>) -> Job {
        Job {
            command: vec!["work".into(), "--on={}".into()],
            items: (1..=items).map(|item| item.to_string()).collect(),
            split: None,
            done: Vec::new(),
            inputs: Vec::new(),
            threads,
            measured: false,
            os: None,
            hosts: Vec::new(),
            program: None,
            warm: false,
            pairs: false,
            retries: 1,
            check: 0.0,
            env: Vec::new(),
            skip: Vec::new(),
            checkpoint: Vec::new(),
            saved: Vec::new(),
            follow: false,
            lanes: 0,
            team: Vec::new(),
            open: false,
        }
    }

    fn ended(code: i32) -> Outcome {
        let nothing = || Printed::Text(String::new());
        Outcome::Ended {
            code,
            output: nothing(),
            errors: nothing(),
            files: vec![],
            seconds: 1.0,
            size: 1.0,
            need: None,
        }
    }

    /// A board with two machines, `a` and `b`.
    fn pair() -> (Board, Instant) {
        let (mut board, now) = (Board::default(), Instant::now());
        board.join(A, machine("a", "linux"), now);
        board.join(B, machine("b", "windows"), now);
        (board, now)
    }

    fn next(board: &mut Board, key: Key) -> Option<Piece> {
        board.next(key, false, Instant::now())
    }

    fn results(board: &mut Board, job: u64, now: Instant) -> Vec<Finished> {
        board.watch(job, 0, now).unwrap().0
    }

    #[test]
    fn gives_each_machine_as_much_as_it_has_room_for() {
        let (mut board, now) = pair();
        let number = board.submit(job(4, Some(4)), now);
        let first = next(&mut board, A).unwrap();
        assert_eq!(first.command, ["work", "--on=1"]);
        assert_eq!(first.id, PieceId { job: number, index: 0 });
        assert_eq!(next(&mut board, A).unwrap().id.index, 1);
        assert!(next(&mut board, A).is_none());
        // One that needs a whole machine waits for both halves.
        board.submit(job(1, None), now);
        let halves = [next(&mut board, B).unwrap().id, next(&mut board, B).unwrap().id];
        board.exited(B, halves[0]);
        assert!(next(&mut board, B).is_none());
        board.exited(B, halves[1]);
        assert_eq!(next(&mut board, B).unwrap().threads, 8);
    }

    #[test]
    fn a_piece_goes_on_from_the_last_that_it_left() {
        let (mut board, now) = pair();
        let number = board.submit(Job { retries: 3, ..job(1, None) }, now);
        let left =
            |text: &str| vec![Named { name: "state".into(), blob: Blob::of(text.as_bytes()) }];
        let piece = next(&mut board, A).unwrap();
        assert!(piece.saved.is_empty());
        board.save(A, piece.id, left("one"), None, now);
        board.save(A, piece.id, left("two"), None, now);
        // Only from who has it.
        board.save(B, piece.id, left("other"), None, now);
        assert_eq!(board.saved(number), [(0, Left { files: left("two"), at: 0.0 })]);
        assert!(board.saved(number).is_empty());
        assert!(board.needed().contains(&Blob::of(b"two").hash));
        board.leave(A);
        assert_eq!(next(&mut board, B).unwrap().saved, left("two"));
        // It got further and failed: from there. And if it gets no further, from nothing.
        board.save(B, piece.id, left("three"), None, now);
        board.done(B, piece.id, ended(1));
        assert_eq!(next(&mut board, B).unwrap().saved, left("three"));
        board.done(B, piece.id, ended(1));
        assert!(next(&mut board, B).unwrap().saved.is_empty());
        board.done(B, piece.id, ended(0));
        assert!(board.needed().is_empty());
        // What was left in another order.
        board.submit(
            Job { saved: vec![(1, Left { files: left("old"), at: 0.5 })], ..job(2, None) },
            now,
        );
        assert!(next(&mut board, B).unwrap().saved.is_empty());
        board.join(A, machine("a", "linux"), now);
        assert_eq!(next(&mut board, A).unwrap().saved, left("old"));
    }

    /// Does pieces that take what each machine says, with a checkpoint every 50. Returns
    /// the seconds until the last one ends and how many times one moved.
    fn trainings(pieces: usize, paces: &[f64], says: bool) -> (f64, usize) {
        let (mut board, start) = (Board::default(), Instant::now());
        let keys: Vec<Key> = (1..=paces.len() as u8).map(|number| Id([number; 32])).collect();
        keys.iter().for_each(|key| board.join(*key, machine("one", "linux"), start));
        let checkpoint = vec!["state".into()];
        let number = board.submit(Job { checkpoint, ..job(pieces, None) }, start);
        // What each one does, the seconds until it starts, what is done and since the last.
        let mut doing: Vec<Option<(PieceId, f64, f64, f64)>> = vec![None; paces.len()];
        let mut done = vec![0.0; pieces];
        let (mut moves, mut time) = (0, 0.0);
        while board.jobs[&number].pieces.iter().any(|piece| !piece.finished) {
            assert!(time < 1e5);
            time += 1.0;
            let now = start + Duration::from_secs_f64(time);
            for (at, key) in keys.iter().enumerate() {
                let holding: Vec<PieceId> = doing[at].iter().map(|(id, ..)| *id).collect();
                board.hear(*key, &holding, now);
                if !board.unwanted(*key, &holding).is_empty() {
                    doing[at] = None;
                    moves += 1;
                }
                if let Some(piece) = board.fill(*key, 0.0, now).pop() {
                    doing[at] = Some((piece.id, 20.0, done[piece.id.index], 0.0));
                }
                let Some((id, wait, part, last)) = &mut doing[at] else { continue };
                if *wait > 0.0 {
                    *wait -= 1.0;
                    continue;
                }
                *part += 1.0 / paces[at];
                *last += 1.0;
                let (id, part, last) = (*id, *part, *last);
                if part >= 1.0 {
                    let seconds = (1.0 - done[id.index]) * paces[at] + 20.0;
                    board.done(*key, id, took(seconds));
                    doing[at] = None;
                } else if last >= 50.0 {
                    done[id.index] = part;
                    board.save(*key, id, Vec::new(), says.then_some(part), now);
                    doing[at] = Some((id, 0.0, part, 0.0));
                }
            }
        }
        (time, moves)
    }

    #[test]
    fn long_pieces_move_so_that_all_the_machines_end_at_once() {
        // The least is what they could do if pieces moved at no cost.
        for (pieces, paces, least) in [
            (7, &[1500.0; 4][..], 2625.0),
            (7, &[1000.0, 1100.0, 1500.0, 1600.0], 2187.0),
            (5, &[1000.0, 1100.0, 1500.0, 1600.0], 1562.0),
            (3, &[1000.0, 1000.0], 1500.0),
            (4, &[1000.0, 1100.0, 1500.0, 3000.0], 1375.0),
            (2, &[1000.0, 2000.0], 1333.0),
        ] {
            // Without a word nothing moves.
            let (still, none) = trainings(pieces, paces, false);
            let (time, moves) = trainings(pieces, paces, true);
            assert_eq!(none, 0);
            assert!(least / time > 0.8 && time < still * 0.95, "{pieces} on {paces:?}: {time}");
            assert!(moves <= pieces, "{moves}");
        }
        // One for each, all the same: nothing to win.
        assert_eq!(trainings(4, &[1000.0; 4], true).1, 0);
    }

    #[test]
    fn a_team_has_a_piece_for_each_machine_and_ends_with_the_first_that_fails() {
        let team = |board: &mut Board, now| {
            board.submit(Job { team: vec![B, A], retries: 3, ..job(2, None) }, now)
        };
        let (mut board, now) = pair();
        let first = team(&mut board, now);
        let (one, two) = (next(&mut board, A).unwrap(), next(&mut board, B).unwrap());
        assert_eq!((one.id.index, two.id.index), (1, 0));
        assert!(one.team && next(&mut board, A).is_none());
        assert_eq!(board.team(first, &[A]), Some(vec![B, A]));
        assert_eq!(board.team(first, &[Id([7; 32])]), None);
        board.done(A, one.id, ended(0));
        // It is not tried again: the other has nobody to talk to.
        board.done(B, two.id, ended(4));
        let codes: Vec<_> = results(&mut board, first, now)
            .into_iter()
            .map(|finished| match finished.result {
                Ok(Outcome::Ended { code, .. }) => code,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(codes, [0, 4]);

        let second = team(&mut board, now);
        let (one, _) = (next(&mut board, A).unwrap(), next(&mut board, B).unwrap());
        board.leave(B);
        assert_eq!(board.unwanted(A, &[one.id]), [one.id]);
        let why: Vec<_> = results(&mut board, second, now)
            .into_iter()
            .map(|finished| finished.result.unwrap_err())
            .collect();
        assert_eq!(why, ["b went away"; 2]);

        // One that is not here when it starts is the same.
        let third = team(&mut board, now);
        board.sweep(now);
        assert_eq!(results(&mut board, third, now).len(), 2);
    }

    #[test]
    fn an_open_team_answers_by_its_head_and_has_its_machines_for_itself() {
        let (mut board, now) = pair();
        let inputs = vec![Named { name: "model".into(), blob: Blob::of(b"model") }];
        let (team, open) = (vec![B, A], true);
        let open = Job { team, open, lanes: 4, inputs, ..job(2, None) };
        let model = board.submit(open, now);
        let (lends, head) = (next(&mut board, A).unwrap(), next(&mut board, B).unwrap());
        assert!(head.inputs && !lends.inputs);
        // Neither takes another job meanwhile.
        board.submit(job(5, Some(1)), now);
        for (key, piece) in [(A, &lends), (B, &head)] {
            board.done(key, piece.id, ended(0));
            board.keeps(key, &[model]);
            assert!(next(&mut board, key).is_none());
        }
        let more = ["x", "y"].into_iter().collect();
        assert!(board.add(model, 2, &more, Vec::new()));
        assert!(next(&mut board, A).is_none());
        let asked = next(&mut board, B).unwrap();
        // A question that fails is tried again there, and it is not the end.
        board.done(B, asked.id, ended(1));
        let second = next(&mut board, B).unwrap();
        board.done(B, second.id, ended(0));
        assert_eq!((second.id.index, next(&mut board, B).unwrap().id.index), (3, 2));
        // What the other lent is not there any more.
        board.keeps(A, &[]);
        let finished = results(&mut board, model, now);
        let why = finished.iter().filter_map(|finished| finished.result.as_ref().err());
        assert_eq!(why.count(), 1);
        assert!(!board.add(model, 4, &["z"].into_iter().collect(), Vec::new()));
        assert!(next(&mut board, A).is_some() && next(&mut board, B).is_some());
    }

    #[test]
    fn one_in_a_team_may_be_silent_for_longer() {
        let (mut board, now) = pair();
        let team = Job { team: vec![A, B], open: true, lanes: 4, ..job(2, None) };
        let model = board.submit(team, now);
        let (head, lends) = (next(&mut board, A).unwrap(), next(&mut board, B).unwrap());
        for (key, piece) in [(A, head), (B, lends)] {
            board.done(key, piece.id, ended(0));
            board.keeps(key, &[model]);
        }
        let mut later = now + GONE + Duration::from_secs(5);
        assert!(board.sweep(later).is_empty());
        later += TOGETHER;
        assert_eq!(board.sweep(later).len(), 2);
    }

    #[test]
    fn what_slows_a_machine_is_told_once_to_who_waits_for_it() {
        let (mut board, start) = pair();
        let number = board.submit(job(1, None), start);
        board.slow(A, vec!["it is hot".into()]);
        // It does nothing for this job yet.
        assert!(board.notes(number).is_empty());
        let id = next(&mut board, A).unwrap().id;
        assert_eq!(board.notes(number), ["a: it is hot"]);
        assert!(board.notes(number).is_empty());
        // Each tenth takes 10 s, then 40 for two of them, and 10 again.
        let (mut time, mut notes) = (0, Vec::new());
        for (tenth, seconds) in [10, 10, 10, 40, 40, 10, 40].into_iter().enumerate() {
            time += seconds;
            let now = start + Duration::from_secs(time);
            board.save(A, id, Vec::new(), Some((tenth + 1) as f64 / 10.0), now);
            notes.push(board.notes(number).len());
        }
        assert_eq!(notes, [0, 0, 0, 1, 0, 0, 1]);
    }

    #[test]
    fn a_machine_that_asks_for_two_whole_pieces_gets_them() {
        let (mut board, now) = pair();
        let number = board.submit(job(6, None), now);
        assert_eq!(next(&mut board, A).unwrap().threads, 8);
        assert!(next(&mut board, A).is_none());
        board.tune(A, Some(number), u64::MAX);
        assert_eq!(next(&mut board, A).unwrap().threads, 4);
        assert!(next(&mut board, A).is_none());
        assert_eq!(next(&mut board, B).unwrap().threads, 8);
        // Back to one: both have to end before the next.
        board.tune(A, None, u64::MAX);
        let held: Vec<_> = board.seats[&A].holding.keys().copied().collect();
        board.exited(A, held[0]);
        assert!(next(&mut board, A).is_none());
        board.exited(A, held[1]);
        assert_eq!(next(&mut board, A).unwrap().threads, 8);
    }

    #[test]
    fn pieces_that_share_a_command_take_the_machine_once() {
        let (mut board, now) = pair();
        board.submit(Job { lanes: 3, warm: true, ..job(5, None) }, now);
        board.submit(job(1, None), now);
        let first = load(&mut board, A);
        assert!(first.len() == 3 && first.iter().all(|piece| piece.threads == 8 && piece.shared));
        assert_eq!(board.seats[&A].load(), 8);
        // Another as soon as one ends, and nothing of other jobs beside them.
        board.done(A, first[1].id, ended(0));
        assert_eq!(load(&mut board, A).len(), 1);
        board.done(A, first[0].id, ended(0));
        assert_eq!(load(&mut board, A).len(), 1);
        board.done(A, first[2].id, ended(0));
        assert!(load(&mut board, A).is_empty());
        assert_eq!(load(&mut board, B).len(), 1);
    }

    #[test]
    fn who_has_nothing_left_takes_what_another_one_keeps_waiting() {
        let (mut board, now) = pair();
        board.submit(Job { lanes: 3, warm: true, ..job(8, None) }, now);
        let (mine, kept) = (board.fill(A, 0.0, now), board.fill(B, 0.0, now));
        assert_eq!((mine.len(), kept.len()), (3, 3));
        let held = |piece: &Piece| kept.iter().any(|one| one.id == piece.id);
        mine.iter().for_each(|piece| board.done(A, piece.id, ended(0)));
        // First what waits. Then there is one place left, and the other ended nothing in 5 s.
        let later = now + Duration::from_secs(5);
        let last = board.fill(A, 0.0, later);
        assert_eq!(last.iter().map(held).collect::<Vec<_>>(), [false, false, true]);
        let ids: Vec<_> = kept.iter().map(|piece| piece.id).collect();
        assert_eq!(board.unwanted(B, &ids), [last[2].id]);
        // Once it ends one, it is known to be as fast, and it goes on with the other.
        last.iter().for_each(|piece| board.done(A, piece.id, ended(0)));
        board.done(B, ids[0], ended(0));
        assert!(board.fill(A, 0.0, later).is_empty());
    }

    #[test]
    fn a_question_goes_to_the_fastest_machine_with_room() {
        let (mut board, now) = pair();
        let open = Job { lanes: 2, warm: true, open: true, ..job(0, None) };
        let number = board.submit(open, now);
        let add = |board: &mut Board, from, count: usize| {
            assert!(board.add(
                number,
                from,
                &(0..count).map(|item| item.to_string()).collect(),
                Vec::new()
            ));
        };
        let after = |seconds, size| {
            let Outcome::Ended { code, output, errors, files, need, .. } = ended(0) else {
                panic!()
            };
            Outcome::Ended { code, output, errors, files, seconds, size, need }
        };
        // Of a machine that nobody knows, one is enough to begin.
        add(&mut board, 0, 2);
        let (first, second) = (load(&mut board, A), load(&mut board, B));
        assert_eq!((first.len(), second.len()), (1, 1));
        assert!(first[0].stays);
        // `b` ended before, but it had much less to do.
        board.done(A, first[0].id, after(2.0, 100.0));
        board.done(B, second[0].id, after(1.0, 30.0));
        add(&mut board, 2, 1);
        assert!(load(&mut board, B).is_empty());
        let held = load(&mut board, A);
        assert_eq!((held.len(), &held[0].command[1][..]), (1, "--on=0"));
        // If `a` is in use by its owner, `b` does not leave it a question.
        board.done(A, held[0].id, after(2.0, 100.0));
        add(&mut board, 3, 1);
        assert!(load(&mut board, B).is_empty());
        board.pause(A, true);
        let held = load(&mut board, B);
        assert_eq!(held.len(), 1);
        board.pause(A, false);
        board.done(B, held[0].id, after(1.0, 30.0));
        add(&mut board, 4, 1);
        assert_eq!(load(&mut board, A).len(), 1);
        // The same said twice is not done twice. `a` has room for one, and `b` helps.
        add(&mut board, 4, 1);
        add(&mut board, 5, 2);
        assert_eq!((load(&mut board, B).len(), load(&mut board, A).len()), (1, 1));
        // Of two that nobody waits for, one was in hand and the other had no machine yet.
        add(&mut board, 7, 1);
        let held: Vec<_> = board.seats[&A].holding.keys().copied().collect();
        board.forget(number, &[held[0].index, 7, 99]);
        assert_eq!(board.unwanted(A, &held), [held[0]]);
        assert!(load(&mut board, A).is_empty());
        board.cancel(number);
        assert!(!board.has(number) && !board.add(number, 8, &Items::default(), Vec::new()));
    }

    #[test]
    fn what_is_long_to_say_goes_little_by_little() {
        let (mut board, now) = pair();
        board.leave(B);
        // Each piece says it twice: in its command, and as its item.
        let long = "x".repeat(MOST_TOLD / 5);
        let items = (0..8).map(|item| format!("{item}{long}")).collect();
        board.submit(Job { lanes: 8, warm: true, items, ..job(0, None) }, now);
        let mut counts = Vec::new();
        while counts.last() != Some(&0) {
            counts.push(board.fill(A, 0.0, now).len());
        }
        assert_eq!(counts, [3, 3, 2, 0]);
        // One that takes long to get there is not taken for dead.
        let (mut board, now) = pair();
        board.leave(B);
        let items = std::iter::once("x".repeat(16 * LEAST_RATE)).collect();
        board.submit(Job { lanes: 8, warm: true, items, ..job(0, None) }, now);
        assert_eq!(board.fill(A, 0.0, now).len(), 1);
        assert!(board.sweep(now + Duration::from_secs(35)).is_empty());
        assert_eq!(board.sweep(now + Duration::from_secs(50)).len(), 1);
    }

    /// What machines that answer so much alone, and so much more for each one beside, do of
    /// what so many ask without a pause, against the most that they can together. The longest
    /// wait too, and what each one did.
    fn asked(
        machines: &[(f64, f64)],
        lanes: usize,
        askers: usize,
        first: f64,
    ) -> (f64, f64, Vec<usize>) {
        let (mut board, start) = (Board::default(), Instant::now());
        let keys: Vec<Key> = (1..=machines.len() as u8).map(|number| Id([number; 32])).collect();
        keys.iter().for_each(|key| board.join(*key, machine("one", "linux"), start));
        let items = (0..keys.len()).map(|item| item.to_string()).collect();
        let open = Job { lanes, warm: true, open: true, items, ..job(0, None) };
        let number = board.submit(open, start);
        let (mut asked, mut time, mut waits) = (keys.len(), 0.0, Vec::new());
        let mut since = vec![0.0; asked];
        // What each one has: the piece, when it was given, and the part that is left of it.
        let mut doing: Vec<Vec<(PieceId, f64, f64)>> = vec![Vec::new(); keys.len()];
        let (mut did, mut warm) = (vec![0; keys.len()], vec![false; keys.len()]);
        let step = 0.02;
        while time < 42.0 {
            let now = start + Duration::from_secs_f64(time);
            while time > 2.0 && asked - waits.len() - keys.len() < askers {
                board.add(number, asked, &std::iter::once("question").collect(), Vec::new());
                since.push(time);
                asked += 1;
            }
            for (at, key) in keys.iter().enumerate() {
                let holding: Vec<PieceId> = doing[at].iter().map(|(id, ..)| *id).collect();
                board.hear(*key, &holding, now);
                for piece in board.fill(*key, 0.0, now) {
                    // The first real one waits for what the program does only once.
                    let hello = piece.id.index < keys.len();
                    let cold = if !hello && !std::mem::replace(&mut warm[at], true) {
                        first / machines[at].0
                    } else {
                        0.0
                    };
                    doing[at].push((piece.id, time, if hello { 0.01 } else { 1.0 + cold }));
                }
                let (alone, more) = machines[at];
                let each = step / (alone + more * doing[at].len().saturating_sub(1) as f64);
                // One that does them in a line has only the first in hand, and the time is the
                // same for the last.
                let line = more >= alone * 0.99;
                let mut left = if line { step / alone } else { 0.0 };
                for (_, _, rest) in &mut doing[at] {
                    let takes = if line { left.min(*rest) } else { each };
                    left -= takes.min(left);
                    *rest -= takes;
                }
                let over: Vec<_> = doing[at].extract_if(.., |(_, _, rest)| *rest <= 1e-9).collect();
                for (id, given, _) in over {
                    let Outcome::Ended { code, output, errors, files, size, need, .. } = ended(0)
                    else {
                        unreachable!()
                    };
                    let seconds = time + step - given;
                    let outcome =
                        Outcome::Ended { code, output, errors, files, size, need, seconds };
                    board.done_at(*key, id, outcome, now);
                    if id.index >= keys.len() {
                        did[at] += 1;
                        waits.push(time - since[id.index]);
                    }
                }
            }
            time += step;
        }
        // The best that so many can have: each one goes where it adds the most.
        let rate = |(alone, more): (f64, f64), count: usize| match count {
            0 => 0.0,
            count => count as f64 / (alone + more * (count - 1) as f64),
        };
        let mut best = vec![0; keys.len()];
        for _ in 0..askers.min(lanes * keys.len()) {
            let adds = |at: usize| rate(machines[at], best[at] + 1) - rate(machines[at], best[at]);
            let free = (0..keys.len()).filter(|at| best[*at] < lanes);
            let at = free.max_by(|one, other| adds(*one).total_cmp(&adds(*other))).unwrap();
            best[at] += 1;
        }
        let most: f64 = (0..keys.len()).map(|at| rate(machines[at], best[at])).sum();
        let longest = waits.iter().copied().fold(0.0, f64::max);
        (waits.len() as f64 / 40.0 / most, longest, did)
    }

    #[test]
    fn machines_that_answer_in_their_own_way_do_almost_all_that_they_can() {
        // One at a time, as many voices do, and all at once, as the chats.
        let line = [(0.44, 0.44), (0.65, 0.65), (0.65, 0.65)];
        let slow = [(0.44, 0.44), (0.65, 0.65), (1.5, 1.5)];
        let wide = [(0.6, 0.03), (0.7, 0.035), (1.0, 0.07)];
        for (name, machines) in [("line", line), ("slow", slow), ("wide", wide)] {
            for askers in [3, 16, 48] {
                let (part, longest, did) = asked(&machines, 64, askers, 0.0);
                assert!(part > 0.8, "{name}, {askers}: {part:.2}, {longest:.1} s, {did:?}");
            }
        }
        // And what each one does only once, in its first question, is not held against it.
        let (part, longest, did) = asked(&line, 64, 16, 5.0);
        assert!(part > 0.8, "{part:.2}, {longest:.1} s, {did:?}");
    }

    #[test]
    fn a_conversation_goes_back_to_the_machine_that_read_it() {
        let (mut board, now) = pair();
        let items = (0..2).map(|item| item.to_string()).collect();
        let open = Job { lanes: 2, warm: true, open: true, items, ..job(0, None) };
        let number = board.submit(open, now);
        for key in [A, B] {
            let first = load(&mut board, key);
            board.done(key, first[0].id, ended(0));
        }
        // `a` is a little faster, and a word takes a hundredth of a second.
        let measure = |board: &mut Board| {
            let work = board.jobs.get_mut(&number).unwrap();
            for (key, seconds) in [(A, 0.010), (B, 0.011)] {
                let known = [Some(seconds); 12];
                work.paces.insert(key, Paces { known, sure: true, ..Paces::default() });
            }
            work.size = 30.0;
        };
        measure(&mut board);
        let say = |said: &[&str]| {
            let messages = said.iter().map(|text| serde_json::json!({ "content": text }));
            Trail::of(&serde_json::json!({ "messages": messages.collect::<Vec<_>>() }))
        };
        let ask = |board: &mut Board, trail| {
            let from = board.jobs[&number].pieces.len();
            let items = std::iter::once("question").collect();
            assert!(board.add(number, from, &items, vec![trail]));
        };
        let long = "word ".repeat(2000);
        board.pause(A, true);
        ask(&mut board, say(&[&long]));
        let held = load(&mut board, B);
        assert_eq!(held.len(), 1);
        board.done(B, held[0].id, ended(0));
        board.pause(A, false);
        measure(&mut board);
        // It goes on where it was, and another one goes to the faster.
        ask(&mut board, say(&["something else"]));
        ask(&mut board, say(&[&long, "answer", "and then?"]));
        let held = load(&mut board, B);
        assert_eq!((held.len(), held[0].id.index), (1, 4));
        assert_eq!(load(&mut board, A).len(), 1);
        // If that one opens another model, it has forgotten it.
        board.done(B, held[0].id, ended(0));
        measure(&mut board);
        board.keeps(B, &[]);
        ask(&mut board, say(&[&long, "answer", "and then?", "more", "why?"]));
        assert!(load(&mut board, B).is_empty());
        assert_eq!(load(&mut board, A).len(), 1);
    }

    #[test]
    fn two_open_jobs_share_the_machines() {
        let (mut board, now) = pair();
        let open = || Job {
            lanes: 2,
            warm: true,
            open: true,
            items: (0..2).map(|item| item.to_string()).collect(),
            ..job(0, None)
        };
        let ask = |board: &mut Board, job, count: usize| {
            let from = board.jobs[&job].pieces.len();
            assert!(board.add(
                job,
                from,
                &(0..count).map(|item| item.to_string()).collect(),
                Vec::new()
            ));
        };
        let jobs = |pieces: &[Piece]| pieces.iter().map(|piece| piece.id.job).collect::<Vec<_>>();
        let (one, other) = (board.submit(open(), now), board.submit(open(), now));
        // Each machine opens both, and one that is quick does not do it for the slow one.
        for job in [one, other] {
            let first = load(&mut board, A);
            assert_eq!(jobs(&first), [job]);
            board.done(A, first[0].id, ended(0));
        }
        assert!(load(&mut board, A).is_empty());
        for job in [one, other] {
            let first = load(&mut board, B);
            assert_eq!(jobs(&first), [job]);
            board.done(B, first[0].id, ended(0));
        }
        // Both have the other open. One changes, and the next question goes to it.
        for work in board.jobs.values_mut() {
            work.opening = Some(3.0);
        }
        ask(&mut board, one, 1);
        let held = load(&mut board, A);
        assert_eq!(jobs(&held), [one]);
        ask(&mut board, other, 1);
        assert!(load(&mut board, A).is_empty());
        let beside = load(&mut board, B);
        assert_eq!(jobs(&beside), [other]);
        board.done(A, held[0].id, ended(0));
        board.done(B, beside[0].id, ended(0));
        ask(&mut board, one, 1);
        assert!(load(&mut board, B).is_empty());
        let held = load(&mut board, A);
        assert_eq!(jobs(&held), [one]);
        // With one machine, the one that is asked without a pause leaves it to the other.
        board.pause(B, true);
        ask(&mut board, other, 1);
        ask(&mut board, one, 2);
        let beside = load(&mut board, A);
        assert_eq!(jobs(&beside), [one]);
        let long = Duration::from_secs(13);
        board.jobs.get_mut(&other).unwrap().ignored = Instant::now().checked_sub(long);
        board.done(A, held[0].id, ended(0));
        assert!(load(&mut board, A).is_empty());
        board.done(A, beside[0].id, ended(0));
        assert_eq!(jobs(&load(&mut board, A)), [other]);
    }

    #[test]
    fn a_machine_with_two_open_jobs_does_both_at_once() {
        let (mut board, now) = pair();
        board.pause(B, true);
        let open = || Job {
            lanes: 2,
            warm: true,
            open: true,
            items: std::iter::once("first").collect(),
            ..job(0, None)
        };
        let (one, other) = (board.submit(open(), now), board.submit(open(), now));
        let ask = |board: &mut Board, job, from| {
            let items = (0..2).map(|item| item.to_string()).collect();
            assert!(board.add(job, from, &items, Vec::new()));
        };
        let jobs = |pieces: &[Piece]| pieces.iter().map(|piece| piece.id.job).collect::<Vec<_>>();
        let first = load(&mut board, A);
        board.done(A, first[0].id, ended(0));
        ask(&mut board, one, 1);
        // While it opens one, the other could be closed to make room.
        let held = load(&mut board, A);
        assert_eq!(jobs(&held), [one, one]);
        held.iter().for_each(|piece| board.done(A, piece.id, ended(0)));
        let first = load(&mut board, A);
        board.keeps(A, &[one, other]);
        ask(&mut board, one, 3);
        assert_eq!((jobs(&first), load(&mut board, A).len()), (vec![other], 0));
        board.done(A, first[0].id, ended(0));
        ask(&mut board, other, 1);
        assert_eq!(jobs(&load(&mut board, A)), [one, one, other, other]);
        assert_eq!(board.seats[&A].opened, [one, other]);
    }

    #[test]
    fn a_first_piece_that_fails_is_not_for_another_machine() {
        let (mut board, now) = pair();
        let items = (0..2).map(|item| item.to_string()).collect();
        let open = Job { lanes: 2, warm: true, open: true, items, ..job(0, None) };
        let number = board.submit(open, now);
        let (first, second) = (load(&mut board, A), load(&mut board, B));
        board.done(A, first[0].id, Outcome::Unable("it has no server".into()));
        board.done(B, second[0].id, ended(0));
        let results = results(&mut board, number, now);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].result.as_ref().unwrap_err(), "it has no server");
        assert!(results[1].result.is_ok());
    }

    #[test]
    fn a_machine_that_slows_down_when_it_is_full_is_known_by_then() {
        let mut paces = Paces::default();
        assert_eq!(paces.with(1), f64::INFINITY);
        paces.note(1, 1.0);
        assert_eq!((paces.with(1), paces.with(4)), (1.0, SLOWER * SLOWER));
        paces.note(5, 9.0);
        assert_eq!((paces.with(1), paces.with(7)), (1.0, 9.0));
        // It goes more than twice as slow each time: they wait for each other.
        assert!((paces.with(2) - 2.0).abs() < 1e-9);
        paces.known[2] = Some(1.0);
        assert_eq!((paces.with(2), paces.with(16)), (1.0, 1.0));
        paces.known[2] = Some(9.0);
        assert!(paces.with(1 << 20) > 9.0);
    }

    #[test]
    fn a_machine_is_not_slow_for_ever_because_it_began_slowly() {
        let (start, mut paces) = (Instant::now(), Paces::default());
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut end = |began, ended| {
            let took = Duration::from_secs(ended - began);
            paces.end(1, took.as_secs_f64(), took, at(ended));
            (paces.with(1), paces.doubts(at(ended)), paces.doubts(at(ended + 100)))
        };
        // The second one had begun with the first, and waited for the same.
        assert_eq!(end(0, 20), (20.0, true, true));
        assert_eq!(end(1, 21), (20.0, true, true));
        assert_eq!(end(21, 22), (1.0, false, true));
        assert_eq!(end(22, 26), (1.75, false, false));
        // A long time after, only what it takes now.
        assert_eq!(end(1000, 1002), (2.0, false, false));
    }

    const GIB: u64 = 1 << 30;

    /// A board with one job, of pieces to be measured.
    fn measured(items: usize) -> (Board, Instant, u64) {
        let (mut board, now) = pair();
        let number = board.submit(Job { measured: true, ..job(items, None) }, now);
        (board, now, number)
    }

    fn using(cores: f64, memory: u64, code: i32) -> Outcome {
        let Outcome::Ended { output, errors, files, seconds, .. } = ended(code) else { panic!() };
        let need = Some(Need { cores, memory, card: false });
        Outcome::Ended { code, output, errors, files, seconds, size: 1.0, need }
    }

    /// Gives a machine all that it can start, and returns it.
    fn load(board: &mut Board, key: Key) -> Vec<Piece> {
        std::iter::from_fn(|| next(board, key)).collect()
    }

    #[test]
    fn the_first_piece_says_how_many_fit() {
        let (mut board, _, number) = measured(100);
        let first = load(&mut board, A);
        assert_eq!((first.len(), first[0].threads, first[0].measured), (1, 8, true));
        // One that says nothing is no reason to start more.
        board.done(A, first[0].id, ended(0));
        let second = load(&mut board, A);
        assert_eq!((second.len(), second[0].threads, second[0].measured), (1, 8, true));
        // It goes on, and what it uses is already known.
        board.need(A, number, Need { cores: 2.1, memory: GIB, card: false });
        let others = load(&mut board, A);
        assert_eq!((others.len(), others[0].threads, others[0].measured), (3, 2, false));
        assert_eq!(others[0].memory, GIB);
        // Another machine sees it for itself.
        assert_eq!(load(&mut board, B).len(), 1);
    }

    #[test]
    fn no_more_pieces_than_the_memory_or_the_card_can_take() {
        let (mut board, _, number) = measured(100);
        board.tune(A, None, 7 * GIB);
        let first = load(&mut board, A)[0].id;
        board.done(A, first, using(1.0, 2 * GIB, 0));
        assert_eq!(load(&mut board, A).len(), 3);
        // Somebody opened something, and then closed it.
        board.tune(A, None, GIB);
        assert_eq!(load(&mut board, A).len(), 0);
        board.tune(A, None, 11 * GIB);
        assert_eq!(load(&mut board, A).len(), 2);
        let first = load(&mut board, B)[0].id;
        board.need(B, number, Need { cores: 1.0, memory: GIB, card: true });
        assert_eq!(load(&mut board, B).len(), 0);
        board.done(B, first, using(1.0, GIB, 0));
        assert_eq!(load(&mut board, B).len(), 1);
    }

    #[test]
    fn a_piece_does_not_go_where_it_does_not_fit() {
        let (mut board, now) = pair();
        let small = Machine { run: 2, memory: 4 * GIB, ..machine("b", "linux") };
        board.join(B, small, now);
        let number = board.submit(Job { measured: true, ..job(3, None) }, now);
        let first = load(&mut board, A)[0].id;
        board.done(A, first, using(8.0, 6 * GIB, 0));
        assert_eq!(load(&mut board, B).len(), 0);
        board.leave(A);
        board.sweep(now);
        let finished = results(&mut board, number, now);
        let reason = finished.last().unwrap().result.as_ref().unwrap_err();
        assert!(reason.contains("it takes 6.0 GiB of memory, and it can lend 4.0"), "{reason}");
    }

    #[test]
    fn a_piece_without_memory_is_not_to_blame() {
        let (mut board, now, number) = measured(9);
        let first = load(&mut board, A)[0].id;
        board.done(A, first, using(1.0, GIB, 0));
        board.tune(A, None, 8 * GIB);
        let held = load(&mut board, A);
        assert_eq!(held.len(), 8);
        // They grew. As many as fit now go on, and the one that was stopped waits.
        let last = held[7].id;
        board.done(A, last, Outcome::Squeezed { memory: 2 * GIB, alone: false });
        for piece in &held[..4] {
            assert_eq!(load(&mut board, A).len(), 0);
            board.done(A, piece.id, using(1.0, 2 * GIB, 0));
        }
        assert_eq!(load(&mut board, A)[0].id, last);
        // Not even alone: another machine does it, and it is still its first try.
        board.done(A, last, Outcome::Squeezed { memory: 9 * GIB, alone: true });
        assert_eq!(load(&mut board, A).len(), 0);
        let again = load(&mut board, B)[0].id;
        assert_eq!(again, last);
        board.done(B, again, ended(0));
        let finished = results(&mut board, number, now);
        assert_eq!((finished.last().unwrap().index, finished.last().unwrap().tries), (8, 1));
    }

    #[test]
    fn cards_that_do_not_round_the_same_are_told_once() {
        let notes = |bf16: [Option<bool>; 2], warm| {
            let (mut board, now) = pair();
            for (key, bf16) in [A, B].into_iter().zip(bf16) {
                board.seats.get_mut(&key).unwrap().machine.bf16 = bf16;
            }
            let number = board.submit(Job { warm, ..job(4, None) }, now);
            for key in [A, B, A] {
                board.need(key, number, Need { card: true, ..Need::default() });
            }
            (board.notes(number), board.notes(number).len())
        };
        let (told, again) = notes([Some(true), Some(false)], false);
        assert!(told.len() == 1 && told[0].starts_with("the cards of a calculate"), "{told:?}");
        assert_eq!(again, 0);
        for (bf16, warm) in [([Some(true); 2], false), ([Some(true), None], false)] {
            assert!(notes(bf16, warm).0.is_empty());
        }
        assert!(notes([Some(true), Some(false)], true).0.is_empty());
    }

    #[test]
    fn a_machine_without_memory_for_a_moment_comes_back() {
        let (mut board, mut now) = pair();
        let items = (0..2).map(|item| item.to_string()).collect();
        let open = Job { lanes: 4, warm: true, open: true, items, ..job(0, None) };
        let number = board.submit(open, now);
        for key in [A, B] {
            let first = load(&mut board, key);
            board.done(key, first[0].id, ended(0));
        }
        board.pause(B, true);
        let mut asked = 2;
        for (rest, notes) in [(60, 1), (120, 1)] {
            let items = (0..3).map(|item| item.to_string()).collect();
            assert!(board.add(number, asked, &items, Vec::new()));
            asked += 3;
            let held = load(&mut board, A);
            assert!(held.len() > 1);
            for piece in &held {
                let outcome = Outcome::Squeezed { memory: GIB, alone: true };
                board.done_at(A, piece.id, outcome, now);
            }
            assert_eq!(board.notes(number).len(), notes);
            let stay = |board: &mut Board, now| {
                for key in [A, B] {
                    board.hear(key, &[], now);
                }
                board.sweep(now);
            };
            stay(&mut board, now + Duration::from_secs(rest - 1));
            assert!(load(&mut board, A).is_empty());
            now += Duration::from_secs(rest + 1);
            stay(&mut board, now);
        }
        assert!(!load(&mut board, A).is_empty());
    }

    #[test]
    fn a_failure_in_company_is_tried_again_for_free_with_less_of_it() {
        let (mut board, now, number) = measured(30);
        board.leave(B);
        let first = load(&mut board, A)[0].id;
        board.done(A, first, using(1.0, GIB, 0));
        let held = load(&mut board, A);
        board.done(A, held[0].id, using(1.0, GIB, 1));
        for (position, piece) in held[1..].iter().enumerate() {
            board.done(A, piece.id, using(1.0, GIB, 0));
            let given = load(&mut board, A);
            // Half of the eight, and the one that failed is the first.
            assert_eq!(given.len(), usize::from(position >= 3), "{position}");
            if position == 3 {
                assert_eq!(given[0].id, held[0].id);
                break;
            }
        }
        // It fails again: it was the piece, and the machine may do eight as before.
        board.done(A, held[0].id, using(1.0, GIB, 1));
        assert_eq!(load(&mut board, A).len(), 5);
        let finished = results(&mut board, number, now);
        assert!(finished.iter().all(|one| one.index != held[0].id.index));
    }

    #[test]
    fn many_failures_of_one_moment_count_as_one_and_are_forgotten() {
        let (mut board, _, number) = measured(200);
        board.leave(B);
        let first = load(&mut board, A)[0].id;
        board.done(A, first, using(1.0, 0, 0));
        for piece in &load(&mut board, A)[..4] {
            board.done(A, piece.id, using(1.0, 0, 1));
        }
        assert_eq!(board.jobs[&number].most[&A], (4, 0));
        for _ in 0..200 {
            let held = board.seats[&A].holding.keys().next().copied();
            held.into_iter().for_each(|id| board.done(A, id, using(1.0, 0, 0)));
            load(&mut board, A);
        }
        assert!(board.jobs[&number].most[&A].0 >= 8);
    }

    /// A board with a range to share out, whose pieces take one thread.
    fn range(count: u64) -> (Board, Instant, u64) {
        let (mut board, now) = pair();
        let command = ["work", "{from}", "{to}"].map(Into::into).to_vec();
        let split = Some(Span { from: 0, to: count });
        let number = board.submit(Job { command, split, ..job(0, Some(1)) }, now);
        (board, now, number)
    }

    fn took(seconds: f64) -> Outcome {
        let Outcome::Ended { code, output, errors, files, need, .. } = ended(0) else { panic!() };
        Outcome::Ended { code, output, errors, files, seconds, size: 1.0, need }
    }

    /// The numbers that a piece was told to do.
    fn numbers(piece: &Piece) -> Span {
        let [from, to] = [1, 2].map(|at| piece.command[at].parse::<u64>().unwrap());
        Span { from, to: to + 1 }
    }

    #[test]
    fn a_range_is_done_whole_and_once_even_if_a_machine_dies() {
        let count = 1_000_000;
        let (mut board, now, number) = range(count);
        // B is a hundred times slower, and goes away with its pieces in the middle.
        let speeds = [(A, 1e4), (B, 1e2)];
        let mut late = Vec::new();
        for turn in 0.. {
            assert!(turn < 1000);
            let mut given = 0;
            for (key, speed) in speeds {
                let pieces = if key == B && turn == 6 { Vec::new() } else { load(&mut board, key) };
                given += pieces.len();
                if key == B && turn == 5 {
                    board.leave(B);
                    late = pieces;
                    continue;
                }
                for piece in pieces {
                    let seconds = numbers(&piece).count() as f64 / speed;
                    assert!(seconds < 40.0, "{seconds}");
                    board.done(key, piece.id, took(seconds));
                }
            }
            if turn == 8 {
                // It comes back with what others have done since then, in other pieces.
                late.drain(..).for_each(|piece| board.done(B, piece.id, took(1.0)));
            }
            if given == 0 {
                break;
            }
        }
        let mut finished = results(&mut board, number, now);
        assert_eq!(board.watch(number, 0, now).unwrap().2, finished.len());
        finished.sort_by_key(|one| one.place().from);
        let end = finished.iter().fold(0, |next, one| {
            assert_eq!(one.place().from, next);
            one.place().to
        });
        assert_eq!(end, count);
    }

    #[test]
    fn what_a_fast_machine_leaves_is_cut_for_a_slow_one() {
        let (mut board, ..) = range(1 << 40);
        for turn in 0..8 {
            for (key, speed) in [(A, 1e6), (B, 1e3)] {
                for piece in load(&mut board, key) {
                    let count = numbers(&piece).count();
                    assert!(turn < 7 || key == B || count > 1_000_000);
                    board.done(key, piece.id, took(count as f64 / speed));
                }
            }
        }
        let lost = load(&mut board, A);
        board.leave(A);
        let first = numbers(&load(&mut board, B)[0]);
        assert_eq!(first.from, numbers(&lost[0]).from);
        assert!(first.count() < 10_000, "{first}");
    }

    fn said(text: &str) -> Outcome {
        let Outcome::Ended { code, errors, files, seconds, need, .. } = ended(0) else { panic!() };
        Outcome::Ended {
            code,
            output: Printed::Text(text.into()),
            errors,
            files,
            seconds,
            size: 1.0,
            need,
        }
    }

    /// Two pieces that two machines have to do, one after another.
    fn checked() -> (Board, Instant, u64) {
        let (mut board, now) = pair();
        let number = board.submit(Job { check: 1.0, retries: 0, ..job(2, None) }, now);
        (board, now, number)
    }

    #[test]
    fn a_piece_to_check_is_done_by_two_machines() {
        let (mut board, now, number) = checked();
        let first = next(&mut board, A).unwrap();
        board.done(A, first.id, said("7"));
        assert!(results(&mut board, number, now).is_empty());
        // It does not check itself, even if there is nothing else to do.
        let second = next(&mut board, A).unwrap();
        assert_ne!(second.id, first.id);
        board.done(A, second.id, said("8"));
        assert!(next(&mut board, A).is_none());
        for _ in 0..2 {
            let piece = next(&mut board, B).unwrap();
            board.done(B, piece.id, said(if piece.id == first.id { "7" } else { "8" }));
        }
        let finished = results(&mut board, number, now);
        assert_eq!(finished.len(), 2);
        let checked = Checked { by: Some("b".into()), wrong: Vec::new() };
        assert!(finished.iter().all(|one| one.checked.as_ref() == Some(&checked)));
        assert!(finished.iter().all(|one| one.host.as_deref() == Some("a") && one.tries == 0));
    }

    #[test]
    fn a_third_machine_says_which_one_is_wrong_and_it_gets_no_more() {
        let (mut board, now, number) = checked();
        let c = Id([3; 32]);
        board.join(c, machine("c", "linux"), now);
        let first = next(&mut board, A).unwrap();
        board.done(A, first.id, said("6"));
        assert_eq!(next(&mut board, B).unwrap().id, first.id);
        board.done(B, first.id, said("7"));
        assert_ne!(next(&mut board, A).unwrap().id, first.id);
        assert_eq!(next(&mut board, c).unwrap().id, first.id);
        board.done(c, first.id, said("7"));
        let finished = results(&mut board, number, now);
        assert_eq!(finished[0].host.as_deref(), Some("b"));
        let expected = Checked { by: Some("c".into()), wrong: vec!["a".into()] };
        assert_eq!(finished[0].checked, Some(expected));
        board.leave(A);
        board.join(A, machine("a", "linux"), now);
        assert!(next(&mut board, A).is_none());
        assert!(next(&mut board, B).is_some());
    }

    #[test]
    fn two_machines_that_do_not_agree_try_once_more() {
        // Who gave each answer, and what comes of them.
        for (last, right) in [("6", false), ("7", true)] {
            let (mut board, now, number) = checked();
            let id = next(&mut board, A).unwrap().id;
            board.done(A, id, said("6"));
            assert_eq!(next(&mut board, B).unwrap().id, id);
            board.done(B, id, said("7"));
            assert_eq!(next(&mut board, A).unwrap().id, id);
            board.done(A, id, said(last));
            if !right {
                assert_eq!(next(&mut board, B).unwrap().id, id);
                board.done(B, id, said("7"));
            }
            let finished = results(&mut board, number, now);
            assert_eq!((finished.len(), finished[0].result.is_ok()), (1, right));
        }
    }

    #[test]
    fn without_another_machine_nothing_waits_for_it() {
        let (mut board, now, number) = checked();
        let id = next(&mut board, A).unwrap().id;
        board.done(A, id, said("7"));
        assert!(results(&mut board, number, now).is_empty());
        board.leave(B);
        board.sweep(now);
        let finished = results(&mut board, number, now);
        assert!(finished[0].result.is_ok());
        assert_eq!(finished[0].checked, Some(Checked::default()));
    }

    #[test]
    fn a_part_of_a_range_is_done_twice_and_nobody_waits_long() {
        let (mut board, now) = pair();
        let command = ["work", "{from}", "{to}"].map(Into::into).to_vec();
        let count = 300_000_000;
        let split = Some(Span { from: 0, to: count });
        let check = 0.05;
        let number = board.submit(Job { command, split, check, ..job(0, Some(8)) }, now);
        // One is ten times faster than the other.
        let speeds = [(A, 1e6), (B, 1e5)];
        let (mut free, mut hands) = ([0.0f64; 2], [None, None]);
        let (mut time, mut twice, mut done) = (0.0, HashMap::<usize, u64>::new(), 0);
        loop {
            for (at, (key, speed)) in speeds.into_iter().enumerate() {
                if hands[at].is_none()
                    && let Some(piece) = next(&mut board, key)
                {
                    let seconds = numbers(&piece).count() as f64 / speed;
                    assert!(seconds < 31.0, "{seconds}");
                    free[at] = time + seconds;
                    hands[at] = Some((piece, seconds));
                }
            }
            let busy = (0..2).filter(|&at| hands[at].is_some());
            let Some(at) = busy.min_by(|&one, &two| free[one].total_cmp(&free[two])) else { break };
            time = free[at];
            let (piece, seconds) = hands[at].take().unwrap();
            *twice.entry(piece.id.index).or_default() += 1;
            done += numbers(&piece).count();
            board.done(speeds[at].0, piece.id, took(seconds));
        }
        let finished = results(&mut board, number, now);
        assert_eq!(finished.iter().map(|one| one.place().count()).sum::<u64>(), count);
        let again = (done - count) as f64 / count as f64;
        assert!((0.03..0.07).contains(&again), "{again}");
        let best = done as f64 / 1.1e6;
        assert!(time < best * 1.1, "{time} s, and it could be {best}");
    }

    #[test]
    fn the_last_piece_that_came_back_is_not_crumbled() {
        let (mut board, now, number) = range(1000);
        let held = load(&mut board, A);
        held[1..].iter().for_each(|piece| board.done(A, piece.id, took(0.001)));
        let work = board.jobs.get_mut(&number).unwrap();
        work.slicer.as_mut().unwrap().take(u64::MAX);
        work.spans[held[0].id.index] = Span { from: 0, to: 993 };
        board.leave(B);
        board.hear(A, &[], now);
        let mut pieces = 0;
        while let Some(piece) = next(&mut board, A) {
            board.done(A, piece.id, took(numbers(&piece).count() as f64 / 1000.0));
            pieces += 1;
        }
        assert!(pieces < 60, "{pieces}");
    }

    #[test]
    fn a_range_that_nobody_can_do_ends() {
        let (mut board, now, number) = range(100);
        for key in [A, B] {
            for piece in load(&mut board, key) {
                board.done(key, piece.id, Outcome::Unable("no".into()));
            }
        }
        let finished = results(&mut board, number, now);
        assert_eq!(finished.iter().map(|one| one.place().count()).sum::<u64>(), 100);
        assert!(finished.iter().all(|one| one.result.is_err()));
    }

    #[test]
    fn work_of_a_machine_that_goes_silent_is_done_by_another() {
        let (mut board, now) = pair();
        let number = board.submit(job(2, None), now);
        let lost = next(&mut board, A).unwrap().id;
        let kept = next(&mut board, B).unwrap().id;
        let later = now + GONE + Duration::from_secs(1);
        assert!(board.hear(B, &[kept], later));
        board.watch(number, 0, later).unwrap();
        assert_eq!(board.sweep(later)[0].1.host, "a");
        board.done(B, kept, ended(0));
        let again = next(&mut board, B).unwrap().id;
        assert_eq!(again, lost);
        board.done(B, again, ended(0));
        assert_eq!(results(&mut board, number, later).len(), 2);
    }

    #[test]
    fn a_machine_that_comes_back_goes_on_with_what_it_was_doing() {
        for taken in [false, true] {
            let (mut board, now) = pair();
            let number = board.submit(job(1, None), now);
            let id = next(&mut board, A).unwrap().id;
            let later = now + GONE + Duration::from_secs(1);
            assert!(board.hear(B, &[], later));
            board.watch(number, 0, later).unwrap();
            assert_eq!(board.sweep(later).len(), 1);
            if taken {
                assert_eq!(next(&mut board, B).unwrap().id, id);
            }
            assert!(!board.hear(A, &[id], later));
            board.join(A, machine("a", "linux"), later);
            assert!(board.hear(A, &[id], later));
            assert!(board.unwanted(A, &[id]).is_empty());
            // The copy began later, and nobody else gets one.
            assert!(!taken || board.unwanted(B, &[id]) == [id]);
            assert!(board.hear(B, &[], later));
            assert!(next(&mut board, B).is_none());
            board.done(A, id, ended(0));
            let finished = results(&mut board, number, later);
            assert_eq!((finished.len(), finished[0].host.as_deref()), (1, Some("a")));
        }
    }

    #[test]
    fn what_only_one_machine_can_do_waits_for_it() {
        let (mut board, now) = pair();
        let number = board.submit(Job { hosts: vec!["a".into()], ..job(1, None) }, now);
        let id = next(&mut board, A).unwrap().id;
        let mut later = now + GONE + Duration::from_secs(1);
        assert!(board.hear(B, &[], later));
        assert_eq!(board.sweep(later).len(), 1);
        assert!(results(&mut board, number, later).is_empty());
        later += AWAY - Duration::from_secs(1);
        assert!(board.hear(B, &[], later));
        board.sweep(later);
        assert!(results(&mut board, number, later).is_empty());
        board.join(A, machine("a", "linux"), later);
        assert!(board.hear(A, &[id], later) && board.unwanted(A, &[id]).is_empty());
        // Gone again, and for good.
        later += GONE + Duration::from_secs(1);
        assert!(board.hear(B, &[], later));
        board.sweep(later);
        assert!(results(&mut board, number, later).is_empty());
        later += AWAY;
        assert!(board.hear(B, &[], later));
        board.sweep(later);
        assert!(results(&mut board, number, later)[0].result.is_err());
    }

    #[test]
    fn a_machine_that_started_again_has_nothing_to_go_on_with() {
        let (mut board, now) = pair();
        let number = board.submit(job(1, None), now);
        let id = next(&mut board, A).unwrap().id;
        let later = now + GONE + Duration::from_secs(1);
        board.watch(number, 0, later).unwrap();
        board.sweep(later);
        board.join(A, Machine { run: 2, ..machine("a", "linux") }, later);
        assert!(board.hear(A, &[id], later));
        assert_eq!(board.unwanted(A, &[id]), [id]);
    }

    #[test]
    fn a_broken_connection_is_noticed_sooner_unless_it_calls_again() {
        let (mut board, now) = pair();
        board.hung_up(A, now);
        board.hung_up(B, now);
        assert!(board.sweep(now + RETURN).is_empty());
        assert!(board.hear(B, &[], now + RETURN));
        let gone = board.sweep(now + RETURN + Duration::from_millis(1));
        assert_eq!(gone.iter().map(|(key, _)| *key).collect::<Vec<_>>(), [A]);
    }

    #[test]
    fn a_result_counts_once_even_if_the_lost_machine_comes_back_with_it() {
        let (mut board, now) = pair();
        let number = board.submit(job(1, None), now);
        let id = next(&mut board, A).unwrap().id;
        board.leave(A);
        assert_eq!(next(&mut board, B).unwrap().id, id);
        board.join(A, machine("a", "linux"), now);
        board.done(A, id, ended(0));
        // Whoever still does it is told to stop.
        assert_eq!(board.unwanted(B, &[id]), [id]);
        board.done(B, id, ended(0));
        assert_eq!(results(&mut board, number, now).len(), 1);
    }

    #[test]
    fn a_machine_is_not_told_to_drop_what_it_has_just_ended() {
        let (mut board, now) = pair();
        board.submit(job(2, Some(1)), now);
        let id = next(&mut board, A).unwrap().id;
        board.done(A, id, ended(0));
        assert_eq!(board.unwanted(A, &[id]), []);
        // Once it has forgotten the piece, so does the board.
        board.hear(A, &[], now);
        assert_eq!(board.unwanted(A, &[id]), [id]);
    }

    #[test]
    fn a_failure_is_tried_again_on_another_machine() {
        let (mut board, now) = pair();
        let number = board.submit(job(1, None), now);
        let id = next(&mut board, A).unwrap().id;
        board.done(A, id, ended(1));
        assert!(next(&mut board, A).is_none());
        assert_eq!(next(&mut board, B).unwrap().id, id);
        board.done(B, id, ended(1));
        let finished = &results(&mut board, number, now)[0];
        assert_eq!((finished.tries, finished.host.as_deref()), (2, Some("b")));
    }

    #[test]
    fn alone_a_machine_tries_again_what_it_failed() {
        let (mut board, now) = pair();
        board.leave(B);
        board.submit(job(1, None), now);
        let id = next(&mut board, A).unwrap().id;
        board.done(A, id, ended(1));
        assert_eq!(next(&mut board, A).unwrap().id, id);
    }

    #[test]
    fn says_why_when_no_machine_can_do_it() {
        let (mut board, now) = pair();
        let mut linux = job(3, Some(1));
        linux.os = Some("linux".into());
        let number = board.submit(linux, now);
        assert!(next(&mut board, B).is_none());
        let id = next(&mut board, A).unwrap().id;
        board.done(A, id, Outcome::Unable("there is no blender".into()));
        let finished = results(&mut board, number, now);
        assert_eq!(finished.len(), 3);
        let reason = finished[0].result.as_ref().unwrap_err();
        assert!(reason.contains("a: there is no blender"), "{reason}");
        assert!(reason.contains("b: it runs windows"), "{reason}");
    }

    #[test]
    fn a_job_may_ask_for_some_machines() {
        let (mut board, now) = pair();
        let number = board.submit(Job { hosts: vec!["b".into()], ..job(2, None) }, now);
        assert!(next(&mut board, A).is_none());
        assert!(next(&mut board, B).is_some());
        board.leave(B);
        board.sweep(now);
        let finished = results(&mut board, number, now);
        let reason = finished[0].result.as_ref().unwrap_err();
        assert!(reason.contains("a: it was not asked for"), "{reason}");
    }

    #[test]
    fn only_the_same_version_of_a_program_will_do() {
        let (mut board, now) = pair();
        let with = |run, versions: &[&str]| {
            let versions = versions.iter().map(|version| version.to_string()).collect();
            let programs = BTreeMap::from([("blender".into(), versions)]);
            Machine { run, programs, ..machine("a", "linux") }
        };
        let mut render = job(2, None);
        render.program = Some(Program { name: "blender".into(), version: "5.3.0".into() });
        board.join(A, with(2, &["5.3.0", "5.3.1"]), now);
        board.submit(render.clone(), now);
        assert!(next(&mut board, B).is_none());
        assert_eq!(next(&mut board, A).unwrap().program, render.program);
        board.join(A, with(3, &["5.3.1"]), now);
        let number = board.submit(render, now);
        board.sweep(now);
        let finished = results(&mut board, number, now);
        let reason = finished[0].result.as_ref().unwrap_err();
        assert!(reason.contains("a: it has blender 5.3.1; b: it has no blender"), "{reason}");
    }

    #[test]
    fn a_piece_that_takes_machines_down_is_stopped() {
        let (mut board, now) = pair();
        let number = board.submit(job(1, None), now);
        for _ in 0..MOST_LOSSES {
            board.join(A, machine("a", "linux"), now);
            next(&mut board, A).unwrap();
            board.leave(A);
        }
        assert!(results(&mut board, number, now)[0].result.is_err());
        assert!(next(&mut board, B).is_none());
    }

    #[test]
    fn an_answer_that_never_arrived_is_not_a_loss() {
        let (mut board, now) = pair();
        board.submit(job(1, None), now);
        for _ in 0..MOST_LOSSES * 2 {
            let id = next(&mut board, A).unwrap().id;
            assert!(board.hear(A, &[], now));
            assert_eq!(next(&mut board, B).unwrap().id, id);
            assert!(board.hear(B, &[], now));
        }
    }

    #[test]
    fn a_restart_gives_its_work_back_and_a_new_connection_does_not() {
        let (mut board, now) = pair();
        board.submit(job(1, None), now);
        let id = next(&mut board, A).unwrap().id;
        board.join(A, machine("a", "linux"), now);
        assert!(next(&mut board, B).is_none());
        board.join(A, Machine { run: 2, ..machine("a", "linux") }, now);
        assert_eq!(next(&mut board, B).unwrap().id, id);
    }

    /// A board where each machine has done one piece, in these seconds.
    fn paced(items: usize, seconds: [f64; 2]) -> (Board, Instant, u64) {
        let (mut board, now) = pair();
        let number = board.submit(job(items + 2, Some(1)), now);
        for (key, seconds) in [A, B].into_iter().zip(seconds) {
            let id = next(&mut board, key).unwrap().id;
            let Outcome::Ended { code, output, errors, files, need, .. } = ended(0) else {
                panic!()
            };
            board.done(
                key,
                id,
                Outcome::Ended { code, output, errors, files, seconds, size: 1.0, need },
            );
        }
        (board, now, number)
    }

    #[test]
    fn a_far_machine_gets_short_pieces_before_it_needs_them() {
        let (mut board, ..) = paced(10_000, [0.01, 0.01]);
        // In three trips of 20 ms, each of its 8 threads does 6.
        assert_eq!(board.fill(A, 0.02, Instant::now()).len(), 8 + 48);
        // It has enough until half of them are gone.
        assert_eq!(board.fill(A, 0.02, Instant::now()).len(), 0);
        // One that is near only needs what hides its trip.
        assert_eq!(board.fill(B, 0.0001, Instant::now()).len(), 8 + 1);
        let (mut board, ..) = paced(10_000, [10.0, 10.0]);
        assert_eq!(board.fill(A, 0.02, Instant::now()).len(), 8);
    }

    #[test]
    fn the_last_pieces_wait_for_nobody_slow() {
        // The fast one does the 40 in 5 turns of 0.1 s. The slow one needs 10 s for one.
        let (mut board, ..) = paced(40, [10.0, 0.1]);
        assert_eq!(board.fill(A, 0.1, Instant::now()).len(), 8);
        // Nobody takes more than its part of what is left.
        let (mut board, ..) = paced(480, [0.01, 0.01]);
        assert_eq!(board.fill(A, 1.0, Instant::now()).len(), 8 + 236);
        assert_eq!(board.fill(B, 1.0, Instant::now()).len(), 8 + 114);
    }

    #[test]
    fn a_slow_machine_leaves_the_end_to_the_fast_ones() {
        // Each of the 8 threads of A does a piece in 1 s, and those of B in 10 s.
        let (mut board, ..) = paced(100, [1.0, 10.0]);
        assert_eq!(board.fill(A, 0.0, Instant::now()).len(), 8);
        // A needs 12 s for the 92 left and its own: B can help.
        assert_eq!(board.fill(B, 0.0, Instant::now()).len(), 8);
        let (mut board, ..) = paced(60, [1.0, 10.0]);
        assert_eq!(board.fill(A, 0.0, Instant::now()).len(), 8);
        assert_eq!(board.fill(B, 0.0, Instant::now()).len(), 0);
        // If A goes away, B does them all the same.
        board.leave(A);
        assert_eq!(board.fill(B, 0.0, Instant::now()).len(), 8);
        // And it does not wait for one that is not in this job.
        let (mut board, ..) = paced(60, [1.0, 10.0]);
        assert_eq!(board.fill(B, 0.0, Instant::now()).len(), 8);
    }

    #[test]
    fn what_was_only_waiting_is_not_to_blame() {
        let (mut board, now, number) = paced(100, [0.01, 0.01]);
        board.leave(B);
        for _ in 0..MOST_LOSSES {
            board.join(A, machine("a", "linux"), now);
            let pieces = board.fill(A, 0.02, Instant::now());
            assert_eq!((pieces.len(), pieces[0].id.index), (8 + 48, 2));
            board.leave(A);
        }
        // Only those that had started, each time.
        let lost: Vec<_> =
            results(&mut board, number, now)[2..].iter().map(|one| one.index).collect();
        assert_eq!(lost, (2..10).rev().collect::<Vec<_>>());
    }

    #[test]
    fn what_was_seen_is_forgotten_but_not_its_files() {
        let (mut board, now) = pair();
        let number = board.submit(job(3, Some(1)), now);
        for byte in 1..=3 {
            let id = next(&mut board, A).unwrap().id;
            let blob = Blob { hash: Id([byte; 32]), size: 1 };
            let nothing = || Printed::Text(String::new());
            let output = if byte == 1 { Printed::Stored(blob.clone()) } else { nothing() };
            let files = if byte == 1 { vec![] } else { vec![Named { name: "a".into(), blob }] };
            let outcome = Outcome::Ended {
                code: 0,
                output,
                errors: nothing(),
                files,
                seconds: 1.0,
                size: 1.0,
                need: None,
            };
            board.done(A, id, outcome);
        }
        assert_eq!(board.watch(number, 0, now).unwrap().0.len(), 3);
        // The answer may be lost, and then the same is asked again.
        assert_eq!(board.watch(number, 0, now).unwrap().0.len(), 3);
        assert_eq!(board.watch(number, 2, now).unwrap().0[0].index, 2);
        assert_eq!(board.jobs[&number].finished.len(), 1);
        assert_eq!(board.needed(), (1..=3).map(|byte| Id([byte; 32])).collect());
    }

    #[test]
    fn a_hundred_thousand_pieces_cost_nothing() {
        let (mut board, now) = pair();
        let number = board.submit(job(100_000, Some(1)), now);
        while let Some(piece) = next(&mut board, A) {
            board.done(A, piece.id, ended(0));
        }
        assert_eq!(board.jobs[&number].finished.len(), 100_000);
        assert!(now.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_job_nobody_waits_for_ends() {
        // Silence may be only the network, and gets more time than hanging up.
        for (hung_up, patience) in [(true, GONE), (false, AWAY)] {
            let (mut board, now) = pair();
            let number = board.submit(job(2, None), now);
            let id = next(&mut board, A).unwrap().id;
            if hung_up {
                board.unwatched(number, now);
            }
            for (later, wanted) in [(now + patience, true), (now + patience * 2, false)] {
                assert!(board.hear(A, &[id], later) && board.hear(B, &[], later));
                board.sweep(later);
                assert_eq!(board.unwanted(A, &[id]).is_empty(), wanted);
            }
            assert!(board.watch(number, 0, now).is_none());
            assert!(next(&mut board, B).is_none());
        }
    }
}
