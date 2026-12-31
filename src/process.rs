//! Runs a command with everything it starts, and ends all of it together.

use std::io;
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

pub struct Running {
    child: Child,
    group: Group,
}

/// Starts a command in a folder, behind the programs of whoever uses the machine.
/// It is told how many threads are for it in `SOBRAS_THREADS`.
pub fn start(
    command: &[String],
    folder: &Path,
    threads: usize,
    pipes: [Stdio; 3],
) -> io::Result<Running> {
    let (program, arguments) = command.split_first().ok_or(io::ErrorKind::InvalidInput)?;
    // A path is looked for in the folder on Windows too, and a bare name in PATH.
    let path = folder.join(program);
    let mut command =
        if program.contains(['/', '\\']) { Command::new(path) } else { Command::new(program) };
    let [input, output, errors] = pipes;
    command.env("SOBRAS_THREADS", threads.to_string());
    // Some programs ask this variable where they are, and it would say where we are.
    #[cfg(unix)]
    command.env("PWD", std::path::absolute(folder)?);
    command.args(arguments).current_dir(folder).stdin(input).stdout(output).stderr(errors);
    let (child, group) = Group::start(command)?;
    Ok(Running { child, group })
}

impl Running {
    pub fn group(&self) -> Group {
        self.group.clone()
    }

    pub fn number(&self) -> u32 {
        self.child.id()
    }

    /// Its two ends, if it was started with pipes. They can be taken once.
    pub fn pipes(&mut self) -> (ChildStdin, ChildStdout) {
        let pipes = self.child.stdin.take().zip(self.child.stdout.take());
        pipes.expect("it was started with pipes")
    }

    /// Waits for the command, ends what it left behind and returns its code.
    pub fn wait(mut self) -> io::Result<i32> {
        let status = self.child.wait()?;
        self.group.end();
        let code = status.code();
        // As a shell says it: 137 is a program that was killed.
        #[cfg(unix)]
        let code =
            code.or_else(|| Some(128 + std::os::unix::process::ExitStatusExt::signal(&status)?));
        Ok(code.unwrap_or(1))
    }
}

#[cfg(unix)]
#[derive(Clone)]
pub struct Group(i32);

#[cfg(unix)]
impl Group {
    fn start(mut command: Command) -> io::Result<(Child, Self)> {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
        // SAFETY: these only make system calls, which is all that is allowed
        // between the fork and the command.
        unsafe {
            command.pre_exec(|| {
                libc::setpriority(libc::PRIO_PROCESS, 0, 19);
                // If Sobras is killed, the command does not stay behind.
                #[cfg(target_os = "linux")]
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        let child = command.spawn()?;
        let group = Self(child.id() as i32);
        Ok((child, group))
    }

    pub fn end(&self) {
        // SAFETY: it only sends a signal, to a group that this program made.
        unsafe { libc::kill(-self.0, libc::SIGKILL) };
    }
}

#[cfg(windows)]
#[derive(Clone)]
pub struct Group(std::sync::Arc<std::os::windows::io::OwnedHandle>);

#[cfg(windows)]
impl Group {
    fn start(mut command: Command) -> io::Result<(Child, Self)> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        use windows_sys::Win32::System::Threading::{
            BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW,
        };

        command.creation_flags(BELOW_NORMAL_PRIORITY_CLASS | CREATE_NO_WINDOW);
        // SAFETY: the handle is new and has no other owner.
        let job = unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }
            OwnedHandle::from_raw_handle(job)
        };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // If Sobras is killed, Windows closes the job, and the command with it.
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the job is alive, and the size is the one of the limits.
        let limited = unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            )
        };
        if limited == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut child = command.spawn()?;
        // SAFETY: both handles are alive.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0 {
            let error = io::Error::last_os_error();
            // One that already ended cannot be assigned, and needs no job.
            if child.try_wait()?.is_none() {
                child.kill()?;
                return Err(error);
            }
        }
        Ok((child, Self(std::sync::Arc::new(job))))
    }

    pub fn end(&self) {
        use std::os::windows::io::AsRawHandle;
        // SAFETY: the job is alive, and only holds what this program started.
        unsafe {
            windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0.as_raw_handle(), 137)
        };
    }
}

/// Does something when the program is told to stop, and then stops it. It has
/// to be called before any other thread starts.
#[cfg(unix)]
pub fn when_stopped(tidy: impl FnOnce() + Send + 'static) {
    // SAFETY: the set lives on the stack while the calls use it. Commands do
    // not inherit it: the standard library gives them a clean one.
    let signals = unsafe {
        let mut signals = std::mem::zeroed();
        libc::sigemptyset(&mut signals);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::sigaddset(&mut signals, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &signals, std::ptr::null_mut());
        signals
    };
    std::thread::spawn(move || {
        let mut signal = 0;
        // SAFETY: both live in this thread while it waits.
        unsafe { libc::sigwait(&signals, &mut signal) };
        tidy();
        std::process::exit(128 + signal);
    });
}

/// Windows ends the commands by itself, because their jobs close.
#[cfg(not(unix))]
pub fn when_stopped(_: impl FnOnce() + Send + 'static) {}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::identity::tests::Folder;

    fn shell(script: &str) -> Vec<String> {
        let shell = if cfg!(windows) { ["cmd", "/C"] } else { ["sh", "-c"] };
        shell.iter().chain(&[script]).map(|word| word.to_string()).collect()
    }

    fn run(folder: &Folder, command: &[String]) -> io::Result<Running> {
        let file = |name| std::fs::File::create(folder.0.join(name)).unwrap().into();
        start(command, &folder.0, 1, [Stdio::null(), file("out"), file("err")])
    }

    #[test]
    fn returns_what_the_command_said_and_its_code() {
        let folder = Folder::new();
        let code = run(&folder, &shell("echo hello&& exit 3")).unwrap().wait().unwrap();
        assert_eq!(code, 3);
        assert_eq!(std::fs::read_to_string(folder.0.join("out")).unwrap().trim(), "hello");
    }

    #[cfg(unix)]
    #[test]
    fn a_command_is_told_the_folder_it_is_in() {
        let folder = Folder::new();
        // Not in a shell, which would put it right.
        run(&folder, &["printenv".into(), "PWD".into()]).unwrap().wait().unwrap();
        let said = std::fs::read_to_string(folder.0.join("out")).unwrap();
        assert_eq!(Path::new(said.trim()), folder.0);
    }

    #[test]
    fn a_program_that_is_not_there_is_an_error() {
        let folder = Folder::new();
        assert!(run(&folder, &["no-such-program".into()]).is_err());
        assert!(run(&folder, &["./no-such-program".into()]).is_err());
    }

    #[test]
    fn ends_the_command_and_what_it_started() {
        let folder = Folder::new();
        let nap = if cfg!(windows) {
            "ping -n 30 127.0.0.1 >nul & echo late> late"
        } else {
            "(sleep 30; echo late > late) & sleep 30"
        };
        let running = run(&folder, &shell(nap)).unwrap();
        let (group, start) = (running.group(), Instant::now());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            group.end();
        });
        assert_ne!(running.wait().unwrap(), 0);
        assert!(start.elapsed() < Duration::from_secs(10));
        assert!(!folder.0.join("late").exists());
    }
}
