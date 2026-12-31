use std::hint::black_box;
use std::time::Duration;

use sysinfo::System;

use super::throughput;
use crate::report::Memory;

/// Larger than the cache of any processor this is meant for.
const BUFFER: u64 = 1 << 30;

pub fn measure(system: &System, threads: usize) -> Memory {
    let available = system.available_memory();
    let words = (BUFFER.min(available / 4) / 8) as usize / threads;
    let read = throughput(threads, Duration::from_secs(2), |index| {
        // Written, not zeroed: the system backs untouched zeros with one page.
        let buffer = vec![index as u64 + 1; words];
        move || {
            let sum = black_box(&buffer).iter().fold(0u64, |sum, word| sum.wrapping_add(*word));
            black_box(sum);
            buffer.len() as u64 * 8
        }
    });
    Memory { total_bytes: system.total_memory(), available_bytes: available, read_gb_s: read / 1e9 }
}
