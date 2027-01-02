//! A model that fits in no single card, with its layers on the cards of several machines.
//! One of them, the first of the team, runs the llama.cpp server, and the others lend it
//! their card with the RPC server that comes with it, by the ports of `link`.
//!
//! For each token the layers work one after another, so what it takes is to read all of
//! them, each at the speed of the memory where it is, and to go to each machine and back.
//! More machines are more room, and never more speed than one where it fits.

use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::bench;
use crate::id::Key;
use crate::identity::home;
use crate::line::{Line, surprise};
use crate::link::{PORTS, SEAT};
use crate::need::Memory;
use crate::programs::{SOBRAS, VERSION};
use crate::protocol::{Outcome, Printed, Program};
use crate::share::LARGE;
use crate::store::{free, walk};
use crate::submit::{self, Order};

/// What `sobras` is called with to say what a machine can lend to a model.
pub const WEIGH: &str = "weigh";
/// The MiB that stay free in each card. By itself llama.cpp leaves 1024, and a model of 2.4 GiB
/// did not fit in a card of 4: it answered 3.5 questions a second, and with these 12.5.
pub const MARGIN: u64 = 512;
/// The MiB of each card that are not for layers: those, and the least that it works with.
pub const WORKING: u64 = MARGIN + 512;
/// The MiB of ordinary memory that stay free for the rest of the machine.
const SPARE: u64 = 2048;
/// Times that a token goes to each other machine and back, by what was seen.
const TRIPS: f64 = 2.0;
/// What it took to read and work, against only reading: 1.3 with 10 GB over two cards and a
/// memory, and the same with one.
const WORKS: f64 = 1.3;
/// How much faster several have to be to leave alone the best one.
const WORTH: f64 = 1.2;
const PINGS: usize = 7;
const PATIENCE: Duration = Duration::from_secs(20);
/// How long the machines may take to say what they lend.
const WEIGHING: Duration = Duration::from_secs(60);
/// The seconds to go to one that cannot be reached.
const FAR: f64 = 1e9;
const TRIES: usize = 4;
const AGAIN: Duration = Duration::from_secs(2);
/// Where the speeds of this machine are kept: to measure them takes seconds.
const SPEEDS: &str = "speeds.json";

/// What a machine can lend to a model.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Weighed {
    /// The version of its llama.cpp: two that differ may not understand each other.
    pub build: String,
    /// The MiB that are free in its cards, and in the machine.
    pub card: u64,
    pub memory: u64,
    /// Whether they are the same.
    pub shared: bool,
    /// GB/s that each one reads.
    pub card_speed: f64,
    pub memory_speed: f64,
    /// Seconds to go to each of the others and back.
    pub trips: Vec<f64>,
    /// The MiB that are free where it keeps the files of the jobs, and its large files there.
    pub disk: u64,
    pub files: Vec<u64>,
}

/// What a model takes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Load {
    /// The MiB of its files, and of the largest one.
    pub size: u64,
    pub largest: u64,
    /// The part of them that is read for each token. Of one with experts it is small.
    pub active: f64,
}

/// Which machines open a model together, the one that answers first, and what one token
/// takes at least.
#[derive(Debug, PartialEq)]
pub struct Team {
    pub seats: Vec<usize>,
    pub seconds: f64,
}

/// What to do with a model.
#[derive(Debug, PartialEq)]
pub enum Plan {
    /// It fits in the card of this one, and maybe in those of others.
    Fits,
    /// It fits nowhere, but this one alone is faster than several, if any could.
    Alone(usize, f64, Option<Team>),
    /// Several do better than the best alone, if any could.
    Together(Team, Option<(usize, f64)>),
    /// Nobody can.
    Nobody,
}

impl Load {
    fn seconds(&self, size: u64, speed: f64) -> f64 {
        WORKS * size as f64 * self.active * (1 << 20) as f64 / (speed.max(0.1) * 1e9)
    }

