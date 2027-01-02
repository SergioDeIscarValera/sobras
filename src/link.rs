//! Programs of one job on several machines that talk to each other. Each one listens only
//! inside its machine, in the port `SOBRAS_PORT`, and finds the others there too, in those
//! of `SOBRAS_PORTS`: what goes between the machines is encrypted, and only for the
//! machines of the pool that are in the job.
//!
//! Each connection of theirs takes two between the machines, one for each way, so that
//! whoever writes never waits for whoever reads.

use std::collections::{HashMap, HashSet};
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::channel::Channel;
use crate::id::Key;

/// The place of a piece in its team, the port where it listens, and those of all.
pub const SEAT: &str = "SOBRAS_SEAT";
pub const PORT: &str = "SOBRAS_PORT";
pub const PORTS: &str = "SOBRAS_PORTS";
/// How often to ask again a machine that has to call, which may have not started.
const PATIENCE: Duration = Duration::from_secs(30);
/// How long what a program wrote before it ended well may take to arrive.
const DRAIN: Duration = Duration::from_secs(60);
const PAUSE: Duration = Duration::from_millis(20);
const CHUNK: usize = 256 * 1024;

/// A machine of a team, and where to call it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mate {
    pub key: Key,
    pub address: String,
}

/// One way of a connection between two programs of a job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Way {
    pub job: u64,
    /// The machine whose program called, and the number that it gave to the connection.
    pub from: Key,
    pub number: u64,
    /// Whether what goes this way is what the one that called writes.
    pub out: bool,
}

/// What a machine is told of a call that the other one cannot make, or why this one could
/// not make it for it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Ring {
    pub mate: Mate,
    pub way: Way,
    pub failed: Option<String>,
}

/// How a machine gets a way to another: it calls, or asks to be called.
pub type Reach = dyn Fn(&Links, &Mate, Way) -> Result<Channel> + Send + Sync;

/// The connections of one piece with the others of its team.
pub struct Links {
    job: u64,
    me: Key,
    mates: Vec<Mate>,
    port: u16,
    ports: Vec<u16>,
    numbers: AtomicU64,
    over: AtomicBool,
    /// Machines that this one cannot call.
    deaf: Mutex<HashSet<Key>>,
    /// Whom this machine asked to call it, and why it could not.
    asked: Mutex<HashMap<Way, (Key, Option<String>)>>,
    /// Ways from other machines that wait for who wants them, or for their pair.
    came: Mutex<HashMap<Way, Channel>>,
    bell: Condvar,
    /// The connections of those that are joined, to cut them when the piece ends.
    joined: Mutex<HashMap<u64, Vec<TcpStream>>>,
    trouble: Mutex<Option<String>>,
}

const WHOLE: &str = "a list is never left broken";

impl Links {
    /// Opens the ports of a piece. What calls one of them reaches the piece in that place.
    pub fn open(job: u64, me: Key, mates: Vec<Mate>, reach: Arc<Reach>) -> Result<Arc<Self>> {
        let door = || TcpListener::bind((Ipv4Addr::LOCALHOST, 0));
        // The program takes this one when it starts.
        let port = door()?.local_addr()?.port();
        let (mut ports, mut doors) = (Vec::new(), Vec::new());
        for mate in &mates {
            if mate.key == me {
                ports.push(port);
                continue;
            }
            let door = door()?;
            ports.push(door.local_addr()?.port());
            doors.push((door, mate.clone()));
        }
        let links = Arc::new(Self {
            job,
            me,
            mates,
            port,
            ports,
            numbers: AtomicU64::new(0),
            over: AtomicBool::new(false),
            deaf: Mutex::default(),
            asked: Mutex::default(),
            came: Mutex::default(),
            bell: Condvar::new(),
            joined: Mutex::default(),
            trouble: Mutex::default(),
        });
        for (door, mate) in doors {
            let (links, reach) = (links.clone(), reach.clone());
            thread::spawn(move || links.attend(&door, &mate, &reach));
        }
        Ok(links)
    }

    /// Takes the calls of the program of this machine to one of the others.
    fn attend(self: Arc<Self>, door: &TcpListener, mate: &Mate, reach: &Arc<Reach>) {
        for socket in door.incoming().flatten() {
            if self.is_over() {
                return;
            }
            let (links, mate, reach) = (self.clone(), mate.clone(), reach.clone());
            thread::spawn(move || {
                let number = links.numbers.fetch_add(1, Ordering::Relaxed);
                let way = |out| Way { job: links.job, from: links.me, number, out };
                let get = |out| reach(&links, &mate, way(out));
                let ways = get(true).and_then(|out| Ok((out, get(false)?)));
                if let Err(error) = ways.and_then(|(out, back)| links.join(socket, out, back))
                    && !links.is_over()
                {
                    *links.trouble.lock().expect(WHOLE) = Some(error.to_string());
                }
            });
        }
    }

    /// What a command has to know of them.
    pub fn env(&self) -> [(String, String); 3] {
        let seat = self.mates.iter().position(|mate| mate.key == self.me).unwrap_or(0);
        let ports: Vec<String> = self.ports.iter().map(u16::to_string).collect();
        [
            (SEAT.into(), seat.to_string()),
            (PORT.into(), self.port.to_string()),
            (PORTS.into(), ports.join(",")),
        ]
    }

    pub fn is_over(&self) -> bool {
        self.over.load(Ordering::Relaxed)
    }

    /// Why a program could not reach another, if that happened.
    pub fn trouble(&self) -> Option<String> {
        self.trouble.lock().expect(WHOLE).clone()
    }

