//! Asking things of the coordinator, from any thread.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::board::{AWAY, GONE};
use crate::channel::Channel;
use crate::id::{Hash, Key};
use crate::identity::Identity;
use crate::protocol::{PORT, Reply, Request};
use crate::share::Share;
use crate::store::Blob;

/// Files on their way at once: a slow network does not wait for each one.
const AHEAD: usize = 64;
const SMALL: u64 = 64 * 1024;
/// A connection that nobody has used for this long is closed.
const UNUSED: Duration = Duration::from_secs(60);

/// Where the coordinator is, and the key it must prove that it has.
#[derive(Clone, Serialize, Deserialize)]
pub struct Pool {
    pub address: String,
    pub key: Key,
}

impl Pool {
    pub fn new(address: &str, key: Key) -> Self {
        let whole = address.contains(':');
        Self { address: if whole { address.into() } else { format!("{address}:{PORT}") }, key }
    }

    pub fn save(&self, home: &Path) -> Result<()> {
        fs::create_dir_all(home)?;
        Ok(fs::write(home.join("pool.json"), serde_json::to_string_pretty(self)?)?)
    }

    pub fn load(home: &Path) -> Result<Self> {
        let text = fs::read(home.join("pool.json"))
            .map_err(|_| "this machine is in no pool: use `sobras serve` or `sobras join`")?;
        Ok(serde_json::from_slice(&text)?)
    }
}

/// Keeps its connections open, so that asking costs one round trip.
pub struct Line {
    pool: Pool,
    identity: Arc<Identity>,
    idle: Mutex<Vec<(Instant, Channel)>>,
    /// A way to the coordinator that is shorter than the one it was given, while it answers.
    nearer: Mutex<Option<String>>,
}

type Wanted<'a> = &'a dyn Fn() -> bool;

/// Reads a file for as long as somebody wants it.
struct While<'a>(File, Wanted<'a>);

impl Read for While<'_> {
    fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
        if !self.1() {
            return Err(io::Error::other("it was no longer wanted"));
        }
        self.0.read(to)
    }
}

impl Line {
    pub fn new(pool: Pool, identity: Arc<Identity>) -> Self {
        Self { pool, identity, idle: Mutex::default(), nearer: Mutex::default() }
    }

    /// The key of this machine.
    pub fn key(&self) -> Key {
        self.identity.key
    }

    pub fn call(&self) -> Result<Channel> {
        Channel::call(&self.pool.address, &self.identity, self.pool.key)
    }

    pub fn nearer(&self, way: Option<String>) {
        *self.nearer.lock().expect("a way is never left broken") = way;
    }

    /// By the shortest way. One that fails is not tried again until somebody says another.
    fn dial(&self) -> Result<Channel> {
        let way = self.nearer.lock().expect("a way is never left broken").clone();
        if let Some(way) = way {
            match Channel::near(&way, &self.identity, self.pool.key) {
                Ok(channel) => return Ok(channel),
                Err(_) => self.nearer(None),
            }
        }
        self.call()
    }

    /// Does something with a connection: one that was idle or, if those are
    /// dead by now, a new one. So it may be done twice.
    fn with<T>(&self, ask: impl FnMut(&mut Channel) -> Result<T>) -> Result<T> {
        let (channel, answer) = self.open(ask)?;
        self.rest(channel);
        Ok(answer)
    }

    fn rest(&self, channel: Channel) {
        let mut idle = self.idle.lock().expect("a list is never left broken");
        idle.retain(|(since, _)| since.elapsed() < UNUSED);
        idle.push((Instant::now(), channel));
    }

    fn open<T>(&self, mut ask: impl FnMut(&mut Channel) -> Result<T>) -> Result<(Channel, T)> {
        loop {
            let idle = self.idle.lock().expect("a list is never left broken").pop();
            let fresh = idle.is_none();
            let mut channel = idle.map_or_else(|| self.dial(), |(_, channel)| Ok(channel))?;
            match ask(&mut channel) {
                Ok(answer) => return Ok((channel, answer)),
                Err(error) if fresh => return Err(error),
                Err(_) => {}
            }
        }
    }

    pub fn ask(&self, request: &Request) -> Result<Reply> {
        accepted(self.with(|channel| ask(channel, request))?)
    }

    /// Does something, again and again while the network fails, for as long as the
    /// coordinator keeps a job for whoever is away.
    pub fn patiently<T>(&self, mut attempt: impl FnMut() -> Result<T>) -> Result<T> {
        let (start, mut said) = (Instant::now(), false);
        loop {
            match attempt() {
                Err(error) if is_network(&error) && start.elapsed() < AWAY => {
                    if !said && start.elapsed() > GONE {
                        eprintln!("{error}. Trying again: the work goes on without us");
                        said = true;
                    }
                    thread::sleep(Duration::from_millis(500));
                }
                result => return result,
            }
        }
    }

    fn put(&self, files: &[(&Blob, &Path)], wanted: Wanted) -> Result<()> {
        self.with(|channel| {
            for (position, (blob, path)) in files.iter().enumerate() {
                if position >= AHEAD {
                    accepted(channel.receive()?)?;
                }
                channel.send(&Request::Put((*blob).clone()))?;
                channel.send_bytes(While(File::open(path)?, wanted), blob.size)?;
            }
            for _ in 0..files.len().min(AHEAD) {
                accepted(channel.receive()?)?;
            }
            Ok(())
        })
    }

