//! A whole pool on this machine: the real program, several times.

use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
#[cfg(unix)]
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};

struct Pool {
    folder: PathBuf,
    address: String,
    key: String,
    programs: Vec<(String, Child)>,
}

impl Drop for Pool {
    fn drop(&mut self) {
        for (_, program) in &mut self.programs {
            let _ = program.kill();
            let _ = program.wait();
        }
        let _ = fs::remove_dir_all(&self.folder);
    }
}

fn sobras(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sobras"));
    command.env("SOBRAS_HOME", home);
    command
}

impl Pool {
    /// A coordinator and these machines, approved and connected.
    fn with(machines: &[&str]) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("sobras-pool-{}-{number}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        fs::create_dir_all(folder.join("here")).unwrap();
        let mut serve = sobras(&folder.join("owner"))
            .args(["serve", "--listen", "127.0.0.1:0"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(serve.stdout.take().unwrap()).lines().map(Result::unwrap);
        let first = lines.next().unwrap();
        let address = first.split_whitespace().nth(2).unwrap().trim_end_matches('.').to_owned();
        let join = lines.find(|line| line.contains("sobras join")).unwrap();
        let key = join.split_whitespace().last().unwrap().to_owned();
        // Or it would stop when nobody reads what it says.
        thread::spawn(move || lines.for_each(drop));
        let programs = vec![("owner".into(), serve)];
        let mut pool = Self { folder, address, key, programs };
        machines.iter().for_each(|machine| pool.join(machine, &[]));
        pool.wait_for(machines.len(), "asks to join");
        for line in pool.machines() {
            assert!(pool.owner(&["approve", &line[..8]]).status.success());
        }
        pool.wait_for(machines.len(), "idle");
        pool
    }

    fn join(&mut self, machine: &str, more: &[&str]) {
        let program = sobras(&self.folder.join(machine))
            .args(["join", &self.address, &self.key, "--threads", "2", "--on-battery"])
            .args(more)
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.programs.push((machine.into(), program));
    }

    fn kill(&mut self, machine: &str) {
        let position = self.programs.iter().position(|(name, _)| name == machine).unwrap();
        let (_, mut program) = self.programs.remove(position);
        program.kill().unwrap();
        program.wait().unwrap();
    }

    fn command(&self, home: &str, words: &[&str]) -> Command {
        let mut command = sobras(&self.folder.join(home));
        command.args(words).current_dir(self.folder.join("here"));
        command
    }

    fn owner(&self, words: &[&str]) -> Output {
        self.command("owner", words).output().unwrap()
    }

    fn machines(&self) -> Vec<String> {
        text(&self.owner(&["machines"]).stdout).lines().map(Into::into).collect()
    }

    fn wait_for(&self, count: usize, state: &str) {
        let start = Instant::now();
        while self.machines().iter().filter(|line| line.contains(state)).count() != count {
            assert!(start.elapsed() < Duration::from_secs(30), "{:?}", self.machines());
            thread::sleep(Duration::from_millis(100));
        }
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace("\r\n", "\n")
}

/// The words that run a script in the shell of this system. In the one of
/// Windows `echo 2> file` redirects channel 2, so the file goes first.
fn shell(script: &str) -> [&str; 3] {
    if cfg!(windows) { ["cmd", "/C", script] } else { ["sh", "-c", script] }
}

#[test]
fn sends_files_out_and_brings_results_back_in_order() {
    let pool = Pool::with(&["a", "b"]);
    fs::write(pool.folder.join("here/words"), "from the owner\n").unwrap();
    let script = if cfg!(windows) {
        "type words& echo item {}& >made-{}.txt echo made by {}"
    } else {
        "cat words; echo item {}; echo made by {} > made-{}.txt"
    };
    let run = ["run", "--each", "1..5", "--threads", "1", "--input", "words", "--to", "out", "--"];
    let output = pool.owner(&[&run[..], &shell(script)].concat());
    assert!(output.status.success(), "{}", text(&output.stderr));
    let expected: String = (1..=5).map(|item| format!("from the owner\nitem {item}\n")).collect();
    assert_eq!(text(&output.stdout), expected);
    for item in 1..=5 {
        let made = fs::read(pool.folder.join(format!("here/out/made-{item}.txt"))).unwrap();
        assert_eq!(text(&made).trim(), format!("made by {item}"));
    }
    assert_eq!(fs::read_dir(pool.folder.join("here/out")).unwrap().count(), 5);
}

/// More files than travel at once, some empty and some the same as others.
#[test]
fn a_folder_of_many_files_goes_and_comes_back() {
    let pool = Pool::with(&["a"]);
    let contents = |number: usize| "x".repeat(number / 2);
    fs::create_dir(pool.folder.join("here/many")).unwrap();
    for number in 0..200 {
        fs::write(pool.folder.join(format!("here/many/{number}")), contents(number)).unwrap();
    }
    let script = if cfg!(windows) { "xcopy /E /I /Q many back" } else { "cp -r many back" };
    let run = ["run", "--input", "many", "--to", "out", "--"];
    let output = pool.owner(&[&run[..], &shell(script)].concat());
    assert!(output.status.success(), "{}", text(&output.stderr));
    for number in 0..200 {
        let back = fs::read(pool.folder.join(format!("here/out/back/{number}"))).unwrap();
        assert_eq!(text(&back), contents(number));
    }
}

/// Large enough for the machines to give each other parts of it.
#[test]
fn a_large_file_reaches_every_machine() {
    let pool = Pool::with(&["a", "b", "c"]);
    let large: Vec<u8> = (0..5_000_001u32).flat_map(|at| (at ^ (at >> 7)).to_le_bytes()).collect();
    fs::write(pool.folder.join("here/large.bin"), &large).unwrap();
    // It stays long enough for every machine to need one.
    let script = if cfg!(windows) {
        "copy /b large.bin {} >nul & ping -n 4 127.0.0.1 >nul"
    } else {
        "cp large.bin {}; sleep 3"
    };
    let run = ["run", "--each", "1..3", "--input", "large.bin", "--to", "out", "--"];
    let output = pool.owner(&[&run[..], &shell(script)].concat());
    assert!(output.status.success(), "{}", text(&output.stderr));
    for piece in ["1", "2", "3"] {
        assert!(fs::read(pool.folder.join("here/out").join(piece)).unwrap() == large);
    }
    for machine in ["a", "b", "c"] {
        let files = fs::read_dir(pool.folder.join(machine).join("files")).unwrap().flatten();
        let names: Vec<_> = files.map(|file| file.file_name().into_string().unwrap()).collect();
        assert!(names.len() == 1 && !names[0].ends_with(".part"), "{names:?}");
    }
}

#[test]
fn finishes_when_a_machine_dies_in_the_middle() {
    let mut pool = Pool::with(&["a", "b"]);
    let script = if cfg!(windows) {
        "ping -n 2 127.0.0.1 >nul& >made-{}.txt echo {}& echo {}"
    } else {
        "sleep 1; echo {} > made-{}.txt; echo {}"
    };
    let run = ["run", "--each", "1..12", "--threads", "1", "--to", "out", "--"];
    let job = pool
        .command("owner", &[&run[..], &shell(script)].concat())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    pool.wait_for(2, "2 pieces in hand");
    pool.kill("a");
    let output = job.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    let numbers: Vec<String> =
        text(&output.stdout).lines().map(|line| line.trim().into()).collect();
    assert_eq!(numbers, (1..=12).map(|item| item.to_string()).collect::<Vec<_>>());
    assert_eq!(fs::read_dir(pool.folder.join("here/out")).unwrap().count(), 12);
}

/// Short pieces are sent before there is room for them, and die waiting too.
#[test]
fn loses_no_piece_that_was_waiting_in_a_machine_that_dies() {
    let mut pool = Pool::with(&["a", "b"]);
    let run = ["run", "--each", "1..400", "--threads", "1", "--"];
    let job = pool
        .command("owner", &[&run[..], &shell("echo {}")].concat())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    pool.wait_for(2, "in hand");
    pool.kill("b");
    let output = job.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    let numbers: Vec<String> =
        text(&output.stdout).lines().map(|line| line.trim().into()).collect();
    assert_eq!(numbers, (1..=400).map(|item| item.to_string()).collect::<Vec<_>>());
}

/// Each one calls all the others at once, and sends more than fits on the way.
#[test]
#[ignore = "the pieces of the next test run it"]
fn talks_to_its_team() {
    let value = |name: &str| std::env::var(name).unwrap();
    let seat: usize = value("SOBRAS_SEAT").parse().unwrap();
    let ports: Vec<u16> =
        value("SOBRAS_PORTS").split(',').map(|port| port.parse().unwrap()).collect();
    if seat == 1 {
        // The others call before it listens.
        thread::sleep(Duration::from_secs(1));
        if std::env::var_os("FAILS").is_some() {
            std::process::exit(7);
        }
    }
    let here = TcpListener::bind(("127.0.0.1", ports[seat])).unwrap();
    assert_eq!(value("SOBRAS_PORT"), ports[seat].to_string());
    let answers = thread::spawn(move || {
        for _ in 1..3 {
            let (mut socket, _) = here.accept().unwrap();
            thread::spawn(move || {
                let mut heard = Vec::new();
                socket.read_to_end(&mut heard).unwrap();
                heard.push(seat as u8);
                socket.write_all(&heard).unwrap();
            });
        }
        // What the last one writes has to arrive even if this program ends.
        thread::sleep(Duration::from_secs(1));
    });
    let others = (0..3).filter(|other| *other != seat);
    let calls: Vec<_> = others
        .map(|other| {
            let mut socket = TcpStream::connect(("127.0.0.1", ports[other])).unwrap();
            thread::spawn(move || {
                let mut said: Vec<u8> =
                    (0..3_000_000u32).map(|at| (at ^ (at >> 7)) as u8).collect();
                socket.write_all(&said).unwrap();
                socket.shutdown(Shutdown::Write).unwrap();
                let mut heard = Vec::new();
                socket.read_to_end(&mut heard).unwrap();
                said.push(other as u8);
                assert!(heard == said, "{} bytes", heard.len());
            })
        })
        .collect();
    calls.into_iter().for_each(|call| call.join().unwrap());
    answers.join().unwrap();
    println!("\nseat {seat} talked to all");
}

#[test]
fn the_pieces_of_a_team_talk_to_each_other() {
    let pool = Pool::with(&["a", "b", "c"]);
    let me = std::env::current_exe().unwrap();
    let talk =
        ["--", me.to_str().unwrap(), "talks_to_its_team", "--exact", "--ignored", "--nocapture"];
    let run = |more: &[&str]| {
        pool.owner(&[&["run", "--team", "--each", "0..2"], more, &talk[..]].concat())
    };
    let output = run(&[]);
    let (said, errors) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "{said}{errors}");
    for seat in 0..3 {
        assert!(said.contains(&format!("seat {seat} talked to all")), "{said}{errors}");
    }
    // One that fails ends the others, which would wait for it for ever.
    let start = Instant::now();
    let output = run(&["--env", "FAILS=1"]);
    let errors = text(&output.stderr);
    assert!(!output.status.success());
    assert!(errors.contains("ended with 7"), "{errors}");
    assert!(start.elapsed() < Duration::from_secs(15), "{errors}");
    pool.wait_for(3, "idle");
    let output = pool.owner(&[&["run", "--team", "--each", "0..3"], &talk[..]].concat());
    let errors = text(&output.stderr);
    assert!(errors.contains("the team is of 4, and 3 machines can do it"), "{errors}");
}

/// Nobody says that each piece uses one thread, nor how many fit.
#[cfg(unix)]
#[test]
fn sees_what_the_pieces_use_and_does_as_many_as_fit() {
    let pool = Pool::with(&["a"]);
    // Each one says how many were there at once.
    let script = "touch ../../{}.on; sleep 0.4; ls ../.. | grep -c on$; rm ../../{}.on";
    let run = |more: &[&str]| {
        let all = [&["run", "--each", "1..12"], more, &["--"], &shell(script)].concat();
        let output = pool.owner(&all);
        assert!(output.status.success(), "{}", text(&output.stderr));
        let output = text(&output.stdout);
        output.lines().map(|line| line.trim().parse().unwrap()).collect::<Vec<usize>>()
    };
    let threads = std::thread::available_parallelism().unwrap().get();
    let counts = run(&[]);
    assert_eq!(counts[0], 1);
    if threads > 1 {
        assert!(counts.iter().any(|count| *count > 1), "{counts:?}");
    }
    assert!(counts.iter().all(|count| *count <= threads), "{counts:?}");
    assert_eq!(run(&["--alone"]), [1; 12]);
}

/// Nobody says how large the pieces are, and one of the machines dies.
#[cfg(unix)]
#[test]
fn adds_up_a_range_that_is_cut_while_it_is_done() {
    let mut pool = Pool::with(&["a", "b"]);
    let sum =
        "n={from}; s=0; while [ $n -le {to} ]; do s=$((s + n)); n=$((n + 1)); done; echo $s $n";
    let words = |join: &'static str| {
        [&["run", "--split", "1..3e6", "--join", join, "--"], &shell(sum)[..]].concat()
    };
    let job = pool
        .command("owner", &words("sum"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    pool.kill("b");
    let output = job.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    let output = text(&output.stdout);
    assert_eq!(
        output.split_whitespace().next().unwrap(),
        (3_000_000u64 * 3_000_001 / 2).to_string()
    );
    let output = text(&pool.owner(&words("max")).stdout);
    assert_eq!(output.split_whitespace().last().unwrap(), "3000001");
    // One piece that fails would make the result wrong, so there is none.
    let bad = pool.owner(
        &[&["run", "--split", "1e9", "--join", "sum", "--"], &shell("exit {from}7")[..]].concat(),
    );
    assert!(!bad.status.success());
    assert_eq!(text(&bad.stdout), "");
}

/// With what each machine has: a card, or only the processor.
#[test]
fn a_kernel_is_done_for_every_number() {
    let pool = Pool::with(&["a", "b"]);
    let kernel = concat!(env!("CARGO_MANIFEST_DIR"), "/kernels/collatz.wgsl");
    for (join, expected) in [("sum", "131434424"), ("max", "524")] {
        let output = pool.owner(&["compute", kernel, "1..1e6", "--join", join]);
        assert!(output.status.success(), "{}", text(&output.stderr));
        assert_eq!(text(&output.stdout).trim(), expected);
    }
}

/// With only two nobody can say which one, and there is no result.
#[cfg(unix)]
#[test]
fn a_machine_that_is_wrong_is_found_out() {
    let pool = Pool::with(&["a", "b"]);
    let sum = |script: &str| {
        let mut words = vec!["run", "--split", "1..4e4", "--join", "sum", "--check", "100", "--"];
        words.extend(shell(script));
        pool.owner(&words)
    };
    let add = "n={from}; s=0; while [ $n -le {to} ]; do s=$((s + n)); n=$((n + 1)); done; echo $s";
    let output = sum(add);
    assert_eq!(text(&output.stdout).trim(), "800020000");
    assert!(text(&output.stderr).contains("done by two machines"));
    // They run in the same computer, and only the folder says which is which.
    let lie = format!("{add}; case $PWD in */b/*) echo 7;; esac");
    let output = sum(&lie);
    assert!(!output.status.success());
    assert!(text(&output.stderr).contains("different results"), "{}", text(&output.stderr));
}

/// It starts once in the whole job, and one that dies is started again.
#[cfg(unix)]
#[test]
fn a_command_that_stays_open_does_every_piece() {
    let pool = Pool::with(&["a"]);
    let script = r#"
        n=0; echo @sobras ready
        while read -r line; do
            n=$((n + 1)); item=${line#*:\"}; item=${item%%\"*}; folder=${line##*:\"}; folder=${folder%%\"*}
            [ $item = 5 ] && [ $n -gt 1 ] && exit 9
            echo $n > $folder/$item; echo chatter; echo @sobras 0
        done"#;
    let run = ["run", "--each", "1..8", "--warm", "--alone", "--to", "out", "--"];
    let output = pool.owner(&[&run[..], &shell(script)].concat());
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout), "");
    let turns = (1..=8).map(|item| {
        let turn = fs::read(pool.folder.join(format!("here/out/{item}"))).unwrap();
        text(&turn).trim().to_owned()
    });
    // The fifth took it down, and was tried again in a new one after the others.
    assert_eq!(turns.collect::<Vec<_>>(), ["1", "2", "3", "4", "1", "1", "2", "3"]);
}

#[cfg(unix)]
#[test]
fn does_the_steps_that_are_not_done() {
    let pool = Pool::with(&["a"]);
    let here = pool.folder.join("here");
    let write = |name: &str, text: &str| fs::write(here.join(name), text).unwrap();
    write(
        "all.steps",
        "[make]\nsobras run --each 1..3 --input base -- sh -c 'echo $(cat base){}' > made\n\
         [join] after make\nsobras run --input made --to joined -- sh -c 'tac made > all'\n\
         [look] after join\nsh -c 'cat joined/all && ! [ -f bad ]' > seen\n\
         [alone]\nsh -c 'echo alone' > alone\n\
         [last] after look\ntrue\n",
    );
    write("base", "x");
    let steps = |good: bool| {
        let output = pool.owner(&["steps", "all.steps"]);
        let said = text(&output.stderr);
        assert_eq!(output.status.success(), good, "{said}");
        let starts = said.lines().filter_map(|line| line.strip_suffix(": starts"));
        starts.collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(" ")
    };
    let read = |name: &str| fs::read_to_string(here.join(name)).unwrap();
    assert_eq!(steps(true), "alone join last look make");
    assert_eq!((read("seen"), read("alone")), ("x3\nx2\nx1\n".into(), "alone\n".into()));
    assert_eq!(steps(true), "");
    // What was made is not there, and the rest had to do with it, but it is the same again.
    fs::remove_file(here.join("joined/all")).unwrap();
    assert_eq!(steps(true), "join");
    // Another base changes all that comes from it. One that fails is tried again.
    write("base", "y");
    write("bad", "");
    assert_eq!(steps(false), "join look make");
    assert_eq!(read("seen"), "x3\nx2\nx1\n");
    fs::remove_file(here.join("bad")).unwrap();
    assert_eq!(steps(true), "last look");
    assert_eq!(read("seen"), "y3\ny2\ny1\n");
    // Of a step that fails, what went well is not done again.
    let (log, good) = (pool.folder.join("log"), pool.folder.join("good"));
    let script =
        format!("echo {{}} >> {}; [ {{}} != 2 ] || [ -f {} ]", log.display(), good.display());
    let step = format!("sobras run --each 1..3 --retries 0 --threads 2 -- sh -c '{script}'");
    write("all.steps", &format!("[one]\n{step}\n"));
    steps(false);
    fs::write(good, "").unwrap();
    steps(true);
    assert_eq!(fs::read_to_string(log).unwrap(), "1\n2\n3\n2\n");
    assert!(!here.join("all.steps.cut").exists());
}

/// Whoever sent it is ended in the middle, and the same order does the rest.
#[cfg(unix)]
#[test]
fn a_work_that_is_cut_does_only_what_was_missing() {
    let pool = Pool::with(&["a", "b"]);
    let (log, go) = (pool.folder.join("log"), pool.folder.join("go"));
    let log_now = || {
        let mut lines: Vec<_> =
            fs::read_to_string(&log).unwrap_or_default().lines().map(String::from).collect();
        lines.sort();
        lines
    };
    // What it prints is too long for a message, so it is a file too.
    let script = format!(
        "echo {{}} >> {}; [ {{}} = 4 ] && while [ ! -f {} ]; do sleep 0.1; done
        echo {{}} > made-{{}}; echo is {{}}; head -c 40000 /dev/zero | tr '\\0' {{}}",
        log.display(),
        go.display(),
    );
    let order = |items| {
        let run = ["run", "--each", items, "--threads", "1", "--keep", "kept", "--to", "out", "--"];
        pool.command("owner", &[&run[..], &shell(&script)].concat())
    };
    let mut cut = order("1,2,3,4,5,6").stdout(Stdio::null()).spawn().unwrap();
    let kept = || {
        let entries = fs::read_dir(pool.folder.join("here/kept")).into_iter().flatten().flatten();
        let lists = entries.filter(|entry| entry.path().is_file());
        lists.map(|list| fs::read_to_string(list.path()).unwrap().lines().count()).sum::<usize>()
    };
    let start = Instant::now();
    while kept() < 5 {
        assert!(start.elapsed() < Duration::from_secs(30), "{:?}", log_now());
        thread::sleep(Duration::from_millis(50));
    }
    let twice = order("1,2,3,4,5,6").output().unwrap();
    assert!(text(&twice.stderr).contains("is being done"), "{}", text(&twice.stderr));
    cut.kill().unwrap();
    cut.wait().unwrap();
    assert_eq!(log_now(), ["1", "2", "3", "4", "5", "6"]);
    // One that was made is not as it was, and there is a new one at the front.
    fs::write(pool.folder.join("here/out/made-2"), "other").unwrap();
    fs::write(&go, "").unwrap();
    fs::remove_file(&log).unwrap();
    let output = order("0,1,2,3,4,5,6").output().unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(text(&output.stderr).contains("4 of 7 were done before"), "{}", text(&output.stderr));
    assert_eq!(log_now(), ["0", "2", "4"]);
    let expected: String =
        (0..7).map(|item| format!("is {item}\n{}", item.to_string().repeat(40000))).collect();
    assert!(text(&output.stdout) == expected);
    for item in 0..7 {
        let made = fs::read_to_string(pool.folder.join(format!("here/out/made-{item}"))).unwrap();
        assert_eq!(made, format!("{item}\n"));
    }
    assert_eq!(fs::read_dir(pool.folder.join("here/out")).unwrap().count(), 7);
    assert_eq!(fs::read_dir(pool.folder.join("here/kept")).unwrap().count(), 0);
}

/// Waits until the list of what is kept names a file with this in it.
#[cfg(unix)]
fn wait_until_kept(pool: &Pool, text: &str) {
    let name = blake3::hash(text.as_bytes()).to_hex().to_string();
    let start = Instant::now();
    loop {
        let entries = fs::read_dir(pool.folder.join("here/kept")).into_iter().flatten().flatten();
        let mut lists = entries.filter(|entry| entry.path().is_file());
        if lists.any(|list| fs::read_to_string(list.path()).unwrap().contains(&name)) {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(60), "{text}");
        thread::sleep(Duration::from_millis(100));
    }
}

/// Its machine dies, and then whoever sent it: another goes on from the last that it left.
#[cfg(unix)]
#[test]
fn a_long_piece_goes_on_from_its_checkpoint() {
    let mut pool = Pool::with(&["a", "b"]);
    let (log, go) = (pool.folder.join("log"), pool.folder.join("go"));
    // At 10 and at 20 it waits, until it is told up to where it may go.
    let script = format!(
        "n=$(cat state/now 2>/dev/null || echo 0); echo $n $(basename $SOBRAS_HOME) >> {}
        while [ $n -lt 30 ]; do
            while [ $n -ge $(cat {}) ]; do sleep 0.1; done
            n=$((n + 1)); mkdir -p state; echo $n > new; mv new state/now
        done
        rm new; echo it ended at $n",
        log.display(),
        go.display(),
    );
    fs::write(&go, "10").unwrap();
    let run = ["run", "--checkpoint", "state/*", "--keep", "kept", "--to", "out", "--"];
    let words = [&run[..], &shell(&script)].concat();
    let mut cut = pool.command("owner", &words).stdout(Stdio::null()).spawn().unwrap();
    wait_until_kept(&pool, "10\n");
    let first = fs::read_to_string(&log).unwrap();
    let first = first.trim().strip_prefix("0 ").unwrap().to_owned();
    pool.kill(&first);
    fs::write(&go, "20").unwrap();
    wait_until_kept(&pool, "20\n");
    cut.kill().unwrap();
    cut.wait().unwrap();
    fs::write(&go, "30").unwrap();
    let output = pool.owner(&words);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout), "it ended at 30\n");
    let second = if first == "a" { "b" } else { "a" };
    assert_eq!(fs::read_to_string(&log).unwrap(), format!("0 {first}\n10 {second}\n20 {second}\n"));
    // What it left to go on is not a result.
    assert!(!pool.folder.join("here/out").exists());
    assert_eq!(fs::read_dir(pool.folder.join("here/kept")).unwrap().count(), 0);
}

