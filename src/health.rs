//! What slows a graphics card of NVIDIA down and gives no error: its driver tells it to
//! whoever asks. It is asked only while a piece uses a card, once a minute.

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const PROGRAM: &str = "nvidia-smi";
const FIELDS: &str = "name,enforced.power.limit,power.default_limit,power.max_limit,\
    utilization.gpu,temperature.gpu,clocks_throttle_reasons.active";
/// It takes under a second, or several if the driver was asleep.
const PATIENCE: Duration = Duration::from_secs(30);
/// For what is asked while the machine joins, which can do without it.
const HURRY: Duration = Duration::from_secs(5);
/// Under this part of the power that it should have, something is wrong. A laptop may take
/// some from its card for the processor.
const WEAK: f64 = 0.6;
/// A card that does less than this is not at work, and what it says of its clock is not
/// of the work.
const BUSY: f64 = 30.0;
/// Reasons of the driver for a slower clock: the heat, by its own hand or by that of the
/// card, and a charger or a supply that cannot give what it asks.
const HOT: u64 = 0x20 | 0x40;
const STARVED: u64 = 0x80;

/// What its messages say when it is the driver that fails, and not that there is no card.
const BROKEN: [&str; 3] = ["NVML", "NVIDIA driver", "is lost"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    Driver,
    Limit,
    Starved,
    Hot,
}

/// What is wrong with the cards, and how to say it. None if there is no such card.
pub fn look() -> Option<Vec<(Trouble, String)>> {
    let (well, text) = answer(ask(FIELDS)?, PATIENCE)?;
    if well {
        return Some(text.lines().flat_map(judge).collect());
    }
    let broken = text.is_empty() || BROKEN.iter().any(|sign| text.contains(sign));
    let why = "the driver of its graphics card does not answer: it may need a restart";
    broken.then(|| vec![(Trouble::Driver, why.into())])
}

/// Whether the cards calculate by themselves in bf16. PyTorch does it in the others too, with
/// more steps, and does not round the same. If they differ nothing is said.
pub fn bf16() -> Option<bool> {
    let (well, text) = answer(ask("compute_cap")?, HURRY)?;
    let each: Vec<bool> = text.lines().map(knows_bf16).collect::<Option<_>>()?;
    let first = *each.first().filter(|_| well)?;
    each.iter().all(|one| *one == first).then_some(first)
}

/// By the generation of a card of NVIDIA: those of 2020 were the first.
fn knows_bf16(generation: &str) -> Option<bool> {
    let (whole, _) = generation.trim().split_once('.')?;
    Some(whole.parse::<u32>().ok()? >= 8)
}

fn ask(fields: &str) -> Option<Child> {
    let mut command = Command::new(PROGRAM);
    command.args([&format!("--query-gpu={fields}"), "--format=csv,noheader,nounits"]);
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    command.spawn().ok()
}

/// What a program prints, and whether it ended well. If it does not end, it said nothing.
fn answer(mut child: Child, patience: Duration) -> Option<(bool, String)> {
    let start = Instant::now();
    // It is so little that it never fills the pipe.
    let well = loop {
        match child.try_wait().ok()? {
            Some(status) => break status.success(),
            None if start.elapsed() < patience => thread::sleep(Duration::from_millis(50)),
            None => {
                let _ = child.kill();
                return Some((false, String::new()));
            }
        }
    };
    let mut text = String::new();
    child.stdout.take()?.read_to_string(&mut text).ok()?;
    Some((well, text))
}

/// What is wrong with a card, by the line that says how it is. Laptops leave fields out.
fn judge(line: &str) -> Vec<(Trouble, String)> {
    let fields: Vec<&str> = line.split(',').map(str::trim).collect();
    let [name, limit, usual, most, busy, heat, reasons] = fields[..] else { return Vec::new() };
    let number = |text: &str| text.parse::<f64>().ok();
    let mut wrong = Vec::new();
    if let (Some(limit), Some(usual)) = (number(limit), number(usual).or(number(most)))
        && limit < usual * WEAK
    {
        let why = "look at the charger and the mode of power";
        let text = format!("its {name} may take only {limit:.0} W of {usual:.0}: {why}");
        wrong.push((Trouble::Limit, text));
    }
    let reasons = u64::from_str_radix(reasons.trim_start_matches("0x"), 16).unwrap_or(0);
    if number(busy).is_some_and(|busy| busy >= BUSY) {
        if reasons & STARVED != 0 {
            let text = format!("its {name} goes slower, because it is not given enough power");
            wrong.push((Trouble::Starved, text));
        }
        if reasons & HOT != 0 {
            let text = format!("its {name} goes slower because of the heat, at {heat} degrees");
            wrong.push((Trouble::Hot, text));
        }
    }
    wrong
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_what_is_wrong_with_a_card() {
        let says = |line: &str, words: &[&str]| {
            let wrong = judge(line);
            assert_eq!(wrong.len(), words.len(), "{wrong:?}");
            for ((_, wrong), word) in wrong.iter().zip(words) {
                assert!(wrong.contains(word), "{wrong}");
            }
        };
        // At the limit of its power, as any that works, and a laptop that does not say one.
        says("RTX 4060, 100.00, 115.00, 140.00, 99, 71, 0x0000000000000004", &[]);
        says("RTX 4060, [N/A], [N/A], 140.00, 99, 71, 0x0000000000000000", &[]);
        says("RTX 4060, 35.00, 115.00, 140.00, 99, 60, 0x0000000000000004", &["35 W of 115"]);
        says("RTX 4060, 35.00, [N/A], 140.00, 99, 60, 0x0000000000000004", &["35 W of 140"]);
        says("RTX 4060, 115.00, 115.00, 140.00, 99, 93, 0x0000000000000068", &["93 degrees"]);
        says("RTX 4060, 115.00, 115.00, 140.00, 99, 70, 0x0000000000000088", &["enough power"]);
        // It rests, and its clock too.
        says("RTX 4060, 115.00, 115.00, 140.00, 0, 93, 0x0000000000000068", &[]);
        says("No devices were found", &[]);
    }

    #[cfg(unix)]
    #[test]
    fn the_cards_that_know_bf16_are_told_by_their_generation() {
        let known = ["8.9", " 12.0\r", "7.5", "[N/A]", ""].map(knows_bf16);
        assert_eq!(known, [Some(true), Some(true), Some(false), None, None]);
    }

    #[test]
    fn what_it_says_is_read_also_if_it_fails() {
        let run = |script: &str| {
            let mut command = Command::new("sh");
            answer(command.args(["-c", script]).stdout(Stdio::piped()).spawn().unwrap(), PATIENCE)
        };
        assert_eq!(run("echo fine"), Some((true, "fine\n".into())));
        assert_eq!(run("echo mismatch; exit 18"), Some((false, "mismatch\n".into())));
    }
}
