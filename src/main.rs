use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;

use clap::{Args, Parser, Subcommand};
use sobras::agent::{Agent, Limits};
use sobras::answer::{self, Address};
use sobras::coordinator::Coordinator;
use sobras::id::Key;
use sobras::identity::{Identity, home};
use sobras::items::{Items, WORDS, words};
use sobras::join::Join;
use sobras::kernel::{self, Search};
use sobras::layers;
use sobras::line::{Line, Pool, surprise};
use sobras::model::{self, Engine, Questions};
use sobras::pair;
use sobras::programs::{self, BLENDER, Programs, SOBRAS};
use sobras::protocol::{PORT, Program, Reply, Request, Role};
use sobras::render::{self, Shot};
use sobras::span::Span;
use sobras::steps::{self, KEEP};
use sobras::store::usual_room;
use sobras::submit::{self, Order};
use sobras::{Result, awake, bench, compare};

const GB: u64 = 1_000_000_000;

/// One place to send heavy work, made of the computers you already have.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Keep the queue of a pool on this machine
    Serve {
        /// The address and port to listen on
        #[arg(long, default_value_t = format!("0.0.0.0:{PORT}"))]
        listen: String,
        /// Disk for the files of the jobs, in GB
        #[arg(long, default_value_t = 20)]
        room: u64,
    },
    /// Work for a pool
    Join {
        /// The address of the coordinator, the first time
        #[arg(requires = "key")]
        address: Option<String>,
        /// The key that `sobras serve` prints, the first time
        key: Option<Key>,
        /// Threads to lend [default: all]
        #[arg(long)]
        threads: Option<usize>,
        /// Take work on battery too
        #[arg(long)]
        on_battery: bool,
        /// Take no work while somebody uses the keyboard or the mouse
        #[arg(long)]
        when_idle: bool,
        /// Another Blender that this machine has, besides the one in PATH
        #[arg(long, value_name = "PROGRAM")]
        blender: Vec<PathBuf>,
        /// A program that jobs may ask for by this name, any number of times
        #[arg(long, value_name = "NAME=PATH", value_parser = programs::named)]
        program: Vec<(String, PathBuf)>,
        /// Disk for the files of the jobs, in GB. If it is not said, a fourth of what is free,
        /// from 10 to 200, and never more than half
        #[arg(long)]
        room: Option<u64>,
    },
    /// List the machines of the pool, and those that ask to come in
    Machines,
    /// Let a machine into the pool
    Approve {
        /// The start of its key
        key: String,
        /// Let it send work too: it will be able to run anything on every machine
        #[arg(long)]
        sender: bool,
    },
    /// Put a machine out of the pool
    Revoke {
        /// The start of its key
        key: String,
    },
    /// Run a command on the pool, once for each item
    Run(Run),
    /// Do the steps of a file that are not done, each one a command
    Steps { file: PathBuf },
    /// Do a function for every number of a range, on the graphics cards and processors of the pool
    Compute(Compute),
    /// Ask a language model many things, on every machine that has llama.cpp
    Ask(Ask),
    /// Answer as the OpenAI API does, at one address, with a model on every machine that has llama.cpp
    Answer {
        /// The models, each a file in GGUF or a folder. A machine keeps open those that fit
        #[arg(required_unless_present = "images", value_name = "MODEL")]
        models: Vec<PathBuf>,
        /// A model that makes images, on every machine that has stable-diffusion.cpp. Any
        /// number of times
        #[arg(long, value_name = "MODEL")]
        images: Vec<PathBuf>,
        /// Where to listen. Outside of this machine it needs a key, in SOBRAS_API_KEY
        #[arg(long, default_value = "127.0.0.1:8080")]
        listen: SocketAddr,
        /// Questions that each machine answers at once
        #[arg(long, default_value_t = 64)]
        at_once: usize,
        /// Only on these machines, by the names that `sobras machines` gives: one,other
        #[arg(long, value_delimiter = ',', value_name = "MACHINE")]
        on: Vec<String>,
    },
    /// Render a Blender scene on every machine that has the same Blender
    Render(Render),
    /// Measure this machine and write a report
    Bench {
        /// Where to write the report [default: sobras-<host>.json]
        #[arg(long)]
        out: Option<PathBuf>,
        /// The folder whose disk is measured, with up to 1 GiB that is removed after
        #[arg(long, default_value = ".")]
        disk: PathBuf,
        /// Measure the network too, to a machine that runs `sobras listen`
        #[arg(long, value_name = "ADDRESS")]
        peer: Option<String>,
    },
    /// Put the reports of several machines side by side, and add them up
    Compare {
        #[arg(required = true)]
        reports: Vec<PathBuf>,
    },
    /// Say how much memory the graphics cards have, and how much is free
    #[command(name = pair::CARDS, hide = true)]
    Cards,
    /// Say what this machine can lend to a model that fits in no card
    #[command(name = layers::WEIGH, hide = true)]
    Weigh,
    /// Do the pieces of a kernel, told one by one
    #[command(name = kernel::WORK, hide = true)]
    Kernel { kernel: PathBuf, join: Join },
    /// Answer questions for a model, told one by one
    #[command(name = model::WORK, hide = true)]
    Model { model: PathBuf, engine: Engine, at_once: usize, whole: String, others: String },
    /// Wait for other machines to measure the network to this one
    Listen {
        /// The address and port to listen on
        #[arg(default_value_t = format!("0.0.0.0:{}", bench::net::PORT))]
        address: String,
    },
}