/// A slow machine gives the last piece to a fast one that has nothing to do.
#[cfg(unix)]
#[test]
fn the_last_piece_moves_to_the_machine_that_is_faster() {
    let pool = Pool::with(&["a", "b"]);
    let log = pool.folder.join("log");
    // Each quarter takes 8 s in `a`, and in `b` nearly nothing.
    let script = format!(
        "n=$(cat state/progress 2>/dev/null || echo 0); who=$(basename $SOBRAS_HOME)
        echo {{}} $n $who >> {}; [ $who = a ] && each=8 || each=0.2
        for next in 0.25 0.5 0.75 1; do
            expr $next \\<= $n > /dev/null && continue
            sleep $each; mkdir -p state; echo $next > new; mv new state/progress
        done
        echo {{}} done",
        log.display(),
    );
    let run = ["run", "--each", "1,2", "--checkpoint", "state/*", "--"];
    let output = pool.owner(&[&run[..], &shell(&script)].concat());
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout), "1 done\n2 done\n");
    let log = fs::read_to_string(log).unwrap();
    let last = log.lines().last().unwrap();
    assert!(log.lines().count() == 3 && last.ends_with(" b") && !last.contains(" 0 "), "{log}");
}

/// The numbers that are missing are in several places.
#[cfg(unix)]
#[test]
fn a_range_that_failed_goes_on_with_the_numbers_that_were_missing() {
    let pool = Pool::with(&["a", "b"]);
    let (log, go) = (pool.folder.join("log"), pool.folder.join("go"));
    let script = format!(
        "[ {{from}} -le 300 ] && [ {{to}} -ge 300 ] && [ ! -f {} ] && sleep 1 && exit 1
        sleep 0.02; echo {{from}} {{to}} >> {}; seq {{from}} {{to}} | awk '{{ s += $1 }} END {{ print s }}'",
        go.display(),
        log.display(),
    );
    let run =
        ["run", "--split", "1..20000", "--join", "sum", "--retries", "0", "--keep", "kept", "--"];
    let order = || pool.owner(&[&run[..], &shell(&script)].concat());
    assert!(!order().status.success());
    fs::write(&go, "").unwrap();
    let output = order();
    let said = text(&output.stderr);
    assert!(output.status.success(), "{said}");
    assert!(said.contains("of 20000 were done before"), "{said}");
    assert_eq!(text(&output.stdout).trim(), (20000_u64 * 20001 / 2).to_string());
}

