//! The machine that keeps the queue. The others call it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Seek, SeekFrom};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::board::Board;
use crate::channel::{Channel, Host};
use crate::id::Key;
use crate::identity::Identity;
use crate::line::is_silence;
use crate::link::Ring;
use crate::near;
use crate::protocol::{Listed, Machine, PieceId, Reply, Request, Role};
use crate::share::PART;
use crate::store::{Blob, Store};
use crate::swarm::Swarm;

/// How long a question may wait for news. Shorter than `board::GONE`, because
/// asking again is also how a machine says that it is alive.
const PATIENCE: Duration = Duration::from_secs(2);
/// How long results wait for others, so that short pieces share a message.
const GATHERING: Duration = Duration::from_millis(50);
const MOST_CALLS: usize = 1024;
/// Strangers that asked to join and are remembered until somebody approves them.
const MOST_WAITING: usize = 100;

const NO_JOB: &str = "that job is no longer here";

#[derive(Clone, Serialize, Deserialize)]
struct Member {
    role: Role,
    machine: Option<Machine>,
}

/// Who may do what, kept in a file.
struct Members {
    path: PathBuf,
    approved: BTreeMap<Key, Member>,
    waiting: BTreeMap<Key, Machine>,
}

impl Members {
    fn open(path: PathBuf) -> Result<Self> {
        let approved = match fs::read(&path) {
            Ok(text) => serde_json::from_slice(&text)
                .map_err(|error| format!("{} is damaged: {error}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self { path, approved, waiting: BTreeMap::new() })
    }

    /// Writes a new file and swaps it in, so that a power cut leaves one whole.
    fn save(&self) -> Result<()> {
        let part = self.path.with_extension("part");
        fs::write(&part, serde_json::to_string_pretty(&self.approved)?)?;
        Ok(fs::rename(part, &self.path)?)
    }

    fn find(&self, start: &str) -> Result<Key> {
        let start = start.to_lowercase();
        let keys = self.approved.keys().chain(self.waiting.keys());
        let mut found: Vec<Key> =
            keys.filter(|key| key.to_string().starts_with(&start)).copied().collect();
        found.dedup();
        match found[..] {
            [key] if start.len() >= 4 => Ok(key),
            [] => Err(format!("no machine has a key that starts with {start}").into()),
            _ => Err("write more of the key: at least 4 letters, and enough to be only one".into()),
        }
    }

    fn approve(&mut self, start: &str, role: Role) -> Result<()> {
        let key = self.find(start)?;
        let known = self.approved.get(&key).and_then(|member| member.machine.clone());
        let machine = self.waiting.get(&key).cloned().or(known);
        self.approved.insert(key, Member { role, machine });
        self.save()?;
        self.waiting.remove(&key);
        Ok(())
    }

    fn revoke(&mut self, start: &str) -> Result<Key> {
        let key = self.find(start)?;
        self.waiting.remove(&key);
        self.approved.remove(&key);
        self.save()?;
        Ok(key)
    }
}

pub struct Coordinator {
    owner: Key,
    host: Host,
    store: Store,
    members: Mutex<Members>,
    board: Mutex<Board>,
    swarm: Mutex<Swarm>,
    /// Its port, if it listens in all its networks.
    door: OnceLock<u16>,
    /// Rings when there may be work, or results.
    news: Condvar,
    calls: AtomicUsize,
}

impl Coordinator {
    pub fn open(home: &Path, identity: &Identity, limit: u64) -> Result<Arc<Self>> {
        let started = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_millis() as u64;
        Ok(Arc::new(Self {
            owner: identity.key,
            host: Host::new(identity)?,
            store: Store::open(home.join("pool"), limit)?,
            members: Mutex::new(Members::open(home.join("members.json"))?),
            board: Mutex::new(Board::starting_at(started)),
            swarm: Mutex::default(),
            door: OnceLock::new(),
            news: Condvar::new(),
            calls: AtomicUsize::new(0),
        }))
    }

    /// How a machine of the same house gets here without what joins it to others.
    fn nearer(&self, from: Option<Ipv4Addr>) -> Option<String> {
        let (from, own) = (from?, near::own()?);
        let seen = SocketAddr::from((Ipv4Addr::UNSPECIFIED, *self.door.get()?));
        let ways = near::ways(Some(from), Some(own), seen);
        ways.split_once(',').map(|(nearer, _)| nearer.to_owned())
    }

    pub fn serve(self: Arc<Self>, listener: TcpListener) {
        if let Some(door) = listener.local_addr().ok().filter(|at| at.ip().is_unspecified()) {
            let _ = self.door.set(door.port());
        }
        let sweeper = self.clone();
        thread::spawn(move || {
            loop {
                thread::sleep(Duration::from_secs(1));
                for (key, machine) in sweeper.board().sweep(Instant::now()) {
                    println!("{} ({}) went away", machine.host, key.short());
                }
                sweeper.news.notify_all();
            }
        });
        for socket in listener.incoming() {
            // A call that dies before it starts is not a reason to stop.
            let Ok(socket) = socket else { continue };
            let coordinator = self.clone();
            if self.calls.fetch_add(1, Ordering::Relaxed) >= MOST_CALLS {
                self.calls.fetch_sub(1, Ordering::Relaxed);
                continue;
            }
            thread::spawn(move || {
                // Whoever calls hangs up when it is done, and that is an error too.
                let _ = coordinator.attend(socket);
                coordinator.calls.fetch_sub(1, Ordering::Relaxed);
            });
        }
    }

    fn board(&self) -> MutexGuard<'_, Board> {
        self.board.lock().expect("the board is never left broken")
    }

    fn members(&self) -> MutexGuard<'_, Members> {
        self.members.lock().expect("the list is never left broken")
    }

    fn swarm(&self) -> MutexGuard<'_, Swarm> {
        self.swarm.lock().expect("the lists are never left broken")
    }

