//! Cuts a long sound where there is silence, and a long text between sentences, for
//! several machines to do the parts, and puts the speech together again.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::Result;

/// The seconds of a part. One ends at the quietest moment between both.
const PART: [f64; 2] = [20.0, 40.0];
/// The seconds that are looked at to know how quiet a moment is.
const MOMENT: f64 = 0.2;
/// Under this no sample of a part is more than the noise of a microphone, and a model
/// that is asked what it says would make it up.
const NOISE: u16 = 64;
/// The bytes of text that are enough for a part.
const TEXT: usize = 240;
/// What is asked to ffmpeg, which is what the models hear.
const RATE: u32 = 16_000;

/// Samples of 16 bits, in a file WAV.
pub struct Sound<'a> {
    channels: u16,
    rate: u32,
    samples: &'a [u8],
}

impl<'a> Sound<'a> {
    /// Reads a file WAV, or None if it is another thing. One that was written little by
    /// little says a length that it does not have.
    pub fn read(file: &'a [u8]) -> Option<Self> {
        let mut rest = file.strip_prefix(b"RIFF")?.get(4..)?.strip_prefix(b"WAVE")?;
        let mut about = None;
        loop {
            let (name, size) = (rest.get(..4)?, rest.get(4..8)?.try_into().ok()?);
            let size = u32::from_le_bytes(size) as usize;
            let inside = &rest[8..];
            if name == b"data" {
                let (channels, rate) = about?;
                let frame = 2 * usize::from(channels);
                let size = size.min(inside.len()) / frame * frame;
                return Some(Self { channels, rate, samples: &inside[..size] });
            }
            let inside = inside.get(..size)?;
            if name == b"fmt " {
                let number =
                    |at| Some(u16::from_le_bytes(inside.get(at..at + 2)?.try_into().ok()?));
                let rate = u32::from_le_bytes(inside.get(4..8)?.try_into().ok()?);
                // The last kind is the one that says more of itself, and is the same for one
                // or two channels.
                let plain = [1, 0xfffe].contains(&number(0)?) && number(14)? == 16;
                about = Some((number(2)?, rate))
                    .filter(|(channels, rate)| plain && *channels > 0 && *rate > 0);
                about?;
            }
            rest = rest.get(8 + size + size % 2..)?;
        }
    }

    pub fn write(&self) -> Vec<u8> {
        let (size, frame) = (self.samples.len() as u32, 2 * self.channels);
        let mut file = Vec::with_capacity(44 + self.samples.len());
        file.extend(b"RIFF");
        file.extend((36 + size).to_le_bytes());
        file.extend(b"WAVEfmt ");
        file.extend(16_u32.to_le_bytes());
        file.extend([1, self.channels].map(u16::to_le_bytes).concat());
        file.extend([self.rate, self.rate * u32::from(frame)].map(u32::to_le_bytes).concat());
        file.extend([frame, 16].map(u16::to_le_bytes).concat());
        file.extend(b"data");
        file.extend(size.to_le_bytes());
        file.extend(self.samples);
        file
    }

    /// The parts of a long one, in order and with nothing left out.
    pub fn cut(&self) -> Vec<Sound<'a>> {
        let frame = 2 * usize::from(self.channels);
        let bytes = |seconds: f64| (seconds * f64::from(self.rate)) as usize * frame;
        let moment = bytes(MOMENT).max(frame);
        let part = |samples| Sound { samples, ..*self };
        let (mut parts, mut rest) = (Vec::new(), self.samples);
        while rest.len() > bytes(PART[1]) {
            let least = bytes(PART[0]);
            let moments = rest[least..bytes(PART[1])].chunks_exact(moment);
            let quiet = moments.enumerate().min_by_key(|(_, moment)| loudness(moment));
            let place = quiet.map_or(0, |(place, _)| place);
            let end = least + place * moment + moment / 2 / frame * frame;
            let (first, others) = rest.split_at(end);
            parts.push(part(first));
            rest = others;
        }
        parts.push(part(rest));
        parts
    }

    /// Whether there is nothing to hear.
    pub fn is_silent(&self) -> bool {
        values(self.samples).all(|value| value.unsigned_abs() < NOISE)
    }
}

fn values(samples: &[u8]) -> impl Iterator<Item = i16> {
    samples.as_chunks().0.iter().map(|two| i16::from_le_bytes(*two))
}

fn loudness(samples: &[u8]) -> u64 {
    values(samples).map(|value| u64::from(value.unsigned_abs())).sum()
}