    /// What a token takes in one machine with some of it in its card and the rest, if it
    /// fits, in its memory.
    fn here(&self, one: &Weighed, size: u64) -> Option<f64> {
        let card = one.card.saturating_sub(WORKING).min(size);
        let rest = size - card;
        let room = if one.shared { one.memory.saturating_sub(one.card) } else { one.memory };
        let fits = rest == 0 || rest + SPARE <= room;
        let seconds = self.seconds(card, one.card_speed) + self.seconds(rest, one.memory_speed);
        fits.then_some(seconds)
    }

    /// Whether this one may have the files, and answer.
    fn leads(&self, one: &Weighed) -> bool {
        // One of that size is this one, or nearly always.
        let has = self.largest > 0 && one.files.contains(&self.largest);
        !one.build.is_empty() && (has || self.size + SPARE <= one.disk)
    }

    /// Whether this one can open it with nobody else.
    fn opens(&self, one: &Weighed) -> bool {
        self.leads(one) && self.here(one, self.size).is_some()
    }

    /// The best team with this one at the head.
    fn team(&self, all: &[Weighed], head: usize) -> Option<Team> {
        let lead = &all[head];
        let lends = |at: usize| all[at].card.saturating_sub(WORKING);
        let costs = |at: usize, size: u64| {
            let trip = lead.trips.get(at).copied().unwrap_or(f64::INFINITY);
            self.seconds(size, all[at].card_speed) + TRIPS * trip
        };
        let mut others: Vec<usize> = (0..all.len())
            .filter(|&at| at != head && lends(at) > 0 && all[at].build == lead.build)
            .collect();
        // First the ones that take the least for each MiB that they lend.
        let price = |at: &usize| costs(*at, lends(*at)) / lends(*at) as f64;
        others.sort_by(|one, other| price(one).total_cmp(&price(other)));
        let (mut left, mut spent) = (self.size, 0.0);
        let mut seats = vec![head];
        let mut best: Option<Team> = None;
        for at in others {
            // What the head has is for it.
            let takes = lends(at).min(left.saturating_sub(lends(head)));
            if takes == 0 {
                break;
            }
            spent += costs(at, takes);
            left -= takes;
            seats.push(at);
            if let Some(here) = self.here(lead, left) {
                let seconds = here + spent;
                if best.as_ref().is_none_or(|best| seconds < best.seconds) {
                    best = Some(Team { seats: seats.clone(), seconds });
                }
            }
        }
        best
    }

    /// Who opens it.
    pub fn plan(&self, all: &[Weighed]) -> Plan {
        if all.iter().any(|one| self.opens(one) && one.card.saturating_sub(WORKING) >= self.size) {
            return Plan::Fits;
        }
        let alone =
            all.iter().enumerate().filter_map(|(at, one)| Some((at, self.here(one, self.size)?)));
        let alone = alone.filter(|(at, _)| self.leads(&all[*at]));
        let alone = alone.min_by(|one, other| one.1.total_cmp(&other.1));
        let heads = (0..all.len()).filter(|head| self.leads(&all[*head]));
        let teams = heads.filter_map(|head| self.team(all, head));
        let team = teams.min_by(|one, other| one.seconds.total_cmp(&other.seconds));
        match (alone, team) {
            (Some((at, seconds)), Some(team)) if team.seconds * WORTH > seconds => {
                Plan::Alone(at, seconds, Some(team))
            }
            (alone, Some(team)) => Plan::Together(team, alone),
            (Some((at, seconds)), None) => Plan::Alone(at, seconds, None),
            (None, None) => Plan::Nobody,
        }
    }
}

/// Reads what it needs of a file in GGUF, and no more.
struct Gguf<R>(R);

impl<R: Read> Gguf<R> {
    fn bytes<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        self.0.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    fn short(&mut self) -> Result<u32> {
        self.bytes().map(u32::from_le_bytes)
    }

    fn long(&mut self) -> Result<u64> {
        self.bytes().map(u64::from_le_bytes)
    }

    fn skip(&mut self, count: u64) -> Result<()> {
        let skipped = std::io::copy(&mut (&mut self.0).take(count), &mut std::io::sink())?;
        if skipped == count { Ok(()) } else { Err("it is cut".into()) }
    }

