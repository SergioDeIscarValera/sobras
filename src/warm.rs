//! Commands that stay open from one piece to the next, because they take long
//! to start: a program that loads a scene, or a model.
//!
//! The program says `@sobras ready` in a line. Then each line it reads is a
//! piece, `{"item": "7", "folder": "/where/to/leave/files"}`, and it answers
//! `@sobras 0`, or another code if the piece failed. Before that, `@sobras print 42`
//! prints a line for whoever asked. What else it prints is kept only if something
//! goes wrong. In place of being ready, `@sobras unable why` leaves the pieces for
//! other machines.
//!
//! One that is kept for a job that is open may have others like it beside. It says what
//! it took and what it thought that it would, as `@sobras ready 3000 2800`. The next ones
//! are told in `SOBRAS_BESIDE`, as a `Beside`. If it does not fit, `@sobras crowded` before
//! being ready closes the one that is idle since longer, and it reads a `Beside` again.
//!
//! A program that does several pieces at once is told each as soon as there is one,
//! with a number: `{"id": 3, "item": "7", "folder": "/where/to/leave/files"}`. It
//! answers in any order, with `@sobras {"id": 3, "code": 0, "print": "42\n"}`. If some
//! are larger than others it says so, as `"size": 17`, to know how fast each machine is.
//! Before that, `@sobras {"id": 3, "part": "4"}` gives something to whoever asked. It may
//! be lost on the way, so the last answer has it all again. One that is kept for a job
//! that is open also reads `{"leave": 3}`, when nobody waits for that piece any more.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::agent::Scratch;
use crate::need::{Gauge, Need, Spent};
use crate::process::{self, Group};

const MARK: &str = "@sobras ";
const PRINT: &str = "print ";
const UNABLE: &str = "unable ";
const CROWDED: &str = "crowded";
/// The variable with what is known of those beside.
pub const BESIDE: &str = "SOBRAS_BESIDE";

/// What a command that stays open is told of the others like it in the machine.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Beside {
    /// Whether one was closed to make room.
    pub closed: bool,
    /// What this one took the last time.
    pub took: Option<u64>,
    /// Whether another one is still open, and at work or about to be closed.
    #[serde(default)]
    pub busy: bool,
    pub others: Vec<Other>,
}

/// One that is open, or was.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Other {
    pub took: u64,
    pub thought: u64,
    pub open: bool,
}

#[derive(Serialize)]
struct Task<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    item: &'a str,
    folder: &'a Path,
}

/// What a program that does several says of one.
#[derive(Deserialize)]
struct Answer {
    id: u64,
    /// Something that it gives before it ends.
    part: Option<String>,
    #[serde(default)]
    code: i32,
    #[serde(default)]
    print: String,
    #[serde(default = "one")]
    size: f64,
}

fn one() -> f64 {
    1.0
}

pub struct Warm {
    pub job: u64,
    pub threads: usize,
    /// Whether to keep it until its job is over.
    pub stays: bool,
    /// Where its errors are.
    pub errors: PathBuf,
    group: Group,
    to: Mutex<ChildStdin>,
    /// Only one piece reads, and what is for others it leaves in `state`.
    from: Mutex<BufReader<ChildStdout>>,
    ended: Mutex<Receiver<io::Result<(i32, Spent)>>>,
    state: Mutex<State>,
    /// Rings when there is an answer, or nobody reads.
    bell: Condvar,
    /// Whether it ended, with nobody to see it.
    gone: Arc<AtomicBool>,
    /// What it needs until it ends: what joins it with its team.
    needs: Option<Box<dyn Send + Sync>>,
    _scratch: Scratch,
}

/// What to do with what a piece gives before it ends.
pub type Give = Box<dyn Fn(String) + Send>;

struct State {
    /// Whether somebody reads what it says.
    reading: bool,
    /// Answers that their piece has not taken yet.
    answers: HashMap<u64, (i32, Vec<u8>, f64)>,
    gives: HashMap<u64, Give>,
    /// The code it ended with.
    ended: Option<i32>,
    /// Pieces it did. The first one takes longer.
    count: u32,
    /// The processor it had spent when it was last looked at, the seconds it
    /// worked since then, and how many are enough to look again.
    cpu: f64,
    busy: f64,
    enough: f64,
    /// When it did its last piece.
    used: Instant,
    /// What it said that it took, and that it thought that it would.
    size: Option<(u64, u64)>,
}