#[derive(Args)]
struct Run {
    /// The items: 1..100, a,b,c or @file, one a line
    #[arg(long, default_value = "", hide_default_value = true)]
    each: String,
    /// Numbers to share out: 1..1e12, or 1e12 for the first ones from 0. Each piece
    /// gets some, with {from} and {to} in the command for its first and its last
    #[arg(long, value_name = "RANGE", conflicts_with = "each")]
    split: Option<Span>,
    /// Put together the numbers that the pieces of a range print
    #[arg(long, value_enum, requires = "split")]
    join: Option<Join>,
    /// A file or folder the command needs, any number of times
    #[arg(long, value_name = "PATH")]
    input: Vec<PathBuf>,
    /// Where to leave the files the command makes
    #[arg(long, default_value = ".", value_name = "FOLDER")]
    to: PathBuf,
    /// Threads each piece uses [default: what the first ones are seen to use]
    #[arg(long)]
    threads: Option<usize>,
    /// Only one piece at a time in each machine
    #[arg(long, conflicts_with = "threads")]
    alone: bool,
    /// Only on machines with this system: linux, windows or macos
    #[arg(long)]
    os: Option<String>,
    /// Only on these machines, by the names that `sobras machines` gives: one,other
    #[arg(long, value_delimiter = ',', value_name = "MACHINE")]
    on: Vec<String>,
    /// The command stays open: it prints `@sobras ready`, reads one piece in each
    /// line, {"item": "7", "folder": "/for/its/files"}, and answers `@sobras 0`
    #[arg(long)]
    warm: bool,
    /// Each piece in another machine, all at once, and they can talk: the command listens in
    /// 127.0.0.1 at the port SOBRAS_PORT, and finds the others there too, at those of
    /// SOBRAS_PORTS, where it is the number SOBRAS_SEAT. If one fails, all end
    #[arg(long, conflicts_with_all = ["split", "warm", "keep", "check", "checkpoint"])]
    team: bool,
    /// How many more times to try a piece that fails
    #[arg(long, default_value_t = 2)]
    retries: u32,
    /// Keep in this folder what is done until all of it is: if the work is cut or a part
    /// fails, the same order does only what is missing
    #[arg(long, value_name = "FOLDER")]
    keep: Option<PathBuf>,
    /// Do this part of the work, from 0 to 100, on two machines, and compare what they give
    #[arg(long, value_name = "PERCENT", value_parser = part, default_value = "0", hide_default_value = true)]
    check: f64,
    /// Start the command with the program that machines have by this name, and only on
    /// those that have it: `sobras join --program NAME=PATH`
    #[arg(long, value_name = "NAME")]
    program: Option<String>,
    /// A variable for the command, any number of times
    #[arg(long, value_name = "NAME=VALUE", value_parser = variable)]
    env: Vec<(String, String)>,
    /// Do not bring back the files whose name is like this, with * for any text
    #[arg(long, value_name = "PATTERN")]
    skip: Vec<String>,
    /// The files that the command leaves from time to time to go on from there if it is cut,
    /// with * for any text: a piece that loses its machine starts in another with them
    #[arg(long, value_name = "PATTERN", conflicts_with = "warm")]
    checkpoint: Vec<String>,
    /// Show the last line that each piece has printed, every few seconds, before it ends
    #[arg(long, conflicts_with = "warm")]
    follow: bool,
    /// The command, with {} where the item goes, or {words} for an item that is
    /// several arguments
    #[arg(last = true, required = true)]
    command: Vec<String>,
}

