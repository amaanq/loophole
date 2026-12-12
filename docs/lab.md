# Lab

`loophole-lab` hands out short-lived sandboxes ("leases") cloned from a golden image, and deletes
them when the caller releases them or stops using them. Callers are scripts and agents on any host.
Every command runs over ssh on derecho, which drives the other hosts over ssh, and prints one JSON
object.

```
ssh derecho loophole-lab lease win-x64 --ttl 45m
{"id":"wx-3f2a","platform":"win-x64","host":"derecho","expires":1796380758,...}
```

The lab knows nothing about Discord. A platform's golden image carries the build and the account,
and test scripts drive everything else through `exec`, `put` and `get`.

## Platforms

| Platform | Guest | Runs on | Sandbox | Ready in | Screen |
|---|---|---|---|---|---|
| `win-x64` | Windows 11 | derecho | loophole VM clone, AMD GPU through native context | 18 s | 1920x1080 |
| `linux-x64` | Fedora KDE | derecho | loophole VM clone, AMD GPU through native context | 17 s | 1920x1080 |
| `win-arm64` | Windows 11 | ovrag | QEMU clone, VirtIO GPU display driver | 43 s | 1920x1080 |
| `linux-arm64` | Fedora KDE | ovrag | QEMU clone, Mali GPU through venus | 31 s | 1920x1080 |
| `macos` | macOS 26 | hraun, pingo, uvala, yardang | Tart clone, bridged to the LAN | 66 s | 1600x1000 |

Each platform allows 1 lease at a time. Every clone of one golden image signs in as the same
account, so the limit rises only once two clones of one token are shown to work together, or once a
second golden image with its own account exists. Linux containers and iOS simulators come later.

A loophole clone runs from the golden VM's definition with four changes. It gets its own name,
overlay disk and MAC address, its display is 1920x1080, and its sound is off. A QEMU clone on ovrag
runs from the platform's start script, and a Tart clone gets a random MAC address. `lease` asks
every guest for 1920x1080, and returns the size the guest settled on.

Leases cold boot. QEMU cannot snapshot a VM's RAM while virgl drives its GPU ("virgl is not yet
migratable"), and a software-rendered snapshot would not show how Phoenix behaves on real
hardware. Each lease boots a copy-on-write overlay of the golden disk, so it costs no disk until it
writes.

Every lease gets 6 GiB and 4 vCPUs. A Windows guest touches all of its RAM while it boots, so a
Windows lease holds 6.2 GiB on the host while using about 2.2. A Linux lease on derecho reports
the pages it frees through a virtio balloon, so a desktop at rest holds about 3.5 GiB. On ovrag
KSM merges the pages a Windows lease shares with `winarm`, about 3 GiB, while the Linux leases'
shared memfd RAM cannot be merged. A Windows lease on ovrag stays on the CIX P1's cores 0, 1 and
6 to 11, since Windows hangs in its boot manager when its vCPUs move between the two core types.

Screenshots and input for derecho's leases go through QEMU's D-Bus display. Leases on ovrag go
through a loophole-agent the lab starts beside each clone, and macOS leases through the
loophole-agent already installed in the guest.

## Commands

Every command prints one JSON object on stdout and exits 0, or prints `{"error": "..."}` and exits
1. Every command that names a lease also counts as a heartbeat. Times are Unix seconds.

| Command | Result |
|---|---|
| `lease PLATFORM [--ttl DUR]` | Boots a clone and returns once the desktop is up. On Windows that means `explorer.exe` runs in the console session, since automatic login can finish after sshd starts. `{id, platform, host, expires, idle_expires, screen: {width, height, scale}, ports: {ssh, ...}}` |
| `list` | `{leases: [...]}` with every live lease. |
| `heartbeat ID` | Pushes the idle deadline forward. `{idle_expires}` |
| `screenshot ID [--out PATH]` | Writes a PNG of the guest screen. `{path, width, height, scale}` |
| `input ID EVENT...` | Sends input in order. Events are `key:NAME`, `down:NAME`, `up:NAME`, `text:STRING`, `move:X,Y`, `click:X,Y[,BUTTON]` and `scroll:DY`. Key names are QEMU qcodes such as `ret`, `esc`, `ctrl`, `meta_l` and `a`, and `meta_l` is Command on macOS. `text` types ASCII on a US layout. `{}` |
| `exec ID [--gui] [--env K=V]... -- CMD...` | Runs a command in the guest. Without `--gui` it runs in the guest's ssh shell, PowerShell on Windows, and returns `{status, stdout, stderr}`. With `--gui` it starts the command in the logged-in desktop session and returns `{started: true}`. |
| `put ID LOCAL REMOTE` | Copies a file or directory into the guest. On Windows remote paths may use `%LOCALAPPDATA%`, `%USERPROFILE%` and `%TEMP%`, and elsewhere `~/`. `{}` |
| `get ID REMOTE LOCAL` | Copies a file or directory out of the guest. `{}` |
| `forward ID GUEST_PORT` | Forwards a guest port to a free port on derecho's 127.0.0.1. `{port}` |
| `wait-port ID GUEST_PORT [--timeout DUR]` | Returns once the guest port accepts connections. `{}` |
| `release ID` | Collects artifacts, then deletes the clone. `{artifacts}` |

