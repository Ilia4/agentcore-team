use std::{
    io,
    mem::{size_of, size_of_val},
    os::windows::{io::AsRawHandle, process::CommandExt},
    process::{Child, Command},
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE, WAIT_ABANDONED, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    },
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        },
        JobObjects::*,
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateMutexW, GetCurrentProcess, GetProcessTimes,
            OpenProcess, OpenThread, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            PROCESS_VM_READ, ReleaseMutex, ResumeThread, THREAD_SUSPEND_RESUME,
            WaitForSingleObject,
        },
    },
};

struct Handle(HANDLE);

impl Handle {
    fn new(raw: HANDLE) -> io::Result<Self> {
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(raw))
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // The wrapper owns one valid Windows handle.
        unsafe { CloseHandle(self.0) };
    }
}

pub(crate) struct SingleRun(Handle);

impl SingleRun {
    pub(crate) fn acquire() -> io::Result<Self> {
        let name: Vec<_> = "Global\\AgentCoreTeam.Qwen"
            .encode_utf16()
            .chain([0])
            .collect();
        // Named mutexes serialize independent CLI invocations for the same endpoint.
        let handle = Handle::new(unsafe { CreateMutexW(null(), 0, name.as_ptr()) })?;
        match unsafe { WaitForSingleObject(handle.0, 0) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Self(handle)),
            WAIT_TIMEOUT => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Qwen is already in use by AgentCore Team",
            )),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

impl Drop for SingleRun {
    fn drop(&mut self) {
        // A mutex may only be released on the thread that acquired it. Handle is !Send.
        unsafe { ReleaseMutex(self.0.0) };
    }
}

pub(crate) struct Job(Handle);

#[derive(Default, Debug, serde::Serialize)]
pub(crate) struct Sample {
    pub processes: u32,
    pub working_set_bytes: Option<u64>,
    pub cli_working_set_bytes: Option<u64>,
    pub peak_commit_bytes: usize,
    pub cpu_100ns: i64,
}

impl Job {
    pub(crate) fn new() -> io::Result<Self> {
        let handle = Handle::new(unsafe { CreateJobObjectW(null(), null()) })?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // No breakaway flags. Children inherit membership and the job handle is not inherited.
        check(unsafe {
            SetInformationJobObject(
                handle.0,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of_val(&limits) as u32,
            )
        })?;
        Ok(Self(handle))
    }

    pub(crate) fn spawn(&self, command: &mut Command) -> io::Result<Child> {
        let mut child = command
            .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW)
            .spawn()?;
        // The initial thread cannot create descendants before the process joins the job.
        let assigned = check(unsafe { AssignProcessToJobObject(self.0.0, child.as_raw_handle()) });
        if let Err(error) = assigned.and_then(|()| resume_initial_thread(child.id())) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        Ok(child)
    }

    pub(crate) fn active(&self) -> io::Result<u32> {
        Ok(self.accounting()?.ActiveProcesses)
    }

    pub(crate) fn stop(&self, limit: Duration) -> io::Result<Duration> {
        let start = Instant::now();
        if self.active()? != 0 {
            let handles = self.member_handles();
            check(unsafe { TerminateJobObject(self.0.0, 1) })?;
            for process in handles? {
                let remaining = limit.saturating_sub(start.elapsed()).as_millis() as u32;
                match unsafe { WaitForSingleObject(process.0, remaining) } {
                    WAIT_OBJECT_0 => {}
                    WAIT_TIMEOUT => {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "Windows process did not exit",
                        ));
                    }
                    _ => return Err(io::Error::last_os_error()),
                }
            }
        }
        while self.active()? != 0 {
            if start.elapsed() >= limit {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Windows job did not drain",
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(start.elapsed())
    }

    fn member_handles(&self) -> io::Result<Vec<Handle>> {
        let pids = self.pids()?;
        let mut handles = Vec::new();
        for &pid in &pids.ids[..pids.count as usize] {
            let process = match Handle::new(unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    0,
                    pid as u32,
                )
            }) {
                Ok(process) => process,
                Err(error) if error.raw_os_error() == Some(87) => continue,
                Err(error) => return Err(error),
            };
            let mut member = 0;
            check(unsafe { IsProcessInJob(process.0, self.0.0, &mut member) })?;
            if member != 0 {
                handles.push(process);
            }
        }
        Ok(handles)
    }

    fn pids(&self) -> io::Result<ProcessIds> {
        let mut pids = ProcessIds {
            assigned: 0,
            count: 0,
            ids: [0; 128],
        };
        self.query(JobObjectBasicProcessIdList, &mut pids)?;
        Ok(pids)
    }

    pub(crate) fn sample(&self, root: u32) -> io::Result<Sample> {
        let accounting = self.accounting()?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        self.query(JobObjectExtendedLimitInformation, &mut limits)?;
        let mut root_ws = None;
        let mut tree_ws = None;
        if let Ok(pids) = self.pids() {
            let mut sum = Some(0u64);
            for &pid in &pids.ids[..pids.count as usize] {
                let bytes = working_set(pid as u32);
                if pid == root as usize {
                    root_ws = bytes;
                }
                sum = sum
                    .zip(bytes)
                    .map(|(total, bytes)| total.saturating_add(bytes));
            }
            tree_ws = sum;
        }
        Ok(Sample {
            processes: accounting.ActiveProcesses,
            working_set_bytes: tree_ws,
            cli_working_set_bytes: root_ws,
            peak_commit_bytes: limits.PeakJobMemoryUsed,
            cpu_100ns: accounting.TotalKernelTime + accounting.TotalUserTime,
        })
    }

    fn accounting(&self) -> io::Result<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION> {
        let mut result = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        self.query(JobObjectBasicAccountingInformation, &mut result)?;
        Ok(result)
    }

    fn query<T>(&self, class: JOBOBJECTINFOCLASS, value: &mut T) -> io::Result<()> {
        // Each caller supplies the corresponding writable Win32 structure and its exact size.
        check(unsafe {
            QueryInformationJobObject(
                self.0.0,
                class,
                (value as *mut T).cast(),
                size_of::<T>() as u32,
                null_mut(),
            )
        })
    }
}

