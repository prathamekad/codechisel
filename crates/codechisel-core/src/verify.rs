use crate::error::{ChiselError, Result};
use crate::model::{ExportSignature, VerifyResult};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MAX_OUTPUT_SNIPPET: usize = 4000;
const MAX_CAPTURE_BYTES: usize = 64 * 1024;
const PIPE_DRAIN_WAIT: Duration = Duration::from_millis(200);
const CHILD_KILL_WAIT: Duration = Duration::from_millis(500);
pub const DEFAULT_VERIFY_TIMEOUT_SECS: u64 = 30;

pub struct CommandOutcome {
    pub command: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
}

pub fn diff_exports(
    path: &str,
    before: &[ExportSignature],
    after: &[ExportSignature],
) -> Vec<String> {
    let before_set: BTreeSet<&ExportSignature> = before.iter().collect();
    let after_set: BTreeSet<&ExportSignature> = after.iter().collect();
    let mut diffs = Vec::new();

    for removed in before_set.difference(&after_set) {
        diffs.push(format!(
            "{path}: export changed or removed: {}",
            removed.signature
        ));
    }
    for added in after_set.difference(&before_set) {
        diffs.push(format!(
            "{path}: unexpected export introduced: {}",
            added.signature
        ));
    }
    diffs
}

struct PipeState {
    buf: Vec<u8>,
    eof: bool,
}

type SharedPipe = Arc<(Mutex<PipeState>, Condvar)>;

fn spawn_pipe_reader<R: Read + Send + 'static>(pipe: Option<R>) -> SharedPipe {
    let state = Arc::new((
        Mutex::new(PipeState {
            buf: Vec::new(),
            eof: pipe.is_none(),
        }),
        Condvar::new(),
    ));
    let Some(mut reader) = pipe else {
        return state;
    };

    let shared = Arc::clone(&state);
    thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let (lock, _) = &*shared;
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.buf.len() < MAX_CAPTURE_BYTES {
                        let remaining = MAX_CAPTURE_BYTES - guard.buf.len();
                        let take = n.min(remaining);
                        guard.buf.extend_from_slice(&chunk[..take]);
                    }
                }
            }
        }
        let (lock, cvar) = &*shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.eof = true;
        cvar.notify_all();
    });

    state
}

fn wait_for_pipes_eof(pipes: &[&SharedPipe], wait_limit: Duration) -> bool {
    let deadline = Instant::now() + wait_limit;
    for pipe in pipes {
        let (lock, cvar) = &***pipe;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !state.eof {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            let (guard, res) = cvar
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            if res.timed_out() {
                return false;
            }
        }
    }
    true
}

fn snapshot_pipe(pipe: &SharedPipe) -> Vec<u8> {
    let (lock, _) = &**pipe;
    lock.lock().unwrap_or_else(|e| e.into_inner()).buf.clone()
}

fn wait_child_exit_bounded(child: &mut Child, wait_limit: Duration) {
    let deadline = Instant::now() + wait_limit;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => thread::sleep(Duration::from_millis(10)),
        }
    }
}

