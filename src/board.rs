//! Decides who does what. It knows nothing of networks or clocks: it is told
//! what happened and when, so that every way of failing can be tested.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use crate::id::{Hash, Key};
use crate::protocol::{Finished, Job, Machine, Outcome, Piece, PieceId, Printed, Program};
use crate::store::Named;

/// After this long without a word, a machine is gone, and so is whoever
/// waited for a job.
pub const GONE: Duration = Duration::from_secs(10);
/// When its connection breaks, it has only this long to call again.
const RETURN: Duration = Duration::from_secs(3);
/// A piece that takes down this many machines is not given to one more.
const MOST_LOSSES: u8 = 5;
/// While a result travels, others wait for its message, and so does the question
/// for more work: a machine may need what comes next this many trips before.
const TRIPS: f64 = 3.0;
/// Hiding the distance is not worth less than this part of the time of a piece.
const WORTH: f64 = 0.005;
/// Pieces that a machine may have waiting.
const MOST_WAITING: f64 = 1000.0;
/// As many results as fit well in one message.
const BATCH: usize = 1000;

struct Seat {
    machine: Machine,
    /// When it will be given up for lost.
    until: Instant,
    holding: HashMap<PieceId, Held>,
    /// How many it has been given.
    given: u64,
    /// The job of which it does two pieces at once.
    paired: Option<u64>,
    /// Pieces it has just ended, and may still name until it knows we know.
    ended: HashSet<PieceId>,
}

/// A piece in the hands of a machine, which starts them in the order it got them.
struct Held {
    order: u64,
    /// None once its command ended.
    threads: usize,
}

impl Seat {
    /// The threads that its pieces need. More than it has, if some wait.
    fn load(&self) -> usize {
        self.holding.values().map(|held| held.threads).sum()
    }
}

/// Small, because a job may have a million pieces.
#[derive(Clone, Default)]
struct Progress {
    tries: u32,
    losses: u8,
    queued: bool,
    finished: bool,
    /// Its place in the list of hosts.
    last_host: Option<u32>,
}

struct Work {
    job: Job,
    queue: VecDeque<usize>,
    pieces: Vec<Progress>,
    /// What whoever waits for the job has not seen yet.
    finished: VecDeque<Finished>,
    /// How many it has seen before those, and the files they made.
    seen: usize,
    made: Vec<Hash>,
    hosts: Vec<String>,
    /// Seconds that a piece takes in each machine, lately.
    pace: HashMap<Key, f64>,
    /// The machines where each piece failed.
    failed_on: HashMap<usize, HashSet<Key>>,
    /// Machines that cannot do this job, and why.
    unable: HashMap<Key, String>,
    watched: Instant,
}

