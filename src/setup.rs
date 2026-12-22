//! `whatsapp-mcp setup`: from a fresh install to a working AI client.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::os;

/// A program to add the WhatsApp server to.
pub enum Client {
    /// Has its own `mcp add` command.
    Terminal {
        name: &'static str,
        program: PathBuf,
        scope: &'static [&'static str],
    },
    /// Claude Desktop, which reads a settings file.
    Desktop(PathBuf),
}

impl Client {
    pub fn name(&self) -> &str {
        match self {
            Self::Terminal { name, .. } => name,
            Self::Desktop(_) => "Claude Desktop",
        }
    }

    /// Returns false when it already has a server called whatsapp.
    pub fn add(&self) -> Result<bool> {
        let us = std::env::current_exe()?;
        let us = us.to_str().context("the program path is not UTF-8")?;
        let (program, scope) = match self {
            Self::Desktop(file) => return add_to_file(file, us),
            Self::Terminal { program, scope, .. } => (program, scope),
        };
        let known = Command::new(program)
            .args(["mcp", "get", "whatsapp"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if known.success() {
            return Ok(false);
        }
        let added = Command::new(program)
            .args(["mcp", "add"])
            .args(*scope)
            .args(["whatsapp", "--", us, "mcp"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .output()?;
        if !added.status.success() {
            bail!("{}", String::from_utf8_lossy(&added.stderr).trim());
        }
        Ok(true)
    }
}

fn add_to_file(file: &Path, command: &str) -> Result<bool> {
    let text = match std::fs::read_to_string(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        other => other?,
    };
    let Some(new) = with_server(&text, command)
        .with_context(|| format!("{} was left as it is", file.display()))?
    else {
        return Ok(false);
    };
    // Never leaves a half-written file behind.
    let temp = file.with_extension("json.new");
    std::fs::write(&temp, new)?;
    std::fs::rename(&temp, file)?;
    Ok(true)
}

/// The settings with our server added, or `None` when there is one already.
fn with_server(settings: &str, command: &str) -> Result<Option<String>> {
    let settings = settings.trim_start_matches('\u{feff}').trim();
    let mut all: Value = match settings {
        "" => json!({}),
        text => serde_json::from_str(text).context("the settings file is not valid JSON")?,
    };
    let servers = all
        .as_object_mut()
        .context("the settings file has an unexpected layout")?
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("the settings file has an unexpected layout")?;
    if servers.contains_key("whatsapp") {
        return Ok(None);
    }
    servers.insert(
        "whatsapp".into(),
        json!({"command": command, "args": ["mcp"]}),
    );
    Ok(Some(serde_json::to_string_pretty(&all)? + "\n"))
}

fn find(program: &str) -> Option<PathBuf> {
    let endings: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd"]
    } else {
        &[""]
    };
    // Claude Code installs itself here, which is not always on the path.
    let own = std::env::home_dir().map(|home| home.join(".local").join("bin"));
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(own)
        .flat_map(|dir| {
            endings
                .iter()
                .map(move |e| dir.join(format!("{program}{e}")))
        })
        .find(|file| file.is_file())
}

/// The AI clients on this computer.
pub fn clients() -> Vec<Client> {
    let mut found = Vec::new();
    let desktop = os::claude_desktop_dirs()
        .into_iter()
        .filter(|dir| dir.is_dir())
        .map(|dir| Client::Desktop(dir.join("claude_desktop_config.json")));
    if let Some(program) = find("claude") {
        found.push(Client::Terminal {
            name: "Claude Code",
            program,
            scope: &["--scope", "user"],
        });
    }
    found.extend(desktop);
    if let Some(program) = find("codex") {
        found.push(Client::Terminal {
            name: "Codex",
            program,
            scope: &[],
        });
    }
    found
}

/// Asks for a line of text; empty when nobody can answer.
pub fn ask(question: &str) -> Result<String> {
    if !std::io::stdin().is_terminal() {
        return Ok(String::new());
    }
    print!("{question} ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

/// Yes is the default, but only when somebody is there to say no.
pub fn agreed(question: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        return Ok(false);
    }
    let answer = ask(&format!("{question} [Y/n]"))?.to_lowercase();
    Ok(answer.is_empty() || answer.starts_with('y') || answer.starts_with('j'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_is_added_once_and_the_rest_is_kept() {
        let before =
            "\u{feff}{\"theme\": \"dark\", \"mcpServers\": {\"other\": {\"command\": \"x\"}}}";
        let after = with_server(before, r"C:\a b\whatsapp-mcp.exe")
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&after).unwrap();
        assert_eq!(v["theme"], "dark");
        assert_eq!(v["mcpServers"]["other"]["command"], "x");
        assert_eq!(
            v["mcpServers"]["whatsapp"]["command"],
            r"C:\a b\whatsapp-mcp.exe"
        );
        assert_eq!(v["mcpServers"]["whatsapp"]["args"], json!(["mcp"]));
        assert!(with_server(&after, "y").unwrap().is_none());
        assert!(with_server("", "y").unwrap().is_some());
        for broken in ["{", "[]", "{\"mcpServers\": 1}"] {
            assert!(with_server(broken, "y").is_err(), "{broken}");
        }
    }

    #[test]
    fn a_broken_settings_file_is_not_touched() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("claude_desktop_config.json");
        assert!(add_to_file(&file, "x").unwrap());
        assert!(!add_to_file(&file, "x").unwrap());
        std::fs::write(&file, "{oops").unwrap();
        assert!(add_to_file(&file, "x").is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{oops");
    }
}