    fn role(&self, key: Key) -> Option<Role> {
        if key == self.owner {
            return Some(Role::Owner);
        }
        self.members().approved.get(&key).map(|member| member.role)
    }

    fn attend(&self, socket: TcpStream) -> Result<()> {
        let from = socket.peer_addr()?.ip();
        let mut channel = self.host.answer(socket)?;
        let (mut joined, mut watched) = (false, None);
        let ended = self.converse(&mut channel, from, &mut joined, &mut watched);
        if joined {
            self.board().hung_up(channel.peer, Instant::now());
        }
        // Silence may be only the network, and then it goes on when it comes back.
        if let (Some(job), Err(error)) = (watched, &ended)
            && !is_silence(error)
        {
            self.board().unwatched(job, Instant::now());
        }
        ended
    }

    fn converse(
        &self,
        channel: &mut Channel,
        from: IpAddr,
        joined: &mut bool,
        watched: &mut Option<u64>,
    ) -> Result<()> {
        loop {
            let request = channel.receive()?;
            if let Request::Watch { job, .. } = &request {
                *watched = Some(*job);
            }
            *joined |= matches!(request, Request::Join(_));
            // Asked each time: somebody revoked is out at once.
            let role = self.role(channel.peer);
            let needs = match request {
                Request::Submit(_)
                | Request::Add { .. }
                | Request::Forget { .. }
                | Request::Watch { .. }
                | Request::Cancel(_)
                | Request::Machines => Role::Sender,
                Request::Approve { .. } | Request::Revoke { .. } => Role::Owner,
                _ => Role::Worker,
            };
            if role.is_none_or(|role| role < needs) {
                if let (None, Request::Join(machine)) = (role, request) {
                    self.remember(channel.peer, machine);
                }
                let refused = Reply::Refused("this machine may not do that".into());
                channel.send(if role.is_none() { &Reply::Unapproved } else { &refused })?;
                if role.is_none() {
                    return Ok(());
                }
                continue;
            }
            if let Request::Join(machine) = &request {
                let seen = SocketAddr::new(from, machine.port);
                self.swarm().join(channel.peer, seen, machine.near);
            }
            match request {
                Request::Part { hash, lacks } if self.store.has(&hash) => {
                    let mut file = fs::File::open(self.store.path(&hash))?;
                    let size = file.metadata()?.len();
                    let Some(part) = self.swarm().pick(&hash, &lacks) else {
                        channel.send(&Reply::Refused("there is no such part".into()))?;
                        continue;
                    };
                    let start = file.seek(SeekFrom::Start(part as u64 * PART))?;
                    channel.send(&Reply::Part(part))?;
                    channel.send_bytes(file, PART.min(size.saturating_sub(start)))?;
                }
                Request::Get(hash) if self.store.has(&hash) => {
                    let file = fs::File::open(self.store.path(&hash))?;
                    let size = file.metadata()?.len();
                    channel.send(&Reply::Bytes(Blob { hash, size }))?;
                    channel.send_bytes(file, size)?;
                }
                Request::Put(blob) => {
                    self.store.receive(&blob, |file| channel.receive_bytes(file, blob.size))?;
                    self.store.trim(|| {
                        let mut needed = self.board().needed();
                        // What has just arrived is not in any job yet.
                        needed.insert(blob.hash);
                        needed
                    })?;
                    channel.send(&Reply::Ok)?;
                }
                request => {
                    let reply = self.reply(channel.peer, request);
                    channel
                        .send(&reply.unwrap_or_else(|error| Reply::Refused(error.to_string())))?;
                }
            }
        }
    }

