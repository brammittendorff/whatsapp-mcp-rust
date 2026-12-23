use std::ffi::{OsStr, c_void};
use std::fs::File;
use std::io::{Error, ErrorKind};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr::null_mut;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_PIPE_BUSY, HANDLE, HANDLE_FLAG_INHERIT, LocalFree,
    SetHandleInformation,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, GetTokenInformation, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, SetFileSecurityW, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
use windows_sys::Win32::System::Console::{
    ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle, STD_ERROR_HANDLE,
    STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

pub type Stream = NamedPipeClient;

pub const START_HINT: &str = "whatsapp-mcp start";
/// Started without a window; it runs `whatsapp-mcp background`.
const LAUNCHER: &str = "whatsapp-mcp-background.exe";
const MAX_LOG: u64 = 5 * 1024 * 1024;

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}

/// The identifier Windows uses for the current user.
fn user_sid() -> std::io::Result<String> {
    let mut token: HANDLE = null_mut();
    // SAFETY: plain calls with valid out pointers; the token is closed below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(Error::last_os_error());
    }
    // More than a user and the longest identifier need, and aligned for both.
    let mut buffer = [0u64; 32];
    let mut size = 0;
    // SAFETY: the buffer is as large as stated.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &mut size,
        )
    };
    let failed = Error::last_os_error();
    // SAFETY: the token is ours and is not used again.
    unsafe { CloseHandle(token) };
    if ok == 0 {
        return Err(failed);
    }
    let mut text = null_mut();
    // SAFETY: the call above filled the buffer with a TOKEN_USER; Windows
    // allocates the text, which ends in a zero and is freed here.
    unsafe {
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
            return Err(Error::last_os_error());
        }
        let length = (0..).take_while(|i| *text.add(*i) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        LocalFree(text.cast());
        Ok(sid)
    }
}

/// Access rules for something that only this user, and Windows itself, may use.
struct Private(PSECURITY_DESCRIPTOR);

impl Private {
    /// `flags` say whether the rules also hold for what is inside.
    fn new(flags: &str) -> std::io::Result<Self> {
        let sid = user_sid()?;
        let rules = wide(format!("D:P(A;{flags};GA;;;{sid})(A;{flags};GA;;;SY)"));
        let mut found = null_mut();
        // SAFETY: the text ends in a zero; Windows allocates the result.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                rules.as_ptr(),
                SDDL_REVISION_1,
                &mut found,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(Error::last_os_error());
        }
        Ok(Self(found))
    }

    /// Only valid as long as `self` is.
    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

impl Drop for Private {
    fn drop(&mut self) {
        // SAFETY: allocated by Windows in `new`, and freed only here.
        unsafe { LocalFree(self.0.cast()) };
    }
}

/// The folder that holds the data folders of all programs.
pub fn data_base() -> Result<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        // Some MCP clients pass on only a few variables.
        .or_else(|| Some(std::env::home_dir()?.join(r"AppData\Local")))
        .context("LOCALAPPDATA is not set")
}

/// Creates a folder that nobody else on this machine can open.
pub fn private_dir(dir: &Path) -> Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let private = Private::new("OICI")?;
    let path = wide(dir);
    // SAFETY: the path ends in a zero and the attributes outlive the call.
    if unsafe { CreateDirectoryW(path.as_ptr(), &private.attributes()) } != 0 {
        return Ok(());
    }
    let failed = Error::last_os_error();
    if failed.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) || !dir.is_dir() {
        return Err(failed).with_context(|| format!("cannot create {}", dir.display()));
    }
    let what = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
    // SAFETY: as above.
    if unsafe { SetFileSecurityW(path.as_ptr(), what, private.0) } == 0 {
        return Err(Error::last_os_error())
            .with_context(|| format!("cannot protect {}", dir.display()));
    }
    Ok(())
}

/// Creates or empties a file. It takes the access rules of its private folder.
pub fn private_file(path: &Path) -> std::io::Result<File> {
    File::create(path)
}

/// Holds the name of the pipe. The name is random and this file is private, so
/// that no other user can pose as the service.
fn pipe_file(dir: &Path) -> PathBuf {
    dir.join("mcp.pipe")
}

pub struct Listener {
    next: NamedPipeServer,
    name: String,
    file: PathBuf,
}

impl Listener {
    pub fn bind(dir: &Path) -> Result<Self> {
        let name = format!(r"\\.\pipe\whatsapp-mcp-{}", super::random_hex::<16>()?);
        let next = Self::instance(&name, true).context("cannot open the pipe for MCP clients")?;
        let file = pipe_file(dir);
        std::fs::write(&file, &name)?;
        Ok(Self { next, name, file })
    }

    fn instance(name: &str, first: bool) -> std::io::Result<NamedPipeServer> {
        let private = Private::new("")?;
        let mut attributes = private.attributes();
        // SAFETY: the attributes are valid and outlive the call.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .create_with_security_attributes_raw(name, (&raw mut attributes).cast::<c_void>())
        }
    }

    pub async fn accept(&mut self) -> std::io::Result<NamedPipeServer> {
        self.next.connect().await?;
        let next = Self::instance(&self.name, false)?;
        Ok(std::mem::replace(&mut self.next, next))
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

pub async fn connect(dir: &Path) -> std::io::Result<Stream> {
    let name = std::fs::read_to_string(pipe_file(dir))?;
    if !name.starts_with(r"\\.\pipe\") {
        return Err(ErrorKind::InvalidData.into());
    }
    loop {
        match ClientOptions::new().open(&name) {
            // The service is about to open the next one.
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            other => return other,
        }
    }
}

/// Starts the service without a window. Does nothing when it already runs.
pub fn start_service() -> Result<()> {
    let launcher = std::env::current_exe()?.with_file_name(LAUNCHER);
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // Otherwise a program that reads our output waits for the service too.
        // SAFETY: changes a flag of our own handles; a failure is harmless.
        unsafe { SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0) };
    }
    Command::new(&launcher)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("cannot start {}", launcher.display()))?;
    Ok(())
}

