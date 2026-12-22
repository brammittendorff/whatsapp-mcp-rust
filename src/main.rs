//! WhatsApp MCP server: a background service that owns the connection, and a
//! thin stdio command that MCP clients start.

mod http;
mod ingest;
mod mcp;
mod media;
mod qr;
mod settings;
mod store;
mod wa;

use std::fs::{DirBuilder, File, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use log::{info, warn};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

const HELP: &str = "\
whatsapp-mcp: WhatsApp for MCP clients, stored locally

Usage:
  whatsapp-mcp serve    Run the background service (normally via systemd)
  whatsapp-mcp pair     Link your phone by scanning a QR code
  whatsapp-mcp status   Show the connection state
  whatsapp-mcp config   Show or change what is stored (see below)
  whatsapp-mcp mcp      Speak MCP on stdin/stdout; for use by MCP clients

Settings:
  config keep 2 weeks          Forget messages after this period: days, weeks,
                               months, years or forever (default 1 month)
  config media all|off         Store every image and video, or none (default off)
  config media add NAME...     Store them only for these groups or people
  config media remove NAME...
  config media to FOLDER       Save them in this folder, with a subfolder per
                               person or group; or s3://bucket/prefix, or default

Environment:
  WHATSAPP_MCP_DIR          Data folder (default ~/.local/share/whatsapp-mcp)
  WHATSAPP_MCP_DEVICE_NAME  Name shown under Linked devices (default WhatsApp MCP)
  WHATSAPP_MCP_HTTP         Address for the HTTP API, such as 127.0.0.1:8787
                            (default off)
  AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_REGION, AWS_ENDPOINT_URL
                            Access to S3, when media is saved there
  RUST_LOG                  Log level (default info)
";

#[tokio::main]
async fn main() -> Result<()> {
    let command = std::env::args().nth(1).unwrap_or_default();
    match command.as_str() {
        "serve" => serve().await,
        "pair" => pair().await,
        "status" => status().await,
        "config" => config(std::env::args().skip(2).collect()).await,
        "mcp" => proxy().await,
        "--version" | "-V" => {
            println!("whatsapp-mcp {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "" | "help" | "--help" | "-h" => {
            print!("{HELP}");
            Ok(())
        }
        other => bail!("unknown command {other:?}; see whatsapp-mcp --help"),
    }
}

fn data_dir() -> Result<PathBuf> {
    let var = |name| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(dir) = var("WHATSAPP_MCP_DIR") {
        return Ok(dir);
    }
    let base = var("XDG_DATA_HOME")
        .or_else(|| Some(var("HOME")?.join(".local/share")))
        .context("HOME is not set")?;
    Ok(base.join("whatsapp-mcp"))
}

fn socket(dir: &Path) -> PathBuf {
    dir.join("mcp.sock")
}

async fn serve() -> Result<()> {
    // The protocol library logs a lot at info; keep our own messages visible.
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,whatsapp_mcp=info"),
    )
    .format_timestamp(None)
    .init();

    let dir = data_dir()?;
    DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    // Session keys and messages: nobody else on this machine gets in.
    std::fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
    let lock = File::create(dir.join("lock"))?;
    if lock.try_lock().is_err() {
        bail!(
            "another whatsapp-mcp service already uses {}",
            dir.display()
        );
    }

    let store = Arc::new(store::Store::open(&dir.join("messages.db"))?);
    let device = std::env::var("WHATSAPP_MCP_DEVICE_NAME")
        .ok()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "WhatsApp MCP".into());
    let app = wa::WhatsApp::new(store, &dir, device);

    // The lock is ours, so a socket that is still there is a leftover.
    let path = socket(&dir);
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let listener = UnixListener::bind(&path)
        .with_context(|| format!("cannot listen on {}", path.display()))?;
    std::fs::set_permissions(&path, Permissions::from_mode(0o600))?;
    info!("whatsapp-mcp {} ready", env!("CARGO_PKG_VERSION"));

    let clients = app.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let app = clients.clone();
                    tokio::spawn(async move {
                        let (input, output) = stream.into_split();
                        if let Err(e) = mcp::serve(app, input, output).await {
                            warn!("MCP client connection ended: {e:#}");
                        }
                    });
                }
                Err(e) => {
                    warn!("Could not accept an MCP client: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    });

    if let Some(address) = std::env::var("WHATSAPP_MCP_HTTP")
        .ok()
        .filter(|a| !a.is_empty())
    {
        http::start(app.clone(), &address, &dir).await?;
    }
    tokio::spawn(app.clone().keep_clean());
    tokio::spawn(app.clone().fetch_media());

    let result = app.run().await;
    let _ = std::fs::remove_file(&path);
    result
}

async fn connect() -> Result<UnixStream> {
    let path = socket(&data_dir()?);
    let mut last = None;
    // An MCP client may start at login, just before the service is ready.
    for _ in 0..20 {
        match UnixStream::connect(&path).await {
            Ok(stream) => return Ok(stream),
            Err(e) => last = Some(e),
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(last.unwrap()).with_context(|| {
        format!(
            "the whatsapp-mcp service is not running (no answer on {}).\n\
             Start it with: systemctl --user enable --now whatsapp-mcp",
            path.display()
        )
    })
}

async fn proxy() -> Result<()> {
    let (mut from_service, mut to_service) = connect().await?.into_split();
    let requests = tokio::spawn(async move {
        tokio::io::copy(&mut tokio::io::stdin(), &mut to_service).await?;
        // Half-close, so that answers still under way are delivered.
        to_service.shutdown().await
    });
    tokio::io::copy(&mut from_service, &mut tokio::io::stdout()).await?;
    requests.abort();
    // A blocked read on stdin would otherwise keep the process alive.
    std::process::exit(0);
}

struct Control(BufReader<UnixStream>);

impl Control {
    async fn ask(&mut self, method: &str) -> Result<Value> {
        self.send(method, Value::Null).await
    }

    async fn send(&mut self, method: &str, params: Value) -> Result<Value> {
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        self.0.write_all(format!("{request}\n").as_bytes()).await?;
        let mut line = String::new();
        if self.0.read_line(&mut line).await? == 0 {
            bail!("the service closed the connection");
        }
        let reply: Value = serde_json::from_str(&line)?;
        if let Some(error) = reply.get("error") {
            bail!("{}", error["message"].as_str().unwrap_or("unknown error"));
        }
        Ok(reply["result"].clone())
    }
}

async fn status() -> Result<()> {
    let s = Control(BufReader::new(connect().await?))
        .ask("whatsapp/status")
        .await?;
    println!("State:    {}", s["state"].as_str().unwrap_or("unknown"));
    if let Some(account) = s["account"].as_str() {
        println!("Account:  {account}");
    }
    println!(
        "Archive:  {} messages in {} chats",
        s["stored_messages"], s["stored_chats"]
    );
    if let Some(percent) = s["history_sync_percent"].as_u64() {
        println!("History:  {percent}% received");
    }
    println!("Version:  {}", s["version"].as_str().unwrap_or("unknown"));
    Ok(())
}

async fn pair() -> Result<()> {
    let mut control = Control(BufReader::new(connect().await?));
    let mut shown = String::new();
    let mut asked = false;
    loop {
        let s = control.ask("whatsapp/status").await?;
        match s["state"].as_str().unwrap_or_default() {
            "connected" => {
                println!(
                    "Linked to {}. Your message history is now syncing; follow it with: whatsapp-mcp status",
                    s["account"].as_str().unwrap_or("your phone")
                );
                return Ok(());
            }
            "outdated" => bail!("WhatsApp rejected this version as outdated; update the package"),
            "unpaired" if asked && !shown.is_empty() => {
                bail!("the QR codes expired; run whatsapp-mcp pair again")
            }
            "unpaired" => {
                control.ask("whatsapp/pair").await?;
                asked = true;
            }
            _ => {}
        }
        if let Some(code) = s["qr"].as_str().filter(|c| *c != shown) {
            println!("\nOn your phone: WhatsApp > Settings > Linked devices > Link a device\n");
            println!("{}", qr::terminal(code)?);
            shown = code.to_string();
            asked = true;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn config(words: Vec<String>) -> Result<()> {
    let mut control = Control(BufReader::new(connect().await?));
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let change = match words[..] {
        [] => json!({}),
        ["keep", ref period @ ..] if !period.is_empty() => json!({"keep": period.join(" ")}),
        ["media", mode @ ("all" | "off")] => json!({"media": mode}),
        ["media", "to", place] => {
            let place = if place == "default" || place.starts_with("s3://") {
                place.to_string()
            } else {
                std::path::absolute(place)?.display().to_string()
            };
            json!({"media_to": place})
        }
        ["media", action @ ("add" | "remove"), ref names @ ..] if !names.is_empty() => {
            let now = control.ask("whatsapp/settings").await?;
            let mut chats = Vec::new();
            let mut left: Vec<&str> = names.to_vec();
            for chat in now["media_chats"].as_array().into_iter().flatten() {
                let (address, name) = (
                    chat["address"].as_str().unwrap_or_default(),
                    chat["name"].as_str().unwrap_or_default(),
                );
                let given = |n: &&str| n.eq_ignore_ascii_case(name) || *n == address;
                if action == "add" || !names.iter().any(given) {
                    chats.push(address);
                }
                left.retain(|n| !given(n));
            }
            if action == "add" {
                chats.extend(names);
            } else if !left.is_empty() {
                bail!("not in the list: {}", left.join(", "));
            }
            let mode = if chats.is_empty() { "off" } else { "selected" };
            json!({"media": mode, "media_chats": chats})
        }
        _ => bail!("see whatsapp-mcp --help for the settings"),
    };
    let s = control.send("whatsapp/settings", change).await?;
    println!("Keep messages:      {}", s["keep"].as_str().unwrap_or("?"));
    println!("Store images/video: {}", s["media"].as_str().unwrap_or("?"));
    println!(
        "Save media to:      {}",
        s["media_to"].as_str().unwrap_or("?")
    );
    for chat in s["media_chats"].as_array().into_iter().flatten() {
        println!(
            "  {} <{}>",
            chat["name"].as_str().unwrap_or("?"),
            chat["address"].as_str().unwrap_or("?")
        );
    }
    Ok(())
}
