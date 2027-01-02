//! Many questions for a language model. Each machine opens the model with the
//! llama.cpp server that it has, and answers as many at once as it was told.
//!
//! A model is a file, or a folder with all that it needs: the one that turns images or
//! sound into what the model reads is a file whose name starts with `mmproj`. A file
//! `options` there has more words for the server, and may name files of the folder.
//!
//! One that makes images is opened in the same way by the server of stable-diffusion.cpp.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};

use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Result;
use crate::form;
use crate::items::Items;
use crate::layers;
use crate::need::Memory;
use crate::process;
use crate::programs::{SOBRAS, VERSION, variable};
use crate::protocol::Program;
use crate::store::walk;
use crate::submit::Order;
use crate::warm::{BESIDE, Beside};

/// What `sobras` is called with to answer questions.
pub const WORK: &str = "model";
const JSON: &str = "application/json";
/// Bytes of speech that count as much as a word does: a fiftieth of a second.
const SPOKEN: f64 = 960.0;
/// The images that a machine is given at once. Its server makes one at a time, and the
/// other is there for when it ends.
const IMAGES: usize = 2;
/// Pixels of an image of size 1.
const PIXELS: f64 = 512.0 * 512.0;
/// The MiB that stay free in a card: the least, and what llama.cpp leaves if it may.
const MARGIN: [u64; 2] = [256, 1024];
/// In a folder, the file with more words for the server.
const OPTIONS: &str = "options";
/// The path of a question that only opens the model, and measures it with a few words.
pub const HELLO: &str = "hello";
/// What the server of llama.cpp is asked for its cards.
const CARDS: &str = "--list-devices";
/// How long a model waits for the card that another one is about to leave. A job whose sender
/// is gone lasts ten seconds more.
const SETTLE: Duration = Duration::from_secs(15);
pub const CHAT: &str = "/v1/chat/completions";
pub const WORDS: &str = "/v1/completions";
pub const SPEECH: &str = "/v1/audio/speech";
pub const IMAGE: &str = "/v1/images/generations";

/// What opens a model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Engine {
    Llama,
    /// For those that make images.
    Sd,
}

impl Engine {
    /// The name that a machine gives to its server, the one it has in PATH, and whose it is.
    fn names(self) -> [&'static str; 3] {
        match self {
            Self::Llama => ["llama", "llama-server", "llama.cpp"],
            Self::Sd => ["sd", "sd-server", "stable-diffusion.cpp"],
        }
    }

    /// Where the server is in this machine.
    fn program(self) -> String {
        let [name, program, _] = self.names();
        std::env::var(variable(name)).unwrap_or_else(|_| program.into())
    }

    /// Whether a file is a model that it opens.
    fn opens(self, name: &str) -> bool {
        name.ends_with(".gguf") || self == Self::Sd && name.ends_with(".safetensors")
    }
}

pub struct Questions {
    pub model: PathBuf,
    pub engine: Engine,
    /// Requests for the server.
    pub items: Items,
    pub at_once: usize,
    pub hosts: Vec<String>,
    pub retries: u32,
    pub keep: Option<PathBuf>,
    /// Whether each one says its path, and is answered with all that the server said.
    pub whole: bool,
    /// Whether more may come later.
    pub open: bool,
    /// The MiB of the other models that may be open beside this one.
    pub others: Vec<u64>,
}

/// What to do on each machine.
pub fn order(questions: Questions) -> Result<Order> {
    // What is missing is better known before it travels.
    words(&questions.model, questions.engine)?;
    let name = questions.model.file_name().and_then(|name| name.to_str());
    let name = format!("./{}", name.ok_or("the model has no usable name")?);
    let lanes = match questions.engine {
        Engine::Llama => questions.at_once,
        Engine::Sd => questions.at_once.min(IMAGES),
    };
    let (at_once, whole) = (lanes.to_string(), questions.whole.to_string());
    let engine = questions.engine.names()[0];
    let others: Vec<_> = questions.others.iter().map(u64::to_string).collect();
    let others = others.join(",");
    Ok(Order {
        command: [SOBRAS, WORK, &name, engine, &at_once, &whole, &others].map(Into::into).into(),
        open: questions.open,
        items: questions.items,
        split: None,
        join: None,
        inputs: vec![questions.model],
        script: None,
        to: ".".into(),
        threads: None,
        measured: false,
        os: None,
        hosts: questions.hosts,
        program: Some(Program { name: SOBRAS.into(), version: VERSION.into() }),
        warm: true,
        pairs: false,
        retries: questions.retries,
        keep: questions.keep,
        check: 0.0,
        env: Vec::new(),
        skip: Vec::new(),
        checkpoint: Vec::new(),
        follow: false,
        lanes,
        team: Vec::new(),
    })
}

