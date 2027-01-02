//! One address that answers as the OpenAI API does, with one of its models open on
//! every machine. Each model is a job that never ends, and each request a piece of one.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Result;
use crate::form::{self, Field};
use crate::layers::{self, Able, Who};
use crate::line::{Line, surprise};
use crate::model::{self, Asked, CHAT, Engine, HELLO, IMAGE, Questions, SPEECH, WORDS};
use crate::protocol::{Outcome, Part, Printed, Reply, Request};
use crate::sound::{self, Sound};
use crate::submit::{self, News};
use crate::trail::Trail;

/// How long a connection may stay without a request.
const QUIET: Duration = Duration::from_secs(60);
/// How long an answer may be silent before looking whether its caller is still there.
const LOOK: Duration = Duration::from_millis(250);
/// How long to wait before looking for other machines, when one of a team went away.
const AGAIN: Duration = Duration::from_secs(2);
const LARGEST_HEAD: u64 = 64 * 1024;
const LARGEST_BODY: usize = 16 << 20;
/// The same for a sound, which is cut before it goes to a machine.
const LARGEST_SOUND: usize = 256 << 20;
/// A sound that is not WAV and is under this is short, whatever it is.
const SHORT: usize = 256 << 10;
/// Of what was asked at once, the most that travels in a message. The one that passes it
/// goes too, and both fit in what a message may be.
const LARGEST_LOAD: usize = 16 << 20;
/// Requests that are read or wait for an answer.
const MOST_CALLS: usize = 1024;
const JSON: &str = "application/json";
const NO_MODEL: &str = "there is no model with that name: see /v1/models";
const HEARD: &str = "/v1/audio/transcriptions";
/// Changes to an image.
const EDITS: &str = "/v1/images/edits";

pub struct Address {
    pub listen: SocketAddr,
    /// What whoever asks has to know, if not everybody may.
    pub key: Option<String>,
    pub models: Vec<(PathBuf, Engine)>,
    pub at_once: usize,
    pub hosts: Vec<String>,
}

/// Opens the models on the machines and answers until something breaks.
pub fn serve(line: Arc<Line>, address: Address) -> Result<()> {
    if address.key.is_none() && !address.listen.ip().is_loopback() {
        return Err("anybody in the network could ask: say a key in SOBRAS_API_KEY".into());
    }
    let listener = TcpListener::bind(address.listen)
        .map_err(|error| format!("cannot listen on {}: {error}", address.listen))?;
    let Reply::Machines(machines) = line.ask(&Request::Machines)? else { return Err(surprise()) };
    let mine = |host: &String| address.hosts.is_empty() || address.hosts.contains(host);
    let here = machines.iter().filter(|listed| listed.working.is_some());
    let here = here.filter_map(|listed| listed.machine.as_ref()).filter(|one| mine(&one.host));
    let count = here.count().max(1);

    let (broken, breaks) = channel();
    let sizes =
        address.models.iter().map(|(path, _)| model::share(path)).collect::<Result<Vec<_>>>()?;
    let (mut models, mut opened) = (Vec::<Model>::new(), Vec::new());
    // They are placed in the order given: each one waits until the one before has its job.
    let mut turn = None;
    let able = Arc::new(OnceLock::new());
    for (place, (path, engine)) in address.models.into_iter().enumerate() {
        // A folder may have a point in its name.
        let name = if path.is_dir() { path.file_name() } else { path.file_stem() };
        let name = name.unwrap_or_default().to_string_lossy().into_owned();
        if models.iter().any(|model| model.name == name) {
            return Err(format!("there are two models with the name {name}").into());
        }
        let (asks, asked) = channel();
        let (to, hellos) = channel();
        let fails = broken.clone();
        let opens = Opens {
            line: line.clone(),
            path,
            engine,
            at_once: address.at_once,
            hosts: address.hosts.clone(),
            count,
            others: [&sizes[..place], &sizes[place + 1..]].concat(),
            able: able.clone(),
        };
        let (done, next) = channel();
        let before: Option<Receiver<()>> = turn.replace(next);
        thread::spawn(move || {
            // The one before never says anything: it lets go, also if it failed.
            let _ = before.map(|before| before.recv());
            fails.send(opens.attend(&asked, to, done))
        });
        models.push(Model { name: name.clone(), asks });
        opened.push((name, hellos));
    }
    let desk = Arc::new(Desk { models, key: address.key, calls: Mutex::new(0) });
    let listen = listener.local_addr()?;
    thread::spawn(move || {
        let mut some = false;
        for (name, hellos) in opened {
            let mut last = String::new();
            let ready = hellos.iter().any(|heard| match heard {
                Heard::Whole(Reached { code: 200, .. }) => true,
                Heard::Whole(Reached { body, .. }) => {
                    last = body.to_string();
                    false
                }
                Heard::Part(_) => false,
            });
            some |= ready;
            if !ready {
                eprintln!("no machine could open {name}: {last}");
            }
        }
        if some {
            println!("answering at http://{listen}/v1");
        }
    });
    thread::spawn(move || {
        for socket in listener.incoming().flatten() {
            let desk = desk.clone();
            let mut calls = desk.calls.lock().expect("a number is never left broken");
            if *calls < MOST_CALLS {
                *calls += 1;
                drop(calls);
                thread::spawn(move || {
                    // A caller that leaves or speaks something else is its own problem.
                    let _ = desk.attend(socket);
                    *desk.calls.lock().expect("a number is never left broken") -= 1;
                });
            }
        }
    });
    breaks.recv()?
}

