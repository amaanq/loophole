//! Short-lived VM sandboxes for test scripts and agents. Every command prints one JSON object on
//! stdout, or `{"error": ...}` with exit status 1. See docs/lab.md.

mod guest;
mod remote;
mod screen;
mod store;
mod vm;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use loophole_vm::{Tools, config, run};
use serde::Serialize;

use crate::screen::Gesture;
use crate::store::{Backend, Lease, Lock, Place, Platform, Screen, Store, Target, TartGolden};

#[derive(Parser)]
#[command(
    version,
    about = "Lease short-lived VM sandboxes cloned from golden images"
)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Freeze PLATFORM's VM disk as the base its leases boot from
    Golden { platform: String },
    /// Boot a clone of PLATFORM's golden image and wait for its desktop
    Lease {
        platform: String,
        #[arg(long, value_parser = store::parse_duration)]
        ttl: Option<Duration>,
    },
    /// List the live leases
    List,
    /// Push a lease's idle deadline forward
    Heartbeat { id: String },
    /// Write a PNG of the guest screen
    Screenshot {
        id: String,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Send input: key:NAME down:NAME up:NAME text:STRING move:X,Y click:X,Y[,BUTTON] scroll:DY
    Input {
        id: String,
        #[arg(required = true)]
        events: Vec<Gesture>,
    },
    /// Run a command in the guest, over ssh or (--gui) in the desktop session
    Exec {
        id: String,
        #[arg(long)]
        gui: bool,
        #[arg(long, value_parser = parse_env)]
        env: Vec<(String, String)>,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Copy a file or directory into the guest
    Put {
        id: String,
        local: PathBuf,
        remote: String,
    },
    /// Copy a file or directory out of the guest
    Get {
        id: String,
        remote: String,
        local: PathBuf,
    },
    /// Forward a guest TCP port to a free port on the host's 127.0.0.1
    Forward { id: String, port: u16 },
    /// Wait until a guest TCP port accepts connections
    WaitPort {
        id: String,
        port: u16,
        #[arg(long, value_parser = store::parse_duration, default_value = "60s")]
        timeout: Duration,
    },
    /// Collect a lease's artifacts and delete it
    Release { id: String },
    /// Reap expired leases until stopped
    Serve,
}

fn parse_env(text: &str) -> Result<(String, String), String> {
    text.split_once('=')
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .ok_or_else(|| format!("expected KEY=VALUE (not {text:?})"))
}

#[derive(Serialize)]
struct Leased<'a> {
    id: &'a str,
    platform: &'a str,
    host: String,
    expires: u64,
    idle_expires: u64,
    screen: Screen,
    ports: BTreeMap<String, u16>,
}

impl<'a> From<&'a Lease> for Leased<'a> {
    fn from(lease: &'a Lease) -> Self {
        let mut ports: BTreeMap<String, u16> = lease
            .forwards
            .iter()
            .map(|(guest, host)| (guest.to_string(), *host))
            .collect();

        match lease.place {
            Place::Local => ports.insert("ssh".into(), lease.ssh.port),
            Place::Qemu { .. } | Place::Tart { .. } => ports
                .remove("22")
                .and_then(|ssh| ports.insert("ssh".into(), ssh)),
        };

        let host = match &lease.place {
            Place::Local => hostname(),
            Place::Qemu { host, .. } | Place::Tart { host, .. } => host.clone(),
        };

        Self {
            id: &lease.id,
            platform: &lease.platform,
            host,
            expires: lease.expires,
            idle_expires: lease.idle_expires,
            screen: lease.screen,
            ports,
        }
    }
}

#[derive(Serialize)]
struct Frozen {
    base: String,
}

#[derive(Serialize)]
struct Listed<'a> {
    leases: Vec<Leased<'a>>,
}

#[derive(Serialize)]
struct Beat {
    idle_expires: u64,
}

#[derive(Serialize)]
struct Shot {
    path: PathBuf,
    width: u32,
    height: u32,
    scale: f64,
}

#[derive(Serialize)]
struct Started {
    started: bool,
}

#[derive(Serialize)]
struct Forwarded {
    port: u16,
}

#[derive(Serialize)]
struct Released {
    artifacts: PathBuf,
}

