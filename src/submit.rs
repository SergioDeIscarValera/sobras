//! Sends a job to the pool, and brings back what it makes.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{Error, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use crate::Result;
use crate::board::has;
use crate::id::Key;
use crate::items::Items;
use crate::join::{Join, Total};
use crate::line::{Line, surprise};
use crate::protocol::{
    Finished, Job, Left, Machine, Outcome, Part, Printed, Program, Reply, Request, Said,
};
use crate::record::Record;
use crate::span::Span;
use crate::store::{Blob, Named, blob_of, inside, put, receive, walk};

/// How many pieces have their files brought together.
const BATCH: usize = 100;
/// Letters of what a piece is about, when it has to be named.
const LONGEST: usize = 100;

#[derive(Default)]
pub struct Order {
    pub command: Vec<String>,
    pub items: Items,
    /// Numbers to do in place of the items, and how to put together what each
    /// piece prints.
    pub split: Option<Span>,
    pub join: Option<Join>,
    pub inputs: Vec<PathBuf>,
    /// One more file, with its name and what is in it.
    pub script: Option<(&'static str, &'static str)>,
    pub to: PathBuf,
    /// Where to keep what is done until all of it is.
    pub keep: Option<PathBuf>,
    pub threads: Option<usize>,
    /// Whether to see what the pieces use, and do as many at once as fit.
    pub measured: bool,
    pub os: Option<String>,
    pub hosts: Vec<String>,
    pub program: Option<Program>,
    pub warm: bool,
    /// Whether a machine may do two pieces at once.
    pub pairs: bool,
    pub retries: u32,
    /// The part of what each machine does that another one does too.
    pub check: f64,
    pub env: Vec<(String, String)>,
    /// Files that are not brought back.
    pub skip: Vec<String>,
    /// Those from which a piece that is cut can go on.
    pub checkpoint: Vec<String>,
    /// Whether to show what the pieces print before they end.
    pub follow: bool,
    /// Pieces that the command does at once, if it stays open and does several.
    pub lanes: usize,
    /// The machine of each item, if all work at once and talk to each other.
    pub team: Vec<Key>,
    /// Whether there will be more items later.
    pub open: bool,
}

/// Reads a list of items: `1..100`, `01..100`, `a,b,c` or `@file`, one a line.
pub fn items(text: &str) -> Result<Items> {
    if let Some(path) = text.strip_prefix('@') {
        let lines = fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
        return Ok(lines.lines().filter(|line| !line.is_empty()).collect());
    }
    if let Some((first, last)) = text.split_once("..")
        && let (Ok(from), Ok(to)) = (first.parse::<i64>(), last.parse::<i64>())
    {
        if from > to {
            return Err(format!("{text} goes backwards").into());
        }
        let padded = first.len() > 1 && first.starts_with('0');
        let width = if padded { first.len().max(last.len()) } else { 0 };
        return Ok((from..=to).map(|number| format!("{number:0width$}")).collect());
    }
    Ok(text.split(',').collect())
}

/// The files to send, with the name each one will have. A folder brings
/// everything under it, and keeps its own name.
fn gather(inputs: &[PathBuf]) -> Result<Vec<(Named, PathBuf)>> {
    names(inputs)?
        .into_iter()
        .map(|(name, path)| Ok((Named { name, blob: blob_of(&path)? }, path)))
        .collect()
}

