use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::Serialize;

use crate::store::Lease;

#[derive(Serialize)]
pub struct Ran {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

fn options(lease: &Lease, port_flag: &str) -> Vec<String> {
    [
        port_flag,
        &lease.ssh.to_string(),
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
    .into()
}

fn target(lease: &Lease) -> String {
    format!("{}@127.0.0.1", lease.user)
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

/// The guest's home directory, `C:\Users\NAME`, where scp's relative paths land.
fn home(lease: &Lease) -> Result<String> {
    Ok(checked(lease, "$env:USERPROFILE")?.trim().to_owned())
}

/// A Windows path as scp takes it, with `%LOCALAPPDATA%`, `%USERPROFILE%` and `%TEMP%` expanded.
fn remote_path(home: &str, path: &str) -> String {
    let local = format!("{home}\\AppData\\Local");
    path.replace("%LOCALAPPDATA%", &local)
        .replace("%USERPROFILE%", home)
        .replace("%TEMP%", &format!("{local}\\Temp"))
        .replace('\\', "/")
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
    let remote = remote_path(&home(lease)?, remote);
    scp(
        lease,
        &local.to_string_lossy(),
        &format!("{}:{remote}", target(lease)),
    )
}

pub fn get(lease: &Lease, remote: &str, local: &Path) -> Result<()> {
    let remote = remote_path(&home(lease)?, remote);
    scp(
        lease,
        &format!("{}:{remote}", target(lease)),
        &local.to_string_lossy(),
    )
}

/// Starts `command` in the logged-in desktop session. ssh lands in session 0, which has no
/// desktop, so a one-shot scheduled task with `/IT` runs it in the console session instead.
pub fn start_gui(lease: &Lease, env: &[(String, String)], command: &[String]) -> Result<()> {
    let home = home(lease)?;
    let mut tag = [0_u8; 4];
    rustix::rand::getrandom(&mut tag, rustix::rand::GetRandomFlags::empty())?;
    let task = format!("loophole-gui-{:08x}", u32::from_le_bytes(tag));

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
    let probe = format!(
        "try {{ (New-Object Net.Sockets.TcpClient).Connect('127.0.0.1', {port}); exit 0 }} catch {{ exit 1 }}"
    );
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

/// Waits until ssh answers and Explorer runs in the console session. Automatic login can finish
/// after sshd starts, and `exec --gui` needs that session.
pub fn wait_desktop(lease: &Lease, timeout: Duration, alive: &dyn Fn() -> bool) -> Result<()> {
    let deadline = Instant::now() + timeout;

    loop {
        if !alive() {
            bail!("the VM exited while booting");
        }

        let ran = run(
            lease,
            "tasklist /FI \"IMAGENAME eq explorer.exe\" /FI \"SESSION ne 0\" /NH",
        );

        if ran.is_ok_and(|r| r.status == 0 && r.stdout.contains("explorer.exe")) {
            return Ok(());
        }

        if Instant::now() > deadline {
            bail!("the desktop did not come up in {} s", timeout.as_secs());
        }

        std::thread::sleep(Duration::from_secs(2));
    }
}
