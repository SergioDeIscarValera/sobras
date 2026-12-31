//! The machine that works: it asks for pieces, runs them and sends what they made.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::Result;
use crate::identity::Identity;
use crate::limits;
use crate::line::{Line, Pool, accepted, ask, surprise};
use crate::process::{self, Group};
use crate::protocol::{Machine, Outcome, Piece, PieceId, Printed, Reply, Request};
use crate::store::{Blob, Named, Store, blob_of, inside, walk};

/// Text up to this long goes inside the message.
const SHORT: u64 = 16 * 1024;
/// How many times to try what the network may have broken.
const PERSISTENCE: u64 = 10;
/// Results in one message, which each may have twice `SHORT` of text.
const MOST_TOLD: usize = 500;
/// How often to look at the battery and the keyboard.
const LOOK: Duration = Duration::from_secs(5);

pub struct Limits {
    pub on_battery: bool,
    pub when_used: bool,
}

pub struct Agent {
    line: Line,
    store: Store,
    work: PathBuf,
    machine: Machine,
    limits: Limits,
    /// What it has in hand, with the command once it runs.
    held: Mutex<HashMap<PieceId, Hold>>,
    turns: AtomicU64,
    /// What the coordinator has to know, and a bell for whoever tells it.
    untold: Mutex<Vec<(Turn, News)>>,
    bell: Condvar,
    /// The files of the jobs in hand. Two pieces of one job want the same: the
    /// second waits for the first.
    fetching: Mutex<HashMap<u64, Arc<Vec<Named>>>>,
    /// Two programs with one key would take the work from each other.
    _alone: File,
}

/// A piece in hand. The same one may be given back and come again: `turn`
/// tells one time from the other.
struct Hold {
    turn: u64,
    group: Option<Group>,
}

/// A piece, this time.
#[derive(Clone, Copy)]
struct Turn {
    id: PieceId,
    turn: u64,
}

enum News {
    Exited,
    Done(Outcome),
}