/// What to tell the server so that it opens a model. Of a folder, from inside it.
fn words(model: &Path, engine: Engine) -> Result<Vec<String>> {
    if !model.is_dir() {
        let model = model.to_str().ok_or("the model has a name that is not text")?;
        return Ok(vec!["--model".into(), model.into()]);
    }
    let about = model.display();
    let options = match fs::read_to_string(model.join(OPTIONS)) {
        Ok(text) => text.split_whitespace().map(str::to_owned).collect(),
        Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(format!("{about}/{OPTIONS}: {error}").into()),
    };
    if options.iter().any(|word| ["--model", "-m", "--diffusion-model"].contains(&&**word)) {
        return Ok(options);
    }
    let files = walk(model, true)?.into_iter().map(|(name, _)| name);
    let files = files.filter(|name| engine.opens(name) && !name.contains('/'));
    let (eyes, models): (Vec<_>, Vec<_>) = files.partition(|name| name.starts_with("mmproj"));
    // One that is cut in files is opened by the first one.
    let parts = |first: &str| first.contains("-00001-of-");
    let ([model], [] | [_]) = (&models[..models.len().min(1)], &eyes[..]) else {
        return Err(format!("{about} has no model, or several mmproj files").into());
    };
    if models.len() > 1 && !parts(model) {
        return Err(format!("{about} has several models: say which one in {OPTIONS}").into());
    }
    let mut words = vec!["--model".into(), model.clone()];
    words.extend(eyes.into_iter().flat_map(|eyes| ["--mmproj".into(), eyes]));
    words.extend(options);
    Ok(words)
}

/// The MiB of the files of a model.
fn size(model: &Path) -> Result<u64> {
    let files =
        if model.is_dir() { walk(model, true)? } else { vec![(String::new(), model.into())] };
    let size = |path: PathBuf| fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()));
    let sizes = files.into_iter().map(|(_, path)| Ok(size(path)?.len()));
    Ok(sizes.sum::<Result<u64>>()? >> 20)
}

/// The MiB of ordinary memory for what was said in other conversations: part of what is free.
fn remembers() -> u64 {
    (memory().unwrap_or(0) / 4).min(8192)
}

/// The MiB of a card that a model takes beside others, until it is opened once and seen.
/// Besides its file it was from 0.2 to 1.8 GiB, and nothing in the file says how much.
pub fn share(model: &Path) -> Result<u64> {
    size(model).map(|size| size + size / 4 + 1280)
}

/// How many MiB a model has to leave free, with the ones that are free now, or None if it
/// does not fit. The largest takes what the others do not need, and those take their share.
fn leave(free: u64, size: u64, share: u64, others: &[u64], beside: &Beside) -> Option<u64> {
    let largest = others.iter().all(|other| share >= *other);
    let need = if largest { size + 1024 } else { beside.took.unwrap_or(share) };
    let spare = free.checked_sub(need)?;
    if !largest {
        return Some(free.saturating_sub(share.max(need)).max(MARGIN[0]));
    }
    let mut closed = others.to_vec();
    for other in &beside.others {
        // Of the ones that were seen, what was seen.
        if let Some(place) = closed.iter().position(|share| *share == other.thought) {
            closed.swap_remove(place);
            closed.extend((!other.open).then_some(other.took));
        }
    }
    // There is no use in leaving room for one that will not fit.
    closed.sort_unstable();
    let sums = closed.iter().scan(0, |sum, other| {
        *sum += other;
        Some(*sum)
    });
    let room = sums.take_while(|sum| *sum <= spare).last().unwrap_or(0);
    Some(room.max(MARGIN[1]).min(spare).max(MARGIN[0]))
}

/// What the server of llama.cpp says of itself.
fn says(word: &str) -> Option<String> {
    let output =
        Command::new(Engine::Llama.program()).arg(word).stdin(Stdio::null()).output().ok()?;
    let all = [output.stdout, output.stderr].concat();
    Some(String::from_utf8_lossy(&all).into_owned())
}

/// The MiB that are free in the cards that llama.cpp uses. The other server does not say it.
fn cards() -> Option<u64> {
    read_cards(&says(CARDS)?).map(|(free, _)| free)
}

