use std::path::PathBuf;

use crate::Result;
use crate::report::{BUSY, GIB, Gpu, Report};

struct Row {
    host: String,
    /// CPU GFLOPS, memory GB/s, graphics GFLOPS, GiB that belong to a card.
    figures: [f64; 4],
}

impl Row {
    fn of(report: &Report) -> Self {
        // Not `sum`, which gives -0 to a machine with no card.
        let add = |of: fn(&Gpu) -> f64| report.gpus.iter().fold(0.0, |sum, gpu| sum + of(gpu));
        Self {
            host: report.machine.host.clone(),
            figures: [
                report.cpu.all_gflops,
                report.memory.read_gb_s,
                add(|gpu| gpu.gflops),
                add(|gpu| if gpu.is_discrete() { gpu.memory_bytes as f64 / GIB } else { 0.0 }),
            ],
        }
    }

    fn total(rows: &[Self]) -> Self {
        let sum = |column: usize| rows.iter().map(|row| row.figures[column]).sum();
        Self { host: "together".into(), figures: std::array::from_fn(sum) }
    }
}

fn table(reports: &[Report]) -> String {
    let mut rows: Vec<Row> = reports.iter().map(Row::of).collect();
    rows.sort_by(|a, b| (b.figures[2] + b.figures[0]).total_cmp(&(a.figures[2] + a.figures[0])));
    rows.push(Row::total(&rows));
    let width = rows.iter().map(|row| row.host.chars().count()).max().unwrap_or(0);
    let mut text = format!(
        "{:width$}  {:>10}  {:>11}  {:>10}  {:>12}\n",
        "", "cpu GFLOPS", "memory GB/s", "gpu GFLOPS", "card memory"
    );
    for Row { host, figures: [cpu, memory, gpu, gpu_memory] } in &rows {
        text += &format!(
            "{host:width$}  {cpu:>10.0}  {memory:>11.1}  {gpu:>10.0}  {gpu_memory:>8.1} GiB\n"
        );
    }
    text
}

pub fn run(paths: &[PathBuf]) -> Result<()> {
    let read = |path: &PathBuf| -> Result<Report> {
        let explain = |error: &dyn std::fmt::Display| format!("{}: {error}", path.display());
        let text = std::fs::read_to_string(path).map_err(|error| explain(&error))?;
        Ok(serde_json::from_str(&text).map_err(|error| explain(&error))?)
    };
    let reports = paths.iter().map(read).collect::<Result<Vec<_>>>()?;
    print!("{}", table(&reports));
    println!(
        "\nThe last line is the ceiling: work that splits perfectly, on a network that costs nothing."
    );
    for report in &reports {
        if report.busy_percent > BUSY {
            println!("{} was busy when it was measured: it can do more.", report.machine.host);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{Cpu, Machine, Memory};

    fn report(host: &str, cpu: f64, gpus: &[f64]) -> Report {
        let gpu = |&gflops: &f64| Gpu {
            name: "card".into(),
            kind: "discrete".into(),
            driver: "driver".into(),
            memory_bytes: 8 << 30,
            gflops,
            read_gb_s: 200.0,
            half_floats: true,
            matrix_units: false,
        };
        Report {
            version: "0".into(),
            machine: Machine { host: host.into(), os: "os".into(), arch: "arch".into() },
            busy_percent: 0.0,
            cpu: Cpu {
                model: "cpu".into(),
                cores: 4,
                threads: 8,
                simd: "avx2+fma".into(),
                single_gflops: 100.0,
                all_gflops: cpu,
            },
            memory: Memory { total_bytes: 16 << 30, available_bytes: 8 << 30, read_gb_s: 40.0 },
            disk: None,
            link: None,
            gpus: gpus.iter().map(gpu).collect(),
            missing: Vec::new(),
        }
    }

    #[test]
    fn puts_the_strongest_first_and_adds_them_up() {
        let text =
            table(&[report("laptop", 400.0, &[]), report("tower", 900.0, &[9000.0, 9000.0])]);
        let words: Vec<Vec<&str>> =
            text.lines().skip(1).map(|line| line.split_whitespace().collect()).collect();
        assert_eq!(words[0], ["tower", "900", "40.0", "18000", "16.0", "GiB"]);
        assert_eq!(words[1], ["laptop", "400", "40.0", "0", "0.0", "GiB"]);
        assert_eq!(words[2], ["together", "1300", "80.0", "18000", "16.0", "GiB"]);
    }

    #[test]
    fn memory_borrowed_from_the_processor_is_not_added() {
        let mut laptop = report("laptop", 400.0, &[9000.0, 300.0]);
        laptop.gpus[1].kind = "integrated".into();
        assert_eq!(Row::of(&laptop).figures[2..], [9300.0, 8.0]);
    }

    #[test]
    fn a_report_survives_the_trip_to_a_file() {
        let text = serde_json::to_string(&report("tower", 900.0, &[9000.0])).unwrap();
        let back: Report = serde_json::from_str(&text).unwrap();
        assert_eq!(serde_json::to_string(&back).unwrap(), text);
    }
}
