//! Golden images and the clones booted from them.

use std::fs;
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use loophole_vm::config::{self, DiskSource, Forward, Mac, Proto, Resolution, VmConfig};
use loophole_vm::qmp::{self, Qmp};
use loophole_vm::{RunPaths, Tools, dirs, run};

use crate::store::{Guest, Size};

pub const SCREEN: Resolution = Resolution {
    width: 1920,
    height: 1080,
};

fn golden_disk(cfg: &VmConfig) -> Result<PathBuf> {
    match cfg.disks.as_slice() {
        [disk] => match &disk.source {
            DiskSource::Image(path) => Ok(path.clone()),
            DiskSource::Device(path) => {
                bail!(
                    "{} boots from {}, a host disk, which cannot be cloned",
                    cfg.name,
                    path.display()
                )
            },
        },
        disks => bail!(
            "{} has {} disks, a golden VM has one",
            cfg.name,
            disks.len()
        ),
    }
}

/// The read-only image a golden VM's disk is an overlay on.
pub fn base(cfg: &VmConfig) -> Result<PathBuf> {
    Ok(golden_disk(cfg)?.with_file_name("base.qcow2"))
}

/// A copy of the golden VM's UEFI variables and TPM, taken with the base so a clone boots the
/// same Windows install without unsealing a different TPM.
fn frozen(cfg: &VmConfig) -> PathBuf {
    dirs::data_dir(&cfg.name).join("golden")
}

fn qemu_img(tools: &Tools, args: &[&std::ffi::OsStr]) -> Result<()> {
    let output = Command::new(&tools.qemu_img)
        .args(args)
        .output()
        .context("running qemu-img")?;

    if !output.status.success() {
        bail!(
            "qemu-img {}: {}",
            args.first()
                .map(|a| a.to_string_lossy())
                .unwrap_or_default(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    Ok(())
}

fn overlay(tools: &Tools, base: &Path, path: &Path) -> Result<()> {
    qemu_img(
        tools,
        &[
            "create".as_ref(),
            "-q".as_ref(),
            "-f".as_ref(),
            "qcow2".as_ref(),
            "-F".as_ref(),
            "qcow2".as_ref(),
            "-b".as_ref(),
            base.as_os_str(),
            path.as_os_str(),
        ],
    )
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("setting the mode of {}", path.display()))
}

/// Freezes `cfg`'s disk as the base clones boot from. The first time, the disk becomes the base
/// and the VM gets an empty overlay on it. Later, the overlay's changes are committed into the
/// base.
pub fn freeze(cfg: &VmConfig, tools: &Tools) -> Result<PathBuf> {
    if run::running_pid(&cfg.name).is_some() {
        bail!("{} is running, shut it down first", cfg.name);
    }

    let disk = golden_disk(cfg)?;
    let base = base(cfg)?;

    if base.exists() {
        set_mode(&base, 0o644)?;
        let committed = qemu_img(tools, &["commit".as_ref(), "-q".as_ref(), disk.as_os_str()]);
        set_mode(&base, 0o444)?;
        committed?;
    } else {
        fs::rename(&disk, &base).with_context(|| format!("moving {}", disk.display()))?;
        set_mode(&base, 0o444)?;

        if let Err(e) = overlay(tools, &base, &disk) {
            let _ = set_mode(&base, 0o644);
            let _ = fs::rename(&base, &disk);
            return Err(e);
        }
    }

    let data = dirs::data_dir(&cfg.name);
    let frozen = frozen(cfg);
    let _ = fs::remove_dir_all(&frozen);
    fs::create_dir_all(&frozen)?;
    fs::copy(data.join("OVMF_VARS.fd"), frozen.join("OVMF_VARS.fd"))
        .context("copying the UEFI variables")?;

    if data.join("tpm").exists() {
        crate::store::copy_dir(&data.join("tpm"), &frozen.join("tpm"))?;
    }

    Ok(base)
}

pub fn free_port() -> Result<u16> {
    Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port())
}

/// Writes clone `id` of the golden VM: an overlay on its base, copies of its frozen UEFI
/// variables and TPM, and a definition the lab and loophole's window both read. Returns the
/// definition and the host port forwarded to the guest's ssh.
pub fn clone(
    golden: &VmConfig,
    tools: &Tools,
    id: &str,
    guest: Guest,
    size: Size,
) -> Result<(VmConfig, u16)> {
    let base = base(golden)?;
    let frozen = frozen(golden);

    if !base.exists() || !frozen.join("OVMF_VARS.fd").exists() {
        bail!(
            "{} has no golden image, run `loophole-lab golden` first",
            golden.name
        );
    }

    let data = dirs::data_dir(id);
    fs::create_dir_all(&data)?;
    let disk_path = data.join("disk.qcow2");
    overlay(tools, &base, &disk_path)?;
    fs::copy(frozen.join("OVMF_VARS.fd"), data.join("OVMF_VARS.fd"))?;
    set_mode(&data.join("OVMF_VARS.fd"), 0o600)?;

    if frozen.join("tpm").exists() {
        crate::store::copy_dir(&frozen.join("tpm"), &data.join("tpm"))?;
    }

    let ssh = free_port()?;
    let mut cfg = golden.clone();
    id.clone_into(&mut cfg.name);
    cfg.disks[0].source = DiskSource::Image(disk_path);
    cfg.media.install = None;
    cfg.media.driver_disc = false;
    cfg.pci.clear();
    cfg.usb.clear();
    cfg.sound.enabled = false;
    cfg.display.resolution = Some(SCREEN);

    cfg.memory.free_page_reporting = guest == Guest::Linux;

    if let Some(gib) = size.memory_gib {
        cfg.memory.size_gib = gib;
    }

    if let Some(cpus) = size.cpus {
        cfg.cpu.sockets = 1;
        cfg.cpu.cores = cpus;
        cfg.cpu.threads = 1;
    }

    let nic = cfg
        .nics
        .first_mut()
        .with_context(|| format!("{} has no network adapter for ssh", golden.name))?;

    if nic.backend != config::NetBackend::User {
        bail!(
            "{}'s first network adapter is a TAP device, which clones cannot share",
            golden.name
        );
    }

    nic.mac = Some(Mac::random());
    nic.forwards = vec![Forward {
        proto: Proto::Tcp,
        address: Some(Ipv4Addr::LOCALHOST),
        host: ssh,
        guest: 22,
    }];
    cfg.nics.truncate(1);

    config::save(&cfg)?;
    Ok((cfg, ssh))
}

/// Ends clone `id`'s QEMU and deletes everything it wrote.
pub fn destroy(id: &str) -> Result<()> {
    let run = RunPaths::new(id);

    if let Some(pid) = run::running_pid(id) {
        if let Ok(mut qmp) = Qmp::connect(&run.qmp()) {
            let _ = qmp.run(&qmp::Command::Quit);
        }

        let deadline = Instant::now() + Duration::from_secs(10);

        while run::running_pid(id).is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }

        if run::running_pid(id).is_some()
            && let Some(pid) = rustix::process::Pid::from_raw(pid)
        {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    }

    let cfg = config::load(id).unwrap_or_else(|_| VmConfig::new(id));

    config::remove(&cfg)?;
    let _ = fs::remove_dir_all(&run.dir);
    Ok(())
}