/// The MiB that are free in the machine.
fn memory() -> Option<u64> {
    Memory::new().map(|mut memory| memory.read().1 >> 20)
}

/// Says what this machine can lend to a model that has to be cut.
pub fn weigh() -> Result<()> {
    let cards = says(CARDS).unwrap_or_default();
    let free = read_cards(&cards).map(|(free, _)| free);
    // Without what changes each time.
    let names = cards.lines().filter(|line| line.contains(" MiB free)"));
    let names: String = names.filter_map(|line| line.split(" (").next()).collect();
    let build = says("--version").unwrap_or_default();
    let build = build.lines().find_map(|line| line.trim().strip_prefix("version: "));
    layers::weigh(build.unwrap_or_default().into(), &names, free)
}

/// The MiB that are free in all the cards, and those that they have.
fn read_cards(cards: &str) -> Option<(u64, u64)> {
    let read = |line: &str| -> Option<(u64, u64)> {
        let (rest, free) = line.strip_suffix(" MiB free)")?.rsplit_once(" MiB, ")?;
        Some((free.parse().ok()?, rest.rsplit_once('(')?.1.parse().ok()?))
    };
    let cards: Vec<_> = cards.lines().filter_map(|line| read(line.trim_end())).collect();
    let sum = |all: (u64, u64), one: &(u64, u64)| (all.0 + one.0, all.1 + one.1);
    (!cards.is_empty()).then(|| cards.iter().fold((0, 0), sum))
}

/// Asks for another model to be closed. Returns what is known of the others, and whether there
/// was one to close.
fn make_room() -> Result<Beside> {
    println!("@sobras crowded");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

/// The questions of a file, one in each line that has something.
pub fn read(path: &Path, tokens: u32) -> Result<Items> {
    let text = fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let lines = text.lines().filter(|line| !line.trim().is_empty());
    let items: Items = lines.map(|line| request(line, tokens)).collect();
    if items.is_empty() {
        return Err(format!("{} has no questions", path.display()).into());
    }
    Ok(items)
}

/// What to send to the server for a line: a request of the OpenAI API as it is, or
/// the text of a question.
fn request(line: &str, tokens: u32) -> String {
    let mut request = match serde_json::from_str(line) {
        Ok(Value::Object(request)) => request,
        Ok(Value::String(text)) => asking(&text),
        _ => asking(line),
    };
    request.entry("max_tokens").or_insert(tokens.into());
    // An answer in parts would have to be put together again.
    request.remove("stream");
    Value::from(request).to_string()
}

fn asking(text: &str) -> serde_json::Map<String, Value> {
    let messages = json!([{ "role": "user", "content": text }]);
    [("messages".into(), messages)].into_iter().collect()
}

/// What is told of an answer, in one line.
fn answer(code: u32, body: &Value) -> Value {
    let choice = &body["choices"][0];
    match choice["message"]["content"].as_str() {
        Some(text) if code == 200 => json!({
            "answer": text,
            "tokens": body["usage"]["completion_tokens"],
            "ended": choice["finish_reason"],
        }),
        _ => json!({ "error": body["error"]["message"].as_str().unwrap_or("no answer") }),
    }
}

#[derive(Deserialize)]
struct Task {
    id: u64,
    item: String,
}

/// A line of whoever asks.
#[derive(Deserialize)]
#[serde(untagged)]
enum Told {
    Leave { leave: u64 },
    Ask(Task),
}

/// Keeps the connection of a question, to cut it. It fails if it is not wanted any more.
type Keep<'a> = &'a dyn Fn(&TcpStream) -> Result<()>;

/// A question with its path.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Asked {
    pub path: String,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub body: Value,
    /// In place of a body in JSON, another one: what it is, and its bytes in base64.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<(String, String)>,
}

/// What the server answers.
struct Answered {
    code: u32,
    kind: String,
    from: Box<dyn BufRead>,
}