/// Puts the files where a command would find them in another machine, without
/// copying them if the system allows.
pub fn lay_out(inputs: &[PathBuf], folder: &Path) -> Result<()> {
    for (name, path) in names(inputs)? {
        let target = inside(folder, &name)?;
        if let Some(folder) = target.parent() {
            fs::create_dir_all(folder)?;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(path, target)?;
        #[cfg(not(unix))]
        if fs::hard_link(&path, &target).is_err() {
            fs::copy(path, target)?;
        }
    }
    Ok(())
}

fn names(inputs: &[PathBuf]) -> Result<Vec<(String, PathBuf)>> {
    let mut files = Vec::new();
    for input in inputs {
        let explain = |error| format!("{}: {error}", input.display());
        let whole = fs::canonicalize(input).map_err(explain)?;
        // By the name it was called: a model that was downloaded may be a link to a file
        // that has a hash for a name. `.` has none of its own.
        let name = input.file_name().or_else(|| whole.file_name()).and_then(|name| name.to_str());
        let name = name.ok_or_else(|| format!("{} has no usable name", input.display()))?;
        if whole.is_dir() {
            for (inner, path) in walk(&whole, true)? {
                files.push((format!("{name}/{inner}"), path));
            }
        } else {
            files.push((name.to_owned(), whole));
        }
    }
    let mut names = HashSet::new();
    if let Some((twice, _)) = files.iter().find(|(name, _)| !names.insert(name.clone())) {
        return Err(format!("two inputs are called {twice}").into());
    }
    Ok(files)
}

pub enum News {
    Lines(Vec<Said>),
    Parts(Vec<Part>),
    Saved(Vec<(usize, Left)>),
    Notes(Vec<String>),
    Finished(Vec<Finished>),
    Status { running: usize, machines: usize },
    Broken(crate::Error),
}

/// Asks for news without a pause, because asking is also what keeps the job alive.
pub fn follow(line: &Line, job: u64, news: &Sender<News>) -> Result<()> {
    let (mut seen, mut total) = (0, usize::MAX);
    while seen < total {
        let reply = line.patiently(|| line.ask(&Request::Watch { job, seen }))?;
        let Reply::Progress {
            finished,
            lines,
            parts,
            saved,
            notes,
            running,
            machines,
            total: known,
        } = reply
        else {
            return Err(surprise());
        };
        total = known;
        seen += finished.len();
        news.send(News::Lines(lines))?;
        // Before the pieces that end: some of these are theirs.
        news.send(News::Parts(parts))?;
        if !notes.is_empty() {
            news.send(News::Notes(notes))?;
        }
        if !saved.is_empty() {
            news.send(News::Saved(saved))?;
        }
        news.send(News::Finished(finished))?;
        news.send(News::Status { running, machines })?;
    }
    Ok(())
}

/// Writes only what comes after what was written before.
struct Rest<'a> {
    to: &'a mut dyn Write,
    written: &'a mut u64,
    passed: u64,
}

impl Write for Rest<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let known = (*self.written - self.passed).min(bytes.len() as u64) as usize;
        // Whoever reads this left, or the disk is full. It is not the network that broke,
        // and must not look like it, or it would be tried again.
        self.to.write_all(&bytes[known..]).map_err(|error| Error::other(error.to_string()))?;
        self.passed += bytes.len() as u64;
        *self.written = self.passed.max(*self.written);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.to.flush()
    }
}

/// Writes what is in a file of the pool, which may be large.
pub fn copy(line: &Line, blob: &Blob, to: &mut dyn Write) -> Result<()> {
    let mut written = 0;
    line.patiently(|| {
        // If the network broke in the middle, the beginning is there already.
        let mut rest = Rest { to, written: &mut written, passed: 0 };
        line.get(&[blob], |_, bytes| bytes(&mut rest))
    })
}

/// Puts the results where whoever asked expects them.
struct Desk<'a> {
    line: &'a Line,
    to: PathBuf,
    items: Items,
    record: Option<Record>,
    /// The places of the pieces that were done before.
    before: HashSet<u64>,
    total: Option<Total>,
    names: HashSet<String>,
    taken: usize,
    failed: usize,
    again: u32,
    /// Pieces and seconds of work of each machine.
    hosts: BTreeMap<String, (usize, f64)>,
    /// Pieces that two machines did, those that no other could, and how many
    /// each machine did wrong.
    checked: usize,
    unchecked: usize,
    wrong: BTreeMap<String, usize>,
}