Coordinates in `input` and `screenshot` are screenshot pixels on every platform.

`ports.ssh` in a lease is a port on derecho's 127.0.0.1 that reaches the guest's sshd, so
`ssh -p PORT USER@127.0.0.1` on derecho logs in. For a guest on another host it is an ssh tunnel
the lab keeps open until release.

`exec --gui` exists because an ssh login runs outside the desktop. Windows puts it in session 0, so
the lab starts the command through a one-shot scheduled task in the user's interactive session.
On Linux the command runs as a unit of the user's systemd, and on macOS through launchd's GUI
domain for the user.

To reach a guest service such as Sunbird's debug shell, `forward ID 4242` then connect to the
returned port. Secrets such as `sunbird/debug-shell-token` come out through `get` and never through
the lab's own output. The token is also among a lease's artifacts when `collect` names Sunbird's
folder.

## Lifetimes

| Limit | Default | Behavior |
|---|---|---|
| Idle TTL | 15 min | A lease with no command for this long is reaped. |
| Lease TTL | 45 min | Set with `--ttl`. The lease is reaped at this time even if active. |
| Hard cap | 2 h | `--ttl` cannot exceed it. |

`loophole-lab serve` runs as a user service on derecho and does the reaping. The NixOS module
starts it with `programs.loophole.lab.enable`. `release` and reaping end the same way. Both copy
the platform's artifact paths to `$XDG_STATE_HOME/loophole/lab/artifacts/ID` on derecho, shut the
clone down, and delete its overlay and state. Artifacts are deleted after 24 hours and never leave
derecho, since Discord logs show private chats.

## Golden images

A platform is a file in `~/.config/loophole/lab/PLATFORM.toml` on derecho. Its `backend` says where
the golden VM lives.

```toml
guest = "windows"              # windows, linux or macos
user = "..."                   # the guest account for ssh and --gui
identity = "~/.ssh/id_rsaslop" # the key that account accepts
max = 1
collect = [
  '%LOCALAPPDATA%\DiscordPhoenix\sunbird',
  '%LOCALAPPDATA%\CrashDumps',
]
memory_gib = 6                 # a lease's RAM and vCPUs, if not the golden VM's
cpus = 4

# a loophole VM on derecho
[backend]
kind = "loophole"
vm = "slop2"

# a QEMU VM on another host, booted from scripts there
[backend]
kind = "qemu"
host = "ovrag"
dir = "~/vms/win11-arm"        # holds the disk and UEFI variables
disk = "disk.qcow2"
vars = "efi-vars.fd"
qemu_img = "/nix/store/...-qemu-11.1.2/bin/qemu-img"
start = "~/vms/win11-arm/lab-start.sh" # boots $LAB_DIR/disk.qcow2, ssh on 127.0.0.1:$LAB_SSH
agent = "~/vms/win11-arm/lab-agent.sh" # loophole-agent on $LAB_DIR/qmp.sock, port $LAB_AGENT

# a Tart VM on a Mac
[backend]
kind = "tart"
host = "hraun"
vm = "discord"
tart = "/Users/amaanq/tart/tart-bin/bin/tart"
bridge = "en0"
mirrors = ["pingo", "uvala", "yardang"] # Macs holding a copy of the golden, same tart and bridge
```

A Mac runs at most two macOS VMs, Apple's license limit, which Virtualization.framework enforces.
A macOS lease boots on the Tart host or mirror running the fewest VMs, counting the golden VM and
anything else Tart runs there, and fails when every Mac runs two.

`loophole-lab golden PLATFORM` freezes the golden VM's current disk, and refuses while the VM runs
or a lease is out.

- A loophole VM's disk becomes a read-only `base.qcow2` and the VM gets a fresh overlay on top, so
  it keeps working and its later changes stay out of leases. Its UEFI variables and TPM are copied
  with the base, so a clone unseals the same TPM as the install it boots.
- A QEMU VM's disk becomes a read-only `golden.qcow2` beside it in the same way, with its UEFI
  variables copied to `golden.vars`.
- A Tart VM is cloned to `lab-PLATFORM`, which is then streamed to every mirror.

Refreezing commits the VM's overlay into the base, or clones the Tart VM again.

A golden image needs
- an account signed into an existing test account, since fresh logins hit MFA and captchas
- OpenSSH server with derecho's key for that account, and on Windows PowerShell as its default
  shell
- automatic login to the desktop, with no lock screen. On macOS `/etc/kcpassword` must hold the
  account's current password, or the clone stops at the login window
- Discord auto-update off
- 100% display scale
- on Windows, Windows Update off and a Defender exclusion for the Sunbird DLL's folder, since
  Defender has flagged it before
- no running Discord at shutdown, so every lease launches its own

## Open questions

- Several clones of one signed-in image run the same account at once. Discord might invalidate the
  cloned token, so test this before relying on 2 concurrent Windows leases.
- On a macOS clone the keychain may prompt for a password before Discord can read its token. Check
  this before relying on Tart leases.
- The golden VMs keep running as everyday VMs, signed in to the same account as their leases.
