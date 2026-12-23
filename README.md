# whatsapp-mcp-rust

WhatsApp for Claude and other [MCP](https://modelcontextprotocol.io) clients. One Rust program, with your messages stored on your own machine.

- **One background service** holds the WhatsApp connection and saves every message in a local SQLite database.
- **Small, fast tools.** Claude gets short lines of text instead of JSON, and can use chat names directly.
- **Forgets by default.** Messages are deleted after a month, or after any period you choose.
- **No open port by default.** MCP clients use a local connection that only your user can open. An HTTP API with OpenAPI docs is optional.
- **Follows WhatsApp's version.** The current WhatsApp Web version is looked up when connecting.

**In short:** [install it](#install), run `whatsapp-mcp setup` to [link your phone and connect Claude, ChatGPT or Codex](#set-it-up-for-yourself), and ask away:

> - Which WhatsApp messages still need an answer from me?
> - What did we agree on in the Book club group this week?
> - Tell Ann I'm running ten minutes late.

More: [what is stored](#what-is-stored) · [photos and videos](#photos-and-videos) · [HTTP API](#http-api) · [updating](#updating) · [when something does not work](#when-something-does-not-work) · [removing it](#removing-it) · [privacy and risks](#privacy-and-risks)

## Install

### Windows

For Windows 10 and 11:

1. Download [**whatsapp-mcp-setup.exe**](https://github.com/brammittendorff/whatsapp-mcp-rust/releases/latest/download/whatsapp-mcp-setup.exe) and run it. You do not need administrator rights.
2. A window opens. It adds WhatsApp to Claude Code, Claude Desktop, the ChatGPT desktop app and Codex, if you have them.
3. Scan the QR code with WhatsApp > Settings > Linked devices > Link a device.
4. Close your AI clients completely and start them again.

Windows may warn about an unknown publisher, because the installer is not signed. Choose **More info > Run anyway**. To check your download first, compare `Get-FileHash whatsapp-mcp-setup.exe` with `SHA256SUMS` on the [release page](https://github.com/brammittendorff/whatsapp-mcp-rust/releases/latest).

The service starts by itself when you sign in. To see the QR code or add a client later, open **Set up WhatsApp MCP** in the Start menu.

### Debian and Ubuntu

Debian 12 or newer and Ubuntu 22.04 or newer, on amd64 and arm64:

```sh
sudo curl -fsSL https://brammittendorff.github.io/whatsapp-mcp-rust/whatsapp-mcp-rust.gpg \
  -o /usr/share/keyrings/whatsapp-mcp-rust.gpg
echo "deb [arch=$(dpkg --print-architecture) signed-by=/usr/share/keyrings/whatsapp-mcp-rust.gpg] https://brammittendorff.github.io/whatsapp-mcp-rust/deb stable main" \
  | sudo tee /etc/apt/sources.list.d/whatsapp-mcp-rust.list
sudo apt update
sudo apt install whatsapp-mcp-rust
```

#### Set it up for yourself

`apt` installs the program for the whole computer. The rest is personal, so **everyone who uses it does this once**, as their normal user and without `sudo`:

```sh
whatsapp-mcp setup
```

It starts the service, offers to add WhatsApp to Claude Code, Claude Desktop, the ChatGPT desktop app and Codex, and shows the QR code to scan with your phone. You can run it again at any time. Or open **Set up WhatsApp MCP** from your applications, which connects all of them without asking.

The service runs while you are logged in. To keep it running when you are not: `loginctl enable-linger`.

<details>
<summary>The same steps by hand, or for another client</summary>

```sh
systemctl --user enable --now whatsapp-mcp
whatsapp-mcp config keep 3 months   # optional: default is 1 month, only useful before linking
whatsapp-mcp pair
claude mcp add --scope user whatsapp -- whatsapp-mcp mcp   # Claude Code
codex mcp add whatsapp -- whatsapp-mcp mcp                 # Codex
```

For other clients, add a stdio server with the command `whatsapp-mcp` and the argument `mcp`. Then restart the client.

</details>

#### ChatGPT

The ChatGPT **desktop app** shares its MCP settings with Codex, in `~/.codex/config.toml`, and `whatsapp-mcp setup` adds WhatsApp there. If setup does not find ChatGPT, open the app once and run it again. Or add it in the app, under **Settings > MCP servers > Add server**: choose STDIO and fill in the command and each argument separately. Then restart the app.

| | Command | Arguments |
|---|---|---|
| Linux | `/usr/bin/whatsapp-mcp` | `mcp` |
| Windows | `C:\Windows\System32\cmd.exe` | `/c`, `C:\Users\YOU\AppData\Local\Programs\whatsapp-mcp\whatsapp-mcp.exe`, `mcp` |

The ChatGPT website does not read these settings, because the server only runs on your own computer.

### Docker

```sh
docker run -d --name whatsapp-mcp --restart unless-stopped \
  -e TZ=Europe/Amsterdam -v whatsapp-mcp:/data ghcr.io/brammittendorff/whatsapp-mcp-rust
docker exec -it whatsapp-mcp whatsapp-mcp pair
claude mcp add --scope user whatsapp -- docker exec -i whatsapp-mcp whatsapp-mcp mcp
```

Every other `whatsapp-mcp` command works the same way, after `docker exec whatsapp-mcp`. Everything is kept in the `whatsapp-mcp` volume, so you can remove the container and run it again without scanning.

**On Windows,** the [installer](#windows) is easier. If you prefer Docker, use the same commands with Docker Desktop in PowerShell, with the first one on a single line without the `\`. Let Docker Desktop start when you sign in.

**With S3,** put the keys in a file `s3.env`, without quotes around the values:

```
AWS_ACCESS_KEY_ID=...
AWS_SECRET_ACCESS_KEY=...
AWS_REGION=eu-central-1
```

Add `--env-file s3.env` to `docker run`, then choose the bucket, which must already exist:

```sh
docker exec whatsapp-mcp whatsapp-mcp config media to s3://my-bucket/whatsapp
docker exec whatsapp-mcp whatsapp-mcp config media all
```

After changing `s3.env`, remove the container and run it again; a restart does not read the file. More about S3 under [photos and videos](#photos-and-videos).

### With Cargo

Needs Rust 1.95 or newer and a C compiler:

```sh
cargo install --locked --git https://github.com/brammittendorff/whatsapp-mcp-rust
```

To run it as a service:

```sh
mkdir -p ~/.config/systemd/user
curl -fsSL https://raw.githubusercontent.com/brammittendorff/whatsapp-mcp-rust/main/packaging/systemd/whatsapp-mcp.service \
  | sed 's|/usr/bin/|%h/.cargo/bin/|; /^Also=/d' > ~/.config/systemd/user/whatsapp-mcp.service
systemctl --user daemon-reload
systemctl --user enable --now whatsapp-mcp
```

Then link your phone and add it to your AI client as above. Cargo does not update by itself: run the install command again and restart the service.

## Tools

| Tool | What it does |
|---|---|
| `link` | Shows whether WhatsApp is linked, or a QR code to link it |
| `chats` | Lists chats, finds them by name, or shows only those waiting for your answer |
| `read` | Reads a chat, or searches all chats by text and date |
| `send` | Sends a text, optionally as a reply |
| `react` | Reacts with an emoji |
| `media` | Downloads a photo, video, voice note or document |

`read` returns this:

```
Book club 📚
Tue 2026-12-22
#811 16:38 Ann: @Me which time works for you?
#812 17:05 Me ↩#811 [😂 Bob]: Seven is fine!
```

`send` only accepts a phone number, an address, or the exact name of a contact or group. It never guesses who you meant.

## What is stored

| | Default | Change it with |
|---|---|---|
| How long messages are kept | 1 month | `whatsapp-mcp config keep 2 weeks` |
| Photos and videos saved automatically | off | `whatsapp-mcp config media all` |
| Where they are saved | the data folder | `whatsapp-mcp config media to ~/WhatsApp` |

`whatsapp-mcp config` shows your current settings. Changes apply immediately.

**How long:** use days, weeks, months, years or `forever`.

- A shorter period deletes older messages and their files **immediately**.
- A longer period does not bring them back. WhatsApp only sends history when you link, so to keep more than a month of history, set this **before** `whatsapp-mcp pair`.
- Names of chats and contacts are kept, so that you can still send to them.

Messages are in a SQLite database in the data folder: `~/.local/share/whatsapp-mcp`, or on Windows `%LOCALAPPDATA%\whatsapp-mcp`.

## Photos and videos

By default nothing is saved until you ask for a file. To save photos and videos as they arrive:

```sh
whatsapp-mcp config media all                 # from everyone
whatsapp-mcp config media add "Family" "Ann"  # or only from these groups and people
whatsapp-mcp config media remove "Ann"
whatsapp-mcp config media off
```

- This applies to messages that arrive after you turn it on, up to 100 MB per file.
- Choosing a person covers your direct chat with them, not what they post in groups.
- Voice notes and documents are only downloaded when you ask for them.

### Choose the folder

```sh
whatsapp-mcp config media to ~/WhatsApp
```

Every person and group gets a subfolder, with the date, time and message number in the file name:

```
WhatsApp/
  Family-120363000000000001/2026-12-22_1855_8512.jpg
  Ann-31600000001/2026-12-22_1902_8513.mp4
```

> [!IMPORTANT]
> **Files are deleted together with their message**, so after a month by default, in your own folder and in S3 too. To keep them, use `whatsapp-mcp config keep forever` or copy them somewhere else.

Files saved before you change the folder stay where they are. `whatsapp-mcp config media to default` goes back to the data folder.

### Or use S3

You can use an S3 bucket instead of a folder, on AWS or a compatible service such as MinIO or Cloudflare R2. Put the access keys in `~/.config/whatsapp-mcp/env` (on Windows: the same lines in `%LOCALAPPDATA%\whatsapp-mcp\env`, then `whatsapp-mcp stop` and `whatsapp-mcp start`):

```sh
mkdir -p ~/.config/whatsapp-mcp && touch ~/.config/whatsapp-mcp/env && chmod 600 ~/.config/whatsapp-mcp/env
cat >> ~/.config/whatsapp-mcp/env <<'EOF'
AWS_ACCESS_KEY_ID=...
AWS_SECRET_ACCESS_KEY=...
AWS_REGION=eu-central-1
# Only for services other than AWS:
# AWS_ENDPOINT_URL=https://...
EOF
systemctl --user restart whatsapp-mcp
whatsapp-mcp config media to s3://my-bucket/whatsapp
```

- The destination is tested before it is saved, so a typo or missing permission shows up immediately.
- The bucket gets the same subfolders as a normal folder.
- If the disk is full or the bucket cannot be reached, automatic storage keeps trying.

## HTTP API

Off by default. To turn it on:

```sh
mkdir -p ~/.config/whatsapp-mcp
echo WHATSAPP_MCP_HTTP=127.0.0.1:8787 >> ~/.config/whatsapp-mcp/env
systemctl --user restart whatsapp-mcp
```

Interactive documentation is on <http://127.0.0.1:8787/docs> and the OpenAPI description on `/openapi.json`. Every other request needs the token from `~/.local/share/whatsapp-mcp/api-token`:

```sh
TOKEN=$(cat ~/.local/share/whatsapp-mcp/api-token)
curl -H "Authorization: Bearer $TOKEN" http://127.0.0.1:8787/link.png -o qr.png     # QR code to scan
curl -H "Authorization: Bearer $TOKEN" "http://127.0.0.1:8787/feed?after=0&wait=30"        # all messages
```

| Request | |
|---|---|
| `POST /link`, `GET /link.png` | QR code to link a phone, as JSON or image |
| `GET /feed` | Every new or changed message, for workers |
| `GET /chats`, `GET /messages` | Browse and search |
| `POST /messages` | Send a text |
| `PUT /messages/{n}/reaction` | React |
| `GET /messages/{n}/media` | Get an attachment |
| `GET /settings`, `PATCH /settings` | Read or change what is stored |
| `GET /status` | Connection state |

**Writing a worker:** call `/feed?after=<next>&wait=60` in a loop. Handle the messages, then save `next` for the following call. A message comes back when it is edited, deleted or reacted to, so store it by its number `n`.

The API has no encryption of its own. Keep it on `127.0.0.1`, or put a reverse proxy with HTTPS in front.

In Docker, add `-e WHATSAPP_MCP_HTTP=0.0.0.0:8787 -p 127.0.0.1:8787:8787` and read the token with `docker exec whatsapp-mcp cat /data/api-token`.

## Updating

```sh
sudo apt update && sudo apt install --only-upgrade whatsapp-mcp-rust
```

The service restarts by itself. Your link, messages and settings stay, so there is no need to scan again. Clients that were open lose the connection: use `/mcp` in Claude Code to reconnect, or restart the client.

On Windows: download and run the [installer](#windows) again.

With Docker: pull the image, remove the container and run it again as above. Everything is in the `whatsapp-mcp` volume.

## When something does not work

Start with `whatsapp-mcp status`.

| What you see | What to do |
|---|---|
| "the whatsapp-mcp service is not running" | Linux: `systemctl --user enable --now whatsapp-mcp`, without `sudo`. Windows: `whatsapp-mcp start` |
| ChatGPT or Claude cannot reach the command | Run `whatsapp-mcp setup` (Windows: **Set up WhatsApp MCP** in the Start menu), which also repairs a command added by hand, then restart the app |
| It does not start on a computer managed by your company, for example with Intune | The programs are not signed, so company policy may block them. Ask your IT department to allow them, and to install in *user* context, not as SYSTEM |
| WhatsApp is no longer linked, or state `unpaired` | Ask Claude to "link my WhatsApp", or run `whatsapp-mcp pair`, and scan the code |
| State `outdated` | WhatsApp no longer accepts this version: [update](#updating) |
| The QR code does not scan | Make the terminal larger, so that the lines do not wrap |
| Claude or Codex has no `whatsapp` server | Run `whatsapp-mcp setup`, then close the client completely and start it again |
| "is not one exact chat" when sending | Several names match. Use the full name or the phone number |
| "WhatsApp has not confirmed message" | Check your phone before sending it again |
| An old photo cannot be downloaded | WhatsApp has removed it from its servers |

The log is in `journalctl --user -u whatsapp-mcp -n 50`, or on Windows in `%LOCALAPPDATA%\whatsapp-mcp\service.log`. Check it for phone numbers before you share it.

## Removing it

```sh
claude mcp remove whatsapp --scope user   # and/or: codex mcp remove whatsapp
systemctl --user disable --now whatsapp-mcp
sudo apt remove whatsapp-mcp-rust
rm -r ~/.local/share/whatsapp-mcp         # deletes your stored messages and media
```

On Windows: remove **WhatsApp MCP** under Settings > Apps. It asks whether to delete your messages too. Remove the `whatsapp` server from your AI clients yourself.

Then remove "WhatsApp MCP" on your phone under Linked devices.

## Commands

| Command | |
|---|---|
| `whatsapp-mcp serve` | Runs the service |
| `whatsapp-mcp pair` | Links your phone with a QR code |
| `whatsapp-mcp status` | Shows the connection and how much is stored |
| `whatsapp-mcp config` | Shows or changes what is stored |
| `whatsapp-mcp mcp` | Speaks MCP on stdin and stdout, for MCP clients |

| Variable | Default |
|---|---|
| `WHATSAPP_MCP_DIR` | `~/.local/share/whatsapp-mcp` |
| `WHATSAPP_MCP_DEVICE_NAME` | `WhatsApp MCP`, the name under Linked devices |
| `WHATSAPP_MCP_HTTP` | off; address for the HTTP API |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`, `AWS_ENDPOINT_URL` | Access to S3, when media is saved there |
| `RUST_LOG` | `warn,whatsapp_mcp=info` |

## Privacy and risks

- Messages and session keys are stored **unencrypted** in the data folder, readable only by your user. Anyone who gets a copy can read your chats and act as your linked device. So use disk encryption, and keep `~/.local/share/whatsapp-mcp` out of cloud syncs and unencrypted backups.
- Programs that run as your user can read your messages, just like you can. If you think someone got in, remove "WhatsApp MCP" on your phone under Linked devices.
- Whatever a tool returns goes to the AI model behind your MCP client.
- Messages are written by other people and can try to steer an AI model. Keep your client's approval step on for `send` and `react`.
- View-once photos and status updates are not stored. The text of a message deleted for everyone is removed at once, and its downloaded file shortly after.
- WhatsApp decides how much history a newly linked device receives.
- This is unofficial and not affiliated with WhatsApp or Meta. Using it may go against their terms and could get an account restricted.

## Releasing

[Create a release on GitHub](https://github.com/brammittendorff/whatsapp-mcp-rust/releases/new) with a new tag such as `0.2.0`. The version comes from that tag. GitHub Actions then runs the lint and tests, adds the packages to the release, and publishes the Docker image and the apt repository. The apt repository is signed with the `GPG_PRIVATE_KEY` secret.

## License

[MIT](LICENSE). The WhatsApp protocol comes from [whatsapp-rust](https://github.com/oxidezap/whatsapp-rust), also MIT.
