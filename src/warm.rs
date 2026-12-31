//! Commands that stay open from one piece to the next, because they take long
//! to start: a program that loads a scene, or a model.
//!
//! The program says `@sobras ready` in a line. Then each line it reads is a
//! piece, `{"item": "7", "folder": "/where/to/leave/files"}`, and it answers
//! `@sobras 0`, or another code if the piece failed. Before that, `@sobras print 42`
//! prints a line for whoever asked. What else it prints is kept only if something
//! goes wrong. If the job says that its pieces overlap, a piece may come before the
//! last one was answered, and the answers go in the order of the pieces.
//! In place of being ready, `@sobras unable why` leaves the pieces for other machines.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::agent::Scratch;
use crate::need::{Gauge, Need, Spent};
use crate::process::{self, Group};

const MARK: &str = "@sobras ";
const PRINT: &str = "print ";
const UNABLE: &str = "unable ";

#[derive(Serialize)]
struct Task<'a> {
    item: &'a str,
    folder: &'a Path,
}

pub struct Warm {
    pub job: u64,
    pub threads: usize,
    /// Where its errors are.
    pub errors: PathBuf,
    group: Group,
    /// Where it is told, and how many pieces it was told.
    to: Mutex<(ChildStdin, u64)>,
    answers: Mutex<Answers>,
    /// Rings when the answer of the next piece can be read.
    bell: Condvar,
    _scratch: Scratch,
}

/// What it says, which only one piece reads at a time.
struct Answers {
    from: BufReader<ChildStdout>,
    ended: Receiver<io::Result<(i32, Spent)>>,
    /// Pieces it did. The first one takes longer.
    count: u32,
    /// Pieces that were answered, well or not.
    answered: u64,
    /// The processor it had spent when it was last looked at, the seconds it
    /// worked since then, and how many are enough to look again.
    cpu: f64,
    busy: f64,
    enough: f64,
    /// When it did its last piece.
    used: Instant,
    /// What the last piece printed for whoever asked.
    said: Vec<u8>,
}

/// How a piece went.
#[derive(Debug)]
pub struct Told {
    /// The code of the piece, or the one that the program ended with.
    pub code: Result<i32, i32>,
    pub said: Vec<u8>,
    pub seconds: f64,
    /// What it was seen to use, if it was time to look.
    pub need: Option<Need>,
    /// Whether the program had done others before.
    pub known: bool,
}

impl Told {
    /// What there is to say of a piece whose program ended before it was told.
    pub fn ended(code: i32) -> Self {
        Self { code: Err(code), said: Vec::new(), seconds: 0.0, need: None, known: false }
    }
}

impl Warm {
    pub fn start(
        job: u64,
        command: Vec<String>,
        folder: PathBuf,
        env: Vec<(String, String)>,
        threads: usize,
        scratch: Scratch,
    ) -> io::Result<Self> {
        let errors = scratch.0.join("errors");
        let file = File::create(&errors)?;
        let ((sender, started), (last, ended)) = (channel(), channel());
        // Linux ends a command when the thread that started it ends, so this
        // one stays for as long as the command does.
        thread::spawn(move || {
            let pipes = [Stdio::piped(), Stdio::piped(), file.into()];
            match process::start(&command, &folder, &env, threads, pipes) {
                Ok(mut running) => {
                    let _ = sender.send(Ok((running.group(), running.pipes())));
                    let _ = last.send(running.wait());
                }
                Err(error) => drop(sender.send(Err(error))),
            }
        });
        let (group, (to, from)) = started.recv().map_err(io::Error::other)??;
        let answers = Answers {
            from: BufReader::new(from),
            ended,
            count: 0,
            answered: 0,
            cpu: 0.0,
            busy: 0.0,
            enough: Gauge::ENOUGH,
            used: Instant::now(),
            said: Vec::new(),
        };
        Ok(Self {
            job,
            threads,
            errors,
            group,
            to: Mutex::new((to, 0)),
            answers: Mutex::new(answers),
            bell: Condvar::new(),
            _scratch: scratch,
        })
    }