    fn text(&mut self) -> Result<String> {
        let length = self.long()?;
        if length > 1 << 16 {
            return Err("a name is too long".into());
        }
        let mut text = vec![0; length as usize];
        self.0.read_exact(&mut text)?;
        Ok(String::from_utf8_lossy(&text).into_owned())
    }

    /// The bytes of a value of this kind, if they are always the same.
    fn width(kind: u32) -> Option<u64> {
        match kind {
            0 | 1 | 7 => Some(1),
            2 | 3 => Some(2),
            4..=6 => Some(4),
            10..=12 => Some(8),
            _ => None,
        }
    }

    /// A value, if it is a number without sign of 32 bits, as those of the experts are.
    fn value(&mut self, kind: u32) -> Result<Option<u32>> {
        match (kind, Self::width(kind)) {
            (4, _) => return self.short().map(Some),
            (_, Some(width)) => self.skip(width)?,
            (8, _) => {
                let length = self.long()?;
                self.skip(length)?;
            }
            (9, _) => {
                let (kind, count) = (self.short()?, self.long()?);
                match Self::width(kind) {
                    Some(width) => {
                        self.skip(count.checked_mul(width).ok_or("a list is too long")?)?;
                    }
                    None if kind == 8 => {
                        for _ in 0..count {
                            let length = self.long()?;
                            self.skip(length)?;
                        }
                    }
                    None => return Err("it has a list of lists".into()),
                }
            }
            _ => return Err("it has a value of an unknown kind".into()),
        }
        Ok(None)
    }
}

/// The part of a model that is read for each token: of the experts, those that it uses, and
/// of the table of words one row, if it is not also the one that writes them.
fn active(path: &Path) -> Result<f64> {
    let file = File::open(path)?;
    let whole = file.metadata()?.len();
    let mut file = Gguf(BufReader::new(file));
    if &file.bytes::<4>()? != b"GGUF" || file.short()? < 2 {
        return Err("it is not GGUF".into());
    }
    let (tensors, values) = (file.long()?, file.long()?);
    let (mut experts, mut used) = (None, None);
    for _ in 0..values {
        let (name, kind) = (file.text()?, file.short()?);
        let value = file.value(kind)?;
        if name.ends_with(".expert_count") {
            experts = value;
        } else if name.ends_with(".expert_used_count") {
            used = value;
        }
    }
    let mut places = Vec::new();
    for _ in 0..tensors {
        let name = file.text()?;
        let sides = u64::from(file.short()?);
        file.skip(sides * 8 + 4)?;
        places.push((file.long()?, name));
    }
    let start = file.0.stream_position()?;
    places.sort_unstable();
    let ends = places.iter().skip(1).map(|(at, _)| *at);
    let ends: Vec<u64> = ends.chain([whole.saturating_sub(start)]).collect();
    let writes = places.iter().any(|(_, name)| name == "output.weight");
    let share = match (used, experts) {
        (Some(used), Some(experts)) if experts > 0 => f64::from(used) / f64::from(experts),
        _ => 1.0,
    };
    let (mut read, mut all) = (0.0, 0.0);
    for ((at, name), end) in places.iter().zip(ends) {
        let size = end.saturating_sub(*at) as f64;
        all += size;
        read += match name {
            name if name.contains("_exps") => size * share,
            name if name == "token_embd.weight" && writes => 0.0,
            _ => size,
        };
    }
    Ok(if all > 0.0 { read / all } else { 1.0 })
}

/// What a model takes, which may be a folder. Of its largest file it looks at what it reads.
fn load(model: &Path) -> Result<Load> {
    let files = if model.is_dir() {
        walk(model, true)?.into_iter().map(|(_, path)| path).collect()
    } else {
        vec![model.to_owned()]
    };
    let sizes = files.iter().map(|path| Ok(fs::metadata(path)?.len()));
    let sizes: Vec<u64> = sizes.collect::<Result<_>>()?;
    let largest = files.iter().zip(&sizes).max_by_key(|(_, size)| **size);
    // Who opens it says better what is wrong with it.
    let active = largest.and_then(|(path, _)| active(path).ok()).unwrap_or(1.0);
    let largest = sizes.iter().max().copied().unwrap_or(0) >> 20;
    Ok(Load { size: sizes.iter().sum::<u64>() >> 20, largest, active })
}

