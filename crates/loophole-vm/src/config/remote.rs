use anyhow::Result;
use serde::Deserialize;

use crate::config::Os;

/// A guest on another machine, viewed through the loophole-agent running inside it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remote {
    #[serde(skip)]
    pub name: String,
    pub os: Os,
    /// Reached over ssh, so the user's ssh keys and config apply.
    pub host: String,
    #[serde(default)]
    pub user: Option<String>,
    /// The agent's port on the guest's loopback.
    #[serde(default = "agent_port")]
    pub port: u16,
    #[serde(default)]
    pub swap_ctrl_cmd: bool,
}

const fn agent_port() -> u16 {
    loophole_wire::PORT
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoteFile {
    remote: Remote,
}

impl Remote {
    pub(super) fn parse(name: &str, text: &str) -> Result<Self> {
        let mut remote = toml::from_str::<RemoteFile>(text)?.remote;
        remote.name = name.into();
        Ok(remote)
    }

    pub fn ssh_target(&self) -> String {
        self.user
            .as_ref()
            .map_or_else(|| self.host.clone(), |user| format!("{user}@{}", self.host))
    }
}