/// Something that it said.
enum Says {
    Line(String),
    Print(Vec<u8>),
    /// It ended, with this code.
    End(i32),
}

/// How a piece went.
#[derive(Debug)]
pub struct Told {
    /// The code of the piece, or the one that the program ended with.
    pub code: Result<i32, i32>,
    pub said: Vec<u8>,
    pub seconds: f64,
    pub size: f64,
    /// What it was seen to use, if it was time to look.
    pub need: Option<Need>,
    /// Whether the program had done others before.
    pub known: bool,
}

impl Told {
    /// What there is to say of a piece whose program ended before it was told.
    pub fn ended(code: i32) -> Self {
        Self {
            code: Err(code),
            said: Vec::new(),
            seconds: 0.0,
            size: 1.0,
            need: None,
            known: false,
        }
    }
}

impl Warm {
    pub fn start(
        job: u64,
        command: Vec<String>,
        folder: PathBuf,
        env: Vec<(String, String)>,
        threads: usize,
        stays: bool,
        scratch: Scratch,
    ) -> io::Result<Self> {
        let errors = scratch.0.join("errors");
        let file = File::create(&errors)?;
        let ((sender, started), (last, ended)) = (channel(), channel());
        let gone = Arc::new(AtomicBool::new(false));
        let went = gone.clone();
        // Linux ends a command when the thread that started it ends, so this
        // one stays for as long as the command does.
        thread::spawn(move || {
            let pipes = [Stdio::piped(), Stdio::piped(), file.into()];
            match process::start(&command, &folder, &env, threads, pipes) {
                Ok(mut running) => {
                    let _ = sender.send(Ok((running.group(), running.pipes())));
                    let (group, ended) = (running.group(), running.wait());
                    // Another one may be about to take its place.
                    group.clear();
                    went.store(true, Ordering::Relaxed);
                    let _ = last.send(ended);
                }
                Err(error) => drop(sender.send(Err(error))),
            }
        });
        let (group, (to, from)) = started.recv().map_err(io::Error::other)??;
        let state = State {
            reading: false,
            answers: HashMap::new(),
            gives: HashMap::new(),
            ended: None,
            count: 0,
            cpu: 0.0,
            busy: 0.0,
            enough: Gauge::ENOUGH,
            used: Instant::now(),
            size: None,
        };
        Ok(Self {
            job,
            threads,
            stays,
            errors,
            group,
            to: Mutex::new(to),
            from: Mutex::new(BufReader::new(from)),
            ended: Mutex::new(ended),
            state: Mutex::new(state),
            bell: Condvar::new(),
            gone,
            needs: None,
            _scratch: scratch,
        })
    }

    /// Keeps something for as long as the command is open.
    pub fn keep(&mut self, needs: impl Send + Sync + 'static) {
        self.needs = Some(Box::new(needs));
    }

    pub fn group(&self) -> Group {
        self.group.clone()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("what is known of it is never left broken")
    }

    pub fn is_gone(&self) -> bool {
        self.gone.load(Ordering::Relaxed)
    }

    /// How long since its last piece.
    pub fn idle(&self) -> Duration {
        self.state().used.elapsed()
    }

    /// What it said that it took, and that it thought that it would.
    pub fn size(&self) -> Option<(u64, u64)> {
        self.state().size
    }

    /// Waits until it can take pieces. Returns the processor it has spent, or the code
    /// it ended with. To `make_room` for it closes another one.
    pub fn ready(
        &self,
        chatter: &mut File,
        make_room: impl Fn() -> Beside,
    ) -> io::Result<Result<f64, i32>> {
        let ready = loop {
            match self.listen(chatter)? {
                Says::Line(line) if line == CROWDED => {
                    self.say(format!("{}\n", serde_json::to_string(&make_room())?).as_bytes());
                }
                Says::Line(line) => {
                    if let Some(reason) = line.strip_prefix(UNABLE) {
                        return Err(io::Error::other(reason.to_owned()));
                    }
                    let mut words = line.split(' ').skip(1).map_while(|word| word.parse().ok());
                    self.state().size = words.next().zip(words.next());
                    break Ok(self.group.spent().cpu);
                }
                Says::Print(_) => {}
                Says::End(code) => break Err(code),
            }
        };
        // What it took to start is not of any piece.
        let mut state = self.state();
        (state.cpu, state.used) = (*ready.as_ref().unwrap_or(&0.0), Instant::now());
        Ok(ready)
    }