/// The file of the program that lends a card, next to the server of llama.cpp.
pub fn lender(server: &str) -> PathBuf {
    let name = |name: &str| format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let Some(folder) = Path::new(server).parent().filter(|folder| !folder.as_os_str().is_empty())
    else {
        return name("ggml-rpc-server").into();
    };
    // Its name until the middle of 2026.
    let old = folder.join(name("rpc-server"));
    let new = folder.join(name("ggml-rpc-server"));
    if !new.exists() && old.exists() { old } else { new }
}

/// The ports of this team and the place of this machine in it, if it is in one.
pub fn seat() -> Option<(usize, Vec<u16>)> {
    let seat = std::env::var(SEAT).ok()?.parse().ok()?;
    let ports = std::env::var(PORTS).ok()?;
    let ports: Vec<u16> = ports.split(',').map_while(|port| port.parse().ok()).collect();
    (seat < ports.len()).then_some((seat, ports))
}

/// Where a machine keeps the layers that it was given of a model, so that they travel once.
/// Those of other models are removed.
pub fn kept(model: &Path) -> Result<PathBuf> {
    let all = home()?.join("layers");
    let mine = all.join(model.file_name().ok_or("the model has no name")?);
    for other in fs::read_dir(&all).into_iter().flatten().flatten() {
        if other.path() != mine {
            fs::remove_dir_all(other.path())?;
        }
    }
    fs::create_dir_all(&mine)?;
    Ok(mine)
}

#[derive(Serialize, Deserialize)]
struct Speeds {
    /// The cards that there were.
    cards: String,
    shared: bool,
    card: f64,
    memory: f64,
}

/// The speeds of this machine, measured the first time.
fn speeds(cards: &str) -> Result<Speeds> {
    let path = home()?.join(SPEEDS);
    let known = fs::read(&path).ok().and_then(|text| serde_json::from_slice::<Speeds>(&text).ok());
    if let Some(known) = known.filter(|known| known.cards == cards) {
        return Ok(known);
    }
    let (card, shared, memory) = bench::speeds()?;
    let speeds = Speeds { cards: cards.into(), shared, card, memory };
    // The next time it would only be measured again.
    let _ = fs::write(path, serde_json::to_vec(&speeds)?);
    Ok(speeds)
}

/// Seconds to go to each of the others and back. All of them do it at once.
fn trips(seat: usize, ports: &[u16]) -> Result<Vec<f64>> {
    let door = TcpListener::bind((Ipv4Addr::LOCALHOST, ports[seat]))?;
    let (ended, ends) = channel();
    for _ in 1..ports.len() {
        let (door, ended) = (door.try_clone()?, ended.clone());
        thread::spawn(move || {
            let echo = || {
                let (mut socket, _) = door.accept()?;
                socket.set_nodelay(true)?;
                let mut byte = [0];
                while socket.read(&mut byte)? > 0 {
                    socket.write_all(&byte)?;
                }
                std::io::Result::Ok(())
            };
            let _ = ended.send(echo());
        });
    }
    let ask = |port: u16| -> Result<f64> {
        let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
        socket.set_nodelay(true)?;
        socket.set_read_timeout(Some(PATIENCE))?;
        let mut times = Vec::new();
        for _ in 0..PINGS {
            let start = Instant::now();
            socket.write_all(&[1])?;
            socket.read_exact(&mut [0])?;
            times.push(start.elapsed().as_secs_f64());
        }
        // The first one waits for the connection between the machines.
        times.remove(0);
        times.sort_by(f64::total_cmp);
        Ok(times[times.len() / 2])
    };
    let trips: Vec<f64> = thread::scope(|scope| {
        let ask = &ask;
        let all: Vec<_> = ports
            .iter()
            .enumerate()
            .map(|(at, port)| scope.spawn(move || if at == seat { Ok(0.0) } else { ask(*port) }))
            .collect();
        let each = all.into_iter().map(|one| one.join().expect("it does not panic"));
        // One that cannot be reached is as good as one that is infinitely far, but JSON has
        // no such number.
        each.map(|trip| trip.unwrap_or(FAR)).collect()
    });
    // The others may not have ended. One that is out of reach does not come here either.
    let near = trips.iter().filter(|trip| **trip < FAR).count();
    (1..near).for_each(|_| drop(ends.recv_timeout(PATIENCE)));
    Ok(trips)
}

