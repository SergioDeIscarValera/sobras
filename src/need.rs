//! What a command takes from a machine: threads, memory and the graphics card.
//! It is seen while it runs, so that nobody has to say it.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Below this part of a thread, one more was only a moment.
const MOMENT: f64 = 0.25;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Need {
    /// Threads that it kept busy, on average.
    pub cores: f64,
    /// Bytes, at most.
    pub memory: u64,
    /// Whether it used the graphics card, which does not divide like threads do.
    pub card: bool,
}

impl Need {
    /// The threads to keep for it in a machine that has `all`.
    pub fn threads(&self, all: usize) -> usize {
        if self.card { all } else { ((self.cores - MOMENT).ceil() as usize).clamp(1, all.max(1)) }
    }

    /// The most that each of two needed.
    pub fn with(self, other: Self) -> Self {
        Self {
            cores: self.cores.max(other.cores),
            memory: self.memory.max(other.memory),
            card: self.card || other.card,
        }
    }
}

/// Memory that stays free for whoever uses the machine.
pub fn spare(total: u64) -> u64 {
    (total / 16).clamp(256 << 20, 1 << 30)
}

/// The memory that this program and its commands may use.
pub struct Memory {
    system: sysinfo::System,
    /// Where Linux keeps the limits of the service or container that this is in.
    limits: Vec<PathBuf>,
}

impl Memory {
    pub fn new() -> Option<Self> {
        let system = sysinfo::System::new().ok()?;
        let group = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        Some(Self { system, limits: limits(Path::new("/sys/fs/cgroup"), &group) })
    }

    /// All of it, and what a program could still take.
    pub fn read(&mut self) -> (u64, u64) {
        self.system.refresh_memory();
        let whole = (self.system.total_memory(), self.system.available_memory());
        let limits = self.limits.iter().filter_map(|folder| read_limit(folder));
        limits.fold(whole, |(total, left), limit| (total.min(limit.0), left.min(limit.1)))
    }
}

/// The folders that limit the memory of a group, which are its own and those above.
fn limits(root: &Path, group: &str) -> Vec<PathBuf> {
    let Some(own) = group.lines().find_map(|line| line.strip_prefix("0::/")) else {
        return Vec::new();
    };
    let own = root.join(own);
    let all = own.ancestors().take_while(|folder| folder.starts_with(root));
    all.filter(|folder| read_limit(folder).is_some()).map(Path::to_owned).collect()
}

/// The memory that a group may use, and what is left. The files that the system
/// keeps in memory count as used, but it lets them go.
fn read_limit(folder: &Path) -> Option<(u64, u64)> {
    let read = |name: &str| std::fs::read_to_string(folder.join(name)).ok();
    let number = |name: &str| read(name)?.trim().parse::<u64>().ok();
    let (most, used) = (number("memory.max")?, number("memory.current")?);
    let kept: u64 = read("memory.stat")?
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(name, _)| ["active_file", "inactive_file"].contains(name))
        .filter_map(|(_, bytes)| bytes.parse::<u64>().ok())
        .sum();
    Some((most, most.saturating_sub(used.saturating_sub(kept))))
}

/// What the commands of a group have used until now.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Spent {
    /// Seconds of processor.
    pub cpu: f64,
    pub memory: u64,
    pub card: bool,
}

impl Spent {
    /// What it needs, if it took these seconds.
    pub fn over(&self, seconds: f64) -> Need {
        let cores = if seconds > 0.0 { self.cpu / seconds } else { 0.0 };
        Need { cores, memory: self.memory, card: self.card }
    }
}

/// Adds up pieces until there is enough to tell what they need: systems count
/// the processor in steps of up to 16 ms, and a piece may take one.
#[derive(Default)]
pub struct Gauge {
    job: u64,
    seconds: f64,
    spent: Spent,
}

impl Gauge {
    /// Seconds that are enough.
    pub const ENOUGH: f64 = 0.25;

    pub fn add(&mut self, job: u64, spent: Spent, seconds: f64) -> Option<Need> {
        if self.job != job {
            *self = Self { job, ..Self::default() };
        }
        self.seconds += seconds;
        self.spent.cpu += spent.cpu;
        self.spent.memory = self.spent.memory.max(spent.memory);
        self.spent.card |= spent.card;
        (self.seconds >= Self::ENOUGH).then(|| std::mem::take(self).need())
    }

    fn need(self) -> Need {
        self.spent.over(self.seconds)
    }
}

