use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};

pub const IDLE: Duration = Duration::from_mins(15);
pub const DEFAULT_TTL: Duration = Duration::from_mins(45);
pub const MAX_TTL: Duration = Duration::from_hours(2);
pub const ARTIFACT_AGE: Duration = Duration::from_hours(24);

fn xdg(var: &str, fallback: &str) -> PathBuf {
    match std::env::var_os(var) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(fallback),
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A golden image and how to reach and clean up its clones, from
/// `~/.config/loophole/lab/PLATFORM.toml`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Platform {
    #[serde(skip)]
    pub name: String,
    /// The loophole VM whose disk is the golden image.
    pub vm: String,
    /// The guest account for ssh and `exec --gui`.
    pub user: String,
    /// The private key that account accepts.
    pub identity: PathBuf,
    pub max: usize,
    #[serde(default)]
    pub collect: Vec<String>,
}

impl Platform {
    pub fn load(name: &str) -> Result<Self> {
        loophole_vm::config::check_name(name)?;
        let path = xdg("XDG_CONFIG_HOME", ".config").join(format!("loophole/lab/{name}.toml"));
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let mut platform: Self =
            toml::from_str(&text).with_context(|| format!("in {}", path.display()))?;

        if let Ok(rest) = platform.identity.strip_prefix("~") {
            platform.identity = xdg("HOME", "").join(rest);
        }

        name.clone_into(&mut platform.name);
        Ok(platform)
    }

    /// Lease names start with the platform's initials, so `win-x64` leases are `wx-...`.
    pub fn prefix(&self) -> String {
        self.name
            .split('-')
            .filter_map(|part| part.chars().next())
            .collect()
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Screen {
    pub width: u32,
    pub height: u32,
    pub scale: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Lease {
    pub id: String,
    pub platform: String,
    pub host: String,
    pub user: String,
    pub identity: PathBuf,
    pub ssh: u16,
    pub created: u64,
    /// The lease ends at this time, active or not.
    pub expires: u64,
    /// The lease ends at this time unless a command names it first.
    pub idle_expires: u64,
    pub screen: Screen,
    /// Guest ports forwarded to host ports on 127.0.0.1.
    pub forwards: BTreeMap<u16, u16>,
    pub collect: Vec<String>,
}

impl Lease {
    pub fn touch(&mut self) {
        self.idle_expires = (now() + IDLE.as_secs()).min(self.expires);
    }

    pub fn expired(&self) -> bool {
        now() >= self.idle_expires
    }
}

/// Lease records and artifacts in `$XDG_STATE_HOME/loophole/lab`. A held [`Lock`] serializes
/// every change, so `max` holds across concurrent callers.
pub struct Store {
    root: PathBuf,
}

pub struct Lock {
    _file: File,
}

impl Store {
    pub fn open() -> Result<Self> {
        let root = xdg("XDG_STATE_HOME", ".local/state").join("loophole/lab");
        fs::create_dir_all(root.join("leases"))?;
        fs::create_dir_all(root.join("artifacts"))?;
        Ok(Self { root })
    }

    pub fn lock(&self) -> Result<Lock> {
        let file = File::create(self.root.join("lock"))?;
        flock(&file, FlockOperation::LockExclusive).context("locking the lab")?;
        Ok(Lock { _file: file })
    }

    fn record(&self, id: &str) -> PathBuf {
        self.root.join("leases").join(format!("{id}.json"))
    }

    pub fn artifacts(&self, id: &str) -> PathBuf {
        self.root.join("artifacts").join(id)
    }

    pub fn shots(&self) -> Result<PathBuf> {
        let dir = self.root.join("shots");
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    pub fn load(&self, _lock: &Lock, id: &str) -> Result<Lease> {
        loophole_vm::config::check_name(id)?;
        let path = self.record(id);

        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!("there is no lease {id}"),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };

        serde_json::from_str(&text).with_context(|| format!("in {}", path.display()))
    }

    pub fn save(&self, _lock: &Lock, lease: &Lease) -> Result<()> {
        let path = self.record(&lease.id);
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(lease)?)?;
        fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))
    }

    pub fn forget(&self, _lock: &Lock, id: &str) -> Result<()> {
        match fs::remove_file(self.record(id)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    pub fn all(&self, lock: &Lock) -> Result<Vec<Lease>> {
        let mut leases = Vec::new();

        for entry in fs::read_dir(self.root.join("leases"))? {
            let path = entry?.path();

            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }

            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };

            match self.load(lock, id) {
                Ok(lease) => leases.push(lease),
                Err(e) => eprintln!("loophole-lab: {e:#}"),
            }
        }

        leases.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(leases)
    }

    /// Deletes artifact directories older than [`ARTIFACT_AGE`], since Discord logs show private
    /// chats.
    pub fn sweep_artifacts(&self) -> Result<()> {
        for entry in fs::read_dir(self.root.join("artifacts"))? {
            let entry = entry?;
            let old = entry
                .metadata()?
                .modified()?
                .elapsed()
                .is_ok_and(|age| age > ARTIFACT_AGE);

            if old {
                fs::remove_dir_all(entry.path())?;
            }
        }

        Ok(())
    }
}

pub fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;

    for entry in fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
        let entry = entry?;
        let target = to.join(entry.file_name());

        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)
                .with_context(|| format!("copying {}", entry.path().display()))?;
        }
    }

    Ok(())
}

/// Parses `90s`, `45m` or `2h`.
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let number: u64 = number
        .parse()
        .map_err(|_| format!("expected a duration such as 45m (not {text:?})"))?;

    let seconds = match unit {
        "s" => number,
        "m" | "" => number * 60,
        "h" => number * 3600,
        _ => {
            return Err(format!(
                "expected s, m or h after the number (not {text:?})"
            ));
        },
    };

    Ok(Duration::from_secs(seconds))
}