impl Desk<'_> {
    /// Brings the files of several pieces, without a wait between each two.
    fn save(&mut self, batch: &[Finished]) -> Result<()> {
        let (mut blobs, mut targets) = (Vec::new(), Vec::new());
        for finished in batch {
            let Ok(Outcome::Ended { files, .. }) = &finished.result else { continue };
            for file in files {
                // Two pieces that make a file of the same name do not lose either.
                let name = if self.names.insert(file.name.clone()) {
                    file.name.clone()
                } else {
                    let number = finished.span.map_or(finished.index as u64 + 1, |span| span.from);
                    format!("piece-{number}/{}", file.name)
                };
                blobs.push(&file.blob);
                targets.push(inside(&self.to, &name)?);
            }
        }
        for folder in targets.iter().filter_map(|target| target.parent()) {
            fs::create_dir_all(folder)?;
        }
        let (mut far, mut places) = (Vec::new(), Vec::new());
        for (blob, target) in blobs.into_iter().zip(&targets) {
            let part = target.with_added_extension("part");
            match self.record.as_ref().and_then(|record| record.has(blob)) {
                Some(here) => {
                    let _ = fs::remove_file(&part);
                    put(&here, &part)?;
                    fs::rename(&part, target)?;
                    // If it was there already, both names were the same file, and stay.
                    let _ = fs::remove_file(part);
                }
                None => {
                    far.push(blob);
                    places.push((part, target));
                }
            }
        }
        let bring = || {
            self.line.get(&far, |position, bytes| {
                let (part, target) = &places[position];
                receive(part, far[position], |to| bytes(to))?;
                Ok(fs::rename(part, target)?)
            })
        };
        self.line.patiently(bring)
    }

    fn print(&self, printed: &Printed, to: &mut dyn Write) -> Result<()> {
        match printed {
            Printed::Text(text) => to.write_all(text.as_bytes())?,
            Printed::Stored(blob) => self.copy(blob, to)?,
        }
        Ok(to.flush()?)
    }

    fn copy(&self, blob: &Blob, to: &mut dyn Write) -> Result<()> {
        match self.record.as_ref().and_then(|record| record.has(blob)) {
            Some(here) => std::io::copy(&mut File::open(here)?, to).map(drop)?,
            None => copy(self.line, blob, to)?,
        }
        Ok(())
    }

    fn take(&mut self, finished: &Finished) -> Result<()> {
        let item = match finished.span {
            Some(span) => span.to_string(),
            None => self.items.get(finished.index).into(),
        };
        // It may be a whole question.
        let item = match item.char_indices().nth(LONGEST) {
            Some((end, _)) => format!("{}, {}...", finished.index + 1, &item[..end]),
            None => item,
        };
        let name = if item.is_empty() { "it".into() } else { format!("piece {item}") };
        let before = self.before.contains(&finished.place().from);
        self.taken += usize::from(!before);
        self.again += finished.tries.saturating_sub(1);
        if let Some(checked) = &finished.checked {
            let count = if checked.by.is_some() { &mut self.checked } else { &mut self.unchecked };
            *count += 1;
            for host in &checked.wrong {
                *self.wrong.entry(host.clone()).or_default() += 1;
                eprintln!("{name}: {host} gave a result, and two others gave another");
            }
        }
        match &finished.result {
            Ok(Outcome::Ended { code, output, errors, seconds, .. }) => {
                let host = finished.host.clone().unwrap_or_default();
                if !before {
                    let share = self.hosts.entry(host.clone()).or_default();
                    *share = (share.0 + 1, share.1 + seconds);
                    for (host, seconds) in &finished.moved {
                        self.hosts.entry(host.clone()).or_default().1 += seconds;
                    }
                }
                if *code == 0 && self.total.is_some() {
                    let mut bytes = Vec::new();
                    self.print(output, &mut bytes)?;
                    let text = String::from_utf8(bytes)?;
                    let added = self.total.as_mut().map_or(Ok(()), |total| total.add(&text));
                    added.map_err(|error| format!("{name}, on {host}: {error}"))?;
                } else {
                    self.print(output, &mut std::io::stdout().lock())?;
                }
                if !before {
                    self.print(errors, &mut std::io::stderr().lock())?;
                }
                if *code != 0 {
                    self.failed += 1;
                    let tries = finished.tries;
                    eprintln!("{name} failed on {host} with code {code}, after {tries} tries");
                }
            }
            Ok(Outcome::Squeezed { .. }) => return Err(surprise()),
            Ok(Outcome::Unable(reason)) | Err(reason) => {
                self.failed += 1;
                eprintln!("{name} was not done: {reason}");
            }
        }
        Ok(())
    }
}

