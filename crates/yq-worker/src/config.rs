// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use yq_distributed::WorkspaceInfo;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerConfig {
    pub worker_id: Uuid,
    pub display_name: String,
    pub master_url: String,
    pub credential_file: PathBuf,
    pub state_directory: PathBuf,
    pub heartbeat_interval_seconds: u64,
    pub max_parallel: u16,
    pub workspaces: Vec<WorkerWorkspace>,
    #[serde(default)]
    pub secret_sources: Vec<LocalSecretSource>,
    /// Programs that the Worker may use for independent verification.
    /// A remote task selects only a logical name, never an executable path.
    #[serde(default)]
    pub verification: VerificationPolicy,
    /// Claude Code permission mode used when spawning the claude-code executor.
    /// `default` denies every Write/Edit tool call in headless mode, so tasks
    /// report success while no artifact is produced. `acceptEdits` lets the
    /// agent write inside its isolated worktree without granting shell access.
    #[serde(default = "default_claude_permission_mode")]
    pub claude_permission_mode: String,
}

fn default_claude_permission_mode() -> String {
    "acceptEdits".to_string()
}

/// Worker-local verification allowlist. Cargo is opt-in; the secure default
/// only enables the built-in Git cleanliness check.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerificationPolicy {
    #[serde(default = "default_git_path")]
    pub git_path: PathBuf,
    #[serde(default)]
    pub cargo_path: Option<PathBuf>,
}

impl Default for VerificationPolicy {
    fn default() -> Self {
        Self {
            git_path: default_git_path(),
            cargo_path: None,
        }
    }
}

fn default_git_path() -> PathBuf {
    #[cfg(windows)]
    {
        for candidate in [
            r"C:\\Program Files\\Git\\cmd\\git.exe",
            r"C:\\Program Files\\Git\\bin\\git.exe",
        ] {
            let path = PathBuf::from(candidate);
            if path.is_file() {
                return path;
            }
        }
        PathBuf::from(r"C:\\Program Files\\Git\\cmd\\git.exe")
    }
    #[cfg(not(windows))]
    {
        for candidate in ["/usr/bin/git", "/usr/local/bin/git", "/bin/git"] {
            let path = PathBuf::from(candidate);
            if path.is_file() {
                return path;
            }
        }
        PathBuf::from("/usr/bin/git")
    }
}

impl VerificationPolicy {
    pub fn validate(&self) -> Result<()> {
        validate_verified_executable("git", &self.git_path)?;
        if let Some(path) = &self.cargo_path {
            validate_verified_executable("cargo", path)?;
        }
        Ok(())
    }

    pub fn path_for(&self, logical_name: &str) -> Result<PathBuf> {
        let path = match logical_name {
            "git" => &self.git_path,
            "cargo" => self
                .cargo_path
                .as_ref()
                .context("verification program 'cargo' is not enabled on this Worker")?,
            other => bail!(
                "verification program '{other}' is not allowlisted; allowed names are git and cargo"
            ),
        };
        validate_verified_executable(logical_name, path)?;
        Ok(path.clone())
    }
}

