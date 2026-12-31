//! Many questions for a language model. Each machine opens the model with the
//! llama.cpp server that it has, and answers as many at once as it was told.

use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::Result;
use crate::items::Items;
use crate::line::Line;
use crate::programs::{SOBRAS, VERSION, variable};
use crate::protocol::Program;
use crate::span::Span;
use crate::submit::{self, Order};

/// What `sobras` is called with to answer the questions of a range.
pub const WORK: &str = "model";
/// The name that a machine gives to its llama.cpp server, and the one it has in PATH.
const SERVER: (&str, &str) = ("llama", "llama-server");

pub struct Questions {
    pub model: PathBuf,
    pub file: PathBuf,
    /// The most tokens of an answer, if the question does not say it.
    pub tokens: u32,
    pub at_once: usize,
    pub hosts: Vec<String>,
    pub retries: u32,
}

/// Shares the questions out, and prints the answers in their order.
pub fn run(line: Arc<Line>, questions: Questions) -> Result<bool> {
    let count = read(&questions.file)?.len() as u64;
    if count == 0 {
        return Err(format!("{} has no questions", questions.file.display()).into());
    }
    let name = |path: &Path| {
        let name = path.file_name().and_then(|name| name.to_str());
        name.map(|name| format!("./{name}")).ok_or("a file has no usable name")
    };
    let (model, file) = (name(&questions.model)?, name(&questions.file)?);
    let (tokens, at_once) = (questions.tokens.to_string(), questions.at_once.to_string());
    let order = Order {
        command: [SOBRAS, WORK, &model, &file, &tokens, &at_once].map(Into::into).into(),
        items: Items::default(),
        split: Some(Span { from: 0, to: count }),
        join: None,
        inputs: vec![questions.model, questions.file],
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
    };
    submit::run(line, order)
}

/// The questions of a file, one in each line that has something.
fn read(path: &Path) -> Result<Vec<String>> {
    let text = fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(text.lines().filter(|line| !line.trim().is_empty()).map(Into::into).collect())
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
fn answer(code: u32, body: &str) -> Value {
    let body: Value = serde_json::from_str(body).unwrap_or_else(|_| body.into());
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
    item: String,
}

/// Answers the questions that it is told, as `warm` says.
pub fn work(model: &Path, file: &Path, tokens: u32, at_once: usize) -> Result<()> {
    let questions = read(file)?;
    let mut server = match Server::open(model, at_once) {
        Ok(server) => server,
        Err(reason) => {
            println!("@sobras unable {reason}");
            return Ok(());
        }
    };
    let mut to = std::io::stdout().lock();
    writeln!(to, "@sobras ready")?;
    to.flush()?;
    for line in std::io::stdin().lock().lines() {
        let task: Task = serde_json::from_str(&line?)?;
        let span: Span = task.item.parse()?;
        let some = questions.get(span.from as usize..span.to as usize).ok_or("no such question")?;
        let code = match server.ask(some, tokens, at_once) {
            Ok(answers) => {
                for answer in answers {
                    writeln!(to, "@sobras print {answer}")?;
                }
                0
            }
            Err(error) => {
                eprintln!("{error}");
                1
            }
        };
        writeln!(to, "@sobras {code}")?;
        to.flush()?;
    }
    Ok(())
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
        let child = Command::new(&program)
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
        while !server.post("GET", "/health", "").is_ok_and(|(code, _)| code == 200) {
            if let Some(status) = server.child.try_wait()? {
                return Err(format!("the llama.cpp server did not open the model: {status}").into());
            }
            thread::sleep(Duration::from_millis(50));
        }
        Ok(server)
    }

    /// Answers some questions, in their order. A question that the server refuses has
    /// an error in its place, because it would be refused everywhere.
    fn ask(&mut self, some: &[String], tokens: u32, at_once: usize) -> Result<Vec<Value>> {
        let pending: Mutex<VecDeque<_>> = Mutex::new(some.iter().enumerate().collect());
        let next = || pending.lock().expect("a list is never left broken").pop_front();
        let server = &*self;
        let answered = thread::scope(|scope| {
            let asks: Vec<_> = (0..at_once.min(some.len()))
                .map(|_| {
                    scope.spawn(|| {
                        let mut answers = Vec::new();
                        while let Some((index, line)) = next() {
                            let (code, body) = server.post(
                                "POST",
                                "/v1/chat/completions",
                                &request(line, tokens),
                            )?;
                            if code >= 500 {
                                return Err(format!("the llama.cpp server failed: {body}").into());
                            }
                            answers.push((index, answer(code, &body)));
                        }
                        Ok(answers)
                    })
                })
                .collect();
            asks.into_iter().map(|ask| ask.join().expect("it does not panic")).collect()
        });
        let answered: Vec<Result<Vec<(usize, Value)>>> = answered;
        let mut answers = Vec::new();
        for some in answered {
            answers.extend(some?);
        }
        answers.sort_by_key(|(index, _)| *index);
        Ok(answers.into_iter().map(|(_, answer)| answer).collect())
    }

    /// Asks the server something. It is in this machine, so a connection costs nothing.
    fn post(&self, how: &str, path: &str, body: &str) -> Result<(u32, String)> {
        let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port))?;
        write!(
            socket,
            "{how} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )?;
        let mut whole = Vec::new();
        socket.read_to_end(&mut whole)?;
        parse(&String::from_utf8_lossy(&whole))
    }
}

/// The code and the body of an answer that ended when the connection did.
fn parse(whole: &str) -> Result<(u32, String)> {
    let (head, body) = whole.split_once("\r\n\r\n").ok_or("the server hung up")?;
    let code = head.split(' ').nth(1).and_then(|code| code.parse().ok());
    let chunked = head.to_ascii_lowercase().contains("transfer-encoding: chunked");
    let body = if chunked { join_chunks(body)? } else { body.into() };
    Ok((code.ok_or("the server does not speak HTTP")?, body))
}

fn join_chunks(mut body: &str) -> Result<String> {
    let mut whole = String::new();
    loop {
        let (size, rest) = body.split_once("\r\n").ok_or("an answer was cut")?;
        let size = usize::from_str_radix(size.trim(), 16)?;
        if size == 0 {
            return Ok(whole);
        }
        whole += rest.get(..size).ok_or("an answer was cut")?;
        body = rest.get(size + 2..).ok_or("an answer was cut")?;
    }
}

#[cfg(test)]
mod tests {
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
            let (code, body) = parse(&whole).unwrap();
            let expected = json!({ "answer": "hi\n", "tokens": 2, "ended": "stop" });
            assert_eq!(answer(code, &body), expected);
        }
        assert!(parse("HTTP/1.1 200 OK\r\n").is_err());
        let refused = answer(400, r#"{"error":{"message":"too long"}}"#);
        assert_eq!(refused, json!({ "error": "too long" }));
    }
}
