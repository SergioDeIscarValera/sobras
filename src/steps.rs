//! A work made of steps that need each other, written in one file. Each one is a command,
//! of this program or of any other, and what is done and has not changed is not done again.
//!
//! ```text
//! [label]
//! sobras run --split 1..60000 --warm --input label.py --input rows.jsonl
//!     -- label.py rows.jsonl > labels.jsonl
//!
//! [train] after label
//! sobras run --each @runs.txt --input train.py --input labels.jsonl --to runs
//!     -- train.py {words}
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Sender, channel};
use std::thread;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::items::words;
use crate::process;
use crate::programs::SOBRAS;
use crate::store::{blob_of, walk};

#[derive(Debug, PartialEq)]
struct Step {
    name: String,
    after: Vec<String>,
    command: Vec<String>,
    /// Where to leave what it prints.
    prints: Option<String>,
}

/// What is known of a step that was done. If nothing of it changes, it still is.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Done {
    command: Vec<String>,
    /// Every file that the command names, or is in a folder that it names, and its hash.
    named: BTreeMap<String, String>,
    /// The same of what it made where it was told to.
    made: BTreeMap<String, String>,
    /// What the steps before it had made.
    after: BTreeMap<String, String>,
}

impl Done {
    /// What was made has to be there, and there may be more.
    fn is_still(&self, now: &Self) -> bool {
        let same = |(name, hash): (&String, &String)| now.made.get(name) == Some(hash);
        (&self.command, &self.named, &self.after) == (&now.command, &now.named, &now.after)
            && self.made.iter().all(same)
    }
}

/// The variable that says where to keep what is done. See `--keep`.
pub const KEEP: &str = "SOBRAS_KEEP";

type Record = BTreeMap<String, Done>;

/// Does the steps of a file that are not done. Returns whether all of them are.
pub fn run(file: &Path) -> Result<bool> {
    let text = fs::read_to_string(file).map_err(|error| format!("{}: {error}", file.display()))?;
    let steps = read(&text)?;
    let folder = file.parent().filter(|folder| !folder.as_os_str().is_empty());
    let folder = folder.unwrap_or(Path::new("."));
    let record = file.with_added_extension("done");
    let mut done: Record = match fs::read_to_string(&record) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|error| format!("{}: {error}: remove it to start again", record.display()))?,
        Err(error) if error.kind() == ErrorKind::NotFound => Record::new(),
        Err(error) => return Err(format!("{}: {error}", record.display()).into()),
    };
    // Of a step that is cut, what was done of it.
    let keep = std::path::absolute(file.with_added_extension("cut"))?;
    let (sender, ended) = channel();
    let (mut waiting, mut running): (Vec<&Step>, _) = (steps.iter().collect(), 0);
    // Those that are as they have to be, and those that cannot be.
    let (mut ready, mut failed) = (BTreeSet::new(), BTreeSet::new());
    thread::scope(|scope| {
        loop {
            let mut still = Vec::new();
            let mut some = false;
            for step in std::mem::take(&mut waiting) {
                if let Some(why) = step.after.iter().find(|name| failed.contains(*name)) {
                    eprintln!("{}: not done, because {why} is not", step.name);
                    failed.insert(step.name.clone());
                    some = true;
                } else if !step.after.iter().all(|name| ready.contains(name)) {
                    still.push(step);
                } else if done
                    .get(&step.name)
                    .is_some_and(|had| had.is_still(&step.look(folder, &done)))
                {
                    eprintln!("{}: it was done", step.name);
                    ready.insert(step.name.clone());
                    some = true;
                } else {
                    eprintln!("{}: starts", step.name);
                    running += 1;
                    let sender: Sender<(&Step, Result<f64>)> = sender.clone();
                    let keep = &keep;
                    scope.spawn(move || {
                        let start = Instant::now();
                        let end =
                            step.perform(folder, keep).map(|()| start.elapsed().as_secs_f64());
                        // It is heard for as long as something runs.
                        let _ = sender.send((step, end));
                    });
                }
            }
            waiting = still;
            // What was just known may be what others wait for.
            if some {
                continue;
            }
            if running == 0 {
                // It may have something of a command that was changed before it ended.
                if failed.is_empty() && keep.exists() {
                    fs::remove_dir_all(&keep)?;
                }
                return Ok(());
            }
            let (step, end) = ended.recv()?;
            running -= 1;
            match end {
                Ok(seconds) => {
                    eprintln!("{}: done in {seconds:.1} s", step.name);
                    done.insert(step.name.clone(), step.look(folder, &done));
                    ready.insert(step.name.clone());
                    let part = record.with_added_extension("part");
                    fs::write(&part, serde_json::to_string_pretty(&done)?)?;
                    fs::rename(part, &record)?;
                }
                Err(error) => {
                    eprintln!("{}: {error}", step.name);
                    failed.insert(step.name.clone());
                }
            }
        }
    })
    .map(|()| failed.is_empty())
}

impl Step {
    /// Everything as it is now.
    fn look(&self, folder: &Path, done: &Record) -> Done {
        let (mut named, mut made) = (BTreeMap::new(), BTreeMap::new());
        let mut last = "";
        for word in &self.command {
            let place = if last == "--to" { &mut made } else { &mut named };
            // A list of items goes as @file.
            hashes(folder, word.strip_prefix('@').unwrap_or(word), place);
            last = word;
        }
        if let Some(prints) = &self.prints {
            hashes(folder, prints, &mut made);
        }
        let after = self.after.iter().filter_map(|name| {
            let made = serde_json::to_string(&done.get(name)?.made).ok()?;
            Some((name.clone(), blake3::hash(made.as_bytes()).to_hex().to_string()))
        });
        Done { command: self.command.clone(), named, made, after: after.collect() }
    }