    pub fn group(&self) -> Group {
        self.group.clone()
    }

    fn answers(&self) -> MutexGuard<'_, Answers> {
        self.answers.lock().expect("what it says is never left broken")
    }

    /// How long since its last piece. If it has one, this waits for it.
    pub fn idle(&self) -> Duration {
        self.answers().used.elapsed()
    }

    /// Waits until it can take pieces. Returns the processor it has spent, or the code
    /// it ended with.
    pub fn ready(&self, chatter: &mut File) -> io::Result<Result<f64, i32>> {
        let mut answers = self.answers();
        let ready = answers.listen(&self.group, chatter)?;
        if let Some(reason) = ready.as_ref().ok().and_then(|answer| answer.strip_prefix(UNABLE)) {
            return Err(io::Error::other(reason.to_owned()));
        }
        // What it took to start is not of any piece.
        answers.cpu = self.group.spent().cpu;
        answers.used = Instant::now();
        Ok(ready.map(|_| answers.cpu))
    }

    /// Tells it a piece at once, and waits for its answer, after those of the pieces
    /// before it.
    pub fn work(&self, item: &str, folder: &Path, chatter: &mut File) -> io::Result<Told> {
        let mut line = serde_json::to_vec(&Task { item, folder })?;
        line.push(b'\n');
        let told = Instant::now();
        let place = {
            let mut to = self.to.lock().expect("what it is told is never left broken");
            // If it is not there to read it, it will not be there to answer either.
            let _ = to.0.write_all(&line);
            to.1 += 1;
            to.1 - 1
        };
        let answers = self.answers();
        let wait = self.bell.wait_while(answers, |answers| answers.answered < place);
        let mut answers = wait.expect("what it says is never left broken");
        answers.said.clear();
        // Until the last one was answered, it was not only for this one.
        let start = told.max(answers.used);
        let answer = answers.listen(&self.group, chatter);
        let (busy, seconds) = (start.elapsed().as_secs_f64(), told.elapsed().as_secs_f64());
        answers.used = Instant::now();
        answers.answered += 1;
        self.bell.notify_all();
        // What it does not know how to say is a failure.
        let code = answer?.map(|answer| answer.parse().unwrap_or(1));
        let known = answers.count > 0;
        let need = if code.is_ok() { answers.count(&self.group, busy) } else { None };
        Ok(Told { code, said: std::mem::take(&mut answers.said), seconds, need, known })
    }
}

impl Answers {
    /// Counts a piece that took these seconds. Returns what they need, less and
    /// less often: to look costs as much as a short piece.
    fn count(&mut self, group: &Group, seconds: f64) -> Option<Need> {
        self.count += 1;
        self.busy += seconds;
        if self.busy < self.enough {
            return None;
        }
        let spent = group.spent();
        let need = Spent { cpu: spent.cpu - self.cpu, ..spent }.over(self.busy);
        (self.cpu, self.busy, self.enough) = (spent.cpu, 0.0, self.enough * 2.0);
        Some(need)
    }

    fn listen(&mut self, group: &Group, chatter: &mut File) -> io::Result<Result<String, i32>> {
        let mut line = Vec::new();
        loop {
            line.clear();
            if self.from.read_until(b'\n', &mut line)? == 0 {
                group.end();
                // Another piece may have been told already.
                let (code, _) = match self.ended.recv() {
                    Ok(ended) => ended?,
                    Err(_) => return Ok(Err(1)),
                };
                // It should have stayed, so there is no good way to end.
                return Ok(Err(if code == 0 { 1 } else { code }));
            }
            if let Some(answer) = line.strip_prefix(MARK.as_bytes()) {
                if let Some(said) = answer.strip_prefix(PRINT.as_bytes()) {
                    self.said.extend(said);
                    continue;
                }
                return Ok(Ok(String::from_utf8_lossy(answer).trim().to_owned()));
            }
            chatter.write_all(&line)?;
        }
    }
}

