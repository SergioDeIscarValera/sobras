//! Commands that stay open from one piece to the next, because they take long
//! to start: a program that loads a scene, or a model.
//!
//! The program says `@sobras ready` in a line. Then each line it reads is a
//! piece, `{"item": "7", "folder": "/where/to/leave/files"}`, and it answers
//! `@sobras 0`, or another code if the piece failed. What else it prints is
//! kept only if something goes wrong.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::Instant;

use serde::Serialize;

use crate::agent::Scratch;
use crate::process::{self, Group};

const MARK: &str = "@sobras ";

#[derive(Serialize)]
struct Task<'a> {
    item: &'a str,
    folder: &'a Path,
}

pub struct Warm {
    pub job: u64,
    pub threads: usize,
    /// The number that the system gave it.
    pub number: u32,
    /// Whether it did a piece. The first one takes longer.
    pub tried: bool,
    /// When it did its last piece.
    pub used: Instant,
    /// Where its errors are.
    pub errors: PathBuf,
    group: Group,
    to: ChildStdin,
    from: BufReader<ChildStdout>,
    ended: Receiver<io::Result<i32>>,
    _scratch: Scratch,
}

impl Warm {
    pub fn start(
        job: u64,
        command: Vec<String>,
        folder: PathBuf,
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
            match process::start(&command, &folder, threads, pipes) {
                Ok(mut running) => {
                    let _ = sender.send(Ok((running.number(), running.group(), running.pipes())));
                    let _ = last.send(running.wait());
                }
                Err(error) => drop(sender.send(Err(error))),
            }
        });
        let (number, group, (to, from)) = started.recv().map_err(io::Error::other)??;
        let from = BufReader::new(from);
        Ok(Self {
            job,
            threads,
            number,
            tried: false,
            used: Instant::now(),
            errors,
            group,
            to,
            from,
            ended,
            _scratch: scratch,
        })
    }

    pub fn group(&self) -> Group {
        self.group.clone()
    }

    /// Waits until it can take pieces, or returns the code it ended with.
    pub fn ready(&mut self, chatter: &mut File) -> io::Result<Result<(), i32>> {
        Ok(self.listen(chatter)?.map(drop))
    }

    /// Does a piece and returns its code, or the one that the program ended with.
    pub fn work(
        &mut self,
        item: &str,
        folder: &Path,
        chatter: &mut File,
    ) -> io::Result<Result<i32, i32>> {
        let mut line = serde_json::to_vec(&Task { item, folder })?;
        line.push(b'\n');
        // If it is not there to read it, it will not be there to answer either.
        let _ = self.to.write_all(&line);
        let answer = self.listen(chatter)?;
        self.used = Instant::now();
        // What it does not know how to say is a failure.
        Ok(answer.map(|answer| answer.parse().unwrap_or(1)))
    }

    fn listen(&mut self, chatter: &mut File) -> io::Result<Result<String, i32>> {
        let mut line = Vec::new();
        loop {
            line.clear();
            if self.from.read_until(b'\n', &mut line)? == 0 {
                self.group.end();
                let code = self.ended.recv().map_err(io::Error::other)??;
                // It should have stayed, so there is no good way to end.
                return Ok(Err(if code == 0 { 1 } else { code }));
            }
            if let Some(answer) = line.strip_prefix(MARK.as_bytes()) {
                return Ok(Ok(String::from_utf8_lossy(answer).trim().to_owned()));
            }
            chatter.write_all(&line)?;
        }
    }
}

impl Drop for Warm {
    fn drop(&mut self) {
        // Its files can only be removed once it has ended.
        if self.ended.try_recv().is_err() {
            self.group.end();
            let _ = self.ended.recv();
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
            println!("did {item}\n@sobras {}", if item == "bad" { 4 } else { 0 });
        }
    }

    fn open(folder: &Folder) -> (Warm, File) {
        let program = std::env::current_exe().unwrap().to_str().unwrap().to_owned();
        let words = ["--ignored", "--exact", "--nocapture", "warm::tests::program"];
        let command = [program].into_iter().chain(words.map(Into::into)).collect();
        let scratch = Scratch(folder.0.join("scratch"));
        std::fs::create_dir_all(&scratch.0).unwrap();
        let warm = Warm::start(1, command, folder.0.clone(), 1, scratch).unwrap();
        (warm, File::create(folder.0.join("chatter")).unwrap())
    }

    #[test]
    fn does_many_pieces_and_says_how_each_went() {
        let folder = Folder::new();
        let (mut warm, mut chatter) = open(&folder);
        assert_eq!(warm.ready(&mut chatter).unwrap(), Ok(()));
        for (item, code) in [("1", 0), ("bad", 4), ("ñ \"2\"", 0)] {
            assert_eq!(warm.work(item, &folder.0, &mut chatter).unwrap(), Ok(code));
            assert_eq!(std::fs::read_to_string(folder.0.join("made")).unwrap(), item);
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
        let (mut warm, mut chatter) = open(&folder);
        assert_eq!(warm.ready(&mut chatter).unwrap(), Ok(()));
        assert_eq!(warm.work("crash", &folder.0, &mut chatter).unwrap(), Err(7));
    }
}