#[derive(Serialize)]
struct Failed {
    error: String,
}

fn json(value: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

fn hostname() -> String {
    rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned()
}

/// Loads a lease and counts the call as a heartbeat.
fn touched(store: &Store, lock: &Lock, id: &str) -> Result<Lease> {
    let mut lease = store.load(lock, id)?;

    if lease.expired() {
        bail!("lease {id} has expired");
    }

    lease.touch();
    store.save(lock, &lease)?;
    Ok(lease)
}

fn alive(lease: &Lease) -> Result<bool> {
    match &lease.place {
        Place::Local => Ok(run::running_pid(&lease.id).is_some()),
        Place::Qemu { host, .. } => remote::qemu_alive(host, &lease.id),
        Place::Tart { host, .. } => remote::tart_alive(host, &lease.id),
    }
}

fn destroy(lease: &Lease) -> Result<()> {
    for &pid in &lease.tunnels {
        guest::close_tunnel(pid);
    }

    match &lease.place {
        Place::Local => vm::destroy(&lease.id),
        Place::Qemu { host, dir, .. } => remote::qemu_destroy(host, &lease.id, dir),
        Place::Tart { host, tart } => remote::tart_destroy(host, tart, &lease.id),
    }
}

/// Starts the clone a lease record describes, and fills in where it runs.
fn boot(platform: &Platform, lease: &mut Lease) -> Result<()> {
    match &platform.backend {
        Backend::Loophole { vm } => {
            let golden = config::load(vm)?;
            let tools = Tools::from_env()?;
            let (cfg, ssh) =
                vm::clone(&golden, &tools, &lease.id, platform.guest, platform.size())?;
            lease.ssh.port = ssh;
            run::start(&cfg, &tools).map(drop)
        },
        Backend::Qemu(golden) => {
            // Set first, so a failed boot still cleans up on the host.
            lease.place = Place::Qemu {
                host: golden.host.clone(),
                dir: remote::qemu_dir(&lease.id),
                agent: 0,
            };
            let booted = remote::qemu_boot(golden, &lease.id, platform.size())?;

            if let Place::Qemu { agent, .. } = &mut lease.place {
                *agent = booted.agent;
            }

            lease.ssh = Target {
                jump: Some(golden.host.clone()),
                address: "127.0.0.1".into(),
                port: booted.ssh,
            };
            Ok(())
        },
        Backend::Tart(golden) => {
            let Place::Tart { host, .. } = &lease.place else {
                bail!("{} has no Mac picked", lease.id);
            };
            lease.ssh.address =
                remote::tart_boot(golden, host, &platform.name, &lease.id, platform.size())?
                    .to_string();
            lease.ssh.port = 22;
            Ok(())
        },
    }
}

/// The Mac with the most free macOS VM slots. Its VMs count whether they run yet or are leases
/// still booting.
fn tart_host<'a>(golden: &'a TartGolden, leases: &[Lease]) -> Result<&'a str> {
    let mut best: Option<(&str, usize)> = None;

    for host in golden.hosts() {
        let mut vms = match remote::tart_running(host) {
            Ok(vms) => vms,
            Err(e) => {
                eprintln!("skipping {host}: {e:#}");
                continue;
            },
        };

        vms.extend(leases.iter().filter_map(|l| match &l.place {
            Place::Tart { host: on, .. } if on == host => Some(l.id.clone()),
            _ => None,
        }));
        vms.sort_unstable();
        vms.dedup();

        if vms.len() < remote::MACOS_VMS && best.is_none_or(|(_, used)| vms.len() < used) {
            best = Some((host, vms.len()));
        }
    }

    best.map(|(host, _)| host).with_context(|| {
        format!(
            "every Mac already runs {} macOS VMs, Apple's limit",
            remote::MACOS_VMS
        )
    })
}

