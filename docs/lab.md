# Lab

`loophole-lab` hands out short-lived sandboxes ("leases") cloned from a golden image, and deletes
them when the caller releases them or stops using them. Callers are scripts and agents on any host,
so every command runs over ssh on the host that owns the platform and prints one JSON object.

```
ssh derecho loophole-lab lease win-x64 --ttl 45m
{"id":"wx-3f2a","platform":"win-x64","host":"derecho","expires":1796380758,...}
```

The lab knows nothing about Discord. A platform's golden image carries the build and the account,
and test scripts drive everything else through `exec`, `put` and `get`.

## Platforms

| Platform | Host | Sandbox | Ready in | Concurrent leases |
|---|---|---|---|---|
| `win-x64` | derecho | QEMU clone of a golden disk, AMD GPU through native context | 16 s | 1 |
| `win-arm64` | ovrag | QEMU clone of a golden disk | 30 to 60 s | 1 |
| `macos` | hraun | Tart clone | 10 to 15 s | 1 |

The limit per platform is the number of test accounts, not RAM. Every clone of one golden image
signs in as the same account, so `win-x64` stays at 1 until two clones of one token are shown to
work together, or until a second golden image with its own account exists. Linux containers and
iOS simulators come later.

A clone runs from the golden VM's definition with four changes. It gets its own name, overlay
disk and MAC address, its display is 1920x1080, and its sound is off, so a lease never plays
through the host's speakers and every lease starts at the same screen size whatever the golden VM
uses day to day.

Windows leases cold boot. QEMU cannot snapshot a VM's RAM while virgl drives its GPU ("virgl is not
yet migratable"), and a software-rendered snapshot would not show how Phoenix behaves on real
hardware. Each lease boots a copy-on-write overlay of the golden disk, so it costs no disk until it
writes.

## Commands

Every command prints one JSON object on stdout and exits 0, or prints `{"error": "..."}` and exits
1. Every command that names a lease also counts as a heartbeat. Times are Unix seconds.

| Command | Result |
|---|---|
| `lease PLATFORM [--ttl DUR]` | Boots a clone and returns once the desktop is up. On Windows that means `explorer.exe` runs in the console session, since automatic login can finish after sshd starts. `{id, platform, host, expires, idle_expires, screen: {width, height, scale}, ports: {ssh, ...}}` |
| `list` | `{leases: [...]}` with every live lease on this host. |
| `heartbeat ID` | Pushes the idle deadline forward. `{idle_expires}` |
| `screenshot ID [--out PATH]` | Writes a PNG of the guest screen. `{path, width, height, scale}` |
| `input ID EVENT...` | Sends input in order. Events are `key:NAME`, `down:NAME`, `up:NAME`, `text:STRING`, `move:X,Y`, `click:X,Y[,BUTTON]` and `scroll:DY`. Key names are QEMU qcodes such as `ret`, `esc`, `ctrl` and `a`. `text` types ASCII on a US layout. `{}` |
| `exec ID [--gui] [--env K=V]... -- CMD...` | Runs a command in the guest. Without `--gui` it runs in the guest's ssh shell, PowerShell on Windows, and returns `{status, stdout, stderr}`. With `--gui` it starts the command in the logged-in desktop session and returns `{started: true}`. |
| `put ID LOCAL REMOTE` | Copies a file or directory into the guest. Remote paths may use `%LOCALAPPDATA%`, `%USERPROFILE%` and `%TEMP%`. `{}` |
| `get ID REMOTE LOCAL` | Copies a file or directory out of the guest. `{}` |
| `forward ID GUEST_PORT` | Forwards a guest port to a free host port on 127.0.0.1. `{port}` |
| `wait-port ID GUEST_PORT [--timeout DUR]` | Returns once the guest port accepts connections. `{}` |
| `release ID` | Collects artifacts, then deletes the clone. `{artifacts}` |

Coordinates in `input` and `screenshot` are screen pixels on every platform, including macOS,
where the lab converts them to points.

`exec --gui` exists because ssh on Windows runs in session 0, which has no desktop. The lab starts
the command through a one-shot scheduled task in the user's interactive session.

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

`loophole-lab serve` runs as a user service on each host and does the reaping. The NixOS module
starts it with `programs.loophole.lab.enable`. `release` and
reaping end the same way. Both copy the platform's artifact paths to
`$XDG_STATE_HOME/loophole/lab/artifacts/ID` on the host, shut the clone down, and delete its overlay
and state. Artifacts are deleted after 24 hours and never leave the host, since Discord logs show
private chats.

## Golden images

A platform is a file in `~/.config/loophole/lab/PLATFORM.toml` on its host.

```toml
vm = "slop2"                 # the loophole VM whose disk is the golden image
user = "..."                 # slop2's guest account for ssh and --gui
identity = "~/.ssh/id_rsaslop" # the key that account accepts
max = 1
collect = [
  '%LOCALAPPDATA%\DiscordPhoenix\sunbird',
  '%LOCALAPPDATA%\CrashDumps',
]
```

`loophole-lab golden PLATFORM` freezes the named VM's current disk as the base. It renames the disk
to a read-only base image and gives the VM a fresh overlay on top, so the VM keeps working and its
later changes stay out of leases. Refreezing requires zero live leases, and it commits the VM's
overlay into the base. The VM's UEFI variables and TPM are copied with the base, so a clone unseals
the same TPM as the install it boots.

A golden image needs
- an account signed into an existing test account, since fresh logins hit MFA and captchas
- OpenSSH server with the host's key for that account, and PowerShell as its default shell
- automatic login to the desktop, with no lock screen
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
