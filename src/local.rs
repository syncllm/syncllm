//! Settings on the client machine: service URL, token, bindings, and the link
//! between a checkout and its project.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    adapters::{self, Bindings},
    apply::write_atomic,
    client::Client,
};

pub const BINDING_FILE: &str = ".syncllm.toml";

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub url: Option<String>,
    #[serde(flatten)]
    pub bindings: Bindings,
}

/// Links a checkout to a project by ID, so that a renamed folder or a second
/// worktree uses the same project.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkout {
    pub project_id: Uuid,
    pub project: String,
    pub clients: BTreeSet<adapters::Client>,
}

fn home(variable: &str, xdg: &str, fallback: &str) -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os(variable) {
        return Ok(dir.into());
    }
    if let Some(dir) = std::env::var_os(xdg).filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(dir).join("syncllm"));
    }
    let home = std::env::home_dir().context("the home directory is not known")?;
    Ok(home.join(fallback).join("syncllm"))
}

pub fn config_dir() -> Result<PathBuf> {
    home("SYNCLLM_CONFIG_DIR", "XDG_CONFIG_HOME", ".config")
}

pub fn state_dir() -> Result<PathBuf> {
    home("SYNCLLM_STATE_DIR", "XDG_STATE_HOME", ".local/state")
}

pub fn settings() -> Result<Settings> {
    let path = config_dir()?.join("config.toml");
    match fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("read {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// Stores the URL and the token. Only the owner can read the token file.
pub fn save_login(url: &str, token: &str) -> Result<()> {
    let dir = config_dir()?;
    let mut settings = settings()?;
    settings.url = Some(url.into());
    write_atomic(
        &dir.join("config.toml"),
        toml::to_string(&settings)?.as_bytes(),
        0o600,
    )?;
    write_atomic(&dir.join("token"), token.trim().as_bytes(), 0o600)
}

pub fn client() -> Result<Client> {
    let url = match std::env::var("SYNCLLM_URL") {
        Ok(url) => url,
        Err(_) => settings()?
            .url
            .context("no service is configured; run `syncllm login`")?,
    };
    let token = match std::env::var("SYNCLLM_TOKEN") {
        Ok(token) => token,
        Err(_) => fs::read_to_string(config_dir()?.join("token"))
            .context("no token is stored; run `syncllm login`")?,
    };
    Ok(Client::new(&url, &token)?)
}

/// Finds the binding in this directory or above it.
pub fn find_checkout(from: &Path) -> Result<Option<(PathBuf, Checkout)>> {
    for dir in from.ancestors() {
        let path = dir.join(BINDING_FILE);
        match fs::read_to_string(&path) {
            Ok(text) => {
                let checkout =
                    toml::from_str(&text).with_context(|| format!("read {}", path.display()))?;
                return Ok(Some((dir.to_path_buf(), checkout)));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        }
    }
    Ok(None)
}

pub fn save_checkout(dir: &Path, checkout: &Checkout) -> Result<()> {
    if checkout.clients.is_empty() {
        bail!("name at least one client");
    }
    write_atomic(
        &dir.join(BINDING_FILE),
        toml::to_string(checkout)?.as_bytes(),
        0o644,
    )
}