fn lease(store: &Store, platform: &str, ttl: Option<Duration>) -> Result<String> {
    let platform = Platform::load(platform)?;
    let ttl = ttl.unwrap_or(store::DEFAULT_TTL);

    if ttl > store::MAX_TTL {
        bail!("--ttl is at most {} min", store::MAX_TTL.as_secs() / 60);
    }

    let mut lease = {
        let lock = store.lock()?;
        let leases = store.all(&lock)?;
        let live = leases
            .iter()
            .filter(|l| l.platform == platform.name)
            .count();

        if live >= platform.max {
            bail!(
                "{} has {live} of {} leases out",
                platform.name,
                platform.max
            );
        }

        // Picked under the lock, so two leases booting at once count each other.
        let place = match &platform.backend {
            Backend::Tart(golden) => Place::Tart {
                host: tart_host(golden, &leases)?.to_owned(),
                tart: golden.tart.clone(),
            },
            Backend::Loophole { .. } | Backend::Qemu(_) => Place::Local,
        };

        let mut tag = [0_u8; 2];
        rustix::rand::getrandom(&mut tag, rustix::rand::GetRandomFlags::empty())?;
        let now = store::now();

        let mut lease = Lease {
            id: format!("{}-{:04x}", platform.prefix(), u16::from_le_bytes(tag)),
            platform: platform.name.clone(),
            guest: platform.guest,
            place,
            user: platform.user.clone(),
            identity: platform.identity.clone(),
            ssh: Target {
                jump: None,
                address: "127.0.0.1".into(),
                port: 0,
            },
            created: now,
            expires: now + ttl.as_secs(),
            idle_expires: 0,
            screen: Screen {
                width: vm::SCREEN.width,
                height: vm::SCREEN.height,
                scale: 1.0,
            },
            forwards: BTreeMap::new(),
            tunnels: Vec::new(),
            collect: platform.collect.clone(),
        };
        lease.touch();
        store.save(&lock, &lease)?;
        lease
    };

    let booted = boot(&platform, &mut lease)
        .and_then(|()| store.save(&store.lock()?, &lease))
        .and_then(|()| {
            guest::wait_desktop(&lease, Duration::from_secs(300), &|| {
                alive(&lease).unwrap_or(true)
            })
        })
        .and_then(|()| {
            let (width, height) = screen::settle(
                &lease,
                vm::SCREEN.width,
                vm::SCREEN.height,
                Duration::from_secs(60),
            )?;
            lease.screen.width = width;
            lease.screen.height = height;

            if !matches!(lease.place, Place::Local) {
                let (port, pid) = guest::tunnel(&lease, 22)?;
                lease.forwards.insert(22, port);
                lease.tunnels.push(pid);
            }

            store.save(&store.lock()?, &lease)
        });

    if let Err(e) = booted {
        let lock = store.lock()?;
        let _ = destroy(&lease);
        let _ = store.forget(&lock, &lease.id);
        return Err(e.context(format!("booting {}", lease.id)));
    }

    json(&Leased::from(&lease))
}

/// Copies the lease's artifacts to the host, then deletes the clone.
fn release(store: &Store, lock: &Lock, lease: &Lease) -> Result<PathBuf> {
    let artifacts = store.artifacts(&lease.id);

    if alive(lease).unwrap_or(false) {
        std::fs::create_dir_all(&artifacts)?;

        for path in &lease.collect {
            if let Err(e) = guest::get(lease, path, &artifacts) {
                eprintln!("loophole-lab: {}: {e:#}", lease.id);
            }
        }
    }

    destroy(lease)?;
    store.forget(lock, &lease.id)?;
    Ok(artifacts)
}

fn serve(store: &Store) -> Result<()> {
    loop {
        let lock = store.lock()?;

        for lease in store.all(&lock)? {
            // A lease's record exists from before its VM starts, so a young one may just be booting.
            let booting = store::now() < lease.created + 360;
            let dead = !booting && !alive(&lease).unwrap_or(true);

            if !lease.expired() && !dead {
                continue;
            }

            match release(store, &lock, &lease) {
                Ok(_) => eprintln!(
                    "loophole-lab: reaped {} ({})",
                    lease.id,
                    if dead { "its VM exited" } else { "expired" }
                ),
                Err(e) => eprintln!("loophole-lab: reaping {}: {e:#}", lease.id),
            }
        }

        drop(lock);

        if let Err(e) = store.sweep_artifacts() {
            eprintln!("loophole-lab: {e:#}");
        }

        std::thread::sleep(Duration::from_secs(20));
    }
}

