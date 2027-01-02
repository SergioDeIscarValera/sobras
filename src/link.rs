//! Programs of one job on several machines that talk to each other. Each one listens only
//! inside its machine, in the port `SOBRAS_PORT`, and finds the others there too, in those
//! of `SOBRAS_PORTS`: what goes between the machines is encrypted, and only for the
//! machines of the pool that are in the job.
//!
//! Each connection of theirs takes two between the machines, one for each way, so that
//! whoever writes never waits for whoever reads. Or many, if they are far: see `lanes`.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::channel::Channel;
use crate::id::Key;
use crate::lanes;

/// The place of a piece in its team, the port where it listens, and those of all.
pub const SEAT: &str = "SOBRAS_SEAT";
pub const PORT: &str = "SOBRAS_PORT";
pub const PORTS: &str = "SOBRAS_PORTS";
/// How often to ask again a machine that has to call, which may have not started.
const PATIENCE: Duration = Duration::from_secs(30);
/// How long what a program wrote before it ended well may take to arrive.
const DRAIN: Duration = Duration::from_secs(60);
/// Between two machines there is a connection for each of these microseconds that an answer
/// takes, up to some. Each one may have only 64 KiB on its way where nobody tuned the
/// network, and slows down alone when something is lost.
pub const NEAR: u64 = 1_500;
pub const MOST_WAYS: u64 = 12;
const PAUSE: Duration = Duration::from_millis(20);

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
    /// Which one it is of those that go this way, and how many there are if it is known.
    pub lane: u64,
    pub lanes: u64,
}

/// What a machine is told of a call that the other one cannot make, or why this one could
/// not make it for it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Ring {
    pub mate: Mate,
    pub way: Way,
    pub failed: Option<String>,
}

/// A way to another machine, and how long its answers take.
pub type Reached = (Channel, Duration);

