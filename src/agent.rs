//! The machine that works: it asks for pieces, runs them and sends what they made.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::Result;
use crate::channel::{Channel, Host};
use crate::id::Hash;
use crate::identity::Identity;
use crate::limits;
use crate::line::{Line, Pool, accepted, ask, surprise};
use crate::pair::{self, Pair};
use crate::process::{self, Group};
use crate::programs::BLENDER;
use crate::protocol::{Machine, Outcome, PORT, Piece, PieceId, Printed, Reply, Request};
use crate::share::{self, LARGE, Share};
use crate::store::{Blob, Named, Store, blob_of, inside, walk};
use crate::swarm::Neighbour;
use crate::warm::Warm;

/// Text up to this long goes inside the message.
const SHORT: u64 = 16 * 1024;
/// How many times to try what the network may have broken.
const PERSISTENCE: u64 = 10;
/// Results in one message, which each may have twice `SHORT` of text.
const MOST_TOLD: usize = 500;
/// How often to look at the battery and the keyboard.
const LOOK: Duration = Duration::from_secs(5);
/// How long a command that stays open may wait for its next piece.
const WARMTH: Duration = Duration::from_secs(10);
/// Machines that may ask for parts of files at once.
const MOST_CALLS: usize = 64;

pub struct Limits {
    pub on_battery: bool,
    pub when_used: bool,
}

pub struct Agent {
    line: Line,
    identity: Arc<Identity>,
    /// Where other machines ask for parts of files.
    listener: TcpListener,
    /// Large files on their way.
    shares: Mutex<HashMap<Hash, Arc<Share>>>,
    guests: AtomicUsize,
    store: Store,
    work: PathBuf,
    machine: Machine,
    blenders: BTreeMap<String, PathBuf>,
    limits: Limits,
    /// What it has in hand, with the command once it runs.
    held: Mutex<HashMap<PieceId, Hold>>,
    turns: AtomicU64,
    hands: Mutex<Hands>,
    /// Commands that stay open, while they have no piece.
    warm: Mutex<Vec<Warm>>,
    /// Whether two pieces at once are worth it in the job in hand, and how many
    /// open commands have one now.
    pair: Mutex<Pair>,
    telling: AtomicUsize,
    /// Microseconds that a question and its answer take to travel.
    trip: AtomicU64,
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

/// The threads that nobody uses, and the pieces that wait for some.
struct Hands {
    free: usize,
    waiting: VecDeque<(Piece, u64)>,
}

/// The threads of a command. Once it ends, the next one starts.
struct Busy {
    agent: Arc<Agent>,
    threads: usize,
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.agent.hands().free += self.threads;
        self.agent.start_waiting();
    }
}

enum News {
    Exited,
    Done(Outcome),
}

