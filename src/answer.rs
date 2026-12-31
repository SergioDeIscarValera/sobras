//! One address that answers as the OpenAI API does, with a model open on every
//! machine. Each request is a piece of one job that never ends.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use crate::Result;
use crate::items::Items;
use crate::line::{Line, surprise};
use crate::model::{self, Questions};
use crate::protocol::{Outcome, Printed, Reply, Request};
use crate::submit::{self, News};

/// How long a connection may stay without a request.
const QUIET: Duration = Duration::from_secs(60);
const LARGEST_HEAD: u64 = 64 * 1024;
const LARGEST_BODY: usize = 16 << 20;
/// Requests that are read or wait for an answer.
const MOST_CALLS: usize = 1024;

pub struct Address {
    pub listen: SocketAddr,
    /// What whoever asks has to know, if not everybody may.
    pub key: Option<String>,
    pub model: PathBuf,
    pub at_once: usize,
    pub hosts: Vec<String>,
}

/// Opens the model on the machines and answers until something breaks.
pub fn serve(line: Arc<Line>, address: Address) -> Result<()> {
    if address.key.is_none() && !address.listen.ip().is_loopback() {
        return Err("anybody in the network could ask: say a key in SOBRAS_API_KEY".into());
    }
    let listener = TcpListener::bind(address.listen)
        .map_err(|error| format!("cannot listen on {}: {error}", address.listen))?;
    let name = address.model.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let Reply::Machines(machines) = line.ask(&Request::Machines)? else { return Err(surprise()) };
    let mine = |host: &String| address.hosts.is_empty() || address.hosts.contains(host);
    let here = machines.iter().filter(|listed| listed.working.is_some());
    let here = here.filter_map(|listed| listed.machine.as_ref()).filter(|one| mine(&one.host));
    let count = here.count().max(1);
    let order = model::order(Questions {
        model: address.model,
        items: Items::default(),
        at_once: address.at_once,
        hosts: address.hosts,
        retries: 2,
        whole: true,
    })?;
    let (job, _) = submit::send(&line, order)?;

    let (asks, asked) = channel();
    let desk = Arc::new(Desk { name, key: address.key, asks, calls: Mutex::new(0) });
    let waiting = Arc::new(Waiting::default());
    let (broken, breaks) = channel();
    let (adder, fails) = ((line.clone(), waiting.clone()), broken.clone());
    thread::spawn(move || fails.send(add(&adder.0, job, asked, &adder.1)));
    thread::spawn(move || broken.send(give(&line, job, &waiting)));

    // One for each machine, so that they open the model before anybody waits for it.
    let (hello, opened) = channel();
    for _ in 0..count {
        let (desk, hello) = (desk.clone(), hello.clone());
        let body = json!({ "messages": [{ "role": "user", "content": "Hi" }], "max_tokens": 8 });
        thread::spawn(move || hello.send(desk.ask("/v1/chat/completions", &body)));
    }
    drop(hello);
    let listen = listener.local_addr()?;
    thread::spawn(move || {
        let mut last = String::new();
        for answer in opened {
            match answer {
                Reached { code: 200, .. } => {
                    println!("answering at http://{listen}/v1");
                    return;
                }
                Reached { body, .. } => last = body.to_string(),
            }
        }
        eprintln!("no machine could open the model: {last}");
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

/// Those that wait for the answer to a piece, in the order of the pieces.
type Waiting = Mutex<HashMap<usize, Sender<Reached>>>;

/// An answer, and the machine that gave it.
struct Reached {
    code: u32,
    body: Value,
    host: Option<String>,
}

impl Reached {
    fn here(code: u32, body: Value) -> Self {
        Self { code, body, host: None }
    }

    fn failed(code: u32, why: &str) -> Self {
        Self::here(code, json!({ "error": { "message": why, "type": "sobras" } }))
    }
}

struct Ask {
    item: String,
    to: Sender<Reached>,
}

/// Adds to the job what is asked, with all that gathers while a message travels.
fn add(line: &Line, job: u64, asked: Receiver<Ask>, waiting: &Waiting) -> Result<()> {
    let mut from = 0;
    while let Ok(first) = asked.recv() {
        let some: Vec<Ask> = std::iter::once(first).chain(asked.try_iter()).collect();
        let items: Items = some.iter().map(|ask| &ask.item).collect();
        let count = items.len();
        let mut all = waiting.lock().expect("a list is never left broken");
        all.extend(some.into_iter().enumerate().map(|(place, ask)| (from + place, ask.to)));
        drop(all);
        let request = Request::Add { job, from, items };
        line.patiently(|| line.ask(&request))?;
        from += count;
    }
    Ok(())
}

/// Gives each answer to whoever waits for it.
fn give(line: &Line, job: u64, waiting: &Waiting) -> Result<()> {
    let (sender, news) = channel();
    thread::scope(|scope| {
        let follower = scope.spawn(move || submit::follow(line, job, &sender));
        for news in news {
            let News::Finished(finished) = news else { continue };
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
                // Whoever asked may have left.
                let mut reached =
                    reached.unwrap_or_else(|why| Reached::failed(503, &why.to_string()));
                reached.host = finished.host;
                to.map(|to| to.send(reached));
            }
        }
        follower.join().expect("it does not panic")
    })
}

fn read(line: &Line, output: Printed) -> Result<Reached> {
    let mut whole: Value = serde_json::from_str(&text(line, output)?)?;
    let code = whole["code"].as_u64().ok_or_else(surprise)?;
    Ok(Reached::here(code as u32, whole["body"].take()))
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

struct Desk {
    name: String,
    key: Option<String>,
    asks: Sender<Ask>,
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
        while let Some(call) = hear(&mut from, &mut to)? {
            let stays = call.heads.get("connection").is_none_or(|how| *how != "close");
            let (Reached { code, body, host }, stream) = self.reply(&call);
            let (kind, body) = match stream {
                true => ("text/event-stream", pour(&body)),
                false => ("application/json", body.to_string()),
            };
            let after = if stays { "keep-alive" } else { "close" };
            let host = host.map_or(String::new(), |host| format!("X-Sobras-Machine: {host}\r\n"));
            write!(
                to,
                "HTTP/1.1 {code} {}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                 Connection: {after}\r\n{host}\r\n{body}",
                if code == 200 { "OK" } else { "Error" },
                body.len()
            )?;
            if !stays {
                break;
            }
        }
        Ok(())
    }

    /// An answer, and whether it goes as a stream.
    fn reply(&self, call: &Call) -> (Reached, bool) {
        let refuse = |code, why| (Reached::failed(code, why), false);
        let tell = |body| (Reached::here(200, body), false);
        let given = call.heads.get("authorization").and_then(|text| text.strip_prefix("Bearer "));
        if self.key.as_ref().is_some_and(|key| !given.is_some_and(|given| is_same(key, given))) {
            return refuse(401, "the key is not the one of this address");
        }
        let path = call.path.split('?').next().unwrap_or_default();
        match (call.how.as_str(), path) {
            ("GET", "/health") => tell(json!({ "status": "ok" })),
            ("GET", "/v1/models") => {
                let model = json!({ "id": self.name, "object": "model", "owned_by": "sobras" });
                tell(json!({ "object": "list", "data": [model] }))
            }
            ("POST", "/v1/chat/completions" | "/v1/completions") => {
                // A web page that somebody visits cannot say this without permission.
                let kind = call.heads.get("content-type").map_or("", String::as_str);
                if !kind.to_ascii_lowercase().starts_with("application/json") {
                    return refuse(415, "the body has to be application/json");
                }
                let Ok(Value::Object(mut body)) = serde_json::from_slice(&call.body) else {
                    return refuse(400, "the body is not an object of JSON");
                };
                let stream = body.remove("stream") == Some(true.into());
                let options = body.remove("stream_options");
                let mut reached = self.ask(path, &body.into());
                if stream && options.is_none_or(|options| options["include_usage"] != true) {
                    reached.body.as_object_mut().map(|body| body.remove("usage"));
                }
                let stream = stream && reached.code == 200;
                (reached, stream)
            }
            (_, "/health" | "/v1/models" | "/v1/chat/completions" | "/v1/completions") => {
                refuse(405, "that is asked in another way")
            }
            _ => refuse(404, "there is nothing here: ask /v1/chat/completions"),
        }
    }

    /// Asks the pool, and waits for the answer.
    fn ask(&self, path: &str, body: &Value) -> Reached {
        let item = json!({ "path": path, "body": body }).to_string();
        let (to, reached) = channel();
        let gone = |_| Reached::failed(503, "the pool is gone");
        if self.asks.send(Ask { item, to }).is_err() {
            return gone(());
        }
        reached.recv().unwrap_or_else(|_| gone(()))
    }
}

/// Compares two keys in a time that does not say where they differ.
fn is_same(one: &str, other: &str) -> bool {
    blake3::hash(one.as_bytes()) == blake3::hash(other.as_bytes())
}

/// Reads a request, or None if there are no more.
fn hear(from: &mut impl BufRead, to: &mut impl Write) -> Result<Option<Call>> {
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
    if size > LARGEST_BODY {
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

/// A whole answer as a stream of one part, for those that only know how to read that.
fn pour(answer: &Value) -> String {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let created = answer["created"].as_u64().unwrap_or(now.map_or(0, |now| now.as_secs()));
    let part = |choices: Value| {
        let mut part = json!({
            "id": answer["id"], "created": created, "model": answer["model"], "choices": choices,
            "object": "chat.completion.chunk",
        });
        if answer["object"] == "text_completion" {
            part["object"] = "text_completion".into();
        }
        part
    };
    let list = answer["choices"].as_array().cloned().unwrap_or_default();
    let mut parts = Vec::new();
    for mut choice in list {
        let end = json!({ "index": choice["index"], "finish_reason": choice["finish_reason"] });
        let mut end = end;
        choice["finish_reason"] = Value::Null;
        if let Some(choice) = choice.as_object_mut()
            && let Some(mut message) = choice.remove("message")
        {
            // Of each call to a tool, the parts say which one it is.
            for (index, call) in
                message["tool_calls"].as_array_mut().into_iter().flatten().enumerate()
            {
                call["index"] = index.into();
            }
            choice.insert("delta".into(), message);
            end["delta"] = json!({});
        } else {
            end["text"] = "".into();
        }
        parts.push(part(json!([choice])));
        parts.push(part(json!([end])));
    }
    if !answer["usage"].is_null() {
        let mut last = part(json!([]));
        last["usage"] = answer["usage"].clone();
        parts.push(last);
    }
    let parts: String = parts.iter().map(|part| format!("data: {part}\n\n")).collect();
    parts + "data: [DONE]\n\n"
}