/// The machines that could do an order now, by its words: those that were asked for, in that
/// order, or first the ones with the most threads.
pub fn able(line: &Line, order: &Order) -> Result<Vec<(Key, Machine)>> {
    let Reply::Machines(listed) = line.ask(&Request::Machines)? else { return Err(surprise()) };
    let place = |host: &String| order.hosts.iter().position(|one| one == host);
    let mut able: Vec<(Key, Machine)> = listed
        .into_iter()
        .filter(|one| one.working.is_some() && !one.paused)
        .filter_map(|one| Some((one.key, one.machine?)))
        .filter(|(_, machine)| {
            (order.hosts.is_empty() || place(&machine.host).is_some())
                && order.os.as_ref().is_none_or(|os| *os == machine.os)
                && order.program.as_ref().is_none_or(|program| has(machine, program))
        })
        .collect();
    able.sort_by_key(|(key, one)| (place(&one.host), std::cmp::Reverse(one.threads), *key));
    Ok(able)
}

/// A machine for each piece of a team.
pub fn team(line: &Line, order: &Order) -> Result<Vec<Key>> {
    let (wanted, able) = (order.items.len(), able(line, order)?);
    let found = able.len();
    if found < wanted {
        return Err(format!("the team is of {wanted}, and {found} machines can do it").into());
    }
    Ok(able.into_iter().take(wanted).map(|(key, _)| key).collect())
}

/// Sends the files of a job and then the job. Returns its number and its items.
pub fn send(line: &Line, order: Order) -> Result<(u64, Items)> {
    let (job, files) = prepare(order)?;
    submit(line, job, &files)
}

/// What an order needs here to become a job.
struct Files {
    /// As many as the first inputs of the job.
    paths: Vec<PathBuf>,
    script: Option<&'static str>,
}

fn prepare(order: Order) -> Result<(Job, Files)> {
    let (mut inputs, paths): (Vec<Named>, _) = gather(&order.inputs)?.into_iter().unzip();
    if let Some((name, text)) = order.script {
        inputs.push(Named { name: name.into(), blob: Blob::of(text.as_bytes()) });
    }
    let files = Files { paths, script: order.script.map(|(_, text)| text) };
    let job = Job {
        command: order.command,
        items: order.items,
        split: order.split,
        done: Vec::new(),
        inputs,
        threads: order.threads,
        measured: order.measured,
        os: order.os,
        hosts: order.hosts,
        program: order.program,
        warm: order.warm,
        pairs: order.pairs,
        retries: order.retries,
        check: order.check,
        env: order.env,
        skip: order.skip,
        checkpoint: order.checkpoint,
        saved: Vec::new(),
        follow: order.follow,
        lanes: order.lanes,
        team: order.team,
        open: order.open,
    };
    Ok((job, files))
}