/// Puts together files WAV that are alike. None if one is not.
pub fn join(files: &[Vec<u8>]) -> Option<Vec<u8>> {
    let sounds = files.iter().map(|file| Sound::read(file)).collect::<Option<Vec<_>>>()?;
    let first = sounds.first()?;
    if sounds.iter().any(|one| (one.channels, one.rate) != (first.channels, first.rate)) {
        return None;
    }
    let samples = sounds.iter().map(|one| one.samples).collect::<Vec<_>>().concat();
    Some(Sound { samples: &samples, ..*first }.write())
}

/// Makes a WAV of a sound in any other way, with the ffmpeg of this machine.
pub fn convert(file: &[u8]) -> Result<Vec<u8>> {
    // Some can only be read from a file, because how to read them is at the end.
    let name = format!("sobras-{}-{}", std::process::id(), blake3::hash(file).to_hex());
    let path = std::env::temp_dir().join(name);
    fs::write(&path, file)?;
    let made = with_ffmpeg(&path);
    fs::remove_file(&path)?;
    made
}

fn with_ffmpeg(path: &Path) -> Result<Vec<u8>> {
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-vn", "-ac", "1", "-ar", &RATE.to_string(), "-c:a", "pcm_s16le", "-f", "wav", "-"])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("there is no ffmpeg here: {error}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().into());
    }
    Ok(output.stdout)
}

/// The parts of a long text, each one with whole sentences.
pub fn sentences(text: &str) -> Vec<&str> {
    let (mut parts, mut start) = (Vec::new(), 0);
    let mut letters = text.char_indices().peekable();
    while let Some((at, letter)) = letters.next() {
        let next = letters.peek().map_or(text.len(), |(next, _)| *next);
        let spaced = letters.peek().is_none_or(|(_, next)| next.is_whitespace());
        let ends = matches!(letter, '\n' | '。' | '！' | '？')
            || matches!(letter, '.' | '!' | '?' | '…') && spaced;
        if ends && at - start >= TEXT {
            parts.push(&text[start..next]);
            start = next;
        }
    }
    parts.push(&text[start..]);
    parts.retain(|part| !part.trim().is_empty());
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sound of one channel, loud but for the moments that are said.
    fn sound(seconds: usize, quiet: &[usize]) -> Vec<u8> {
        let rate = 1000;
        let value = |at: usize| if quiet.contains(&(at / 100)) { 1_i16 } else { 9000 };
        let samples: Vec<u8> = (0..seconds * rate).flat_map(|at| value(at).to_le_bytes()).collect();
        Sound { channels: 1, rate: rate as u32, samples: &samples }.write()
    }

    #[test]
    fn a_long_sound_is_cut_where_it_is_quiet() {
        // In tenths of a second: one is too soon for the first part.
        let file = sound(100, &[50, 51, 310, 311, 312, 560, 561, 562]);
        let whole = Sound::read(&file).unwrap();
        let parts = whole.cut();
        let sizes: Vec<_> = parts.iter().map(|part| part.samples.len() / 200).collect();
        assert_eq!(sizes.len(), 4, "{sizes:?}");
        assert!((310..=312).contains(&sizes[0]), "{sizes:?}");
        assert!((560..=562).contains(&(sizes[0] + sizes[1])), "{sizes:?}");
        let files: Vec<_> = parts.iter().map(Sound::write).collect();
        assert_eq!(join(&files).unwrap(), file);
        let short = sound(39, &[]);
        assert_eq!(Sound::read(&short).unwrap().cut().len(), 1);
        assert!(!whole.is_silent());
        let silence = sound(1, &(0..10).collect::<Vec<_>>());
        assert!(Sound::read(&silence).unwrap().is_silent());
    }

    #[test]
    fn only_a_whole_wav_is_read() {
        let file = sound(1, &[]);
        assert!(Sound::read(b"ID3 something else").is_none());
        for size in 0..44 {
            assert!(Sound::read(&file[..size]).is_none(), "{size}");
        }
        // One that did not know how long it would be, and was cut in the middle of a sample.
        let mut endless = file[..file.len() - 1].to_vec();
        endless[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(Sound::read(&endless).unwrap().samples.len(), 1998);
        let mut deep = file.clone();
        deep[34] = 24;
        assert!(Sound::read(&deep).is_none() && join(&[file, deep]).is_none());
    }

    #[test]
    fn a_long_text_is_cut_between_sentences() {
        let text = "It took 3.5 s. Nobody waits for it! ".repeat(20);
        let parts = sentences(&text);
        assert!(parts.len() > 2 && parts.concat() == text.trim_end().to_owned() + " ");
        for part in &parts[..parts.len() - 1] {
            assert!(part.len() > TEXT && part.ends_with(['.', '!']), "{part}");
        }
        assert_eq!(sentences("One. Two. Three."), ["One. Two. Three."]);
        assert_eq!(sentences(&"ñ".repeat(900)).len(), 1);
    }
}