/// How a machine gets a way to another: it calls, or asks to be called.
pub type Reach = dyn Fn(&Links, &Mate, Way) -> Result<Reached> + Send + Sync;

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
    came: Mutex<HashMap<Way, Reached>>,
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
                let ways = links.open_ways(&mate, &*reach);
                if let Err(error) = ways.and_then(|(out, back)| links.join(socket, out, back))
                    && !links.is_over()
                {
                    *links.trouble.lock().expect(WHOLE) = Some(error.to_string());
                }
            });
        }
    }

    /// Opens what a connection needs to another machine. The first one says how far it is.
    fn open_ways(&self, mate: &Mate, reach: &Reach) -> Result<(Vec<Channel>, Vec<Channel>)> {
        let number = self.numbers.fetch_add(1, Ordering::Relaxed);
        let way = |out, lane, lanes| Way { job: self.job, from: self.me, number, out, lane, lanes };
        let (first, trip) = reach(self, mate, way(true, 0, 0))?;
        let count = (trip.as_micros() as u64 / NEAR).clamp(1, MOST_WAYS);
        thread::scope(|scope| {
            let open = |out, lane| {
                let way = way(out, lane, count);
                scope.spawn(move || reach(self, mate, way).map(|(channel, _)| channel))
            };
            let out: Vec<_> = (1..count).map(|lane| open(true, lane)).collect();
            let back: Vec<_> = (0..count).map(|lane| open(false, lane)).collect();
            let all = |ways: Vec<thread::ScopedJoinHandle<'_, Result<Channel>>>| {
                ways.into_iter().map(|way| way.join().expect("it does not panic")).collect()
            };
            let out: Result<Vec<Channel>> = all(out);
            Ok((std::iter::once(first).chain(out?).collect(), all(back)?))
        })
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

    fn came(&self) -> MutexGuard<'_, HashMap<Way, Reached>> {
        self.came.lock().expect(WHOLE)
    }

    /// Takes a way that another machine opened.
    pub fn receive(self: &Arc<Self>, way: Way, reached: Reached) -> Result<()> {
        let peer = reached.0.peer;
        let mine = way.from == self.me;
        let expected = match mine {
            true => self.asked.lock().expect(WHOLE).get(&way).is_some_and(|(key, _)| *key == peer),
            false => way.from == peer && self.mates.iter().any(|mate| mate.key == peer),
        };
        let mut came = self.came();
        if self.is_over() || way.job != self.job || !expected {
            return Err("nobody waits for it here".into());
        }
        came.insert(way, reached);
        self.bell.notify_all();
        // Somebody here waits for each of mine. Of theirs, the last one finds all the others.
        let its = |one: &Way| (one.from, one.number) == (way.from, way.number);
        let lanes = came.keys().filter(|one| its(one)).map(|one| one.lanes).max().unwrap_or(0);
        if mine || lanes == 0 || came.keys().filter(|one| its(one)).count() as u64 != 2 * lanes {
            return Ok(());
        }
        let mut all: Vec<_> = came.extract_if(|one, _| its(one)).collect();
        drop(came);
        all.sort_unstable_by_key(|(way, _)| (way.out, way.lane));
        let mut to: Vec<Channel> = all.into_iter().map(|(_, (channel, _))| channel).collect();
        let from = to.split_off(lanes as usize);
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
    pub fn wait(&self, mate: &Mate, way: Way, ring: impl Fn() -> Result<()>) -> Result<Reached> {
        self.deaf.lock().expect(WHOLE).insert(mate.key);
        self.asked.lock().expect(WHOLE).insert(way, (mate.key, None));
        loop {
            ring()?;
            let rang = Instant::now();
            let mut came = self.came();
            while !self.is_over() {
                if let Some(reached) = came.remove(&way) {
                    self.asked.lock().expect(WHOLE).remove(&way);
                    return Ok(reached);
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
    fn join(
        &self,
        mut socket: TcpStream,
        mut out: Vec<Channel>,
        mut back: Vec<Channel>,
    ) -> Result<()> {
        socket.set_nodelay(true)?;
        let endless = |ways: &[Channel]| -> Result<Vec<TcpStream>> {
            Ok(ways.iter().map(Channel::endless).collect::<std::io::Result<_>>()?)
        };
        let (there, here) = (endless(&out)?, endless(&back)?);
        let all = std::iter::once(&socket).chain(&there).chain(&here);
        let all = all.map(TcpStream::try_clone).collect::<std::io::Result<_>>()?;
        let mut from = socket.try_clone()?;
        let number = self.numbers.fetch_add(1, Ordering::Relaxed);
        self.joined.lock().expect(WHOLE).insert(number, all);
        if self.is_over() {
            self.cut();
        }
        let close = |ways: &[TcpStream], how| ways.iter().for_each(|way| drop(way.shutdown(how)));
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut raw: Vec<_> = out.iter_mut().map(Channel::raw).collect();
                if lanes::send(&mut from, &mut raw).is_ok() {
                    // So that the other side knows that it was all.
                    out.iter_mut().for_each(Channel::hang_up);
                } else {
                    let _ = from.shutdown(Shutdown::Read);
                }
                close(&there, Shutdown::Write);
            });
            let mut raw: Vec<_> = back.iter_mut().map(Channel::raw).collect();
            let _ = lanes::receive(&mut raw, &mut socket);
            let _ = socket.shutdown(Shutdown::Write);
            close(&here, Shutdown::Both);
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

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use super::*;
    use crate::channel::Host;
    use crate::identity::Identity;
    use crate::identity::tests::Folder;

    const FAR: Duration = Duration::from_millis(7);

    /// Two machines that are far, and only one can call the other.
    #[test]
    fn two_programs_talk_by_many_connections_even_if_one_cannot_call() {
        let all: Vec<_> =
            (0..2).map(|_| Arc::new(Identity::open(&Folder::new().0).unwrap())).collect();
        let doors: Vec<_> =
            (0..2).map(|_| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()).collect();
        let mates: Vec<_> = all
            .iter()
            .zip(&doors)
            .map(|(one, door)| Mate {
                key: one.key,
                address: door.local_addr().unwrap().to_string(),
            })
            .collect();
        let both = Arc::new(Mutex::new(Vec::<Arc<Links>>::new()));
        let call = |from: &Arc<Identity>, to: Mate, way: Way| {
            let mut channel = Channel::call(&to.address, from, to.key)?;
            channel.send(&way)?;
            Result::Ok(channel)
        };
        for (seat, me) in all.iter().enumerate() {
            let (me, mates, links) = (me.clone(), mates.clone(), both.clone());
            let key = me.key;
            let other = all[1 - seat].clone();
            let here = mates[seat].clone();
            let reach = move |mine: &Links, mate: &Mate, way: Way| {
                if seat == 0 {
                    Ok((call(&me, mate.clone(), way)?, FAR))
                } else {
                    // The other one is asked to call, and it gives what it opened to its piece.
                    let ring = || {
                        let channel = call(&other, here.clone(), way)?;
                        links.lock().unwrap()[0].clone().receive(way, (channel, FAR))
                    };
                    mine.wait(mate, way, ring)
                }
            };
            let opened = Links::open(3, key, mates, Arc::new(reach)).unwrap();
            both.lock().unwrap().push(opened);
        }
        let links = both.lock().unwrap().clone();
        for (seat, door) in doors.into_iter().enumerate() {
            let (host, links) = (Host::new(&all[seat]).unwrap(), links[seat].clone());
            thread::spawn(move || {
                for socket in door.incoming().flatten() {
                    let mut channel = host.answer(socket).unwrap();
                    if let Ok(way) = channel.receive() {
                        links.receive(way, (channel, FAR)).unwrap();
                    }
                }
            });
        }
        let sent: Vec<u8> = (0..3_000_000u32).map(|at| (at ^ (at >> 9)) as u8).collect();
        for (from, to) in [(0, 1), (1, 0)] {
            let door = TcpListener::bind((Ipv4Addr::LOCALHOST, links[to].port)).unwrap();
            let echo = thread::spawn(move || {
                let mut socket = door.accept().unwrap().0;
                let mut heard = Vec::new();
                socket.read_to_end(&mut heard).unwrap();
                socket.write_all(&heard).unwrap();
            });
            let mut socket =
                TcpStream::connect((Ipv4Addr::LOCALHOST, links[from].ports[to])).unwrap();
            socket.write_all(&sent).unwrap();
            socket.shutdown(Shutdown::Write).unwrap();
            let mut heard = Vec::new();
            socket.read_to_end(&mut heard).unwrap();
            assert!(heard == sent, "from {from}: {} bytes", heard.len());
            echo.join().unwrap();
        }
        // This machine asked nobody for that one.
        let way = Way { job: 3, from: mates[0].key, number: 99, out: true, lane: 0, lanes: 1 };
        let channel = Channel::call(&mates[1].address, &all[0], mates[1].key).unwrap();
        assert!(links[0].receive(way, (channel, FAR)).is_err());
        links.iter().for_each(|links| links.end(false));
    }
}
