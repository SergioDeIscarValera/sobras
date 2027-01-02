//! Runs a command with everything it starts, and ends all of it together.

use std::io;
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use crate::need::Spent;

/// How long to wait for a program that was told to end.
const LEAVING: std::time::Duration = std::time::Duration::from_secs(10);

pub struct Running {
    child: Child,
    group: Group,
}

/// Starts a command in a folder, behind the programs of whoever uses the machine.
/// It is told how many threads are for it in `SOBRAS_THREADS`.
pub fn start(
    command: &[String],
    folder: &Path,
    env: &[(String, String)],
    threads: usize,
    pipes: [Stdio; 3],
) -> io::Result<Running> {
    let (program, arguments) = command.split_first().ok_or(io::ErrorKind::InvalidInput)?;
    // A path is looked for in the folder on Windows too, and a bare name in PATH.
    let path = folder.join(program);
    let mut command =
        if program.contains(['/', '\\']) { Command::new(path) } else { Command::new(program) };
    let [input, output, errors] = pipes;
    command.envs(env.iter().map(|(name, value)| (name, value)));
    command.env("SOBRAS_THREADS", threads.to_string());
    // Some programs ask this variable where they are, and it would say where we are.
    #[cfg(unix)]
    command.env("PWD", std::path::absolute(folder)?);
    command.args(arguments).current_dir(folder).stdin(input).stdout(output).stderr(errors);
    let (child, group) = Group::start(command)?;
    Ok(Running { child, group })
}

/// Ends a program when whoever started it is killed. On Windows they are in the same
/// job already.
pub fn tie(command: &mut Command) -> &mut Command {
    #[cfg(target_os = "linux")]
    // SAFETY: it only makes a system call, between the fork and the command.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(command, || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    command
}

impl Running {
    pub fn group(&self) -> Group {
        self.group.clone()
    }

    /// Its two ends, if it was started with pipes. They can be taken once.
    pub fn pipes(&mut self) -> (ChildStdin, ChildStdout) {
        let pipes = self.child.stdin.take().zip(self.child.stdout.take());
        pipes.expect("it was started with pipes")
    }

