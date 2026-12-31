//! Sends a job to the pool, and brings back what it makes.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use crate::Result;
use crate::items::Items;
use crate::line::{Line, surprise};
use crate::protocol::{Finished, Job, Outcome, Printed, Program, Reply, Request};
use crate::store::{Blob, Named, blob_of, inside, receive, walk};

/// How many pieces have their files brought together.
const BATCH: usize = 100;

pub struct Order {
    pub command: Vec<String>,
    pub items: Items,
    pub inputs: Vec<PathBuf>,
    /// One more file, with its name and what is in it.
    pub script: Option<(&'static str, &'static str)>,
    pub to: PathBuf,
    pub threads: Option<usize>,
    /// Whether to see what the pieces use, and do as many at once as fit.
    pub measured: bool,
    pub os: Option<String>,
    pub program: Option<Program>,
    pub warm: bool,
    /// Whether a machine may do two pieces at once.
    pub pairs: bool,
    pub retries: u32,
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
        let name = whole.file_name().and_then(|name| name.to_str());
        let name = name.ok_or_else(|| format!("{} has no usable name", input.display()))?;
        if whole.is_dir() {
            for (inner, path) in walk(&whole)? {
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

enum News {
    Finished(Vec<Finished>),
    Status { running: usize, machines: usize },
    Broken(crate::Error),
}

/// Asks for news without a pause, because asking is also what keeps the job alive.
fn follow(line: &Line, job: u64, total: usize, news: &Sender<News>) -> Result<()> {
    let (mut seen, mut last) = (0, Instant::now());
    while seen < total {
        match line.ask(&Request::Watch { job, seen }) {
            Ok(Reply::Progress { finished, running, machines }) => {
                last = Instant::now();
                seen += finished.len();
                news.send(News::Finished(finished))?;
                news.send(News::Status { running, machines })?;
            }
            Ok(_) => return Err(surprise()),
            Err(error) if last.elapsed() > crate::board::GONE => return Err(error),
            Err(_) => thread::sleep(Duration::from_millis(500)),
        }
    }
    Ok(())
}

/// Puts the results where whoever asked expects them.
struct Desk<'a> {
    line: &'a Line,
    to: PathBuf,
    items: Items,
    names: HashSet<String>,
    failed: usize,
    again: u32,
    /// Pieces and seconds of work of each machine.
    hosts: BTreeMap<String, (usize, f64)>,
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
                    format!("piece-{}/{}", finished.index + 1, file.name)
                };
                blobs.push(&file.blob);
                targets.push(inside(&self.to, &name)?);
            }
        }
        self.line.get(&blobs, |position, bytes| {
            let target = &targets[position];
            if let Some(folder) = target.parent() {
                fs::create_dir_all(folder)?;
            }
            let part = target.with_added_extension("part");
            receive(&part, blobs[position], |to| bytes(to))?;
            Ok(fs::rename(part, target)?)
        })
    }

    fn print(&self, printed: &Printed, to: &mut dyn Write) -> Result<()> {
        match printed {
            Printed::Text(text) => to.write_all(text.as_bytes())?,
            Printed::Stored(blob) => self.line.get(&[blob], |_, bytes| bytes(to))?,
        }
        Ok(to.flush()?)
    }

    fn take(&mut self, finished: &Finished) -> Result<()> {
        let item = self.items.get(finished.index);
        let name = if item.is_empty() { "it".into() } else { format!("piece {item}") };
        self.again += finished.tries.saturating_sub(1);
        match &finished.result {
            Ok(Outcome::Ended { code, output, errors, seconds, .. }) => {
                let host = finished.host.clone().unwrap_or_default();
                let share = self.hosts.entry(host.clone()).or_default();
                *share = (share.0 + 1, share.1 + seconds);
                self.print(output, &mut std::io::stdout().lock())?;
                self.print(errors, &mut std::io::stderr().lock())?;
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

/// Sends the files of a job and then the job. Returns its number and its items.
fn send(line: &Line, order: Order) -> Result<(u64, Items)> {
    let inputs = gather(&order.inputs)?;
    line.put_missing(inputs.iter().map(|(file, path)| (&file.blob, path.as_path())))?;
    let mut inputs: Vec<Named> = inputs.into_iter().map(|(file, _)| file).collect();
    if let Some((name, text)) = order.script {
        let blob = Blob::of(text.as_bytes());
        line.put_text(&blob, text)?;
        inputs.push(Named { name: name.into(), blob });
    }
    let job = Job {
        command: order.command,
        items: order.items,
        inputs,
        threads: order.threads,
        measured: order.measured,
        os: order.os,
        program: order.program,
        warm: order.warm,
        pairs: order.pairs,
        retries: order.retries,
    };
    let request = Request::Submit(job);
    let Reply::Job(number) = line.ask(&request)? else { return Err(surprise()) };
    let Request::Submit(Job { items, .. }) = request else { unreachable!("it was made above") };
    Ok((number, items))
}

/// Runs a job of one piece and returns what came of it, without printing it.
pub fn ask(line: &Line, order: Order) -> Result<Finished> {
    let (number, _) = send(line, order)?;
    let (sender, news) = channel();
    follow(line, number, 1, &sender)?;
    line.ask(&Request::Cancel(number))?;
    drop(sender);
    let finished = news.into_iter().find_map(|news| match news {
        News::Finished(finished) => finished.into_iter().next(),
        _ => None,
    });
    finished.ok_or_else(surprise)
}

/// Runs a job to its end. Returns whether every piece went well.
pub fn run(line: Arc<Line>, order: Order) -> Result<bool> {
    let (start, to) = (Instant::now(), order.to.clone());
    let total = order.items.len();
    let (number, items) = send(&line, order)?;

    let (sender, news) = channel();
    let follower = line.clone();
    thread::spawn(move || {
        if let Err(error) = follow(&follower, number, total, &sender) {
            // If nobody listens any more, there is nobody to tell.
            let _ = sender.send(News::Broken(error));
        }
    });

    let mut desk = Desk {
        line: &line,
        to,
        items,
        names: HashSet::new(),
        failed: 0,
        again: 0,
        hosts: BTreeMap::new(),
    };
    let terminal = std::io::stderr().is_terminal();
    // What is printed comes in the order of the items, not in that of the machines.
    let (mut early, mut shown, mut idle) = (BTreeMap::new(), 0, false);
    for news in news {
        match news {
            News::Finished(finished) => {
                early.extend(finished.into_iter().map(|finished| (finished.index, finished)));
                loop {
                    let ready = (shown..shown + BATCH).map_while(|index| early.remove(&index));
                    let batch: Vec<Finished> = ready.collect();
                    if batch.is_empty() {
                        break;
                    }
                    desk.save(&batch)?;
                    if terminal {
                        eprint!("\r\x1b[K");
                    }
                    batch.iter().try_for_each(|finished| desk.take(finished))?;
                    shown += batch.len();
                }
            }
            News::Status { machines: 0, .. } if !idle => {
                idle = true;
                eprintln!("no machine is connected: waiting for one");
            }
            News::Status { running, machines } => {
                idle &= machines == 0;
                if terminal && shown < total {
                    let done = shown + early.len();
                    eprint!(
                        "\r\x1b[K{done} of {total} done, {running} running on {machines} machines"
                    );
                }
            }
            News::Broken(error) => return Err(error),
        }
    }
    line.ask(&Request::Cancel(number))?;
    if total > 1 {
        summary(&desk, total, start.elapsed().as_secs_f64());
    }
    Ok(desk.failed == 0)
}

fn summary(desk: &Desk, total: usize, seconds: f64) {
    let work: f64 = desk.hosts.values().map(|(_, seconds)| seconds).sum();
    eprintln!("{total} pieces in {seconds:.1} s, for {work:.1} s of work");
    for (host, (pieces, seconds)) in &desk.hosts {
        eprintln!("  {host}: {pieces} pieces, {seconds:.1} s");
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
}
