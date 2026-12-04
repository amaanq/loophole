use std::fmt::Write as _;
use std::net::{Ipv4Addr, TcpStream};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::Serialize;

use crate::store::{Guest, Lease};

#[derive(Serialize)]
pub struct Ran {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// ssh's options for reaching the guest. `port_flag` is `-p` for ssh and `-P` for scp.
pub fn options(lease: &Lease, port_flag: &str) -> Vec<String> {
    let mut options: Vec<String> = [
        port_flag,
        &lease.ssh.port.to_string(),
        "-i",
        &lease.identity.to_string_lossy(),
        "-o",
        "IdentitiesOnly=yes",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=5",
        "-o",
        "StrictHostKeyChecking=no",
        "-o",
        "UserKnownHostsFile=/dev/null",
        "-o",
        "LogLevel=ERROR",
    ]
    .map(str::to_owned)
    .into();

    if let Some(jump) = &lease.ssh.jump {
        options.extend(["-J".to_owned(), jump.clone()]);
    }

    options
}

pub fn target(lease: &Lease) -> String {
    format!("{}@{}", lease.user, lease.ssh.address)
}

/// `text` as one POSIX shell word.
pub fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

pub fn run(lease: &Lease, command: &str) -> Result<Ran> {
    let output = Command::new("ssh")
        .args(options(lease, "-p"))
        .arg(target(lease))
        .arg(command)
        .stdin(Stdio::null())
        .output()
        .context("running ssh")?;

    Ok(ran(output))
}

fn ran(output: Output) -> Ran {
    Ran {
        status: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn checked(lease: &Lease, command: &str) -> Result<String> {
    let ran = run(lease, command)?;

    if ran.status != 0 {
        bail!("`{command}` failed ({}): {}", ran.status, ran.stderr.trim());
    }

    Ok(ran.stdout)
}

/// `command` with `env` set, in the guest's ssh shell, PowerShell on Windows.
pub fn with_env(guest: Guest, env: &[(String, String)], command: &[String]) -> String {
    let mut line = String::new();

    for (key, value) in env {
        let _ = match guest {
            Guest::Windows => write!(line, "$env:{key} = '{}'; ", value.replace('\'', "''")),
            Guest::Linux | Guest::Macos => write!(line, "export {key}={}; ", quoted(value)),
        };
    }

    line.push_str(&command.join(" "));
    line
}

/// A guest path as scp takes it. On Windows `%LOCALAPPDATA%`, `%USERPROFILE%` and `%TEMP%` are
/// expanded, and elsewhere `~/` is dropped, since scp's relative paths start at the home
/// directory.
fn remote_path(lease: &Lease, path: &str) -> Result<String> {
    if lease.guest != Guest::Windows {
        return Ok(path.strip_prefix("~/").unwrap_or(path).to_owned());
    }

    let home = checked(lease, "$env:USERPROFILE")?.trim().to_owned();
    let local = format!("{home}\\AppData\\Local");

    Ok(path
        .replace("%LOCALAPPDATA%", &local)
        .replace("%USERPROFILE%", &home)
        .replace("%TEMP%", &format!("{local}\\Temp"))
        .replace('\\', "/"))
}

fn scp(lease: &Lease, from: &str, to: &str) -> Result<()> {
    let output = Command::new("scp")
        .arg("-r")
        .args(options(lease, "-P"))
        .args([from, to])
        .stdin(Stdio::null())
        .output()
        .context("running scp")?;

    if !output.status.success() {
        bail!(
            "copying {from} to {to}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    Ok(())
}

pub fn put(lease: &Lease, local: &Path, remote: &str) -> Result<()> {
    let remote = remote_path(lease, remote)?;
    scp(
        lease,
        &local.to_string_lossy(),
        &format!("{}:{remote}", target(lease)),
    )
}

pub fn get(lease: &Lease, remote: &str, local: &Path) -> Result<()> {
    let remote = remote_path(lease, remote)?;
    scp(
        lease,
        &format!("{}:{remote}", target(lease)),
        &local.to_string_lossy(),
    )
}

fn tag() -> Result<String> {
    let mut tag = [0_u8; 4];
    rustix::rand::getrandom(&mut tag, rustix::rand::GetRandomFlags::empty())?;
    Ok(format!("{:08x}", u32::from_le_bytes(tag)))
}

/// Starts `command` in the logged-in desktop session, which an ssh login is outside of. Windows
/// puts ssh in session 0, so a one-shot scheduled task with `/IT` runs it in the console session.
/// Linux runs it as a unit of the user's systemd, whose environment holds the desktop's, and
/// macOS through launchd's GUI domain for the user.
pub fn start_gui(lease: &Lease, env: &[(String, String)], command: &[String]) -> Result<()> {
    match lease.guest {
        Guest::Windows => start_task(lease, env, command),
        Guest::Linux => {
            let mut line = String::from("systemd-run --user --collect --quiet");

            for (key, value) in env {
                let _ = write!(line, " --setenv={}", quoted(&format!("{key}={value}")));
            }

            line += " -- ";
            line += &command.join(" ");
            checked(lease, &line).map(drop)
        },
        Guest::Macos => {
            let line = format!(
                "sudo -n launchctl asuser \"$(id -u)\" sudo -n -u \"$USER\" nohup sh -c {} </dev/null >/dev/null 2>&1 &",
                quoted(&with_env(Guest::Macos, env, command))
            );
            checked(lease, &line).map(drop)
        },
    }
}

fn start_task(lease: &Lease, env: &[(String, String)], command: &[String]) -> Result<()> {
    let home = checked(lease, "$env:USERPROFILE")?.trim().to_owned();
    let task = format!("loophole-gui-{}", tag()?);
    let mut script = String::from("@echo off\r\n");

    for (key, value) in env {
        script += &format!("set \"{key}={value}\"\r\n");
    }

    script += &format!("start \"\" {}\r\ndel \"%~f0\"\r\n", command.join(" "));

    let local = std::env::temp_dir().join(format!("{task}.cmd"));
    std::fs::write(&local, script)?;
    let copied = scp(
        lease,
        &local.to_string_lossy(),
        &format!("{}:{task}.cmd", target(lease)),
    );
    let _ = std::fs::remove_file(&local);
    copied?;

    let file = format!("{home}\\{task}.cmd");
    checked(
        lease,
        &format!(
            "schtasks /Create /F /TN {task} /SC ONCE /ST 00:00 /IT /RU {} /TR '\"{file}\"'; if ($LASTEXITCODE) {{ exit $LASTEXITCODE }}; schtasks /Run /TN {task}; $ran = $LASTEXITCODE; schtasks /Delete /F /TN {task} | Out-Null; exit $ran",
            lease.user
        ),
    )?;

    Ok(())
}

pub fn port_open(lease: &Lease, port: u16) -> Result<bool> {
    let probe = match lease.guest {
        Guest::Windows => format!(
            "try {{ (New-Object Net.Sockets.TcpClient).Connect('127.0.0.1', {port}); exit 0 }} catch {{ exit 1 }}"
        ),
        Guest::Linux | Guest::Macos => {
            format!("bash -c 'exec 3<>/dev/tcp/127.0.0.1/{port}' 2>/dev/null")
        },
    };
    Ok(run(lease, &probe)?.status == 0)
}

pub fn wait_port(lease: &Lease, port: u16, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;

    while !port_open(lease, port)? {
        if Instant::now() > deadline {
            bail!("guest port {port} did not open in {} s", timeout.as_secs());
        }

        std::thread::sleep(Duration::from_millis(500));
    }

    Ok(())
}

/// Waits until ssh answers and the desktop session runs. Automatic login can finish after sshd
/// starts, and `exec --gui` needs that session.
pub fn wait_desktop(lease: &Lease, timeout: Duration, alive: &dyn Fn() -> bool) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let (probe, expect) = match lease.guest {
        Guest::Windows => (
            "tasklist /FI \"IMAGENAME eq explorer.exe\" /FI \"SESSION ne 0\" /NH",
            "explorer.exe",
        ),
        Guest::Linux => (
            "systemctl --user is-active graphical-session.target",
            "active",
        ),
        Guest::Macos => ("stat -f %Su /dev/console", lease.user.as_str()),
    };

    loop {
        if !alive() {
            bail!("the VM exited while booting");
        }

        let ran = run(lease, probe);

        if ran.is_ok_and(|r| r.status == 0 && r.stdout.trim().contains(expect)) {
            return Ok(());
        }

        if Instant::now() > deadline {
            bail!("the desktop did not come up in {} s", timeout.as_secs());
        }

        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Forwards guest port `port` to a free port on this host's 127.0.0.1 through the guest's sshd,
/// for guests on another host. The ssh process outlives this command and its pid is returned.
pub fn tunnel(lease: &Lease, port: u16) -> Result<(u16, i32)> {
    let local = crate::vm::free_port()?;
    let mut child = Command::new("ssh")
        .args(options(lease, "-p"))
        .args(["-N", "-o", "ExitOnForwardFailure=yes", "-L"])
        .arg(format!("127.0.0.1:{local}:127.0.0.1:{port}"))
        .arg(target(lease))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .context("running ssh")?;
    let deadline = Instant::now() + Duration::from_secs(15);

    while TcpStream::connect((Ipv4Addr::LOCALHOST, local)).is_err() {
        if child.try_wait()?.is_some() || Instant::now() > deadline {
            let _ = child.kill();
            bail!("ssh could not forward guest port {port}");
        }

        std::thread::sleep(Duration::from_millis(100));
    }

    Ok((local, child.id() as i32))
}

/// Ends a [`tunnel`] if the pid still belongs to it.
pub fn close_tunnel(pid: i32) {
    let ours = std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| {
        line.split(|&b| b == 0)
            .any(|arg| arg == b"ExitOnForwardFailure=yes")
    });

    if ours && let Some(pid) = rustix::process::Pid::from_raw(pid) {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
    }
}