    fn came(&self) -> MutexGuard<'_, HashMap<Way, Channel>> {
        self.came.lock().expect(WHOLE)
    }

    /// Takes a way that another machine opened.
    pub fn receive(self: &Arc<Self>, way: Way, channel: Channel) -> Result<()> {
        let peer = channel.peer;
        let mine = way.from == self.me;
        let expected = match mine {
            true => self.asked.lock().expect(WHOLE).get(&way).is_some_and(|(key, _)| *key == peer),
            false => way.from == peer && self.mates.iter().any(|mate| mate.key == peer),
        };
        let mut came = self.came();
        if self.is_over() || way.job != self.job || !expected {
            return Err("nobody waits for it here".into());
        }
        // Somebody here waits for each of mine. Of theirs, the second finds the first.
        let pair = came.remove(&Way { out: !way.out, ..way }).filter(|_| !mine);
        let Some(pair) = pair else {
            came.insert(way, channel);
            self.bell.notify_all();
            return Ok(());
        };
        drop(came);
        let (from, to) = if way.out { (channel, pair) } else { (pair, channel) };
        let links = self.clone();
        // If its program never listens, it ends with the piece.
        thread::spawn(move || links.knock().and_then(|socket| links.join(socket, to, from)));
        Ok(())
    }

    /// Whether a machine has to call, because this one cannot.
    pub fn is_deaf(&self, key: &Key) -> bool {
        self.deaf.lock().expect(WHOLE).contains(key)
    }

    /// Asks another machine to call this one, as many times as it takes, and waits for it.
    pub fn wait(&self, mate: &Mate, way: Way, ring: impl Fn() -> Result<()>) -> Result<Channel> {
        self.deaf.lock().expect(WHOLE).insert(mate.key);
        self.asked.lock().expect(WHOLE).insert(way, (mate.key, None));
        loop {
            ring()?;
            let rang = Instant::now();
            let mut came = self.came();
            while !self.is_over() {
                if let Some(channel) = came.remove(&way) {
                    self.asked.lock().expect(WHOLE).remove(&way);
                    return Ok(channel);
                }
                if let Some((_, Some(why))) = self.asked.lock().expect(WHOLE).get(&way) {
                    return Err(why.clone().into());
                }
                let left = PATIENCE.saturating_sub(rang.elapsed());
                if left.is_zero() {
                    break;
                }
                came = self.bell.wait_timeout(came, left).expect(WHOLE).0;
            }
            if self.is_over() {
                return Err("it was no longer wanted".into());
            }
        }
    }

    /// Notes that a machine that was asked to call cannot.
    pub fn failed(&self, way: Way, why: String) {
        if let Some((_, failed)) = self.asked.lock().expect(WHOLE).get_mut(&way) {
            *failed = Some(why);
        }
        let _came = self.came();
        self.bell.notify_all();
    }

    /// Calls the program of this piece, which may be starting.
    fn knock(&self) -> Result<TcpStream> {
        loop {
            match TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)) {
                Ok(socket) => return Ok(socket),
                Err(error) if self.is_over() => return Err(error.into()),
                Err(_) => thread::sleep(PAUSE),
            }
        }
    }

    /// Passes on what each side writes until both end.
    fn join(&self, mut socket: TcpStream, mut out: Channel, mut back: Channel) -> Result<()> {
        socket.set_nodelay(true)?;
        let (there, here) = (out.endless()?, back.endless()?);
        let all = [socket.try_clone()?, there.try_clone()?, here.try_clone()?];
        let mut from = socket.try_clone()?;
        let number = self.numbers.fetch_add(1, Ordering::Relaxed);
        self.joined.lock().expect(WHOLE).insert(number, all.into());
        if self.is_over() {
            self.cut();
        }
        thread::scope(|scope| {
            scope.spawn(|| {
                if pass(&mut from, out.raw()).is_ok() {
                    // So that the other side knows that it was all.
                    out.hang_up();
                } else {
                    let _ = from.shutdown(Shutdown::Read);
                }
                let _ = there.shutdown(Shutdown::Write);
            });
            let _ = pass(back.raw(), &mut socket);
            let _ = socket.shutdown(Shutdown::Write);
            let _ = here.shutdown(Shutdown::Both);
        });
        self.joined.lock().expect(WHOLE).remove(&number);
        Ok(())
    }

    fn cut(&self) {
        let joined = std::mem::take(&mut *self.joined.lock().expect(WHOLE));
        joined.values().flatten().for_each(|socket| drop(socket.shutdown(Shutdown::Both)));
    }

    /// Ends all of them, with the piece. If it went `well`, what its program wrote arrives.
    pub fn end(self: &Arc<Self>, well: bool) {
        self.over.store(true, Ordering::Relaxed);
        self.came().clear();
        self.bell.notify_all();
        // Whoever waits at each door sees that it is over.
        for port in self.ports.iter().filter(|port| **port != self.port) {
            let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, *port));
        }
        if !well {
            return self.cut();
        }
        let links = self.clone();
        thread::spawn(move || {
            let start = Instant::now();
            while !links.joined.lock().expect(WHOLE).is_empty() && start.elapsed() < DRAIN {
                thread::sleep(PAUSE);
            }
            links.cut();
        });
    }
}

/// Passes on what arrives as soon as it does.
fn pass(from: &mut (impl Read + ?Sized), to: &mut (impl Write + ?Sized)) -> std::io::Result<()> {
    let mut chunk = vec![0; CHUNK];
    loop {
        match from.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(count) => {
                to.write_all(&chunk[..count])?;
                to.flush()?;
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}
