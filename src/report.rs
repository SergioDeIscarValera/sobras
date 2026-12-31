use std::fmt;

use serde::{Deserialize, Serialize};

pub const GIB: f64 = (1u64 << 30) as f64;

/// What one machine can do. Rates are in decimal units: 1 GB/s is 10^9 bytes.
#[derive(Serialize, Deserialize)]
pub struct Report {
    pub version: String,
    pub machine: Machine,
    /// How busy other programs kept the processor just before measuring.
    pub busy_percent: f32,
    pub cpu: Cpu,
    pub memory: Memory,
    pub disk: Option<Disk>,
    /// What could not be measured, and why.
    pub missing: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Machine {
    pub host: String,
    pub os: String,
    pub arch: String,
}

#[derive(Serialize, Deserialize)]
pub struct Cpu {
    pub model: String,
    pub cores: usize,
    pub threads: usize,
    /// The widest instructions the measurement could use.
    pub simd: String,
    pub single_gflops: f64,
    pub all_gflops: f64,
}

#[derive(Serialize, Deserialize)]
pub struct Memory {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub read_gb_s: f64,
}

#[derive(Serialize, Deserialize)]
pub struct Disk {
    pub write_gb_s: f64,
    pub read_gb_s: f64,
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let Self { machine, cpu, memory, .. } = self;
        writeln!(f, "machine   {}, {} {}", machine.host, machine.os, machine.arch)?;
        writeln!(
            f,
            "cpu       {}, {} cores, {} threads, {}",
            cpu.model, cpu.cores, cpu.threads, cpu.simd
        )?;
        writeln!(
            f,
            "          {:.0} GFLOPS, {:.0} on one thread",
            cpu.all_gflops, cpu.single_gflops
        )?;
        writeln!(
            f,
            "memory    {:.1} GiB, {:.1} free, read at {:.1} GB/s",
            memory.total_bytes as f64 / GIB,
            memory.available_bytes as f64 / GIB,
            memory.read_gb_s
        )?;
        if let Some(disk) = &self.disk {
            writeln!(
                f,
                "disk      write at {:.2} GB/s, read at {:.2} GB/s",
                disk.write_gb_s, disk.read_gb_s
            )?;
        }
        for missing in &self.missing {
            writeln!(f, "missing   {missing}")?;
        }
        if self.busy_percent > 10.0 {
            writeln!(
                f,
                "warning   other programs kept the processor {:.0} % busy: it can do more than this",
                self.busy_percent
            )?;
        }
        Ok(())
    }
}
