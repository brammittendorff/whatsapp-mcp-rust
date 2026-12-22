# whatsapp-mcp-rust

WhatsApp for Claude and other [MCP](https://modelcontextprotocol.io) clients. One Rust program, with your messages stored on your own machine.

- **One background service** holds the WhatsApp connection and saves every message in a local SQLite database.
- **Small, fast tools.** Claude gets short lines of text instead of JSON, and can use chat names directly.
- **Forgets by default.** Messages are deleted after a month, or after any period you choose.
- **No open port by default.** MCP clients use a socket that only your user can open. An HTTP API with OpenAPI docs is optional.
- **Follows WhatsApp's version.** The current WhatsApp Web version is looked up when connecting.

## Install

Debian 12 or newer and Ubuntu 22.04 or newer, on amd64 and arm64:

```sh
sudo curl -fsSL https://brammittendorff.github.io/whatsapp-mcp-rust/whatsapp-mcp-rust.gpg \
  -o /usr/share/keyrings/whatsapp-mcp-rust.gpg
echo "deb [arch=$(dpkg --print-architecture) signed-by=/usr/share/keyrings/whatsapp-mcp-rust.gpg] https://brammittendorff.github.io/whatsapp-mcp-rust/deb stable main" \
  | sudo tee /etc/apt/sources.list.d/whatsapp-mcp-rust.list
sudo apt update
sudo apt install whatsapp-mcp-rust
```

### Set it up for yourself

`apt` installs the program for the whole computer. The rest is personal, so **everyone who uses it does this once**, as their normal user and without `sudo`.

**1. Start the service and link your phone**

```sh
systemctl --user enable --now whatsapp-mcp
whatsapp-mcp config keep 3 months   # optional: default is 1 month, only useful before linking
whatsapp-mcp pair
```

Scan the code with WhatsApp > Settings > Linked devices > Link a device.

**2. Add it to your AI client**

```sh
claude mcp add --scope user whatsapp -- whatsapp-mcp mcp   # Claude Code
codex mcp add whatsapp -- whatsapp-mcp mcp                 # Codex
```

For other clients, add a stdio server with the command `whatsapp-mcp` and the argument `mcp`.

**3. Restart the client.** It now has a `whatsapp` server.

The ChatGPT website and app cannot use it, because the server only runs on your own computer.

The service restarts by itself after an `apt upgrade`. To keep it running while you are logged out: `loginctl enable-linger`.

### Docker

```sh
docker run -d --name whatsapp-mcp --restart unless-stopped \
  -e TZ=Europe/Amsterdam -v whatsapp-mcp:/data ghcr.io/brammittendorff/whatsapp-mcp-rust
docker exec -it whatsapp-mcp whatsapp-mcp pair
claude mcp add --scope user whatsapp -- docker exec -i whatsapp-mcp whatsapp-mcp mcp
```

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

Everything goes into a SQLite database in the data folder. You decide what stays:

```sh
whatsapp-mcp config                          # show the settings
whatsapp-mcp config keep 2 weeks             # days, weeks, months, years or forever; default 1 month
whatsapp-mcp config media all                # store every image and video; default off
whatsapp-mcp config media add "Family" "Ann" # only for these groups and people
whatsapp-mcp config media remove "Ann"
whatsapp-mcp config media off
whatsapp-mcp config media to ~/WhatsApp      # where to save them; default is the data folder
```

- A shorter period deletes older messages and their files **immediately**. A longer one does not bring them back: WhatsApp only sends history when you link. To keep more than a month of history, set this **before** `pair`.
- Names of chats and contacts are kept, so that you can still send to them.
- Automatic storage applies to messages that arrive after you turn it on, up to 100 MB per file. Choosing a person covers your direct chat with them, not what they post in groups.
- Other attachments are downloaded when you ask for them.

### Where media is saved

Every person and group gets a subfolder, with the date, time and message number in the file name:

```
WhatsApp/
  Family-120363000000000001/2026-12-22_1855_8512.jpg
  Ann-31600000001/2026-12-22_1902_8513.mp4
```

You can use an S3 bucket instead of a folder, on AWS or a compatible service such as MinIO or Cloudflare R2. Put the access keys in `~/.config/whatsapp-mcp/env`:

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
- **Files are deleted together with their message**, in your own folder and in S3 too. To keep them, use `whatsapp-mcp config keep forever`, or copy them somewhere else.
- Files that were saved before you change the destination stay where they are.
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

- Messages and session keys are stored **unencrypted** in the data folder, readable only by your user. Anyone who gets that folder can read your chats and act as your linked device.
- Whatever a tool returns goes to the AI model behind your MCP client.
- Messages are written by other people and can try to steer an AI model. Keep your client's approval step on for `send` and `react`.
- View-once photos and status updates are not stored. The text of a message deleted for everyone is removed at once, and its downloaded file shortly after.
- WhatsApp decides how much history a newly linked device receives.
- This is unofficial and not affiliated with WhatsApp or Meta. Using it may go against their terms and could get an account restricted.

## Releasing

[Create a release on GitHub](https://github.com/brammittendorff/whatsapp-mcp-rust/releases/new) with a new tag such as `0.2.0`. The version comes from that tag. GitHub Actions then runs the lint and tests, adds the packages to the release, and publishes the Docker image and the apt repository. The apt repository is signed with the `GPG_PRIVATE_KEY` secret.

## License

[MIT](LICENSE). The WhatsApp protocol comes from [whatsapp-rust](https://github.com/oxidezap/whatsapp-rust), also MIT.