/// The MiB that are free where the files of the jobs are, and those of each large one.
fn disk() -> Result<(u64, Vec<u64>)> {
    let files = home()?.join("files");
    let sizes = fs::read_dir(&files).into_iter().flatten().flatten();
    let sizes = sizes.filter_map(|file| Some(file.metadata().ok()?.len()));
    let large = sizes.filter(|size| *size >= LARGE).map(|size| size >> 20).collect();
    // Where nobody knows, it is tried.
    Ok((free(&files).unwrap_or(u64::MAX) >> 20, large))
}

/// Says what this machine can lend, and how far the others are.
pub fn weigh(build: String, cards: &str, free: Option<u64>) -> Result<()> {
    let (seat, ports) = seat().ok_or("it is not in a team")?;
    let trips = trips(seat, &ports)?;
    // Not at the same time: it would make the trips longer.
    let speeds = speeds(cards)?;
    let memory = Memory::new().map_or(0, |mut memory| memory.read().1 >> 20);
    let (disk, files) = disk()?;
    let weighed = Weighed {
        build,
        card: free.unwrap_or(0),
        memory,
        shared: speeds.shared,
        card_speed: speeds.card,
        memory_speed: speeds.memory,
        trips,
        disk,
        files,
    };
    println!("{}", serde_json::to_string(&weighed)?);
    Ok(())
}

/// What each machine that has nothing in hand can lend, with its name.
pub type Able = Vec<(Key, String, Weighed)>;

fn ask_all(line: &Line, hosts: &[String]) -> Result<Able> {
    let mut order = Order {
        command: vec![SOBRAS.into(), WEIGH.into()],
        hosts: hosts.to_vec(),
        program: Some(Program { name: SOBRAS.into(), version: VERSION.into() }),
        ..Order::default()
    };
    let able = submit::able(line, &order)?;
    if able.len() < 2 {
        return Ok(Vec::new());
    }
    order.items = able.iter().map(|_| "").collect();
    order.team = able.iter().map(|(key, _)| *key).collect();
    let mut all = Vec::new();
    for finished in submit::ask_all(line, order, WEIGHING)? {
        let text = match finished.result? {
            Outcome::Ended { code: 0, output: Printed::Text(text), .. } => text,
            Outcome::Ended { errors: Printed::Text(why), .. } => return Err(why.trim().into()),
            _ => return Err(surprise()),
        };
        all.push((finished.index, serde_json::from_str(text.trim())?));
    }
    all.sort_by_key(|(at, _)| *at);
    let all = all.into_iter().zip(able);
    Ok(all.map(|((_, weighed), (key, machine))| (key, machine.host, weighed)).collect())
}

/// Who has to open a model.
pub enum Who {
    /// Each one on its own: these, or any if it says none.
    Each(Vec<String>),
    /// All of these together, with the one that answers at their head.
    Team(Vec<Key>),
}

/// Asks these machines what they can lend, or all of them if there are none. Nobody is there if
/// they do not say it.
pub fn able(line: &Line, hosts: &[String]) -> Able {
    let mut tries = 0;
    loop {
        tries += 1;
        match ask_all(line, hosts) {
            Ok(able) => break able,
            // One that went away or has just come back may take a moment.
            Err(_) if tries < TRIES => thread::sleep(AGAIN),
            Err(error) => {
                eprintln!("nobody knows what the machines can lend: {error}");
                break Vec::new();
            }
        }
    }
}