    fn remember(&self, key: Key, machine: Machine) {
        let mut members = self.members();
        if members.waiting.len() < MOST_WAITING && !members.waiting.contains_key(&key) {
            println!("{} asks to join: sobras approve {}", machine.host, key.short());
            members.waiting.insert(key, machine);
        }
    }

    fn reply(&self, peer: Key, request: Request) -> Result<Reply> {
        Ok(match request {
            Request::Join(machine) => {
                println!("{} ({}) is here", machine.host, peer.short());
                if let Some(member) = self.members().approved.get_mut(&peer) {
                    member.machine = Some(machine.clone());
                }
                let nearer = self.nearer(machine.near);
                self.board().join(peer, machine, Instant::now());
                self.news.notify_all();
                Reply::Here(nearer)
            }
            Request::Next { holding, paused, paired, room, trip, waits } => {
                let mut board = self.board();
                board.tune(peer, paired, room);
                board.pause(peer, paused);
                board.keeps(peer, &waits);
                drop(board);
                self.next(peer, &holding, paused, trip, waits)
            }
            Request::Report { exited, needs, lines, parts, saved, done, waits } => {
                let mut board = self.board();
                needs.into_iter().for_each(|(id, need)| board.need(peer, id.job, need));
                lines.into_iter().for_each(|(id, line)| board.say(peer, id, line));
                parts.into_iter().for_each(|(id, from, text)| board.give(peer, id, from, text));
                let now = Instant::now();
                saved.into_iter().for_each(|(id, files, at)| board.save(peer, id, files, at, now));
                exited.into_iter().for_each(|id| board.exited(peer, id));
                done.into_iter().for_each(|(id, outcome)| board.done(peer, id, outcome));
                board.keeps(peer, &waits);
                drop(board);
                self.news.notify_all();
                Reply::Ok
            }
            Request::Inputs(job) => {
                let board = self.board();
                Reply::Inputs(board.inputs(job).ok_or(NO_JOB)?.clone())
            }
            Request::Team(job) => {
                let team = self.board().team(job, &[peer]).ok_or(NO_JOB)?;
                Reply::Team(self.swarm().team(peer, &team).ok_or("one of the team is not here")?)
            }
            Request::Ring { key, way, failed } => {
                self.board().team(way.job, &[peer, key]).ok_or(NO_JOB)?;
                let mut swarm = self.swarm();
                let mate = swarm.team(key, &[peer]).and_then(|mut mates| mates.pop());
                swarm.ring(key, Ring { mate: mate.ok_or("join first")?, way, failed });
                drop(swarm);
                self.news.notify_all();
                Reply::Ok
            }
            Request::Slow(why) => {
                self.board().slow(peer, why);
                Reply::Ok
            }
            Request::Leave => {
                self.board().leave(peer);
                self.news.notify_all();
                Reply::Ok
            }
            Request::Share(hash) if self.store.has(&hash) => {
                let blob = Blob { hash, size: fs::metadata(self.store.path(&hash))?.len() };
                let here: BTreeSet<Key> = self.board().machines().map(|(key, ..)| key).collect();
                let others = self.swarm().enter(peer, &blob, &here);
                // They may be waiting for work, and now they have somebody to call.
                self.news.notify_all();
                Reply::Neighbours(others)
            }
            Request::Knows(key) => match self.role(key) {
                Some(_) => Reply::Ok,
                None => return Err("that machine is not of this pool".into()),
            },
            Request::Lacks(mut hashes) => {
                hashes.retain(|hash| !self.store.has(hash));
                Reply::Lacking(hashes)
            }
            Request::Submit(job) => {
                let number = self.board().submit(*job, Instant::now());
                self.news.notify_all();
                Reply::Job(number)
            }
            Request::Add { job, from, items, trails } => {
                if !self.board().add(job, from, &items, trails) {
                    return Err(NO_JOB.into());
                }
                self.news.notify_all();
                Reply::Ok
            }
            Request::Forget { job, pieces } => {
                self.board().forget(job, &pieces);
                self.news.notify_all();
                Reply::Ok
            }
            Request::Watch { job, seen } => self.watch(job, seen)?,
            Request::Cancel(job) => {
                self.board().cancel(job);
                Reply::Ok
            }
            Request::Machines => Reply::Machines(self.list()),
            Request::Approve { key, role } => {
                self.members().approve(&key, role)?;
                Reply::Ok
            }
            Request::Revoke { key } => {
                let key = self.members().revoke(&key)?;
                self.board().leave(key);
                self.news.notify_all();
                Reply::Ok
            }
            Request::Get(hash) | Request::Share(hash) | Request::Part { hash, .. } => {
                return Err(format!("the file {} is gone", hash.short()).into());
            }
            Request::Put(_) => unreachable!("answered where the bytes are read"),
        })
    }