/// It says that it cannot, and that is not a failure of the pieces.
#[cfg(unix)]
#[test]
fn a_command_that_stays_open_may_leave_its_pieces_to_others() {
    let pool = Pool::with(&["a"]);
    let run = ["run", "--split", "9", "--warm", "--join", "sum", "--"];
    let ask = |script| pool.owner(&[&run[..], &shell(script)].concat());
    let output = ask("echo @sobras unable there is no card; read -r line");
    assert!(!output.status.success());
    assert!(text(&output.stderr).contains("there is no card"), "{}", text(&output.stderr));
    let output = ask(
        "echo @sobras ready; while read -r line; do echo no; echo @sobras print 1 2; echo @sobras 0; done",
    );
    assert!(output.status.success(), "{}", text(&output.stderr));
    let output = text(&output.stdout);
    let [one, two] = output.split_whitespace().collect::<Vec<_>>()[..] else { panic!("{output}") };
    assert_eq!(one.parse::<u32>().unwrap() * 2, two.parse::<u32>().unwrap());
}

/// Joins a machine with a server that says what the one of llama.cpp would: the program
/// that it starts only tells where to listen, and this answers there. Returns the most
/// questions that it had at once, the file with a line for each time it was started, and
/// how many `endless` questions were left.
#[cfg(unix)]
fn join_with_a_model(
    pool: &mut Pool,
    machines: &[&str],
) -> (Arc<AtomicU32>, PathBuf, Arc<AtomicU32>) {
    use std::os::unix::fs::PermissionsExt;
    machines.iter().for_each(|machine| pool.kill(machine));
    let (program, told) = (pool.folder.join("llama"), pool.folder.join("port"));
    let script = format!(
        r#"#!/bin/sh
        [ $1 = --list-devices ] && exec cat {0}/card
        [ $1 = --version ] && exec echo 'version: 1'
        for word; do
            case $last in --port|--listen-port) port=$word;; --model) model=$word;;
                --rpc) echo $word >> {0}/rpc;; esac
            last=$word
        done
        echo $port $model >> {1}
        exec sleep 60"#,
        pool.folder.display(),
        told.display()
    );
    fs::write(&program, script).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let [llama, sd] = ["llama", "sd"].map(|name| format!("{name}={}", program.display()));
    for machine in machines {
        pool.join(machine, &["--program", &llama, "--program", &sd]);
    }
    pool.wait_for(machines.len(), "idle");
    fs::write(pool.folder.join("here/model.gguf"), "a model").unwrap();

    let most = Arc::new(AtomicU32::new(0));
    let (seen, at) = (most.clone(), told.clone());
    let left = Arc::new(AtomicU32::new(0));
    let gone = left.clone();
    let now = Arc::new(AtomicU32::new(0));
    let listen = move |port: u16, model: String| {
        for socket in TcpListener::bind(("127.0.0.1", port)).unwrap().incoming() {
            let (mut socket, now, seen) = (socket.unwrap(), now.clone(), seen.clone());
            let (gone, model) = (gone.clone(), model.clone());
            thread::spawn(move || {
                let mut from = BufReader::new(socket.try_clone().unwrap());
                let (mut line, mut size, mut heads) = (String::new(), 0, String::new());
                while from.read_line(&mut line).unwrap() > 2 {
                    heads += &line;
                    if let Some(length) = line.strip_prefix("Content-Length: ") {
                        size = length.trim().parse().unwrap();
                    }
                    line.clear();
                }
                let mut body = vec![0; size];
                from.read_exact(&mut body).unwrap();
                let said: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                if said["voice"] == "both" {
                    // Each byte of the text is a sample.
                    let samples: Vec<u8> = said["input"]
                        .as_str()
                        .unwrap()
                        .bytes()
                        .flat_map(|byte| [byte, 1])
                        .collect();
                    write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\n\r\n").unwrap();
                    return socket.write_all(&wav(&samples)).unwrap();
                }
                if body.windows(8).any(|name| name == b"part.wav") {
                    // The first samples of the part say which one it is.
                    let data = body.windows(4).position(|name| name == b"WAVE").unwrap();
                    let answer =
                        serde_json::json!({ "text": format!(" part {}", body[data + 36]) });
                    write!(socket, "HTTP/1.1 200 OK\r\n\r\n{answer}").unwrap();
                    return;
                }
                if heads.starts_with("POST /v1/audio/") {
                    // Bytes that are not a text, and then the ones that came.
                    write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\n\r\n").unwrap();
                    socket.write_all(&[&[0, 255], heads.as_bytes(), &body].concat()).unwrap();
                    return;
                }
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                if heads.starts_with("POST /v1/images/") {
                    let answer = serde_json::json!({ "data": [{ "b64_json": body["prompt"] }] });
                    write!(socket, "HTTP/1.1 200 OK\r\n\r\n{answer}").unwrap();
                    return;
                }
                if body["messages"][0]["content"] == "endless" {
                    if body["stream"] == true {
                        let part = r#"data: {"id":"x","choices":[{"delta":{"content":"one"}}]}"#;
                        write!(socket, "HTTP/1.1 200 OK\r\n\r\n{part}\n\n").unwrap();
                    }
                    socket.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
                    if from.read(&mut [0]).is_ok_and(|count| count == 0) {
                        gone.fetch_add(1, Ordering::SeqCst);
                    }
                    return;
                }
                if body["stream"] == true {
                    // Word by word, and with a rest in the middle.
                    write!(socket, "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                        .unwrap();
                    let word =
                        |word| serde_json::json!([{ "index": 0, "delta": { "content": word } }]);
                    for choices in [word("one"), word("two"), serde_json::json!([])] {
                        let mut part = serde_json::json!({ "id": "x", "choices": choices });
                        if choices == serde_json::json!([]) {
                            part["usage"] = serde_json::json!({ "completion_tokens": 2 });
                        }
                        let part = format!("data: {part}\n\n");
                        write!(socket, "{:x}\r\n{part}\r\n", part.len()).unwrap();
                        thread::sleep(Duration::from_millis(400));
                    }
                    write!(socket, "e\r\ndata: [DONE]\n\n\r\n0\r\n\r\n").unwrap();
                    return;
                }
                let (mut code, mut answer) = (200, serde_json::json!({}));
                if let Some(question) = body["messages"][0]["content"].as_str() {
                    seen.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    // The first ones end last.
                    let turn = u64::from(question.bytes().last().unwrap() - b'0');
                    thread::sleep(Duration::from_millis(60_u64.saturating_sub(turn)));
                    now.fetch_sub(1, Ordering::SeqCst);
                    let message = serde_json::json!({ "content": format!("to {question}") });
                    answer = serde_json::json!({
                        "model": model,
                        "choices": [{ "index": 0, "message": message, "finish_reason": "stop" }],
                        "usage": { "completion_tokens": 2 },
                    });
                    if question == "refused" {
                        (code, answer) = (400, serde_json::json!({"error": {"message": "no"}}));
                    }
                }
                write!(socket, "HTTP/1.1 {code} It\r\n\r\n{answer}").unwrap();
            });
        }
    };
    thread::spawn(move || {
        for known in 0..usize::MAX {
            let line = loop {
                let text = fs::read_to_string(&at).unwrap_or_default();
                match text.split_inclusive('\n').nth(known).filter(|line| line.ends_with('\n')) {
                    Some(line) => break line.trim().to_owned(),
                    None => thread::sleep(Duration::from_millis(10)),
                }
            };
            let (port, model) = line.split_once(' ').unwrap();
            let (listen, port, model) = (listen.clone(), port.parse().unwrap(), model.to_owned());
            thread::spawn(move || listen(port, model));
        }
    });
    (most, told, left)
}