#[repr(C)]
struct ProcessIds {
    assigned: u32,
    count: u32,
    ids: [usize; 128],
}

fn working_set(pid: u32) -> Option<u64> {
    let process = Handle::new(unsafe {
        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid)
    })
    .ok()?;
    memory_of(process.0)
}

fn memory_of(process: HANDLE) -> Option<u64> {
    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    counters.cb = size_of_val(&counters) as u32;
    check(unsafe { GetProcessMemoryInfo(process, &mut counters, counters.cb) }).ok()?;
    Some(counters.WorkingSetSize as u64)
}

pub(crate) fn adapter_sample() -> Option<(u64, u64)> {
    let process = unsafe { GetCurrentProcess() };
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    check(unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) })
        .ok()?;
    let ticks =
        |value: FILETIME| (u64::from(value.dwHighDateTime) << 32) | u64::from(value.dwLowDateTime);
    Some((memory_of(process)?, ticks(kernel) + ticks(user)))
}

fn resume_initial_thread(pid: u32) -> io::Result<()> {
    let snapshot = Handle::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) })?;
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    check(unsafe { Thread32First(snapshot.0, &mut entry) })?;
    loop {
        if entry.th32OwnerProcessID == pid {
            let thread =
                Handle::new(unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) })?;
            if unsafe { ResumeThread(thread.0) } == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        if unsafe { Thread32Next(snapshot.0, &mut entry) } == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "suspended process thread missing",
            ));
        }
    }
}

fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        process::Stdio,
    };

    #[test]
    fn stopping_job_terminates_child_and_grandchild() {
        let job = Job::new().unwrap();
        let mut command = Command::new("powershell.exe");
        command.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command",
            "$p = Start-Process -FilePath powershell.exe -ArgumentList '-NoProfile -Command Start-Sleep 60' -WindowStyle Hidden -PassThru; [Console]::WriteLine($p.Id); Start-Sleep 60"])
            .stdout(Stdio::piped());
        let mut child = job.spawn(&mut command).unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let pid = line.trim().parse::<u32>().unwrap();
        let grandchild = Handle::new(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) }).unwrap();
        assert!(job.active().unwrap() >= 2);
        assert_eq!(
            unsafe { WaitForSingleObject(grandchild.0, 0) },
            WAIT_TIMEOUT
        );
        job.stop(Duration::from_secs(5)).unwrap();
        assert_eq!(job.active().unwrap(), 0);
        assert_eq!(
            unsafe { WaitForSingleObject(grandchild.0, 0) },
            WAIT_OBJECT_0
        );
        assert!(!child.wait().unwrap().success());
    }

    #[test]
    fn only_one_qwen_run_can_own_the_mutex() {
        let first = SingleRun::acquire().unwrap();
        let denied = std::thread::spawn(|| {
            matches!(
                SingleRun::acquire(), Err(error) if error.kind() == io::ErrorKind::WouldBlock
            )
        })
        .join()
        .unwrap();
        assert!(denied);
        drop(first);
        assert!(SingleRun::acquire().is_ok());
    }
}
