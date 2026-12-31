mod cpu;
mod memory;

use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

use sysinfo::System;

use crate::Result;
use crate::report::{Machine, Report};

pub fn run() -> Result<Report> {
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
    })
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