fn submit(line: &Line, job: Job, files: &Files) -> Result<(u64, Items)> {
    let inputs = job.inputs.iter().map(|file| &file.blob);
    line.put_missing(inputs.zip(files.paths.iter().map(PathBuf::as_path)))?;
    if let (Some(text), Some(file)) = (files.script, job.inputs.last()) {
        line.put_text(&file.blob, text)?;
    }
    let request = Request::Submit(Box::new(job));
    let Reply::Job(number) = line.ask(&request)? else { return Err(surprise()) };
    let Request::Submit(job) = request else { unreachable!("it was made above") };
    Ok((number, job.items))
}

/// Runs a job of one piece and returns what came of it, without printing it.
pub fn ask(line: &Line, order: Order) -> Result<Finished> {
    ask_all(line, order, Duration::MAX)?.pop().ok_or_else(surprise)
}

/// The same for all its pieces, in any order. It is an error if they take longer than this.
pub fn ask_all(line: &Line, order: Order, patience: Duration) -> Result<Vec<Finished>> {
    let (number, _) = send(line, order)?;
    let (sender, news) = channel();
    let start = Instant::now();
    let mut all = Vec::new();
    let heard = thread::scope(|scope| {
        let follower = scope.spawn(move || follow(line, number, &sender));
        loop {
            match news.recv_timeout(patience.saturating_sub(start.elapsed())) {
                Ok(News::Finished(finished)) => all.extend(finished),
                Ok(_) => {}
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    // Who follows it ends with the job.
                    line.ask(&Request::Cancel(number))?;
                    let _ = follower.join();
                    return Err("it took too long".into());
                }
            }
        }
        follower.join().expect("it does not panic")
    });
    heard?;
    line.ask(&Request::Cancel(number))?;
    Ok(all)
}

