//! `whatsapp-mcp setup`: from a fresh install to a working AI client.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use toml_edit::{DocumentMut, Item, Table, value};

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
    /// The ChatGPT desktop app and Codex, which share this settings file.
    ChatGpt(PathBuf),
}

impl Client {
    pub fn name(&self) -> &str {
        match self {
            Self::Terminal { name, .. } => name,
            Self::Desktop(_) => "Claude Desktop",
            Self::ChatGpt(_) => "ChatGPT desktop and Codex",
        }
    }

    /// Returns false when it already has a working server called whatsapp.
    pub fn add(&self) -> Result<bool> {
        let us = std::env::current_exe()?;
        let us = us.to_str().context("the program path is not UTF-8")?;
        let (program, scope) = match self {
            Self::Desktop(file) => return add_to_file(file, us, with_server),
            Self::ChatGpt(file) => return add_to_file(file, us, with_toml_server),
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

fn add_to_file(
    file: &Path,
    command: &str,
    edit: fn(&str, &str) -> Result<Option<String>>,
) -> Result<bool> {
    let text = match std::fs::read_to_string(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        other => other?,
    };
    let Some(new) =
        edit(&text, command).with_context(|| format!("{} was left as it is", file.display()))?
    else {
        return Ok(false);
    };
    // The file itself, when the settings are a link to somewhere else.
    let file = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    // Never leaves a half-written file behind.
    let temp = file.with_extension("new");
    if file.exists() {
        // Keeps the permissions: there may be keys in it.
        std::fs::copy(&file, &temp)?;
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&temp, new)?;
    std::fs::rename(&temp, &file)?;
    Ok(true)
}

/// Whether a command was meant to start this program, also when it was typed
/// by hand with quotes, without its folder or with the argument behind it.
/// Something else, such as Docker, is left alone.
fn is_ours(command: &str) -> bool {
    let command = command.replace('"', "").trim().to_lowercase();
    let name = command.rsplit(['/', '\\']).next().unwrap_or_default();
    let name = name.strip_suffix(" mcp").unwrap_or(name).trim();
    name.strip_suffix(".exe").unwrap_or(name) == "whatsapp-mcp"
}

/// What a desktop app has to run. On some managed Windows computers these apps
/// cannot start our program themselves, while it works through cmd.exe.
fn desktop_command(us: &str) -> (String, Vec<&str>) {
    if cfg!(windows) {
        let windows = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        (
            format!(r"{windows}\System32\cmd.exe"),
            vec!["/c", us, "mcp"],
        )
    } else {
        (us.into(), vec!["mcp"])
    }
}

/// Whether an existing server has to be replaced by this command.
fn needs_repair(now: &str, now_args: &[&str], command: &str, args: &[&str]) -> bool {
    let through_cmd = now.to_lowercase().trim_end_matches(".exe").ends_with("cmd")
        && now_args.iter().any(|arg| is_ours(arg));
    (is_ours(now) || through_cmd) && (now != command || now_args != args)
}

/// The settings with our server added or repaired, or `None` when there is one
/// already.
fn with_server(settings: &str, us: &str) -> Result<Option<String>> {
    let (command, args) = desktop_command(us);
    with_json_command(settings, &command, &args)
}

fn with_json_command(settings: &str, command: &str, args: &[&str]) -> Result<Option<String>> {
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
    if let Some(server) = servers.get_mut("whatsapp") {
        let server = server
            .as_object_mut()
            .context("the settings file has an unexpected layout")?;
        let now = server.get("command").and_then(Value::as_str).unwrap_or("");
        let now_args: Vec<&str> = server
            .get("args")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if !needs_repair(now, &now_args, command, args) {
            return Ok(None);
        }
        server.insert("command".into(), json!(command));
        server.insert("args".into(), json!(args));
    } else {
        servers.insert("whatsapp".into(), json!({"command": command, "args": args}));
    }
    Ok(Some(serde_json::to_string_pretty(&all)? + "\n"))
}

/// The same for the TOML settings of ChatGPT and Codex. Comments are kept.
fn with_toml_server(settings: &str, us: &str) -> Result<Option<String>> {
    let (command, args) = desktop_command(us);
    with_toml_command(settings, &command, &args)
}

fn with_toml_command(settings: &str, command: &str, args: &[&str]) -> Result<Option<String>> {
    let mut all: DocumentMut = settings
        .trim_start_matches('\u{feff}')
        .parse()
        .context("the settings file is not valid TOML")?;
    let mut servers = Table::new();
    servers.set_implicit(true);
    let servers = all
        .entry("mcp_servers")
        .or_insert(Item::Table(servers))
        .as_table_like_mut()
        .context("the settings file has an unexpected layout")?;
    let new_args = value(toml_edit::Array::from_iter(args.iter().copied()));
    if let Some(server) = servers.get_mut("whatsapp") {
        let server = server
            .as_table_like_mut()
            .context("the settings file has an unexpected layout")?;
        let now = server.get("command").and_then(Item::as_str).unwrap_or("");
        let now_args: Vec<&str> = server
            .get("args")
            .and_then(Item::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        if !needs_repair(now, &now_args, command, args) {
            return Ok(None);
        }
        server.insert("command", value(command));
        server.insert("args", new_args);
    } else {
        let mut server = Table::new();
        server["command"] = value(command);
        server["args"] = new_args;
        servers.insert("whatsapp", Item::Table(server));
    }
    Ok(Some(all.to_string()))
}

/// Where ChatGPT and Codex keep their settings.
fn codex_dir() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(std::env::home_dir()?.join(".codex")))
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
    if let Some(dir) =
        codex_dir().filter(|dir| dir.is_dir() || os::has_chatgpt() || find("codex").is_some())
    {
        found.push(Client::ChatGpt(dir.join("config.toml")));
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
        let after = with_json_command(before, r"C:\a b\whatsapp-mcp.exe", &["mcp"])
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
        assert!(
            with_json_command(&after, r"C:\a b\whatsapp-mcp.exe", &["mcp"])
                .unwrap()
                .is_none()
        );
        assert!(with_json_command("", "y", &["mcp"]).unwrap().is_some());
        for broken in ["{", "[]", "{\"mcpServers\": 1}"] {
            assert!(
                with_json_command(broken, "y", &["mcp"]).is_err(),
                "{broken}"
            );
        }
    }

    #[test]
    fn a_broken_settings_file_is_not_touched() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("claude_desktop_config.json");
        assert!(add_to_file(&file, "x", with_server).unwrap());
        assert!(!add_to_file(&file, "x", with_server).unwrap());
        std::fs::write(&file, "{oops").unwrap();
        assert!(add_to_file(&file, "x", with_server).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{oops");
    }

    #[test]
    fn chatgpt_gets_the_server_once_and_the_rest_is_kept() {
        let before = "# mine\nmodel = \"x\" # fast\n\n[mcp_servers.other]\ncommand = \"y\"\n";
        let after = with_toml_command(before, r"C:\a b\whatsapp-mcp.exe", &["mcp"])
            .unwrap()
            .unwrap();
        assert!(after.starts_with(before), "{after}");
        let v: DocumentMut = after.parse().unwrap();
        let server = &v["mcp_servers"]["whatsapp"];
        assert_eq!(server["command"].as_str(), Some(r"C:\a b\whatsapp-mcp.exe"));
        assert_eq!(server["args"][0].as_str(), Some("mcp"));
        assert!(
            with_toml_command(&after, r"C:\a b\whatsapp-mcp.exe", &["mcp"])
                .unwrap()
                .is_none()
        );
        let new = with_toml_command("", "y", &["mcp"]).unwrap().unwrap();
        assert!(new.starts_with("[mcp_servers.whatsapp]"), "{new}");
        for broken in ["[", "mcp_servers = 1"] {
            assert!(
                with_toml_command(broken, "y", &["mcp"]).is_err(),
                "{broken}"
            );
        }
        // Also when the servers are written on one line.
        let inline = with_toml_command("mcp_servers = { a = { command = \"b\" } }", "y", &["mcp"])
            .unwrap()
            .unwrap();
        let v: DocumentMut = inline.parse().unwrap();
        assert_eq!(v["mcp_servers"]["whatsapp"]["command"].as_str(), Some("y"));
    }

    #[test]
    fn a_wrong_command_is_repaired_and_another_program_is_kept() {
        let us = r"C:\new\whatsapp-mcp.exe";
        for wrong in [
            "whatsapp-mcp",
            "whatsapp-mcp mcp",
            r#""C:\old\whatsapp-mcp.exe" mcp"#,
        ] {
            let json = json!({"mcpServers": {"whatsapp": {"command": wrong, "env": {"A": "b"}}}});
            let after = with_json_command(&json.to_string(), us, &["mcp"])
                .unwrap()
                .unwrap();
            let v: Value = serde_json::from_str(&after).unwrap();
            let expected = json!({"command": us, "args": ["mcp"], "env": {"A": "b"}});
            assert_eq!(v["mcpServers"]["whatsapp"], expected);
            assert!(with_json_command(&after, us, &["mcp"]).unwrap().is_none());

            let toml = format!("[mcp_servers.whatsapp]\ncommand = '{wrong}'\nenabled = true\n");
            let after = with_toml_command(&toml, us, &["mcp"]).unwrap().unwrap();
            let v: DocumentMut = after.parse().unwrap();
            let server = &v["mcp_servers"]["whatsapp"];
            assert_eq!(server["command"].as_str(), Some(us));
            assert_eq!(server["args"][0].as_str(), Some("mcp"));
            assert_eq!(server["enabled"].as_bool(), Some(true));
            assert!(with_toml_command(&after, us, &["mcp"]).unwrap().is_none());
        }
        for other in ["docker", "/opt/whatsapp-mcp/bridge", "uv"] {
            let json = json!({"mcpServers": {"whatsapp": {"command": other}}}).to_string();
            assert!(
                with_json_command(&json, us, &["mcp"]).unwrap().is_none(),
                "{other}"
            );
            let toml = format!("[mcp_servers.whatsapp]\ncommand = \"{other}\"\n");
            assert!(
                with_toml_command(&toml, us, &["mcp"]).unwrap().is_none(),
                "{other}"
            );
        }
    }

    #[test]
    fn windows_apps_start_us_through_cmd() {
        let us = r"C:\Users\A B\whatsapp-mcp.exe";
        let cmd = r"C:\Windows\System32\cmd.exe";
        let args = ["/c", us, "mcp"];
        let direct = with_toml_command("", us, &["mcp"]).unwrap().unwrap();
        let old = r"C:\old\whatsapp-mcp.exe";
        let moved = with_toml_command("", cmd, &["/c", old, "mcp"])
            .unwrap()
            .unwrap();
        for before in ["", &direct, &moved] {
            let after = with_toml_command(before, cmd, &args).unwrap().unwrap();
            let v: DocumentMut = after.parse().unwrap();
            let server = &v["mcp_servers"]["whatsapp"];
            assert_eq!(server["command"].as_str(), Some(cmd));
            assert_eq!(server["args"][1].as_str(), Some(us));
            assert!(with_toml_command(&after, cmd, &args).unwrap().is_none());
        }
        let direct = with_json_command("", us, &["mcp"]).unwrap().unwrap();
        for before in ["", &direct] {
            let after = with_json_command(before, cmd, &args).unwrap().unwrap();
            let v: Value = serde_json::from_str(&after).unwrap();
            let expected = json!({"command": cmd, "args": args});
            assert_eq!(v["mcpServers"]["whatsapp"], expected);
            assert!(with_json_command(&after, cmd, &args).unwrap().is_none());
        }
        let other = "[mcp_servers.whatsapp]\ncommand = \"cmd\"\nargs = [\"/c\", \"npx\"]\n";
        assert!(with_toml_command(other, cmd, &args).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_private_settings_file_stays_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("new").join("config.toml");
        assert!(add_to_file(&file, "x", with_toml_server).unwrap());
        std::fs::write(&file, "").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(add_to_file(&file, "x", with_toml_server).unwrap());
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