/// A model, and where to open it.
struct Opens {
    line: Arc<Line>,
    path: PathBuf,
    engine: Engine,
    at_once: usize,
    hosts: Vec<String>,
    /// The machines that there are.
    count: usize,
    /// The MiB of the other models that may be beside.
    others: Vec<u64>,
    /// What the machines lend, asked once for all the models: after the first one they are
    /// busy, and it would wait for them.
    able: Arc<OnceLock<Able>>,
}

impl Opens {
    /// Answers what is asked of it for as long as the pool is there. If several machines had
    /// it together and one goes away, looks for others.
    fn attend(&self, asked: &Receiver<Ask>, hello: Sender<Heard>, turn: Sender<()>) -> Result<()> {
        let (mut hello, mut turn) = (Some(hello), Some(turn));
        loop {
            let who = match self.engine {
                Engine::Llama => {
                    let ask = || layers::able(&self.line, &self.hosts);
                    // Later it may have changed: somebody went away.
                    let now = if turn.is_some() { self.able.get_or_init(ask) } else { &ask() };
                    layers::place(&self.path, &self.hosts, now)?
                }
                Engine::Sd => Who::Each(self.hosts.clone()),
            };
            let (team, hosts) = match who {
                Who::Team(team) => (team, self.hosts.clone()),
                Who::Each(hosts) => (Vec::new(), hosts),
            };
            let alone = team.is_empty();
            // One question for each machine, so that they open the model before anybody waits.
            let count = match hosts.len() {
                _ if !alone => team.len(),
                0 => self.count,
                some => self.count.min(some),
            };
            let question = Asked { path: HELLO.into(), ..Asked::default() };
            let question = serde_json::to_string(&question)?;
            let mut order = model::order(Questions {
                model: self.path.clone(),
                engine: self.engine,
                items: (0..count).map(|_| &question).collect(),
                at_once: self.at_once,
                hosts,
                retries: 2,
                keep: None,
                whole: true,
                open: true,
                others: self.others.clone(),
            })?;
            order.team = team;
            let (job, _) = submit::send(&self.line, order)?;
            drop(turn.take());
            // Of a team, only the first one has something to say.
            let heard = if alone { count } else { 1 };
            let hello = hello.take();
            let first = (0..heard).filter_map(|at| Some((at, hello.clone()?)));
            let waiting = Waiting::new(first.collect());
            drop(hello);
            let over = AtomicBool::new(false);
            let ended = thread::scope(|scope| {
                let giver = scope.spawn(|| {
                    let given = give(&self.line, job, &waiting);
                    over.store(true, Ordering::Relaxed);
                    given
                });
                let added = add(&self.line, job, count, asked, &waiting, &over);
                added.and(giver.join().expect("it does not panic"))
            });
            if alone {
                return ended;
            }
            let why = ended.err().map(|why| format!(": {why}")).unwrap_or_default();
            eprintln!(
                "those that had {} together lost it{why}. Opening it again",
                self.path.display()
            );
            thread::sleep(AGAIN);
        }
    }
}

/// Those that wait for the answer to a piece, in the order of the pieces.
type Waiting = Mutex<HashMap<usize, Sender<Heard>>>;