pub fn run_verify_command(root: &Path, command: &str, timeout: Duration) -> Result<CommandOutcome> {
    if command.trim().is_empty() {
        return Err(ChiselError::VerifySpawn("empty command".to_string()));
    }
    if command.contains('\0') {
        return Err(ChiselError::VerifySpawn(
            "command contains NUL byte".to_string(),
        ));
    }

    let mut cmd = build_shell_command(command);
    cmd.current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let pre = proc_tree::prepare(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| ChiselError::VerifySpawn(e.to_string()))?;

    let guard = pre.attach(&child);

    let out_pipe = spawn_pipe_reader(child.stdout.take());
    let err_pipe = spawn_pipe_reader(child.stderr.take());

    let start = Instant::now();
    let mut timed_out = false;
    let exit_code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    timed_out = true;
                    guard.terminate_tree();
                    let _ = child.kill();
                    wait_child_exit_bounded(&mut child, CHILD_KILL_WAIT);
                    break None;
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                guard.terminate_tree();
                let _ = child.kill();
                wait_child_exit_bounded(&mut child, CHILD_KILL_WAIT);
                return Err(ChiselError::VerifySpawn(e.to_string()));
            }
        }
    };

    if timed_out {
        let _ = wait_for_pipes_eof(&[&out_pipe, &err_pipe], PIPE_DRAIN_WAIT);
    } else if !wait_for_pipes_eof(&[&out_pipe, &err_pipe], PIPE_DRAIN_WAIT) {
        // The main verify process exited, but a lingering background descendant is still
        // holding stdout/stderr pipes open. Terminate the process tree so rollback and callers
        // never hang waiting on orphaned children.
        guard.terminate_tree();
        let _ = wait_for_pipes_eof(&[&out_pipe, &err_pipe], PIPE_DRAIN_WAIT);
    }

    let stdout_bytes = snapshot_pipe(&out_pipe);
    let stderr_bytes = snapshot_pipe(&err_pipe);
    let stdout = truncate_output(&String::from_utf8_lossy(&stdout_bytes));
    let mut stderr = truncate_output(&String::from_utf8_lossy(&stderr_bytes));
    if timed_out {
        let note = format!(
            "verification command timed out after {}s",
            timeout.as_secs()
        );
        if stderr.is_empty() {
            stderr = note;
        } else {
            stderr = format!("{stderr}\n{note}");
        }
    }

    Ok(CommandOutcome {
        command: command.to_string(),
        exit_code,
        timed_out,
        stdout,
        stderr,
    })
}

#[cfg(target_os = "windows")]
fn build_shell_command(command: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new("cmd");
    // `/D` disables AutoRun registry commands; `/S /C "..."` strips only the single
    // outermost quote pair and passes inner quotes/spaces verbatim to cmd.exe.
    cmd.raw_arg(format!("/D /S /C \"{command}\""));
    cmd
}

#[cfg(not(target_os = "windows"))]
fn build_shell_command(command: &str) -> Command {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", command]);
    cmd
}