impl Drop for Warm {
    fn drop(&mut self) {
        // Its files can only be removed once it has ended.
        let answers = self.answers.get_mut().expect("what it says is never left broken");
        if answers.ended.try_recv().is_err() {
            self.group.end();
            let _ = answers.ended.recv();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::tests::Folder;

    /// Not a test, but the program that the others start: this same file, on any system.
    #[test]
    #[ignore = "a program for the other tests"]
    fn program() {
        println!("loading\n@sobras ready");
        for line in io::stdin().lines() {
            let task: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
            let item = task["item"].as_str().unwrap();
            if item == "crash" {
                std::process::exit(7);
            }
            let made = Path::new(task["folder"].as_str().unwrap()).join("made");
            std::fs::write(made, item).unwrap();
            println!("@sobras print for {item}");
            println!("did {item}\n@sobras {}", if item == "bad" { 4 } else { 0 });
        }
    }

    fn open(folder: &Folder) -> (Warm, File) {
        let program = std::env::current_exe().unwrap().to_str().unwrap().to_owned();
        let words = ["--ignored", "--exact", "--nocapture", "warm::tests::program"];
        let command = [program].into_iter().chain(words.map(Into::into)).collect();
        let scratch = Scratch(folder.0.join("scratch"));
        std::fs::create_dir_all(&scratch.0).unwrap();
        let warm = Warm::start(1, command, folder.0.clone(), Vec::new(), 1, scratch).unwrap();
        (warm, File::create(folder.0.join("chatter")).unwrap())
    }

    #[test]
    fn does_many_pieces_and_says_how_each_went() {
        let folder = Folder::new();
        let (warm, mut chatter) = open(&folder);
        assert!(warm.ready(&mut chatter).unwrap().is_ok());
        for (item, code) in [("1", 0), ("bad", 4), ("ñ \"2\"", 0)] {
            let told = warm.work(item, &folder.0, &mut chatter).unwrap();
            assert_eq!(told.code, Ok(code));
            assert_eq!(std::fs::read_to_string(folder.0.join("made")).unwrap(), item);
            assert_eq!(told.said, format!("for {item}\n").as_bytes());
        }
        let chatter = std::fs::read_to_string(folder.0.join("chatter")).unwrap();
        assert!(chatter.contains("loading") && chatter.contains("did bad"), "{chatter}");
        assert!(!chatter.contains(MARK));
        drop(warm);
        assert!(!folder.0.join("scratch").exists());
    }

    #[test]
    fn says_so_when_it_ends_in_the_middle() {
        let folder = Folder::new();
        let (warm, mut chatter) = open(&folder);
        assert!(warm.ready(&mut chatter).unwrap().is_ok());
        let told = warm.work("crash", &folder.0, &mut chatter).unwrap();
        assert_eq!(told.code, Err(7));
    }

    #[test]
    fn pieces_that_overlap_get_each_their_own_answer() {
        let folder = Folder::new();
        let (warm, mut chatter) = open(&folder);
        assert!(warm.ready(&mut chatter).unwrap().is_ok());
        thread::scope(|scope| {
            for piece in 0..8 {
                let (warm, folder) = (&warm, folder.0.join(piece.to_string()));
                let mut chatter = chatter.try_clone().unwrap();
                std::fs::create_dir(&folder).unwrap();
                scope.spawn(move || {
                    for turn in 0..20 {
                        let item = format!("{piece}-{turn}");
                        let told = warm.work(&item, &folder, &mut chatter).unwrap();
                        assert_eq!(told.said, format!("for {item}\n").as_bytes());
                    }
                });
            }
        });
        // When it ends, it ends for all of them.
        let codes: Vec<_> = thread::scope(|scope| {
            let crash = |_| {
                let mut chatter = chatter.try_clone().unwrap();
                let (warm, folder) = (&warm, &folder.0);
                scope.spawn(move || warm.work("crash", folder, &mut chatter).unwrap().code)
            };
            let all: Vec<_> = (0..3).map(crash).collect();
            all.into_iter().map(|one| one.join().unwrap()).collect()
        });
        assert!(codes.contains(&Err(7)) && codes.iter().all(Result::is_err), "{codes:?}");
    }
}
