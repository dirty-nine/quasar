//! Sidecar locator and process runner.

use crate::{cancel, Error, Result};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Env var overriding the bundled-sidecar directory.
pub const SIDECAR_DIR_ENV: &str = "SQUEEZE_SIDECAR_DIR";

/// A command-line sidecar program (ffmpeg, oxipng, ...).
#[derive(Debug, Clone, Copy)]
pub struct Tool {
    pub name: &'static str,
}

// Every sidecar core runs. Code outside this file must use these constants
// (a test rejects `Tool { name: .. }` literals elsewhere in core), so
// [`ALL_TOOLS`] -- and the app's bundle list checked against it -- cannot drift.
pub const FFMPEG: Tool = Tool { name: "ffmpeg" };
pub const FFPROBE: Tool = Tool { name: "ffprobe" };
pub const EXIFTOOL: Tool = Tool { name: "exiftool" };
pub const CJPEG: Tool = Tool { name: "cjpeg" };
pub const DJPEG: Tool = Tool { name: "djpeg" };
pub const JPEGTRAN: Tool = Tool { name: "jpegtran" };
pub const OXIPNG: Tool = Tool { name: "oxipng" };
pub const PNGQUANT: Tool = Tool { name: "pngquant" };
pub const CWEBP: Tool = Tool { name: "cwebp" };
pub const GIFSICLE: Tool = Tool { name: "gifsicle" };
pub const HEIF_ENC: Tool = Tool { name: "heif-enc" };
pub const HEIF_DEC: Tool = Tool { name: "heif-dec" };
pub const TIFFCP: Tool = Tool { name: "tiffcp" };
pub const HEIF_CONVERT: Tool = Tool { name: "heif-convert" };

/// Every tool constant above.
pub const TOOLS: &[Tool] = &[FFMPEG, FFPROBE, EXIFTOOL, CJPEG, DJPEG, JPEGTRAN, OXIPNG, PNGQUANT, CWEBP, GIFSICLE, HEIF_ENC, HEIF_DEC, TIFFCP, HEIF_CONVERT];

/// Tools the app must bundle (Tauri `externalBin`): every tool core runs.
pub const ALL_TOOLS: &[&str] = &["ffmpeg", "ffprobe", "exiftool", "cjpeg", "djpeg", "jpegtran", "oxipng", "pngquant", "cwebp", "gifsicle", "heif-enc", "heif-dec", "tiffcp"];

/// Tools tried only when a bundled one is missing (older libheif ships
/// `heif-convert` instead of `heif-dec`); not bundled.
pub const FALLBACK_TOOLS: &[&str] = &["heif-convert"];

fn candidates(dir: &Path, name: &str) -> Vec<PathBuf> {
    let mut v = vec![dir.join(name)];
    if cfg!(windows) {
        v.push(dir.join(format!("{name}.exe")));
    }
    v
}

impl Tool {
    /// The directory searched for bundled sidecars: `SQUEEZE_SIDECAR_DIR`
    /// if set, else `sidecars/` next to the current executable.
    fn sidecar_dir() -> Option<PathBuf> {
        if let Some(d) = std::env::var_os(SIDECAR_DIR_ENV) {
            return Some(PathBuf::from(d));
        }
        let exe = std::env::current_exe().ok()?;
        Some(exe.parent()?.join("sidecars"))
    }

    /// Finds the tool: bundled sidecar directory first, then `PATH`.
    pub fn locate(&self) -> Result<PathBuf> {
        let mut looked: Vec<String> = Vec::new();
        if let Some(dir) = Self::sidecar_dir() {
            for c in candidates(&dir, self.name) {
                if c.is_file() {
                    return Ok(c);
                }
            }
            looked.push(format!("sidecar dir {}", dir.display()));
        } else {
            looked.push("sidecar dir (could not be determined)".to_string());
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        for dir in std::env::split_paths(&path) {
            for c in candidates(&dir, self.name) {
                if c.is_file() {
                    return Ok(c);
                }
            }
        }
        looked.push("PATH".to_string());
        Err(Error::Tool(format!(
            "required tool `{}` not found (looked in: {})",
            self.name,
            looked.join(", ")
        )))
    }

    /// Runs the tool to completion, capturing stdout/stderr. Stdin is null so
    /// the child can never wait on input. Does not treat a non-zero exit as
    /// an error; callers inspect `Output::status`.
    ///
    /// Cancellable: when this thread's ambient [`cancel::CancelToken`] is
    /// (or becomes) cancelled, the tool is not started, or it is killed
    /// together with its child processes (Unix: its own process group;
    /// Windows: a Job Object), and the call returns [`Error::Cancelled`].
    pub fn run(&self, args: &[OsString]) -> Result<Output> {
        self.run_inner(args, None)
    }

    /// [`Tool::run`] that also kills the tool (and its children) once it has
    /// run for `timeout`, returning an [`Error::Tool`] whose message
    /// contains "timed out".
    pub fn run_with_timeout(&self, args: &[OsString], timeout: Duration) -> Result<Output> {
        self.run_inner(args, Some(timeout))
    }

    fn run_inner(&self, args: &[OsString], timeout: Option<Duration>) -> Result<Output> {
        let token = cancel::current();
        let cancelled = || token.as_ref().is_some_and(|t| t.is_cancelled());
        if cancelled() {
            return Err(Error::Cancelled);
        }
        let exe = self.locate()?;
        #[cfg(test)]
        record::push(self.name, args);
        let mut cmd = Command::new(exe);
        cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        tree::configure(&mut cmd);
        let mut child =
            cmd.spawn().map_err(|e| Error::Tool(format!("failed to run `{}`: {e}", self.name)))?;
        let group = tree::Group::attach(&child);
        // Both pipes are drained on their own threads, so a tool writing a
        // lot to one of them can never block on a full pipe.
        let out = drain(child.stdout.take());
        let err = drain(child.stderr.take());

        let start = Instant::now();
        let mut delay = Duration::from_millis(1);
        let (stop, reaped) = loop {
            match tree::exited(&mut child) {
                Ok(Some(reaped)) => break (None, reaped),
                Ok(None) => {}
                Err(e) => break (Some(Error::Tool(format!("failed to wait for `{}`: {e}", self.name))), false),
            }
            if cancelled() {
                break (Some(Error::Cancelled), false);
            }
            if let Some(t) = timeout {
                if start.elapsed() >= t {
                    let msg = format!("`{}` timed out after {:.1} s and was stopped", self.name, t.as_secs_f64());
                    break (Some(Error::Tool(msg)), false);
                }
            }
            std::thread::sleep(delay);
            delay = (delay * 2).min(POLL);
        };
        // Kill what is left of the process tree: the tool itself when it was
        // cancelled or timed out, and any process it left behind.
        group.kill_tree(&mut child, reaped);
        let status = child.wait();
        let stdout = out.join().unwrap_or_default();
        let stderr = err.join().unwrap_or_default();
        if let Some(e) = stop {
            return Err(e);
        }
        let status = status.map_err(|e| Error::Tool(format!("failed to wait for `{}`: {e}", self.name)))?;
        Ok(Output { status, stdout, stderr })
    }
}

/// Longest pause between two checks of a running tool.
const POLL: Duration = Duration::from_millis(50);

fn drain<R: Read + Send + 'static>(r: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut v = Vec::new();
        if let Some(mut r) = r {
            let _ = r.read_to_end(&mut v);
        }
        v
    })
}

