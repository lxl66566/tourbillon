//! Redirection of the process's standard streams away from the bench
//! bodies' reach (DESIGN section 5.1): the worker RPC rides the worker's
//! real stdin/stdout, and a body's own I/O must never reach that channel;
//! solo runs must keep stdout a single report document. Both are one
//! primitive: duplicate the original stream for private use, then point
//! the public std slot elsewhere.

use std::{
    fs::File,
    io::{self, BufReader, Write},
};

/// Duplicate the worker's real stdin/stdout for the RPC and disconnect
/// both public std slots from the bench body: stdin points at the null
/// device (a body reading stdin sees EOF, so it can neither consume
/// protocol commands nor deadlock on the global stdin lock the serve
/// loop would otherwise hold) and stdout points at stderr (a body's
/// `println!` reaches the user, never the protocol pipe). The returned
/// streams are the protocol channel.
///
/// On Unix the slots are file descriptors 0/1 moved with `dup2`; on
/// Windows they are the process std handles moved with `SetStdHandle`
/// (std re-resolves the handles on every read/write, so the redirect
/// takes effect even for already-used streams). `Err` leaves the slots
/// untouched; the caller degrades to serving over the global streams.
pub fn isolate_worker_stdio() -> io::Result<(BufReader<File>, File)> {
    let _ = io::stdout().flush();
    #[cfg(unix)]
    return isolate_unix();
    #[cfg(windows)]
    return isolate_windows();
}

#[cfg(unix)]
fn isolate_unix() -> io::Result<(BufReader<File>, File)> {
    use std::os::fd::{AsRawFd, FromRawFd};
    unsafe {
        let stdin = libc::dup(libc::STDIN_FILENO);
        let stdout = libc::dup(libc::STDOUT_FILENO);
        if stdin < 0 || stdout < 0 {
            let err = io::Error::last_os_error();
            if stdin >= 0 {
                libc::close(stdin);
            }
            if stdout >= 0 {
                libc::close(stdout);
            }
            return Err(err);
        }
        let null = match File::open("/dev/null") {
            Ok(null) => null,
            Err(err) => {
                libc::close(stdin);
                libc::close(stdout);
                return Err(err);
            },
        };
        if libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) < 0
            || libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) < 0
        {
            let err = io::Error::last_os_error();
            // Best-effort restore, so the degraded caller keeps working
            // streams.
            libc::dup2(stdin, libc::STDIN_FILENO);
            libc::dup2(stdout, libc::STDOUT_FILENO);
            libc::close(stdin);
            libc::close(stdout);
            return Err(err);
        }
        // fd 0 now holds its own description of the null device; the
        // `null` handle may close here.
        Ok((
            BufReader::new(File::from_raw_fd(stdin)),
            File::from_raw_fd(stdout),
        ))
    }
}

#[cfg(windows)]
fn isolate_windows() -> io::Result<(BufReader<File>, File)> {
    use std::{
        mem,
        os::windows::io::{AsRawHandle, FromRawHandle},
    };
    unsafe {
        let orig_stdin = win::current_std_handle(win::STD_INPUT_HANDLE)?;
        let orig_stdout = win::current_std_handle(win::STD_OUTPUT_HANDLE)?;
        let stderr = win::current_std_handle(win::STD_ERROR_HANDLE)?;
        // Owned duplicates: the returned Files close them.
        let stdin = win::duplicate(orig_stdin)?;
        let stdout = match win::duplicate(orig_stdout) {
            Ok(stdout) => stdout,
            Err(err) => {
                win::close(stdin);
                return Err(err);
            },
        };
        let null = File::open("NUL")?;
        win::set_std_handle(win::STD_INPUT_HANDLE, null.as_raw_handle())?;
        if let Err(err) = win::set_std_handle(win::STD_OUTPUT_HANDLE, stderr) {
            let _ = win::set_std_handle(win::STD_INPUT_HANDLE, orig_stdin);
            return Err(err);
        }
        // The null handle now belongs to the std input slot; the worker
        // process holds it until it exits.
        mem::forget(null);
        Ok((
            BufReader::new(File::from_raw_handle(stdin)),
            File::from_raw_handle(stdout),
        ))
    }
}

