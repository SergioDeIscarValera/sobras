//! What is done of a work, kept in a folder of whoever asked for it until all of it is. If
//! the work is cut, or a part of it fails, the same order does only what is missing.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, TryLockError};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::id::{Hash, Key};
use crate::items::Items;
use crate::line::Line;
use crate::protocol::{Finished, Job, Left, Outcome, Printed};
use crate::span::Span;
use crate::store::{Blob, Named, blob_of, receive};

pub struct Record {
    list: File,
    path: PathBuf,
    /// What the pieces made, by its hash.
    files: PathBuf,
    /// The files of the pieces that ended.
    made: HashSet<Hash>,
    /// The last that each item left to go on from there.
    saved: HashMap<Hash, Left>,
}

/// A piece that went well. Its place may be another if the list of items changes.
struct Entry {
    about: Hash,
    finished: Finished,
}

/// A line of the list.
#[derive(Serialize, Deserialize)]
enum Noted {
    Finished(Hash, Box<Finished>),
    /// An item that has not ended, and what it left to go on from there.
    Saved(Hash, Left),
}

/// All that a piece made, with what it printed if it was long.
fn blobs(finished: &Finished) -> impl Iterator<Item = &Blob> {
    let (files, printed) = match &finished.result {
        Ok(Outcome::Ended { output, errors, files, .. }) => (&files[..], Some([output, errors])),
        _ => (&[][..], None),
    };
    let printed = printed.into_iter().flatten().filter_map(|printed| match printed {
        Printed::Stored(blob) => Some(blob),
        Printed::Text(_) => None,
    });
    files.iter().map(|file| &file.blob).chain(printed)
}

fn hash(blob: &Blob) -> Hash {
    blob.hash
}

fn went_well(finished: &Finished) -> bool {
    matches!(finished.result, Ok(Outcome::Ended { code: 0, .. }))
}

/// What a piece does, which is known by its item. The numbers of a range say it themselves.
fn about(finished: &Finished, items: &Items) -> Hash {
    let item = if finished.span.is_some() { "" } else { items.get(finished.index) };
    name(item)
}

fn name(item: &str) -> Hash {
    Blob::of(item.as_bytes()).hash
}

/// The same for two jobs if a piece of one is good for the other: where they run, how many
/// times each piece is tried and which others there are change nothing of it.
fn key(job: &Job) -> Result<Key> {
    let same = (&job.command, &job.program, &job.env, &job.skip, &job.checkpoint, &job.inputs);
    let text = serde_json::to_string(&(same, job.warm, job.split.is_some()))?;
    Ok(Blob::of(text.as_bytes()).hash)
}

impl Record {
    /// Opens what is known of a job, and takes out of it what is done. Returns those pieces.
    pub fn open(folder: &Path, job: &mut Job) -> Result<(Self, Vec<Finished>)> {
        let explain = |error| format!("{}: {error}", folder.display());
        fs::create_dir_all(folder).map_err(explain)?;
        let path = folder.join(key(job)?.to_string());
        let files = path.with_added_extension("files");
        fs::create_dir_all(&files).map_err(explain)?;
        let mut options = File::options();
        let mut list = options.read(true).write(true).create(true).truncate(false).open(&path)?;
        match list.try_lock() {
            Err(TryLockError::WouldBlock) => {
                return Err(
                    format!("the same order is being done with {}", folder.display()).into()
                );
            }
            // Where the disk cannot, nobody is told.
            Ok(()) | Err(TryLockError::Error(_)) => {}
        }
        let (mut known, mut saved, mut end) = (Vec::new(), HashMap::new(), 0);
        let mut lines = BufReader::new(&list);
        let mut line = Vec::new();
        // The last one may be a half, if it was being written.
        while lines.read_until(b'\n', &mut line)? > 0 && line.ends_with(b"\n") {
            match serde_json::from_slice(&line) {
                Ok(Noted::Finished(about, finished)) => {
                    saved.remove(&about);
                    known.push(Entry { about, finished: *finished });
                }
                Ok(Noted::Saved(about, left)) => {
                    saved.insert(about, left);
                }
                Err(_) => break,
            }
            end += line.len() as u64;
            line.clear();
        }
        list.set_len(end)?;
        list.seek(SeekFrom::Start(end))?;
        let mut record = Self { list, path, files, made: HashSet::new(), saved };
        record.forget_changed(&mut known);
        record.made = known.iter().flat_map(|entry| blobs(&entry.finished)).map(hash).collect();
        let done = match job.split {
            Some(split) => {
                let done = of_range(split, known);
                job.done = done.iter().filter_map(|finished| finished.span).collect();
                done
            }
            None => of_items(&job.items, known),
        };
        Ok((record, done))
    }