/// What comes back of a question.
enum Heard {
    /// Some of it, if it was asked as a stream.
    Part(Part),
    Whole(Reached),
}

/// An answer, and the machine that gave it.
struct Reached {
    code: u32,
    body: Value,
    /// In place of a body in JSON, what it is and its bytes.
    file: Option<(String, Vec<u8>)>,
    host: Option<String>,
}

impl Reached {
    fn here(code: u32, body: Value) -> Self {
        Self { code, body, file: None, host: None }
    }

    fn failed(code: u32, why: &str) -> Self {
        Self::here(code, json!({ "error": { "message": why, "type": "sobras" } }))
    }
}

/// The number that the piece of a question has, once it has one.
type Place = Arc<OnceLock<usize>>;

enum Ask {
    Item {
        item: String,
        trail: Trail,
        to: Sender<Heard>,
        place: Place,
    },
    /// Nobody waits for this one any more.
    Leave(Place),
}

/// Adds to the job what is asked, after its first pieces, with all that gathers while a
/// message travels, until the job is over.
fn add(
    line: &Line,
    job: u64,
    mut from: usize,
    asked: &Receiver<Ask>,
    waiting: &Waiting,
    over: &AtomicBool,
) -> Result<()> {
    while !over.load(Ordering::Relaxed) {
        let first = match asked.recv_timeout(LOOK) {
            Ok(first) => first,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let (mut items, mut trails, mut left) = (Vec::new(), Vec::new(), Vec::new());
        let mut all = waiting.lock().expect("a list is never left broken");
        let (mut next, mut load) = (Some(first), 0);
        while let Some(ask) = next {
            match ask {
                Ask::Item { item, trail, to, place } => {
                    let index = *place.get_or_init(|| from + items.len());
                    all.insert(index, to);
                    load += item.len();
                    items.push(item);
                    trails.push(trail);
                }
                // It was asked before it was left.
                Ask::Leave(place) => left.extend(place.get().copied()),
            }
            next = if load < LARGEST_LOAD { asked.try_recv().ok() } else { None };
        }
        drop(all);
        if !items.is_empty() {
            let count = items.len();
            let request = Request::Add { job, from, items: items.iter().collect(), trails };
            if let Err(error) = line.patiently(|| line.ask(&request)) {
                let mut all = waiting.lock().expect("a list is never left broken");
                let why = error.to_string();
                for to in (from..from + count).filter_map(|index| all.remove(&index)) {
                    let _ = to.send(Heard::Whole(Reached::failed(503, &why)));
                }
                return Err(error);
            }
            from += count;
        }
        if !left.is_empty() {
            let request = Request::Forget { job, pieces: left };
            line.patiently(|| line.ask(&request))?;
        }
    }
    Ok(())
}

/// What comes back to a caller, for as long as it is there. If it leaves before the end,
/// the pool is told.
struct Hearing {
    heard: Receiver<Heard>,
    place: Place,
    asks: Sender<Ask>,
    caller: TcpStream,
    whole: bool,
}

impl Iterator for Hearing {
    type Item = Heard;

    fn next(&mut self) -> Option<Heard> {
        loop {
            match self.heard.recv_timeout(LOOK) {
                Ok(heard) => {
                    self.whole |= matches!(heard, Heard::Whole(_));
                    return Some(heard);
                }
                Err(RecvTimeoutError::Timeout) if !is_gone(&self.caller) => {}
                Err(_) => return None,
            }
        }
    }
}

impl Drop for Hearing {
    fn drop(&mut self) {
        if !self.whole {
            let _ = self.asks.send(Ask::Leave(self.place.clone()));
        }
    }
}

/// Whether a caller closed its connection. Only one thread uses it.
fn is_gone(caller: &TcpStream) -> bool {
    let seen = caller.set_nonblocking(true).and_then(|()| caller.peek(&mut [0]));
    let back = caller.set_nonblocking(false);
    back.is_err() || seen.map_or_else(|error| error.kind() != ErrorKind::WouldBlock, |n| n == 0)
}

/// Gives each answer to whoever waits for it.
fn give(line: &Line, job: u64, waiting: &Waiting) -> Result<()> {
    let (sender, news) = channel();
    thread::scope(|scope| {
        let follower = scope.spawn(move || submit::follow(line, job, &sender));
        for news in news {
            let finished = match news {
                News::Finished(finished) => finished,
                News::Parts(parts) => {
                    let all = waiting.lock().expect("a list is never left broken");
                    for part in parts {
                        // Whoever asked may have left.
                        all.get(&part.index).map(|to| to.send(Heard::Part(part)));
                    }
                    continue;
                }
                _ => continue,
            };
            for finished in finished {
                let mut all = waiting.lock().expect("a list is never left broken");
                let to = all.remove(&finished.index);
                drop(all);
                let reached = match finished.result {
                    Ok(Outcome::Ended { code: 0, output, .. }) => read(line, output),
                    Ok(Outcome::Ended { errors, .. }) => {
                        let why = text(line, errors).unwrap_or_default();
                        Err(format!("the model failed: {}", why.trim()).into())
                    }
                    Ok(_) => Err(surprise()),
                    Err(reason) => Err(reason.into()),
                };
                let mut reached =
                    reached.unwrap_or_else(|why| Reached::failed(503, &why.to_string()));
                reached.host = finished.host;
                to.map(|to| to.send(Heard::Whole(reached)));
            }
        }
        follower.join().expect("it does not panic")
    })
}

fn read(line: &Line, output: Printed) -> Result<Reached> {
    let mut whole: Value = serde_json::from_str(&text(line, output)?)?;
    let code = whole["code"].as_u64().ok_or_else(surprise)?;
    let body = if whole["parts"].is_null() { "body" } else { "parts" };
    let mut reached = Reached::here(code as u32, whole[body].take());
    if !whole["file"].is_null() {
        let (kind, bytes): (String, String) = serde_json::from_value(whole["file"].take())?;
        reached.file = Some((kind, form::unpack(&bytes).ok_or_else(surprise)?));
    }
    Ok(reached)
}

fn text(line: &Line, printed: Printed) -> Result<String> {
    match printed {
        Printed::Text(text) => Ok(text),
        Printed::Stored(blob) => {
            let mut bytes = Vec::new();
            submit::copy(line, &blob, &mut bytes)?;
            Ok(String::from_utf8(bytes)?)
        }
    }
}

struct Model {
    /// The one of its file, without the extension.
    name: String,
    asks: Sender<Ask>,
}

struct Desk {
    models: Vec<Model>,
    key: Option<String>,
    calls: Mutex<usize>,
}

struct Call {
    how: String,
    path: String,
    /// Their names in small letters.
    heads: HashMap<String, String>,
    body: Vec<u8>,
}

impl Desk {
    fn attend(&self, socket: TcpStream) -> Result<()> {
        socket.set_read_timeout(Some(QUIET))?;
        socket.set_write_timeout(Some(QUIET))?;
        socket.set_nodelay(true)?;
        let (mut from, mut to) = (BufReader::new(socket.try_clone()?), socket);
        while let Some(call) = hear(&mut from, &mut to, &|path, heads| {
            // Only who may ask can fill the memory.
            let sound = path == HEARD && self.knows(heads);
            if sound { LARGEST_SOUND } else { LARGEST_BODY }
        })? {
            let stays = call.heads.get("connection").is_none_or(|how| *how != "close");
            let Reached { code, body, file, host } = match self.reply(&call, &to)? {
                Said::All(reached) => reached,
                Said::Comes { heard, usage } => match stream(heard, usage, &mut to)? {
                    Some(reached) => reached,
                    // It ends when the connection does.
                    None => break,
                },
            };
            let (kind, body) = file.unwrap_or_else(|| (JSON.into(), body.to_string().into_bytes()));
            let after = if stays { "keep-alive" } else { "close" };
            write!(
                to,
                "HTTP/1.1 {code} {}\r\nContent-Type: {kind}\r\n\
                 Content-Length: {}\r\nConnection: {after}\r\n{}\r\n",
                if code == 200 { "OK" } else { "Error" },
                body.len(),
                by(host.as_deref())
            )?;
            to.write_all(&body)?;
            if !stays {
                break;
            }
        }
        Ok(())
    }

    /// Whether a request has the key, if one is needed.
    fn knows(&self, heads: &HashMap<String, String>) -> bool {
        let given = heads.get("authorization").and_then(|text| text.strip_prefix("Bearer "));
        self.key.as_ref().is_none_or(|key| given.is_some_and(|given| is_same(key, given)))
    }

    fn reply(&self, call: &Call, caller: &TcpStream) -> Result<Said> {
        let refuse = |code, why| Ok(Said::All(Reached::failed(code, why)));
        let tell = |body| Ok(Said::All(Reached::here(200, body)));
        if !self.knows(&call.heads) {
            return refuse(401, "the key is not the one of this address");
        }
        let path = call.path.split('?').next().unwrap_or_default();
        let kind = call.heads.get("content-type").map_or("", String::as_str);
        match (call.how.as_str(), path) {
            ("GET", "/health") => tell(json!({ "status": "ok" })),
            ("GET", "/v1/models") => {
                let tell_of = |model: &Model| json!({ "id": model.name, "object": "model", "owned_by": "sobras" });
                let data: Vec<_> = self.models.iter().map(tell_of).collect();
                tell(json!({ "object": "list", "data": data }))
            }
            ("POST", CHAT | WORDS | SPEECH | IMAGE) => {
                // A web page that somebody visits cannot say this without permission.
                if !kind.to_ascii_lowercase().starts_with(JSON) {
                    return refuse(415, "the body has to be application/json");
                }
                let Ok(body @ Value::Object(_)) = serde_json::from_slice(&call.body) else {
                    return refuse(400, "the body is not an object of JSON");
                };
                let Some(model) = self.model(body["model"].as_str()) else {
                    return refuse(404, NO_MODEL);
                };
                if path == SPEECH
                    && let Some(reached) = model.speak(&body, caller)?
                {
                    return Ok(Said::All(reached));
                }
                let (trail, stream) = (Trail::of(&body), body["stream"] == true);
                let usage = body["stream_options"]["include_usage"] == true;
                let asked = Asked { path: path.into(), body, file: None };
                let heard = model.ask(&asked, trail, caller.try_clone()?)?;
                if stream && [CHAT, WORDS].contains(&path) {
                    return Ok(Said::Comes { heard, usage });
                }
                Ok(Said::All(whole(heard)))
            }
            ("POST", HEARD | EDITS) => {
                // A web page can send a form without permission, but then it says whose it is.
                if call.heads.contains_key("origin") {
                    return refuse(403, "a web page cannot ask this");
                }
                let Some(fields) = form::read(kind, &call.body) else {
                    return refuse(400, "the body is not a whole multipart/form-data");
                };
                let field = |name| {
                    let field = fields.iter().find(|field: &&Field| field.name == name)?;
                    str::from_utf8(field.value).ok()
                };
                if field("stream") == Some("true") {
                    return refuse(400, "this comes all at once: ask it without stream");
                }
                let Some(model) = self.model(field("model")) else {
                    return refuse(404, NO_MODEL);
                };
                if path == HEARD
                    && let Some(reached) = model.listen(&fields, caller)?
                {
                    return Ok(Said::All(reached));
                }
                if call.body.len() > LARGEST_BODY {
                    return refuse(413, "it is too large, and could not be cut: send a WAV");
                }
                let file = Some((kind.to_owned(), form::pack(&call.body)));
                let asked = Asked { path: path.into(), body: Value::Null, file };
                let heard = model.ask(&asked, Trail::default(), caller.try_clone()?)?;
                Ok(Said::All(whole(heard)))
            }
            (_, "/health" | "/v1/models" | CHAT | WORDS | SPEECH | HEARD | IMAGE | EDITS) => {
                refuse(405, "that is asked in another way")
            }
            _ => refuse(404, "there is nothing here: ask /v1/chat/completions"),
        }
    }

    /// The model that a request names. If there is only one, it does not matter how
    /// it is called: many programs say one that they know.
    fn model(&self, name: Option<&str>) -> Option<&Model> {
        let [first, others @ ..] = &self.models[..] else { return None };
        let Some(name) = name.filter(|_| !others.is_empty()) else { return Some(first) };
        let name = name.strip_suffix(".gguf").unwrap_or(name);
        self.models.iter().find(|model| model.name == name)
    }
}

impl Model {
    /// Asks the pool. If it is gone, nothing will be heard.
    fn ask(&self, asked: &Asked, trail: Trail, caller: TcpStream) -> Result<Hearing> {
        let (item, (to, heard)) = (serde_json::to_string(asked)?, channel());
        let place = Place::default();
        let _ = self.asks.send(Ask::Item { item, trail, to, place: place.clone() });
        Ok(Hearing { heard, place, asks: self.asks.clone(), caller, whole: false })
    }

    /// Asks all the parts of something, and waits for them. Returns one that failed, if any.
    fn ask_all(
        &self,
        parts: Vec<Asked>,
        caller: &TcpStream,
    ) -> Result<std::result::Result<Vec<Reached>, Reached>> {
        let ask = |asked| self.ask(&asked, Trail::default(), caller.try_clone()?);
        let heard = parts.into_iter().map(ask).collect::<Result<Vec<_>>>()?;
        let good = |reached: Reached| if reached.code == 200 { Ok(reached) } else { Err(reached) };
        // The others are left if one fails, or if the caller is gone.
        Ok(heard.into_iter().map(|heard| good(whole(heard))).collect())
    }

    /// Writes what a long sound says, by parts. None if it has to go as it is.
    fn listen(&self, fields: &[Field], caller: &TcpStream) -> Result<Option<Reached>> {
        let field = |name| fields.iter().find(|field| field.name == name).map(|field| field.value);
        let (Some(file), form) = (field("file"), field("response_format")) else {
            return Ok(None);
        };
        // The others say when each thing was said, from the start of its part.
        let plain = form == Some(b"text");
        if !plain && form.is_some_and(|form| form != b"json") {
            return Ok(None);
        }
        let made = if Sound::read(file).is_none() && file.len() > SHORT {
            // If it cannot be read here, maybe the model knows how.
            sound::convert(file).ok()
        } else {
            None
        };
        let Some(sound) = Sound::read(made.as_deref().unwrap_or(file)) else { return Ok(None) };
        let parts = sound.cut();
        if parts.len() == 1 && file.len() <= LARGEST_BODY {
            return Ok(None);
        }
        let others =
            fields.iter().filter(|field| !["file", "response_format"].contains(&&*field.name));
        let others: Vec<_> = others.map(|field| (field.name.clone(), field.value)).collect();
        let asked = parts.iter().filter(|part| !part.is_silent()).map(|part| {
            let wav = part.write();
            let all = others.iter().cloned().chain([("file".into(), &wav[..])]);
            let all: Vec<_> = all.map(|(name, value)| Field { name, value }).collect();
            let (kind, body) = form::write(&all);
            Asked { path: HEARD.into(), body: Value::Null, file: Some((kind, form::pack(&body))) }
        });
        let all = match self.ask_all(asked.collect(), caller)? {
            Ok(all) => all,
            Err(failed) => return Ok(Some(failed)),
        };
        let texts = all.iter().filter_map(|one| one.body["text"].as_str()).map(str::trim);
        let text = texts.filter(|text| !text.is_empty()).collect::<Vec<_>>().join(" ");
        let host = all.into_iter().find_map(|one| one.host);
        let (body, file) = match plain {
            true => (Value::Null, Some(("text/plain; charset=utf-8".into(), text.into_bytes()))),
            false => (json!({ "text": text }), None),
        };
        Ok(Some(Reached { code: 200, body, file, host }))
    }

    /// Says a long text, by parts. None if it has to go as it is.
    fn speak(&self, body: &Value, caller: &TcpStream) -> Result<Option<Reached>> {
        // If nobody says which voice, each part could have another one.
        let voice = !body["voice"].is_null() || !body["speaker_ref_b64"].is_null();
        let wav = body["response_format"].as_str().is_none_or(|form| form == "wav");
        let parts = body["input"].as_str().map_or(Vec::new(), sound::sentences);
        if !voice || !wav || parts.len() < 2 {
            return Ok(None);
        }
        let asked = parts.iter().map(|part| {
            let mut body = body.clone();
            body["input"] = (*part).into();
            // It is put together once it has ended.
            body.as_object_mut().map(|body| body.remove("stream_format"));
            Asked { path: SPEECH.into(), body, file: None }
        });
        let all = match self.ask_all(asked.collect(), caller)? {
            Ok(all) => all,
            Err(failed) => return Ok(Some(failed)),
        };
        let host = all.iter().find_map(|one| one.host.clone());
        let files: Vec<_> = all.into_iter().filter_map(|one| Some(one.file?.1)).collect();
        let Some(whole) = sound::join(&files) else {
            return Ok(Some(Reached::failed(502, "the parts of the speech are not alike")));
        };
        Ok(Some(Reached {
            code: 200,
            body: Value::Null,
            file: Some(("audio/wav".into(), whole)),
            host,
        }))
    }
}

/// What to say to a request.
enum Said {
    All(Reached),
    /// It comes little by little, and with what it took if that was asked.
    Comes {
        heard: Hearing,
        usage: bool,
    },
}

/// The header with the machine that answered.
fn by(host: Option<&str>) -> String {
    host.map_or(String::new(), |host| format!("X-Sobras-Machine: {host}\r\n"))
}

/// Waits for all of an answer.
fn whole(mut heard: impl Iterator<Item = Heard>) -> Reached {
    let whole = heard.find_map(|heard| match heard {
        Heard::Whole(reached) => Some(reached),
        Heard::Part(_) => None,
    });
    whole.unwrap_or_else(|| Reached::failed(503, "the pool is gone"))
}

/// Writes an answer as it comes. Returns it if it failed before anything was written.
fn stream(
    heard: impl Iterator<Item = Heard>,
    usage: bool,
    to: &mut impl Write,
) -> Result<Option<Reached>> {
    // How many parts were written, and of which answer: if its machine was lost in the
    // middle another one started again, and the two do not fit together.
    let (mut count, mut id) = (0, None::<String>);
    let mut write = |parts: &[String], host: Option<&str>, to: &mut dyn Write| -> Result<bool> {
        let mut text = String::new();
        for part in parts {
            let body: Value = serde_json::from_str(part)?;
            let its = body["id"].to_string();
            if id.is_none() {
                text += "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                         Cache-Control: no-cache\r\nConnection: close\r\n";
                text += &format!("{}\r\n", by(host));
            }
            if *id.get_or_insert_with(|| its.clone()) != its {
                return Ok(false);
            }
            let last = body["choices"].as_array().is_some_and(Vec::is_empty);
            if usage || !last {
                text += &format!("data: {part}\n\n");
            }
        }
        to.write_all(text.as_bytes())?;
        Ok(true)
    };
    let mut failed = None;
    for heard in heard {
        match heard {
            // One that is not the next comes again at the end.
            Heard::Part(part) if part.from == count => {
                if write(&[part.text], Some(&part.host), to)? {
                    count += 1;
                }
            }
            Heard::Part(_) => {}
            Heard::Whole(reached) => {
                let parts: Option<Vec<String>> = match &reached.body {
                    Value::Array(parts) if reached.code == 200 => {
                        parts.iter().map(|part| part.as_str().map(Into::into)).collect()
                    }
                    _ => None,
                };
                let Some(parts) = parts else {
                    failed = Some(reached);
                    break;
                };
                let first = &parts[..parts.len().min(1)];
                let rest = parts.get(count..).unwrap_or_default();
                // Nothing is left to write of the first: it only says if it is the same.
                let same = count == 0 || write(first, None, &mut std::io::sink())?;
                if same && write(rest, reached.host.as_deref(), to)? {
                    to.write_all(b"data: [DONE]\n\n")?;
                    return Ok(None);
                }
                break;
            }
        }
    }
    if count == 0 {
        return Ok(Some(failed.unwrap_or_else(|| Reached::failed(503, "the pool is gone"))));
    }
    let lost = Reached::failed(503, "the machine was lost in the middle of the answer");
    let Reached { body, .. } = failed.unwrap_or(lost);
    write!(to, "data: {body}\n\n")?;
    Ok(None)
}

/// Compares two keys in a time that does not say where they differ.
fn is_same(one: &str, other: &str) -> bool {
    blake3::hash(one.as_bytes()) == blake3::hash(other.as_bytes())
}

/// Reads a request, or None if there are no more.
fn hear(
    from: &mut impl BufRead,
    to: &mut impl Write,
    largest: &dyn Fn(&str, &HashMap<String, String>) -> usize,
) -> Result<Option<Call>> {
    let mut head = from.by_ref().take(LARGEST_HEAD);
    let (mut line, mut heads) = (String::new(), HashMap::new());
    if head.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut words = line.split_whitespace().map(str::to_owned);
    let (Some(how), Some(path)) = (words.next(), words.next()) else {
        return Err("it is not HTTP".into());
    };
    loop {
        let mut line = String::new();
        if head.read_line(&mut line)? == 0 {
            return Err("the request was cut, or is too long".into());
        }
        let Some((name, value)) = line.trim_end().split_once(':') else { break };
        heads.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    if heads.contains_key("transfer-encoding") {
        write!(to, "HTTP/1.1 411 Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        return Err("it does not say how long it is".into());
    }
    let size = heads.get("content-length").map_or(Ok(0), |size| size.parse::<usize>())?;
    if size > largest(&path, &heads) {
        write!(to, "HTTP/1.1 413 Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        return Err("the request is too large".into());
    }
    if heads.get("expect").is_some_and(|expect| expect.eq_ignore_ascii_case("100-continue")) {
        write!(to, "HTTP/1.1 100 Continue\r\n\r\n")?;
    }
    let mut body = Vec::new();
    from.take(size as u64).read_to_end(&mut body)?;
    if body.len() < size {
        return Err("the request was cut".into());
    }
    Ok(Some(Call { how, path, heads, body }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a caller reads of a stream, and the answer if it failed before it began.
    fn read_stream(all: Vec<Heard>) -> (String, Option<Reached>) {
        let (to, heard) = channel();
        all.into_iter().for_each(|one| to.send(one).unwrap());
        drop(to);
        let mut text = Vec::new();
        let reached = stream(heard.into_iter(), false, &mut text).unwrap();
        (String::from_utf8(text).unwrap(), reached)
    }

    fn text(id: &str, place: usize) -> String {
        json!({ "id": id, "choices": [place] }).to_string()
    }

    fn part(host: &str, id: &str, from: usize) -> Heard {
        Heard::Part(Part { index: 0, host: host.into(), from, text: text(id, from) })
    }

    fn end(id: &str) -> Heard {
        let parts: Vec<_> = (0..4).map(|place| text(id, place)).collect();
        Heard::Whole(Reached::here(200, json!(parts)))
    }

    /// The places of the parts that were written, when all went well.
    fn places(text: &str) -> Vec<u64> {
        assert!(text.starts_with("HTTP/1.1 200") && text.ends_with("data: [DONE]\n\n"), "{text}");
        let parts = text.lines().filter_map(|line| line.strip_prefix("data: {"));
        let parts = parts.map(|part| serde_json::from_str::<Value>(&format!("{{{part}")).unwrap());
        parts.map(|part| part["choices"][0].as_u64().unwrap()).collect()
    }

    #[test]
    fn a_stream_has_each_part_once_whatever_is_lost_or_repeated() {
        let all: [Vec<Heard>; 5] = [
            (0..4).map(|from| part("a", "x", from)).chain([end("x")]).collect(),
            vec![end("x")],
            vec![part("a", "x", 1), part("a", "x", 2), end("x")],
            vec![part("a", "x", 0), part("a", "x", 2), part("a", "x", 3), end("x")],
            vec![part("a", "x", 0), part("a", "x", 0), part("a", "x", 1), end("x")],
        ];
        for heard in all {
            let (text, reached) = read_stream(heard);
            assert!(reached.is_none());
            assert_eq!(places(&text), [0, 1, 2, 3]);
        }
    }

    #[test]
    fn two_answers_are_never_mixed_in_a_stream() {
        // The machine was lost in the middle, and another one began again.
        let heard = vec![
            part("a", "x", 0),
            part("b", "y", 0),
            part("b", "y", 1),
            part("b", "y", 2),
            end("y"),
        ];
        let (text, reached) = read_stream(heard);
        assert!(reached.is_none() && text.contains("lost in the middle"), "{text}");
        assert!(!text.contains("\"y\"") && !text.contains("[DONE]"), "{text}");
        // If nobody had read anything, it does not matter.
        let (text, _) = read_stream(vec![part("a", "x", 1), part("b", "y", 0), end("y")]);
        assert_eq!(places(&text), [0, 1, 2, 3]);
    }

    #[test]
    fn a_stream_that_never_began_has_its_own_code() {
        let refused = Reached::here(400, json!({ "error": { "message": "too long" } }));
        let (text, reached) = read_stream(vec![Heard::Whole(refused)]);
        assert!(text.is_empty() && reached.is_some_and(|reached| reached.code == 400));
        let (text, reached) = read_stream(Vec::new());
        assert!(text.is_empty() && reached.is_some_and(|reached| reached.code == 503));
    }
}