fn dispatch(command: Cmd) -> Result<String> {
    let store = Store::open()?;

    match command {
        Cmd::Golden { platform } => {
            let platform = Platform::load(&platform)?;
            let lock = store.lock()?;

            if store
                .all(&lock)?
                .iter()
                .any(|l| l.platform == platform.name)
            {
                bail!("{} has leases out, release them first", platform.name);
            }

            let base = match &platform.backend {
                Backend::Loophole { vm } => vm::freeze(&config::load(vm)?, &Tools::from_env()?)?
                    .to_string_lossy()
                    .into_owned(),
                Backend::Qemu(golden) => remote::qemu_freeze(golden)?,
                Backend::Tart(golden) => remote::tart_freeze(golden, &platform.name)?,
            };

            json(&Frozen { base })
        },
        Cmd::Lease { platform, ttl } => lease(&store, &platform, ttl),
        Cmd::List => {
            let lock = store.lock()?;
            let leases = store.all(&lock)?;

            json(&Listed {
                leases: leases.iter().map(Leased::from).collect(),
            })
        },
        Cmd::Heartbeat { id } => {
            let lease = touched(&store, &store.lock()?, &id)?;

            json(&Beat {
                idle_expires: lease.idle_expires,
            })
        },
        Cmd::Screenshot { id, out } => {
            let lease = touched(&store, &store.lock()?, &id)?;
            let picture = screen::grab(&lease)?;
            let path = match out {
                Some(path) => path,
                None => store
                    .shots()?
                    .join(format!("{}-{}.png", lease.id, store::now())),
            };
            screen::write_png(&picture, &path)?;

            json(&Shot {
                path,
                width: picture.width,
                height: picture.height,
                scale: lease.screen.scale,
            })
        },
        Cmd::Input { id, events } => {
            let lease = touched(&store, &store.lock()?, &id)?;
            screen::input(&lease, &events)?;
            json(&serde_json::Map::new())
        },
        Cmd::Exec {
            id,
            gui,
            env,
            command,
        } => {
            let lease = touched(&store, &store.lock()?, &id)?;

            if gui {
                guest::start_gui(&lease, &env, &command)?;

                return json(&Started { started: true });
            }

            json(&guest::run(
                &lease,
                &guest::with_env(lease.guest, &env, &command),
            )?)
        },
        Cmd::Put { id, local, remote } => {
            let lease = touched(&store, &store.lock()?, &id)?;
            guest::put(&lease, &local, &remote)?;
            json(&serde_json::Map::new())
        },
        Cmd::Get { id, remote, local } => {
            let lease = touched(&store, &store.lock()?, &id)?;
            guest::get(&lease, &remote, &local)?;
            json(&serde_json::Map::new())
        },
        Cmd::Forward { id, port } => {
            let lock = store.lock()?;
            let mut lease = touched(&store, &lock, &id)?;

            if let Some(host) = lease.forwards.get(&port) {
                return json(&Forwarded { port: *host });
            }

            let host = if matches!(lease.place, Place::Local) {
                let host = vm::free_port()?;
                screen::forward(&lease.id, host, port)?;
                host
            } else {
                let (host, pid) = guest::tunnel(&lease, port)?;
                lease.tunnels.push(pid);
                host
            };

            lease.forwards.insert(port, host);
            store.save(&lock, &lease)?;
            json(&Forwarded { port: host })
        },
        Cmd::WaitPort { id, port, timeout } => {
            let lease = touched(&store, &store.lock()?, &id)?;
            guest::wait_port(&lease, port, timeout)?;
            json(&serde_json::Map::new())
        },
        Cmd::Release { id } => {
            let lock = store.lock()?;
            let lease = store.load(&lock, &id)?;
            let artifacts = release(&store, &lock, &lease)?;

            json(&Released { artifacts })
        },
        Cmd::Serve => serve(&store).map(|()| String::new()),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    match dispatch(cli.command).context("loophole-lab") {
        Ok(out) => {
            println!("{out}");
            ExitCode::SUCCESS
        },
        Err(e) => {
            let error = format!("{e:#}");
            println!(
                "{}",
                serde_json::to_string(&Failed { error }).unwrap_or_default()
            );
            ExitCode::FAILURE
        },
    }
}
