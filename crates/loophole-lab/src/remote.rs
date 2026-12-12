//! Golden images and clones on other hosts, driven over ssh: QEMU VMs that a script starts, and
//! Tart VMs on a Mac.

use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, UdpSocket};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};

use crate::guest::quoted;
use crate::store::{QemuGolden, Size, TartGolden};

/// Runs a bash script on `host` and returns its stdout. The script goes over stdin, since a
/// host's login shell may not be POSIX.
fn script(host: &str, text: &str) -> Result<String> {
    let mut child = Command::new("ssh")
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", host])
        .args(["bash", "-s"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running ssh")?;

    child
        .stdin
        .take()
        .context("ssh stdin")?
        .write_all(format!("set -eu\n{text}").as_bytes())?;
    let output = child.wait_with_output()?;

    if !output.status.success() {
        bail!(
            "on {host}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// A path for bash, with a leading `~/` left outside the quotes so it expands.
fn path(text: &str) -> String {
    text.strip_prefix("~/")
        .map_or_else(|| quoted(text), |rest| format!("~/{}", quoted(rest)))
}

const LEASES: &str = ".local/state/loophole/lab";

/// Clone `id`'s directory on its host, relative to the home directory ssh starts in.
pub fn qemu_dir(id: &str) -> String {
    format!("{LEASES}/{id}")
}

fn unit(id: &str) -> String {
    format!("loophole-lab-{id}")
}

/// Freezes the VM's disk as `golden.qcow2` beside it, or commits the VM's overlay into it.
/// `qemu-img info` takes the disk's write lock, so it fails while QEMU has the disk open.
pub fn qemu_freeze(golden: &QemuGolden) -> Result<String> {
    let (q, disk, vars) = (
        path(&golden.qemu_img),
        quoted(&golden.disk),
        quoted(&golden.vars),
    );

    script(
        &golden.host,
        &format!(
            "cd {dir}
{q} info {disk} >/dev/null 2>&1 || {{ echo \"{disk} is in use, shut the VM down first\" >&2; exit 1; }}
if [ -e golden.qcow2 ]; then
  chmod 644 golden.qcow2
  {q} commit -q {disk} || {{ chmod 444 golden.qcow2; exit 1; }}
else
  mv {disk} golden.qcow2
  {q} create -q -f qcow2 -F qcow2 -b golden.qcow2 {disk} || {{ mv golden.qcow2 {disk}; exit 1; }}
fi
chmod 444 golden.qcow2
cp {vars} golden.vars
echo \"$PWD/golden.qcow2\"",
            dir = path(&golden.dir),
        ),
    )
    .map(|out| out.trim().to_owned())
}

pub struct Booted {
    pub ssh: u16,
    pub agent: u16,
}

/// Boots clone `id` of the golden VM in its own directory, with QEMU and loophole-agent as user
/// units, and returns the host ports of its sshd and agent.
pub fn qemu_boot(golden: &QemuGolden, id: &str, size: Size) -> Result<Booted> {
    let unit = unit(id);
    let mut env = String::new();

    if let Some(gib) = size.memory_gib {
        env += &format!(" -E LAB_MEM={gib}");
    }

    if let Some(cpus) = size.cpus {
        env += &format!(" -E LAB_CPUS={cpus}");
    }

    let out = script(
        &golden.host,
        &format!(
            "G=$(cd {dir} && pwd)
test -e \"$G/golden.qcow2\" || {{ echo \"$G has no golden image, run loophole-lab golden first\" >&2; exit 1; }}
L=\"$HOME/{LEASES}/{id}\"
mkdir -p \"$L\"
{q} create -q -f qcow2 -F qcow2 -b \"$G/golden.qcow2\" \"$L/disk.qcow2\"
cp \"$G/golden.vars\" \"$L/vars.fd\"
port() {{
  while :; do
    p=$((20000 + (RANDOM * 32768 + RANDOM) % 40000))
    [ -z \"$(ss -Htln \"sport = :$p\")\" ] && {{ echo $p; return; }}
  done
}}
S=$(port)
A=$(port)
systemd-run --user --quiet --collect --unit={unit} --working-directory=\"$G\" -E LAB_DIR=\"$L\" -E LAB_SSH=$S{env} {start}
systemd-run --user --quiet --collect --unit={unit}-agent -p Restart=always -p RestartSec=1 -p StartLimitIntervalSec=0 -E LAB_DIR=\"$L\" -E LAB_AGENT=$A {agent}
echo \"$S $A\"",
            dir = path(&golden.dir),
            q = path(&golden.qemu_img),
            start = path(&golden.start),
            agent = path(&golden.agent),
        ),
    )?;

    match out.split_whitespace().collect::<Vec<_>>().as_slice() {
        [ssh, agent] => Ok(Booted {
            ssh: ssh.parse()?,
            agent: agent.parse()?,
        }),
        _ => bail!("{}: booting {id} printed {out:?}", golden.host),
    }
}

pub fn qemu_alive(host: &str, id: &str) -> Result<bool> {
    let out = script(
        host,
        &format!("systemctl --user is-active {} || true", unit(id)),
    )?;
    Ok(out.trim() == "active")
}

pub fn qemu_destroy(host: &str, id: &str, dir: &str) -> Result<()> {
    let unit = unit(id);
    script(
        host,
        &format!(
            "systemctl --user stop {unit}-agent {unit} 2>/dev/null || true
rm -rf {}",
            quoted(dir)
        ),
    )
    .map(drop)
}

fn golden_name(platform: &str) -> String {
    format!("lab-{platform}")
}

/// Clones the Tart VM to `lab-PLATFORM`, replacing an earlier one. Cloning a running VM copies a
/// disk mid-write, so the VM must be stopped.
pub fn tart_freeze(golden: &TartGolden, platform: &str) -> Result<String> {
    let (tart, vm, name) = (
        path(&golden.tart),
        quoted(&golden.vm),
        golden_name(platform),
    );

    script(
        &golden.host,
        &format!(
            "if pgrep -qf \"tart run .*[ ]{vm}\\$\"; then echo \"{vm} is running, shut it down first\" >&2; exit 1; fi
{tart} delete {name} 2>/dev/null || true
{tart} clone {vm} {name}"
        ),
    )?;

    for mirror in &golden.mirrors {
        script(
            mirror,
            &format!("{tart} delete {name} 2>/dev/null || true\nmkdir -p ~/.tart/vms"),
        )?;
    }

    tart_mirror(golden, &name)?;
    Ok(name)
}

/// Streams `name` from the golden's host to every mirror at once, so the golden's host sends its
/// tens of GB once. tar keeps the disk image's holes on both ends.
fn tart_mirror(golden: &TartGolden, name: &str) -> Result<()> {
    if golden.mirrors.is_empty() {
        return Ok(());
    }

    let ssh = |host: &str, command: String| {
        let mut command_line = Command::new("ssh");
        command_line.args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            host,
            &command,
        ]);
        command_line
    };

    let mut source = ssh(&golden.host, format!("tar -C .tart/vms -cf - {name}"))
        .stdout(Stdio::piped())
        .spawn()
        .context("running ssh")?;
    let mut sinks = golden
        .mirrors
        .iter()
        .map(|mirror| {
            ssh(mirror, "tar -C .tart/vms -xSf -".to_owned())
                .stdin(Stdio::piped())
                .spawn()
                .map(|child| (mirror, child))
                .context("running ssh")
        })
        .collect::<Result<Vec<_>>>()?;

    let mut stream = source.stdout.take().context("ssh stdout")?;
    let mut buffer = vec![0; 1 << 20];

    loop {
        let read = stream.read(&mut buffer)?;

        if read == 0 {
            break;
        }

        for (mirror, sink) in &mut sinks {
            sink.stdin
                .as_mut()
                .context("ssh stdin")?
                .write_all(&buffer[..read])
                .with_context(|| format!("copying {name} to {mirror}"))?;
        }
    }

    if !source.wait()?.success() {
        bail!("{}: tar of {name} failed", golden.host);
    }

    for (mirror, mut sink) in sinks {
        drop(sink.stdin.take());

        if !sink.wait()?.success() {
            bail!("{mirror}: unpacking {name} failed");
        }
    }

    Ok(())
}

/// Apple's macOS license lets a Mac run two macOS VMs at once, and Virtualization.framework
/// refuses a third.
pub const MACOS_VMS: usize = 2;

/// The Tart VMs running on `host`, leases or not.
pub fn tart_running(host: &str) -> Result<Vec<String>> {
    let out = script(host, "pgrep -lf 'tart run ' | awk '{print $NF}' || true")?;
    Ok(out.lines().map(str::to_owned).collect())
}

/// Boots clone `id` of the golden VM, bridged so this host reaches it, and returns its address.
pub fn tart_boot(
    golden: &TartGolden,
    host: &str,
    platform: &str,
    id: &str,
    size: Size,
) -> Result<Ipv4Addr> {
    let (tart, name) = (path(&golden.tart), golden_name(platform));
    let mut set = String::new();

    if let Some(gib) = size.memory_gib {
        set += &format!(" --memory {}", gib * 1024);
    }

    if let Some(cpus) = size.cpus {
        set += &format!(" --cpu {cpus}");
    }

    let out = script(
        host,
        &format!(
            "{tart} clone {name} {id}
{tart} set {id} --random-mac{set}
mkdir -p {LEASES}
nohup {tart} run --no-graphics --net-bridged={bridge} {id} </dev/null >{LEASES}/{id}.log 2>&1 &
sed -n 's/.*\"macAddress\" *: *\"\\([^\"]*\\)\".*/\\1/p' ~/.tart/vms/{id}/config.json
ipconfig getifaddr {bridge}",
            bridge = quoted(&golden.bridge),
        ),
    )?;

    let (mac, address) = match out.split_whitespace().collect::<Vec<_>>().as_slice() {
        [mac, address] => (mac.to_ascii_lowercase(), address.parse::<Ipv4Addr>()?),
        _ => bail!("{host}: booting {id} printed {out:?}"),
    };

    neighbor(&mac, address, Duration::from_secs(180), &|| {
        tart_alive(host, id).unwrap_or(true)
    })
    .with_context(|| format!("finding {id} ({mac}) on {address}'s network"))
}

/// The address of `mac` on the /24 around `near`. The Mac's own ARP table reads as empty over
/// ssh, so this host asks every address on the subnet, which fills its own table.
fn neighbor(
    mac: &str,
    near: Ipv4Addr,
    timeout: Duration,
    alive: &dyn Fn() -> bool,
) -> Result<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    let [a, b, c, _] = near.octets();
    let deadline = Instant::now() + timeout;

    loop {
        for d in 1..255 {
            let _ = socket.send_to(&[0], (Ipv4Addr::new(a, b, c, d), 9));
        }

        std::thread::sleep(Duration::from_secs(2));
        let table = std::fs::read_to_string("/proc/net/arp")?;
        let found = table.lines().skip(1).find_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            (fields.get(2) == Some(&"0x2") && fields.get(3) == Some(&mac))
                .then(|| fields[0].parse().ok())
                .flatten()
        });

        if let Some(address) = found {
            return Ok(address);
        }

        if Instant::now() > deadline {
            bail!("no answer in {} s", timeout.as_secs());
        }

        if !alive() {
            bail!("the VM exited");
        }

        std::thread::sleep(Duration::from_secs(3));
    }
}

pub fn tart_alive(host: &str, id: &str) -> Result<bool> {
    let out = script(
        host,
        &format!("pgrep -qf \"tart run .*[ ]{id}\\$\" && echo up || true"),
    )?;
    Ok(out.trim() == "up")
}

pub fn tart_destroy(host: &str, tart: &str, id: &str) -> Result<()> {
    let tart = path(tart);
    script(
        host,
        &format!(
            "{tart} stop --timeout 10 {id} 2>/dev/null || true
for _ in $(seq 15); do pgrep -qf \"tart run .*[ ]{id}\\$\" || break; sleep 1; done
pkill -9 -f \"tart run .*[ ]{id}\\$\" && sleep 1 || true
{tart} delete {id} 2>/dev/null || true
rm -f {LEASES}/{id}.log"
        ),
    )
    .map(drop)
}
