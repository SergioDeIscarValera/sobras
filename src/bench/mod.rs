mod cpu;
mod disk;
pub mod gpu;
mod memory;
pub mod net;

use std::path::Path;
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

use sysinfo::System;

use crate::Result;
use crate::report::{Machine, Report};

pub fn run(folder: &Path, peer: Option<&str>) -> Result<Report> {
    let mut system = System::new()?;
    system.refresh_memory();
    system.refresh_cpu_all();
    thread::sleep(Duration::from_secs(1));
    system.refresh_cpu_all();
    let busy_percent = system.global_cpu_usage();
    let threads = thread::available_parallelism().map_or(1, |n| n.get());

    eprintln!("measuring the processor");
    let cpu = cpu::measure(&system, threads);
    eprintln!("measuring the memory");
    let memory = memory::measure(&system, threads);
    eprintln!("measuring the disk");
    let mut missing = Vec::new();
    let disk = keep("disk", disk::measure(folder), &mut missing);
    let link = peer.and_then(|peer| {
        eprintln!("measuring the network to {peer}");
        keep("network", net::measure(peer), &mut missing)
    });
    eprintln!("measuring the graphics");
    let gpus = gpu::measure(&mut missing);

    Ok(Report {
        version: env!("CARGO_PKG_VERSION").into(),
        machine: Machine {
            host: System::host_name().unwrap_or_else(|_| "unknown".into()),
            os: System::long_os_version().unwrap_or_else(|_| std::env::consts::OS.into()),
            arch: std::env::consts::ARCH.into(),
        },
        busy_percent,
        cpu,
        memory,
        disk,
        link,
        gpus,
        missing,
    })
}

/// GB/s that the best card reads, whether its memory is that of the machine, and GB/s that
/// this reads.
pub fn speeds() -> Result<(f64, bool, f64)> {
    let mut system = System::new()?;
    system.refresh_memory();
    let threads = thread::available_parallelism().map_or(1, |n| n.get());
    let memory = memory::measure(&system, threads).read_gb_s;
    let cards = gpu::measure(&mut Vec::new());
    let best = cards.iter().max_by(|one, other| {
        let speed = |card: &crate::report::Gpu| (card.is_discrete(), card.read_gb_s);
        speed(one).partial_cmp(&speed(other)).unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(best.map_or((memory, true, memory), |best| (best.read_gb_s, !best.is_discrete(), memory)))
}

/// A part that fails is a line in the report, not the end of it.
fn keep<T>(part: &str, measured: Result<T>, missing: &mut Vec<String>) -> Option<T> {
    measured.map_err(|error| missing.push(format!("{part}: {error}"))).ok()
}

/// Runs a worker on each thread at once and adds up their units per second.
/// `prepare` makes the worker, outside the clock.
fn throughput<W: FnMut() -> u64>(
    threads: usize,
    duration: Duration,
    prepare: impl Fn(usize) -> W + Sync,
) -> f64 {
    let barrier = Barrier::new(threads);
    let one = |index| {
        let mut work = prepare(index);
        barrier.wait();
        let start = Instant::now();
        let mut units = 0;
        while start.elapsed() < duration {
            units += work();
        }
        units as f64 / start.elapsed().as_secs_f64()
    };
    thread::scope(|scope| {
        let one = &one;
        let workers: Vec<_> = (0..threads).map(|index| scope.spawn(move || one(index))).collect();
        workers.into_iter().map(|worker| worker.join().expect("a worker panicked")).sum()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throughput_adds_up_the_threads() {
        let nap = Duration::from_millis(10);
        let rate = |threads| {
            throughput(threads, Duration::from_millis(200), |_| {
                || {
                    thread::sleep(nap);
                    1
                }
            })
        };
        let ratio = rate(4) / rate(1);
        assert!((2.5..6.0).contains(&ratio), "four threads did {ratio} times the work of one");
    }
}
