//! The machine that works: it asks for pieces, runs them and sends what they made.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::board::{AWAY, once};
use crate::channel::{Channel, Host};
use crate::health;
use crate::id::{Hash, Key};
use crate::identity::Identity;
use crate::limits;
use crate::line::{Line, Pool, accepted, ask, is_network, surprise};
use crate::link::{Links, MOST_WAYS, Mate, NEAR, Reached, Ring, Way};
use crate::near;
use crate::need::{Gauge, Memory, Need, Spent, spare};
use crate::pair::{self, Pair, Then};
use crate::process::{self, Group};
use crate::programs::{Programs, SOBRAS, VERSION, variable};
use crate::protocol::{Machine, Outcome, PORT, Piece, PieceId, Printed, Reply, Request};
use crate::share::{Half, LARGE, Share};
use crate::store::{Blob, Named, Store, blob_of, inside, matches, walk};
use crate::swarm::Neighbour;
use crate::warm::{BESIDE, Beside, Give, Other, Told, Warm};

mod checkpoint;

/// Where what a piece prints is kept, in its folder.
const OUTPUT: &str = "output";
const ERRORS: &str = "errors";
/// The most of its end that is read to follow it.
const LINE: u64 = 400;
/// Text up to this long goes inside the message.
const SHORT: u64 = 16 * 1024;
/// How many times to try what the network may have broken.
const PERSISTENCE: u64 = 10;
/// Results in one message, which each may have twice `SHORT` of text.
const MOST_TOLD: usize = 500;
/// How often to ask a card what slows it down.
const CHECKUP: Duration = Duration::from_secs(60);
/// How often to look at the battery and the keyboard.
const LOOK: Duration = Duration::from_secs(5);
/// How often to look at the memory while something runs: the less there is, the
/// more, as if somebody took these bytes each second.
const WATCH: [Duration; 2] = [Duration::from_millis(50), Duration::from_millis(500)];
const FILL: f64 = 4e9;
/// How long what was stopped may take to end.
const SETTLE: Duration = Duration::from_secs(1);
/// What a piece uses is told before it ends if it takes longer than this. The
/// beginning of a program says little of the rest.
const TELLING: Duration = Duration::from_secs(5);
/// What a program uses says nothing until it has started.
const STARTED: Duration = Duration::from_millis(250);
/// The least time between two messages that only have words of answers.
const WORDS: Duration = Duration::from_millis(25);
/// Below this, stopping a piece gives nothing back.
const SMALL: u64 = 64 << 20;
/// Without memory, this part of it is got back at once: what runs goes on growing.
/// A piece alone that takes less is not stopped, because it is not its fault.
const PART_BACK: u64 = 4;
/// How long memory has to lack before the only piece is stopped: a program that closes, or
/// one that opens, may take it for a moment.
const PATIENCE: Duration = Duration::from_secs(3);
/// How long a command that stays open may wait for its next piece.
const WARMTH: Duration = Duration::from_secs(10);
/// Machines that may ask for parts of files at once.
const MOST_CALLS: usize = 64;
/// How often to ask a machine of a team that has not started, and for how long.
const AGAIN: Duration = Duration::from_millis(100);
const RINGING: Duration = Duration::from_secs(25);
/// How long it is remembered that a machine has to be asked to call, and that it cannot.
const DEAF: Duration = Duration::from_secs(600);
const UNREACHED: Duration = Duration::from_secs(120);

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
    half: Half,
    guests: AtomicUsize,
    /// What joins the programs of the teams in hand with the others, by job.
    links: Mutex<HashMap<u64, Arc<Links>>>,
    /// Machines that did not answer when this one called, since when, and why if they could not
    /// call it either. To find it out takes seconds each time.
    walls: Mutex<HashMap<Key, (Instant, Option<String>)>>,
    store: Store,
    work: PathBuf,
    machine: Machine,
    programs: Programs,
    limits: Limits,
    /// What it has in hand, with the command once it runs.
    held: Mutex<HashMap<PieceId, Hold>>,
    turns: AtomicU64,
    hands: Mutex<Hands>,
    /// Commands that stay open, while they have no piece or can take another.
    warm: Mutex<Vec<Arc<Warm>>>,
    /// Pieces that share a command wait here for the first one to open it.
    opening: Mutex<()>,
    /// What the commands that stay open took, and what they thought, by job.
    sizes: Mutex<BTreeMap<u64, (u64, u64)>>,
    /// Whether two pieces at once are worth it in the job in hand, and how many
    /// open commands have one now.
    pair: Mutex<Pair>,
    telling: AtomicUsize,
    /// Memory for pieces, with what they use now.
    room: AtomicU64,
    /// Pieces that were stopped because there was no more, and how much one used.
    squeezed: Mutex<HashMap<u64, (u64, bool)>>,
    /// What the pieces that start their own command use.
    gauge: Mutex<Gauge>,
    /// Looks at the memory while something runs.
    watcher: OnceLock<thread::Thread>,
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

/// What a machine that calls another wants.
#[derive(Serialize, Deserialize)]
enum Guest {
    /// To give each other parts of a file.
    File(Hash),
    /// To join two programs of a team.
    Way(Way),
}

/// What joins a piece with its team, until it ends.
struct Team {
    agent: Arc<Agent>,
    job: u64,
    links: Arc<Links>,
    well: bool,
}

impl Drop for Team {
    fn drop(&mut self) {
        self.agent.links.lock().expect("the list is never left broken").remove(&self.job);
        self.links.end(self.well);
    }
}