    /// Tells it a piece, and waits for its answer. If it is one of several at once it is
    /// told its number, and may `give` something before it ends.
    pub fn work(
        &self,
        id: u64,
        item: &str,
        folder: &Path,
        give: Option<Give>,
        chatter: &mut File,
    ) -> io::Result<Told> {
        let several = give.is_some();
        give.and_then(|give| self.state().gives.insert(id, give));
        let mut line = serde_json::to_vec(&Task { id: several.then_some(id), item, folder })?;
        line.push(b'\n');
        let start = Instant::now();
        self.say(&line);
        let ended = self.wait(id, several, chatter);
        let seconds = start.elapsed().as_secs_f64();
        let mut state = self.state();
        state.gives.remove(&id);
        let (code, said, size) = ended?;
        let known = state.count > 0;
        // Of those that went at the same time, the time counts once.
        let busy = start.max(state.used).elapsed().as_secs_f64();
        state.used = Instant::now();
        let need = if code.is_ok() { state.count(&self.group, busy) } else { None };
        Ok(Told { code, said, seconds, size, need, known })
    }

    /// Tells it that nobody waits for a piece. It still has to answer it, but may do so
    /// at once.
    pub fn leave(&self, id: u64) {
        if self.state().gives.contains_key(&id) {
            self.say(format!("{{\"leave\":{id}}}\n").as_bytes());
        }
    }

    /// If it is not there to read it, it will not be there to answer either.
    fn say(&self, line: &[u8]) {
        let _ = self.to.lock().expect("a pipe is never left broken").write_all(line);
    }

    /// Reads until there is an answer for a piece, unless another one is reading.
    fn wait(
        &self,
        id: u64,
        several: bool,
        chatter: &mut File,
    ) -> io::Result<(Result<i32, i32>, Vec<u8>, f64)> {
        let mut said = Vec::new();
        let mut state = self.state();
        loop {
            if let Some((code, said, size)) = state.answers.remove(&id) {
                return Ok((Ok(code), said, size));
            }
            if let Some(code) = state.ended {
                return Ok((Err(code), said, 1.0));
            }
            if state.reading {
                state = self.bell.wait(state).expect("what is known of it is never left broken");
                continue;
            }
            state.reading = true;
            drop(state);
            let says = self.listen_for_all(chatter);
            state = self.state();
            state.reading = false;
            self.bell.notify_all();
            match says? {
                Says::Print(print) => said.extend(print),
                // What it does not know how to say is a failure.
                Says::Line(line) if !several => {
                    return Ok((Ok(line.parse().unwrap_or(1)), said, 1.0));
                }
                Says::Line(line) => {
                    let Answer { id, code, print, size, .. } = serde_json::from_str(&line)?;
                    state.answers.insert(id, (code, print.into_bytes(), size));
                }
                Says::End(code) => state.ended = Some(code),
            }
        }
    }

    /// Reads until something ends. What pieces give before is given at once, without a
    /// word to those that wait: there may be a thousand a second.
    fn listen_for_all(&self, chatter: &mut File) -> io::Result<Says> {
        loop {
            let says = self.listen(chatter)?;
            if let Says::Line(line) = &says
                && let Ok(Answer { id, part: Some(part), .. }) = serde_json::from_str(line)
            {
                if let Some(give) = self.state().gives.get(&id) {
                    give(part);
                }
                continue;
            }
            return Ok(says);
        }
    }

    fn listen(&self, chatter: &mut File) -> io::Result<Says> {
        let mut from = self.from.lock().expect("a pipe is never left broken");
        let mut line = Vec::new();
        loop {
            line.clear();
            if from.read_until(b'\n', &mut line)? == 0 {
                self.group.end();
                let ended = self.ended.lock().expect("a pipe is never left broken");
                let (code, _) = ended.recv().map_err(io::Error::other)??;
                // It should have stayed, so there is no good way to end.
                return Ok(Says::End(if code == 0 { 1 } else { code }));
            }
            let Some(says) = line.strip_prefix(MARK.as_bytes()) else {
                chatter.write_all(&line)?;
                continue;
            };
            return Ok(match says.strip_prefix(PRINT.as_bytes()) {
                Some(print) => Says::Print(print.into()),
                None => Says::Line(String::from_utf8_lossy(says).trim().to_owned()),
            });
        }
    }
}

