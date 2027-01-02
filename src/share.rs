//! Large files, in parts, from the coordinator and from other machines at the
//! same time. Each machine gets other parts from the coordinator, and they give
//! each other the rest: a home network is often faster than the way to it.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::channel::Channel;
use crate::id::Hash;
use crate::store::Blob;

pub const PART: u64 = 2 << 20;
/// Smaller files are not worth the talk.
pub const LARGE: u64 = 4 * PART;
/// How long two machines with nothing to give each other wait for more.
const PATIENCE: Duration = Duration::from_secs(10);
const PAUSE: Duration = Duration::from_millis(50);
/// How long half a file waits for somebody to want the rest.
const KEPT: Duration = Duration::from_secs(600);

pub fn parts(size: u64) -> usize {
    size.div_ceil(PART) as usize
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Missing,
    Coming,
    Here,
}

/// A file that is whole, or on its way.
pub struct Share {
    pub blob: Blob,
    file: File,
    /// Until it is whole. Nobody could run a program that is open to be written.
    writer: Mutex<Option<File>>,
    parts: Mutex<Vec<Part>>,
    /// Rings when a part arrives, or will not.
    news: Condvar,
    /// The file to remove if it is never finished.
    unfinished: Mutex<Option<PathBuf>>,
}

/// One turn of a trade. The bytes of `part` follow.
#[derive(Serialize, Deserialize)]
pub struct Turn {
    pub hash: Hash,
    /// A letter for each part: `1` if it is there.
    have: String,
    ask: Option<usize>,
    part: Option<usize>,
}

/// A part that somebody is bringing. It is missing again if they fail.
pub struct Claim<'a> {
    share: &'a Share,
    pub part: usize,
    written: u64,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let whole = self.written == self.share.size(self.part);
        self.share.parts()[self.part] = if whole { Part::Here } else { Part::Missing };
        self.share.news.notify_all();
    }
}

impl Write for Claim<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let room = self.share.size(self.part) - self.written;
        let bytes = &bytes[..bytes.len().min(room as usize)];
        let writer = self.share.writer.lock().expect("a file is never left broken");
        let writer = writer.as_ref().ok_or(io::ErrorKind::ReadOnlyFilesystem)?;
        let count = write_at(writer, bytes, self.part as u64 * PART + self.written)?;
        self.written += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct From<'a> {
    file: &'a File,
    at: u64,
}

impl Read for From<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let count = read_at(self.file, bytes, self.at)?;
        self.at += count as u64;
        Ok(count)
    }
}

#[cfg(unix)]
use std::os::unix::fs::FileExt;
#[cfg(windows)]
use std::os::windows::fs::FileExt;

#[cfg(unix)]
fn read_at(file: &File, bytes: &mut [u8], at: u64) -> io::Result<usize> {
    file.read_at(bytes, at)
}
#[cfg(windows)]
fn read_at(file: &File, bytes: &mut [u8], at: u64) -> io::Result<usize> {
    file.seek_read(bytes, at)
}
#[cfg(unix)]
fn write_at(file: &File, bytes: &[u8], at: u64) -> io::Result<usize> {
    file.write_at(bytes, at)
}
#[cfg(windows)]
fn write_at(file: &File, bytes: &[u8], at: u64) -> io::Result<usize> {
    file.seek_write(bytes, at)
}

/// The last file that was left half way, because its job ended or the network
/// failed. The next job often wants the same one, and then it goes on from there.
#[derive(Default)]
pub struct Half(Mutex<Option<(Instant, Arc<Share>, PathBuf)>>);

impl Half {
    fn kept(&self) -> MutexGuard<'_, Option<(Instant, Arc<Share>, PathBuf)>> {
        self.0.lock().expect("half a file is never left broken")
    }

    pub fn leave(&self, share: Arc<Share>, path: PathBuf) {
        *self.kept() = Some((Instant::now(), share, path));
    }

    /// The half of this file, if it is there. Of another one, it stays.
    pub fn take(&self, blob: &Blob) -> Option<(Arc<Share>, PathBuf)> {
        let (_, share, path) = self.kept().take_if(|(_, share, _)| share.blob == *blob)?;
        Some((share, path))
    }

    /// Gives back the disk if nobody came for it.
    pub fn forget(&self) {
        self.kept().take_if(|(since, ..)| since.elapsed() > KEPT);
    }
}