/// A piece in hand. The same one may be given back and come again: `turn`
/// tells one time from the other.
struct Hold {
    turn: u64,
    group: Option<Group>,
    /// Whether its command does others of its job at the same time.
    shared: bool,
    /// Whether its command stays when it has none.
    stays: bool,
}

/// A piece, this time.
#[derive(Clone, Copy)]
struct Turn {
    id: PieceId,
    turn: u64,
}

/// What runs, and the pieces that wait for threads or memory.
#[derive(Default)]
struct Hands {
    waiting: VecDeque<(Piece, u64)>,
    /// What runs, by its turn.
    running: BTreeMap<u64, Run>,
}

impl Hands {
    fn threads(&self) -> usize {
        once(self.running.values().map(|run| (run.id.job, run.shared, run.threads))).sum()
    }

    fn memory(&self) -> u64 {
        once(self.running.values().map(|run| (run.id.job, run.shared, run.memory))).sum()
    }

    /// The memory that they take now, as far as it was seen.
    fn taken(&self) -> u64 {
        let seen = |run: &Run| if run.looked.is_some() { run.need.memory } else { run.memory };
        once(self.running.values().map(|run| (run.id.job, run.shared, seen(run)))).sum()
    }
}

/// A command that runs, or that is about to.
struct Run {
    id: PieceId,
    /// Whether its command does others of its job at the same time.
    shared: bool,
    threads: usize,
    /// What it uses, or what others of its job did.
    memory: u64,
    /// What it uses is not known: to be seen.
    measured: bool,
    since: Instant,
    /// When its command took up the piece, and the processor it had spent by then.
    base: Option<(Instant, f64)>,
    /// Its command is still starting, and what it uses is not of the piece.
    loading: bool,
    looked: Option<Instant>,
    need: Need,
    /// The last line it was heard to print, if somebody follows it.
    heard: Option<String>,
}

impl Run {
    fn is_due(&self) -> bool {
        let every = if self.measured { WATCH[1] } else { LOOK };
        self.looked.map_or(self.since.elapsed() > STARTED, |looked| looked.elapsed() > every)
    }

    /// Notes what it uses. Returns it if the coordinator should know.
    fn see(&mut self, spent: Spent, all: usize) -> Option<Need> {
        self.looked = Some(Instant::now());
        let (since, cpu) = *self.base.get_or_insert((Instant::now(), spent.cpu));
        let now = Spent { cpu: spent.cpu - cpu, ..spent }.over(since.elapsed().as_secs_f64());
        let before = self.need;
        // The threads are an average, and the rest only grows.
        self.need = Need { cores: now.cores, ..before.with(now) };
        self.memory = self.memory.max(now.memory);
        let more =
            self.need.card != before.card || self.need.memory > before.memory + before.memory / 10;
        if self.loading || since.elapsed() < TELLING || !(self.measured || more) {
            return None;
        }
        if std::mem::take(&mut self.measured) {
            self.threads = self.need.threads(all);
        }
        Some(self.need)
    }
}

/// The place of a command. Once it ends, the next one starts.
struct Busy {
    agent: Arc<Agent>,
    turn: u64,
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.agent.hands().running.remove(&self.turn);
        self.agent.start_waiting();
    }
}

enum News {
    Exited,
    Uses(Need),
    Says(String),
    /// Something it gives before it ends, and how many it gave before.
    Gives(usize, String),
    /// It left these to go on from there.
    /// How much was done, if they say it.
    Saved(Vec<Named>, Option<f64>),
    Done(Outcome),
}

