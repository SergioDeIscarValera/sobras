//! A function of a number, done for all those of a range by the graphics cards
//! of each machine. It is written once, in WGSL, and Vulkan takes it to any card.

mod card;
mod source;

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;

use serde::Deserialize;

use crate::Result;
use crate::bench::gpu;
use crate::items::Items;
use crate::join::{Join, Number, Total};
use crate::line::Line;
use crate::programs::{SOBRAS, VERSION};
use crate::protocol::Program;
use crate::span::Span;
use crate::submit::{self, Order};
use card::Card;
use source::{Kernel, Kind};

/// What `sobras` is called with to do the pieces of a range.
pub const WORK: &str = "kernel";
/// Near the end a card takes no less than this part of what it can.
const LEAST: u64 = 16;

pub struct Search {
    pub kernel: PathBuf,
    pub range: Span,
    pub join: Join,
    pub hosts: Vec<String>,
    pub retries: u32,
}

fn read(path: &Path, join: Join) -> Result<Kernel> {
    let name = path.display().to_string();
    let text = std::fs::read_to_string(path).map_err(|error| format!("{name}: {error}"))?;
    source::compile(&text, &name, join)
}

/// Sends a kernel to the pool, once it is known that it is well written.
pub fn run(line: Arc<Line>, search: Search) -> Result<bool> {
    read(&search.kernel, search.join)?;
    let name = search.kernel.file_name().and_then(|name| name.to_str());
    let name = format!("./{}", name.ok_or("the kernel has no usable name")?);
    let join = format!("{:?}", search.join).to_lowercase();
    let order = Order {
        command: [SOBRAS, WORK, &name, &join].map(Into::into).into(),
        items: Items::default(),
        split: Some(search.range),
        join: Some(search.join),
        inputs: vec![search.kernel],
        script: None,
        to: ".".into(),
        threads: None,
        measured: false,
        os: None,
        hosts: search.hosts,
        program: Some(Program { name: SOBRAS.into(), version: VERSION.into() }),
        warm: true,
        pairs: false,
        retries: search.retries,
    };
    submit::run(line, order)
}

#[derive(Deserialize)]
struct Task {
    item: String,
}

/// Does the pieces that it is told, as `warm` says.
pub fn work(path: &Path, join: Join) -> Result<()> {
    let mut to = std::io::stdout().lock();
    let kernel = read(path, join)?;
    let opened = gpu::with_cards(|instance, cards| {
        let (mut opened, mut reasons) = (Vec::new(), Vec::new());
        for (handle, name) in cards {
            match Card::open(instance, handle, name.clone(), &kernel) {
                Ok(card) => opened.push(card),
                Err(reason) => reasons.push(format!("{name}: {reason}")),
            }
        }
        if opened.is_empty() {
            let reasons = if reasons.is_empty() {
                "there is no graphics card with Vulkan".into()
            } else {
                reasons.join("; ")
            };
            writeln!(to, "@sobras unable {reasons}")?;
            return Ok(());
        }
        writeln!(to, "@sobras ready")?;
        to.flush()?;
        for line in std::io::stdin().lock().lines() {
            let task: Task = serde_json::from_str(&line?)?;
            let total = piece(&mut opened, &kernel, task.item.parse()?)?;
            write!(to, "@sobras print {total}\n@sobras 0\n")?;
            to.flush()?;
        }
        Ok(())
    });
    opened.or_else(|error| Ok(writeln!(to, "@sobras unable {error}")?))
}

/// Shares a piece out to the cards, and joins what they made.
fn piece(cards: &mut [Card], kernel: &Kernel, span: Span) -> Result<String> {
    let speeds: Vec<f64> = cards.iter().map(|card| card.speed).collect();
    let state = Mutex::new((span, speeds));
    let give = |at: usize, most: u64, speed: f64| {
        let mut state = state.lock().expect("two numbers are never left broken");
        state.1[at] = speed;
        let (all, rest) = (state.1.iter().sum::<f64>(), state.0.count());
        // They have to end together, and the last batches are for that.
        let count = if state.1.len() == 1 || speed == 0.0 {
            most
        } else {
            let part = (rest as f64 * speed / all / 2.0) as u64;
            part.clamp((most / LEAST).max(1), most)
        };
        let first = state.0.take(count);
        (first.count() > 0).then_some((first.from, first.count()))
    };
    let results: Vec<Result<Number>> = thread::scope(|scope| {
        let hands: Vec<_> = cards
            .iter_mut()
            .enumerate()
            .map(|(at, card)| {
                let give = &give;
                scope.spawn(move || {
                    let name = card.name.clone();
                    let totals = card.run(|most, speed| give(at, most, speed));
                    let totals = totals.map_err(|error| format!("{name}: {error}"))?;
                    joined(totals, kernel)
                })
            })
            .collect();
        hands.into_iter().map(|hand| hand.join().expect("it does not panic")).collect()
    });
    let mut total = Total::new(kernel.join);
    for number in results {
        total.add_number(number?)?;
    }
    Ok(total.to_string().trim().into())
}

/// Joins the totals of a card, which are as the shader left them.
fn joined(totals: &[u8], kernel: &Kernel) -> Result<Number> {
    fn read<const N: usize>(totals: &[u8]) -> impl Iterator<Item = [u8; N]> {
        totals.as_chunks().0.iter().copied()
    }
    fn whole<T: Into<i128>>(value: T) -> Number {
        Number::Whole(value.into())
    }
    let sum = kernel.join == Join::Sum;
    // Those of four bytes fill half of what each total has.
    let half = &totals[..totals.len() / 2];
    let mut numbers: Box<dyn Iterator<Item = Number>> = match (kernel.kind, sum) {
        (Kind::U32, false) => Box::new(read(half).map(u32::from_le_bytes).map(whole)),
        (Kind::I32, false) => Box::new(read(half).map(i32::from_le_bytes).map(whole)),
        (Kind::U32 | Kind::U64, _) => Box::new(read(totals).map(u64::from_le_bytes).map(whole)),
        (Kind::I32 | Kind::I64, _) => Box::new(read(totals).map(i64::from_le_bytes).map(whole)),
        (Kind::F32, false) => Box::new(
            read(half).map(f32::from_le_bytes).map(|value| Number::Real(value.into(), 0.0)),
        ),
        (Kind::F32, true) => {
            let mut parts = read(totals).map(f32::from_le_bytes).map(f64::from);
            Box::new(std::iter::from_fn(move || {
                Some(Number::Real(parts.next()? + parts.next()?, 0.0))
            }))
        }
        (Kind::F64, _) => {
            Box::new(read(totals).map(f64::from_le_bytes).map(|value| Number::Real(value, 0.0)))
        }
    };
    let first = numbers.next();
    numbers.try_fold(first.unwrap_or(Number::Whole(0)), |total, next| total.join(next, kernel.join))
}