#[derive(Args)]
struct Compute {
    /// A file in WGSL with a function: fn value(n: u64) -> u64, or -> u32, i32, i64, f32 or f64
    kernel: PathBuf,
    /// The numbers: 1..1e12, or 1e12 for the first ones from 0
    range: Span,
    /// How to put together the values
    #[arg(long, value_enum, default_value = "sum")]
    join: Join,
    /// Only on these machines, by the names that `sobras machines` gives: one,other
    #[arg(long, value_delimiter = ',', value_name = "MACHINE")]
    on: Vec<String>,
    /// How many more times to try a piece that fails
    #[arg(long, default_value_t = 2)]
    retries: u32,
    /// Keep in this folder what is done until all of it is: if the work is cut or a part
    /// fails, the same order does only what is missing
    #[arg(long, value_name = "FOLDER")]
    keep: Option<PathBuf>,
    /// Do this part of the work, from 0 to 100, on two machines, and compare what they give
    #[arg(long, value_name = "PERCENT", value_parser = part, default_value = "0", hide_default_value = true)]
    check: f64,
}

#[derive(Args)]
struct Ask {
    /// The model, in GGUF
    model: PathBuf,
    /// A question in each line: its text, or a chat request of the OpenAI API
    questions: PathBuf,
    /// The most tokens of an answer, if the question does not say it
    #[arg(long, default_value_t = 1024)]
    tokens: u32,
    /// Questions that each machine answers at once
    #[arg(long, default_value_t = 64)]
    at_once: usize,
    /// Only on these machines, by the names that `sobras machines` gives: one,other
    #[arg(long, value_delimiter = ',', value_name = "MACHINE")]
    on: Vec<String>,
    /// How many more times to try a piece that fails
    #[arg(long, default_value_t = 2)]
    retries: u32,
    /// Keep in this folder what is done until all of it is: if the work is cut or a part
    /// fails, the same order does only what is missing
    #[arg(long, value_name = "FOLDER")]
    keep: Option<PathBuf>,
}

/// Where to keep what is done. Who runs this program in many steps says it once for all.
fn keep(folder: Option<PathBuf>) -> Option<PathBuf> {
    folder.or_else(|| std::env::var_os(KEEP).map(PathBuf::from))
}

/// Reads a percentage.
fn part(text: &str) -> Result<f64> {
    let percent = text.trim_end_matches('%').parse::<f64>()?;
    if !(0.0..=100.0).contains(&percent) {
        return Err("it goes from 0 to 100".into());
    }
    Ok(percent / 100.0)
}

fn variable(text: &str) -> Result<(String, String)> {
    match text.split_once('=') {
        Some((name, value)) if !name.is_empty() => Ok((name.into(), value.into())),
        _ => Err("it goes as NAME=VALUE".into()),
    }
}

#[derive(Args)]
struct Render {
    /// The scene, with its textures packed or sent with --input
    scene: PathBuf,
    /// The frames: 1..250 or 1,5,9 [default: those of the scene]
    #[arg(long)]
    frames: Option<String>,
    /// A file or folder that the scene uses and is next to it, any number of times
    #[arg(long, value_name = "PATH")]
    input: Vec<PathBuf>,
    /// Where to leave the images
    #[arg(long, default_value = ".", value_name = "FOLDER")]
    to: PathBuf,
    /// Put the images together in a video too, with the Blender of this machine
    #[arg(long, value_name = "FILE.mp4")]
    video: Option<PathBuf>,
    /// The version of Blender [default: the one that most machines have]
    #[arg(long, value_name = "VERSION")]
    blender: Option<String>,
    /// Only on these machines, by the names that `sobras machines` gives: one,other
    #[arg(long, value_delimiter = ',', value_name = "MACHINE")]
    on: Vec<String>,
    /// Render even if files that the scene uses are missing, or a simulation is not baked
    #[arg(long)]
    incomplete: bool,
    /// How many more times to try a frame that fails
    #[arg(long, default_value_t = 2)]
    retries: u32,
    /// Keep in this folder what is done until all of it is: if the work is cut or a part
    /// fails, the same order does only what is missing
    #[arg(long, value_name = "FOLDER")]
    keep: Option<PathBuf>,
}