/// What these groups of processes use now. It looks at every process of the
/// system, so it is not for each piece.
#[cfg(target_os = "linux")]
pub fn spent(groups: &[i32]) -> Vec<Spent> {
    let mut all = vec![Spent::default(); groups.len()];
    let Ok(processes) = std::fs::read_dir("/proc") else { return all };
    // SAFETY: it only returns numbers.
    let (tick, page) =
        unsafe { (libc::sysconf(libc::_SC_CLK_TCK) as f64, libc::sysconf(libc::_SC_PAGESIZE)) };
    for process in processes.flatten() {
        if !process.file_name().as_encoded_bytes()[0].is_ascii_digit() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(process.path().join("stat")) else { continue };
        let Some((of, ticks, pages)) = read_stat(&text) else { continue };
        let Some(at) = groups.iter().position(|group| *group == of) else { continue };
        let spent = &mut all[at];
        spent.cpu += ticks as f64 / tick;
        spent.memory += pages * page as u64;
        spent.card |= uses_card(&process.path().join("fd"));
    }
    all
}

/// The group of a process, the ticks that it and its dead children ran, and
/// its pages in memory. Its name may have spaces and brackets.
#[cfg(target_os = "linux")]
fn read_stat(text: &str) -> Option<(i32, u64, u64)> {
    let fields: Vec<&str> = text.rsplit_once(')')?.1.split_whitespace().collect();
    let number = |at: usize| fields.get(at)?.parse::<u64>().ok();
    let ticks = (11..15).map(number).sum::<Option<u64>>()?;
    Some((fields.get(2)?.parse().ok()?, ticks, number(21)?))
}

#[cfg(target_os = "linux")]
fn uses_card(open: &std::path::Path) -> bool {
    let Ok(open) = std::fs::read_dir(open) else { return false };
    open.flatten().filter_map(|file| std::fs::read_link(file.path()).ok()).any(|path| {
        let path = path.to_string_lossy();
        ["/dev/nvidia", "/dev/dri/render", "/dev/kfd"].iter().any(|card| path.starts_with(card))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_whole_threads_for_what_was_used() {
        let need = |cores| Need { cores, ..Default::default() };
        let threads = [0.0, 0.9, 1.2, 1.4, 7.8, 40.0].map(|cores| need(cores).threads(8));
        assert_eq!(threads, [1, 1, 1, 2, 8, 8]);
        assert_eq!(Need { card: true, ..need(1.0) }.threads(8), 8);
    }

    #[test]
    fn short_pieces_are_added_up_until_they_tell_something() {
        let mut gauge = Gauge::default();
        let spent = |cpu, memory| Spent { cpu, memory, card: false };
        // A clock that jumps: most say nothing, and one says too much.
        for piece in 0..24 {
            let cpu = if piece % 2 == 0 { 0.0 } else { 0.02 };
            assert_eq!(gauge.add(1, spent(cpu, piece), 0.01), None);
        }
        let need = gauge.add(1, spent(0.02, 5), 0.01).unwrap();
        assert_eq!((need.threads(8), need.memory), (1, 23));
        // Another job starts from nothing, and a long piece is enough.
        gauge.add(1, spent(9.0, 9), 0.1);
        let need = gauge.add(2, spent(8.0, 1), 2.0).unwrap();
        assert_eq!((need.threads(8), need.memory), (4, 1));
    }

    #[test]
    fn a_service_or_a_container_has_its_own_limits() {
        let folder = crate::identity::tests::Folder::new();
        let inner = folder.0.join("user/work");
        std::fs::create_dir_all(&inner).unwrap();
        let write = |folder: &Path, most: &str| {
            let stat = "anon 700\nactive_file 100\ninactive_file 50\nslab 9\n";
            for (name, text) in [("max", most), ("current", "900\n"), ("stat", stat)] {
                std::fs::write(folder.join(format!("memory.{name}")), text).unwrap();
            }
        };
        write(&inner, "max\n");
        write(&folder.0.join("user"), "1000\n");
        let found = limits(&folder.0, "0::/user/work\n");
        assert_eq!(found, [folder.0.join("user")]);
        assert_eq!(read_limit(&found[0]), Some((1000, 250)));
        // From inside a container, it is the root that has the limit.
        write(&folder.0, "2000\n");
        assert_eq!(limits(&folder.0, "0::/\n").len(), 1);
        assert_eq!(limits(&folder.0, "4:memory:/old\n").len(), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_a_process_with_a_strange_name() {
        let text = "7 (a) b (c) S 1 42 42 0 -1 4194304 1 2 3 4 10 20 30 40 20 0 1 0 99 1000 55 1";
        assert_eq!(read_stat(text), Some((42, 100, 55)));
        assert_eq!(read_stat("7 (short) S 1"), None);
    }
}