    /// Leaves out what made a file that is not there or is not the same. It may be also
    /// where it was asked for, and somebody wrote on it.
    fn forget_changed(&mut self, known: &mut Vec<Entry>) {
        let mut seen: HashMap<Hash, bool> = HashMap::new();
        let mut saved = std::mem::take(&mut self.saved);
        let mut is_same = |blob: &Blob| {
            *seen.entry(blob.hash).or_insert_with(|| {
                let place = self.place(&blob.hash);
                let same = blob_of(&place).is_ok_and(|now| now == *blob);
                if !same {
                    // Or it would pass for the good one when it comes again.
                    let _ = fs::remove_file(place);
                }
                same
            })
        };
        known.retain(|entry| blobs(&entry.finished).all(&mut is_same));
        saved.retain(|_, left| left.files.iter().all(|file| is_same(&file.blob)));
        self.saved = saved;
    }

    fn place(&self, hash: &Hash) -> PathBuf {
        self.files.join(hash.to_string())
    }

    /// Where a file is, if a piece that is noted made it.
    pub fn has(&self, blob: &Blob) -> Option<PathBuf> {
        Some(self.place(&blob.hash)).filter(|path| path.exists())
    }

    /// Brings files that are not here.
    fn bring(&self, line: &Line, blobs: &[&Blob]) -> Result<()> {
        line.patiently(|| {
            let mut asked = HashSet::new();
            let lacks = |blob: &&&Blob| asked.insert(blob.hash) && self.has(blob).is_none();
            let blobs: Vec<&Blob> = blobs.iter().filter(lacks).copied().collect();
            line.get(&blobs, |position, bytes| {
                let place = self.place(&blobs[position].hash);
                let part = place.with_added_extension("part");
                receive(&part, blobs[position], |to| bytes(to))?;
                Ok(fs::rename(part, place)?)
            })
        })
    }

    fn write(&mut self, noted: &[Noted]) -> Result<()> {
        let mut text = Vec::new();
        for noted in noted {
            serde_json::to_writer(&mut text, noted)?;
            text.push(b'\n');
        }
        Ok(self.list.write_all(&text)?)
    }

    /// Notes those that went well, once their files are here.
    pub fn note(&mut self, line: &Line, items: &Items, finished: &[Finished]) -> Result<()> {
        let well = || finished.iter().filter(|finished| went_well(finished));
        let blobs: Vec<&Blob> = well().flat_map(blobs).collect();
        self.bring(line, &blobs)?;
        self.made.extend(blobs.into_iter().map(hash));
        let noted =
            well().map(|finished| Noted::Finished(about(finished, items), finished.clone().into()));
        self.write(&noted.collect::<Vec<_>>())?;
        for finished in well().filter(|finished| finished.span.is_none()) {
            let old = self.saved.remove(&about(finished, items));
            self.drop_old(old.map_or_else(Vec::new, |left| left.files));
        }
        Ok(())
    }