/// Answers the questions that it is told, several at once, as `warm` says.
pub fn work(model: &Path, engine: Engine, at_once: usize, whole: bool, others: &str) -> Result<()> {
    if let Some((seat @ 1.., ports)) = layers::seat() {
        return lend(model, ports[seat]);
    }
    let others: Vec<u64> = others.split(',').filter_map(|size| size.parse().ok()).collect();
    let (server, took) = match Server::fit(model, engine, at_once, whole, &others) {
        Ok(server) => server,
        Err(reason) => {
            println!("@sobras unable {reason}");
            return Ok(());
        }
    };
    match took {
        Some((took, thought)) => println!("@sobras ready {took} {thought}"),
        None => println!("@sobras ready"),
    }
    // The questions that somebody waits for, each with its connection once it has one.
    let wanted = Mutex::new(HashMap::<u64, Option<TcpStream>>::new());
    let wants = || wanted.lock().expect("a list is never left broken");
    let (asks, asked) = channel::<Task>();
    let asked = Mutex::new(asked);
    thread::scope(|scope| {
        for _ in 0..at_once {
            scope.spawn(|| {
                let next = || asked.lock().expect("a list is never left broken").recv();
                while let Ok(Task { id, item }) = next() {
                    let give = |part: &str| {
                        println!("@sobras {}", json!({ "id": id, "part": part }));
                    };
                    let keep = |socket: &TcpStream| {
                        let mut wants = wants();
                        let place = wants.get_mut(&id).ok_or("nobody waits for it")?;
                        *place = Some(socket.try_clone()?);
                        Ok(())
                    };
                    let answer = server.ask(&item, whole, &give, &keep);
                    let wanted = wants().remove(&id).is_some();
                    let (code, size, print) = match answer {
                        Ok((tokens, answer)) => (0, tokens, format!("{answer}\n")),
                        Err(error) => {
                            if let Some(status) = server.ended() {
                                // Another one has to be opened, and here nobody does.
                                eprintln!("the server ended: {status}");
                                std::process::exit(1);
                            }
                            if wanted {
                                eprintln!("{error}");
                            }
                            (1, 1.0, String::new())
                        }
                    };
                    let answer = json!({ "id": id, "code": code, "print": print, "size": size });
                    println!("@sobras {answer}");
                }
            });
        }
        // Whoever asks is gone when there are no more lines, and they end with it.
        let asks = asks;
        for line in std::io::stdin().lock().lines() {
            match serde_json::from_str(&line?)? {
                Told::Ask(task) => {
                    wants().insert(task.id, None);
                    asks.send(task)?;
                }
                // The server stops with the answer when nobody listens to it.
                Told::Leave { leave } => {
                    if let Some(Some(socket)) = wants().remove(&leave) {
                        let _ = socket.shutdown(Shutdown::Both);
                    }
                }
            }
        }
        Ok(())
    })
}

/// Lends the cards of this machine to the first one of its team, for as long as somebody
/// waits for it.
fn lend(model: &Path, port: u16) -> Result<()> {
    let program = layers::lender(&Engine::Llama.program());
    let mut command = Command::new(&program);
    command.args(["--host", "127.0.0.1", "--port", &port.to_string(), "--cache"]);
    command.env("LLAMA_CACHE", layers::kept(model)?);
    let child = process::tie(&mut command).stdin(Stdio::null()).stdout(Stdio::null()).spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => {
            println!("@sobras unable it cannot lend its card: {}: {error}", program.display());
            return Ok(());
        }
    };
    // Who starts this sees that it ended, and the first one is told.
    thread::spawn(move || {
        let ended = child.wait();
        eprintln!("what lends the card ended: {ended:?}");
        std::process::exit(1);
    });
    println!("@sobras ready");
    for line in std::io::stdin().lock().lines() {
        if let Told::Ask(Task { id, .. }) = serde_json::from_str(&line?)? {
            let print = format!("{}\n", json!({ "code": 200, "body": {} }));
            println!("@sobras {}", json!({ "id": id, "code": 0, "print": print }));
        }
    }
    // It ends with this program.
    Ok(())
}

