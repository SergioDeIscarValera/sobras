//! What machines say to each other. One side asks and the other answers, one
//! message each, and the bytes of a file follow the message that names it.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

use crate::id::{Hash, Key};
use crate::items::Items;
use crate::link::{Mate, Ring, Way};
use crate::need::Need;
use crate::span::Span;
use crate::store::{Blob, Named};
use crate::swarm::Neighbour;
use crate::trail::Trail;

pub const PORT: u16 = 7628;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    pub host: String,
    pub os: String,
    pub threads: usize,
    /// Differs each time the program starts, so that a restart is noticed.
    pub run: u64,
    /// The versions it has of the programs that a job may ask for.
    #[serde(default)]
    pub programs: BTreeMap<String, BTreeSet<String>>,
    /// Where it answers other machines that want parts of a file.
    #[serde(default)]
    pub port: u16,
    /// The most that it may lend.
    #[serde(default)]
    pub memory: u64,
    /// Its address in the network of its house.
    #[serde(default)]
    pub near: Option<Ipv4Addr>,
    /// Whether its card calculates by itself in bf16, the numbers of 16 bits in which models
    /// learn. None if it does not say.
    #[serde(default)]
    pub bf16: Option<bool>,
}

/// A program that has to be the same in every machine, or the parts of a
/// result would not match.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Program {
    pub name: String,
    /// Nothing for one that its machine only gives a name to.
    pub version: String,
}