/// Starts the service for an MCP client. Explorer does it for us: what a packaged
/// app starts itself gets its own copy of the data folder, and ends with the app.
pub fn wake_service() -> Result<()> {
    let launcher = std::env::current_exe()?.with_file_name(LAUNCHER);
    if !launcher.is_file() {
        bail!("{} is missing", launcher.display());
    }
    let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    Command::new(PathBuf::from(windows).join("explorer.exe"))
        .arg(&launcher)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("cannot start {}", launcher.display()))?;
    Ok(())
}

fn background_lock(dir: &Path) -> Result<File> {
    Ok(File::create(dir.join("background.lock"))?)
}

fn stop_file(dir: &Path) -> PathBuf {
    dir.join("stop")
}

/// Settings for the service, one `NAME=value` per line, in the file `env`.
fn environment(text: &str) -> Vec<(&str, &str)> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(name, value)| (name.trim(), value.trim().trim_matches('"')))
        .filter(|(name, _)| !name.is_empty())
        .collect()
}

/// Keeps the service running, like systemd does on Linux.
pub fn background(dir: &Path) -> Result<()> {
    private_dir(dir)?;
    let lock = background_lock(dir)?;
    if lock.try_lock().is_err() {
        return Ok(());
    }
    let _ = std::fs::remove_file(stop_file(dir));
    let log = dir.join("service.log");
    loop {
        let settings = std::fs::read_to_string(dir.join("env")).unwrap_or_default();
        let large = std::fs::metadata(&log).is_ok_and(|m| m.len() > MAX_LOG);
        let output = File::options()
            .create(true)
            .write(true)
            .append(!large)
            .truncate(large)
            .open(&log)?;
        let ended = Command::new(std::env::current_exe()?)
            .arg("serve")
            .envs(environment(&settings))
            .stdin(Stdio::null())
            .stdout(output.try_clone()?)
            .stderr(output)
            .status()?;
        // Zero: it was asked to stop.
        if ended.success() {
            return Ok(());
        }
        let retry = Instant::now() + Duration::from_secs(15);
        while Instant::now() < retry {
            if stop_file(dir).exists() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

/// Tells `background` not to start the service again.
pub fn request_stop(dir: &Path) -> Result<()> {
    if dir.is_dir() {
        File::create(stop_file(dir))?;
    }
    Ok(())
}

/// Waits until the service and `background` are both gone.
pub async fn wait_until_stopped(dir: &Path) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for _ in 0..80 {
        if background_lock(dir)?.try_lock().is_ok()
            && File::create(dir.join("lock"))?.try_lock().is_ok()
        {
            let _ = std::fs::remove_file(stop_file(dir));
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    bail!("the service did not stop; end whatsapp-mcp.exe in Task Manager");
}

/// Lets older console windows show the colours of the QR code.
pub fn prepare_terminal() {
    // SAFETY: plain calls on our own output; they fail when it is no console.
    unsafe {
        let output = GetStdHandle(STD_OUTPUT_HANDLE);
        let mut mode = 0;
        if GetConsoleMode(output, &mut mode) != 0 {
            SetConsoleMode(output, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
        }
    }
}

/// Whether ChatGPT or Codex is installed from the Microsoft Store.
pub fn has_chatgpt() -> bool {
    std::env::var_os("LOCALAPPDATA")
        .and_then(|dir| std::fs::read_dir(PathBuf::from(dir).join("Packages")).ok())
        .into_iter()
        .flatten()
        .flatten()
        .any(|package| package.file_name().to_string_lossy().starts_with("OpenAI."))
}

/// Where Claude Desktop may keep its settings. Newer versions are installed as
/// a Windows package, which has its own copy of the usual folder.
pub fn claude_desktop_dirs() -> Vec<PathBuf> {
    let var = |name| std::env::var_os(name).map(PathBuf::from);
    let mut dirs: Vec<PathBuf> = var("APPDATA")
        .map(|d| d.join("Claude"))
        .into_iter()
        .collect();
    let packages = var("LOCALAPPDATA").and_then(|d| std::fs::read_dir(d.join("Packages")).ok());
    for package in packages.into_iter().flatten().flatten() {
        if package.file_name().to_string_lossy().starts_with("Claude_") {
            dirs.push(package.path().join(r"LocalCache\Roaming\Claude"));
        }
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_file_is_read() {
        let text = "\u{feff}# keys\r\nAWS_REGION=auto\r\n\r\n A = \"b=c\" \r\nnothing\r\n";
        assert_eq!(environment(text), [("AWS_REGION", "auto"), ("A", "b=c")]);
    }

    #[test]
    fn the_data_folder_is_for_this_user_only() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("data");
        // Once new, once existing.
        for _ in 0..2 {
            private_dir(&dir).unwrap();
            std::fs::write(dir.join("secret"), "x").unwrap();
            for path in [dir.clone(), dir.join("secret")] {
                let shown = Command::new("icacls").arg(&path).output().unwrap();
                let shown = String::from_utf8_lossy(&shown.stdout).to_string();
                assert_eq!(shown.matches(":(").count(), 2, "{shown}");
                for other in ["Everyone", "Users:", "Administrators"] {
                    assert!(!shown.contains(other), "{shown}");
                }
            }
        }
    }
}
