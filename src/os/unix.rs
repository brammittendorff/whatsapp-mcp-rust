use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use tokio::net::{UnixListener, UnixStream};

pub type Stream = UnixStream;

pub const START_HINT: &str = "systemctl --user enable --now whatsapp-mcp";

/// The folder that holds the data folders of all programs.
pub fn data_base() -> Result<PathBuf> {
    let var = |name| std::env::var_os(name).filter(|v| !v.is_empty());
    var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(var("HOME")?).join(".local/share")))
        .context("HOME is not set")
}

/// Creates a folder that nobody else on this machine can open.
pub fn private_dir(dir: &Path) -> Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    std::fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    Ok(())
}

/// Creates or empties a file that only its owner can read.
pub fn private_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

fn socket(dir: &Path) -> PathBuf {
    dir.join("mcp.sock")
}

pub struct Listener {
    listener: UnixListener,
    path: PathBuf,
}

impl Listener {
    /// Only call this while holding the lock on the folder: a socket that is
    /// still there is then a leftover.
    pub fn bind(dir: &Path) -> Result<Self> {
        let path = socket(dir);
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let listener = UnixListener::bind(&path)
            .with_context(|| format!("cannot listen on {}", path.display()))?;
        std::fs::set_permissions(&path, Permissions::from_mode(0o600))?;
        Ok(Self { listener, path })
    }

    pub async fn accept(&mut self) -> std::io::Result<Stream> {
        Ok(self.listener.accept().await?.0)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub async fn connect(dir: &Path) -> std::io::Result<Stream> {
    UnixStream::connect(socket(dir)).await
}

pub fn start_service() -> Result<()> {
    let started = Command::new("systemctl")
        .args(["--user", "enable", "--now", "whatsapp-mcp"])
        .status();
    if !started.is_ok_and(|s| s.success()) {
        bail!("could not start the service; try: {START_HINT}");
    }
    Ok(())
}

/// Starts the service for an MCP client, whose answers go to our output.
pub fn wake_service() -> Result<()> {
    Command::new("systemctl")
        .args(["--user", "start", "whatsapp-mcp"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    Ok(())
}

pub fn prepare_terminal() {}

/// Whether ChatGPT is installed but was never opened. Not known here.
pub fn has_chatgpt() -> bool {
    false
}

/// Where Claude Desktop may keep its settings.
pub fn claude_desktop_dirs() -> Vec<PathBuf> {
    std::env::home_dir()
        .map(|home| home.join(".config/Claude"))
        .into_iter()
        .collect()
}
