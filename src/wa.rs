//! The single WhatsApp connection owned by the background service.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use log::{error, info, warn};
use serde::Serialize;
use tokio::sync::{Notify, watch};
use whatsapp_rust::download::{DownloadLimits, Downloadable};
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::proto_helpers::{
    MessageBuilderExt, MessageExt, build_quote_context_with_info,
};
use whatsapp_rust::wacore::store::device::DevicePropsOverride;
use whatsapp_rust::wacore::types::events::{ChannelEventHandler, Event};
use whatsapp_rust::waproto::{codec, whatsapp as wa};
use whatsapp_rust::{Jid, MessageId, MessageRef};

use crate::ingest;
use crate::media::{self, Target};
use crate::store::{Message, Store, Writer, mentioned_numbers};

/// How long to wait for WhatsApp to confirm something that was sent.
const ACK_LIMIT: Duration = Duration::from_secs(20);
const MAX_MEDIA_BYTES: u64 = 100 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Link {
    Starting,
    /// Not linked to a phone and waiting for `whatsapp-mcp pair`.
    Unpaired,
    /// Showing QR codes.
    Pairing,
    Connected,
    Disconnected,
    /// WhatsApp refused this client version.
    Outdated,
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub state: Link,
    pub account: Option<String>,
    pub qr: Option<String>,
    pub history_sync_percent: Option<u32>,
}

pub struct WhatsApp {
    pub store: Arc<Store>,
    dir: PathBuf,
    device_name: String,
    status: RwLock<Status>,
    client: RwLock<Option<Arc<Client>>>,
    pair_requested: Notify,
    stop_requested: Notify,
    acks: Acks,
}

/// WhatsApp's answers to what was sent: the message id, and an error code if
/// it was refused.
struct Acks(watch::Sender<VecDeque<(String, Option<String>)>>);

impl Acks {
    fn add(&self, id: &str, refused: Option<&str>) {
        self.0.send_modify(|all| {
            all.push_back((id.into(), refused.map(Into::into)));
            if all.len() > 200 {
                all.pop_front();
            }
        });
    }

    /// Waits for the answer; `None` when it takes too long.
    async fn wait(&self, id: &str, limit: Duration) -> Option<Result<()>> {
        let mut acks = self.0.subscribe();
        let find = |all: &VecDeque<(String, Option<String>)>| all.iter().any(|a| a.0 == id);
        let all = tokio::time::timeout(limit, acks.wait_for(find))
            .await
            .ok()?
            .ok()?;
        let refused = all.iter().find(|a| a.0 == id)?.1.as_ref();
        Some(match refused {
            Some(code) => Err(anyhow!("WhatsApp refused it (code {code}).")),
            None => Ok(()),
        })
    }
}

/// Why one connection run ended.
enum Ended {
    Shutdown,
    LoggedOut,
    PairingExpired,
    Lost,
}

impl WhatsApp {
    pub fn new(store: Arc<Store>, dir: &Path, device_name: String) -> Arc<Self> {
        Arc::new(Self {
            store,
            dir: dir.to_path_buf(),
            device_name,
            status: RwLock::new(Status {
                state: Link::Starting,
                account: None,
                qr: None,
                history_sync_percent: None,
            }),
            client: RwLock::new(None),
            pair_requested: Notify::new(),
            stop_requested: Notify::new(),
            acks: Acks(watch::Sender::new(VecDeque::new())),
        })
    }

    pub fn status(&self) -> Status {
        self.status.read().unwrap().clone()
    }

    pub(crate) fn update(&self, f: impl FnOnce(&mut Status)) {
        f(&mut self.status.write().unwrap());
    }

    /// Asks for fresh QR codes when the service is idle and unlinked.
    pub fn request_pairing(&self) {
        if self.status().state == Link::Unpaired {
            self.pair_requested.notify_one();
        }
    }

    /// Ends the service. Used on Windows, which has no signal for this.
    pub fn request_stop(&self) {
        self.stop_requested.notify_one();
    }

    async fn stopped(&self) {
        tokio::select! {
            _ = shutdown_signal() => {}
            _ = self.stop_requested.notified() => {}
        }
    }