/// Runs a job to its end. Returns whether every piece went well.
pub fn run(line: Arc<Line>, order: Order) -> Result<bool> {
    let (start, to) = (Instant::now(), order.to.clone());
    let (split, join) = (order.split, order.join);
    // Of a range it is told how many numbers are done, because nobody knows the pieces.
    let total = split.map_or(order.items.len() as u64, |split| split.count());
    let keep = order.keep.clone();
    let (mut job, files) = prepare(order)?;
    let (record, done) = match keep {
        Some(folder) => {
            let (record, done) = Record::open(&folder, &mut job)?;
            (Some(record), done)
        }
        None => (None, Vec::new()),
    };
    let before: HashSet<u64> = done.iter().map(|finished| finished.place().from).collect();
    let known: u64 = done.iter().map(|finished| finished.place().count()).sum();
    if known > 0 {
        eprintln!("{known} of {total} were done before");
    }
    // The place among all the items of each one that is missing.
    let places = 0..if split.is_some() { 0 } else { job.items.len() };
    let places: Vec<usize> = places.filter(|index| !before.contains(&(*index as u64))).collect();
    let missing = places.iter().map(|index| job.items.get(*index)).collect();
    let items = std::mem::replace(&mut job.items, missing);
    if let Some(record) = &record {
        job.saved = record.saved(&job.items);
        let files = job.saved.iter().flat_map(|(_, left)| &left.files);
        let here = files.filter_map(|file| Some((&file.blob, record.has(&file.blob)?)));
        let here: Vec<_> = here.collect();
        line.put_missing(here.iter().map(|(blob, path)| (*blob, path.as_path())))?;
        if !job.saved.is_empty() {
            eprintln!("{} go on from where they were", job.saved.len());
        }
    }

    let (sender, news) = channel();
    sender.send(News::Finished(done))?;
    let number = if known < total {
        let (number, _) = submit(&line, job, &files)?;
        let follower = line.clone();
        thread::spawn(move || {
            if let Err(error) = follow(&follower, number, &sender) {
                // If nobody listens any more, there is nobody to tell.
                let _ = sender.send(News::Broken(error));
            }
        });
        Some(number)
    } else {
        drop(sender);
        None
    };
    let cancel = || number.map_or(Ok(Reply::Ok), |number| line.ask(&Request::Cancel(number)));

    let mut desk = Desk {
        line: &line,
        to,
        items,
        record,
        before,
        total: join.map(Total::new),
        names: HashSet::new(),
        taken: 0,
        failed: 0,
        again: 0,
        hosts: BTreeMap::new(),
        checked: 0,
        unchecked: 0,
        wrong: BTreeMap::new(),
    };
    let terminal = std::io::stderr().is_terminal();
    // What is printed comes in the order of the items, not in that of the machines.
    let first = split.map_or(0, |split| split.from);
    let (mut early, mut next, mut idle) = (BTreeMap::new(), first, false);
    let mut started = false;
    for news in news {
        match news {
            News::Finished(mut finished) => {
                // Those of before are first, and have their place.
                if std::mem::replace(&mut started, true) {
                    for finished in &mut finished {
                        let place = places.get(finished.index);
                        finished.index = place.copied().unwrap_or(finished.index);
                    }
                    if let Some(record) = &mut desk.record {
                        record.note(&line, &desk.items, &finished)?;
                    }
                }
                early
                    .extend(finished.into_iter().map(|finished| (finished.place().from, finished)));
                loop {
                    let mut batch: Vec<Finished> = Vec::new();
                    while batch.len() < BATCH
                        && let Some(finished) = early.remove(&next)
                    {
                        next = finished.place().to;
                        batch.push(finished);
                    }
                    if batch.is_empty() {
                        break;
                    }
                    desk.save(&batch)?;
                    if terminal {
                        eprint!("\r\x1b[K");
                    }
                    batch.iter().try_for_each(|finished| desk.take(finished))?;
                    if split.is_some() && desk.failed > 0 {
                        cancel()?;
                        return Err("a piece of the range failed, so there is no result".into());
                    }
                }
            }
            News::Parts(_) => {}
            News::Notes(notes) => {
                let clean = if terminal { "\r\x1b[K" } else { "" };
                notes.iter().for_each(|note| eprintln!("{clean}{note}"));
            }
            News::Saved(saved) => {
                for (index, left) in saved {
                    let index = places.get(index).copied().unwrap_or(index);
                    if let Some(record) = &mut desk.record {
                        record.save(&line, desk.items.get(index), left)?;
                    }
                }
            }
            News::Lines(lines) => {
                for Said { index, host, line } in lines {
                    let clean = if terminal { "\r\x1b[K" } else { "" };
                    let index = places.get(index).copied().unwrap_or(index);
                    eprintln!("{clean}{host}, piece {}: {line}", index + 1);
                }
            }
            News::Status { machines: 0, .. } if !idle => {
                idle = true;
                eprintln!("no machine is connected: waiting for one");
            }
            News::Status { running, machines } => {
                idle &= machines == 0;
                if terminal {
                    let early: u64 = early.values().map(|finished| finished.place().count()).sum();
                    let done = next - first + early;
                    eprint!(
                        "\r\x1b[K{done} of {total} done, {running} running on {machines} machines"
                    );
                }
            }
            News::Broken(error) => return Err(error),
        }
    }
    cancel()?;
    if let Some(total) = &desk.total {
        print!("{total}");
    }
    if desk.failed == 0
        && let Some(record) = desk.record.take()
    {
        record.end()?;
    }
    if total > 1 {
        summary(&desk, split.map(|_| total - known), start.elapsed().as_secs_f64());
    }
    for (host, count) in &desk.wrong {
        eprintln!("{host} was wrong in {count} of the pieces that another machine did too.");
        eprintln!("What it did alone may be wrong as well: do it again with --on and the others");
    }
    Ok(desk.failed == 0 && desk.wrong.is_empty())
}