#[cfg(unix)]
mod tree {
    use std::process::{Child, Command};

    /// The child leads its own process group, so it and everything it
    /// starts can be killed together.
    pub fn configure(cmd: &mut Command) {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    pub struct Group {
        pgid: i32,
    }

    impl Group {
        pub fn attach(child: &Child) -> Group {
            Group { pgid: child.id() as i32 }
        }

        /// SIGKILLs the whole process group unless the leader was already
        /// reaped (its id could then be reused), then the child itself.
        pub fn kill_tree(&self, child: &mut Child, reaped: bool) {
            if !reaped {
                unsafe {
                    libc::killpg(self.pgid, libc::SIGKILL);
                }
            }
            let _ = child.kill();
        }
    }

    /// `Some(reaped)` once the child has exited. On Linux the child is left
    /// unreaped (a zombie keeps its process-group id reserved), so the group
    /// can still be killed safely afterwards.
    #[cfg(target_os = "linux")]
    pub fn exited(child: &mut Child) -> std::io::Result<Option<bool>> {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let r = unsafe {
            libc::waitid(libc::P_PID, child.id() as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT | libc::WNOHANG)
        };
        if r != 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                return Ok(None);
            }
            return Err(e);
        }
        Ok(if unsafe { info.si_pid() } != 0 { Some(false) } else { None })
    }

    #[cfg(not(target_os = "linux"))]
    pub fn exited(child: &mut Child) -> std::io::Result<Option<bool>> {
        Ok(child.try_wait()?.map(|_| true))
    }
}

#[cfg(windows)]
mod tree {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    /// CREATE_NO_WINDOW: no console window flashes up for a sidecar.
    pub fn configure(cmd: &mut Command) {
        cmd.creation_flags(0x0800_0000);
    }

    /// A Job Object holding the child (and the processes it starts after
    /// being assigned). Closing it kills everything still in it.
    pub struct Group {
        job: HANDLE,
    }

    // The handle is only used by the thread that owns the Group.
    unsafe impl Send for Group {}

    impl Group {
        pub fn attach(child: &Child) -> Group {
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return Group { job };
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                ) != 0
                    && AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) != 0;
                if !ok {
                    CloseHandle(job);
                    return Group { job: std::ptr::null_mut() };
                }
                Group { job }
            }
        }

        pub fn kill_tree(&self, child: &mut Child, _reaped: bool) {
            if !self.job.is_null() {
                unsafe {
                    TerminateJobObject(self.job, 1);
                }
            }
            let _ = child.kill();
        }
    }

    impl Drop for Group {
        fn drop(&mut self) {
            if !self.job.is_null() {
                unsafe {
                    CloseHandle(self.job);
                }
            }
        }
    }

    pub fn exited(child: &mut Child) -> std::io::Result<Option<bool>> {
        Ok(child.try_wait()?.map(|_| true))
    }
}

/// Test hook: the argument lists of the tools run on this thread.
#[cfg(test)]
pub(crate) mod record {
    use std::cell::RefCell;
    use std::ffi::OsString;

    /// `(tool name, args)` per run, in order.
    pub type Runs = Vec<(String, Vec<OsString>)>;

    thread_local! {
        static RUNS: RefCell<Option<Runs>> = const { RefCell::new(None) };
    }

    pub fn push(name: &str, args: &[OsString]) {
        RUNS.with(|r| {
            if let Some(v) = r.borrow_mut().as_mut() {
                v.push((name.to_string(), args.to_vec()));
            }
        });
    }

    /// Runs `f` and returns what it ran: `(tool name, args)` in order.
    pub fn runs<T>(f: impl FnOnce() -> T) -> (T, Runs) {
        RUNS.with(|r| *r.borrow_mut() = Some(Vec::new()));
        let out = f();
        let runs = RUNS.with(|r| r.borrow_mut().take().unwrap_or_default());
        (out, runs)
    }
}