fn serve(listen: &str, room: u64) -> Result<()> {
    let home = home()?;
    let identity = Identity::open(&home)?;
    let coordinator = Coordinator::open(&home, &identity, room * GB)?;
    let listener =
        TcpListener::bind(listen).map_err(|error| format!("cannot listen on {listen}: {error}"))?;
    let address = listener.local_addr()?;
    let mut here = address;
    if here.ip().is_unspecified() {
        here.set_ip(Ipv4Addr::LOCALHOST.into());
    }
    Pool::new(&here.to_string(), identity.key).save(&home)?;
    println!("listening on {address}. On each machine that will work:\n");
    println!("  sobras join <address of this one> {}\n", identity.key);
    coordinator.serve(listener);
    Ok(())
}

fn line() -> Result<Line> {
    let home = home()?;
    Ok(Line::new(Pool::load(&home)?, Arc::new(Identity::open(&home)?)))
}

fn machines() -> Result<()> {
    let Reply::Machines(listed) = line()?.ask(&Request::Machines)? else {
        return Err(surprise());
    };
    for one in listed {
        let machine = one.machine.map_or_else(String::new, |machine| {
            let all = machine.programs.iter().filter(|(name, _)| *name != SOBRAS);
            let each = all.flat_map(|(name, versions)| versions.iter().map(move |one| (name, one)));
            let programs: String = each
                .map(|(name, version)| match name.as_str() {
                    BLENDER => format!(", Blender {version}"),
                    _ => format!(", {name}"),
                })
                .collect();
            format!("{}, {}, {} threads{programs}", machine.host, machine.os, machine.threads)
        });
        let state = match (one.role, one.working) {
            (None, _) => format!("asks to join: sobras approve {}", one.key.short()),
            (_, None) => "away".into(),
            (_, Some(0)) => "idle".into(),
            (_, Some(count)) => format!("{count} pieces in hand"),
        };
        let sender = if one.role > Some(Role::Worker) { ", may send work" } else { "" };
        println!("{}  {machine}: {state}{sender}", one.key.short());
        one.slow.iter().for_each(|why| println!("          {why}"));
    }
    Ok(())
}