    fn perform(&self, folder: &Path, keep: &Path) -> Result<()> {
        let program = match &self.command[0][..] {
            SOBRAS => std::env::current_exe()?,
            other => PathBuf::from(other),
        };
        // Half of what it prints must not look like all of it.
        let prints = self.prints.as_ref().map(|name| folder.join(name));
        let part = prints.as_ref().map(|path| path.with_added_extension("part"));
        let output = match &part {
            Some(part) => {
                File::create(part).map_err(|error| format!("{}: {error}", part.display()))?.into()
            }
            None => Stdio::inherit(),
        };
        let mut command = Command::new(&program);
        command.args(&self.command[1..]).current_dir(folder).env(KEEP, keep);
        command.stdin(Stdio::null()).stdout(output).stderr(Stdio::piped());
        let mut child = process::tie(&mut command)
            .spawn()
            .map_err(|error| format!("cannot run {}: {error}", program.display()))?;
        for line in BufReader::new(child.stderr.take().expect("it was asked for")).split(b'\n') {
            eprintln!("{} | {}", self.name, String::from_utf8_lossy(&line?).trim_end());
        }
        let status = child.wait()?;
        if !status.success() {
            return Err(format!("it failed: {status}").into());
        }
        if let (Some(part), Some(prints)) = (part, prints) {
            fs::rename(part, prints)?;
        }
        Ok(())
    }
}

/// Notes the hash of a file, or of all those of a folder. A word that is neither is not one.
fn hashes(folder: &Path, name: &str, to: &mut BTreeMap<String, String>) {
    let path = folder.join(name);
    let files = if path.is_dir() {
        let files = walk(&path, true).unwrap_or_default();
        files.into_iter().map(|(inner, path)| (format!("{name}/{inner}"), path)).collect()
    } else if path.is_file() {
        vec![(name.to_owned(), path)]
    } else {
        Vec::new()
    };
    for (name, path) in files {
        // Python leaves it beside what it runs.
        if name.contains("__pycache__/") {
            continue;
        }
        // One that cannot be read is not the same as before.
        let hash =
            blob_of(&path).map_or_else(|error| error.to_string(), |blob| blob.hash.to_string());
        to.insert(name, hash);
    }
}

fn read(text: &str) -> Result<Vec<Step>> {
    let mut steps: Vec<(usize, Step, String)> = Vec::new();
    for (number, line) in (1..).zip(text.lines()) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(head) = line.strip_prefix('[') {
            let wrong = || format!("line {number}: a step begins as [name] or [name] after other");
            let (name, after) = head.split_once(']').ok_or_else(wrong)?;
            let after = match after.trim() {
                "" => Vec::new(),
                after => {
                    let names = after.strip_prefix("after ").ok_or_else(wrong)?;
                    names.split(',').map(|name| name.trim().to_owned()).collect()
                }
            };
            let name = name.trim().to_owned();
            if name.is_empty() || steps.iter().any(|(_, step, _)| step.name == name) {
                return Err(format!("line {number}: a step needs a name of its own").into());
            }
            // It goes before those that need it, so none waits for itself.
            let known = |after: &String| steps.iter().any(|(_, step, _)| step.name == *after);
            if let Some(unknown) = after.iter().find(|after| !known(after)) {
                return Err(format!("line {number}: there is no step {unknown} before it").into());
            }
            steps.push((
                number,
                Step { name, after, command: Vec::new(), prints: None },
                String::new(),
            ));
        } else {
            let (.., command) = steps.last_mut().ok_or("the first line has to be [name]")?;
            command.push_str(line.strip_suffix('\\').unwrap_or(line));
            command.push(' ');
        }
    }
    let steps = steps.into_iter().map(|(number, mut step, command)| {
        let mut words = words(&command).map_err(|error| format!("line {number}: {error}"))?;
        if let [.., arrow, _] = &words[..]
            && arrow == ">"
        {
            step.prints = words.pop();
            words.pop();
        }
        if words.is_empty() {
            return Err(format!("line {number}: the step {} does nothing", step.name).into());
        }
        step.command = words;
        Ok(step)
    });
    steps.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_says_what_it_needs_and_where_it_prints() {
        let text = "# all of it\n[one]\nsobras run --each 'a b' \\\n  -- echo {} > \"the list\"\n\n\
            [two] after one\npython3 join.py\n[three] after one, two\ntrue\n";
        let steps = read(text).unwrap();
        let words = ["sobras", "run", "--each", "a b", "--", "echo", "{}"];
        assert_eq!(steps[0].command, words);
        assert_eq!(steps[0].prints.as_deref(), Some("the list"));
        assert_eq!((steps[1].after.len(), &steps[1].prints), (1, &None));
        assert_eq!(steps[2].after, ["one", "two"]);
        for wrong in [
            "true",
            "[one]",
            "[one]\n'true",
            "[one] later\ntrue",
            "[one]\ntrue\n[one]\ntrue",
            "[one] after two\ntrue\n[two]\ntrue",
            "[one] after one\ntrue",
            "[one]\n> list",
        ] {
            assert!(read(wrong).is_err(), "{wrong}");
        }
    }
}