struct Server {
    child: Mutex<Child>,
    engine: Engine,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let child = self.child.get_mut().expect("it is never left broken");
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Server {
    /// Opens a model that may have others beside, and returns what it took too. If it does
    /// not fit one of them is closed.
    fn fit(
        model: &Path,
        engine: Engine,
        at_once: usize,
        talks: bool,
        others: &[u64],
    ) -> Result<(Self, Option<(u64, u64)>)> {
        let start = Instant::now();
        // Another one that is at work, or whose job has just ended, may give back its memory. If
        // not, a part of this one stays out of the card for as long as it is open.
        let waits = |beside: &Beside| {
            let waits = beside.busy && start.elapsed() < SETTLE;
            if waits {
                thread::sleep(SETTLE / 30);
            }
            waits
        };
        if others.is_empty() {
            let card = loop {
                let all = (engine == Engine::Llama).then(|| says(CARDS)).flatten();
                let Some((free, total)) = all.as_deref().and_then(read_cards) else { break None };
                let need = size(model)? + layers::WORKING;
                if free >= need || total < need {
                    break Some(free);
                }
                let beside = make_room()?;
                if !beside.closed && !waits(&beside) {
                    break Some(free);
                }
            };
            return Ok((Self::open(model, engine, at_once, talks, card, None)?, None));
        }
        let (size, share) = (size(model)?, share(model)?);
        let beside = std::env::var(BESIDE).unwrap_or_default();
        let mut beside: Beside = serde_json::from_str(&beside).unwrap_or_default();
        loop {
            let card = cards();
            let before = card.or_else(memory);
            let leave = before.and_then(|free| leave(free, size, share, others, &beside));
            if leave.is_none() && before.is_some() {
                let left = make_room()?;
                if left.closed || waits(&left) {
                    beside = left;
                    continue;
                }
            }
            match Self::open(model, engine, at_once, talks, card, leave) {
                Ok(server) => {
                    let took = before
                        .zip(cards().or_else(memory))
                        .map(|(had, has)| had.saturating_sub(has));
                    // To make an image takes more than to wait for one.
                    let least = if engine == Engine::Sd { share } else { 0 };
                    let took = took.map(|took| took.max(least));
                    return Ok((server, took.map(|took| (took, share))));
                }
                // It took more than it seemed.
                Err(reason) => {
                    beside = make_room()?;
                    if !beside.closed {
                        return Err(reason);
                    }
                }
            }
        }
    }

    /// Opens a model in all the memory of a card with these MiB free, or leaves some. Of who talks it remembers what was
    /// said before, to read it once.
    fn open(
        model: &Path,
        engine: Engine,
        at_once: usize,
        talks: bool,
        card: Option<u64>,
        leave: Option<u64>,
    ) -> Result<Self> {
        let (program, [_, _, whose]) = (engine.program(), engine.names());
        // Nobody else takes it in the instant until the server does.
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?.port();
        let mut command = Command::new(&program);
        if model.is_dir() {
            command.current_dir(model);
        }
        let port = port.to_string();
        let ready = match engine {
            Engine::Llama => {
                command.args(["--host", "127.0.0.1", "--port", &port, "--no-webui"]);
                // All share the memory, and it takes as much context as fits in the card.
                command.args(["--parallel", &at_once.to_string(), "--kv-unified"]);
                command.args(["--fit-target", &leave.unwrap_or(layers::MARGIN).to_string()]);
                // With all of it in the card its threads only wait, and each one burns a core. Those
                // of a team are for the layers that stay out.
                if layers::seat().is_none() && card >= Some(size(model)? + layers::WORKING) {
                    command.args(["--threads", "2"]);
                }
                let team = layers::seat().filter(|(_, ports)| ports.len() > 1);
                // By itself it puts away up to 8 GiB of what it read, in any machine. Between two
                // questions, a team would do so in thousands of trips: 34 s at 3 ms.
                let most = if talks && team.is_none() { remembers() } else { 0 };
                command.env("LLAMA_ARG_CACHE_RAM", most.to_string());
                if cfg!(windows) || team.is_some() {
                    // It reads the file by parts: Windows counts as taken all that is mapped of
                    // it, and most of it goes to the cards. An older one ignores what it does
                    // not know here, and not among its arguments.
                    command.envs([("LLAMA_ARG_LOAD_MODE", "none"), ("LLAMA_ARG_MMAP", "0")]);
                }
                if let Some((0, ports)) = team {
                    let lent = ports[1..].iter().map(|port| format!("127.0.0.1:{port}"));
                    command.args(["--rpc", &lent.collect::<Vec<_>>().join(",")]);
                    // It gives up on this one if a layer stays out of the cards.
                    command.env("LLAMA_ARG_FLASH_ATTN", "on");
                }
                "/health"
            }
            Engine::Sd => {
                command.args(["--listen-ip", "127.0.0.1", "--listen-port", &port, "--eager-load"]);
                "/v1/models"
            }
        };
        let child = process::tie(&mut command)
            .args(words(model, engine)?)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .map_err(|error| format!("it has no {whose} server: {program}: {error}"))?;
        let server = Self { child: Mutex::new(child), engine, port: port.parse()? };
        while !server.get(ready).is_ok_and(|answered| answered.code == 200) {
            if let Some(status) = server.ended() {
                return Err(format!("the {whose} server did not open the model: {status}").into());
            }
            thread::sleep(Duration::from_millis(50));
        }
        Ok(server)
    }

    /// How it ended, if it did.
    fn ended(&self) -> Option<ExitStatus> {
        self.child.lock().expect("it is never left broken").try_wait().ok().flatten()
    }

    /// Answers a question. One that the server refuses has an error for an answer,
    /// because it would be refused everywhere. Returns its size too.
    fn ask(
        &self,
        request: &str,
        whole: bool,
        give: &dyn Fn(&str),
        keep: Keep,
    ) -> Result<(f64, Value)> {
        let mut size = None;
        let Answered { code, kind, mut from } = if whole {
            let Asked { mut path, mut body, file } = serde_json::from_str(request)?;
            if path == HELLO {
                (path, body) = self.hello()?;
            }
            size = (path == IMAGE).then(|| pixels(&body) / PIXELS);
            let stream = [CHAT, WORDS].contains(&&*path) && body["stream"] == true;
            if stream {
                // To know how large it was.
                body["stream_options"] = json!({ "include_usage": true });
            }
            let answered = match file {
                Some((kind, bytes)) => {
                    let bytes = form::unpack(&bytes).ok_or("the body is not in base64")?;
                    self.call("POST", &path, &kind, &bytes, keep)?
                }
                None => self.call("POST", &path, JSON, body.to_string().as_bytes(), keep)?,
            };
            if stream && answered.code == 200 {
                let (tokens, parts) = pour(answered.from, give)?;
                return Ok((tokens, json!({ "code": 200, "parts": parts })));
            }
            answered
        } else {
            self.call("POST", CHAT, JSON, request.as_bytes(), keep)?
        };
        let mut body = Vec::new();
        from.read_to_end(&mut body)?;
        if code >= 500 {
            let body = String::from_utf8_lossy(&body);
            let [_, _, whose] = self.engine.names();
            return Err(format!("the {whose} server failed: {body}").into());
        }
        if whole && code == 200 && !kind.starts_with(JSON) {
            let size = (body.len() as f64 / SPOKEN).max(1.0);
            return Ok((size, json!({ "code": code, "file": (kind, form::pack(&body)) })));
        }
        let body: Value =
            serde_json::from_slice(&body).unwrap_or_else(|_| String::from_utf8_lossy(&body).into());
        let answer =
            if whole { json!({ "code": code, "body": body }) } else { answer(code, &body) };
        Ok((size.or(tokens(&body)).unwrap_or(1.0), answer))
    }

    /// The path and the body of a short question that this model can answer.
    fn hello(&self) -> Result<(String, Value)> {
        if self.engine == Engine::Sd {
            return Ok((IMAGE.into(), json!({ "prompt": "a stone", "size": "256x256" })));
        }
        let about: Value = serde_json::from_reader(self.get("/v1/models")?.from)?;
        let gives = about["data"][0]["architecture"]["output_modalities"].as_array();
        // One that only speaks refuses to write.
        if gives.is_some_and(|gives| !gives.iter().any(|kind| kind == "text")) {
            return Ok((SPEECH.into(), json!({ "input": "Hello." })));
        }
        let messages = json!([{ "role": "user", "content": "Hi" }]);
        Ok((CHAT.into(), json!({ "messages": messages, "max_tokens": 8 })))
    }

    fn get(&self, path: &str) -> Result<Answered> {
        self.call("GET", path, JSON, &[], &|_| Ok(()))
    }

    /// Asks the server something. It is in this machine, so a connection costs nothing.
    fn call(&self, how: &str, path: &str, kind: &str, body: &[u8], keep: Keep) -> Result<Answered> {
        let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port))?;
        keep(&socket)?;
        write!(
            socket,
            "{how} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Type: {kind}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )?;
        socket.write_all(body)?;
        hear(BufReader::new(socket))
    }
}