    /// Sends a short text that is in no file.
    pub fn put_text(&self, blob: &Blob, text: &str) -> Result<()> {
        self.with(|channel| {
            channel.send(&Request::Put(blob.clone()))?;
            channel.send_bytes(text.as_bytes(), blob.size)?;
            accepted(channel.receive()?).map(drop)
        })
    }

    /// Sends the files that the coordinator does not have yet.
    pub fn put_missing<'a>(&self, files: impl Iterator<Item = (&'a Blob, &'a Path)>) -> Result<()> {
        self.put_missing_while(files, &|| true)
    }

    /// The same, but it stops in the middle when they are no longer wanted.
    pub fn put_missing_while<'a>(
        &self,
        files: impl Iterator<Item = (&'a Blob, &'a Path)>,
        wanted: Wanted,
    ) -> Result<()> {
        let files: Vec<_> = files.collect();
        match files[..] {
            [] => return Ok(()),
            // Asking would cost as much as sending it.
            [(blob, _)] if blob.size <= SMALL => return self.put(&files, wanted),
            _ => {}
        }
        let hashes = files.iter().map(|(blob, _)| blob.hash).collect();
        let Reply::Lacking(lacking) = self.ask(&Request::Lacks(hashes))? else {
            return Err(surprise());
        };
        let mut lacking: HashSet<Hash> = lacking.into_iter().collect();
        // The same contents may be there under two names.
        self.put(
            &files.into_iter().filter(|(blob, _)| lacking.remove(&blob.hash)).collect::<Vec<_>>(),
            wanted,
        )
    }

    /// Brings files. `keep` is given each one with something that writes its
    /// bytes where it is told, and has to check the hash.
    pub fn get(
        &self,
        blobs: &[&Blob],
        mut keep: impl FnMut(usize, &mut dyn FnMut(&mut dyn Write) -> Result<()>) -> Result<()>,
    ) -> Result<()> {
        if blobs.is_empty() {
            return Ok(());
        }
        // Only the first question may be repeated: half a file cannot.
        let (mut channel, first) = self.open(|channel| {
            blobs.iter().take(AHEAD).try_for_each(|blob| channel.send(&Request::Get(blob.hash)))?;
            channel.receive()
        })?;
        let (mut first, mut unasked) = (Some(first), blobs.iter().skip(AHEAD));
        for (position, blob) in blobs.iter().enumerate() {
            match accepted(first.take().map_or_else(|| channel.receive(), Ok)?)? {
                Reply::Bytes(sent) if sent == **blob => {}
                _ => return Err(surprise()),
            }
            keep(position, &mut |to| channel.receive_bytes(to, blob.size))?;
            if let Some(next) = unasked.next() {
                channel.send(&Request::Get(next.hash))?;
            }
        }
        self.rest(channel);
        Ok(())
    }
}

impl Line {
    /// Brings some part of a large file that nobody else is bringing.
    pub fn part(&self, share: &Share, lacks: Vec<usize>) -> Result<()> {
        let request = Request::Part { hash: share.blob.hash, lacks };
        let (mut channel, reply) = self.open(|channel| ask(channel, &request))?;
        let Reply::Part(part) = accepted(reply)? else { return Err(surprise()) };
        let size = share.size(part);
        match share.claim(part) {
            Some(claim) => channel.receive_bytes(claim, size)?,
            // Another machine was faster, and the bytes are on their way.
            None => channel.receive_bytes(std::io::sink(), size)?,
        }
        self.rest(channel);
        Ok(())
    }
}

pub fn ask(channel: &mut Channel, request: &Request) -> Result<Reply> {
    channel.send(request)?;
    channel.receive()
}

pub fn accepted(reply: Reply) -> Result<Reply> {
    match reply {
        Reply::Refused(reason) => Err(reason.into()),
        Reply::Unapproved => Err("the coordinator has not approved this machine".into()),
        reply => Ok(reply),
    }
}

/// Whether nothing was heard in time, and the other side may still be there.
pub fn is_silence(error: &crate::Error) -> bool {
    let kind = error.downcast_ref::<io::Error>().map(io::Error::kind);
    matches!(kind, Some(ErrorKind::TimedOut | ErrorKind::WouldBlock))
}

/// Whether it was the network that failed, and trying again may help.
pub fn is_network(error: &crate::Error) -> bool {
    use ErrorKind::*;
    let kind = error.downcast_ref::<io::Error>().map(io::Error::kind);
    let broken = [ConnectionRefused, ConnectionReset, ConnectionAborted, NotConnected, BrokenPipe];
    let lost = [UnexpectedEof, HostUnreachable, NetworkUnreachable, NetworkDown, AddrNotAvailable];
    is_silence(error) || kind.is_some_and(|kind| broken.contains(&kind) || lost.contains(&kind))
}

pub fn surprise() -> crate::Error {
    "the coordinator answered something else: are both the same version?".into()
}