    /// Notes what an item left to go on from there, in the place of what it left before.
    pub fn save(&mut self, line: &Line, item: &str, left: Left) -> Result<()> {
        let blobs: Vec<&Blob> = left.files.iter().map(|file| &file.blob).collect();
        if let Err(error) = self.bring(line, &blobs) {
            // The piece goes on, and will leave another.
            eprintln!("what a piece left to go on from there was not kept: {error}");
            return Ok(());
        }
        self.write(&[Noted::Saved(name(item), left.clone())])?;
        let old = self.saved.insert(name(item), left);
        self.drop_old(old.map_or_else(Vec::new, |left| left.files));
        Ok(())
    }

    /// Removes what nobody would go on from any more: they may be large.
    fn drop_old(&self, files: Vec<Named>) {
        if files.is_empty() {
            return;
        }
        let saved = self.saved.values().flat_map(|left| &left.files).map(|file| file.blob.hash);
        let needed: HashSet<Hash> = saved.chain(self.made.iter().copied()).collect();
        for file in files.iter().filter(|file| !needed.contains(&file.blob.hash)) {
            let _ = fs::remove_file(self.place(&file.blob.hash));
        }
    }

    /// What these items left when they were cut, with the place of each.
    pub fn saved(&self, items: &Items) -> Vec<(usize, Left)> {
        let saved = |index| Some((index, self.saved.get(&name(items.get(index)))?.clone()));
        (0..items.len()).filter_map(saved).collect()
    }

    /// Forgets all of it, once it is where it was asked for.
    pub fn end(self) -> Result<()> {
        let Self { list, path, files, .. } = self;
        // Windows removes nothing that is open.
        drop(list);
        fs::remove_dir_all(files)?;
        Ok(fs::remove_file(path)?)
    }
}

/// The pieces of a range that are in it and do not repeat each other.
fn of_range(split: Span, known: Vec<Entry>) -> Vec<Finished> {
    let mut done: Vec<Finished> = known.into_iter().map(|entry| entry.finished).collect();
    done.sort_by_key(|finished| finished.place().from);
    let mut next = split.from;
    done.retain(|finished| {
        let place = finished.place();
        let fits = place.from >= next && place.to <= split.to;
        next = if fits { place.to } else { next };
        fits
    });
    done
}

/// Those of the items that are still asked for, in the place that each one has now.
fn of_items(items: &Items, known: Vec<Entry>) -> Vec<Finished> {
    let mut by_item: HashMap<Hash, Vec<Finished>> = HashMap::new();
    for entry in known {
        by_item.entry(entry.about).or_default().push(entry.finished);
    }
    let done = (0..items.len()).filter_map(|index| {
        // Two that are the same were two pieces.
        let finished = by_item.get_mut(&name(items.get(index)))?.pop()?;
        Some(Finished { index, ..finished })
    });
    done.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(item: &str, index: usize, span: Option<Span>) -> Entry {
        let result = Err("only to tell them apart".into());
        let finished = Finished {
            index,
            span,
            host: None,
            tries: 1,
            result,
            checked: None,
            moved: Vec::new(),
        };
        Entry { about: name(item), finished }
    }

    #[test]
    fn what_is_done_is_found_in_another_list() {
        let known = || vec![entry("a", 0, None), entry("b", 1, None), entry("b", 2, None)];
        let places = |items: &[&str]| {
            let done = of_items(&items.iter().collect(), known());
            done.iter().map(|finished| finished.index).collect::<Vec<_>>()
        };
        assert_eq!(places(&["new", "b", "a"]), [1, 2]);
        assert_eq!(places(&["b", "b", "b"]), [0, 1]);
        assert!(places(&["c"]).is_empty());
    }

    #[test]
    fn of_a_range_nothing_counts_twice() {
        let spans = [(20, 30), (0, 10), (5, 15), (10, 12), (28, 40)];
        let known = spans.map(|(from, to)| entry("", 0, Some(Span { from, to })));
        let done = of_range(Span { from: 0, to: 35 }, known.into());
        let done: Vec<_> = done.iter().map(|finished| finished.place().from).collect();
        assert_eq!(done, [0, 10, 20]);
    }
}
