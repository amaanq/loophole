//! Short-lived VM sandboxes for test scripts and agents. Every command prints one JSON object on
//! stdout, or `{"error": ...}` with exit status 1. See docs/lab.md.

mod guest;
mod screen;
mod store;
mod vm;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use loophole_vm::{Tools, config, run};
use serde::Serialize;

use crate::screen::Gesture;
use crate::store::{Lease, Lock, Platform, Screen, Store};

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
    /// List the live leases on this host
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
    host: &'a str,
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
        ports.insert("ssh".into(), lease.ssh);

        Self {
            id: &lease.id,
            platform: &lease.platform,
            host: &lease.host,
            expires: lease.expires,
            idle_expires: lease.idle_expires,
            screen: lease.screen,
            ports,
        }
    }
}

#[derive(Serialize)]
struct Frozen {
    base: PathBuf,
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

fn lease(store: &Store, platform: &str, ttl: Option<Duration>) -> Result<String> {
    let platform = Platform::load(platform)?;
    let ttl = ttl.unwrap_or(store::DEFAULT_TTL);

    if ttl > store::MAX_TTL {
        bail!("--ttl is at most {} min", store::MAX_TTL.as_secs() / 60);
    }

    let golden = config::load(&platform.vm)?;
    let tools = Tools::from_env()?;

    let (lease, cfg) = {
        let lock = store.lock()?;
        let live = store
            .all(&lock)?
            .into_iter()
            .filter(|l| l.platform == platform.name)
            .count();

        if live >= platform.max {
            bail!(
                "{} has {live} of {} leases out",
                platform.name,
                platform.max
            );
        }

        let mut tag = [0_u8; 2];
        rustix::rand::getrandom(&mut tag, rustix::rand::GetRandomFlags::empty())?;
        let id = format!("{}-{:04x}", platform.prefix(), u16::from_le_bytes(tag));
        let (cfg, ssh) = vm::clone(&golden, &tools, &id)?;
        let now = store::now();

        let mut lease = Lease {
            id,
            platform: platform.name.clone(),
            host: hostname(),
            user: platform.user.clone(),
            identity: platform.identity.clone(),
            ssh,
            created: now,
            expires: now + ttl.as_secs(),
            idle_expires: 0,
            screen: Screen {
                width: vm::SCREEN.width,
                height: vm::SCREEN.height,
                scale: 1.0,
            },
            forwards: BTreeMap::new(),
            collect: platform.collect,
        };
        lease.touch();
        store.save(&lock, &lease)?;
        (lease, cfg)
    };

    let booted = run::start(&cfg, &tools)
        .map(drop)
        .and_then(|()| {
            guest::wait_desktop(&lease, Duration::from_secs(240), &|| {
                run::running_pid(&lease.id).is_some()
            })
        })
        .and_then(|()| screen::resize(&lease.id, lease.screen.width, lease.screen.height));

    if let Err(e) = booted {
        let lock = store.lock()?;
        let _ = vm::destroy(&lease.id);
        let _ = store.forget(&lock, &lease.id);
        return Err(e.context(format!("booting {}", lease.id)));
    }

    json(&Leased::from(&lease))
}

/// Copies the lease's artifacts to the host, then deletes the clone.
fn release(store: &Store, lock: &Lock, lease: &Lease) -> Result<PathBuf> {
    let artifacts = store.artifacts(&lease.id);

    if run::running_pid(&lease.id).is_some() {
        std::fs::create_dir_all(&artifacts)?;

        for path in &lease.collect {
            if let Err(e) = guest::get(lease, path, &artifacts) {
                eprintln!("loophole-lab: {}: {e:#}", lease.id);
            }
        }
    }

    vm::destroy(&lease.id)?;
    store.forget(lock, &lease.id)?;
    Ok(artifacts)
}

fn serve(store: &Store) -> Result<()> {
    loop {
        let lock = store.lock()?;

        for lease in store.all(&lock)? {
            // A lease's record exists from before QEMU starts, so a young one may just be booting.
            let booting = store::now() < lease.created + 300;
            let dead = !booting && run::running_pid(&lease.id).is_none();

            if !lease.expired() && !dead {
                continue;
            }

            match release(store, &lock, &lease) {
                Ok(_) => eprintln!(
                    "loophole-lab: reaped {} ({})",
                    lease.id,
                    if dead { "QEMU exited" } else { "expired" }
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

            let base = vm::freeze(&config::load(&platform.vm)?, &Tools::from_env()?)?;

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
            let picture = screen::grab(&lease.id)?;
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
            screen::input(
                &lease.id,
                (lease.screen.width, lease.screen.height),
                &events,
            )?;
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

            let mut line = String::new();

            for (key, value) in &env {
                let _ = write!(line, "$env:{key} = '{}'; ", value.replace('\'', "''"));
            }

            line += &command.join(" ");
            json(&guest::run(&lease, &line)?)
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

            let host = vm::free_port()?;
            screen::forward(&lease.id, host, port)?;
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