/// Redirects the process's stdout to stderr while alive, restoring the
/// original on drop. `run_benches` holds one around the whole measurement
/// section (solo bodies and in-process A/B pair arms run in this
/// process): a bench body's `println!` lands on stderr, so stdout stays
/// reserved for the report tables and the `--json -` document.
pub struct StdoutRedirect {
    #[cfg(unix)]
    saved_fd: i32,
    #[cfg(windows)]
    saved_handle: win::Handle,
}

impl StdoutRedirect {
    pub fn new() -> io::Result<Self> {
        let _ = io::stdout().flush();
        #[cfg(unix)]
        unsafe {
            let saved = libc::dup(libc::STDOUT_FILENO);
            if saved < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) < 0 {
                let err = io::Error::last_os_error();
                libc::close(saved);
                return Err(err);
            }
            Ok(Self { saved_fd: saved })
        }
        #[cfg(windows)]
        {
            let saved = win::current_std_handle(win::STD_OUTPUT_HANDLE)?;
            let stderr = win::current_std_handle(win::STD_ERROR_HANDLE)?;
            win::set_std_handle(win::STD_OUTPUT_HANDLE, stderr)?;
            Ok(Self {
                saved_handle: saved,
            })
        }
    }
}

impl Drop for StdoutRedirect {
    fn drop(&mut self) {
        // Buffered bytes printed during the guard belong to stderr;
        // flush before the slot moves back.
        let _ = io::stdout().flush();
        #[cfg(unix)]
        unsafe {
            libc::dup2(self.saved_fd, libc::STDOUT_FILENO);
            libc::close(self.saved_fd);
        }
        #[cfg(windows)]
        {
            // The saved handle stays owned by the process; the slot only
            // carries a reference to it.
            let _ = win::set_std_handle(win::STD_OUTPUT_HANDLE, self.saved_handle);
        }
    }
}

#[cfg(windows)]
mod win {
    use std::{ffi::c_void, io, ptr};

    pub type Handle = *mut c_void;

    pub const STD_INPUT_HANDLE: u32 = 0xffff_fff6;
    pub const STD_OUTPUT_HANDLE: u32 = 0xffff_fff5;
    pub const STD_ERROR_HANDLE: u32 = 0xffff_fff4;
    pub const DUPLICATE_SAME_ACCESS: u32 = 2;
    /// Pseudo-handle of the current process (DuplicateHandle accepts it
    /// for both process slots).
    pub const CURRENT_PROCESS: Handle = -1isize as Handle;

    unsafe extern "system" {
        pub fn GetStdHandle(n_std_handle: u32) -> Handle;
        pub fn SetStdHandle(n_std_handle: u32, h_handle: Handle) -> i32;
        pub fn DuplicateHandle(
            h_source_process_handle: Handle,
            h_source_handle: Handle,
            h_target_process_handle: Handle,
            lp_target_handle: *mut Handle,
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_options: u32,
        ) -> i32;
        fn CloseHandle(h_object: Handle) -> i32;
    }

    /// The handle of a std slot, checked the way std checks it: null
    /// means the process has no handle there.
    pub fn current_std_handle(id: u32) -> io::Result<Handle> {
        let handle = unsafe { GetStdHandle(id) };
        if handle == -1isize as Handle {
            Err(io::Error::last_os_error())
        } else if handle.is_null() {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no std handle in this slot",
            ))
        } else {
            Ok(handle)
        }
    }

    /// An owned copy of `handle` (the caller closes it).
    pub fn duplicate(handle: Handle) -> io::Result<Handle> {
        let mut dup = ptr::null_mut();
        let duplicated = unsafe {
            DuplicateHandle(
                CURRENT_PROCESS,
                handle,
                CURRENT_PROCESS,
                &raw mut dup,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if duplicated == 0 { Err(io::Error::last_os_error()) } else { Ok(dup) }
    }

    /// Close a handle this module created (`CloseHandle`).
    pub fn close(handle: Handle) {
        unsafe { CloseHandle(handle) };
    }

    pub fn set_std_handle(id: u32, handle: Handle) -> io::Result<()> {
        if unsafe { SetStdHandle(id, handle) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}