fn validate_verified_executable(name: &str, path: &Path) -> Result<()> {
    if !path.is_absolute() {
        bail!("verification {name} path must be absolute");
    }
    let metadata = fs::symlink_metadata(path).with_context(|| {
        format!(
            "verification {name} path does not exist: {}",
            path.display()
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        bail!(
            "verification {name} path must be a regular non-symlink file: {}",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            bail!(
                "verification {name} path is not executable: {}",
                path.display()
            );
        }
    }
    let basename = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    if basename != name {
        bail!("verification {name} path basename must be {name}");
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalSecretSource {
    /// Opaque ref used by Master registry, e.g. `worker:openrouter`.
    pub reference: String,
    /// Supported: `dotenv_file` and `toml_file`; values never leave this Worker.
    pub kind: String,
    pub path: PathBuf,
    pub key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerWorkspace {
    pub workspace_id: String,
    pub display_name: String,
    pub local_path: PathBuf,
    #[serde(default)]
    pub git_remote_fingerprint: Option<String>,
}

impl WorkerWorkspace {
    pub fn inventory_info(&self) -> Result<WorkspaceInfo> {
        let path = self
            .local_path
            .canonicalize()
            .with_context(|| format!("workspace '{}' does not exist", self.workspace_id))?;
        if !path.is_dir() {
            bail!("workspace '{}' is not a directory", self.workspace_id);
        }
        Ok(WorkspaceInfo {
            workspace_id: self.workspace_id.clone(),
            display_name: self.display_name.clone(),
            local_path: path.to_string_lossy().into_owned(),
            git_remote_fingerprint: self.git_remote_fingerprint.clone(),
            available: true,
        })
    }
}

impl WorkerConfig {
    pub fn default_path() -> Result<PathBuf> {
        Ok(home_dir()?.join(".yunqiagent").join("worker.toml"))
    }

    pub fn load(path: &Path, local_only: bool) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("failed to read Worker config {}", path.display()))?;
        let config: Self = toml::from_str(&text).context("Worker config.toml is invalid")?;
        config.validate(local_only)?;
        Ok(config)
    }

    pub fn write_new(path: &Path, config: &Self) -> Result<()> {
        config.validate(false)?;
        if path.exists() {
            bail!("Worker config already exists: {}", path.display());
        }
        let parent = path
            .parent()
            .context("Worker config path has no parent directory")?;
        fs::create_dir_all(parent)?;
        set_private_dir(parent)?;
        let text = toml::to_string_pretty(config)?;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        use std::io::Write;
        options.open(path)?.write_all(text.as_bytes())?;
        Ok(())
    }

    pub fn validate(&self, local_only: bool) -> Result<()> {
        if self.worker_id.is_nil() {
            bail!("worker_id must be assigned by the Master");
        }
        if self.display_name.trim().is_empty() || self.display_name.len() > 120 {
            bail!("display_name is empty or too long");
        }
        if !(3..=60).contains(&self.heartbeat_interval_seconds) {
            bail!("heartbeat_interval_seconds must be between 3 and 60");
        }
        if self.max_parallel == 0 || self.max_parallel > 32 {
            bail!("max_parallel must be between 1 and 32");
        }
        if local_only {
            validate_master_endpoint(&self.master_url, true)?;
        } else {
            validate_master_url(&self.master_url)?;
        }
        self.verification.validate()?;
        if !self.credential_file.is_file() {
            bail!(
                "Worker credential file does not exist: {}",
                self.credential_file.display()
            );
        }
        check_private_file(&self.credential_file)?;
        let mut ids = HashSet::new();
        for workspace in &self.workspaces {
            if workspace.workspace_id.trim().is_empty()
                || !ids.insert(workspace.workspace_id.as_str())
            {
                bail!("workspace IDs must be non-empty and unique");
            }
            workspace.inventory_info()?;
        }
        let mut refs = HashSet::new();
        for source in &self.secret_sources {
            if !source.reference.starts_with("worker:") || !refs.insert(source.reference.as_str()) {
                bail!("secret source references must be unique and start with worker:");
            }
            if !matches!(source.kind.as_str(), "dotenv_file" | "toml_file")
                || source.key.trim().is_empty()
                || !source.path.is_file()
            {
                bail!(
                    "secret source '{}' is invalid or unavailable",
                    source.reference
                );
            }
            check_private_file(&source.path)?;
        }
        if self.workspaces.is_empty() {
            bail!(
                "at least one workspace must be configured before this Worker can receive coding tasks"
            );
        }
        Ok(())
    }
}

pub fn validate_master_url(url: &str) -> Result<()> {
    validate_master_endpoint(url, false)
}

fn validate_master_endpoint(url: &str, local_only: bool) -> Result<()> {
    let parsed = url::Url::parse(url).context("master_url is not a valid URL")?;
    if parsed.scheme() != "ws" {
        bail!("Worker currently accepts ws:// only on encrypted Tailnet addresses");
    }
    let host = parsed.host().context("master_url has no host")?;
    let ip = match host {
        url::Host::Ipv4(ip) => std::net::IpAddr::V4(ip),
        url::Host::Ipv6(ip) => std::net::IpAddr::V6(ip),
        url::Host::Domain(_) => {
            bail!("master_url must use an explicit Tailscale IP, not a public DNS name")
        }
    };
    if local_only && !ip.is_loopback() {
        bail!("local-only Worker mode requires a loopback Master IP");
    }
    if !local_only && !yq_distributed::is_tailnet_ip(ip) {
        bail!("master_url host is outside the Tailscale address range");
    }
    if parsed.port().is_none() {
        bail!("master_url must include the Master port");
    }
    Ok(())
}

pub fn home_dir() -> Result<PathBuf> {
    yq_distributed::resolve_user_home().context("cannot resolve current user's home directory")
}

#[cfg(unix)]
fn check_private_file(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(path)?.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        bail!(
            "Worker token file must have mode 0600 (currently {:o})",
            mode
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_private_file(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_private_dir(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_loopback_and_public_master_urls() {
        assert!(validate_master_url("ws://100.64.1.2:7428").is_ok());
        assert!(validate_master_url("ws://127.0.0.1:7428").is_err());
        assert!(validate_master_endpoint("ws://127.0.0.1:7428", true).is_ok());
        assert!(validate_master_endpoint("ws://100.64.1.2:7428", true).is_err());
        assert!(validate_master_url("ws://example.com:7428").is_err());
        assert!(validate_master_url("wss://100.64.1.2:7428").is_err());
    }
}