fn run(cli: Cli) -> Result<bool> {
    if !matches!(
        cli.command,
        Command::Compare { .. }
            | Command::Machines
            | Command::Cards
            | Command::Weigh
            | Command::Kernel { .. }
            | Command::Model { .. }
    ) && !awake::stay()
    {
        eprintln!("this machine may go to sleep in the middle: keep it unlocked");
    }
    match cli.command {
        Command::Serve { listen, room } => serve(&listen, room)?,
        Command::Join { address, key, threads, on_battery, when_idle, blender, program, room } => {
            let home = home()?;
            let identity = Arc::new(Identity::open(&home)?);
            if let (Some(address), Some(key)) = (address, key) {
                Pool::new(&address, key).save(&home)?;
            }
            let pool = Pool::load(&home)?;
            let all = thread::available_parallelism().map_or(1, |count| count.get());
            let threads = threads.unwrap_or(all).max(1);
            let limits = Limits { on_battery, when_used: !when_idle };
            let named = program.into_iter().map(|(name, path)| (name, [("".into(), path)].into()));
            let mut programs: Programs = named.collect();
            programs.insert(BLENDER.into(), programs::blenders(&blender));
            let room = room.map_or_else(|| usual_room(&home.join("files")), |room| room * GB);
            Agent::open(&home, pool, identity, threads, limits, room, programs)?.run()
        }
        Command::Machines => machines()?,
        Command::Approve { key, sender } => {
            let role = if sender { Role::Sender } else { Role::Worker };
            line()?.ask(&Request::Approve { key, role })?;
        }
        Command::Revoke { key } => {
            line()?.ask(&Request::Revoke { key })?;
        }
        Command::Run(run) => {
            let items = match run.split {
                Some(_) => Items::default(),
                None => submit::items(&run.each)?,
            };
            if run.command.iter().any(|word| word == WORDS) {
                (0..items.len()).try_for_each(|index| words(items.get(index)).map(drop))?;
            }
            let mut order = Order {
                command: run.program.iter().cloned().chain(run.command).collect(),
                items,
                split: run.split,
                join: run.join,
                inputs: run.input,
                script: None,
                to: run.to,
                threads: run.threads,
                measured: run.threads.is_none() && !run.alone,
                os: run.os,
                hosts: run.on,
                program: run.program.map(|name| Program { name, version: String::new() }),
                warm: run.warm,
                pairs: false,
                retries: run.retries,
                keep: if run.team { None } else { keep(run.keep) },
                check: run.check,
                env: run.env,
                skip: run.skip,
                checkpoint: run.checkpoint,
                follow: run.follow,
                lanes: 0,
                team: Vec::new(),
                open: false,
            };
            let line = Arc::new(line()?);
            if run.team {
                order.team = submit::team(&line, &order)?;
            }
            return submit::run(line, order);
        }
        Command::Steps { file } => return steps::run(&file),
        Command::Compute(Compute { kernel, range, join, on, retries, keep: folder, check }) => {
            let keep = keep(folder);
            let search = Search { kernel, range, join, hosts: on, retries, keep, check };
            return kernel::run(Arc::new(line()?), search);
        }
        Command::Ask(Ask { model, questions, tokens, at_once, on, retries, keep: folder }) => {
            let at_once = at_once.max(1);
            let items = model::read(&questions, tokens)?;
            let (whole, open) = (false, false);
            let (others, engine) = (Vec::new(), Engine::Llama);
            let questions = Questions {
                model,
                engine,
                items,
                at_once,
                hosts: on,
                retries,
                keep: keep(folder),
                whole,
                open,
                others,
            };
            return submit::run(Arc::new(line()?), model::order(questions)?);
        }
        Command::Answer { models, images, listen, at_once, on } => {
            let models = models.into_iter().map(|path| (path, Engine::Llama));
            let models = models.chain(images.into_iter().map(|path| (path, Engine::Sd))).collect();
            let key = std::env::var("SOBRAS_API_KEY").ok().filter(|key| !key.is_empty());
            let at_once = at_once.max(1);
            answer::serve(Arc::new(line()?), Address { listen, key, models, at_once, hosts: on })?;
        }
        Command::Model { model, engine, at_once, whole, others } => {
            model::work(&model, engine, at_once, whole == "true", &others)?;
        }
        Command::Kernel { kernel, join } => kernel::work(&kernel, join)?,
        Command::Render(shot) => {
            let shot = Shot {
                scene: shot.scene,
                frames: shot.frames,
                inputs: shot.input,
                to: shot.to,
                video: shot.video,
                version: shot.blender,
                incomplete: shot.incomplete,
                retries: shot.retries,
                keep: keep(shot.keep),
                hosts: shot.on,
            };
            return render::run(Arc::new(line()?), shot);
        }
        Command::Bench { out, disk, peer } => {
            let report = bench::run(&disk, peer.as_deref())?;
            let out = out.unwrap_or_else(|| format!("sobras-{}.json", report.machine.host).into());
            std::fs::write(&out, serde_json::to_string_pretty(&report)? + "\n")
                .map_err(|error| format!("cannot write {}: {error}", out.display()))?;
            print!("{report}");
            println!("\nreport    {}", out.display());
        }
        Command::Compare { reports } => compare::run(&reports)?,
        Command::Cards => {
            for (total, free) in bench::gpu::memory() {
                println!("{total} {free}");
            }
        }
        Command::Weigh => model::weigh()?,
        Command::Listen { address } => bench::net::listen(&address)?,
    }
    Ok(true)
}

/// Large blocks go back to the system when they are freed. By default glibc
/// keeps them once it has seen one, and a program that waits would keep them for ever.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn give_memory_back() {
    // SAFETY: it is the first thing that runs, with no other thread, and only sets a number.
    unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, 1 << 20) };
}

fn main() -> ExitCode {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    give_memory_back();
    match run(Cli::parse()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("sobras: {error}");
            ExitCode::FAILURE
        }
    }
}
