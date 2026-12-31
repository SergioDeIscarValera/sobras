use std::fmt;

use serde::{Deserialize, Serialize};

pub const GIB: f64 = (1u64 << 30) as f64;

/// Above this, in percent, other programs spoil the measurement.
pub const BUSY: f32 = 10.0;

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
    pub link: Option<Link>,
    pub gpus: Vec<Gpu>,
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

/// The network from this machine to another. Up is from this one to the peer.
#[derive(Serialize, Deserialize)]
pub struct Link {
    pub peer: String,
    pub round_trip_ms: f64,
    /// One round trip in twenty is slower than this.
    pub slow_round_trip_ms: f64,
    pub up_mb_s: f64,
    pub down_mb_s: f64,
}

#[derive(Serialize, Deserialize)]
pub struct Gpu {
    pub name: String,
    /// Integrated ones share the memory, and its speed, with the processor.
    pub kind: String,
    pub driver: String,
    pub memory_bytes: u64,
    pub gflops: f64,
    pub read_gb_s: f64,
    /// Can compute with 16-bit floats.
    pub half_floats: bool,
    /// Has units for multiplying matrices, open to Vulkan.
    pub matrix_units: bool,
}

impl Gpu {
    pub fn is_discrete(&self) -> bool {
        self.kind == "discrete"
    }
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
        if let Some(link) = &self.link {
            writeln!(
                f,
                "network   up {:.1} MB/s, down {:.1} MB/s, round trip {:.2} ms, 1 in 20 over {:.2} ms",
                link.up_mb_s, link.down_mb_s, link.round_trip_ms, link.slow_round_trip_ms
            )?;
        }
        for gpu in &self.gpus {
            writeln!(f, "graphics  {}, {}, {}", gpu.name, gpu.kind, gpu.driver)?;
            writeln!(
                f,
                "          {:.0} GFLOPS, {:.1} GiB, read at {:.1} GB/s{}{}",
                gpu.gflops,
                gpu.memory_bytes as f64 / GIB,
                gpu.read_gb_s,
                if gpu.half_floats { ", half floats" } else { "" },
                if gpu.matrix_units { ", matrix units" } else { "" }
            )?;
        }
        for missing in &self.missing {
            writeln!(f, "missing   {missing}")?;
        }
        if self.busy_percent > BUSY {
            writeln!(
                f,
                "warning   other programs kept the processor {:.0} % busy: it can do more than this",
                self.busy_percent
            )?;
        }
        Ok(())
    }
}
