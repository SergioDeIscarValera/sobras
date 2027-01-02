//! Files kept by the hash of what is in them, so that none travels twice.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::id::{Hash, Id};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blob {
    pub hash: Hash,
    pub size: u64,
}

impl Blob {
    pub fn of(contents: &[u8]) -> Self {
        Self { hash: Id(*blake3::hash(contents).as_bytes()), size: contents.len() as u64 }
    }
}

/// A file with the name it has for a command: relative, with `/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Named {
    pub name: String,
    pub blob: Blob,
}

pub struct Store {
    folder: PathBuf,
    /// Past this many bytes, what was used longest ago goes.
    limit: u64,
    room: Mutex<Room>,
    next: AtomicU64,
}

/// Looking at every file is slow, so it is done only when there may be a need.
struct Room {
    used: u64,
    /// How much may be used before looking again.
    enough: u64,
}

/// Passes on what it is given, and hashes it.
struct Hashing<W> {
    inner: W,
    hasher: blake3::Hasher,
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let count = self.inner.write(bytes)?;
        self.hasher.update(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

pub fn blob_of(path: &Path) -> Result<Blob> {
    let explain = |error| format!("cannot read {}: {error}", path.display());
    let mut file = File::open(path).map_err(explain)?;
    let mut hashing = Hashing { inner: std::io::sink(), hasher: blake3::Hasher::new() };
    let mut chunk = vec![0; 256 * 1024];
    let mut size = 0;
    loop {
        match file.read(&mut chunk).map_err(explain)? {
            0 => break,
            count => {
                hashing.write_all(&chunk[..count])?;
                size += count as u64;
            }
        }
    }
    Ok(Blob { hash: Id(*hashing.hasher.finalize().as_bytes()), size })
}

/// Lets `fill` write a file, and fails if it is not what was promised.
pub fn receive(
    path: &Path,
    blob: &Blob,
    fill: impl FnOnce(&mut dyn Write) -> Result<()>,
) -> Result<()> {
    let mut hashing = Hashing { inner: File::create(path)?, hasher: blake3::Hasher::new() };
    fill(&mut hashing)?;
    if hashing.hasher.finalize().as_bytes() != &blob.hash.0 {
        return Err("a file arrived with other contents than promised".into());
    }
    Ok(())
}

/// Turns a name that came from another machine into a path inside a folder,
/// whatever the system of either: no way up, no roots, no drives.
pub fn inside(folder: &Path, name: &str) -> Result<PathBuf> {
    let plain = |part: &str| {
        !part.is_empty()
            && !part.contains(['\\', ':', '\0'])
            && matches!(
                Path::new(part).components().collect::<Vec<_>>()[..],
                [Component::Normal(_)]
            )
    };
    if !name.split('/').all(plain) {
        return Err(format!("refused a file named {name:?}").into());
    }
    Ok(name.split('/').fold(folder.to_path_buf(), |path, part| path.join(part)))
}

/// Puts a file where it was asked for, without copying it if the disk allows.
pub fn put(from: &Path, to: &Path) -> Result<()> {
    if fs::hard_link(from, to).is_err() {
        fs::copy(from, to)?;
    }
    Ok(())
}

/// Every file under a folder, with its name relative to it. Links are left out, or those
/// to a file count as it.
pub fn walk(folder: &Path, links: bool) -> Result<Vec<(String, PathBuf)>> {
    let mut found = Vec::new();
    let mut pending = vec![(String::new(), folder.to_path_buf())];
    while let Some((prefix, folder)) = pending.pop() {
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                return Err(
                    format!("{} has a name that is not text", entry.path().display()).into()
                );
            };
            let name = format!("{prefix}{name}");
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push((format!("{name}/"), entry.path()));
            } else if kind.is_file() || links && kind.is_symlink() && entry.path().is_file() {
                found.push((name, entry.path()));
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Whether a name follows a pattern, where `*` stands for any text, also with `/`.
pub fn matches(pattern: &str, name: &str) -> bool {
    let Some((start, rest)) = pattern.split_once('*') else { return pattern == name };
    let Some(mut name) = name.strip_prefix(start) else { return false };
    let mut parts = rest.split('*');
    let end = parts.next_back().unwrap_or_default();
    for part in parts {
        let Some(at) = name.find(part) else { return false };
        name = &name[at + part.len()..];
    }
    name.ends_with(end)
}

const LEAST_ROOM: u64 = 10_000_000_000;
const MOST_ROOM: u64 = 200_000_000_000;

/// The bytes that are free in the disk of a folder, if it is known.
pub fn free(folder: &Path) -> Option<u64> {
    let disks = sysinfo::Disks::new_with_refreshed_list().ok()?;
    let here = folder.canonicalize().unwrap_or(folder.to_owned());
    let here = here.to_string_lossy();
    // As Windows writes it when it is whole.
    let here = Path::new(here.trim_start_matches(r"\\?\"));
    // Of two disks one inside the other, it is in the one with the longest path.
    let mine = disks.iter().filter(|disk| here.starts_with(disk.mount_point()));
    let mine = mine.max_by_key(|disk| disk.mount_point().as_os_str().len());
    mine.map(|disk| disk.available_space())
}

/// The disk for the files of the jobs if nobody says it: a part of what is free, with those
/// that are there already. A single model may take 10 GB, but a disk is never filled for one.
pub fn usual_room(folder: &Path) -> u64 {
    let sizes = fs::read_dir(folder).into_iter().flatten().flatten();
    let used: u64 = sizes.filter_map(|file| Some(file.metadata().ok()?.len())).sum();
    part(free(folder).unwrap_or(0).saturating_add(used))
}

fn part(all: u64) -> u64 {
    (all / 4).clamp(LEAST_ROOM, MOST_ROOM).min(all / 2)
}

impl Store {
    pub fn open(folder: PathBuf, limit: u64) -> Result<Self> {
        fs::create_dir_all(&folder)?;
        let mut used = 0;
        for (name, path) in walk(&folder, false)? {
            // What was half received when the program ended.
            if name.ends_with(".part") {
                fs::remove_file(path)?;
            } else {
                used += fs::metadata(path)?.len();
            }
        }
        let room = Mutex::new(Room { used, enough: limit });
        Ok(Self { folder, limit, room, next: AtomicU64::new(0) })
    }

    pub fn path(&self, hash: &Hash) -> PathBuf {
        self.folder.join(hash.to_string())
    }

    pub fn has(&self, hash: &Hash) -> bool {
        self.path(hash).exists()
    }

    /// Lets `fill` write a file, and keeps it only if it is what was promised.
    pub fn receive(
        &self,
        blob: &Blob,
        fill: impl FnOnce(&mut dyn Write) -> Result<()>,
    ) -> Result<()> {
        let part = self.part();
        let kept = receive(&part, blob, fill).and_then(|()| self.keep(blob, &part));
        let _ = fs::remove_file(&part);
        // Two threads may bring the same file: the second finds it in place.
        if self.has(&blob.hash) { Ok(()) } else { kept }
    }

    /// Where to write a file until it is whole.
    pub fn part(&self) -> PathBuf {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        self.folder.join(format!("{number}.part"))
    }

    /// Takes a file whose hash was checked.
    pub fn keep(&self, blob: &Blob, part: &Path) -> Result<()> {
        protect(part)?;
        let mut room = self.room.lock().expect("two numbers are never left broken");
        let known = self.has(&blob.hash);
        fs::rename(part, self.path(&blob.hash))?;
        room.used += if known { 0 } else { blob.size };
        Ok(())
    }

    /// Puts a file where a command will find it, without copying it if the
    /// disk allows. It is read only: a command cannot change what others use.
    pub fn place(&self, hash: &Hash, target: &Path) -> Result<()> {
        if let Some(folder) = target.parent() {
            fs::create_dir_all(folder)?;
        }
        let source = self.path(hash);
        let _ = touch(&source, SystemTime::now());
        put(&source, target)
    }

    /// Removes the files used longest ago, but none that `needed` names. It
    /// only asks which those are when there is no more room.
    pub fn trim(&self, needed: impl FnOnce() -> HashSet<Hash>) -> Result<()> {
        let mut room = self.room.lock().expect("two numbers are never left broken");
        if room.used <= room.enough {
            return Ok(());
        }
        let needed = needed();
        let mut files = Vec::new();
        for (name, path) in walk(&self.folder, false)? {
            let Ok(hash) = name.parse::<Hash>() else { continue };
            match fs::metadata(&path) {
                Ok(data) => files.push((data.modified()?, data.len(), hash, path)),
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        let mut total: u64 = files.iter().map(|(_, size, ..)| size).sum();
        files.sort();
        for (_, size, hash, path) in files {
            if total <= self.limit {
                break;
            }
            if !needed.contains(&hash) {
                fs::remove_file(path)?;
                total -= size;
            }
        }
        // If nearly all is needed, the next file would not make it look again.
        *room = Room { used: total, enough: self.limit.max(total + self.limit / 10) };
        Ok(())
    }
}

/// Sets when a file was last used, though it is read only.
fn touch(path: &Path, time: SystemTime) -> std::io::Result<()> {
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
        std::os::windows::fs::OpenOptionsExt::access_mode(&mut options, FILE_WRITE_ATTRIBUTES);
    }
    options.open(path)?.set_modified(time)
}

/// Anybody may read and run it, and nobody may write.
fn protect(path: &Path) -> std::io::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    #[cfg(unix)]
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o555);
    #[cfg(not(unix))]
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_pattern_may_have_any_text_in_it() {
        for (pattern, name) in [
            ("model.bin", "model.bin"),
            ("*.bin", "out/a/model.bin"),
            ("out/*/model.*", "out/a/b/model.bin"),
            ("*cache*", "cache"),
            ("*a*a", "aa"),
            ("*", ""),
        ] {
            assert!(matches(pattern, name), "{pattern} {name}");
        }
        for (pattern, name) in [
            ("model.bin", "out/model.bin"),
            ("*/model.bin", "out/adapter_model.bin"),
            ("out/*", "about/it"),
            ("a*a", "a"),
            ("*b*a", "ab"),
            ("", "a"),
        ] {
            assert!(!matches(pattern, name), "{pattern} {name}");
        }
    }
    use crate::identity::tests::Folder;

    fn put(store: &Store, contents: &'static [u8]) -> Blob {
        let blob = Blob::of(contents);
        store.receive(&blob, |file| Ok(file.write_all(contents)?)).unwrap();
        blob
    }

    #[test]
    fn keeps_what_was_promised_and_nothing_else() {
        let folder = Folder::new();
        let store = Store::open(folder.0.join("store"), 100).unwrap();
        let good = put(&store, b"good");
        let lie = store.receive(&Blob::of(b"promised"), |file| Ok(file.write_all(b"other")?));
        assert!(lie.is_err() && !store.has(&Blob::of(b"promised").hash));
        let names: Vec<_> =
            walk(&folder.0.join("store"), false).unwrap().into_iter().map(|f| f.0).collect();
        assert_eq!(names, [good.hash.to_string()]);
        // Again, over a file that is read only.
        put(&store, b"good");
        store.place(&good.hash, &folder.0.join("work/scene.blend")).unwrap();
        assert_eq!(blob_of(&folder.0.join("work/scene.blend")).unwrap(), good);
    }

    #[test]
    fn the_disk_for_the_files_is_known_before_there_are_any() {
        let folder = Folder::new();
        assert!(free(&folder.0).is_some_and(|free| free > 0));
        let room = usual_room(&folder.0.join("nothing/yet"));
        assert!((1..=MOST_ROOM).contains(&room), "{room}");
        let parts = [6, 30, 100, 4000].map(|all| part(all * 1_000_000_000) / 1_000_000_000);
        assert_eq!(parts, [3, 10, 25, 200]);
    }

    #[test]
    fn a_command_cannot_change_a_kept_file() {
        let folder = Folder::new();
        let store = Store::open(folder.0.join("store"), 100).unwrap();
        let kept = put(&store, b"kept");
        let target = folder.0.join("input");
        store.place(&kept.hash, &target).unwrap();
        let written = File::options().write(true).open(&target);
        // The administrator may write anywhere on Linux.
        #[cfg(unix)]
        // SAFETY: it only returns a number.
        let powerful = unsafe { libc::geteuid() } == 0;
        #[cfg(not(unix))]
        let powerful = false;
        assert!(written.is_err() || powerful);
        fs::remove_file(target).unwrap();
        assert!(store.has(&kept.hash));
    }

    #[test]
    fn forgets_the_oldest_that_nobody_needs() {
        let folder = Folder::new();
        let store = Store::open(folder.0.clone(), 8).unwrap();
        let blobs = [put(&store, b"aaaa"), put(&store, b"bbbb"), put(&store, b"cccc")];
        for (age, blob) in blobs.iter().rev().enumerate() {
            let time = SystemTime::now() - Duration::from_secs(60 * age as u64);
            touch(&store.path(&blob.hash), time).unwrap();
        }
        store.trim(|| HashSet::from([blobs[0].hash])).unwrap();
        assert_eq!(blobs.map(|blob| store.has(&blob.hash)), [true, false, true]);
        // With room to spare it does not even ask.
        store.trim(|| unreachable!()).unwrap();
    }

    #[test]
    fn names_from_outside_stay_inside() {
        let folder = Path::new("work");
        assert_eq!(inside(folder, "a/b.png").unwrap(), folder.join("a").join("b.png"));
        for name in [
            "",
            "/etc/passwd",
            "../key",
            "a/../../key",
            "a//b",
            "C:/x",
            "a\\..\\b",
            "./a",
            "a/",
            "nul:",
        ] {
            assert!(inside(folder, name).is_err(), "{name}");
        }
    }
}