/// Removes the folder of a piece however it ends.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Agent {
    pub fn open(
        home: &Path,
        pool: Pool,
        identity: Arc<Identity>,
        threads: usize,
        limits: Limits,
        room: u64,
    ) -> Result<Arc<Self>> {
        let alone = File::create(home.join("agent.lock"))?;
        alone.try_lock().map_err(|_| "Sobras is already working on this machine")?;
        let work = home.join("work");
        if work.exists() {
            fs::remove_dir_all(&work)?;
        }
        fs::create_dir_all(&work)?;
        let run = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_nanos() as u64;
        Ok(Arc::new(Self {
            line: Line::new(pool, identity),
            store: Store::open(home.join("files"), room)?,
            work,
            machine: Machine {
                host: sysinfo::System::host_name().unwrap_or_else(|_| "unknown".into()),
                os: std::env::consts::OS.into(),
                threads,
                run,
            },
            limits,
            held: Mutex::default(),
            turns: AtomicU64::new(0),
            untold: Mutex::default(),
            bell: Condvar::new(),
            fetching: Mutex::default(),
            _alone: alone,
        }))
    }

    /// Works until the program is stopped.
    pub fn run(self: Arc<Self>) -> ! {
        let agent = self.clone();
        process::when_stopped(move || agent.leave());
        let agent = self.clone();
        thread::spawn(move || agent.report());
        let mut said = String::new();
        loop {
            let error = self.attend().expect_err("it only returns when something fails");
            // The same trouble is told once, however long it lasts.
            if error.to_string() != said {
                said = error.to_string();
                eprintln!("{said}. Trying again until it works");
            }
            thread::sleep(Duration::from_secs(1));
        }
    }

    fn held(&self) -> MutexGuard<'_, HashMap<PieceId, Hold>> {
        self.held.lock().expect("the list is never left broken")
    }

    /// Ends what is running and gives it back, so that nobody waits for it.
    fn leave(self: Arc<Self>) {
        self.drop_all();
        let (sender, left) = std::sync::mpsc::channel();
        thread::spawn(move || sender.send(self.line.ask(&Request::Leave).is_ok()));
        // A network that does not answer is no reason to stay.
        let _ = left.recv_timeout(Duration::from_secs(2));
    }

    fn attend(self: &Arc<Self>) -> Result<()> {
        let mut channel = self.line.call()?;
        match ask(&mut channel, &Request::Join(self.machine.clone()))? {
            Reply::Unapproved => {
                self.drop_all();
                let key = self.line.key().short();
                return Err(format!("waiting for approval, with `sobras approve {key}`").into());
            }
            reply => accepted(reply)?,
        };
        eprintln!("in the pool, with {} threads", self.machine.threads);
        let (mut paused, mut looked) = (None, None::<Instant>);
        loop {
            let reason = if looked.is_none_or(|looked| looked.elapsed() > LOOK) {
                looked = Some(Instant::now());
                limits::reason(self.limits.on_battery, self.limits.when_used)
            } else {
                paused
            };
            if reason != paused {
                match reason {
                    Some(reason) => eprintln!("taking no more work: {reason}"),
                    None => eprintln!("taking work again"),
                }
                paused = reason;
            }
            let holding = self.held().keys().copied().collect();
            let request = Request::Next { holding, paused: paused.is_some() };
            match ask(&mut channel, &request)? {
                Reply::Work { pieces, drop } => {
                    drop.iter().for_each(|id| self.drop_piece(id));
                    for piece in pieces {
                        let turn = self.turns.fetch_add(1, Ordering::Relaxed);
                        self.held().insert(piece.id, Hold { turn, group: None });
                        let agent = self.clone();
                        thread::spawn(move || agent.perform(&piece, turn));
                    }
                }
                Reply::Unapproved => {
                    self.drop_all();
                    return Err("this machine is no longer approved".into());
                }
                reply => {
                    accepted(reply)?;
                    return Err(surprise());
                }
            }
        }
    }

    fn drop_piece(&self, id: &PieceId) {
        if let Some(Hold { group: Some(group), .. }) = self.held().remove(id) {
            group.end();
        }
    }

    fn drop_all(&self) {
        self.held().drain().filter_map(|(_, hold)| hold.group).for_each(|group| group.end());
    }

    fn holds(&self, Turn { id, turn }: Turn) -> bool {
        self.held().get(&id).is_some_and(|hold| hold.turn == turn)
    }

    fn perform(&self, piece: &Piece, turn: u64) {
        let turn = Turn { id: piece.id, turn };
        let outcome =
            self.work(piece, turn).unwrap_or_else(|error| Outcome::Unable(error.to_string()));
        self.tell(turn, News::Done(outcome));
    }

    fn tell(&self, turn: Turn, news: News) {
        self.untold.lock().expect("a list is never left broken").push((turn, news));
        self.bell.notify_one();
    }

    /// Tells the coordinator what ended. While a message is on its way, the
    /// news for the next one gather.
    fn report(&self) {
        loop {
            let mut untold = self.untold.lock().expect("a list is never left broken");
            while untold.is_empty() {
                untold = self.bell.wait(untold).expect("a list is never left broken");
            }
            let count = untold.len().min(MOST_TOLD);
            let news: Vec<_> = untold.drain(..count).collect();
            drop(untold);
            let (mut exited, mut done, mut ended) = (Vec::new(), Vec::new(), Vec::new());
            for (turn, news) in news.into_iter().filter(|(turn, _)| self.holds(*turn)) {
                match news {
                    News::Exited => exited.push(turn.id),
                    News::Done(outcome) => {
                        done.push((turn.id, outcome));
                        ended.push(turn);
                    }
                }
            }
            if exited.is_empty() && done.is_empty() {
                continue;
            }
            let report = Request::Report { exited, done };
            // If it does not get there, the coordinator gives the pieces to others.
            let _ = self.persist(&ended, || self.line.ask(&report));
            let mut held = self.held();
            for Turn { id, turn } in ended {
                if held.get(&id).is_some_and(|hold| hold.turn == turn) {
                    held.remove(&id);
                }
            }
        }
    }

    /// Tries again what fails, while any of these pieces is still wanted.
    fn persist<T>(&self, turns: &[Turn], mut attempt: impl FnMut() -> Result<T>) -> Result<T> {
        let mut tries = 0;
        loop {
            tries += 1;
            match attempt() {
                Err(_) if tries < PERSISTENCE && turns.iter().any(|turn| self.holds(*turn)) => {
                    thread::sleep(Duration::from_millis(200 * tries));
                }
                result => return result,
            }
        }
    }

    fn work(&self, piece: &Piece, turn: Turn) -> Result<Outcome> {
        let scratch = Scratch(self.work.join(turn.turn.to_string()));
        let folder = scratch.0.join("piece");
        fs::create_dir_all(&folder)?;
        let inputs = self.furnish(turn, piece, &folder)?;

        let printed = [scratch.0.join("output"), scratch.0.join("errors")];
        let start = Instant::now();
        let running = process::start(
            &piece.command,
            &folder,
            File::create(&printed[0])?,
            File::create(&printed[1])?,
        )
        .map_err(|error| format!("cannot run {}: {error}", piece.command[0]))?;
        match self.held().get_mut(&piece.id) {
            Some(hold) if hold.turn == turn.turn => hold.group = Some(running.group()),
            _ => running.group().end(),
        }
        let code = running.wait()?;
        let seconds = start.elapsed().as_secs_f64();
        if !self.holds(turn) {
            return Err("it was no longer wanted".into());
        }
        let given: HashSet<&str> = inputs.iter().map(|input| input.name.as_str()).collect();
        let mut made = walk(&folder)?;
        made.retain(|(name, _)| !given.contains(name.as_str()));
        let mut long = false;
        for path in &printed {
            long |= fs::metadata(path)?.len() > SHORT;
        }
        // With files to send, its threads are free long before the piece is done.
        if long || !made.is_empty() {
            self.tell(turn, News::Exited);
        }
        let made = made
            .into_iter()
            .map(|(name, path)| Ok((Named { name, blob: blob_of(&path)? }, path)))
            .collect::<Result<Vec<_>>>()?;
        let files = made.iter().map(|(file, path)| (&file.blob, path.as_path()));
        self.persist(&[turn], || self.line.put_missing(files.clone()))
            .map_err(|error| format!("cannot send the files: {error}"))?;
        let [output, errors] = printed.map(|path| self.printed(turn, &path));
        let files = made.into_iter().map(|(file, _)| file).collect();
        Ok(Outcome::Ended { code, output: output?, errors: errors?, files, seconds })
    }

    /// Puts the files of a piece where its command will look for them.
    fn furnish(&self, turn: Turn, piece: &Piece, folder: &Path) -> Result<Arc<Vec<Named>>> {
        if !piece.inputs {
            return Ok(Arc::default());
        }
        // Until they are in place, or another piece could remove them to make room.
        let mut known = self.fetching.lock().expect("the lists are never left broken");
        let inputs = match known.get(&piece.id.job) {
            Some(inputs) => inputs.clone(),
            None => {
                let ask = || self.line.ask(&Request::Inputs(piece.id.job));
                let Reply::Inputs(inputs) = self.persist(&[turn], ask)? else {
                    return Err(surprise());
                };
                let held = self.held();
                known.retain(|job, _| held.keys().any(|id| id.job == *job));
                known.entry(piece.id.job).or_insert(Arc::new(inputs)).clone()
            }
        };
        self.persist(&[turn], || {
            let mut asked = HashSet::new();
            let blobs = inputs.iter().map(|input| &input.blob);
            let missing: Vec<&Blob> = blobs
                .filter(|blob| !self.store.has(&blob.hash) && asked.insert(blob.hash))
                .collect();
            self.line.get(&missing, |position, bytes| {
                self.store.receive(missing[position], |file| bytes(file))
            })
        })
        .map_err(|error| format!("cannot bring its files: {error}"))?;
        self.store.trim(|| inputs.iter().map(|input| input.blob.hash).collect())?;
        for input in inputs.iter() {
            self.store.place(&input.blob.hash, &inside(folder, &input.name)?)?;
        }
        drop(known);
        Ok(inputs)
    }

    fn printed(&self, turn: Turn, path: &Path) -> Result<Printed> {
        if fs::metadata(path)?.len() <= SHORT
            && let Ok(text) = String::from_utf8(fs::read(path)?)
        {
            return Ok(Printed::Text(text));
        }
        let blob = blob_of(path)?;
        let file = std::iter::once((&blob, path));
        self.persist(&[turn], || self.line.put_missing(file.clone()))?;
        Ok(Printed::Stored(blob))
    }
}