/// The pixels that a request for images wants.
fn pixels(body: &Value) -> f64 {
    let size = body["size"].as_str().and_then(|size| size.split_once('x'));
    let size = size.and_then(|(wide, high)| Some((wide.parse().ok()?, high.parse().ok()?)));
    let (wide, high): (f64, f64) = size.unwrap_or((512.0, 512.0));
    (wide * high * body["n"].as_f64().unwrap_or(1.0)).max(1.0)
}

fn tokens(body: &Value) -> Option<f64> {
    let usage = &body["usage"];
    // What was written of a sound is told with the other name.
    let tokens = usage["completion_tokens"].as_f64().or(usage["output_tokens"].as_f64());
    tokens.map(|tokens| tokens.max(1.0))
}

/// Gives each part of an answer as it comes. Returns its tokens, and all the parts.
fn pour(from: impl BufRead, give: &dyn Fn(&str)) -> Result<(f64, Vec<String>)> {
    let (mut size, mut parts) = (1.0, Vec::new());
    for line in from.lines() {
        let line = line?;
        let Some(part) = line.strip_prefix("data: ") else { continue };
        if part == "[DONE]" {
            return Ok((size, parts));
        }
        let body: Value = serde_json::from_str(part)?;
        if !body["error"].is_null() {
            return Err(format!("the llama.cpp server failed: {part}").into());
        }
        size = tokens(&body).unwrap_or(size);
        give(part);
        parts.push(part.to_owned());
    }
    Err("an answer was cut".into())
}