/// Says who has to open a model, of these machines or of any if there are none.
pub fn place(model: &Path, hosts: &[String], able: &Able) -> Result<Who> {
    if able.is_empty() {
        return Ok(Who::Each(hosts.to_vec()));
    }
    let all: Vec<Weighed> = able.iter().map(|(.., weighed)| weighed.clone()).collect();
    let load = load(model)?;
    let name = |at: &usize| able[*at].1.as_str();
    let speed = |seconds: f64| format!("{:.1} tokens a second", 1.0 / seconds);
    let called = model.file_name().unwrap_or_default().to_string_lossy();
    let about =
        format!("{called} takes {:.1} GiB, and no card has room for it", load.size as f64 / 1024.0);
    let plan = load.plan(&all);
    match &plan {
        Plan::Fits => {}
        Plan::Alone(one, seconds, team) => {
            eprintln!("{about}: each machine opens it with a part in its memory");
            eprintln!("  the best is {}, with about {}", name(one), speed(*seconds));
            if let Some(team) = team {
                let names: Vec<_> = team.seats.iter().map(name).collect();
                eprintln!("  {} together: about {}", names.join(", "), speed(team.seconds));
            }
        }
        Plan::Together(team, alone) => {
            let names: Vec<_> = team.seats.iter().map(name).collect();
            eprintln!("{about}: {} open it together", names.join(", "));
            eprintln!("  for one question, about {}", speed(team.seconds));
            if let Some((one, seconds)) = alone {
                eprintln!(
                    "  {} alone, with a part in its memory: about {}",
                    name(one),
                    speed(*seconds)
                );
            }
        }
        Plan::Nobody => {
            let lent: u64 = all.iter().map(|one| one.card.saturating_sub(WORKING)).sum();
            eprintln!("{about}, nor all together: they lend {:.1} GiB", lent as f64 / 1024.0);
        }
    }
    if let Plan::Together(team, _) = plan {
        return Ok(Who::Team(team.seats.iter().map(|at| able[*at].0).collect()));
    }
    let (can, cannot): (Vec<_>, Vec<_>) = able.iter().partition(|(.., one)| load.opens(one));
    if can.is_empty() || cannot.is_empty() {
        return Ok(Who::Each(hosts.to_vec()));
    }
    let names = |all: Vec<&(Key, String, Weighed)>| -> Vec<String> {
        all.into_iter().map(|(_, host, _)| host.clone()).collect()
    };
    let without = names(cannot).join(", ");
    eprintln!("{called} goes without {without}: not enough memory or disk");
    Ok(Who::Each(names(can)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::tests::Folder;

    fn laptop(card: u64, trips: &[f64]) -> Weighed {
        Weighed {
            build: "1".into(),
            card,
            memory: 24_000,
            shared: false,
            card_speed: 250.0,
            memory_speed: 50.0,
            trips: trips.to_vec(),
            disk: 100_000,
            files: Vec::new(),
        }
    }

    const DENSE: Load = Load { size: 19_000, largest: 19_000, active: 1.0 };

    #[test]
    fn layers_go_to_as_many_cards_as_it_takes() {
        let near = |card| laptop(card, &[0.0005; 4]);
        let four = [near(5_600), near(7_100), near(7_100), near(7_100)];
        let Plan::Together(team, Some((_, alone))) = DENSE.plan(&four) else { panic!() };
        // Three cards of 8 GB give 18 GB, so the small one takes the rest.
        assert_eq!(team.seats.len(), 4);
        assert!(team.seconds < alone / 2.0, "{} {alone}", team.seconds);
        // With a smaller one, no more than those that it needs.
        let Plan::Together(team, _) = (Load { size: 11_000, ..DENSE }).plan(&four) else {
            panic!()
        };
        assert_eq!(team.seats.len(), 2);
        assert!(!team.seats.contains(&0));
        assert_eq!((Load { size: 6_000, ..DENSE }).plan(&four), Plan::Fits);
    }

    #[test]
    fn far_machines_leave_alone_the_one_that_does_better() {
        let far = |card| laptop(card, &[0.1; 3]);
        let plan = DENSE.plan(&[far(7_600), far(7_600), far(7_600)]);
        assert!(matches!(plan, Plan::Alone(_, _, Some(_))), "{plan:?}");
        // Unless nobody can alone.
        let poor = |card| Weighed { memory: 4_000, ..far(card) };
        let plan = DENSE.plan(&[poor(7_600), poor(7_600), poor(7_600)]);
        assert!(matches!(&plan, Plan::Together(team, None) if team.seats.len() == 3), "{plan:?}");
        assert_eq!(DENSE.plan(&[poor(7_600), poor(7_600)]), Plan::Nobody);
    }

    #[test]
    fn one_with_experts_reads_little_for_each_token() {
        let at = |card| laptop(card, &[0.02; 3]);
        let three = [at(7_600), at(7_600), at(7_600)];
        assert!(matches!(DENSE.plan(&three), Plan::Together(..)));
        // What is in the ordinary memory matters less than 20 ms to each of the others.
        assert!(matches!((Load { active: 0.1, ..DENSE }).plan(&three), Plan::Alone(..)));
    }

    #[test]
    fn only_who_has_disk_for_it_gets_it() {
        let small =
            |disk, file| Weighed { disk, files: vec![1_700, file], ..laptop(7_600, &[0.0005; 2]) };
        let all = [small(8_000, 1_800), small(8_000, 19_000), small(50_000, 0)];
        assert_eq!(all.each_ref().map(|one| DENSE.opens(one)), [false, true, true]);
        // It may lend its card all the same.
        let Plan::Together(team, _) = (Load { size: 11_000, ..DENSE }).plan(&all[..2]) else {
            panic!()
        };
        assert_eq!(team.seats, [1, 0]);
        let short = Weighed { memory: 9_000, ..small(50_000, 0) };
        assert!(!DENSE.opens(&short));
    }

    #[test]
    fn two_versions_are_not_mixed() {
        let near = |build: &str| Weighed { build: build.into(), ..laptop(7_600, &[0.0005; 3]) };
        let plan = (Load { size: 11_000, ..DENSE }).plan(&[near("1"), near("2"), near("1")]);
        let Plan::Together(team, _) = plan else { panic!("{plan:?}") };
        assert!(!team.seats.contains(&1));
    }

    /// A file with two experts of four, and a table of words that is not the one that writes.
    #[test]
    fn reads_which_part_of_a_model_works() {
        let text = |text: &str| [&(text.len() as u64).to_le_bytes()[..], text.as_bytes()].concat();
        let mut file = [&b"GGUF"[..], &3u32.to_le_bytes(), &4u64.to_le_bytes()].concat();
        file.extend(4u64.to_le_bytes());
        for (name, count) in [("a.expert_count", 4u32), ("a.expert_used_count", 2)] {
            file.extend([&text(name)[..], &4u32.to_le_bytes(), &count.to_le_bytes()].concat());
        }
        let words = [text("one"), text("two")].concat();
        file.extend([&text("words")[..], &9u32.to_le_bytes(), &8u32.to_le_bytes()].concat());
        file.extend([&2u64.to_le_bytes()[..], &words].concat());
        file.extend([&text("name")[..], &8u32.to_le_bytes(), &text("x")].concat());
        let parts = ["blk.0.ffn_up_exps", "blk.0.attn", "output", "token_embd"];
        for (at, part) in parts.into_iter().enumerate() {
            let name = text(&format!("{part}.weight"));
            file.extend([&name[..], &1u32.to_le_bytes(), &100u64.to_le_bytes()].concat());
            file.extend([&0u32.to_le_bytes()[..], &(at as u64 * 400).to_le_bytes()].concat());
        }
        file.extend([0; 1600]);
        let folder = Folder::new();
        let path = folder.0.join("model.gguf");
        fs::write(&path, &file).unwrap();
        // Of four parts that are the same, none of one, half of another and two whole.
        assert_eq!(active(&path).unwrap(), 2.5 / 4.0);
        fs::write(&path, &file[..60]).unwrap();
        assert!(active(&path).is_err());
        assert_eq!(load(&path).unwrap(), Load { size: 0, largest: 0, active: 1.0 });
    }
}
