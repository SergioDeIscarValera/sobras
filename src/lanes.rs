//! Bytes in order over several connections. One alone does not use a road that is long:
//! each has little room for what is on its way, and slows down when something is lost.

use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read, Write};
use std::sync::mpsc::sync_channel;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread;

/// What goes by one of them each time, at most.
const CHUNK: usize = 64 * 1024;
/// How many that came early may wait for the one that is late.
const EARLY: u64 = 64;
const HEAD: usize = 12;

/// Passes on what arrives as soon as it does, by one connection.
fn pass(from: &mut impl Read, to: &mut impl Write) -> io::Result<()> {
    let mut chunk = vec![0; CHUNK];
    loop {
        let count = read(from, &mut chunk)?;
        if count == 0 {
            return Ok(());
        }
        to.write_all(&chunk[..count])?;
        to.flush()?;
    }
}

fn read(from: &mut impl Read, chunk: &mut [u8]) -> io::Result<usize> {
    loop {
        match from.read(chunk) {
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            read => return read,
        }
    }
}

/// Sends all that there is to read. Each part goes by the first one that is free, with its
/// place and its length.
pub fn send<T: Write + Send>(from: &mut impl Read, lanes: &mut [T]) -> io::Result<()> {
    if let [lane] = lanes {
        return pass(from, lane);
    }
    // Nothing waits here: what was not read yet can still go by another one.
    let (parts, next) = sync_channel::<Vec<u8>>(0);
    let next = Mutex::new(next);
    let each = |lane: &mut T| -> io::Result<()> {
        loop {
            let part = next.lock().expect("it is never left broken").recv();
            let Ok(part) = part else { return Ok(()) };
            lane.write_all(&part)?;
            lane.flush()?;
        }
    };
    thread::scope(|scope| {
        let each = &each;
        let all: Vec<_> = lanes.iter_mut().map(|lane| scope.spawn(move || each(lane))).collect();
        let mut read_all = || {
            for place in 0u64.. {
                let mut part = vec![0; HEAD + CHUNK];
                let count = read(from, &mut part[HEAD..])?;
                part[..8].copy_from_slice(&place.to_le_bytes());
                part[8..HEAD].copy_from_slice(&(count as u32).to_le_bytes());
                part.truncate(HEAD + count);
                // If all of them broke, they say why.
                if parts.send(part).is_err() || count == 0 {
                    break;
                }
            }
            io::Result::Ok(())
        };
        let read = read_all();
        drop(parts);
        let sent = all.into_iter().map(|lane| lane.join().expect("it does not panic"));
        sent.fold(read, io::Result::and)
    })
}

/// What arrived, until its turn.
#[derive(Default)]
struct Early {
    next: u64,
    parts: BTreeMap<u64, Vec<u8>>,
    /// Whether it is over, for good or not.
    over: bool,
}

/// Writes what the other side sent, in its order.
pub fn receive<T: Read + Send>(lanes: &mut [T], to: &mut impl Write) -> io::Result<()> {
    if let [lane] = lanes {
        return pass(lane, to);
    }
    let (early, bell) = (Mutex::new(Early::default()), Condvar::new());
    let lock = || -> MutexGuard<'_, Early> { early.lock().expect("it is never left broken") };
    let wait = |early| bell.wait(early).expect("it is never left broken");
    let finish = || {
        lock().over = true;
        bell.notify_all();
    };
    let each = |lane: &mut T| -> io::Result<()> {
        loop {
            let mut head = [0; HEAD];
            // The last part went by another one, and this has no more.
            if read(lane, &mut head[..1])? == 0 {
                return Ok(());
            }
            lane.read_exact(&mut head[1..])?;
            let (place, length) = head.split_at(8);
            let place = u64::from_le_bytes(place.try_into().expect("8 bytes"));
            let length = u32::from_le_bytes(length.try_into().expect("4 bytes")) as usize;
            if length > CHUNK {
                return Err(io::Error::other("a part is too long"));
            }
            let mut part = vec![0; length];
            lane.read_exact(&mut part)?;
            let mut early = lock();
            while !early.over && place >= early.next + EARLY {
                early = wait(early);
            }
            if early.over {
                return Ok(());
            }
            early.parts.insert(place, part);
            bell.notify_all();
        }
    };
    thread::scope(|scope| {
        let (each, finish) = (&each, &finish);
        let all: Vec<_> = lanes
            .iter_mut()
            .map(|lane| {
                // One that breaks leaves a hole that nobody fills.
                scope.spawn(move || each(lane).inspect_err(|_| finish()))
            })
            .collect();
        let mut write_all = || {
            loop {
                let mut early = lock();
                let part = loop {
                    let next = early.next;
                    if let Some(part) = early.parts.remove(&next) {
                        break part;
                    }
                    if early.over {
                        return Err(io::Error::from(ErrorKind::UnexpectedEof));
                    }
                    early = wait(early);
                };
                early.next += 1;
                drop(early);
                bell.notify_all();
                if part.is_empty() {
                    return Ok(());
                }
                to.write_all(&part)?;
                to.flush()?;
            }
        };
        let written = write_all();
        finish();
        if written.is_ok() {
            all.into_iter().for_each(|lane| drop(lane.join()));
        }
        written
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::time::Duration;

    fn lanes(count: usize) -> (Vec<TcpStream>, Vec<TcpStream>) {
        let door = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = door.local_addr().unwrap();
        (0..count)
            .map(|_| {
                let here = TcpStream::connect(address).unwrap();
                (here, door.accept().unwrap().0)
            })
            .unzip()
    }

    /// One that is slower each time.
    struct Slow(TcpStream, u64);

    impl Read for Slow {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            thread::sleep(Duration::from_micros(self.1));
            self.0.read(bytes)
        }
    }

    #[test]
    fn what_goes_by_several_arrives_in_order() {
        let sent: Vec<u8> = (0..6_000_000u32).map(|at| (at ^ (at >> 9)) as u8).collect();
        for count in [1, 2, 7] {
            let (mut from, to) = lanes(count);
            let mut to: Vec<Slow> =
                to.into_iter().enumerate().map(|(at, lane)| Slow(lane, at as u64 * 70)).collect();
            let mut heard = Vec::new();
            thread::scope(|scope| {
                scope.spawn(|| {
                    send(&mut &sent[..], &mut from).unwrap();
                    drop(from);
                });
                receive(&mut to, &mut heard).unwrap();
            });
            assert!(heard == sent, "{count} lanes: {} bytes", heard.len());
        }
    }

    #[test]
    fn one_that_breaks_is_an_error_and_not_an_end() {
        let (mut from, mut to) = lanes(3);
        let breaks = from[1].try_clone().unwrap();
        thread::scope(|scope| {
            scope.spawn(|| {
                from[0].write_all(&[&1u64.to_le_bytes()[..], &3u32.to_le_bytes(), b"two"].concat())
            });
            // In the middle of a part.
            (&breaks).write_all(&0u64.to_le_bytes()).unwrap();
            breaks.shutdown(std::net::Shutdown::Both).unwrap();
            let all: Vec<_> = to.iter().map(|lane| lane.try_clone().unwrap()).collect();
            scope.spawn(move || {
                thread::sleep(Duration::from_millis(200));
                all.iter().for_each(|lane| drop(lane.shutdown(std::net::Shutdown::Both)));
            });
            let mut heard = Vec::new();
            assert!(receive(&mut to, &mut heard).is_err());
            assert!(heard.is_empty());
        });
    }
}