/// The last line with something in it. A bar that is drawn again and again in the same
/// place is many lines, and what gives it colour is left out.
fn last_line(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(LINE)))?;
    let mut end = Vec::new();
    file.read_to_end(&mut end)?;
    let text = String::from_utf8_lossy(&end);
    let mut lines = text.split(['\n', '\r']).map(str::trim);
    let line = lines.rfind(|line| !line.is_empty()).ok_or("it has printed nothing")?;
    Ok(line.chars().filter(|letter| !letter.is_control()).collect())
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
        mut programs: Programs,
    ) -> Result<Arc<Self>> {
        programs.insert(SOBRAS.into(), [(VERSION.into(), std::env::current_exe()?)].into());
        let alone = File::create(home.join("agent.lock"))?;
        alone.try_lock().map_err(|_| "Sobras is already working on this machine")?;
        let work = home.join("work");
        if work.exists() {
            fs::remove_dir_all(&work)?;
        }
        fs::create_dir_all(&work)?;
        let (total, available) =
            Memory::new().map_or((u64::MAX, u64::MAX), |mut memory| memory.read());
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
            half: Half::default(),
            guests: AtomicUsize::new(0),
            links: Mutex::default(),
            walls: Mutex::default(),
            store: Store::open(home.join("files"), room)?,
            work,
            machine: Machine {
                host: sysinfo::System::host_name().unwrap_or_else(|_| "unknown".into()),
                os: std::env::consts::OS.into(),
                threads,
                run,
                programs: programs
                    .iter()
                    .map(|(name, versions)| (name.clone(), versions.keys().cloned().collect()))
                    .collect(),
                port,
                memory: total - spare(total).min(total),
                near: None,
                bf16: health::bf16(),
            },
            programs,
            limits,
            held: Mutex::default(),
            turns: AtomicU64::new(0),
            hands: Mutex::default(),
            warm: Mutex::default(),
            opening: Mutex::default(),
            sizes: Mutex::default(),
            pair: Mutex::new(Pair::new(0)),
            telling: AtomicUsize::new(0),
            room: AtomicU64::new(available.saturating_sub(spare(total))),
            squeezed: Mutex::default(),
            gauge: Mutex::default(),
            watcher: OnceLock::new(),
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
        let agent = self.clone();
        thread::spawn(move || agent.feel());
        let agent = self.clone();
        let watcher = thread::spawn(move || agent.watch());
        let _ = self.watcher.set(watcher.thread().clone());
        let mut said = String::new();
        loop {
            let error = self.attend().expect_err("it only returns when something fails");
            // The same trouble is told once, however long it lasts.
            if error.to_string() != said {
                said = error.to_string();
                eprintln!("{said}. Trying again until it works");
            }
            // By then the coordinator has given up the jobs, or is gone.
            self.cool(|warm| Arc::strong_count(warm) > 1 || warm.idle() < AWAY);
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
        // It may be in another house than the last time.
        let machine = Machine { near: near::own(), ..self.machine.clone() };
        match self.timed(|| ask(&mut channel, &Request::Join(machine)))? {
            Reply::Unapproved => {
                self.drop_all();
                let key = self.line.key().short();
                return Err(format!("waiting for approval, with `sobras approve {key}`").into());
            }
            reply => match accepted(reply)? {
                Reply::Here(nearer) => {
                    self.line.nearer(nearer);
                    self.walls.lock().expect("a list is never left broken").clear();
                }
                _ => return Err(surprise()),
            },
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
            self.cool(|warm| {
                Arc::strong_count(warm) > 1
                    || !warm.is_gone() && (warm.stays || warm.idle() < WARMTH)
            });
            self.half.forget();
            let waits = self.waits();
            let holding = self.held().keys().copied().collect();
            let trip = self.trip.load(Ordering::Relaxed) as f64 / 1e6;
            let paired = self.pair().job();
            let room = self.room.load(Ordering::Relaxed);
            let request = Request::Next {
                holding,
                paused: paused.is_some(),
                paired,
                room,
                trip,
                waits: waits.clone(),
            };
            match ask(&mut channel, &request)? {
                Reply::Work { pieces, drop, over, calls, rings } => {
                    if !over.is_empty() {
                        self.cool(|warm| !over.contains(&warm.job));
                        let mut sizes = self.sizes.lock().expect("the list is never left broken");
                        sizes.retain(|job, _| !over.contains(job));
                    }
                    calls.into_iter().for_each(|call| self.visit(call));
                    for ring in rings {
                        let agent = self.clone();
                        thread::spawn(move || agent.answer_ring(ring));
                    }
                    drop.iter().for_each(|id| self.drop_piece(id, over.contains(&id.job)));
                    for piece in pieces {
                        let turn = self.turns.fetch_add(1, Ordering::Relaxed);
                        let (shared, stays) = (piece.shared, piece.stays);
                        self.held().insert(piece.id, Hold { turn, group: None, shared, stays });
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

    /// Starts the pieces that there is room for, in the order they came.
    fn start_waiting(self: &Arc<Self>) {
        let mut hands = self.hands();
        while let Some((piece, turn)) = hands.waiting.pop_front() {
            if !self.holds(Turn { id: piece.id, turn }) {
                continue;
            }
            let threads = piece.threads.min(self.machine.threads);
            let room = self.room.load(Ordering::Relaxed);
            let mut running = hands.running.values();
            let joins = piece.shared && running.any(|run| run.id.job == piece.id.job)
                || piece.stays && self.opened().iter().any(|warm| warm.job == piece.id.job);
            // Alone it always starts: nobody could make more room for it.
            if !(hands.running.is_empty() || joins)
                && (threads + hands.threads() > self.machine.threads
                    || piece.memory + hands.memory() > room)
            {
                hands.waiting.push_front((piece, turn));
                return;
            }
            let run = Run {
                id: piece.id,
                shared: piece.shared,
                threads,
                memory: piece.memory,
                measured: piece.measured,
                since: Instant::now(),
                base: None,
                loading: false,
                looked: None,
                need: Need::default(),
                heard: piece.follow.then(String::new),
            };
            hands.running.insert(turn, run);
            if let Some(watcher) = self.watcher.get() {
                watcher.unpark();
            }
            let busy = Busy { agent: self.clone(), turn };
            thread::spawn(move || busy.agent.clone().perform(&piece, turn, busy));
        }
    }

    /// While something runs, sees what it uses and that the memory does not end.
    fn watch(self: Arc<Self>) {
        let Some(mut memory) = Memory::new() else { return };
        let (mut looked, mut short) = (Instant::now(), None);
        loop {
            let (total, available) = memory.read();
            let left = available.saturating_sub(spare(total));
            let since = (left == 0).then(|| *short.get_or_insert_with(Instant::now));
            short = since;
            let idle = self.hands().running.is_empty();
            if idle {
                // What stays open is closed by then, and gives back its memory.
                thread::park_timeout(WARMTH + LOOK);
                if self.hands().running.is_empty() {
                    let (total, available) = memory.read();
                    self.room.store(available.saturating_sub(spare(total)), Ordering::Relaxed);
                }
                continue;
            }
            // Below half of what stays free, the system could stop anything.
            let sure = |since: Instant| since.elapsed() > PATIENCE || available < spare(total) / 2;
            if since.is_some_and(|since| self.relieve(total, sure(since))) {
                continue;
            }
            self.look();
            if looked.elapsed() > LOOK {
                looked = Instant::now();
                let taken = self.hands().taken();
                self.room.store(left + taken, Ordering::Relaxed);
                self.start_waiting();
                self.listen();
            }
            thread::sleep(Duration::from_secs_f64(left as f64 / FILL).clamp(WATCH[0], WATCH[1]));
        }
    }

    /// While a piece uses a graphics card, tells what slows the card down. What is seen only
    /// once may be for a moment.
    fn feel(&self) {
        let (mut before, mut told) = (Vec::new(), Vec::new());
        loop {
            thread::sleep(CHECKUP);
            if !self.hands().running.values().any(|run| run.need.card) {
                before.clear();
                continue;
            }
            // Without such a card there will be none later either.
            let Some(now) = health::look() else { return };
            let stays: Vec<_> =
                now.iter().filter(|(trouble, _)| before.contains(trouble)).cloned().collect();
            before = now.iter().map(|(trouble, _)| *trouble).collect();
            let (troubles, why): (Vec<_>, Vec<_>) = stays.into_iter().unzip();
            // Again each time: the coordinator forgets it if the machine goes and comes back.
            if !(told.is_empty() && why.is_empty()) {
                if told != troubles {
                    why.iter().for_each(|why| eprintln!("this machine goes slower: {why}"));
                }
                told = troubles;
                // In a minute there is another chance.
                let _ = self.line.ask(&Request::Slow(why));
            }
        }
    }

    /// Tells the last line that each piece has printed, if somebody follows it.
    fn listen(&self) {
        let mut news = Vec::new();
        for (turn, run) in &mut self.hands().running {
            let Some(heard) = &mut run.heard else { continue };
            let folder = self.work.join(turn.to_string());
            let mut lines = [OUTPUT, ERRORS].into_iter().map(|name| last_line(&folder.join(name)));
            if let Some(line) = lines.find_map(Result::ok).filter(|line| line != heard) {
                heard.clone_from(&line);
                news.push((Turn { id: run.id, turn: *turn }, News::Says(line)));
            }
        }
        news.into_iter().for_each(|(turn, news)| self.tell(turn, news));
    }

    /// The commands that run, with their turn: of those with several pieces, the first.
    /// The last one to start goes last.
    fn groups(&self) -> Vec<(u64, PieceId, Group)> {
        let turns: Vec<_> =
            self.hands().running.iter().map(|(turn, run)| (*turn, run.id)).collect();
        let held = self.held();
        let mut shared = HashSet::new();
        let group = |(turn, id): (u64, PieceId)| {
            let hold = held.get(&id).filter(|hold| hold.turn == turn)?;
            let group = hold.group.clone()?;
            (!hold.shared || shared.insert(id.job)).then_some((turn, id, group))
        };
        turns.into_iter().filter_map(group).collect()
    }

    /// Looks at what the pieces use: often if nothing is known of their job.
    fn look(self: &Arc<Self>) {
        let mut groups = self.groups();
        let hands = self.hands();
        groups.retain(|(turn, ..)| hands.running.get(turn).is_some_and(Run::is_due));
        drop(hands);
        if groups.is_empty() {
            return;
        }
        let all: Vec<_> = groups.iter().map(|(_, _, group)| group.clone()).collect();
        for ((turn, id, _), spent) in groups.into_iter().zip(Group::spent_by(&all)) {
            let mut hands = self.hands();
            let run = hands.running.get_mut(&turn);
            let Some(need) = run.and_then(|run| run.see(spent, self.machine.threads)) else {
                continue;
            };
            drop(hands);
            self.tell(Turn { id, turn }, News::Uses(need));
            self.start_waiting();
        }
    }

    /// Stops what it takes to get memory back, and a piece that is alone only if it is sure
    /// that it lacks. Returns whether there was what to stop.
    fn relieve(&self, total: u64, sure: bool) -> bool {
        let mut open = self.opened();
        let count = open.len();
        // Those that others have too are at work.
        open.retain(|warm| Arc::strong_count(warm) > 1);
        if open.len() < count {
            return true;
        }
        drop(open);
        let (turns, groups): (Vec<_>, Vec<_>) =
            self.groups().into_iter().map(|(turn, _, group)| (turn, group)).unzip();
        let used: Vec<u64> = Group::spent_by(&groups).iter().map(|spent| spent.memory).collect();
        let (count, largest) = (used.len(), used.iter().copied().max().unwrap_or(0));
        let enough = total / PART_BACK;
        if count == 1 && !sure || largest < if count == 1 { enough } else { SMALL } {
            return false;
        }
        let (mut stopped, mut back) = (Vec::new(), 0);
        // The last to start loses the least, if it is one of those that weigh.
        // One always goes on.
        for at in (0..count).rev().filter(|at| used[*at] >= largest / 2) {
            if back >= enough || (count > 1 && stopped.len() == count - 1) {
                break;
            }
            for turn in self.together(turns[at]) {
                self.squeezed().insert(turn, (largest, count == 1));
            }
            groups[at].end();
            back += used[at];
            stopped.push(turns[at]);
        }
        eprintln!("there is no memory left: stopped {} of {count} pieces", stopped.len());
        // Once they have ended, the system has it back.
        let start = Instant::now();
        while start.elapsed() < SETTLE
            && stopped.iter().any(|turn| self.hands().running.contains_key(turn))
        {
            thread::sleep(WATCH[0] / 5);
        }
        true
    }

    /// The pieces that are in the same command as this one, and this one.
    fn together(&self, turn: u64) -> Vec<u64> {
        let held = self.held();
        let job = held.iter().find(|(_, hold)| hold.turn == turn && hold.shared);
        let job = job.map(|(id, _)| id.job);
        let with = |id: &PieceId, hold: &Hold| Some(id.job) == job && hold.group.is_some();
        let turns = held.iter().filter(|(id, hold)| hold.turn == turn || with(id, hold));
        turns.map(|(_, hold)| hold.turn).collect()
    }

    fn squeezed(&self) -> MutexGuard<'_, HashMap<u64, (u64, bool)>> {
        self.squeezed.lock().expect("the list is never left broken")
    }

    fn drop_piece(&self, id: &PieceId, over: bool) {
        let mut held = self.held();
        let Some(Hold { group: Some(group), shared, stays, turn }) = held.remove(id) else {
            return;
        };
        if stays && !over {
            drop(held);
            // If it is still opening, it will see that this one is gone.
            let warm = self.opened().iter().find(|warm| warm.job == id.job).cloned();
            return warm.iter().for_each(|warm| warm.leave(turn));
        }
        // The others that it has are still wanted.
        if shared && held.keys().any(|other| other.job == id.job) {
            return;
        }
        drop(held);
        if shared {
            self.cool(|warm| warm.job != id.job);
        }
        group.end();
    }

    /// The open jobs whose command is here, or is about to be.
    fn waits(&self) -> Vec<u64> {
        let opened = self.opened();
        let mut jobs: Vec<_> = opened.iter().filter(|warm| warm.stays).map(|it| it.job).collect();
        drop(opened);
        jobs.extend(self.held().iter().filter(|(_, hold)| hold.stays).map(|(id, _)| id.job));
        jobs.sort_unstable();
        jobs.dedup();
        jobs
    }

    /// What is known of the commands that stay open, for the one of a job.
    fn beside(&self, job: u64) -> Beside {
        let opened: Vec<u64> = self.opened().iter().map(|warm| warm.job).collect();
        let sizes = self.sizes.lock().expect("the list is never left broken");
        let others = sizes.iter().filter(|(its, _)| **its != job);
        let others = others.map(|(its, &(took, thought))| Other {
            took,
            thought,
            open: opened.contains(its),
        });
        Beside {
            closed: false,
            took: sizes.get(&job).map(|(took, _)| *took),
            busy: opened.iter().any(|open| *open != job),
            others: others.collect(),
        }
    }

    /// Closes the command that stays open and is idle since longer, for the one of a job
    /// to fit.
    fn make_room(&self, job: u64) -> Beside {
        let mut opened = self.opened();
        let idle = opened.iter().enumerate().filter(|(_, warm)| Arc::strong_count(warm) == 1);
        let oldest = idle.max_by_key(|(_, warm)| warm.idle()).map(|(place, _)| place);
        let oldest = oldest.map(|place| opened.remove(place));
        drop(opened);
        let closed = oldest.is_some();
        // It is gone when this ends.
        drop(oldest);
        Beside { closed, ..self.beside(job) }
    }

    fn opened(&self) -> MutexGuard<'_, Vec<Arc<Warm>>> {
        self.warm.lock().expect("the list is never left broken")
    }

    /// Ends the open commands that do not pass, once they have no piece.
    fn cool(&self, keep: impl FnMut(&Arc<Warm>) -> bool) {
        self.opened().retain(keep);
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
        let outcome = match self.squeezed().remove(&turn.turn) {
            Some((memory, alone)) => Outcome::Squeezed { memory, alone },
            None => outcome,
        };
        self.tell(turn, News::Done(outcome));
    }

    fn tell(&self, turn: Turn, news: News) {
        self.untold.lock().expect("a list is never left broken").push((turn, news));
        self.bell.notify_one();
    }

    /// Tells the coordinator what ended. While a message is on its way, the
    /// news for the next one gather.
    fn report(&self) {
        let mut next = Instant::now();
        loop {
            let mut untold = self.untold.lock().expect("a list is never left broken");
            while untold.is_empty() {
                untold = self.bell.wait(untold).expect("a list is never left broken");
            }
            while untold.iter().all(|(_, news)| matches!(news, News::Gives(..))) {
                let left = next.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                untold = self.bell.wait_timeout(untold, left).expect("no list is left broken").0;
            }
            next = Instant::now() + WORDS;
            let count = untold.len().min(MOST_TOLD);
            let news: Vec<_> = untold.drain(..count).collect();
            drop(untold);
            let (mut exited, mut needs, mut longest) = (Vec::new(), Vec::new(), 0.0_f64);
            let (mut done, mut ended, mut lines) = (Vec::new(), Vec::new(), Vec::new());
            let (mut parts, mut saved) = (Vec::new(), Vec::new());
            for (turn, news) in news.into_iter().filter(|(turn, _)| self.holds(*turn)) {
                match news {
                    News::Exited => exited.push(turn.id),
                    News::Uses(need) => needs.push((turn.id, need)),
                    News::Says(line) => lines.push((turn.id, line)),
                    News::Gives(from, text) => parts.push((turn.id, from, text)),
                    News::Saved(files, at) => saved.push((turn.id, files, at)),
                    News::Done(outcome) => {
                        if let Outcome::Ended { seconds, .. } = outcome {
                            longest = longest.max(seconds);
                        }
                        done.push((turn.id, outcome));
                        ended.push(turn);
                    }
                }
            }
            let some = !(exited.is_empty() && needs.is_empty() && lines.is_empty());
            if !some && parts.is_empty() && saved.is_empty() && done.is_empty() {
                continue;
            }
            let waits = self.waits();
            let report = Request::Report { exited, needs, lines, parts, saved, done, waits };
            // If it does not get there, the coordinator gives the pieces to others.
            let _ = self.insist(&ended, longest, || self.timed(|| self.line.ask(&report)));
            let mut held = self.held();
            for Turn { id, turn } in ended {
                if held.get(&id).is_some_and(|hold| hold.turn == turn) {
                    held.remove(&id);
                }
            }
        }
    }

    /// Tries again what fails, while any of these pieces is still wanted.
    fn persist<T>(&self, turns: &[Turn], attempt: impl FnMut() -> Result<T>) -> Result<T> {
        self.insist(turns, 0.0, attempt)
    }

    /// The same and, if it is the network that fails, for as long as it took to do what
    /// would be lost.
    fn insist<T>(
        &self,
        turns: &[Turn],
        seconds: f64,
        mut attempt: impl FnMut() -> Result<T>,
    ) -> Result<T> {
        let (mut tries, start) = (0, Instant::now());
        loop {
            tries += 1;
            let worth = start.elapsed().as_secs_f64() < seconds;
            let go_on = |error| tries < PERSISTENCE || worth && is_network(error);
            match attempt() {
                Err(error) if go_on(&error) && turns.iter().any(|turn| self.holds(*turn)) => {
                    thread::sleep(Duration::from_millis(200 * tries.min(PERSISTENCE)));
                }
                result => return result,
            }
        }
    }

    fn work(&self, piece: &Piece, turn: Turn, busy: Busy) -> Result<Outcome> {
        let scratch = Scratch(self.work.join(turn.turn.to_string()));
        let folder = scratch.0.join("piece");
        fs::create_dir_all(&folder)?;
        let printed = [scratch.0.join(OUTPUT), scratch.0.join(ERRORS)];
        let files = [File::create(&printed[0])?, File::create(&printed[1])?];
        // What another job left open takes memory that this one may need.
        self.cool(|warm| warm.job == piece.id.job || warm.stays && piece.stays);
        let (code, seconds, size, need, inputs) = match &piece.item {
            Some(item) => {
                let ended = self.tell_warm(turn, piece, item, &folder, files, &busy)?;
                (ended.0, ended.1, ended.2, ended.3, Arc::default())
            }
            None => {
                let inputs = self.furnish(turn, piece, &folder)?;
                self.restore(turn, piece, &folder)?;
                let team = piece.team.then(|| busy.agent.team(turn)).transpose()?;
                let mut env = self.env(piece);
                env.extend(team.iter().flat_map(|team| team.links.env()));
                let start = Instant::now();
                let [output, errors] = files.map(Stdio::from);
                let pipes = [Stdio::null(), output, errors];
                let command = self.command(piece)?;
                let running = process::start(&command, &folder, &env, piece.threads, pipes)
                    .map_err(|error| format!("cannot run {}: {error}", piece.command[0]))?;
                self.grip(turn, Some(running.group()), false);
                self.begin(turn, 0.0, false);
                let (code, mut spent) = thread::scope(|scope| {
                    let (_runs, ended) = channel::<()>();
                    if !piece.checkpoint.is_empty() {
                        scope.spawn(|| self.save_often(turn, piece, [&scratch.0, &folder], ended));
                    }
                    running.wait()
                })?;
                let seconds = start.elapsed().as_secs_f64();
                if let Some(mut team) = team {
                    team.well = code == 0;
                    if let Some(trouble) = team.links.trouble().filter(|_| !team.well) {
                        return Err(trouble.into());
                    }
                }
                if let Some(run) = self.hands().running.get(&turn.turn) {
                    spent.memory = spent.memory.max(run.need.memory);
                    spent.card |= run.need.card;
                }
                let mut gauge = self.gauge.lock().expect("a sum is never left broken");
                (code, seconds, 1.0, gauge.add(turn.id.job, spent, seconds), inputs)
            }
        };
        drop(busy);
        if self.squeezed().contains_key(&turn.turn) {
            return Err("there was no memory left".into());
        }
        if !self.holds(turn) {
            return Err("it was no longer wanted".into());
        }
        let given: HashSet<&str> = inputs.iter().map(|input| input.name.as_str()).collect();
        let mut made = walk(&folder, false)?;
        let skip = |name: &str| {
            piece.skip.iter().chain(&piece.checkpoint).any(|pattern| matches(pattern, name))
        };
        made.retain(|(name, _)| !given.contains(name.as_str()) && !skip(name));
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
        self.insist(&[turn], seconds, || self.line.put_missing(files.clone()))
            .map_err(|error| format!("cannot send the files: {error}"))?;
        let [output, errors] = printed.map(|path| self.printed(turn, &path));
        let files = made.into_iter().map(|(file, _)| file).collect();
        Ok(Outcome::Ended { code, output: output?, errors: errors?, files, seconds, size, need })
    }

    /// Notes what to end if a piece is no longer wanted, or ends it now if it is late.
    fn grip(&self, turn: Turn, group: Option<Group>, stays: bool) -> bool {
        let mut held = self.held();
        // Others may be in the same command.
        let shared = held.iter().any(|(id, hold)| hold.shared && id.job == turn.id.job);
        match held.get_mut(&turn.id) {
            Some(hold) if hold.turn == turn.turn => {
                hold.group = group;
                true
            }
            _ if shared || stays => false,
            _ => {
                group.iter().for_each(Group::end);
                false
            }
        }
    }

    /// Notes when a command takes up a piece, or that it is still starting.
    fn begin(&self, turn: Turn, cpu: f64, loading: bool) {
        if let Some(run) = self.hands().running.get_mut(&turn.turn) {
            (run.base, run.loading) = (Some((Instant::now(), cpu)), loading);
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
    ) -> Result<(i32, f64, f64, Option<Need>)> {
        // Two that shared the machine are one too many when a piece takes it whole.
        self.cool(|warm| warm.threads >= piece.threads);
        let alone = piece.shared.then(|| self.opening.lock().expect("it holds nothing"));
        if !self.holds(turn) {
            return Err("it was no longer wanted".into());
        }
        let its = |warm: &&Arc<Warm>| warm.job == piece.id.job;
        let open = if piece.shared {
            self.opened().iter().find(its).cloned()
        } else {
            self.opened().pop()
        };
        let fresh = open.is_none();
        let warm = match open {
            Some(warm) => warm,
            None => {
                let scratch = Scratch(self.work.join(format!("{}-warm", turn.turn)));
                let place = scratch.0.join("piece");
                fs::create_dir_all(&place)?;
                self.furnish(turn, piece, &place)?;
                let (job, command) = (piece.id.job, self.command(piece)?);
                let mut env = self.env(piece);
                if piece.stays {
                    env.push((BESIDE.into(), serde_json::to_string(&self.beside(job))?));
                }
                let team = piece.team.then(|| busy.agent.team(turn)).transpose()?;
                env.extend(team.iter().flat_map(|team| team.links.env()));
                let warm =
                    Warm::start(job, command, place, env, piece.threads, piece.stays, scratch);
                let mut warm =
                    warm.map_err(|error| format!("cannot run {}: {error}", piece.command[0]))?;
                if let Some(team) = team {
                    warm.keep(team);
                }
                Arc::new(warm)
            }
        };
        self.grip(turn, Some(warm.group()), piece.stays);
        let mut ready = Ok(0.0);
        if fresh {
            self.begin(turn, 0.0, true);
            ready = warm.ready(&mut output, || self.make_room(piece.id.job))?;
            if let Some(size) = warm.size() {
                self.sizes.lock().expect("the list is never left broken").insert(warm.job, size);
            }
            self.begin(turn, *ready.as_ref().unwrap_or(&0.0), false);
        }
        if piece.shared && fresh && ready.is_ok() {
            self.opened().push(warm.clone());
        }
        drop(alone);
        if piece.stays && !self.holds(turn) {
            return Err("it was no longer wanted".into());
        }
        // Loading is not part of what a piece takes: it is done once.
        let others = self.telling.fetch_add(1, Ordering::Relaxed);
        let (agent, given) = (busy.agent.clone(), AtomicUsize::new(0));
        let give = move |text| {
            let from = given.fetch_add(1, Ordering::Relaxed);
            agent.tell(turn, News::Gives(from, text));
        };
        let give = piece.shared.then_some(Box::new(give) as Give);
        let told = ready.map(|_| warm.work(turn.turn, item, folder, give, &mut output));
        let still = self.telling.fetch_sub(1, Ordering::Relaxed) - 1;
        let told = told.unwrap_or_else(|code| Ok(Told::ended(code)))?;
        if piece.pairs {
            let others = (others == still).then_some(others);
            busy.agent.compare(&warm, &told, others);
        }
        if let Ok(0) = told.code {
            // Only what it said that is for whoever asked.
            output.set_len(0)?;
            output.rewind()?;
            output.write_all(&told.said)?;
        } else {
            std::io::copy(&mut File::open(&warm.errors)?, &mut errors)?;
        }
        // From here on it works for another piece, whatever happens to this one.
        // If this one was no longer wanted, the command was ended with it.
        if told.code.is_err() {
            self.opened().retain(|open| !Arc::ptr_eq(open, &warm));
        } else if self.grip(turn, None, piece.stays) && !piece.shared {
            self.opened().push(warm);
        }
        Ok((told.code.unwrap_or_else(|code| code), told.seconds, told.size, told.need))
    }

    /// Learns from a piece whether two at once are worth it.
    fn compare(self: &Arc<Self>, warm: &Warm, told: &Told, others: Option<usize>) {
        let mut pair = self.pair();
        if !pair.is_for(warm.job) {
            *pair = Pair::new(warm.job);
        }
        if told.code != Ok(0) {
            pair.trouble();
        } else if let (Some(others), true) = (others, told.known)
            && let Then::Ask { slower } = pair.note(others, told.seconds)
        {
            let (agent, job, group) = (self.clone(), warm.job, warm.group());
            thread::spawn(move || {
                // Slower than before, and with somebody at the keyboard: it is theirs.
                let may =
                    !(slower && limits::is_used()) && pair::room_for_another(group.spent().memory);
                let mut pair = agent.pair();
                if pair.is_for(job) {
                    pair.answer(may);
                }
            });
        }
    }

    /// The command of a piece, with the program it asks for where this machine has it.
    fn command(&self, piece: &Piece) -> Result<Vec<String>> {
        let mut command = piece.command.clone();
        if let (Some(program), Some(first)) = (&piece.program, command.first_mut()) {
            let versions = self.programs.get(&program.name);
            let path = versions.and_then(|versions| versions.get(&program.version)?.to_str());
            *first = path.ok_or("it is not the version that was asked for")?.into();
        }
        Ok(command)
    }

    /// The variables of a piece, and where the programs are that have a name here.
    fn env(&self, piece: &Piece) -> Vec<(String, String)> {
        let named = self.programs.iter().filter_map(|(name, versions)| {
            Some((variable(name), versions.get("")?.to_str()?.to_owned()))
        });
        named.chain(piece.env.iter().cloned()).collect()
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
        match channel.receive()? {
            Guest::File(hash) => {
                let share = self.share(&hash).ok_or("that file is not here")?;
                let first = channel.receive()?;
                share.trade(&mut channel, Some(first))
            }
            Guest::Way(way) => {
                // It says whether it is in time before anybody uses it.
                let links = self.links(way.job);
                channel.send(&links.is_some())?;
                let Some(links) = links else { return Ok(()) };
                let trip = Duration::from_micros(channel.receive()?);
                links.receive(way, (channel, trip))
            }
        }
    }

    fn links(&self, job: u64) -> Option<Arc<Links>> {
        self.links.lock().expect("the list is never left broken").get(&job).cloned()
    }

    /// Joins a piece with the others of its team, for as long as what it returns is there.
    fn team(self: &Arc<Self>, turn: Turn) -> Result<Team> {
        let job = turn.id.job;
        let Reply::Team(mates) = self.persist(&[turn], || self.line.ask(&Request::Team(job)))?
        else {
            return Err(surprise());
        };
        let reach = {
            let agent = self.clone();
            move |links: &Links, mate: &Mate, way: Way| agent.reach(links, mate, way)
        };
        let links = Links::open(job, self.line.key(), mates, Arc::new(reach))?;
        self.links.lock().expect("the list is never left broken").insert(job, links.clone());
        Ok(Team { agent: self.clone(), job, links, well: false })
    }

    /// Opens a way to a machine of a team, which may have not started yet. If a firewall
    /// does not let this one call, the other one does.
    fn reach(&self, links: &Links, mate: &Mate, way: Way) -> Result<Reached> {
        let walls = || self.walls.lock().expect("a list is never left broken");
        let wall = walls().get(&mate.key).cloned();
        let wall = wall
            .filter(|(since, why)| since.elapsed() < if why.is_some() { UNREACHED } else { DEAF });
        if let Some((_, Some(why))) = wall {
            return Err(why.into());
        }
        let mut why = String::from("it did not answer before");
        while wall.is_none() && !links.is_over() && !links.is_deaf(&mate.key) {
            match self.offer(mate, way) {
                Ok(Some(reached)) => return Ok(reached),
                Ok(None) => thread::sleep(AGAIN),
                Err(error) => {
                    why = error.to_string();
                    walls().insert(mate.key, (Instant::now(), None));
                    break;
                }
            }
        }
        let ring = || {
            let ring = Request::Ring { key: mate.key, way, failed: None };
            self.line.ask(&ring).map(drop)
        };
        links.wait(mate, way, ring).map_err(|other| {
            let why = format!("neither of two machines can call the other: {why}; {other}");
            if !links.is_over() {
                walls().insert(mate.key, (Instant::now(), Some(why.clone())));
            }
            why.into()
        })
    }

    /// Calls a machine of a team for a way. Returns None if it is not ready for it.
    fn offer(&self, mate: &Mate, way: Way) -> Result<Option<Reached>> {
        let mut channel = Channel::call(&mate.address, &self.identity, mate.key)?;
        let start = Instant::now();
        channel.send(&Guest::Way(way))?;
        if !channel.receive::<bool>()? {
            return Ok(None);
        }
        let trip = start.elapsed();
        channel.send(&(trip.as_micros() as u64))?;
        Ok(Some((channel, trip)))
    }

    /// Calls a machine that cannot call this one, once both have the job. Or hears that one
    /// that was asked to call cannot either.
    fn answer_ring(&self, Ring { mate, way, failed }: Ring) -> Result<()> {
        let start = Instant::now();
        // If it takes longer, it is asked again.
        while start.elapsed() < RINGING {
            let Some(links) = self.links(way.job) else {
                thread::sleep(AGAIN);
                continue;
            };
            if let Some(why) = failed {
                links.failed(way, why);
                return Ok(());
            }
            match self.offer(&mate, way) {
                Ok(Some(reached)) => return links.receive(way, reached),
                Ok(None) => thread::sleep(AGAIN),
                Err(error) => {
                    let failed = Some(error.to_string());
                    self.line.ask(&Request::Ring { key: mate.key, way, failed })?;
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Calls a machine to give each other parts of a file. A firewall may be in
    /// the way: then it calls this one, or the coordinator gives it all.
    fn visit(&self, Neighbour { key, address, blob }: Neighbour) {
        let Some(share) = self.share(&blob.hash) else { return };
        let identity = self.identity.clone();
        thread::spawn(move || {
            let channel = Channel::call(&address, &identity, key);
            channel.and_then(|mut channel| {
                channel.send(&Guest::File(blob.hash))?;
                share.trade(&mut channel, None)
            })
        });
    }

    /// Brings a large file, from the coordinator and from whoever has some of it.
    fn bring(&self, turn: Turn, blob: &Blob) -> Result<()> {
        let (share, part) = match self.half.take(blob) {
            Some(half) => half,
            None => {
                let part = self.store.part();
                (Arc::new(Share::new(blob.clone(), part.clone())?), part)
            }
        };
        let shares = || self.shares.lock().expect("the list is never left broken");
        shares().insert(blob.hash, share.clone());
        let brought = self.gather(turn, &share);
        shares().remove(&blob.hash);
        if brought.is_err() {
            self.half.leave(share, part);
            return brought;
        }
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
        let bring = || {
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
        };
        let ways = (self.trip.load(Ordering::Relaxed) / NEAR).clamp(1, MOST_WAYS);
        thread::scope(|scope| {
            // If one of these fails, the others bring what it did not.
            (1..ways).for_each(|_| drop(scope.spawn(bring)));
            bring()
        })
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
