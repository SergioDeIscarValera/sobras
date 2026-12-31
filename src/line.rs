//! Asking things of the coordinator, from any thread.

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::channel::Channel;
use crate::id::Key;
use crate::identity::Identity;
use crate::protocol::{PORT, Reply, Request};
use crate::store::Blob;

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
    idle: Mutex<Vec<Channel>>,
}

impl Line {
    pub fn new(pool: Pool, identity: Arc<Identity>) -> Self {
        Self { pool, identity, idle: Mutex::default() }
    }

    /// The key of this machine.
    pub fn key(&self) -> Key {
        self.identity.key
    }

    pub fn call(&self) -> Result<Channel> {
        Channel::call(&self.pool.address, &self.identity, self.pool.key)
    }

    /// Does something with a connection: one that was idle or, if those are
    /// dead by now, a new one. So it may be done twice.
    fn with<T>(&self, mut ask: impl FnMut(&mut Channel) -> Result<T>) -> Result<T> {
        loop {
            let idle = self.idle.lock().expect("a list is never left broken").pop();
            let fresh = idle.is_none();
            let mut channel = idle.map_or_else(|| self.call(), Ok)?;
            match ask(&mut channel) {
                Ok(answer) => {
                    self.idle.lock().expect("a list is never left broken").push(channel);
                    return Ok(answer);
                }
                Err(error) if fresh => return Err(error),
                Err(_) => {}
            }
        }
    }

    pub fn ask(&self, request: &Request) -> Result<Reply> {
        accepted(self.with(|channel| ask(channel, request))?)
    }

    pub fn put(&self, blob: &Blob, path: &Path) -> Result<()> {
        let reply = self.with(|channel| {
            channel.send(&Request::Put(blob.clone()))?;
            channel.send_bytes(File::open(path)?, blob.size)?;
            channel.receive()
        })?;
        accepted(reply).map(|_| ())
    }

    /// Sends the files that the coordinator does not have yet.
    pub fn put_missing<'a>(
        &self,
        files: impl Iterator<Item = (&'a Blob, &'a Path)> + Clone,
    ) -> Result<()> {
        let hashes: Vec<_> = files.clone().map(|(blob, _)| blob.hash).collect();
        if hashes.is_empty() {
            return Ok(());
        }
        let Reply::Lacking(mut lacking) = self.ask(&Request::Lacks(hashes))? else {
            return Err(surprise());
        };
        for (blob, path) in files {
            if let Some(position) = lacking.iter().position(|hash| *hash == blob.hash) {
                self.put(blob, path)?;
                lacking.swap_remove(position);
                // The same contents may have been asked about under two names.
                lacking.retain(|hash| *hash != blob.hash);
            }
        }
        Ok(())
    }

    /// Writes the bytes of a file in `to`. Whoever calls checks the hash.
    pub fn get(&self, blob: &Blob, to: &mut dyn Write) -> Result<()> {
        // Not `with`: half a file already written cannot be asked for again.
        let mut channel = self.call()?;
        match accepted(ask(&mut channel, &Request::Get(blob.hash))?)? {
            Reply::Bytes(sent) if sent == *blob => channel.receive_bytes(to, blob.size),
            _ => Err(surprise()),
        }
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

pub fn surprise() -> crate::Error {
    "the coordinator answered something else: are both the same version?".into()
}