/// Removes the folder of a piece however it ends.
pub struct Scratch(pub PathBuf);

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
        blenders: BTreeMap<String, PathBuf>,
    ) -> Result<Arc<Self>> {
        let alone = File::create(home.join("agent.lock"))?;
        alone.try_lock().map_err(|_| "Sobras is already working on this machine")?;
        let work = home.join("work");
        if work.exists() {
            fs::remove_dir_all(&work)?;
        }
        fs::create_dir_all(&work)?;
        let run = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_nanos() as u64;
        // Any other port will do: the coordinator tells it to the others.
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, PORT + 1))
            .or_else(|_| TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)))?;
        let port = listener.local_addr()?.port();
        Ok(Arc::new(Self {
            line: Line::new(pool, identity.clone()),
            identity,
            listener,
            shares: Mutex::default(),
            guests: AtomicUsize::new(0),
            store: Store::open(home.join("files"), room)?,
            work,
            machine: Machine {
                host: sysinfo::System::host_name().unwrap_or_else(|_| "unknown".into()),
                os: std::env::consts::OS.into(),
                threads,
                run,
                programs: BTreeMap::from([(BLENDER.into(), blenders.keys().cloned().collect())]),
                port,
            },
            blenders,
            limits,
            held: Mutex::default(),
            turns: AtomicU64::new(0),
            hands: Mutex::new(Hands { free: threads, waiting: VecDeque::new() }),
            warm: Mutex::default(),
            pair: Mutex::new(Pair::new(0)),
            telling: AtomicUsize::new(0),
            trip: AtomicU64::new(0),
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
        let agent = self.clone();
        thread::spawn(move || agent.welcome());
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

    fn pair(&self) -> MutexGuard<'_, Pair> {
        self.pair.lock().expect("what is known is never left broken")
    }

    fn hands(&self) -> MutexGuard<'_, Hands> {
        self.hands.lock().expect("the list is never left broken")
    }

    /// Asks something that is answered at once, and so tells how far the coordinator is.
    fn timed<T>(&self, ask: impl FnOnce() -> Result<T>) -> Result<T> {
        let start = Instant::now();
        let answer = ask()?;
        let (now, known) = (start.elapsed().as_micros() as u64, self.trip.load(Ordering::Relaxed));
        // One slow answer is often somebody busy, and not a longer road.
        let trip = if known == 0 || now < known { now } else { known + (now - known) / 8 };
        self.trip.store(trip, Ordering::Relaxed);
        Ok(answer)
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
        match self.timed(|| ask(&mut channel, &Request::Join(self.machine.clone())))? {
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
            self.cool(|warm| warm.used.elapsed() < WARMTH);
            let holding = self.held().keys().copied().collect();
            let trip = self.trip.load(Ordering::Relaxed) as f64 / 1e6;
            let paired = self.pair().job();
            let request = Request::Next { holding, paused: paused.is_some(), paired, trip };
            match ask(&mut channel, &request)? {
                Reply::Work { pieces, drop, calls } => {
                    calls.into_iter().for_each(|call| self.visit(call));
                    drop.iter().for_each(|id| self.drop_piece(id));
                    for piece in pieces {
                        let turn = self.turns.fetch_add(1, Ordering::Relaxed);
                        self.held().insert(piece.id, Hold { turn, group: None });
                        self.hands().waiting.push_back((piece, turn));
                    }
                    self.start_waiting();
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

    /// Starts the pieces that there are threads for, in the order they came.
    fn start_waiting(self: &Arc<Self>) {
        let mut hands = self.hands();
        while let Some((piece, turn)) = hands.waiting.pop_front() {
            if !self.holds(Turn { id: piece.id, turn }) {
                continue;
            }
            let threads = piece.threads.min(self.machine.threads);
            if threads > hands.free {
                hands.waiting.push_front((piece, turn));
                return;
            }
            hands.free -= threads;
            let busy = Busy { agent: self.clone(), threads };
            thread::spawn(move || busy.agent.clone().perform(&piece, turn, busy));
        }
    }

    fn drop_piece(&self, id: &PieceId) {
        if let Some(Hold { group: Some(group), .. }) = self.held().remove(id) {
            group.end();
        }
    }

    /// Ends the open commands without a piece that do not pass.
    fn cool(&self, keep: impl FnMut(&mut Warm) -> bool) {
        self.warm.lock().expect("the list is never left broken").retain_mut(keep);
    }

    fn drop_all(&self) {
        self.cool(|_| false);
        self.held().drain().filter_map(|(_, hold)| hold.group).for_each(|group| group.end());
    }

    fn holds(&self, Turn { id, turn }: Turn) -> bool {
        self.held().get(&id).is_some_and(|hold| hold.turn == turn)
    }

    fn perform(&self, piece: &Piece, turn: u64, busy: Busy) {
        let turn = Turn { id: piece.id, turn };
        let outcome =
            self.work(piece, turn, busy).unwrap_or_else(|error| Outcome::Unable(error.to_string()));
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
            let _ = self.persist(&ended, || self.timed(|| self.line.ask(&report)));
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

    fn work(&self, piece: &Piece, turn: Turn, busy: Busy) -> Result<Outcome> {
        let scratch = Scratch(self.work.join(turn.turn.to_string()));
        let folder = scratch.0.join("piece");
        fs::create_dir_all(&folder)?;
        let printed = [scratch.0.join("output"), scratch.0.join("errors")];
        let files = [File::create(&printed[0])?, File::create(&printed[1])?];
        // What another job left open takes memory that this one may need.
        self.cool(|warm| warm.job == piece.id.job);
        let (code, seconds, inputs) = match &piece.item {
            Some(item) => self.tell_warm(turn, piece, item, &folder, files, &busy)?,
            None => {
                let inputs = self.furnish(turn, piece, &folder)?;
                let start = Instant::now();
                let [output, errors] = files.map(Stdio::from);
                let pipes = [Stdio::null(), output, errors];
                let running = process::start(&self.command(piece)?, &folder, piece.threads, pipes)
                    .map_err(|error| format!("cannot run {}: {error}", piece.command[0]))?;
                self.grip(turn, Some(running.group()));
                (running.wait()?, start.elapsed().as_secs_f64(), inputs)
            }
        };
        drop(busy);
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

    /// Notes what to end if a piece is no longer wanted, or ends it now if it is late.
    fn grip(&self, turn: Turn, group: Option<Group>) -> bool {
        match self.held().get_mut(&turn.id) {
            Some(hold) if hold.turn == turn.turn => {
                hold.group = group;
                true
            }
            _ => {
                group.iter().for_each(Group::end);
                false
            }
        }
    }

    /// Does a piece with a command that stays open. Its first piece starts it.
    fn tell_warm(
        &self,
        turn: Turn,
        piece: &Piece,
        item: &str,
        folder: &Path,
        [mut output, mut errors]: [File; 2],
        busy: &Busy,
    ) -> Result<(i32, f64, Arc<Vec<Named>>)> {
        // Two that shared the machine are one too many when a piece takes it whole.
        self.cool(|warm| warm.threads >= piece.threads);
        let open = self.warm.lock().expect("the list is never left broken").pop();
        let (mut warm, fresh) = match open {
            Some(warm) => (warm, false),
            None => {
                let scratch = Scratch(self.work.join(format!("{}-warm", turn.turn)));
                let place = scratch.0.join("piece");
                fs::create_dir_all(&place)?;
                self.furnish(turn, piece, &place)?;
                let warm =
                    Warm::start(piece.id.job, self.command(piece)?, place, piece.threads, scratch);
                (warm.map_err(|error| format!("cannot run {}: {error}", piece.command[0]))?, true)
            }
        };
        self.grip(turn, Some(warm.group()));
        let ready = if fresh { warm.ready(&mut output)? } else { Ok(()) };
        // Loading is not part of what a piece takes: it is done once.
        let start = Instant::now();
        let others = self.telling.fetch_add(1, Ordering::Relaxed);
        let ended = match ready {
            Ok(()) => warm.work(item, folder, &mut output),
            Err(code) => Ok(Err(code)),
        };
        let still = self.telling.fetch_sub(1, Ordering::Relaxed) - 1;
        let (ended, seconds) = (ended?, start.elapsed().as_secs_f64());
        if piece.pairs {
            let others = (others == still).then_some(others);
            busy.agent.compare(&warm, ended == Ok(0), others, seconds);
        }
        warm.tried = true;
        if let Ok(0) = ended {
            output.set_len(0)?;
        } else {
            std::io::copy(&mut File::open(&warm.errors)?, &mut errors)?;
        }
        // From here on it works for another piece, whatever happens to this one.
        // If this one was no longer wanted, the command was ended with it.
        if ended.is_ok() && self.grip(turn, None) {
            self.warm.lock().expect("the list is never left broken").push(warm);
        }
        let code = ended.unwrap_or_else(|code| code);
        Ok((code, seconds, Arc::default()))
    }

    /// Learns from a piece whether two at once are worth it.
    fn compare(self: &Arc<Self>, warm: &Warm, well: bool, others: Option<usize>, seconds: f64) {
        let mut pair = self.pair();
        if !pair.is_for(warm.job) {
            *pair = Pair::new(warm.job);
        }
        if !well {
            pair.trouble();
        } else if let (Some(others), true) = (others, warm.tried)
            && pair.note(others, seconds)
        {
            let (agent, job, number) = (self.clone(), warm.job, warm.number);
            thread::spawn(move || {
                let room = pair::room_for_another(number);
                let mut pair = agent.pair();
                if pair.is_for(job) {
                    pair.answer(room);
                }
            });
        }
    }

    /// The command of a piece, with the program it asks for where this machine has it.
    fn command(&self, piece: &Piece) -> Result<Vec<String>> {
        let mut command = piece.command.clone();
        if let (Some(program), Some(first)) = (&piece.program, command.first_mut()) {
            let path = self.blenders.get(&program.version).filter(|_| program.name == BLENDER);
            let path = path.and_then(|path| path.to_str());
            *first = path.ok_or("it is not the version that was asked for")?.into();
        }
        Ok(command)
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
            let (large, missing): (Vec<_>, Vec<&Blob>) = blobs
                .filter(|blob| !self.store.has(&blob.hash) && asked.insert(blob.hash))
                .partition(|blob| blob.size >= LARGE);
            large.into_iter().try_for_each(|blob| self.bring(turn, blob))?;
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

    /// A large file: if this machine has it, or is bringing it.
    fn share(&self, hash: &Hash) -> Option<Arc<Share>> {
        let shares = self.shares.lock().expect("the list is never left broken");
        shares.get(hash).cloned().or_else(|| {
            let path = self.store.path(hash);
            let blob = Blob { hash: *hash, size: fs::metadata(&path).ok()?.len() };
            Share::whole(blob, &path).ok().map(Arc::new)
        })
    }

    /// Answers the machines that want parts of the files that are here.
    fn welcome(self: Arc<Self>) {
        let host = Host::new(&self.identity).expect("the same key already made a call");
        for socket in self.listener.incoming().flatten() {
            if self.guests.fetch_add(1, Ordering::Relaxed) >= MOST_CALLS {
                self.guests.fetch_sub(1, Ordering::Relaxed);
                continue;
            }
            let (agent, host) = (self.clone(), host.clone());
            thread::spawn(move || {
                // Whoever fails gets the file from another place.
                let _ = agent.receive_guest(&host, socket);
                agent.guests.fetch_sub(1, Ordering::Relaxed);
            });
        }
    }

    fn receive_guest(&self, host: &Host, socket: TcpStream) -> Result<()> {
        let mut channel = host.answer(socket)?;
        self.line.ask(&Request::Knows(channel.peer))?;
        let first: share::Turn = channel.receive()?;
        let share = self.share(&first.hash).ok_or("that file is not here")?;
        share.trade(&mut channel, Some(first))
    }

    /// Calls a machine to give each other parts of a file. A firewall may be in
    /// the way: then it calls this one, or the coordinator gives it all.
    fn visit(&self, Neighbour { key, address, blob }: Neighbour) {
        let Some(share) = self.share(&blob.hash) else { return };
        let identity = self.identity.clone();
        thread::spawn(move || {
            let channel = Channel::call(&address, &identity, key);
            channel.and_then(|mut channel| share.trade(&mut channel, None))
        });
    }

    /// Brings a large file, from the coordinator and from whoever has some of it.
    fn bring(&self, turn: Turn, blob: &Blob) -> Result<()> {
        let part = self.store.part();
        let share = Arc::new(Share::new(blob.clone(), part.clone())?);
        let shares = || self.shares.lock().expect("the list is never left broken");
        shares().insert(blob.hash, share.clone());
        let brought = self.gather(turn, &share);
        shares().remove(&blob.hash);
        brought?;
        share.close();
        if blob_of(&part)? != *blob {
            // Somebody gave a bad part. The coordinator has it all.
            return self.line.get(&[blob], |_, bytes| self.store.receive(blob, |file| bytes(file)));
        }
        self.store.keep(blob, &part)?;
        share.finished();
        Ok(())
    }

    fn gather(&self, turn: Turn, share: &Share) -> Result<()> {
        let ask = || self.line.ask(&Request::Share(share.blob.hash));
        let Reply::Neighbours(others) = ask()? else { return Err(surprise()) };
        others.into_iter().for_each(|other| self.visit(other));
        while !share.is_whole() {
            let lacks = share.lacks();
            if !lacks.is_empty() {
                self.persist(&[turn], || self.line.part(share, lacks.clone()))?;
            }
            if !self.holds(turn) {
                return Err("it was no longer wanted".into());
            }
        }
        Ok(())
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