/// One command, run once for each item, with `{}` standing for the item
/// and `{words}` for the arguments that are in it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub command: Vec<String>,
    pub items: Items,
    /// Numbers to do in place of the items, cut in pieces while they are done.
    /// `{from}` and `{to}` stand for the first and the last one of a piece.
    pub split: Option<Span>,
    /// The parts of it that are done already, in order.
    pub done: Vec<Span>,
    pub inputs: Vec<Named>,
    /// Threads of a machine that each piece takes, or all of them.
    pub threads: Option<usize>,
    /// Whether to give each piece only what the first ones were seen to use.
    pub measured: bool,
    pub os: Option<String>,
    /// Only on these machines, if there are any.
    pub hosts: Vec<String>,
    /// What the first word of the command stands for, if not for itself.
    pub program: Option<Program>,
    /// Whether the command stays open and is told the items one by one. See `warm`.
    pub warm: bool,
    /// Whether a machine may do two pieces at once, if it finds that faster.
    pub pairs: bool,
    /// How many more times a piece that fails is tried.
    pub retries: u32,
    /// The part of what each machine does that another one does too, to compare.
    pub check: f64,
    /// Variables for the command.
    pub env: Vec<(String, String)>,
    /// Which of the files it makes are not wanted, with `*` for any text.
    pub skip: Vec<String>,
    /// The files, with `*` too, from which a piece that is cut can go on.
    pub checkpoint: Vec<String>,
    /// What some of its items left when they were cut before.
    pub saved: Vec<(usize, Left)>,
    /// Whether to tell what the pieces print before they end.
    pub follow: bool,
    /// Pieces that a command that stays open does at once, if it does several.
    pub lanes: usize,
    /// If it is for a team, the machine of each item: all of them work at once and talk to
    /// each other, and if one fails all do. See `link`.
    pub team: Vec<Key>,
    /// Whether more items will come, until somebody cancels it.
    pub open: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PieceId {
    pub job: u64,
    pub index: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Piece {
    pub id: PieceId,
    pub command: Vec<String>,
    pub program: Option<Program>,
    /// What to tell a command that stays open.
    pub item: Option<String>,
    /// Whether it needs files. Which ones is asked once for the whole job.
    pub inputs: bool,
    pub pairs: bool,
    pub threads: usize,
    /// Whether its threads are a guess, to change once it is seen what it uses.
    pub measured: bool,
    /// The most that others of its job were seen to use.
    pub memory: u64,
    pub env: Vec<(String, String)>,
    pub skip: Vec<String>,
    pub checkpoint: Vec<String>,
    /// Those that it left before in another place, to go on from there.
    pub saved: Vec<Named>,
    pub follow: bool,
    /// Whether its command does others of its job at the same time.
    pub shared: bool,
    /// Whether to keep the command open until the job is over.
    pub stays: bool,
    /// Whether others of its job have to reach it.
    pub team: bool,
}

/// What a command printed. Short text travels inside the message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Printed {
    Text(String),
    Stored(Blob),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Outcome {
    Ended {
        code: i32,
        output: Printed,
        errors: Printed,
        files: Vec<Named>,
        seconds: f64,
        /// How large it was next to others of its job, if the command says it.
        size: f64,
        need: Option<Need>,
    },
    /// The machine ran out of memory and stopped it. It, or another at its side,
    /// was using this much.
    Squeezed { memory: u64, alone: bool },
    /// This machine cannot do it, and another one may.
    Unable(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Finished {
    pub index: usize,
    /// The numbers it did, if the job is a range of them.
    pub span: Option<Span>,
    /// Where it ran last, if it ran.
    pub host: Option<String>,
    pub tries: u32,
    pub result: Result<Outcome, String>,
    /// If another machine had to do it too.
    pub checked: Option<Checked>,
    /// The machines that did a part of it before, and for how many seconds.
    pub moved: Vec<(String, f64)>,
}

/// What a piece left to go on from there.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Left {
    pub files: Vec<Named>,
    /// The part of the piece that was done, or 0 if nobody knows.
    pub at: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checked {
    /// The machine that gave the same, if there was another one to ask.
    pub by: Option<String>,
    /// Those that gave something else.
    pub wrong: Vec<String>,
}

/// The last line that a piece has printed, while it runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Said {
    pub index: usize,
    pub host: String,
    pub line: String,
}

/// Something that a piece gives before it ends. It may be lost on the way, so a piece
/// gives it all again at the end.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    pub index: usize,
    pub host: String,
    /// How many it gave before this one.
    pub from: usize,
    pub text: String,
}

impl Finished {
    /// Its place in the job, which goes on where another ends.
    pub fn place(&self) -> Span {
        let index = self.index as u64;
        self.span.unwrap_or(Span { from: index, to: index + 1 })
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Listed {
    pub key: Key,
    pub role: Option<Role>,
    pub machine: Option<Machine>,
    /// Pieces in hand, if it is connected.
    pub working: Option<usize>,
    /// What slows it down.
    pub slow: Vec<String>,
    /// Whether it takes no more work, because of who uses it, its battery or its team.
    pub paused: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Role {
    /// Receives work.
    Worker,
    /// Also sends it, which is to run anything on every machine.
    Sender,
    /// Also says who comes in. Only the coordinator itself.
    Owner,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    Join(Machine),
    /// Asks for work, and says what it already has. The answer may wait.
    Next {
        holding: Vec<PieceId>,
        /// It wants no more for now, and only asks whether to go on.
        paused: bool,
        /// The job of which it does two pieces at once.
        paired: Option<u64>,
        /// Memory for pieces, with what they use now.
        room: u64,
        /// Seconds that a question and its answer take to travel.
        trip: f64,
        /// The open jobs that have a command here waiting for more.
        waits: Vec<u64>,
    },
    Report {
        /// The command ended and its threads are free, but its files are still on the way.
        exited: Vec<PieceId>,
        /// What pieces that go on were seen to use.
        needs: Vec<(PieceId, Need)>,
        /// The last line that those that are followed have printed.
        lines: Vec<(PieceId, String)>,
        /// What others give before they end, each with how many it gave before.
        parts: Vec<(PieceId, usize, String)>,
        /// What others left to go on from there if they are cut, and the part that they had
        /// done, if it says it.
        saved: Vec<(PieceId, Vec<Named>, Option<f64>)>,
        done: Vec<(PieceId, Outcome)>,
        /// The same as when it asks for work: a piece may have closed another command.
        waits: Vec<u64>,
    },
    Leave,
    /// The machines of the team of a job.
    Team(u64),
    /// This machine cannot call that one, which should call it. Or it was asked to, and
    /// this is why it cannot either.
    Ring {
        key: Key,
        way: Way,
        failed: Option<String>,
    },
    /// What slows this machine down now, or nothing any more.
    Slow(Vec<String>),
    /// The files that each piece of a job needs.
    Inputs(u64),

    /// Which of these files does the coordinator lack?
    Lacks(Vec<Hash>),
    /// The bytes follow.
    Put(Blob),
    Get(Hash),
    /// It wants this large file. Who else has some of it?
    Share(Hash),
    /// Any of these parts of a large file.
    Part {
        hash: Hash,
        lacks: Vec<usize>,
    },
    /// Is this key of the pool? Asked before giving it anything.
    Knows(Key),

    Submit(Box<Job>),
    /// More items for a job that is open, after the first `from`. It may be said twice.
    Add {
        job: u64,
        from: usize,
        items: Items,
        /// What each one shares with others, if they are requests for a model.
        #[serde(default)]
        trails: Vec<Trail>,
    },
    /// Nobody waits any more for these pieces of a job that is open.
    Forget {
        job: u64,
        pieces: Vec<usize>,
    },
    /// What finished after the first `seen`. It may wait.
    Watch {
        job: u64,
        seen: usize,
    },
    Cancel(u64),

    Machines,
    Approve {
        key: String,
        role: Role,
    },
    Revoke {
        key: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    Ok,
    /// It is in the pool. With a nearer way to the coordinator than the one it came by, if any.
    Here(Option<String>),
    /// Known, but nobody has approved it yet.
    Unapproved,
    Refused(String),
    Work {
        /// As many as it has room for, and some to start when those end.
        pieces: Vec<Piece>,
        /// Pieces it holds that are no longer wanted.
        drop: Vec<PieceId>,
        /// Those that wait for more and will get no more.
        over: Vec<u64>,
        /// Machines that want a file that this one has, to call them.
        calls: Vec<Neighbour>,
        /// Machines of a team that cannot call this one.
        rings: Vec<Ring>,
    },
    Inputs(Vec<Named>),
    Team(Vec<Mate>),
    Lacking(Vec<Hash>),
    /// The bytes follow.
    Bytes(Blob),
    /// The bytes follow.
    Part(usize),
    Neighbours(Vec<Neighbour>),
    Job(u64),
    Progress {
        finished: Vec<Finished>,
        lines: Vec<Said>,
        parts: Vec<Part>,
        /// What the pieces left to go on from there.
        saved: Vec<(usize, Left)>,
        /// What whoever sent the job should know of the machines.
        notes: Vec<String>,
        running: usize,
        machines: usize,
        /// The pieces known until now, and one more if there is something to cut.
        total: usize,
    },
    Machines(Vec<Listed>),
}