fn summary(desk: &Desk, numbers: Option<u64>, seconds: f64) {
    let total = desk.taken;
    if let Some(numbers) = numbers {
        let count = numbers as f64;
        eprintln!("{count:.4e} numbers, {:.3e} a second", count / seconds);
    }
    let work: f64 = desk.hosts.values().map(|(_, seconds)| seconds).sum();
    eprintln!("{total} pieces in {seconds:.1} s, for {work:.1} s of work");
    for (host, (pieces, seconds)) in &desk.hosts {
        eprintln!("  {host}: {pieces} pieces, {seconds:.1} s");
    }
    if desk.checked + desk.unchecked > 0 {
        eprintln!("  {} pieces were done by two machines, to compare", desk.checked);
    }
    if desk.unchecked > 0 {
        eprintln!("  {} more had to be, and there was no other machine", desk.unchecked);
    }
    if desk.again > 0 {
        eprintln!("  {} failures were tried again", desk.again);
    }
    if desk.failed > 0 {
        eprintln!("  {} pieces were not done", desk.failed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::tests::Folder;

    #[test]
    fn reads_every_kind_of_list() {
        let items = |text: &str| {
            let read = items(text)?;
            Ok::<_, crate::Error>(
                (0..read.len()).map(|at| read.get(at).to_owned()).collect::<Vec<_>>(),
            )
        };
        assert_eq!(items("1..3").unwrap(), ["1", "2", "3"]);
        assert_eq!(items("-1..1").unwrap(), ["-1", "0", "1"]);
        assert_eq!(items("08..10").unwrap(), ["08", "09", "10"]);
        assert_eq!(items("001..2").unwrap(), ["001", "002"]);
        assert_eq!(items("a,b c,../x").unwrap(), ["a", "b c", "../x"]);
        assert!(items("3..1").is_err());
        let folder = Folder::new();
        let path = folder.0.join("list");
        fs::write(&path, "one\n\ntwo words\r\n").unwrap();
        assert_eq!(items(&format!("@{}", path.display())).unwrap(), ["one", "two words"]);
    }

    #[test]
    fn what_comes_twice_is_written_once() {
        let (mut to, mut written) = (Vec::new(), 0);
        for parts in [&["ab", "cd"][..], &["a"], &["abc", "def", "g"]] {
            let mut rest = Rest { to: &mut to, written: &mut written, passed: 0 };
            parts.iter().for_each(|part| rest.write_all(part.as_bytes()).unwrap());
        }
        assert_eq!(to, b"abcdefg");
    }

    #[test]
    fn a_folder_keeps_its_name_and_two_inputs_do_not_share_one() {
        let folder = Folder::new();
        fs::create_dir_all(folder.0.join("scene/textures")).unwrap();
        fs::write(folder.0.join("scene/textures/wood.png"), "wood").unwrap();
        fs::write(folder.0.join("scene/main.blend"), "scene").unwrap();
        let scene = folder.0.join("scene");
        let files = gather(std::slice::from_ref(&scene)).unwrap();
        let names: Vec<_> = files.iter().map(|(file, _)| file.name.as_str()).collect();
        assert_eq!(names, ["scene/main.blend", "scene/textures/wood.png"]);
        assert!(gather(&[scene.clone(), scene]).is_err());
    }

    /// As Hugging Face keeps what it downloads.
    #[cfg(unix)]
    #[test]
    fn a_link_to_a_file_is_sent_with_its_own_name() {
        let folder = Folder::new();
        fs::create_dir_all(folder.0.join("snapshot")).unwrap();
        fs::write(folder.0.join("5f70bf18a0"), "a model").unwrap();
        let link = folder.0.join("snapshot/model.gguf");
        std::os::unix::fs::symlink("../5f70bf18a0", &link).unwrap();
        for (input, name) in
            [(link, "model.gguf"), (folder.0.join("snapshot"), "snapshot/model.gguf")]
        {
            let files = gather(&[input]).unwrap();
            assert_eq!(files.len(), 1);
            assert_eq!((&files[0].0.name[..], files[0].0.blob.size), (name, 7));
        }
    }
}
