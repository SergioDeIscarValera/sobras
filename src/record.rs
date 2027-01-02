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
use crate::protocol::{Finished, Job, Outcome, Printed};
use crate::span::Span;
use crate::store::{Blob, blob_of, receive};

pub struct Record {
    list: File,
    path: PathBuf,
    /// What the pieces made, by its hash.
    files: PathBuf,
}

/// A piece that went well. Its place may be another if the list of items changes.
#[derive(Serialize, Deserialize)]
struct Entry {
    about: Hash,
    finished: Finished,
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

fn went_well(finished: &Finished) -> bool {
    matches!(finished.result, Ok(Outcome::Ended { code: 0, .. }))
}

/// What a piece does, which is known by its item. The numbers of a range say it themselves.
fn about(finished: &Finished, items: &Items) -> Hash {
    let item = if finished.span.is_some() { "" } else { items.get(finished.index) };
    Blob::of(item.as_bytes()).hash
}

/// The same for two jobs if a piece of one is good for the other: where they run, how many
/// times each piece is tried and which others there are change nothing of it.
fn key(job: &Job) -> Result<Key> {
    let same = (&job.command, &job.program, &job.env, &job.skip, &job.inputs);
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
        let (mut known, mut end) = (Vec::new(), 0);
        let mut lines = BufReader::new(&list);
        let mut line = Vec::new();
        // The last one may be a half, if it was being written.
        while lines.read_until(b'\n', &mut line)? > 0 && line.ends_with(b"\n") {
            let Ok(entry) = serde_json::from_slice::<Entry>(&line) else { break };
            known.push(entry);
            end += line.len() as u64;
            line.clear();
        }
        list.set_len(end)?;
        list.seek(SeekFrom::Start(end))?;
        let record = Self { list, path, files };
        record.forget_changed(&mut known);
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
    fn forget_changed(&self, known: &mut Vec<Entry>) {
        let mut seen: HashMap<Hash, bool> = HashMap::new();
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
    }

    fn place(&self, hash: &Hash) -> PathBuf {
        self.files.join(hash.to_string())
    }

    /// Where a file is, if a piece that is noted made it.
    pub fn has(&self, blob: &Blob) -> Option<PathBuf> {
        Some(self.place(&blob.hash)).filter(|path| path.exists())
    }

    /// Notes those that went well, once their files are here.
    pub fn note(&mut self, line: &Line, items: &Items, finished: &[Finished]) -> Result<()> {
        let well = || finished.iter().filter(|finished| went_well(finished));
        line.patiently(|| {
            let mut asked = HashSet::new();
            let lacks = |blob: &&Blob| asked.insert(blob.hash) && self.has(blob).is_none();
            let blobs: Vec<&Blob> = well().flat_map(blobs).filter(lacks).collect();
            line.get(&blobs, |position, bytes| {
                let place = self.place(&blobs[position].hash);
                let part = place.with_added_extension("part");
                receive(&part, blobs[position], |to| bytes(to))?;
                Ok(fs::rename(part, place)?)
            })
        })?;
        let mut text = Vec::new();
        for finished in well() {
            let about = about(finished, items);
            serde_json::to_writer(&mut text, &Entry { about, finished: finished.clone() })?;
            text.push(b'\n');
        }
        Ok(self.list.write_all(&text)?)
    }

    /// Forgets all of it, once it is where it was asked for.
    pub fn end(self) -> Result<()> {
        let Self { list, path, files } = self;
        // Windows removes nothing that is open.
        drop(list);
        fs::remove_dir_all(files)?;
        Ok(fs::remove_file(path)?)
    }
}

/// Puts a file where it was asked for, without copying it if the disk allows.
pub fn put(from: &Path, to: &Path) -> Result<()> {
    if fs::hard_link(from, to).is_err() {
        fs::copy(from, to)?;
    }
    Ok(())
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
        let finished = by_item.get_mut(&Blob::of(items.get(index).as_bytes()).hash)?.pop()?;
        Some(Finished { index, ..finished })
    });
    done.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(item: &str, index: usize, span: Option<Span>) -> Entry {
        let result = Err("only to tell them apart".into());
        let finished = Finished { index, span, host: None, tries: 1, result, checked: None };
        Entry { about: Blob::of(item.as_bytes()).hash, finished }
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
