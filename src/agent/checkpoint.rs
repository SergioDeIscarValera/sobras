//! What a long piece leaves from time to time, to go on from there if it is cut.

use std::fs;
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::time::Duration;

use serde::Deserialize;

use super::{Agent, News, Scratch, Turn};
use crate::Result;
use crate::protocol::Piece;
use crate::store::{Blob, Named, blob_of, inside, matches, put, receive, walk};

/// How often to look at what a piece leaves to go on from there. It is whole if nothing of
/// it changed between two looks.
const SAVED: Duration = Duration::from_secs(3);

/// The file of a checkpoint that may say the part that is done, from 0 to 1.
const PROGRESS: &str = "progress";
/// The one where the trainer of Hugging Face says it.
const TRAINER: &str = "trainer_state.json";

#[derive(Deserialize)]
struct Trainer {
    global_step: f64,
    max_steps: f64,
}

/// The part of a piece that is done, if this file of its checkpoint says it.
fn progress(name: &str, path: &Path) -> Option<f64> {
    let at = match name.rsplit('/').next()? {
        PROGRESS => fs::read_to_string(path).ok()?.trim().parse().ok()?,
        TRAINER => {
            let state: Trainer = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
            state.global_step / state.max_steps
        }
        _ => return None,
    };
    (0.0..=1.0).contains(&at).then_some(at)
}

impl Agent {
    /// Puts in the folder of a piece what it left in another machine to go on from there.
    pub(super) fn restore(&self, turn: Turn, piece: &Piece, folder: &Path) -> Result<()> {
        let places = piece.saved.iter().map(|file| inside(folder, &file.name));
        let places = places.collect::<Result<Vec<_>>>()?;
        for folder in places.iter().filter_map(|place| place.parent()) {
            fs::create_dir_all(folder)?;
        }
        let blobs: Vec<&Blob> = piece.saved.iter().map(|file| &file.blob).collect();
        // They are its own: it may write on them.
        let bring = || {
            self.line.get(&blobs, |position, bytes| {
                receive(&places[position], blobs[position], |to| bytes(to))
            })
        };
        if let Err(error) = self.persist(&[turn], bring) {
            eprintln!("a piece starts again, because what it had left did not come: {error}");
            for place in places.iter().filter(|place| place.exists()) {
                fs::remove_file(place)?;
            }
        }
        Ok(())
    }

    /// Sends what a piece leaves to go on from there, each time that it is whole, until
    /// it ends.
    pub(super) fn save_often(
        &self,
        turn: Turn,
        piece: &Piece,
        [scratch, folder]: [&Path; 2],
        ended: Receiver<()>,
    ) {
        let look = || {
            let mut files = walk(folder, false)?;
            files.retain(|(name, _)| piece.checkpoint.iter().any(|one| matches(one, name)));
            let about = files.into_iter().map(|(name, path)| {
                let data = fs::metadata(&path)?;
                Ok((name, path, data.len(), data.modified()?))
            });
            about.collect::<Result<Vec<_>>>()
        };
        // What it began with is not new.
        let mut sent = look().unwrap_or_default();
        let mut before = Vec::new();
        while let Err(RecvTimeoutError::Timeout) = ended.recv_timeout(SAVED) {
            // One that goes away while it is read is not whole.
            let Ok(now) = look() else { continue };
            let still = std::mem::replace(&mut before, now) == before;
            if before.is_empty() || !still || before == sent {
                continue;
            }
            let links = Scratch(scratch.join("saved"));
            let save = || {
                let (mut files, mut at) = (Vec::new(), None);
                for (number, (name, path, ..)) in before.iter().enumerate() {
                    // The command may remove it while it travels.
                    let link = links.0.join(number.to_string());
                    fs::create_dir_all(&links.0)?;
                    put(path, &link)?;
                    at = at.or_else(|| progress(name, &link));
                    files.push((Named { name: name.clone(), blob: blob_of(&link)? }, link));
                }
                if look()? != before {
                    return Ok(None);
                }
                let wanted = || ended.try_recv() == Err(TryRecvError::Empty);
                let paths = files.iter().map(|(file, path)| (&file.blob, path.as_path()));
                self.line.put_missing_while(paths, &wanted)?;
                let files = files.into_iter().map(|(file, _)| file).collect();
                Ok::<_, crate::Error>(Some((files, at)))
            };
            // If it fails, the next look is another chance.
            if let Ok(Some((files, at))) = save() {
                self.tell(turn, News::Saved(files, at));
                sent.clone_from(&before);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::tests::Folder;

    #[test]
    fn a_checkpoint_says_how_much_is_done() {
        let folder = Folder::new();
        let path = folder.0.join("it");
        let says = |name: &str, text: &str| {
            fs::write(&path, text).unwrap();
            progress(name, &path)
        };
        assert_eq!(says("state/progress", "0.25\n"), Some(0.25));
        let state = r#"{"epoch": 1.5, "global_step": 300, "log_history": [], "max_steps": 400}"#;
        assert_eq!(says("checkpoint-300/trainer_state.json", state), Some(0.75));
        for (name, text) in [
            ("progress", "40%"),
            ("progress", "3"),
            ("trainer_state.json", r#"{"global_step": 3, "max_steps": 0}"#),
            ("trainer_state.json", "{}"),
            ("model", "0.5"),
        ] {
            assert_eq!(says(name, text), None, "{name}: {text}");
        }
    }
}