#[cfg(target_os = "windows")]
mod proc_tree {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::{Child, Command, Stdio};

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *mut c_void, lp_name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            h_job: *mut c_void,
            job_object_information_class: u32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: *mut c_void, h_process: *mut c_void) -> i32;
        fn TerminateJobObject(h_job: *mut c_void, u_exit_code: u32) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    pub struct PreSpawn {
        job: *mut c_void,
    }

    pub struct ProcessTreeGuard {
        job: *mut c_void,
        assigned: bool,
        pid: u32,
    }

    /// Create and configure the Win32 Job Object BEFORE spawning the child so
    /// attachment after `spawn()` takes a single syscall.
    pub fn prepare(_cmd: &mut Command) -> PreSpawn {
        // SAFETY: Valid Win32 Job Object setup with initialized POD struct.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if job.is_null() {
                return PreSpawn {
                    job: std::ptr::null_mut(),
                };
            }
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&raw const info).cast::<c_void>(),
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            );
            if ok == 0 {
                CloseHandle(job);
                return PreSpawn {
                    job: std::ptr::null_mut(),
                };
            }
            PreSpawn { job }
        }
    }

    impl PreSpawn {
        pub fn attach(mut self, child: &Child) -> ProcessTreeGuard {
            let job = self.job;
            self.job = std::ptr::null_mut();
            let pid = child.id();
            let assigned = if !job.is_null() {
                // SAFETY: `job` is a valid Job Object and `child.as_raw_handle()` is a live process handle.
                unsafe { AssignProcessToJobObject(job, child.as_raw_handle()) != 0 }
            } else {
                false
            };
            ProcessTreeGuard { job, assigned, pid }
        }
    }

    impl Drop for PreSpawn {
        fn drop(&mut self) {
            if !self.job.is_null() {
                // SAFETY: Close unused job handle if `spawn()` returned an error.
                unsafe {
                    CloseHandle(self.job);
                }
                self.job = std::ptr::null_mut();
            }
        }
    }

    impl ProcessTreeGuard {
        pub fn terminate_tree(&self) {
            if !self.job.is_null() && self.assigned {
                // SAFETY: `self.job` is a valid Job Object handle owned by this guard.
                unsafe {
                    TerminateJobObject(self.job, 1);
                }
            } else {
                let _ = Command::new("taskkill")
                    .args(["/F", "/T", "/PID", &self.pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }

    impl Drop for ProcessTreeGuard {
        fn drop(&mut self) {
            if !self.job.is_null() {
                // SAFETY: `self.job` was created by CreateJobObjectW and is closed once here.
                unsafe {
                    CloseHandle(self.job);
                }
                self.job = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(unix)]
mod proc_tree {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    const SIGKILL: i32 = 9;

    unsafe extern "C" {
        fn setpgid(pid: i32, pgid: i32) -> i32;
        fn kill(pid: i32, sig: i32) -> i32;
    }

    pub struct PreSpawn;

    pub struct ProcessTreeGuard {
        pgid: i32,
    }

    pub fn prepare(cmd: &mut Command) -> PreSpawn {
        unsafe {
            cmd.pre_exec(|| {
                // SAFETY: `setpgid(0, 0)` is async-signal-safe per POSIX.1-2008.
                if unsafe { setpgid(0, 0) } != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        PreSpawn
    }

    impl PreSpawn {
        pub fn attach(self, child: &Child) -> ProcessTreeGuard {
            ProcessTreeGuard {
                pgid: child.id() as i32,
            }
        }
    }

    impl ProcessTreeGuard {
        pub fn terminate_tree(&self) {
            if self.pgid > 0 {
                // SAFETY: Sending SIGKILL to the dedicated process group created in `pre_exec`.
                unsafe {
                    kill(-self.pgid, SIGKILL);
                }
            }
        }
    }
}

#[cfg(not(any(target_os = "windows", unix)))]
mod proc_tree {
    use std::process::{Child, Command};

    pub struct PreSpawn;
    pub struct ProcessTreeGuard;

    pub fn prepare(_cmd: &mut Command) -> PreSpawn {
        PreSpawn
    }

    impl PreSpawn {
        pub fn attach(self, _child: &Child) -> ProcessTreeGuard {
            ProcessTreeGuard
        }
    }

    impl ProcessTreeGuard {
        pub fn terminate_tree(&self) {}
    }
}

pub fn build_verify_result(
    syntax_ok: bool,
    export_diffs: Vec<String>,
    cmd_outcome: Option<CommandOutcome>,
) -> VerifyResult {
    let exports_preserved = export_diffs.is_empty();
    let (command, command_exit_code, timed_out, stdout_snippet, stderr_snippet, cmd_ok) =
        match cmd_outcome {
            Some(o) => {
                let ok = !o.timed_out && o.exit_code == Some(0);
                (
                    Some(o.command),
                    o.exit_code,
                    if o.timed_out { Some(true) } else { None },
                    if o.stdout.is_empty() {
                        None
                    } else {
                        Some(o.stdout)
                    },
                    if o.stderr.is_empty() {
                        None
                    } else {
                        Some(o.stderr)
                    },
                    ok,
                )
            }
            None => (None, None, None, None, None, true),
        };

    VerifyResult {
        passed: syntax_ok && exports_preserved && cmd_ok,
        syntax_ok,
        exports_preserved,
        export_diffs,
        command,
        command_exit_code,
        timed_out,
        stdout_snippet,
        stderr_snippet,
    }
}

fn truncate_output(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() <= MAX_OUTPUT_SNIPPET {
        return trimmed.to_string();
    }
    let mut end = MAX_OUTPUT_SNIPPET;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...[truncated]", &trimmed[..end])
}
