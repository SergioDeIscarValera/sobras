use std::hint::black_box;
use std::time::Duration;

use sysinfo::System;

use super::throughput;
use crate::report::Cpu;

const ROUNDS: u64 = 20_000;
/// Enough independent chains to fill two units with a latency of four or five.
const CHAINS: usize = 12;

struct Kernel {
    name: &'static str,
    lanes: u64,
    run: fn(),
}

impl Kernel {
    fn flops(&self) -> u64 {
        ROUNDS * CHAINS as u64 * self.lanes * 2
    }
}

/// The chains start apart, or the compiler would see that they are all the same.
fn seed(chain: usize) -> f32 {
    black_box(chain as f32)
}

#[cfg(target_arch = "x86_64")]
macro_rules! x86_kernel {
    ($name:ident, $features:literal, $set:ident, $fma:ident) => {
        #[target_feature(enable = $features)]
        fn $name() {
            use std::arch::x86_64::*;
            let factor = $set(black_box(0.999));
            let term = $set(black_box(0.001));
            let mut chains: [_; CHAINS] = std::array::from_fn(|chain| $set(seed(chain)));
            for _ in 0..ROUNDS {
                for chain in &mut chains {
                    *chain = $fma(*chain, factor, term);
                }
            }
            black_box(chains);
        }
    };
}

#[cfg(target_arch = "x86_64")]
x86_kernel!(avx512, "avx512f", _mm512_set1_ps, _mm512_fmadd_ps);
#[cfg(target_arch = "x86_64")]
x86_kernel!(avx2, "avx2,fma", _mm256_set1_ps, _mm256_fmadd_ps);

fn portable() {
    const LANES: usize = 4;
    let factor = black_box(0.999f32);
    let term = black_box(0.001f32);
    let mut chains: [[f32; LANES]; CHAINS] = std::array::from_fn(|chain| [seed(chain); LANES]);
    for _ in 0..ROUNDS {
        for lane in chains.as_flattened_mut() {
            *lane = if cfg!(target_arch = "aarch64") {
                lane.mul_add(factor, term)
            } else {
                *lane * factor + term
            };
        }
    }
    black_box(chains);
}

fn kernels() -> Vec<Kernel> {
    let mut kernels = Vec::new();
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx512f") {
            // SAFETY: the processor has just said that it has AVX-512F.
            kernels.push(Kernel { name: "avx512", lanes: 16, run: || unsafe { avx512() } });
        }
        if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
            // SAFETY: the processor has just said that it has AVX2 and FMA.
            kernels.push(Kernel { name: "avx2+fma", lanes: 8, run: || unsafe { avx2() } });
        }
    }
    kernels.push(Kernel { name: "portable", lanes: 4, run: portable });
    kernels
}

pub fn measure(system: &System, threads: usize) -> Cpu {
    let kernel = &kernels()[0];
    let gflops = |threads, seconds| {
        throughput(threads, Duration::from_secs(seconds), |_| {
            || {
                (kernel.run)();
                kernel.flops()
            }
        }) / 1e9
    };
    Cpu {
        model: system.cpus().first().map_or("unknown".into(), |cpu| cpu.brand().trim().into()),
        cores: System::physical_core_count().unwrap_or(threads),
        threads,
        simd: kernel.name.into(),
        single_gflops: gflops(1, 1),
        // Longer, so that a laptop shows what it holds and not its first burst.
        all_gflops: gflops(threads, 5),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kernel_of_this_processor_does_work() {
        for kernel in kernels() {
            let rate = throughput(1, Duration::from_millis(20), |_| {
                || {
                    (kernel.run)();
                    kernel.flops()
                }
            });
            // Above a few TFLOPS on one thread, the compiler removed the loop.
            assert!((1e6..5e12).contains(&rate), "{} did {rate} FLOPS", kernel.name);
        }
    }
}
