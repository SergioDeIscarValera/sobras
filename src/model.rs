//! Many questions for a language model. Each machine opens the model with the
//! llama.cpp server that it has, and answers as many at once as it was told.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::channel;
use std::thread;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::Result;
use crate::items::Items;
use crate::process;
use crate::programs::{SOBRAS, VERSION, variable};
use crate::protocol::Program;
use crate::submit::Order;

/// What `sobras` is called with to answer questions.
pub const WORK: &str = "model";
/// The name that a machine gives to its llama.cpp server, and the one it has in PATH.
const SERVER: (&str, &str) = ("llama", "llama-server");

pub struct Questions {
    pub model: PathBuf,
    /// Requests for the server.
    pub items: Items,
    pub at_once: usize,
    pub hosts: Vec<String>,
    pub retries: u32,
    /// Whether each one says its path, and is answered with all that the server said.
    pub whole: bool,
    /// Whether more may come later.
    pub open: bool,
}

/// What to do on each machine.
pub fn order(questions: Questions) -> Result<Order> {
    let name = questions.model.file_name().and_then(|name| name.to_str());
    let name = format!("./{}", name.ok_or("the model has no usable name")?);
    let (at_once, whole) = (questions.at_once.to_string(), questions.whole.to_string());
    Ok(Order {
        command: [SOBRAS, WORK, &name, &at_once, &whole].map(Into::into).into(),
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
        check: 0.0,
        env: Vec::new(),
        skip: Vec::new(),
        follow: false,
        lanes: questions.at_once,
    })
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

#[derive(Deserialize)]
struct Asked {
    path: String,
    body: Value,
}

/// Answers the questions that it is told, several at once, as `warm` says.
pub fn work(model: &Path, at_once: usize, whole: bool) -> Result<()> {
    let server = match Server::open(model, at_once) {
        Ok(server) => server,
        Err(reason) => {
            println!("@sobras unable {reason}");
            return Ok(());
        }
    };
    println!("@sobras ready");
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

struct Server {
    child: Child,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn open(model: &Path, at_once: usize) -> Result<Self> {
        let program = std::env::var(variable(SERVER.0)).unwrap_or_else(|_| SERVER.1.into());
        // Nobody else takes it in the instant until the server does.
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?.port();
        let child = process::tie(&mut Command::new(&program))
            .arg("--model")
            .arg(model)
            .args(["--host", "127.0.0.1", "--port", &port.to_string(), "--no-webui"])
            // All share the memory, and it takes as much context as fits in the card.
            .args(["--parallel", &at_once.to_string(), "--kv-unified"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .map_err(|error| format!("it has no llama.cpp server: {program}: {error}"))?;
        let mut server = Self { child, port };
        while !server.call("GET", "/health", "", &|_| Ok(())).is_ok_and(|(code, _)| code == 200) {
            if let Some(status) = server.child.try_wait()? {
                return Err(format!("the llama.cpp server did not open the model: {status}").into());
            }
            thread::sleep(Duration::from_millis(50));
        }
        Ok(server)
    }

    /// Answers a question. One that the server refuses has an error for an answer,
    /// because it would be refused everywhere. Returns its tokens too.
    fn ask(
        &self,
        request: &str,
        whole: bool,
        give: &dyn Fn(&str),
        keep: Keep,
    ) -> Result<(f64, Value)> {
        const CHAT: &str = "/v1/chat/completions";
        let (code, mut from) = if whole {
            let Asked { path, mut body } = serde_json::from_str(request)?;
            let stream = body["stream"] == true;
            if stream {
                // To know how large it was.
                body["stream_options"] = json!({ "include_usage": true });
            }
            let (code, from) = self.call("POST", &path, &body.to_string(), keep)?;
            if stream && code == 200 {
                let (tokens, parts) = pour(from, give)?;
                return Ok((tokens, json!({ "code": code, "parts": parts })));
            }
            (code, from)
        } else {
            self.call("POST", CHAT, request, keep)?
        };
        let mut body = String::new();
        from.read_to_string(&mut body)?;
        if code >= 500 {
            return Err(format!("the llama.cpp server failed: {body}").into());
        }
        let body: Value = serde_json::from_str(&body).unwrap_or_else(|_| body.into());
        let answer =
            if whole { json!({ "code": code, "body": body }) } else { answer(code, &body) };
        Ok((tokens(&body).unwrap_or(1.0), answer))
    }

    /// Asks the server something, and returns the code and what has its body. It is in
    /// this machine, so a connection costs nothing.
    fn call(
        &self,
        how: &str,
        path: &str,
        body: &str,
        keep: Keep,
    ) -> Result<(u32, Box<dyn BufRead>)> {
        let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port))?;
        keep(&socket)?;
        write!(
            socket,
            "{how} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )?;
        hear(BufReader::new(socket))
    }
}

fn tokens(body: &Value) -> Option<f64> {
    body["usage"]["completion_tokens"].as_f64().map(|tokens| tokens.max(1.0))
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

/// The code of an answer, and what has the body, which ends when the connection does.
fn hear(mut from: impl BufRead + 'static) -> Result<(u32, Box<dyn BufRead>)> {
    let (mut code, mut chunked) = (None, false);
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
    }
    let code = code.ok_or("the server does not speak HTTP")?;
    Ok((
        code,
        if chunked { Box::new(BufReader::new(Chunks { from, left: 0 })) } else { Box::new(from) },
    ))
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
            let (code, mut from) = hear(Cursor::new(whole)).unwrap();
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