    fn next(
        &self,
        peer: Key,
        holding: &[PieceId],
        paused: bool,
        trip: f64,
        waits: Vec<u64>,
    ) -> Reply {
        let start = Instant::now();
        let mut board = self.board();
        if !board.hear(peer, holding, start) {
            return Reply::Refused("join first".into());
        }
        loop {
            let drop = board.unwanted(peer, holding);
            let pieces = if paused { Vec::new() } else { board.fill(peer, trip, Instant::now()) };
            let (calls, rings) = {
                let mut swarm = self.swarm();
                (swarm.calls(peer), swarm.rings(peer))
            };
            let left = PATIENCE.saturating_sub(start.elapsed());
            let over: Vec<u64> = waits.iter().copied().filter(|job| !board.has(*job)).collect();
            let called = !calls.is_empty() || !rings.is_empty();
            let some = !pieces.is_empty() || !drop.is_empty() || called;
            if some || !over.is_empty() || left.is_zero() {
                return Reply::Work { pieces, drop, over, calls, rings };
            }
            board = self.news.wait_timeout(board, left).expect("the board is never left broken").0;
        }
    }

    fn watch(&self, job: u64, seen: usize) -> Result<Reply> {
        let start = Instant::now();
        let mut board = self.board();
        loop {
            let (some, ready) = board.news(job, seen, Instant::now()).ok_or(NO_JOB)?;
            let patience = if some { GATHERING } else { PATIENCE };
            let left = patience.saturating_sub(start.elapsed());
            if ready || left.is_zero() {
                let (finished, running, total) =
                    board.watch(job, seen, Instant::now()).ok_or(NO_JOB)?;
                let (machines, lines) = (board.machines().count(), board.lines(job));
                let (parts, saved) = (board.parts(job), board.saved(job));
                let notes = board.notes(job);
                return Ok(Reply::Progress {
                    finished,
                    lines,
                    parts,
                    saved,
                    notes,
                    running,
                    machines,
                    total,
                });
            }
            board = self.news.wait_timeout(board, left).expect("the board is never left broken").0;
        }
    }

    fn list(&self) -> Vec<Listed> {
        let board = self.board();
        let members = self.members();
        let mut listed: BTreeMap<Key, Listed> = members
            .approved
            .iter()
            .map(|(&key, member)| (key, Some(member.role), member.machine.clone()))
            .chain(members.waiting.iter().map(|(&key, machine)| (key, None, Some(machine.clone()))))
            .map(|(key, role, machine)| {
                (key, Listed { key, role, machine, working: None, slow: Vec::new(), paused: false })
            })
            .collect();
        for (key, machine, working, slow, paused) in board.machines() {
            let role = self.owner.eq(&key).then_some(Role::Owner);
            let row = listed.entry(key).or_insert(Listed {
                key,
                role,
                machine: None,
                working: None,
                slow: Vec::new(),
                paused: false,
            });
            row.machine = Some(machine.clone());
            row.working = Some(working);
            row.slow = slow.to_vec();
            row.paused = paused;
        }
        listed.into_values().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::Id;
    use crate::identity::tests::Folder;

    /// As the first version wrote it. Whoever updates keeps their pool.
    #[test]
    fn reads_the_members_that_an_older_version_wrote() {
        let folder = Folder::new();
        let path = folder.0.join("members.json");
        let key = Id([7; 32]);
        let machine = r#"{"host": "a", "os": "linux", "threads": 8, "run": 1}"#;
        let text = format!(r#"{{"{key}": {{"role": "Worker", "machine": {machine}}}}}"#);
        fs::write(&path, text).unwrap();
        let members = Members::open(path).unwrap();
        assert_eq!(members.approved[&key].machine.as_ref().unwrap().host, "a");
    }
}
