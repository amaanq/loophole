//! Shares a Wayland guest's clipboard with loophole over the virtio serial port
//! `dev.loophole.clipboard`. `wl-paste --watch` reports each copy through the data-control
//! protocol, which background clients may use, and `wl-copy` sets the host's text.

use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::Duration;

use loophole_wire::clipboard;

const PORT: &str = "/dev/virtio-ports/dev.loophole.clipboard";
/// The port's descriptor number, inherited by the `copied` child that `wl-paste` runs.
const FD_VAR: &str = "LOOPHOLE_CLIPBOARD_FD";

fn copied() -> io::Result<()> {
    let fd: i32 = std::env::var(FD_VAR)
        .ok()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| io::Error::other(format!("{FD_VAR} is not set")))?;
    let mut text = String::new();
    io::stdin().read_to_string(&mut text)?;

    if text.is_empty() {
        return Ok(());
    }

    // SAFETY: the descriptor is this process's own copy, inherited from the parent.
    let port = unsafe { File::from_raw_fd(fd) };
    let mut frame = Vec::new();
    clipboard::write_text(&mut frame, &text)?;
    (&port).write_all(&frame)
}

fn serve() -> io::Result<()> {
    let port = OpenOptions::new().read(true).write(true).open(PORT)?;
    let fd = port.as_raw_fd();
    // A child inherits the descriptor only without close-on-exec.
    let flags = unsafe { libc_fcntl(fd, F_GETFD, 0) };

    if flags < 0 || unsafe { libc_fcntl(fd, F_SETFD, flags & !FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut watch = Command::new("wl-paste")
        .args(["--no-newline", "--type", "text", "--watch"])
        .arg(std::env::current_exe()?)
        .arg("copied")
        .env(FD_VAR, fd.to_string())
        .spawn()?;
    let mut reader = io::BufReader::new(&port);

    loop {
        // The port reads as ended while no loophole-agent holds the host's end.
        let Some(text) = clipboard::read_text(&mut reader)? else {
            if watch.try_wait()?.is_some() {
                return Err(io::Error::other("wl-paste exited"));
            }

            thread::sleep(Duration::from_secs(1));
            continue;
        };
        let mut copy = Command::new("wl-copy").stdin(Stdio::piped()).spawn()?;
        copy.stdin
            .take()
            .expect("piped")
            .write_all(text.as_bytes())?;
        copy.wait()?;
    }
}

const F_GETFD: i32 = 1;
const F_SETFD: i32 = 2;
const FD_CLOEXEC: i32 = 1;

unsafe extern "C" {
    #[link_name = "fcntl"]
    fn libc_fcntl(fd: i32, cmd: i32, arg: i32) -> i32;
}

fn main() -> ExitCode {
    let result = match std::env::args().nth(1).as_deref() {
        Some("copied") => copied(),
        None => serve(),
        Some(other) => Err(io::Error::other(format!("unknown command {other}"))),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("loophole-guest: {e}");
            ExitCode::FAILURE
        },
    }
}