impl State {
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
}

impl Drop for Warm {
    fn drop(&mut self) {
        // Its files can only be removed once it has ended.
        let ended = self.ended.get_mut().expect("a pipe is never left broken");
        if ended.try_recv().is_err() {
            self.group.end();
            let _ = ended.recv();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::identity::tests::Folder;

    /// Not a test, but the program that the others start: this same file, on any system.
    #[test]
    #[ignore = "a program for the other tests"]
    fn program() {
        println!("loading\n@sobras ready");
        let mut late = Vec::new();
        for line in io::stdin().lines() {
            let task: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
            let item = task["item"].as_str().unwrap();
            if item == "crash" {
                std::process::exit(7);
            }
            let made = Path::new(task["folder"].as_str().unwrap()).join("made");
            std::fs::write(made, item).unwrap();
            if let Some(id) = task["id"].as_u64() {
                for some in ["some", "more"] {
                    let part = serde_json::json!({ "id": id, "part": format!("{some} of {item}") });
                    println!("@sobras {part}");
                }
                // Several at once: the first of each two is answered last.
                let print = format!("for {item}\n");
                late.push(serde_json::json!({ "id": id, "code": 0, "print": print }));
                if late.len() == 2 {
                    late.drain(..).rev().for_each(|answer| println!("chatter\n@sobras {answer}"));
                }
                continue;
            }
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
        let warm =
            Warm::start(1, command, folder.0.clone(), Vec::new(), 1, false, scratch).unwrap();
        (warm, File::create(folder.0.join("chatter")).unwrap())
    }

    #[test]
    fn does_many_pieces_and_says_how_each_went() {
        let folder = Folder::new();
        let (warm, mut chatter) = open(&folder);
        assert!(warm.ready(&mut chatter, Beside::default).unwrap().is_ok());
        for (item, code) in [("1", 0), ("bad", 4), ("ñ \"2\"", 0)] {
            let told = warm.work(0, item, &folder.0, None, &mut chatter).unwrap();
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
        assert!(warm.ready(&mut chatter, Beside::default).unwrap().is_ok());
        let told = warm.work(0, "crash", &folder.0, None, &mut chatter).unwrap();
        assert_eq!(told.code, Err(7));
    }

    #[test]
    fn several_at_once_get_each_their_own_answer() {
        let folder = Folder::new();
        let (warm, mut chatter) = open(&folder);
        assert!(warm.ready(&mut chatter, Beside::default).unwrap().is_ok());
        let next = AtomicU64::new(0);
        let tell = |items: &[String]| {
            thread::scope(|scope| {
                let tell = |item: &String| {
                    let (warm, folder, item) = (&warm, &folder.0, item.clone());
                    let id = next.fetch_add(1, Ordering::Relaxed);
                    let mut chatter = chatter.try_clone().unwrap();
                    scope.spawn(move || {
                        let (sender, given) = channel();
                        let give = Box::new(move |part| sender.send(part).unwrap());
                        let told = warm.work(id, &item, folder, Some(give), &mut chatter).unwrap();
                        (told, given.into_iter().collect::<Vec<_>>())
                    })
                };
                let all: Vec<_> = items.iter().map(tell).collect();
                all.into_iter().map(|one| one.join().unwrap()).collect::<Vec<_>>()
            })
        };
        for turn in 0..20 {
            let items: Vec<_> = (0..8).map(|item| format!("{turn}-{item}")).collect();
            for ((told, given), item) in tell(&items).iter().zip(&items) {
                assert_eq!(told.code, Ok(0));
                assert_eq!(*given, [format!("some of {item}"), format!("more of {item}")]);
                assert_eq!(told.said, format!("for {item}\n").as_bytes());
            }
        }
        // When it ends, it ends for all of them.
        let told = tell(&["alone".into(), "crash".into()]);
        assert!(told.iter().all(|(told, _)| told.code == Err(7)), "{told:?}");
    }
}