#[cfg(unix)]
#[test]
fn asks_a_model_and_gives_the_answers_in_order() {
    const SLOTS: usize = 4;
    let mut pool = Pool::with(&["a"]);
    let (most, told, _) = join_with_a_model(&mut pool, &["a"]);
    let questions: String = (0..60).map(|number| format!("question {number}\n\n")).collect();
    fs::write(pool.folder.join("here/questions"), questions + "refused\n").unwrap();
    let slots = SLOTS.to_string();
    let output = pool.owner(&["ask", "model.gguf", "questions", "--at-once", &slots]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let answers: Vec<serde_json::Value> =
        text(&output.stdout).lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(answers.len(), 61);
    for (number, answer) in answers[..60].iter().enumerate() {
        assert_eq!(answer["answer"], format!("to question {number}"));
    }
    assert_eq!(answers[60], serde_json::json!({ "error": "no" }));
    // All its slots were in use, and one server answered every question.
    assert_eq!(most.load(Ordering::SeqCst), SLOTS as u32);
    assert_eq!(fs::read_to_string(told).unwrap().lines().count(), 1);
}

#[cfg(unix)]
#[test]
fn answers_as_the_openai_api_at_one_address() {
    let mut pool = Pool::with(&["a"]);
    let (_, told, left) = join_with_a_model(&mut pool, &["a"]);
    let serve = ["answer", "model.gguf", "--listen", "127.0.0.1:0"];
    let mut serve = pool.command("owner", &serve);
    let mut serve = serve.env("SOBRAS_API_KEY", "secret").stdout(Stdio::piped()).spawn().unwrap();
    let mut said = String::new();
    BufReader::new(serve.stdout.take().unwrap()).read_line(&mut said).unwrap();
    pool.programs.push(("answer".into(), serve));
    let address = said.trim().strip_prefix("answering at http://").unwrap();
    let address = address.strip_suffix("/v1").unwrap().to_owned();

    let post = |heads: &str, body: &str| {
        let mut socket = TcpStream::connect(&address).unwrap();
        write!(
            socket,
            "POST /v1/chat/completions HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n{heads}\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        socket.read_to_string(&mut answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        assert!(head.contains("X-Sobras-Machine: ") || !body.contains("choices"), "{head}");
        (head.split(' ').nth(1).unwrap().parse::<u32>().unwrap(), body.to_owned())
    };
    let heads = "Authorization: Bearer secret\r\nContent-Type: application/json\r\n";
    let ask = |question: &str, more: &str| {
        let messages =
            format!(r#"{{"messages":[{{"role":"user","content":"{question}"}}]{more}}}"#);
        post(heads, &messages)
    };
    thread::scope(|scope| {
        for number in 0..30 {
            scope.spawn(move || {
                let (code, body) = ask(&format!("question {number}"), "");
                let body: serde_json::Value = serde_json::from_str(&body).unwrap();
                let answer = &body["choices"][0]["message"]["content"];
                assert_eq!((code, answer), (200, &format!("to question {number}").into()));
                assert_eq!(body["usage"]["completion_tokens"], 2);
            });
        }
    });
    let (code, body) =
        ask("question 1", r#","stream":true,"stream_options":{"include_usage":true}"#);
    assert_eq!((code, body.matches("data: ").count()), (200, 4));
    assert!(body.contains("completion_tokens") && body.ends_with("data: [DONE]\n\n"), "{body}");
    // The first word comes long before the last one, and nobody asked for the usage.
    let mut socket = TcpStream::connect(&address).unwrap();
    let body = r#"{"messages":[{"role":"user","content":"1"}],"stream":true}"#;
    let size = body.len();
    write!(
        socket,
        "POST /v1/chat/completions HTTP/1.1\r\nContent-Length: {size}\r\n{heads}\r\n{body}"
    )
    .unwrap();
    let mut first = None;
    let lines: Vec<String> = BufReader::new(socket)
        .lines()
        .map(Result::unwrap)
        .inspect(|line| {
            if line.contains("one") {
                first = Some(Instant::now());
            }
        })
        .collect();
    assert!(first.unwrap().elapsed() > Duration::from_millis(600), "{lines:?}");
    let words: Vec<_> = lines.iter().filter(|line| line.starts_with("data: ")).collect();
    assert!(
        words.len() == 3 && words[1].contains("two") && words[2] == "data: [DONE]",
        "{lines:?}"
    );
    // Two callers leave, one with a word and the other with none. The model leaves both.
    for more in [r#","stream":true"#, ""] {
        let mut socket = TcpStream::connect(&address).unwrap();
        let body = format!(r#"{{"messages":[{{"role":"user","content":"endless"}}]{more}}}"#);
        let size = body.len();
        write!(
            socket,
            "POST /v1/chat/completions HTTP/1.1\r\nContent-Length: {size}\r\n{heads}\r\n{body}"
        )
        .unwrap();
        let before = left.load(Ordering::SeqCst);
        match more {
            "" => thread::sleep(Duration::from_millis(300)),
            _ => {
                let mut lines = BufReader::new(&socket).lines().map(Result::unwrap);
                assert!(lines.any(|line| line.contains("one")));
            }
        }
        assert_eq!(left.load(Ordering::SeqCst), before);
        drop(socket);
        let start = Instant::now();
        while left.load(Ordering::SeqCst) == before {
            assert!(start.elapsed() < Duration::from_secs(5), "the model goes on: {more}");
            thread::sleep(Duration::from_millis(10));
        }
    }
    assert_eq!(ask("refused", "").0, 400);
    assert_eq!(post(heads, "[]").0, 400);
    assert_eq!(post("Content-Type: application/json\r\n", "{}").0, 401);
    assert_eq!(post("Authorization: Bearer secret\r\n", "{}").0, 415);
    // The model was opened once, and stays open with nothing to do.
    assert_eq!(fs::read_to_string(told).unwrap().lines().count(), 1);

    let open = pool.owner(&["answer", "model.gguf", "--listen", "0.0.0.0:0"]);
    assert!(!open.status.success() && text(&open.stderr).contains("SOBRAS_API_KEY"));

    // Killed without a goodbye, a machine does not keep the model in its memory.
    let work = pool.folder.join("a/work");
    assert!(!cfg!(target_os = "linux") || inside(&work) >= 2);
    pool.kill("a");
    nothing_is_left(&work);
}

/// Too large for one card, and two are enough. If the one that lends its card goes away the
/// third takes its place.
#[cfg(unix)]
#[test]
fn several_machines_open_a_model_together() {
    use std::os::unix::fs::PermissionsExt;
    let mut pool = Pool::with(&["a", "b", "c"]);
    fs::write(pool.folder.join("card"), "  Fake0: a card (8000 MiB, 1029 MiB free)\n").unwrap();
    let lender = pool.folder.join("ggml-rpc-server");
    fs::write(
        &lender,
        format!("#!/bin/sh\necho $PWD >> {}/lent\nexec sleep 60", pool.folder.display()),
    )
    .unwrap();
    fs::set_permissions(&lender, fs::Permissions::from_mode(0o755)).unwrap();
    for machine in ["a", "b", "c"] {
        // The ordinary memory is so slow that nobody wants it.
        let speeds = r#"{"cards":"  Fake0: a card","shared":false,"card":1000,"memory":0.01}"#;
        fs::write(pool.folder.join(machine).join("speeds.json"), speeds).unwrap();
    }
    join_with_a_model(&mut pool, &["a", "b", "c"]);
    fs::write(pool.folder.join("here/large.gguf"), vec![7; 8 << 20]).unwrap();
    let mut serve = pool.command("owner", &["answer", "large.gguf", "--listen", "127.0.0.1:0"]);
    let mut serve = serve.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut said = String::new();
    BufReader::new(serve.stdout.take().unwrap()).read_line(&mut said).unwrap();
    let errors = serve.stderr.take().unwrap();
    pool.programs.push(("answer".into(), serve));
    let (heard, all) = channel();
    thread::spawn(move || {
        BufReader::new(errors).lines().map(Result::unwrap).try_for_each(|line| heard.send(line))
    });
    let first = all.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(first.contains("open it together"), "{first}");
    let address = said.trim().strip_prefix("answering at http://").unwrap();
    let address = address.strip_suffix("/v1").unwrap();
    let ask = || {
        let mut socket = TcpStream::connect(address).unwrap();
        let body = r#"{"messages":[{"role":"user","content":"question 1"}]}"#;
        write!(
            socket,
            "POST /v1/chat/completions HTTP/1.1\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        socket.read_to_string(&mut answer).unwrap();
        answer
    };
    let answer = ask();
    assert!(answer.contains("to question 1"), "{answer}");
    let lines = |name: &str| -> Vec<String> {
        let text = fs::read_to_string(pool.folder.join(name)).unwrap();
        text.lines().map(Into::into).collect()
    };
    let machine = |line: &str| {
        let inner = line.strip_prefix(pool.folder.to_str().unwrap()).unwrap();
        inner.split('/').nth(1).unwrap().to_owned()
    };
    // One other lent its card, and the model did not go there.
    assert_eq!((lines("rpc").len(), lines("rpc")[0].split(',').count()), (1, 1));
    let lent: Vec<_> = lines("lent").iter().map(|line| machine(line)).collect();
    assert_eq!(lent.len(), 1);
    let has =
        |machine: &str| fs::read_dir(pool.folder.join(machine).join("files")).unwrap().count();
    assert_eq!(has(&lent[0]), 0);
    assert_eq!(["a", "b", "c"].iter().map(|machine| has(machine)).sum::<usize>(), 1);

    let gone = lent[0].clone();
    pool.kill(&gone);
    let start = Instant::now();
    while !ask().contains("to question 1")
        || fs::read_to_string(pool.folder.join("lent")).unwrap().lines().count() < 2
    {
        assert!(start.elapsed() < Duration::from_secs(40), "nobody took its place");
        thread::sleep(Duration::from_millis(200));
    }
    pool.kill("answer");
    let errors: Vec<String> = all.iter().collect();
    assert!(errors.iter().any(|line| line.contains("lost it")), "{errors:?}");
}

/// A sound of 1000 samples a second.
#[cfg(unix)]
fn wav(samples: &[u8]) -> Vec<u8> {
    let numbers = |all: &[u32]| all.iter().flat_map(|one| one.to_le_bytes()).collect::<Vec<_>>();
    let size = samples.len() as u32;
    [
        &b"RIFF"[..],
        &numbers(&[36 + size]),
        b"WAVEfmt ",
        &numbers(&[16, 1 | 1 << 16, 1000, 2000, 2 | 16 << 16]),
        b"data",
        &numbers(&[size]),
        samples,
    ]
    .concat()
}

/// The model is a folder, and speech and sound go as they are, without being a text.
#[cfg(unix)]
#[test]
fn speaks_hears_and_paints_at_one_address() {
    let mut pool = Pool::with(&["a"]);
    let (_, told, _) = join_with_a_model(&mut pool, &["a"]);
    let folder = pool.folder.join("here/voice-1.5");
    fs::create_dir(&folder).unwrap();
    for name in ["voice.gguf", "mmproj-voice.gguf"] {
        fs::write(folder.join(name), name).unwrap();
    }
    fs::write(pool.folder.join("here/paint.safetensors"), "a model").unwrap();
    let images = ["--images", "paint.safetensors"];
    let serve = [&["answer", "voice-1.5", "--listen", "127.0.0.1:0"][..], &images].concat();
    let mut serve = pool.command("owner", &serve).stdout(Stdio::piped()).spawn().unwrap();
    let mut said = String::new();
    BufReader::new(serve.stdout.take().unwrap()).read_line(&mut said).unwrap();
    pool.programs.push(("answer".into(), serve));
    let address = said.trim().strip_prefix("answering at http://").unwrap();
    let address = address.strip_suffix("/v1").unwrap().to_owned();
    let ask = |path: &str, heads: &str, body: &[u8]| {
        let mut socket = TcpStream::connect(&address).unwrap();
        let size = body.len();
        write!(
            socket,
            "POST {path} HTTP/1.1\r\nConnection: close\r\n{heads}\r\nContent-Length: {size}\r\n\r\n"
        )
        .unwrap();
        socket.write_all(body).unwrap();
        let mut answer = Vec::new();
        socket.read_to_end(&mut answer).unwrap();
        let end = answer.windows(4).position(|end| end == b"\r\n\r\n").unwrap();
        (text(&answer[..end]), answer[end + 4..].to_vec())
    };
    let json = "Content-Type: application/json";
    let (heads, image) =
        ask("/v1/images/generations", json, br#"{"model":"paint","prompt":"a tree"}"#);
    assert!(heads.starts_with("HTTP/1.1 200"), "{heads}");
    assert_eq!(text(&image), r#"{"data":[{"b64_json":"a tree"}]}"#);
    let told = fs::read_to_string(told).unwrap();
    assert!(told.contains(" voice.gguf\n") && told.contains(" ./paint.safetensors\n"), "{told}");
    let say = br#"{"input":"hi","model":"voice-1.5","stream":true}"#;
    let (heads, sound) = ask("/v1/audio/speech", json, say);
    assert!(heads.starts_with("HTTP/1.1 200") && heads.contains("audio/wav"), "{heads}");
    assert!(sound.starts_with(&[0, 255]) && sound.ends_with(say));
    let form = "Content-Type: multipart/form-data; boundary=XX";
    let field = |name: &str, value: &[u8]| {
        let head = format!("--XX\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n");
        [head.as_bytes(), value, b"\r\n"].concat()
    };
    let asked = [field("model", b"voice-1.5"), field("file", &[0, 200, 13, 10])].concat();
    let whole = [&asked[..], b"--XX--\r\n"].concat();
    let (heads, heard) = ask("/v1/audio/transcriptions", form, &whole);
    assert!(heads.starts_with("HTTP/1.1 200") && heads.contains("X-Sobras-Machine"), "{heads}");
    assert!(heard.ends_with(&whole) && text(&heard).contains(form));
    let code = |heads: &str, body: &[u8]| {
        ask("/v1/audio/transcriptions", heads, body).0.split(' ').nth(1).unwrap().to_owned()
    };
    assert_eq!(code(form, &asked), "400");
    assert_eq!(code(&format!("{form}\r\nOrigin: http://elsewhere"), &whole), "403");
    // A long sound goes by parts, and so does a long text.
    let moment = |second: usize| if second % 30 == 29 { [0, 0] } else { [second as u8 + 1, 50] };
    let long: Vec<u8> = (0..90_000).flat_map(|at| moment(at / 1000)).collect();
    let model = field("model", b"voice-1.5");
    let long = [&model[..], &field("file", &wav(&long)), b"--XX--\r\n"].concat();
    let (heads, heard) = ask("/v1/audio/transcriptions", form, &long);
    assert!(heads.starts_with("HTTP/1.1 200"), "{heads}");
    assert_eq!(text(&heard), r#"{"text":"part 1 part 0 part 0"}"#);
    let long = "Nobody waits for the slow one. ".repeat(30);
    let say = serde_json::json!({ "model": "voice-1.5", "voice": "both", "input": long });
    let (_, sound) = ask("/v1/audio/speech", json, say.to_string().as_bytes());
    let samples: Vec<u8> = long.trim_end().bytes().flat_map(|byte| [byte, 1]).collect();
    assert!(sound.starts_with(&wav(&samples)[..4]) && sound[44..].starts_with(&samples));
    let streamed = [field("stream", b"true"), whole].concat();
    assert_eq!(code(form, &streamed), "400");
}

#[cfg(unix)]
#[test]
fn answers_for_several_models_with_one_machine() {
    let mut pool = Pool::with(&["a"]);
    let (_, told, _) = join_with_a_model(&mut pool, &["a"]);
    let room = |free: u32| {
        let card = format!("Available devices:\n  Card0: A (B) (8000 MiB, {free} MiB free)\n");
        fs::write(pool.folder.join("card"), card).unwrap();
    };
    room(1000);
    fs::write(pool.folder.join("here/other.gguf"), "another model").unwrap();
    let serve = ["answer", "model.gguf", "other.gguf", "--listen", "127.0.0.1:0"];
    let mut serve = pool.command("owner", &serve).stdout(Stdio::piped()).spawn().unwrap();
    let mut said = String::new();
    BufReader::new(serve.stdout.take().unwrap()).read_line(&mut said).unwrap();
    pool.programs.push(("answer".into(), serve));
    let address = said.trim().strip_prefix("answering at http://").unwrap();
    let address = address.strip_suffix("/v1").unwrap().to_owned();
    let ask = |model: &str| {
        let mut socket = TcpStream::connect(&address).unwrap();
        let body = format!(
            r#"{{"model":"{model}","messages":[{{"role":"user","content":"question 1"}}]}}"#
        );
        write!(
            socket,
            "POST /v1/chat/completions HTTP/1.1\r\nConnection: close\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        socket.read_to_string(&mut answer).unwrap();
        answer
    };
    let opened = || fs::read_to_string(&told).unwrap().lines().count();
    assert_eq!(opened(), 2);
    // The one that was opened last is there, and the other is opened once for all of its own.
    for (model, file, times) in [("other", "other", 2), ("model.gguf", "model", 3)] {
        for _ in 0..5 {
            let answer = ask(model);
            assert!(answer.contains(&format!("{file}.gguf")), "{answer}");
        }
        assert_eq!(opened(), times);
    }
    assert!(ask("neither").starts_with("HTTP/1.1 404"));
    // Both are asked without a pause, and both are answered.
    let counts = [0, 0].map(AtomicU32::new);
    let end = Instant::now() + Duration::from_secs(30);
    let both = || counts.iter().all(|count| count.load(Ordering::SeqCst) > 4);
    let (ask, both) = (&ask, &both);
    thread::scope(|scope| {
        for (model, count) in ["model", "other"].into_iter().zip(&counts) {
            for _ in 0..4 {
                scope.spawn(move || {
                    while !both() && Instant::now() < end && ask(model).contains(model) {
                        count.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        }
    });
    assert!(both(), "{counts:?}");
    // With room for both, the one that is not there is opened beside the other.
    room(4000);
    let before = opened();
    for model in ["model", "other", "model", "other"] {
        let answer = ask(model);
        assert!(answer.contains(model), "{model}: {answer}");
    }
    assert!(opened() <= before + 1, "{before} and then {}", opened());
}

/// With a program that says what Blender would, because CI has none.
#[cfg(unix)]
#[test]
fn renders_the_frames_of_a_scene_with_the_blender_that_a_machine_has() {
    use std::os::unix::fs::PermissionsExt;
    let mut pool = Pool::with(&[]);
    let blender = pool.folder.join("blender");
    let script = r#"#!/bin/sh
        [ "$1" = --version ] && echo "Blender 0.1.2 LTS" && exit
        if [ "$5" = --python-expr ]; then
            read -r line; video=${line##*:\"}; echo "$line" > "${video%%\"*}"
            exit
        fi
        [ -f scene.blend ] && [ -f sobras-render.py ] || exit 1
        for mode; do true; done
        if [ $mode = look ]; then
            missing=; [ -f wood.png ] || missing='"/x/wood.png"'
            unbaked=; [ -f cache ] || unbaked='"Flag: Cloth"'
            echo "@sobras {\"frames\": [2, 8, 3], \"engine\": \"CYCLES\", \"rate\": 24.0, \"extension\": \".png\", \"missing\": [$missing], \"unbaked\": [$unbaked]}"
            exit
        fi
        echo @sobras ready
        while read -r line; do
            item=${line#*:\"}; item=${item%%\"*}; folder=${line##*:\"}; folder=${folder%%\"*}
            echo image > "$folder/000$item.png"; echo @sobras 0
        done"#;
    fs::write(&blender, script).unwrap();
    fs::set_permissions(&blender, fs::Permissions::from_mode(0o755)).unwrap();
    for file in ["scene.blend", "wood.png", "cache"] {
        fs::write(pool.folder.join("here").join(file), "x").unwrap();
    }
    pool.join("a", &["--blender", blender.to_str().unwrap()]);
    pool.wait_for(1, "asks to join");
    let key = pool.machines()[0][..8].to_owned();
    assert!(pool.owner(&["approve", &key]).status.success());
    pool.wait_for(1, "Blender 0.1.2");
    pool.wait_for(1, "idle");

    let render = ["render", "scene.blend", "--blender", "0.1.2", "--to", "out"];
    let output = pool.owner(&render);
    assert!(!output.status.success());
    assert!(text(&output.stderr).contains("/x/wood.png"), "{}", text(&output.stderr));

    let render = [&render[..], &["--input", "wood.png"]].concat();
    let output = pool.owner(&render);
    assert!(!output.status.success());
    assert!(text(&output.stderr).contains("Flag: Cloth"), "{}", text(&output.stderr));

    let render = [&render[..], &["--input", "cache", "--video"]].concat();
    let output = pool.owner(&[&render[..], &["film.mov"]].concat());
    assert!(!output.status.success());

    let path = format!("{}:{}", pool.folder.display(), std::env::var("PATH").unwrap());
    let mut command = pool.command("owner", &[&render[..], &["film.mp4"]].concat());
    let output = command.env("PATH", path).output().unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    let film = fs::read_to_string(pool.folder.join("here/film.mp4")).unwrap();
    let at = ["0002.png", "0005.png", "0008.png"].map(|name| film.find(name).unwrap());
    assert!(at.is_sorted() && film.contains("24.0"), "{film}");
    let images = fs::read_dir(pool.folder.join("here/out")).unwrap().flatten();
    let mut names: Vec<_> = images.map(|image| image.file_name().into_string().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["0002.png", "0005.png", "0008.png"]);
}

/// Sobras hears by itself that it has to end, and its commands must not be deaf for that.
#[cfg(unix)]
#[test]
fn a_command_can_end_what_it_starts() {
    let pool = Pool::with(&["a"]);
    let start = Instant::now();
    let output =
        pool.owner(&[&["run", "--"], &shell("sleep 20 & kill $!; wait $!; echo $?")[..]].concat());
    assert_eq!(text(&output.stdout).trim(), "143", "{}", text(&output.stderr));
    assert!(start.elapsed() < Duration::from_secs(10));
}

/// The processes that are in a folder.
#[cfg(unix)]
fn inside(folder: &Path) -> usize {
    let processes = fs::read_dir("/proc").into_iter().flatten().flatten();
    let places = processes.filter_map(|process| fs::read_link(process.path().join("cwd")).ok());
    places.filter(|place| place.starts_with(folder)).count()
}

/// The system ends them a little after it is told. Alone, they would last a minute.
#[cfg(unix)]
fn nothing_is_left(folder: &Path) {
    let start = Instant::now();
    while cfg!(target_os = "linux") && inside(folder) > 0 {
        assert!(start.elapsed() < Duration::from_secs(2), "{} are still there", inside(folder));
        thread::sleep(Duration::from_millis(10));
    }
}

/// A machine that says goodbye takes what its commands started with it.
#[cfg(unix)]
#[test]
fn a_machine_that_is_stopped_leaves_nothing_behind() {
    let mut pool = Pool::with(&["a"]);
    let run = ["run", "--"];
    let script = "echo > started; (sleep 60; true) & sleep 60";
    let job = pool.command("owner", &[&run[..], &shell(script)].concat()).spawn().unwrap();
    pool.programs.insert(0, ("job".into(), job));
    pool.wait_for(1, "1 pieces in hand");
    let work = pool.folder.join("a/work");
    let start = Instant::now();
    while !fs::read_dir(&work)
        .unwrap()
        .flatten()
        .any(|turn| turn.path().join("piece/started").exists())
    {
        assert!(start.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!cfg!(target_os = "linux") || inside(&work) >= 2);
    let (_, mut agent) = pool.programs.pop().unwrap();
    let stopped = Command::new("kill").arg(agent.id().to_string()).status().unwrap();
    assert!(stopped.success());
    agent.wait().unwrap();
    // It said goodbye, so the coordinator knows at once.
    assert!(pool.machines()[0].contains("away"));
    nothing_is_left(&work);
}

#[test]
fn a_worker_cannot_send_work_and_a_revoked_one_gets_none() {
    let pool = Pool::with(&["a"]);
    let refused = pool.command("a", &["run", "--", "whoami"]).output().unwrap();
    assert!(!refused.status.success());
    assert!(text(&refused.stderr).contains("may not do that"));
    assert!(!pool.command("a", &["approve", &pool.key[..8]]).output().unwrap().status.success());

    let key = pool.machines()[0][..8].to_owned();
    assert!(pool.owner(&["approve", &key, "--sender"]).status.success());
    let command = [&["run", "--"][..], &shell("echo mine")].concat();
    let allowed = pool.command("a", &command).output().unwrap();
    assert_eq!(text(&allowed.stdout).trim(), "mine");

    assert!(pool.owner(&["revoke", &key]).status.success());
    pool.wait_for(1, "asks to join");
    assert!(!pool.command("a", &command).output().unwrap().status.success());
}

#[test]
fn says_which_piece_failed_and_why() {
    let pool = Pool::with(&["a"]);
    let run = ["run", "--each", "3,4", "--retries", "1", "--"];
    let output = pool.owner(&[&run[..], &shell("exit {}")].concat());
    assert!(!output.status.success());
    let errors = text(&output.stderr);
    assert!(
        errors.contains("piece 3 failed") && errors.contains("code 3, after 2 tries"),
        "{errors}"
    );
    let output = pool.owner(&["run", "--", "no-such-program"]);
    assert!(text(&output.stderr).contains("cannot run no-such-program"));
}

/// As several trainings do: each machine has its own Python, each run its options, and
/// only the small files are worth the road.
#[test]
fn each_machine_uses_its_own_program_with_the_options_of_each_run() {
    let mut pool = Pool::with(&["a"]);
    let shell = if cfg!(windows) { std::env::var("ComSpec").unwrap() } else { "/bin/sh".into() };
    pool.kill("a");
    pool.join("a", &["--program", &format!("tool={shell}")]);
    pool.wait_for(1, ", tool: idle");
    let here = pool.folder.join("here");
    fs::write(here.join("runs"), "one 0.1\ntwo \"0.2 0.3\"\n").unwrap();
    let (script, start) = if cfg!(windows) {
        let text = "@echo %RATE% %1 %~2\r\n@echo x>%1.txt\r\n@echo x>%1.big\r\n";
        (("run.bat", text), &["/C", "run.bat"][..])
    } else {
        (("run.sh", "echo $RATE $1 $2; echo x > $1.txt; echo x > $1.big"), &["run.sh"][..])
    };
    fs::write(here.join(script.0), script.1).unwrap();
    let run = ["run", "--each", "@runs", "--input", script.0, "--to", "out", "--skip", "*.big"];
    let more = ["--env", "RATE=a=b", "--program", "tool", "--"];
    let output = pool.owner(&[&run[..], &more, start, &["{words}"]].concat());
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout), "a=b one 0.1\na=b two 0.2 0.3\n");
    let made = fs::read_dir(here.join("out")).unwrap();
    let mut made: Vec<_> = made.map(|file| file.unwrap().file_name()).collect();
    made.sort();
    assert_eq!(made, ["one.txt", "two.txt"]);
    let output = pool.owner(&["run", "--program", "other", "--", "x"]);
    assert!(text(&output.stderr).contains("it has no other"), "{}", text(&output.stderr));
}

#[test]
fn a_long_piece_is_heard_before_it_ends() {
    let pool = Pool::with(&["a"]);
    let script = if cfg!(windows) {
        "echo step {}& ping -n 9 127.0.0.1 >nul& echo end"
    } else {
        "echo step {}; sleep 8; echo end"
    };
    let output =
        pool.owner(&[&["run", "--each", "7", "--follow", "--"][..], &shell(script)].concat());
    assert_eq!(text(&output.stdout), "step 7\nend\n");
    assert!(text(&output.stderr).contains(", piece 1: step 7\n"), "{}", text(&output.stderr));
}

/// Carries what goes to the coordinator, and may be cut as a network is.
struct Road {
    address: String,
    cut: Arc<AtomicBool>,
    /// How many went by it.
    calls: Arc<AtomicU32>,
}

impl Road {
    /// A road where everything takes this long.
    fn to(there: &str, delay: Duration) -> Self {
        let (listener, there) = (TcpListener::bind("127.0.0.1:0").unwrap(), there.to_owned());
        let address = listener.local_addr().unwrap().to_string();
        let cut = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicU32::new(0));
        let (is_cut, called) = (cut.clone(), calls.clone());
        thread::spawn(move || {
            for near in listener.incoming().map(Result::unwrap) {
                let far = TcpStream::connect(&there).unwrap();
                called.fetch_add(1, Ordering::Relaxed);
                for (from, to) in [(&near, &far), (&far, &near)] {
                    let (from, to) = (from.try_clone().unwrap(), to.try_clone().unwrap());
                    let is_cut = is_cut.clone();
                    thread::spawn(move || carry(from, to, &is_cut, delay));
                }
            }
        });
        Self { address, cut, calls }
    }
}

fn carry(mut from: TcpStream, mut to: TcpStream, is_cut: &AtomicBool, delay: Duration) {
    from.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
    let mut bytes = vec![0; 1 << 20];
    while !is_cut.load(Ordering::Relaxed) {
        let read = from.read(&mut bytes);
        if read.is_ok() {
            thread::sleep(delay);
        }
        match read {
            Ok(0) => break,
            Ok(count) if to.write_all(&bytes[..count]).is_err() => break,
            Err(error) if !matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                break;
            }
            _ => {}
        }
    }
    let _ = (from.shutdown(Shutdown::Both), to.shutdown(Shutdown::Both));
}

/// One connection alone would not use the road of a machine that is far.
#[test]
fn a_large_file_comes_by_several_connections_from_far() {
    let mut pool = Pool::with(&[]);
    let road = Road::to(&pool.address, Duration::from_millis(5));
    pool.address = road.address.clone();
    pool.join("a", &[]);
    pool.wait_for(1, "asks to join");
    let key = pool.machines()[0][..8].to_owned();
    assert!(pool.owner(&["approve", &key]).status.success());
    pool.wait_for(1, "idle");
    let large: Vec<u8> = (0..8_000_001u32).flat_map(|at| (at ^ (at >> 7)).to_le_bytes()).collect();
    fs::write(pool.folder.join("here/large.bin"), &large).unwrap();
    let before = road.calls.load(Ordering::Relaxed);
    let script = if cfg!(windows) { "copy /b large.bin back >nul" } else { "cp large.bin back" };
    let run = ["run", "--input", "large.bin", "--to", "out", "--"];
    let output = pool.owner(&[&run[..], &shell(script)].concat());
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(fs::read(pool.folder.join("here/out/back")).unwrap() == large);
    let calls = road.calls.load(Ordering::Relaxed) - before;
    assert!(calls >= 4, "{calls} connections");
}

/// The machine that works and the one that asked are the same, and it loses the network for
/// longer than it takes to be given up for lost.
#[test]
fn a_cut_of_the_network_does_not_throw_work_away() {
    let mut pool = Pool::with(&[]);
    let road = Road::to(&pool.address, Duration::ZERO);
    pool.address = road.address.clone();
    pool.join("a", &[]);
    pool.wait_for(1, "asks to join");
    let key = pool.machines()[0][..8].to_owned();
    assert!(pool.owner(&["approve", &key, "--sender"]).status.success());
    pool.wait_for(1, "idle");
    let starts = pool.folder.join("starts");
    let script = if cfg!(windows) {
        format!("echo x>>{}& ping -n 11 127.0.0.1 >nul& echo done", starts.display())
    } else {
        format!("echo x >> {}; sleep 10; echo done", starts.display())
    };
    let asked = pool.command("a", &[&["run", "--"][..], &shell(&script)].concat());
    let asked = { asked }.stdout(Stdio::piped()).spawn().unwrap();
    while !starts.exists() {
        thread::sleep(Duration::from_millis(50));
    }
    road.cut.store(true, Ordering::Relaxed);
    pool.wait_for(1, "away");
    road.cut.store(false, Ordering::Relaxed);
    let output = asked.wait_with_output().unwrap();
    assert_eq!(text(&output.stdout), "done\n");
    assert_eq!(text(&fs::read(starts).unwrap()).lines().count(), 1);
}

#[test]
fn ends_when_nobody_reads_what_it_prints() {
    let pool = Pool::with(&["a"]);
    let script = if cfg!(windows) {
        "for /L %i in (1,1,9000) do @echo a line of some length, to fill what a pipe holds"
    } else {
        "yes a line of some length, to fill what a pipe holds | head -9000"
    };
    let mut asked = pool.command("owner", &[&["run", "--"][..], &shell(script)].concat());
    let mut asked = asked.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    drop(asked.stdout.take());
    let start = Instant::now();
    while asked.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(20) {
            asked.kill().unwrap();
            panic!("it goes on with nobody to read it");
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(!asked.wait().unwrap().success());
}
