//! A function of a number, done for all those of a range by the graphics cards
//! and the processor of each machine. It is written once, in WGSL: Vulkan takes
//! it to any card, and Cranelift to any processor.

mod card;
mod processor;
mod source;
mod translate;

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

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
use processor::{Hand, Processor};
use source::{Kernel, Kind};

/// What `sobras` is called with to do the pieces of a range.
pub const WORK: &str = "kernel";
/// Near the end a card takes no less than this part of what it can.
const LEAST: u64 = 16;
/// Seconds of a piece that tells how fast each part of the machine is.
const ENOUGH: f64 = 0.2;
/// The threads rest if a card does more than this for each number of theirs: it
/// would be all the processor, and its heat, for almost nothing.
const WORTH: f64 = 10.0;

pub struct Search {
    pub kernel: PathBuf,
    pub range: Span,
    pub join: Join,
    pub hosts: Vec<String>,
    pub retries: u32,
    pub keep: Option<PathBuf>,
    pub check: f64,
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
        keep: search.keep,
        check: search.check,
        env: Vec::new(),
        skip: Vec::new(),
        checkpoint: Vec::new(),
        follow: false,
        team: Vec::new(),
        lanes: 0,
        open: false,
    };
    submit::run(line, order)
}

#[derive(Deserialize)]
struct Task {
    item: String,
}

/// Does the pieces that it is told, as `warm` says, with all that this machine
/// has for them: its cards and the threads of its processor.
pub fn work(path: &Path, join: Join) -> Result<()> {
    let kernel = read(path, join)?;
    let mut idle = Some(hands(&kernel));
    let served = gpu::with_cards(|instance, cards| {
        let (mut opened, mut reasons) = (Vec::new(), Vec::new());
        for (handle, name) in cards {
            match Card::open(instance, handle, name.clone(), &kernel) {
                Ok(card) => opened.push(card),
                Err(reason) => reasons.push(format!("{name}: {reason}")),
            }
        }
        if opened.is_empty() {
            reasons.push("there is no graphics card that can do it".into());
            return Err(reasons.join("; ").into());
        }
        let mut hands = idle.take().and_then(Result::ok).unwrap_or_default();
        // A card waits for a thread that sends it work. One that shares the
        // power with them all is worth more by itself.
        let alone = !opened.iter().any(|card| card.apart);
        hands.truncate(if alone { 0 } else { hands.len().saturating_sub(opened.len()) });
        Ok(serve(opened, hands, &kernel))
    });
    match (served, idle) {
        (Ok(done), _) => done,
        (Err(_), Some(Ok(hands))) => serve(Vec::new(), hands, &kernel),
        (Err(no_card), Some(Err(reason))) => {
            println!("@sobras unable {no_card}, and {reason}");
            Ok(())
        }
        (Err(error), None) => Err(error),
    }
}

/// The threads that this may use, ready to work.
fn hands(kernel: &Kernel) -> Result<Vec<Hand>> {
    let processor = Processor::new(kernel)?;
    let told = std::env::var("SOBRAS_THREADS").ok().and_then(|told| told.parse().ok());
    let all = || thread::available_parallelism().map_or(1, |all| all.get());
    Ok((0..told.unwrap_or_else(all)).map(|_| Hand::new(processor, kernel.join)).collect())
}

fn serve(mut cards: Vec<Card>, mut hands: Vec<Hand>, kernel: &Kernel) -> Result<()> {
    let mut to = std::io::stdout().lock();
    writeln!(to, "@sobras ready")?;
    to.flush()?;
    for line in std::io::stdin().lock().lines() {
        let task: Task = serde_json::from_str(&line?)?;
        let start = Instant::now();
        let total = piece(&mut cards, &mut hands, kernel, task.item.parse()?)?;
        if start.elapsed().as_secs_f64() > ENOUGH {
            settle(&cards, &mut hands);
        }
        write!(to, "@sobras print {total}\n@sobras 0\n")?;
        to.flush()?;
    }
    Ok(())
}

/// Leaves the threads only if they are worth it, once a piece told how fast
/// each part is.
fn settle(cards: &[Card], hands: &mut Vec<Hand>) {
    let of_cards: f64 = cards.iter().map(|card| card.speed).sum();
    let of_hands: f64 = hands.iter().map(|hand| hand.speed).sum();
    if of_cards > of_hands * WORTH {
        hands.clear();
    }
}

/// Shares a piece out to the cards and the threads, and joins what they made.
fn piece(cards: &mut [Card], hands: &mut [Hand], kernel: &Kernel, span: Span) -> Result<String> {
    let speeds = cards.iter().map(|card| card.speed).chain(hands.iter().map(|hand| hand.speed));
    let state = Mutex::new((span, speeds.collect::<Vec<f64>>()));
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
    let give = &give;
    let results: Vec<Result<Option<Number>>> = thread::scope(|scope| {
        let first = cards.len();
        let cards = cards.iter_mut().enumerate().map(|(at, card)| {
            scope.spawn(move || {
                let name = card.name.clone();
                let totals = card.run(|most, speed| give(at, most, speed));
                joined(totals.map_err(|error| format!("{name}: {error}"))?, kernel)
            })
        });
        let hands = hands.iter_mut().enumerate().map(|(at, hand)| {
            scope.spawn(move || hand.run(|most, speed| give(first + at, most, speed)))
        });
        let all: Vec<_> = cards.chain(hands).collect();
        all.into_iter().map(|one| one.join().expect("it does not panic")).collect()
    });
    let mut total = Total::new(kernel.join);
    for number in results {
        // Of those that came late there is nothing.
        if let Some(number) = number? {
            total.add_number(number)?;
        }
    }
    Ok(total.to_string().trim().into())
}

/// Joins the totals of a card, which are as the shader left them.
fn joined(totals: &[u8], kernel: &Kernel) -> Result<Option<Number>> {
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
        (Kind::U64 | Kind::I64, true) => {
            Box::new(read(totals).map(i128::from_le_bytes).map(Number::Whole))
        }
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
    let Some(first) = numbers.next() else { return Ok(None) };
    numbers.try_fold(first, |total, next| total.join(next, kernel.join)).map(Some)
}