/// The files that a piece left in the store.
fn made(finished: &Finished) -> impl Iterator<Item = Hash> {
    let (files, printed) = match &finished.result {
        Ok(Outcome::Ended { output, errors, files, .. }) => (&files[..], Some([output, errors])),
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
    fn threads_in(&self, number: u64, seat: &Seat) -> usize {
        let all = seat.machine.threads;
        let whole = if seat.paired == Some(number) { all / 2 } else { all };
        self.job.threads.unwrap_or(whole).clamp(1, all)
    }

    /// The pieces that a machine does at once.
    fn at_once(&self, number: u64, seat: &Seat) -> f64 {
        (seat.machine.threads / self.threads_in(number, seat)) as f64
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

    fn finish(&mut self, index: usize, result: Result<Outcome, String>) {
        if self.pieces[index].queued {
            let position = self.queue.iter().position(|&queued| queued == index);
            position.and_then(|position| self.take(position));
        }
        let piece = &mut self.pieces[index];
        piece.finished = true;
        let host = piece.last_host.map(|place| self.hosts[place as usize].clone());
        self.finished.push_back(Finished { index, host, tries: piece.tries, result });
        self.failed_on.remove(&index);
    }

    fn lose(&mut self, index: usize) {
        let piece = &mut self.pieces[index];
        piece.losses += 1;
        if piece.losses < MOST_LOSSES {
            self.enqueue(index, true);
        } else {
            self.finish(index, Err(format!("{MOST_LOSSES} machines went away while they did it")));
        }
    }
}

#[derive(Default)]
pub struct Board {
    seats: HashMap<Key, Seat>,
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
        self.seats.entry(key).and_modify(|seat| seat.until = now + GONE).or_insert_with(|| Seat {
            machine,
            until: now + GONE,
            holding: HashMap::new(),
            given: 0,
            paired: None,
            ended: HashSet::new(),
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
        let Some(seat) = self.seats.remove(&key) else { return };
        let mut held: Vec<_> = seat.holding.into_iter().collect();
        held.sort_unstable_by_key(|(_, held)| held.order);
        let mut load = 0;
        let fits = |(_, held): &&(PieceId, Held)| {
            load += held.threads;
            load <= seat.machine.threads
        };
        let started = held.iter().take_while(fits).count();
        // Backwards, because each one goes to the front of the queue.
        for (position, (id, _)) in held.into_iter().enumerate().rev() {
            match self.jobs.get_mut(&id.job) {
                Some(work) if work.pieces[id.index].finished => {}
                Some(work) if position < started => work.lose(id.index),
                // It was waiting: whatever took the machine down, it was not this.
                Some(work) => work.enqueue(id.index, true),
                None => {}
            }
        }
    }

    pub fn submit(&mut self, job: Job, now: Instant) -> u64 {
        self.last_job += 1;
        let count = job.items.len();
        let work = Work {
            queue: (0..count).collect(),
            pieces: vec![Progress { queued: true, ..Default::default() }; count],
            finished: VecDeque::new(),
            seen: 0,
            made: Vec::new(),
            hosts: Vec::new(),
            pace: HashMap::new(),
            failed_on: HashMap::new(),
            unable: HashMap::new(),
            watched: now,
            job,
        };
        self.jobs.insert(self.last_job, work);
        self.last_job
    }

    pub fn inputs(&self, job: u64) -> Option<&Vec<Named>> {
        self.jobs.get(&job).map(|work| &work.job.inputs)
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

    /// Notes the job of which a machine does two pieces at once.
    pub fn pair(&mut self, key: Key, paired: Option<u64>) {
        let Some(seat) = self.seats.get_mut(&key) else { return };
        if seat.paired == paired {
            return;
        }
        let before = std::mem::replace(&mut seat.paired, paired);
        // Each piece takes about twice as long, until its own time says better.
        for (number, slower) in [(before, 0.5), (paired, 2.0)] {
            let Some(number) = number else { continue };
            let Some(work) = self.jobs.get_mut(&number) else { continue };
            work.pace.entry(key).and_modify(|pace| *pace *= slower);
            let threads = work.threads_in(number, seat);
            let held = seat.holding.iter_mut().filter(|(id, _)| id.job == number);
            held.filter(|(_, held)| held.threads > 0).for_each(|(_, held)| held.threads = threads);
        }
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
    pub fn fill(&mut self, key: Key, trip: f64) -> Vec<Piece> {
        let mut pieces: Vec<_> = std::iter::from_fn(|| self.next(key, false)).collect();
        for _ in 0..self.ahead(key, trip) {
            pieces.extend(self.next(key, true));
        }
        pieces
    }

    /// How many pieces to send to a machine that has no room for them yet.
    fn ahead(&self, key: Key, trip: f64) -> usize {
        let Some(seat) = self.seats.get(&key) else { return 0 };
        let mut jobs = self.jobs.iter();
        let open =
            |(_, work): &(&u64, &Work)| !work.queue.is_empty() && fits(work, &key, &seat.machine);
        let Some((&number, work)) = jobs.find(open) else { return 0 };
        // Until one has ended, nobody knows how long they take.
        let Some(&pace) = work.pace.get(&key) else { return 0 };
        let threads = work.threads_in(number, seat);
        let mine = work.at_once(number, seat) / pace;
        let able = self.seats.iter().filter(|(other, seat)| fits(work, other, &seat.machine));
        let all: f64 = able
            .map(|(other, seat)| work.at_once(number, seat) / work.pace.get(other).unwrap_or(&pace))
            .sum();
        let queue = work.queue.len() as f64;
        // Near the end, what waits here would be done sooner by another.
        if trip < pace * WORTH || queue / all < pace {
            return 0;
        }
        let wanted =
            (TRIPS * trip * mine).ceil().min(queue * mine / all).min(MOST_WAITING) as usize;
        let waiting = seat.load().saturating_sub(seat.machine.threads).div_ceil(threads);
        // By handfuls: one at a time, each would need its own message.
        if waiting * 2 > wanted { 0 } else { wanted - waiting }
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
                let at_once = work.at_once(number, seat);
                hands += at_once;
                speed += at_once / pace;
            }
        }
        // They have to end what they have in hand first.
        speed > 0.0 && (work.queue.len() as f64 + hands) / speed < *pace
    }

    /// The next piece for a machine, if it has room for one or takes it `early`.
    fn next(&mut self, key: Key, early: bool) -> Option<Piece> {
        let seat = self.seats.get(&key)?;
        let free = seat.machine.threads.saturating_sub(seat.load());
        for (&number, work) in &self.jobs {
            if work.queue.is_empty() || !fits(work, &key, &seat.machine) {
                continue;
            }
            if self.late(&key, number, work) {
                continue;
            }
            let threads = work.threads_in(number, seat);
            if threads > free && !early {
                // Later jobs wait too, or small ones would keep this one out for ever.
                return None;
            }
            let others = || {
                let others = self.seats.iter().filter(|(other, _)| **other != key);
                others
                    .filter(|(other, seat)| fits(work, other, &seat.machine))
                    .map(|(other, _)| other)
            };
            // A piece that failed here goes elsewhere, if there is an elsewhere.
            let suits = |index: &usize| {
                work.failed_on.get(index).is_none_or(|failed| {
                    !failed.contains(&key) || others().all(|other| failed.contains(other))
                })
            };
            let Some(position) = work.queue.iter().position(suits) else { continue };
            let host = seat.machine.host.clone();
            let work = self.jobs.get_mut(&number)?;
            let index = work.take(position)?;
            let id = PieceId { job: number, index };
            work.ran_on(index, &host);
            let item = work.job.items.get(index);
            let piece = Piece {
                id,
                command: work.job.command.iter().map(|word| word.replace("{}", item)).collect(),
                item: work.job.warm.then(|| item.into()),
                program: work.job.program.clone(),
                inputs: !work.job.inputs.is_empty(),
                pairs: work.job.pairs && work.job.threads.is_none(),
                threads,
            };
            let seat = self.seats.get_mut(&key)?;
            seat.holding.insert(id, Held { order: seat.given, threads });
            seat.given += 1;
            seat.ended.remove(&id);
            return Some(piece);
        }
        None
    }

    pub fn done(&mut self, key: Key, id: PieceId, outcome: Outcome) {
        let host = self.seats.get_mut(&key).map(|seat| {
            if seat.holding.remove(&id).is_some() {
                seat.ended.insert(id);
            }
            seat.machine.host.clone()
        });
        let Some(work) = self.jobs.get_mut(&id.job) else { return };
        // A machine given up for lost may still finish first. The work is good.
        if work.pieces.get(id.index).is_none_or(|piece| piece.finished) {
            return;
        }
        let elsewhere = self.seats.values().any(|seat| seat.holding.contains_key(&id));
        match outcome {
            Outcome::Unable(reason) => {
                work.unable.insert(key, reason);
                if !elsewhere {
                    work.enqueue(id.index, true);
                }
            }
            Outcome::Ended { code, seconds, .. } => {
                let seconds = seconds.max(1e-4);
                let pace = work.pace.entry(key).or_insert(seconds);
                *pace += (seconds - *pace) / 8.0;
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
                    if !elsewhere {
                        work.enqueue(id.index, false);
                    }
                }
            }
        }
        self.give_up_impossible();
    }

    /// Ends the pieces that no machine here can do, instead of waiting for ever.
    fn give_up_impossible(&mut self) {
        for work in self.jobs.values_mut() {
            let nobody = !self.seats.is_empty()
                && !self.seats.iter().any(|(key, seat)| fits(work, key, &seat.machine));
            if nobody && !work.queue.is_empty() {
                let mut reasons: Vec<String> = self
                    .seats
                    .iter()
                    .map(|(key, seat)| {
                        let reason = work.unable.get(key).cloned();
                        let reason = reason.unwrap_or_else(|| lack(&work.job, &seat.machine));
                        format!("{}: {reason}", seat.machine.host)
                    })
                    .collect();
                reasons.sort();
                let reason = format!("no machine can do it ({})", reasons.join("; "));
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
            .filter(|(_, seat)| now > seat.until)
            .map(|(key, seat)| (*key, seat.machine.clone()))
            .collect();
        for (key, _) in &gone {
            self.leave(*key);
        }
        let abandoned: Vec<u64> = self
            .jobs
            .iter()
            .filter(|(_, work)| now.saturating_duration_since(work.watched) > GONE)
            .map(|(number, _)| *number)
            .collect();
        for job in abandoned {
            self.cancel(job);
        }
        self.give_up_impossible();
        gone
    }

    /// Whether there is anything to tell of a job after the first `seen`, and
    /// whether it is as much as there will be, or as fits.
    pub fn news(&mut self, job: u64, seen: usize, now: Instant) -> Option<(bool, bool)> {
        let work = self.jobs.get_mut(&job)?;
        work.watched = now;
        let known = work.seen + work.finished.len();
        let new = known.saturating_sub(seen);
        Some((new > 0, new >= BATCH || known == work.pieces.len()))
    }

    /// What finished in a job after the first `seen`, and how many run now.
    pub fn watch(&mut self, job: u64, seen: usize, now: Instant) -> Option<(Vec<Finished>, usize)> {
        let work = self.jobs.get_mut(&job)?;
        work.watched = now;
        while work.seen < seen
            && let Some(old) = work.finished.pop_front()
        {
            work.seen += 1;
            work.made.extend(made(&old));
        }
        let news = work.finished.iter().take(BATCH).cloned().collect();
        let mine = |seat: &Seat| seat.holding.keys().filter(|id| id.job == job).count();
        Some((news, self.seats.values().map(mine).sum()))
    }

    pub fn machines(&self) -> impl Iterator<Item = (Key, &Machine, usize)> {
        self.seats.iter().map(|(key, seat)| (*key, &seat.machine, seat.holding.len()))
    }

    /// The files of the jobs that are still open.
    pub fn needed(&self) -> HashSet<Hash> {
        let mut needed = HashSet::new();
        for work in self.jobs.values() {
            needed.extend(work.job.inputs.iter().map(|input| input.blob.hash));
            needed.extend(&work.made);
            needed.extend(work.finished.iter().flat_map(made));
        }
        needed
    }
}

fn fits(work: &Work, key: &Key, machine: &Machine) -> bool {
    let program = work.job.program.as_ref();
    work.job.os.as_ref().is_none_or(|os| *os == machine.os)
        && program.is_none_or(|program| has(machine, program))
        && !work.unable.contains_key(key)
}

fn has(machine: &Machine, program: &Program) -> bool {
    machine.programs.get(&program.name).is_some_and(|versions| versions.contains(&program.version))
}

/// What a machine lacks to do a job.
fn lack(job: &Job, machine: &Machine) -> String {
    match &job.program {
        Some(program) if !has(machine, program) => match machine.programs.get(&program.name) {
            Some(versions) if !versions.is_empty() => {
                let versions: Vec<_> = versions.iter().map(String::as_str).collect();
                format!("it has {} {}", program.name, versions.join(" and "))
            }
            _ => format!("it has no {}", program.name),
        },
        _ => format!("it runs {}", machine.os),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::Id;
    use crate::store::Blob;

    const A: Key = Id([1; 32]);
    const B: Key = Id([2; 32]);

    fn machine(host: &str, os: &str) -> Machine {
        let (host, os, programs) = (host.into(), os.into(), BTreeMap::new());
        Machine { host, os, threads: 8, run: 1, programs, port: 0 }
    }

    fn job(items: usize, threads: Option<usize>) -> Job {
        Job {
            command: vec!["work".into(), "--on={}".into()],
            items: (1..=items).map(|item| item.to_string()).collect(),
            inputs: Vec::new(),
            threads,
            os: None,
            program: None,
            warm: false,
            pairs: false,
            retries: 1,
        }
    }

    fn ended(code: i32) -> Outcome {
        let nothing = || Printed::Text(String::new());
        Outcome::Ended { code, output: nothing(), errors: nothing(), files: vec![], seconds: 1.0 }
    }

    /// A board with two machines, `a` and `b`.
    fn pair() -> (Board, Instant) {
        let (mut board, now) = (Board::default(), Instant::now());
        board.join(A, machine("a", "linux"), now);
        board.join(B, machine("b", "windows"), now);
        (board, now)
    }

    fn next(board: &mut Board, key: Key) -> Option<Piece> {
        board.next(key, false)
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
    fn a_machine_that_asks_for_two_whole_pieces_gets_them() {
        let (mut board, now) = pair();
        let number = board.submit(job(6, None), now);
        assert_eq!(next(&mut board, A).unwrap().threads, 8);
        assert!(next(&mut board, A).is_none());
        board.pair(A, Some(number));
        assert_eq!(next(&mut board, A).unwrap().threads, 4);
        assert!(next(&mut board, A).is_none());
        assert_eq!(next(&mut board, B).unwrap().threads, 8);
        // Back to one: both have to end before the next.
        board.pair(A, None);
        let held: Vec<_> = board.seats[&A].holding.keys().copied().collect();
        board.exited(A, held[0]);
        assert!(next(&mut board, A).is_none());
        board.exited(A, held[1]);
        assert_eq!(next(&mut board, A).unwrap().threads, 8);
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
            let Outcome::Ended { code, output, errors, files, .. } = ended(0) else { panic!() };
            board.done(key, id, Outcome::Ended { code, output, errors, files, seconds });
        }
        (board, now, number)
    }

    #[test]
    fn a_far_machine_gets_short_pieces_before_it_needs_them() {
        let (mut board, ..) = paced(10_000, [0.01, 0.01]);
        // In three trips of 20 ms, each of its 8 threads does 6.
        assert_eq!(board.fill(A, 0.02).len(), 8 + 48);
        // It has enough until half of them are gone.
        assert_eq!(board.fill(A, 0.02).len(), 0);
        // One that is near only needs what hides its trip.
        assert_eq!(board.fill(B, 0.0001).len(), 8 + 1);
        let (mut board, ..) = paced(10_000, [10.0, 10.0]);
        assert_eq!(board.fill(A, 0.02).len(), 8);
    }

    #[test]
    fn the_last_pieces_wait_for_nobody_slow() {
        // The fast one does the 40 in 5 turns of 0.1 s. The slow one needs 10 s for one.
        let (mut board, ..) = paced(40, [10.0, 0.1]);
        assert_eq!(board.fill(A, 0.1).len(), 8);
        // Nobody takes more than its part of what is left.
        let (mut board, ..) = paced(480, [0.01, 0.01]);
        assert_eq!(board.fill(A, 1.0).len(), 8 + 236);
        assert_eq!(board.fill(B, 1.0).len(), 8 + 114);
    }

    #[test]
    fn a_slow_machine_leaves_the_end_to_the_fast_ones() {
        // Each of the 8 threads of A does a piece in 1 s, and those of B in 10 s.
        let (mut board, ..) = paced(100, [1.0, 10.0]);
        assert_eq!(board.fill(A, 0.0).len(), 8);
        // A needs 12 s for the 92 left and its own: B can help.
        assert_eq!(board.fill(B, 0.0).len(), 8);
        let (mut board, ..) = paced(60, [1.0, 10.0]);
        assert_eq!(board.fill(A, 0.0).len(), 8);
        assert_eq!(board.fill(B, 0.0).len(), 0);
        // If A goes away, B does them all the same.
        board.leave(A);
        assert_eq!(board.fill(B, 0.0).len(), 8);
        // And it does not wait for one that is not in this job.
        let (mut board, ..) = paced(60, [1.0, 10.0]);
        assert_eq!(board.fill(B, 0.0).len(), 8);
    }

    #[test]
    fn what_was_only_waiting_is_not_to_blame() {
        let (mut board, now, number) = paced(100, [0.01, 0.01]);
        board.leave(B);
        for _ in 0..MOST_LOSSES {
            board.join(A, machine("a", "linux"), now);
            let pieces = board.fill(A, 0.02);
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
            let outcome =
                Outcome::Ended { code: 0, output, errors: nothing(), files, seconds: 1.0 };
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
        let (mut board, now) = pair();
        let number = board.submit(job(2, None), now);
        let id = next(&mut board, A).unwrap().id;
        let later = now + GONE + Duration::from_secs(1);
        assert!(board.hear(A, &[id], later) && board.hear(B, &[], later));
        assert_eq!(board.unwanted(A, &[id]), []);
        board.sweep(later);
        assert!(board.watch(number, 0, later).is_none());
        assert_eq!(board.unwanted(A, &[id]), [id]);
        assert!(next(&mut board, B).is_none());
    }
}
