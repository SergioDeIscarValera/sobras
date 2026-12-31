//! Measures the network between two machines, over plain TCP: `sobras listen`
//! on one, `sobras bench --peer` on the other. It only moves zeros, and it
//! never reads or runs anything of the machine.

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::Result;
use crate::report::Link;

pub const PORT: u16 = 7627;

const HELLO: &[u8; 7] = b"sobras1";
const PING: u8 = b'p';
const UPLOAD: u8 = b'u';
const DOWNLOAD: u8 = b'd';

const FLOW: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 3000 });
const SILENCE: Duration = Duration::from_secs(5);
const PINGS: usize = 300;
const CHUNK: usize = 256 * 1024;

fn prepare(stream: &TcpStream) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(SILENCE))?;
    stream.set_write_timeout(Some(SILENCE))
}

fn pump(stream: &mut TcpStream) -> std::io::Result<()> {
    let chunk = vec![0; CHUNK];
    let start = Instant::now();
    while start.elapsed() < FLOW {
        stream.write_all(&chunk)?;
    }
    stream.shutdown(Shutdown::Write)
}

/// Reads to the end, or for twice the time a flow lasts, and returns MB/s.
/// The clock starts at the first byte: the wait before it is not transfer.
fn drain(stream: &mut TcpStream) -> std::io::Result<f64> {
    let mut chunk = vec![0; CHUNK];
    stream.read_exact(&mut chunk[..1])?;
    let start = Instant::now();
    let mut bytes = 0;
    while start.elapsed() < FLOW * 2 {
        match stream.read(&mut chunk)? {
            0 => break,
            count => bytes += count,
        }
    }
    Ok(bytes as f64 / start.elapsed().as_secs_f64() / 1e6)
}

fn answer(mut stream: TcpStream) -> std::io::Result<()> {
    prepare(&stream)?;
    let mut hello = [0; HELLO.len() + 1];
    stream.read_exact(&mut hello)?;
    let (greeting, order) = hello.split_at(HELLO.len());
    if greeting != HELLO {
        return Err(ErrorKind::InvalidData.into());
    }
    match order[0] {
        PING => {
            let mut ping = [0; 32];
            for _ in 0..PINGS {
                match stream.read_exact(&mut ping) {
                    Err(error) if error.kind() == ErrorKind::UnexpectedEof => break,
                    read => read?,
                }
                stream.write_all(&ping)?;
            }
            Ok(())
        }
        UPLOAD => {
            let rate = drain(&mut stream)?;
            stream.write_all(&rate.to_le_bytes())
        }
        DOWNLOAD => pump(&mut stream),
        _ => Err(ErrorKind::InvalidData.into()),
    }
}

/// Answers one machine at a time, so that two never share the measurement.
fn serve(listener: TcpListener) {
    for stream in listener.incoming() {
        let result = stream.and_then(|stream| {
            eprintln!("measuring with {}", stream.peer_addr()?);
            answer(stream)
        });
        if let Err(error) = result {
            eprintln!("a measurement ended early: {error}");
        }
    }
}

pub fn listen(address: &str) -> Result<()> {
    let listener = TcpListener::bind(address)
        .map_err(|error| format!("cannot listen on {address}: {error}"))?;
    println!("listening on {}, stop with Ctrl+C", listener.local_addr()?);
    println!("on the other machine: sobras bench --peer <address of this one>");
    serve(listener);
    Ok(())
}

fn call(peer: &str, order: u8) -> Result<TcpStream> {
    let target = if peer.contains(':') { peer.to_owned() } else { format!("{peer}:{PORT}") };
    let address = target.to_socket_addrs()?.next().ok_or("the name has no address")?;
    let mut stream = TcpStream::connect_timeout(&address, SILENCE)?;
    prepare(&stream)?;
    stream.write_all(&[HELLO.as_slice(), &[order]].concat())?;
    Ok(stream)
}

fn round_trips(peer: &str) -> Result<Vec<f64>> {
    let mut stream = call(peer, PING)?;
    let mut ping = [0; 32];
    let mut trips = Vec::with_capacity(PINGS);
    let start = Instant::now();
    while trips.len() < PINGS && start.elapsed() < FLOW {
        let sent = Instant::now();
        stream.write_all(&ping)?;
        stream.read_exact(&mut ping)?;
        trips.push(sent.elapsed().as_secs_f64() * 1e3);
    }
    trips.sort_by(f64::total_cmp);
    Ok(trips)
}

pub fn measure(peer: &str) -> Result<Link> {
    let trips = round_trips(peer)?;

    let mut stream = call(peer, UPLOAD)?;
    pump(&mut stream)?;
    let mut rate = [0; 8];
    stream.read_exact(&mut rate)?;

    Ok(Link {
        peer: peer.into(),
        round_trip_ms: trips[trips.len() / 2],
        slow_round_trip_ms: trips[trips.len() * 95 / 100],
        up_mb_s: f64::from_le_bytes(rate),
        down_mb_s: drain(&mut call(peer, DOWNLOAD)?)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || serve(listener));
        address
    }

    #[test]
    fn measures_both_ways_after_a_stranger_calls() {
        let address = server();
        TcpStream::connect(&address).unwrap().write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        let link = measure(&address).unwrap();
        assert!(link.up_mb_s > 10.0 && link.down_mb_s > 10.0);
        assert!(link.round_trip_ms > 0.0 && link.round_trip_ms <= link.slow_round_trip_ms);
    }

    #[test]
    fn a_peer_that_is_not_there_is_an_error() {
        let free = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        assert!(measure(&free.to_string()).is_err());
    }
}