impl Share {
    /// A file to bring, that will be in `path` until it is whole.
    pub fn new(blob: Blob, path: PathBuf) -> Result<Self> {
        let writer = File::create_new(&path)?;
        writer.set_len(blob.size)?;
        let share = Self::with(blob, File::open(&path)?, Part::Missing, Some(path));
        *share.writer.lock().expect("a file is never left broken") = Some(writer);
        Ok(share)
    }

    /// A file that is here already.
    pub fn whole(blob: Blob, path: &Path) -> Result<Self> {
        Ok(Self::with(blob, File::open(path)?, Part::Here, None))
    }

    fn with(blob: Blob, file: File, part: Part, unfinished: Option<PathBuf>) -> Self {
        let parts = Mutex::new(vec![part; parts(blob.size)]);
        Self {
            blob,
            file,
            writer: Mutex::default(),
            parts,
            news: Condvar::new(),
            unfinished: Mutex::new(unfinished),
        }
    }

    fn parts(&self) -> MutexGuard<'_, Vec<Part>> {
        self.parts.lock().expect("the list is never left broken")
    }

    /// The bytes in a part. The last one is shorter, and past it there are none.
    pub fn size(&self, part: usize) -> u64 {
        PART.min(self.blob.size.saturating_sub(part as u64 * PART))
    }

    pub fn is_whole(&self) -> bool {
        self.parts().iter().all(|part| *part == Part::Here)
    }

    /// What nobody is bringing. If nothing, waits a while for news.
    pub fn lacks(&self) -> Vec<usize> {
        let list = |parts: &[Part]| -> Vec<usize> {
            (0..parts.len()).filter(|&at| parts[at] == Part::Missing).collect()
        };
        let parts = self.parts();
        if list(&parts).is_empty() && parts.contains(&Part::Coming) {
            let waited = self.news.wait_timeout(parts, PATIENCE);
            return list(&waited.expect("the list is never left broken").0);
        }
        list(&parts)
    }

    /// Takes charge of a part, unless somebody did.
    pub fn claim(&self, part: usize) -> Option<Claim<'_>> {
        let mut parts = self.parts();
        let state = parts.get_mut(part).filter(|state| **state == Part::Missing)?;
        *state = Part::Coming;
        Some(Claim { share: self, part, written: 0 })
    }

    /// Takes charge of one that another machine has. From the end, because the
    /// coordinator starts from the beginning.
    fn claim_from(&self, have: &str) -> Option<Claim<'_>> {
        have.bytes()
            .enumerate()
            .rev()
            .filter(|(_, there)| *there == b'1')
            .find_map(|(part, _)| self.claim(part))
    }

    /// Nothing more to write.
    pub fn close(&self) {
        self.writer.lock().expect("a file is never left broken").take();
    }

    /// Lets go of its file, that now is where it belongs.
    pub fn finished(&self) {
        self.unfinished.lock().expect("a path is never left broken").take();
    }

    /// Gives and takes parts until both have it all. One calls and the other
    /// was called, with the first turn already read.
    pub fn trade(&self, channel: &mut Channel, called: Option<Turn>) -> Result<()> {
        let calls = called.is_none();
        let mut theirs = called;
        let mut moved = Instant::now();
        loop {
            let claim = theirs.as_ref().and_then(|theirs| self.claim_from(&theirs.have));
            let (have, part) = {
                let parts = self.parts();
                let here = |part: &Part| if *part == Part::Here { '1' } else { '0' };
                let asked = theirs.as_ref().and_then(|theirs| theirs.ask);
                let part = asked.filter(|&part| parts.get(part) == Some(&Part::Here));
                (parts.iter().map(here).collect::<String>(), part)
            };
            let ask = claim.as_ref().map(|claim| claim.part);
            // The caller says goodbye by hanging up, once nobody needs anything.
            let done = !have.contains('0')
                && part.is_none()
                && theirs.as_ref().is_some_and(|theirs| !theirs.have.contains('0'));
            if done || moved.elapsed() > PATIENCE {
                return Ok(());
            }
            channel.send(&Turn { hash: self.blob.hash, have, ask, part })?;
            if let Some(part) = part {
                let from = From { file: &self.file, at: part as u64 * PART };
                channel.send_bytes(from, self.size(part))?;
                moved = Instant::now();
            }
            let answer: Turn = channel.receive()?;
            match (claim, answer.part) {
                (Some(claim), Some(part)) if claim.part == part => {
                    let size = self.size(part);
                    channel.receive_bytes(claim, size)?;
                    moved = Instant::now();
                }
                (_, None) => {}
                _ => return Err("it sent a part that nobody asked for".into()),
            }
            if calls && ask.is_none() && part.is_none() && answer.ask.is_none() {
                thread::sleep(PAUSE);
            }
            theirs = Some(answer);
        }
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        if let Some(path) = self.unfinished.lock().ok().and_then(|mut path| path.take()) {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;
    use crate::channel::Host;
    use crate::identity::Identity;
    use crate::identity::tests::Folder;
    use crate::store::blob_of;

    fn contents() -> Vec<u8> {
        (0..5 * PART / 2 / 4)
            .flat_map(|at| (at as u32).wrapping_mul(0x9e37_79b1).to_le_bytes())
            .collect()
    }

    fn share(folder: &Folder, contents: &[u8], here: &[usize]) -> (Arc<Share>, PathBuf) {
        let path = folder.0.join("file.part");
        let share = Share::new(Blob::of(contents), path.clone()).unwrap();
        for &part in here {
            let start = part * PART as usize;
            let end = start + share.size(part) as usize;
            share.claim(part).unwrap().write_all(&contents[start..end]).unwrap();
        }
        (Arc::new(share), path)
    }

    /// Two machines that speak, and what each one said at the end.
    fn trade(caller: &Arc<Share>, called: &Arc<Share>) -> [Result<()>; 2] {
        let identity = || Identity::open(&Folder::new().0).unwrap();
        let (one, other) = (identity(), identity());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (host, key, called) = (Host::new(&other).unwrap(), other.key, called.clone());
        let answer = thread::spawn(move || {
            let mut channel = host.answer(listener.accept()?.0)?;
            let first = channel.receive()?;
            called.trade(&mut channel, Some(first))
        });
        let mut channel = Channel::call(&address, &one, key).unwrap();
        let said = caller.trade(&mut channel, None);
        drop(channel);
        [said, answer.join().unwrap()]
    }

    #[test]
    fn two_halves_make_two_whole_files() {
        let (contents, folders) = (contents(), [Folder::new(), Folder::new()]);
        let (one, first) = share(&folders[0], &contents, &[0]);
        let (two, second) = share(&folders[1], &contents, &[1, 2]);
        assert!(!one.is_whole() && !two.is_whole());
        trade(&one, &two)[0].as_ref().unwrap();
        for (share, path) in [(one, &first), (two, &second)] {
            assert!(share.is_whole());
            assert_eq!(blob_of(path).unwrap(), share.blob);
            // Never finished, so it leaves nothing.
            drop(share);
            assert!(!path.exists());
        }
    }

    #[test]
    fn who_wants_it_later_finds_the_half_that_came() {
        let (contents, folder, half) = (contents(), Folder::new(), Half::default());
        let (one, path) = share(&folder, &contents, &[0, 2]);
        let blob = one.blob.clone();
        half.leave(one, path.clone());
        half.forget();
        assert!(half.take(&Blob::of(b"another")).is_none());
        let (share, same) = half.take(&blob).unwrap();
        assert_eq!((share.lacks(), &same), (vec![1], &path));
        assert!(half.take(&blob).is_none());
        // Another one takes its place, and it leaves nothing.
        half.leave(share, same);
        half.leave(
            Arc::new(Share::new(Blob::of(b"other"), folder.0.join("other")).unwrap()),
            "".into(),
        );
        assert!(!path.exists());
    }

    #[test]
    fn a_part_that_is_cut_short_is_missing_again() {
        let folder = Folder::new();
        let (share, _) = share(&folder, &contents(), &[]);
        assert_eq!(share.lacks(), [0, 1, 2]);
        let mut claim = share.claim(1).unwrap();
        assert!(share.claim(1).is_none());
        claim.write_all(b"half").unwrap();
        assert_eq!(share.lacks(), [0, 2]);
        drop(claim);
        assert_eq!(share.lacks(), [0, 1, 2]);
        assert!(share.claim(3).is_none());
    }
}