    /// Waits for the command, ends what it left behind and returns its code and
    /// what it used.
    #[cfg(unix)]
    pub fn wait(self) -> io::Result<(i32, Spent)> {
        let (mut status, number) = (0, self.child.id() as i32);
        // SAFETY: a structure of numbers, where zeros are good.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: both live while the call writes in them, and nobody else waits
        // for this child.
        while unsafe { libc::wait4(number, &mut status, 0, &mut usage) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        self.group.end();
        let status: std::process::ExitStatus =
            std::os::unix::process::ExitStatusExt::from_raw(status);
        // As a shell says it: 137 is a program that was killed.
        let killed = || Some(128 + std::os::unix::process::ExitStatusExt::signal(&status)?);
        let code = status.code().or_else(killed).unwrap_or(1);
        let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
        // Linux counts it in KiB.
        let unit = if cfg!(target_os = "linux") { 1024 } else { 1 };
        let cpu = seconds(usage.ru_utime) + seconds(usage.ru_stime);
        Ok((code, Spent { cpu, memory: usage.ru_maxrss as u64 * unit, card: false }))
    }

    /// Waits for the command, ends what it left behind and returns its code and
    /// what it used.
    #[cfg(windows)]
    pub fn wait(mut self) -> io::Result<(i32, Spent)> {
        let status = self.child.wait()?;
        let spent = self.group.spent();
        self.group.end();
        Ok((status.code().unwrap_or(1), spent))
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
                // It hears that it has to end, which `when_stopped` keeps from this program.
                let mut none = std::mem::zeroed();
                libc::sigemptyset(&mut none);
                libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
                // If Sobras is killed, the command does not stay behind.
                #[cfg(target_os = "linux")]
                {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                    // Without memory, the system ends this before what the user has open.
                    let file = libc::open(c"/proc/self/oom_score_adj".as_ptr(), libc::O_WRONLY);
                    libc::write(file, c"500".as_ptr().cast(), 3);
                    libc::close(file);
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        let group = Self(child.id() as i32);
        Ok((child, group))
    }

    /// What its processes have used until now.
    pub fn spent(&self) -> Spent {
        Self::spent_by(std::slice::from_ref(self))[0]
    }

    /// The same of several, in one look.
    pub fn spent_by(groups: &[Self]) -> Vec<Spent> {
        #[cfg(target_os = "linux")]
        return crate::need::spent(&groups.iter().map(|group| group.0).collect::<Vec<_>>());
        #[cfg(not(target_os = "linux"))]
        vec![Spent::default(); groups.len()]
    }

    pub fn end(&self) {
        // SAFETY: it only sends a signal, to a group that this program made.
        unsafe { libc::kill(-self.0, libc::SIGKILL) };
    }

    fn is_empty(&self) -> bool {
        // SAFETY: it sends nothing, and only asks whether there is a group.
        unsafe { libc::kill(-self.0, 0) != 0 }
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

    /// What its processes have used until now, with those that already ended.
    pub fn spent(&self) -> Spent {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
            QueryInformationJobObject,
        };
        // Those that it started since the last look are new.
        self.hurry();
        let job = self.0.as_raw_handle();
        let mut times = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // SAFETY: the job is alive, and each size is the one of what is written.
        // If a call fails, its zeros stay.
        unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicAccountingInformation,
                (&raw mut times).cast(),
                size_of_val(&times) as u32,
                std::ptr::null_mut(),
            );
            QueryInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw mut limits).cast(),
                size_of_val(&limits) as u32,
                std::ptr::null_mut(),
            );
        }
        Spent {
            // In tenths of a microsecond.
            cpu: (times.TotalUserTime + times.TotalKernelTime) as f64 / 1e7,
            memory: self.held().unwrap_or(limits.PeakJobMemoryUsed as u64),
            card: self.uses_card(),
        }
    }

    /// The same of several.
    pub fn spent_by(groups: &[Self]) -> Vec<Spent> {
        groups.iter().map(Self::spent).collect()
    }

    /// The first of its processes, by number.
    fn processes(&self) -> Vec<u32> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::{
            JobObjectBasicProcessIdList, QueryInformationJobObject,
        };
        // Two counts, that take the room of one number, and the numbers after them.
        let mut list = [0usize; 65];
        // SAFETY: the job is alive, and the list lives while the call writes in it.
        let known = unsafe {
            QueryInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectBasicProcessIdList,
                (&raw mut list).cast(),
                size_of_val(&list) as u32,
                std::ptr::null_mut(),
            )
        };
        let count = if known == 0 { 0 } else { (list[0] >> 32).min(64) };
        list[1..=count].iter().map(|process| *process as u32).collect()
    }

    /// The ordinary memory that its processes have now, or none if they ended. What they have
    /// reserved would not do: it counts the memory of the card too.
    fn held(&self) -> Option<u64> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
        };
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let each = self.processes().into_iter().filter_map(|process| {
            let mut counters = PROCESS_MEMORY_COUNTERS::default();
            let size = size_of_val(&counters) as u32;
            // SAFETY: the handle is new and has no other owner, and the size is the one of
            // what is written.
            let known = unsafe {
                let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process);
                if process.is_null() {
                    return None;
                }
                let process = OwnedHandle::from_raw_handle(process);
                K32GetProcessMemoryInfo(process.as_raw_handle(), &raw mut counters, size)
            };
            (known != 0).then_some(counters.WorkingSetSize as u64)
        });
        each.reduce(|all, one| all + one).filter(|all| *all > 0)
    }

    /// Asks for the full speed of the machine. Windows puts on its slow cores what runs
    /// without a window, and each process has to be told.
    fn hurry(&self) {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
            PROCESS_SET_INFORMATION, ProcessPowerThrottling, SetProcessInformation,
        };
        // It takes control of the speed, and says that it is not to be held.
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        for process in self.processes() {
            // SAFETY: the handle is new and has no other owner, and the state is alive
            // while the call reads it. An older Windows refuses, and has no such thing.
            unsafe {
                let process = OpenProcess(PROCESS_SET_INFORMATION, 0, process);
                if process.is_null() {
                    continue;
                }
                let process = OwnedHandle::from_raw_handle(process);
                SetProcessInformation(
                    process.as_raw_handle(),
                    ProcessPowerThrottling,
                    (&raw const state).cast(),
                    size_of_val(&state) as u32,
                );
            }
        }
    }

    /// Whether any of its processes loaded what programs use to reach a card.
    fn uses_card(&self) -> bool {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::ProcessStatus::{
            K32EnumProcessModules, K32GetModuleBaseNameW,
        };
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ,
        };
        const CARDS: [&str; 6] =
            ["nvcuda", "nvoptix", "vulkan-1", "opencl", "amdhip64", "nvoglv64"];
        self.processes().into_iter().any(|process| {
            // SAFETY: it returns a handle that nobody else has, or none.
            let process = unsafe {
                let access = PROCESS_QUERY_INFORMATION | PROCESS_VM_READ;
                let process = OpenProcess(access, 0, process);
                if process.is_null() {
                    return false;
                }
                OwnedHandle::from_raw_handle(process)
            };
            let mut modules = [std::ptr::null_mut(); 1024];
            let mut bytes = 0;
            // SAFETY: the process is alive as a handle, and the list fits its size.
            let known = unsafe {
                let size = size_of_val(&modules) as u32;
                K32EnumProcessModules(
                    process.as_raw_handle(),
                    modules.as_mut_ptr(),
                    size,
                    &mut bytes,
                )
            };
            let count = if known == 0 { 0 } else { bytes as usize / size_of::<usize>() };
            modules.iter().take(count).any(|&module| {
                let mut name = [0u16; 64];
                // SAFETY: the name lives while the call writes in it, and says its size.
                let length = unsafe {
                    K32GetModuleBaseNameW(process.as_raw_handle(), module, name.as_mut_ptr(), 64)
                };
                let name = String::from_utf16_lossy(&name[..length as usize]).to_lowercase();
                CARDS.iter().any(|card| name.starts_with(card))
            })
        })
    }

    pub fn end(&self) {
        use std::os::windows::io::AsRawHandle;
        // SAFETY: the job is alive, and only holds what this program started.
        unsafe {
            windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0.as_raw_handle(), 137)
        };
    }

    fn is_empty(&self) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
            QueryInformationJobObject,
        };
        let mut counts = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: the job is alive, and the size is the one of what is written.
        let known = unsafe {
            QueryInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut counts).cast(),
                size_of_val(&counts) as u32,
                std::ptr::null_mut(),
            )
        };
        known == 0 || counts.ActiveProcesses == 0
    }
}

impl Group {
    /// Waits until nothing is left of it, for a while. A program that is told to end
    /// takes some time to give back what it has in a graphics card.
    pub fn clear(&self) {
        let start = std::time::Instant::now();
        while !self.is_empty() && start.elapsed() < LEAVING {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

/// Does something when the program is told to stop, and then stops it. It has
/// to be called before any other thread starts.
#[cfg(unix)]
pub fn when_stopped(tidy: impl FnOnce() + Send + 'static) {
    // SAFETY: the set lives on the stack while the calls use it. Commands would inherit
    // it, so `Group::start` gives them a clean one.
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
        start(command, &folder.0, &[], 1, [Stdio::null(), file("out"), file("err")])
    }

    #[test]
    fn returns_what_the_command_said_and_its_code() {
        let folder = Folder::new();
        let code = run(&folder, &shell("echo hello&& exit 3")).unwrap().wait().unwrap().0;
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
        assert_ne!(running.wait().unwrap().0, 0);
        assert!(start.elapsed() < Duration::from_secs(10));
        assert!(!folder.0.join("late").exists());
    }
}