/// An answer, with a body that ends when the connection does.
fn hear(mut from: impl BufRead + 'static) -> Result<Answered> {
    let (mut code, mut chunked, mut kind) = (None, false, JSON.to_owned());
    loop {
        let mut line = String::new();
        if from.read_line(&mut line)? == 0 {
            return Err("the server hung up".into());
        }
        let line = line.trim_end().to_ascii_lowercase();
        if line.is_empty() {
            break;
        }
        code = code.or_else(|| line.split(' ').nth(1)?.parse().ok());
        chunked |= line == "transfer-encoding: chunked";
        if let Some(its) = line.strip_prefix("content-type: ") {
            kind = its.into();
        }
    }
    let code = code.ok_or("the server does not speak HTTP")?;
    let from: Box<dyn BufRead> =
        if chunked { Box::new(BufReader::new(Chunks { from, left: 0 })) } else { Box::new(from) };
    Ok(Answered { code, kind, from })
}

/// A body that comes in chunks, each after its size.
struct Chunks<R> {
    from: R,
    /// What is left of this one.
    left: u64,
}

impl<R: BufRead> Read for Chunks<R> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let cut = || std::io::Error::other("an answer was cut");
        if self.left == 0 {
            let mut line = String::new();
            // After each chunk comes the end of its line.
            while line.trim().is_empty() {
                line.clear();
                if self.from.read_line(&mut line)? == 0 {
                    return Err(cut());
                }
            }
            self.left = u64::from_str_radix(line.trim(), 16).map_err(|_| cut())?;
            if self.left == 0 {
                return Ok(0);
            }
        }
        let most = bytes.len().min(self.left as usize);
        let count = self.from.read(&mut bytes[..most])?;
        self.left -= count as u64;
        if count == 0 && most > 0 { Err(cut()) } else { Ok(count) }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::identity::tests::Folder;
    use crate::warm::Other;

    #[test]
    fn a_line_is_a_question_or_a_whole_request() {
        let read = |line| serde_json::from_str::<Value>(&request(line, 9)).unwrap();
        let hello =
            json!({ "messages": [{ "role": "user", "content": "hello" }], "max_tokens": 9 });
        assert_eq!(read("hello"), hello);
        assert_eq!(read("\"hello\""), hello);
        assert_eq!(read("12")["messages"][0]["content"], "12");
        let whole = read(r#"{"messages": [], "max_tokens": 5, "stream": true}"#);
        assert_eq!(whole, json!({ "messages": [], "max_tokens": 5 }));
    }

    #[test]
    fn a_folder_says_how_to_open_its_model() {
        let folder = Folder::new();
        let words = || words(&folder.0, Engine::Llama).map(|words| words.join(" "));
        let add = |name: &str, text: &str| fs::write(folder.0.join(name), text).unwrap();
        assert!(words().is_err());
        add("one-00002-of-00002.gguf", "");
        add("one-00001-of-00002.gguf", "");
        add("README.md", "");
        assert_eq!(words().unwrap(), "--model one-00001-of-00002.gguf");
        add("mmproj-one.gguf", "");
        add("options", "-c 8192\n--reasoning off\n");
        let all =
            "--model one-00001-of-00002.gguf --mmproj mmproj-one.gguf -c 8192 --reasoning off";
        assert_eq!(words().unwrap(), all);
        add("a.gguf", "");
        assert!(words().is_err());
        add("options", "-m a.gguf");
        assert_eq!(words().unwrap(), "-m a.gguf");
    }

    #[test]
    fn what_makes_images_may_be_in_several_files() {
        let folder = Folder::new();
        let words = || super::words(&folder.0, Engine::Sd).map(|words| words.join(" "));
        let add = |name: &str, text: &str| fs::write(folder.0.join(name), text).unwrap();
        add("one.safetensors", "");
        assert_eq!(words().unwrap(), "--model one.safetensors");
        assert!(super::words(&folder.0, Engine::Llama).is_err());
        add("vae.safetensors", "");
        assert!(words().is_err());
        add("options", "--diffusion-model one.safetensors --vae vae.safetensors --steps 4");
        assert!(words().unwrap().starts_with("--diffusion-model one.safetensors --vae"));
        assert_eq!(pixels(&json!({ "size": "256x128", "n": 2 })), 65536.0);
        assert_eq!(pixels(&json!({ "size": "auto" })), PIXELS);
    }

    #[test]
    fn a_model_leaves_room_for_those_that_will_fit() {
        let alone = Beside::default();
        // The largest, with two others that nobody has opened.
        assert_eq!(leave(7700, 1750, 3466, &[1602, 2495], &alone), Some(4097));
        // In a small card only the small one will fit, or none.
        assert_eq!(leave(4500, 1750, 3466, &[1602, 2495], &alone), Some(1602));
        assert_eq!(leave(4000, 1750, 3466, &[1602, 2495], &alone), Some(1024));
        assert_eq!(leave(2800, 1750, 3466, &[1602, 2495], &alone), Some(256));
        assert_eq!(leave(2000, 1750, 3466, &[1602, 2495], &alone), None);
        // Once they were seen, what they took. One that is open has it already.
        let seen = |open| Beside {
            others: vec![Other { took: 2064, thought: 1602, open }],
            ..Beside::default()
        };
        assert_eq!(leave(7700, 1750, 3466, &[1602, 2495], &seen(false)), Some(4559));
        assert_eq!(leave(5600, 1750, 3466, &[1602, 2495], &seen(true)), Some(2495));
        // Another that is not the largest takes its share, and then what it was seen to take.
        assert_eq!(leave(7700, 972, 2495, &[1602, 3466], &alone), Some(5205));
        assert_eq!(leave(2100, 972, 2495, &[1602, 3466], &alone), None);
        let took = Beside { took: Some(2064), ..Beside::default() };
        assert_eq!(leave(2100, 972, 2495, &[1602, 3466], &took), Some(256));
    }

    #[test]
    fn reads_how_much_is_free_in_the_cards() {
        let cards = "Available devices:\n  CUDA0: NVIDIA X (4096 MiB, 3300 MiB free)\n  \
            Vulkan0: AMD Radeon (RADV) (7943 MiB, 7718 MiB free)\r\n";
        assert_eq!(read_cards(cards), Some((3300 + 7718, 4096 + 7943)));
        assert_eq!(read_cards("Available devices:\n"), None);
    }

    #[test]
    fn reads_what_the_server_answers() {
        let body = r#"{"choices":[{"message":{"content":"hi\n"},"finish_reason":"stop"}],"usage":{"completion_tokens":2}}"#;
        let plain = format!("HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n{body}");
        let (first, second) = body.split_at(20);
        let chunked = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{first}\r\n{:x}\r\n{second}\r\n0\r\n\r\n",
            first.len(),
            second.len()
        );
        for whole in [plain, chunked] {
            let Answered { code, mut from, .. } = hear(Cursor::new(whole)).unwrap();
            let mut body = String::new();
            from.read_to_string(&mut body).unwrap();
            let expected = json!({ "answer": "hi\n", "tokens": 2, "ended": "stop" });
            assert_eq!(answer(code, &serde_json::from_str(&body).unwrap()), expected);
        }
        assert!(hear(Cursor::new("HTTP/1.1 200 OK\r\n")).is_err());
        let refused = answer(400, &json!({ "error": { "message": "too long" } }));
        assert_eq!(refused, json!({ "error": "too long" }));
    }
    #[test]
    fn gives_an_answer_as_it_comes() {
        let parts = [r#"{"choices":[1]}"#, r#"{"choices":[],"usage":{"completion_tokens":7}}"#];
        let stream = parts.map(|part| format!("data: {part}\n\n")).concat();
        let given = std::cell::RefCell::new(Vec::new());
        let give = |part: &str| given.borrow_mut().push(part.to_owned());
        let whole = pour(Cursor::new(stream.clone() + "data: [DONE]\n\n"), &give).unwrap();
        assert_eq!(whole, (7.0, parts.map(Into::into).to_vec()));
        assert_eq!(given.take(), parts);
        // Cut in the middle, it is not a whole answer.
        assert!(pour(Cursor::new(stream), &give).is_err());
        assert!(pour(Cursor::new("data: {\"error\":{}}\n"), &give).is_err());
    }
}