    fn client(&self) -> Result<Arc<Client>> {
        match self.status().state {
            Link::Connected => {}
            Link::Unpaired | Link::Pairing => {
                bail!("WhatsApp is not linked yet. Run `whatsapp-mcp pair` in a terminal.")
            }
            Link::Outdated => bail!(
                "WhatsApp rejected this version as outdated. Update the whatsapp-mcp-rust package."
            ),
            _ => bail!("WhatsApp is not connected right now. Try again in a moment."),
        }
        let client = self.client.read().unwrap().clone();
        client.ok_or_else(|| anyhow!("WhatsApp is not connected right now."))
    }

    /// Keeps the connection alive until the service is told to stop.
    pub async fn run(self: Arc<Self>) -> Result<()> {
        loop {
            let ended = self.connect_once().await?;
            *self.client.write().unwrap() = None;
            self.update(|s| s.qr = None);
            match ended {
                Ended::Shutdown => return Ok(()),
                Ended::LoggedOut => {
                    self.retire_session()?;
                    self.update(|s| s.account = None);
                    warn!(
                        "This device was unlinked from the phone. Run `whatsapp-mcp pair` to link it again."
                    );
                }
                Ended::PairingExpired => {
                    info!("Not linked. Run `whatsapp-mcp pair` to link a phone.")
                }
                Ended::Lost => {
                    if self.status().state != Link::Outdated {
                        self.update(|s| s.state = Link::Disconnected);
                    }
                    let wait = if self.status().state == Link::Outdated {
                        3600
                    } else {
                        15
                    };
                    warn!("Connection ended; retrying in {wait} seconds");
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(wait)) => continue,
                        _ = self.stopped() => return Ok(()),
                    }
                }
            }
            self.update(|s| s.state = Link::Unpaired);
            tokio::select! {
                _ = self.pair_requested.notified() => {}
                _ = self.stopped() => return Ok(()),
            }
        }
    }

    /// Moves unusable session keys aside so that a new link starts clean.
    fn retire_session(&self) -> Result<()> {
        let stamp = jiff::Timestamp::now().as_second();
        for suffix in ["", "-wal", "-shm"] {
            let from = self.dir.join(format!("session.db{suffix}"));
            if from.exists() {
                std::fs::rename(
                    &from,
                    self.dir.join(format!("session.old-{stamp}.db{suffix}")),
                )?;
            }
        }
        Ok(())
    }

    async fn connect_once(self: &Arc<Self>) -> Result<Ended> {
        let path = self.dir.join("session.db");
        let session = SqliteStore::open(path.to_str().context("data path is not UTF-8")?)
            .await
            .map_err(|e| anyhow!("cannot open {}: {e}", path.display()))?;
        // One ordered queue: edits and reactions must follow their message.
        let (events, queue) = ChannelEventHandler::unbounded();
        let bot = Bot::builder()
            .with_backend(session)
            .with_device_props(DevicePropsOverride::new().with_os(&self.device_name))
            .build()
            .await
            .map_err(|e| anyhow!("cannot start the WhatsApp client: {e}"))?;
        let client = bot.client();
        let _subscription = client.subscribe_handler(events);
        *self.client.write().unwrap() = Some(client.clone());
        self.note_account(&client);

        let mut handle = bot.spawn();
        let ended = loop {
            tokio::select! {
                // Finish queued events before looking at anything else.
                biased;
                event = queue.recv() => match event {
                    Ok(event) => if let Some(ended) = self.on_event(&client, &event) {
                        break ended;
                    },
                    Err(_) => break Ended::Lost,
                },
                _ = self.stopped() => break Ended::Shutdown,
                _ = &mut handle => {
                    // A final "logged out" may still be waiting in the queue.
                    let mut last = Ended::Lost;
                    while let Ok(event) = queue.try_recv() {
                        if let Some(ended) = self.on_event(&client, &event) {
                            last = ended;
                        }
                    }
                    return Ok(last);
                }
            }
        };
        let report = handle.shutdown().await;
        if !report.is_clean() {
            warn!("Unclean shutdown: {report:?}");
        }
        // Messages that arrived during shutdown are already acknowledged.
        while let Ok(event) = queue.try_recv() {
            self.on_event(&client, &event);
        }
        Ok(ended)
    }

    fn note_account(&self, client: &Client) {
        let account = client.pn().map(|j| j.to_non_ad_string());
        if let (Some(pn), Some(lid)) = (&account, client.lid()) {
            self.write(|w| w.map_lid(&lid.to_non_ad_string(), pn));
        }
        self.update(|s| s.account = account);
    }

    fn write(&self, f: impl FnOnce(&Writer<'_>) -> Result<()>) {
        if let Err(e) = tokio::task::block_in_place(|| self.store.batch(f)) {
            error!("Could not write to the archive: {e:#}");
        }
    }

    fn on_event(self: &Arc<Self>, client: &Arc<Client>, event: &Event) -> Option<Ended> {
        match event {
            Event::PairingQrCode(qr) => self.update(|s| {
                s.state = Link::Pairing;
                s.qr = Some(qr.code.clone());
            }),
            Event::PairingQrCodesExhausted(_) => return Some(Ended::PairingExpired),
            Event::PairSuccess(_) => {
                info!("Phone linked");
                self.update(|s| s.qr = None);
            }
            Event::Connected(_) => {
                info!("Connected to WhatsApp");
                self.note_account(client);
                self.update(|s| {
                    s.state = Link::Connected;
                    s.qr = None;
                });
                let (this, client) = (self.clone(), client.clone());
                tokio::spawn(async move { this.refresh_groups(&client).await });
            }
            Event::Disconnected(_) => self.update(|s| {
                if s.state == Link::Connected {
                    s.state = Link::Disconnected;
                }
            }),
            Event::LoggedOut(_) => return Some(Ended::LoggedOut),
            Event::ClientOutdated(_) => {
                error!("WhatsApp rejected this client version as outdated; update the package");
                self.update(|s| s.state = Link::Outdated);
            }
            Event::Messages(batch) => self.write(|w| {
                for m in batch.iter() {
                    if let Err(e) = ingest::live(w, m) {
                        warn!("Skipped a message: {e:#}");
                    }
                }
                Ok(())
            }),
            Event::HistorySync(chunk) => {
                let me = self.status().account;
                self.write(|w| {
                    let mut chats = Vec::new();
                    let mut stream = chunk.stream();
                    while let Some(chat) = stream.next_conversation()? {
                        chats.push(chat);
                    }
                    ingest::history_people(w, &stream.remainder()?)?;
                    for chat in &chats {
                        ingest::history_chat(w, chat, me.as_deref())?;
                    }
                    Ok(())
                });
                self.update(|s| {
                    s.history_sync_percent = chunk.progress().or(s.history_sync_percent)
                });
            }
            Event::ServerAck(ack) if ack.class.as_deref().is_none_or(|c| c == "message") => {
                self.acks.add(&ack.id, ack.error.as_deref())
            }
            Event::ContactUpdate(c) => self.write(|w| {
                let jid = c.jid.to_non_ad_string();
                let a = &c.action;
                if let (Some(lid), Some(pn)) = (&a.lid_jid, &a.pn_jid) {
                    ingest::pair(w, &ingest::plain(lid), &ingest::plain(pn))?;
                } else if let Some(other) = a.lid_jid.as_ref().or(a.pn_jid.as_ref()) {
                    ingest::pair(w, &jid, &ingest::plain(other))?;
                }
                let name = a.full_name.as_deref().or(a.first_name.as_deref());
                w.contact(&jid, name, None)
            }),
            Event::GroupUpdate(_) => {
                let (this, client) = (self.clone(), client.clone());
                tokio::spawn(async move { this.refresh_groups(&client).await });
            }
            _ => {}
        }
        None
    }

    async fn refresh_groups(&self, client: &Client) {
        match client.groups().list_participating().await {
            Ok(groups) => self.write(|w| {
                for g in &groups {
                    w.chat(&g.id.to_non_ad_string(), g.subject.as_deref())?;
                }
                Ok(())
            }),
            Err(e) => warn!("Could not refresh group names: {e}"),
        }
    }

    /// Sends a text to a chat JID and returns the number of the new message.
    pub async fn send(&self, chat: &str, text: &str, reply_to: Option<i64>) -> Result<i64> {
        if text.trim().is_empty() {
            bail!("The message text is empty.");
        }
        let target = parse(chat)?;
        let mut context = wa::ContextInfo::default();
        if let Some(n) = reply_to {
            let quoted = self.store.get(n)?;
            if quoted.chat_jid != chat {
                bail!("Message #{n} is in another chat ({}).", quoted.chat_name);
            }
            let sender = quoted
                .sender_jid
                .context("The author of that message is unknown, so it cannot be quoted.")?;
            let body = self.stored(n)?;
            context =
                build_quote_context_with_info(quoted.id, &parse(&sender)?, &target, &target, &body);
        }
        context.mentioned_jid = mentioned_numbers(text)
            .into_iter()
            .map(|n| format!("{n}@s.whatsapp.net"))
            .collect();
        let message = if reply_to.is_some() || !context.mentioned_jid.is_empty() {
            wa::Message::text_with_context(text, context)
        } else {
            wa::Message::text(text)
        };
        let sent = self
            .client()?
            .send_message(target, message.clone())
            .await
            .map_err(|e| anyhow!("WhatsApp did not accept the message: {e}"))?;
        let answer = self.acks.wait(sent.message_id.as_str(), ACK_LIMIT).await;
        if let Some(Err(refused)) = answer {
            return Err(refused);
        }
        let envelope = ingest::Envelope {
            chat: chat.to_string(),
            id: sent.message_id.to_string(),
            sender: self.status().account,
            from_me: true,
            timestamp: jiff::Timestamp::now().as_second(),
        };
        self.write(|w| ingest::message(w, &envelope, &message));
        let n = self.store.number(chat, &envelope.id)?;
        if answer.is_none() {
            bail!(
                "WhatsApp has not confirmed message #{n} yet. It may still arrive: check the phone before sending it again."
            );
        }
        Ok(n)
    }

    pub async fn react(&self, n: i64, emoji: &str) -> Result<Message> {
        let target = self.store.get(n)?;
        let chat = parse(&target.chat_jid)?;
        let sender = target.sender_jid.as_deref().map(parse).transpose()?;
        let id = MessageId::new(target.id.as_str()).map_err(|e| anyhow!("{e}"))?;
        let reference = MessageRef::new(&chat, id, sender.as_ref(), target.from_me)
            .map_err(|e| anyhow!("Cannot react to that message: {e}"))?;
        let sent = self
            .client()?
            .send_reaction(&reference, emoji)
            .await
            .map_err(|e| anyhow!("WhatsApp did not accept the reaction: {e}"))?;
        self.acks
            .wait(sent.message_id.as_str(), ACK_LIMIT)
            .await
            .context("WhatsApp has not confirmed the reaction.")??;
        if let Some(me) = self.status().account {
            let now = jiff::Timestamp::now().as_second();
            self.write(|w| w.reaction(&target.chat_jid, &target.id, &me, emoji, now));
        }
        Ok(target)
    }

    fn media_dir(&self) -> PathBuf {
        self.dir.join("media")
    }

    /// Checks a new media destination by writing to it.
    pub async fn check_target(&self, target: &Target) -> Result<()> {
        media::check(target, &self.media_dir()).await
    }

    /// Returns a local path and the MIME type of an attachment, downloading
    /// and saving it if that has not been done.
    pub async fn download(&self, n: i64) -> Result<(PathBuf, String)> {
        let message = self.store.get(n)?;
        let content = self.stored(n)?;
        let (attached, mime) =
            attachment(&content).with_context(|| format!("Message #{n} has no attachment."))?;
        // Files in S3 are copied here for a moment to be read.
        let copy = self
            .dir
            .join("cache")
            .join(format!("{n}.{}", extension(&mime)));
        if let Some(location) = &message.media {
            match media::local(&self.media_dir(), location) {
                Some(path) if path.exists() => return Ok((path, mime)),
                Some(_) => {}
                None if copy.exists() => return Ok((copy, mime)),
                None => {
                    if let Some(bytes) = media::load(location).await? {
                        return Ok((cache(copy, &bytes).await?, mime));
                    }
                }
            }
        }
        let limits = DownloadLimits::new(MAX_MEDIA_BYTES, MAX_MEDIA_BYTES);
        let bytes = self
            .client()?
            .download(attached, limits)
            .await
            .map_err(|e| {
                warn!("Download of message #{n} failed: {e}");
                anyhow!("Could not download it. WhatsApp may no longer have this file.")
            })?;
        let time = jiff::Timestamp::from_second(message.timestamp)?
            .to_zoned_datetime(jiff::tz::TimeZone::system())
            .strftime("%Y-%m-%d_%H%M");
        let name = format!("{time}_{n}.{}", extension(&mime));
        let folder = self.store.folder(&message.chat_jid, &message.chat_name)?;
        let target = self.store.media_to()?;
        let remote = matches!(target, Target::S3 { .. });
        let kept = if remote { bytes.clone() } else { Vec::new() };
        let location = media::save(&target, &self.media_dir(), &folder, &name, bytes).await?;
        self.write(|w| w.media(n, &location));
        if remote {
            return Ok((cache(copy, &kept).await?, mime));
        }
        Ok((location.into(), mime))
    }

    /// Forgets old messages every hour, and removes the files of messages
    /// that are gone soon after.
    pub async fn keep_clean(self: Arc<Self>) {
        let mut changes = self.store.changes();
        let mut forgot: Option<tokio::time::Instant> = None;
        loop {
            changes.borrow_and_update();
            if forgot.is_none_or(|t| t.elapsed() >= Duration::from_secs(3600)) {
                forgot = Some(tokio::time::Instant::now());
                match tokio::task::block_in_place(|| self.store.forget()) {
                    Ok(0) => {}
                    Ok(gone) => info!("Forgot {gone} old messages"),
                    Err(e) => error!("Could not forget old messages: {e:#}"),
                }
            }
            if let Err(e) = self.empty_trash().await {
                warn!("Could not remove media, will try again: {e:#}");
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
            let _ = tokio::time::timeout(Duration::from_secs(300), changes.changed()).await;
        }
    }

    async fn empty_trash(&self) -> Result<()> {
        while let Some(location) = self.store.next_trash()? {
            media::remove(&self.media_dir(), &location)
                .await
                .with_context(|| location.clone())?;
            self.store.trash_removed(&location)?;
        }
        let Ok(mut copies) = tokio::fs::read_dir(self.dir.join("cache")).await else {
            return Ok(());
        };
        while let Some(copy) = copies.next_entry().await? {
            let age = copy.metadata().await?.modified()?.elapsed();
            if age.is_ok_and(|a| a > Duration::from_secs(600)) {
                tokio::fs::remove_file(copy.path()).await?;
            }
        }
        Ok(())
    }

    /// Downloads the images and videos that the settings ask for.
    pub async fn fetch_media(self: Arc<Self>) {
        let mut changes = self.store.changes();
        loop {
            changes.borrow_and_update();
            while self.status().state == Link::Connected {
                let n = match self.store.next_fetch() {
                    Ok(Some(n)) => n,
                    Ok(None) => break,
                    Err(e) => {
                        error!("Could not look up media to store: {e:#}");
                        break;
                    }
                };
                if let Err(e) = self.download(n).await {
                    // A lost connection does not count as a failed try.
                    if self.status().state != Link::Connected {
                        break;
                    }
                    warn!("Media of message #{n} was not stored: {e:#}");
                    // A full disk or unreachable bucket may recover: keep trying.
                    if e.is::<media::NotSaved>() {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        break;
                    }
                    if let Err(e) = self.store.fetch_failed(n) {
                        error!("Could not note the failed download: {e:#}");
                        break;
                    }
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
            // The timeout also picks up work left from before a reconnect.
            let _ = tokio::time::timeout(Duration::from_secs(60), changes.changed()).await;
        }
    }

    /// Waits for a connection or a QR code, asking for a code if needed.
    pub async fn link(&self) -> Result<Status> {
        self.request_pairing();
        for _ in 0..40 {
            let status = self.status();
            if status.qr.is_some() || status.state == Link::Connected {
                return Ok(status);
            }
            if status.state == Link::Outdated {
                bail!(
                    "WhatsApp rejected this version as outdated. Update the whatsapp-mcp-rust package."
                );
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        bail!("WhatsApp is not reachable right now. Try again in a moment.")
    }

    fn stored(&self, n: i64) -> Result<wa::Message> {
        let bytes = self
            .store
            .proto(n)?
            .with_context(|| format!("The content of message #{n} is not stored."))?;
        codec::message_decode(&bytes).map_err(|e| anyhow!("Stored message is unreadable: {e}"))
    }
}

async fn cache(path: PathBuf, bytes: &[u8]) -> Result<PathBuf> {
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    tokio::fs::write(&path, bytes).await?;
    Ok(path)
}

fn parse(jid: &str) -> Result<Jid> {
    jid.parse().map_err(|e| anyhow!("Invalid JID {jid}: {e}"))
}

/// Reads a chat JID or a phone number with country code; `None` for names.
pub fn address(to: &str) -> Option<String> {
    let to = to.trim();
    if ingest::is_conversation(to) {
        return Some(ingest::plain(to));
    }
    let digits: String = to.chars().filter(char::is_ascii_digit).collect();
    let is_number = to
        .chars()
        .all(|c| c.is_ascii_digit() || " +-()".contains(c))
        && (7..=15).contains(&digits.len())
        && !digits.starts_with('0');
    is_number.then(|| format!("{digits}@s.whatsapp.net"))
}

fn attachment(m: &wa::Message) -> Option<(&dyn Downloadable, String)> {
    let m = m.get_base_message();
    macro_rules! first {
        ($($field:ident => $default:literal),*) => {
            $(if let Some(x) = m.$field.as_option() {
                let mime = x.mimetype.clone().unwrap_or_else(|| $default.into());
                return Some((x, mime));
            })*
        };
    }
    first!(
        image_message => "image/jpeg",
        video_message => "video/mp4",
        ptv_message => "video/mp4",
        audio_message => "audio/ogg",
        document_message => "application/octet-stream",
        sticker_message => "image/webp"
    );
    None
}

/// Only known types get their own extension: the type comes from the sender.
fn extension(mime: &str) -> &'static str {
    match mime.split(';').next().unwrap_or_default().trim() {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "video/mp4" => "mp4",
        "audio/ogg" => "ogg",
        "audio/mp4" => "m4a",
        "audio/mpeg" => "mp3",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        _ => "bin",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_told_apart_from_names() {
        let phone = Some("31600000001@s.whatsapp.net".to_string());
        assert_eq!(address("+31 6 0000 0001"), phone);
        assert_eq!(address("31600000001:3@s.whatsapp.net"), phone);
        for name in ["Ann", "0612345678", "", "status@broadcast", "Trip 30/31"] {
            assert_eq!(address(name), None, "{name}");
        }
    }

    #[test]
    fn unknown_media_types_get_a_harmless_extension() {
        assert_eq!(extension("audio/ogg; codecs=opus"), "ogg");
        assert_eq!(extension("../../x"), "bin");
    }

    #[tokio::test]
    async fn sends_wait_for_the_answer() {
        let acks = Acks(watch::Sender::new(VecDeque::new()));
        let short = Duration::from_millis(20);
        assert!(acks.wait("a", short).await.is_none(), "no answer yet");
        acks.add("other", None);
        acks.add("a", None);
        assert!(
            acks.wait("a", short).await.unwrap().is_ok(),
            "answer came first"
        );
        let later = async {
            tokio::time::sleep(short).await;
            acks.add("b", Some("421"));
        };
        let (answer, ()) = tokio::join!(acks.wait("b", Duration::from_secs(5)), later);
        assert!(answer.unwrap().unwrap_err().to_string().contains("421"));
    }
}
