//! Local message archive. Everything lives in one SQLite file that only the
//! owner can read; the WhatsApp session keys are kept in a separate file by
//! the protocol library.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter, types::Value as Sql};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use utoipa::ToSchema;

use crate::media::{Target, chat_folder};

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA busy_timeout = 5000;
PRAGMA secure_delete = ON;
CREATE TABLE IF NOT EXISTS chats (
    jid TEXT PRIMARY KEY,
    name TEXT,
    is_group INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS contacts (
    jid TEXT PRIMARY KEY,
    name TEXT,
    push_name TEXT
);
CREATE TABLE IF NOT EXISTS lid_map (
    lid TEXT PRIMARY KEY,
    pn TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS messages (
    n INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_jid TEXT NOT NULL,
    id TEXT NOT NULL,
    sender_jid TEXT,
    from_me INTEGER NOT NULL,
    timestamp INTEGER NOT NULL,
    kind TEXT NOT NULL,
    text TEXT,
    quoted_id TEXT,
    edited INTEGER NOT NULL DEFAULT 0,
    deleted INTEGER NOT NULL DEFAULT 0,
    proto BLOB,
    seq INTEGER NOT NULL DEFAULT 0,
    media TEXT,
    fetch INTEGER NOT NULL DEFAULT 0,
    UNIQUE (chat_jid, id)
);
CREATE INDEX IF NOT EXISTS messages_by_time ON messages (timestamp DESC);
CREATE INDEX IF NOT EXISTS messages_by_chat ON messages (chat_jid, timestamp DESC);
CREATE TABLE IF NOT EXISTS reactions (
    chat_jid TEXT NOT NULL,
    message_id TEXT NOT NULL,
    sender_jid TEXT NOT NULL,
    emoji TEXT NOT NULL,
    timestamp INTEGER NOT NULL,
    PRIMARY KEY (chat_jid, message_id, sender_jid)
);
CREATE INDEX IF NOT EXISTS messages_by_seq ON messages (seq);
CREATE INDEX IF NOT EXISTS messages_to_fetch ON messages (n) WHERE fetch > 0;
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS media_chats (jid TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS media_trash (location TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS counter (seq INTEGER NOT NULL);
INSERT INTO counter SELECT 0 WHERE NOT EXISTS (SELECT 1 FROM counter);
-- Every visible change moves a message to the end of the feed.
CREATE TRIGGER IF NOT EXISTS message_added AFTER INSERT ON messages BEGIN
    UPDATE counter SET seq = seq + 1;
    UPDATE messages SET seq = (SELECT seq FROM counter) WHERE n = NEW.n;
END;
CREATE TRIGGER IF NOT EXISTS message_changed
AFTER UPDATE OF chat_jid, text, deleted, media ON messages BEGIN
    UPDATE counter SET seq = seq + 1;
    UPDATE messages SET seq = (SELECT seq FROM counter) WHERE n = NEW.n;
END;
-- Files are removed after their message; the trash survives a restart.
CREATE TRIGGER IF NOT EXISTS media_forgotten
AFTER DELETE ON messages WHEN OLD.media IS NOT NULL BEGIN
    INSERT OR IGNORE INTO media_trash VALUES (OLD.media);
END;
CREATE TRIGGER IF NOT EXISTS media_replaced
AFTER UPDATE OF media ON messages WHEN OLD.media IS NOT NULL AND OLD.media IS NOT NEW.media BEGIN
    INSERT OR IGNORE INTO media_trash VALUES (OLD.media);
END;
CREATE TRIGGER IF NOT EXISTS reaction_insert AFTER INSERT ON reactions BEGIN
    UPDATE counter SET seq = seq + 1;
    UPDATE messages SET seq = (SELECT seq FROM counter)
        WHERE chat_jid = NEW.chat_jid AND id = NEW.message_id;
END;
CREATE TRIGGER IF NOT EXISTS reaction_update AFTER UPDATE ON reactions BEGIN
    UPDATE counter SET seq = seq + 1;
    UPDATE messages SET seq = (SELECT seq FROM counter)
        WHERE chat_jid = NEW.chat_jid AND id = NEW.message_id;
END;
CREATE TRIGGER IF NOT EXISTS reaction_delete AFTER DELETE ON reactions BEGIN
    UPDATE counter SET seq = seq + 1;
    UPDATE messages SET seq = (SELECT seq FROM counter)
        WHERE chat_jid = OLD.chat_jid AND id = OLD.message_id;
END;
";

/// Best display name for a JID held in the column `$col`.
macro_rules! name_of {
    ($col:literal) => {
        concat!(
            "(SELECT COALESCE(NULLIF(k.name,''), NULLIF(k.push_name,'')) FROM contacts k WHERE k.jid = ",
            $col,
            ")"
        )
    };
}

pub struct Store {
    conn: Mutex<Connection>,
    changed: watch::Sender<()>,
}

/// How many times an automatic download is tried.
const FETCH_TRIES: i64 = 3;

/// How long messages are kept, such as `1 month`, or `forever`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keep(Option<(i64, &'static str)>);

impl Default for Keep {
    fn default() -> Self {
        Self(Some((1, "month")))
    }
}

impl std::str::FromStr for Keep {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let s = s.trim().to_lowercase();
        if s == "forever" {
            return Ok(Self(None));
        }
        let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
        let unit = s[split..].trim().trim_end_matches('s');
        let unit = ["day", "week", "month", "year"]
            .into_iter()
            .find(|u| *u == unit);
        match (s[..split].parse(), unit) {
            (Ok(count @ 1..=1000), Some(unit)) => Ok(Self(Some((count, unit)))),
            _ => bail!("Use a period such as \"2 weeks\" or \"3 months\", or \"forever\"."),
        }
    }
}

impl std::fmt::Display for Keep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            None => f.write_str("forever"),
            Some((1, unit)) => write!(f, "1 {unit}"),
            Some((count, unit)) => write!(f, "{count} {unit}s"),
        }
    }
}

impl Keep {
    /// Messages from before this moment are forgotten.
    fn cutoff(&self) -> Result<Option<i64>> {
        let Some((count, unit)) = self.0 else {
            return Ok(None);
        };
        let span = jiff::Span::new();
        let span = match unit {
            "day" => span.try_days(count),
            "week" => span.try_weeks(count),
            "month" => span.try_months(count),
            _ => span.try_years(count),
        }?;
        let now = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::system());
        Ok(Some(now.checked_sub(span)?.timestamp().as_second()))
    }
}

/// Which images and videos are downloaded without being asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum AutoMedia {
    #[default]
    Off,
    /// Only for the chosen groups and people.
    Selected,
    All,
}

#[derive(Debug, Clone, Default)]
pub struct NewMessage {
    pub chat_jid: String,
    pub id: String,
    pub sender_jid: Option<String>,
    pub from_me: bool,
    pub timestamp: i64,
    pub kind: String,
    pub text: Option<String>,
    pub quoted_id: Option<String>,
    pub proto: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct Message {
    /// Short number that identifies the message in every tool.
    pub n: i64,
    /// Position in the feed; goes up with every change.
    pub seq: i64,
    /// Where the downloaded file is: a path or an `s3://` address.
    pub media: Option<String>,
    pub id: String,
    pub chat_jid: String,
    pub chat_name: String,
    pub sender_jid: Option<String>,
    pub sender_name: String,
    pub from_me: bool,
    pub timestamp: i64,
    pub kind: String,
    /// Text with mentions already replaced by names.
    pub text: Option<String>,
    pub reply_to: Option<i64>,
    pub edited: bool,
    pub deleted: bool,
    /// Emoji and the name of who reacted.
    pub reactions: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct MessageFilter {
    pub chat_jid: Option<String>,
    pub query: Option<String>,
    pub after: Option<i64>,
    pub before: Option<i64>,
    /// Only messages older than this one.
    pub before_n: Option<i64>,
    pub limit: u32,
}

/// A name that a person or group can be found by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Name {
    pub jid: String,
    pub name: String,
    /// From your address book or a group you are in. Other names are chosen
    /// by the contact and could imitate somebody else.
    pub trusted: bool,
}

/// `LIKE` pattern matching `text` literally.
fn like(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

/// Fallback label when no name is known: the phone number or raw id.
fn user_part(jid: &str) -> String {
    jid.split('@').next().unwrap_or(jid).to_string()
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(SCHEMA)?;
        // Added in 0.2; later than the chats table itself.
        let known = conn
            .prepare("SELECT 1 FROM pragma_table_info('chats') WHERE name = 'folder'")?
            .exists([])?;
        if !known {
            conn.execute("ALTER TABLE chats ADD COLUMN folder TEXT", [])?;
        }
        Ok(Self {
            conn: Mutex::new(conn),
            changed: watch::Sender::new(()),
        })
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        // A panic while holding the lock leaves SQLite itself consistent.
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs many writes in one transaction; used for history sync.
    pub fn batch(&self, f: impl FnOnce(&Writer<'_>) -> Result<()>) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        f(&Writer(&tx))?;
        tx.commit()?;
        self.changed.send_replace(());
        Ok(())
    }

    /// Signals after every write.
    pub fn changes(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }

    /// Messages added or changed after `seq`, in the order that happened.
    pub fn feed(&self, me: Option<&str>, seq: i64, limit: u32) -> Result<Vec<Message>> {
        let sql = format!("{SELECT_MESSAGE} WHERE m.seq > ?1 ORDER BY m.seq LIMIT ?2");
        select(&self.conn(), me, &sql, params![seq, limit])
    }

    pub fn keep(&self) -> Result<Keep> {
        Writer(&self.conn()).keep()
    }

    pub fn auto_media(&self) -> Result<AutoMedia> {
        Writer(&self.conn()).auto_media()
    }

    /// The chosen groups and people as address and name.
    pub fn media_chats(&self) -> Result<Vec<(String, String)>> {
        let conn = self.conn();
        let rows: Vec<(String, Option<String>)> = conn
            .prepare(concat!(
                "SELECT s.jid, COALESCE((SELECT NULLIF(c.name,'') FROM chats c WHERE c.jid = s.jid), ",
                name_of!("s.jid"),
                ") FROM media_chats s ORDER BY 2"
            ))?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        Ok(rows
            .into_iter()
            .map(|(jid, name)| (jid.clone(), name.unwrap_or_else(|| user_part(&jid))))
            .collect())
    }

    /// Deletes messages past their time and returns how many there were.
    pub fn forget(&self) -> Result<usize> {
        let mut conn = self.conn();
        let Some(cutoff) = Writer(&conn).keep()?.cutoff()? else {
            return Ok(0);
        };
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM reactions WHERE EXISTS (SELECT 1 FROM messages m
                WHERE m.chat_jid = reactions.chat_jid AND m.id = reactions.message_id
                AND m.timestamp < ?1)
             OR (timestamp < ?1 AND NOT EXISTS (SELECT 1 FROM messages m
                WHERE m.chat_jid = reactions.chat_jid AND m.id = reactions.message_id))",
            [cutoff],
        )?;
        let gone = tx.execute("DELETE FROM messages WHERE timestamp < ?1", [cutoff])?;
        tx.commit()?;
        // The write-ahead log would otherwise still hold the old content.
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        self.changed.send_replace(());
        Ok(gone)
    }

    pub fn media_to(&self) -> Result<Target> {
        Writer(&self.conn())
            .setting("media_to")?
            .map_or(Ok(Target::Default), |v| v.parse())
    }

    /// The media folder of a chat. It keeps its first name when the chat is
    /// renamed, so that files stay together.
    pub fn folder(&self, chat: &str, name: &str) -> Result<String> {
        let conn = self.conn();
        conn.execute(
            "UPDATE chats SET folder = ?2 WHERE jid = ?1 AND folder IS NULL",
            [chat, &chat_folder(name, chat)],
        )?;
        Ok(
            conn.query_row("SELECT folder FROM chats WHERE jid = ?1", [chat], |r| {
                r.get(0)
            })?,
        )
    }

    /// A file whose message is gone.
    pub fn next_trash(&self) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT location FROM media_trash LIMIT 1", [], |r| r.get(0))
            .optional()?)
    }

    pub fn trash_removed(&self, location: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM media_trash WHERE location = ?1", [location])?;
        Ok(())
    }

    /// The next image or video to download automatically.
    pub fn next_fetch(&self) -> Result<Option<i64>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT n FROM messages WHERE fetch > 0 AND media IS NULL AND deleted = 0
                 ORDER BY fetch DESC, n LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn fetch_failed(&self, n: i64) -> Result<()> {
        self.conn()
            .execute("UPDATE messages SET fetch = fetch - 1 WHERE n = ?1", [n])?;
        Ok(())
    }

    /// Phone-number JID for a hidden (LID) one when the pair is known.
    pub fn canonical(&self, jid: &str) -> Result<String> {
        Writer(&self.conn()).canonical(jid)
    }

    /// The last message of each chat, most recent first.
    pub fn chats(&self, me: Option<&str>, query: Option<&str>, limit: u32) -> Result<Vec<Message>> {
        let conn = self.conn();
        let sql = format!(
            "{SELECT_MESSAGE} WHERE m.n = (
                SELECT x.n FROM messages x WHERE x.chat_jid = m.chat_jid
                ORDER BY x.timestamp DESC, x.n DESC LIMIT 1)
             AND (?1 IS NULL OR m.chat_jid LIKE ?1 ESCAPE '\\' OR c.name LIKE ?1 ESCAPE '\\'
                OR {} LIKE ?1 ESCAPE '\\')
             ORDER BY m.timestamp DESC, m.n DESC LIMIT ?2",
            name_of!("m.chat_jid")
        );
        select(&conn, me, &sql, params![query.map(like), limit])
    }

    /// Messages that still wait for an answer: the last one of a direct chat
    /// when it is not yours and you did not react to it, and group messages
    /// that mention or quote you and came after your last one there.
    pub fn waiting(&self, me: &str, limit: u32) -> Result<Vec<Message>> {
        let conn = self.conn();
        let lid: Option<String> = conn
            .query_row("SELECT lid FROM lid_map WHERE pn = ?1", [me], |r| r.get(0))
            .optional()?;
        let tag = |jid: &str| format!("%@{}%", user_part(jid));
        let sql = format!(
            "{SELECT_MESSAGE} WHERE m.from_me = 0 AND m.deleted = 0
             AND NOT EXISTS (SELECT 1 FROM messages x WHERE x.chat_jid = m.chat_jid
                AND x.from_me = 1 AND (x.timestamp, x.n) > (m.timestamp, m.n))
             AND NOT EXISTS (SELECT 1 FROM reactions r WHERE r.chat_jid = m.chat_jid
                AND r.message_id = m.id AND r.sender_jid = ?1)
             AND CASE WHEN m.chat_jid LIKE '%@g.us'
                THEN m.text LIKE ?2 OR m.text LIKE ?3 OR EXISTS (
                    SELECT 1 FROM messages q WHERE q.chat_jid = m.chat_jid
                    AND q.id = m.quoted_id AND q.from_me = 1)
                ELSE m.n = (SELECT x.n FROM messages x WHERE x.chat_jid = m.chat_jid
                    ORDER BY x.timestamp DESC, x.n DESC LIMIT 1) END
             ORDER BY m.timestamp DESC, m.n DESC LIMIT ?4"
        );
        let lid = tag(lid.as_deref().unwrap_or(me));
        select(&conn, Some(me), &sql, params![me, tag(me), lid, limit])
    }

    /// The newest messages that match, in reading order.
    pub fn messages(&self, me: Option<&str>, f: &MessageFilter) -> Result<Vec<Message>> {
        let conn = self.conn();
        let mut sql = format!("{SELECT_MESSAGE} WHERE 1=1");
        let mut args: Vec<Sql> = Vec::new();
        let mut filter = |clause: &str, value: Sql| {
            args.push(value);
            sql.push_str(" AND ");
            sql.push_str(&clause.replace('?', &format!("?{}", args.len())));
        };
        if let Some(v) = &f.chat_jid {
            filter("m.chat_jid = ?", v.clone().into());
        }
        if let Some(v) = &f.query {
            filter("m.text LIKE ? ESCAPE '\\'", like(v).into());
        }
        if let Some(v) = f.after {
            filter("m.timestamp >= ?", v.into());
        }
        if let Some(v) = f.before {
            filter("m.timestamp < ?", v.into());
        }
        if let Some(v) = f.before_n {
            filter(
                "(m.timestamp, m.n) < (SELECT b.timestamp, b.n FROM messages b WHERE b.n = ?)",
                v.into(),
            );
        }
        sql.push_str(&format!(
            " ORDER BY m.timestamp DESC, m.n DESC LIMIT {}",
            f.limit
        ));
        let mut found = select(&conn, me, &sql, params_from_iter(args))?;
        found.reverse();
        Ok(found)
    }

    pub fn get(&self, n: i64) -> Result<Message> {
        select(
            &self.conn(),
            None,
            &format!("{SELECT_MESSAGE} WHERE m.n = ?1"),
            [n],
        )?
        .pop()
        .with_context(|| format!("There is no message #{n}."))
    }

    pub fn number(&self, chat_jid: &str, id: &str) -> Result<i64> {
        Ok(self.conn().query_row(
            "SELECT n FROM messages WHERE chat_jid = ?1 AND id = ?2",
            [chat_jid, id],
            |r| r.get(0),
        )?)
    }

    /// Encoded protobuf of a stored message, for quoting and media downloads.
    pub fn proto(&self, n: i64) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT proto FROM messages WHERE n = ?1 AND deleted = 0",
                [n],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }

    /// Every name that `resolve` may match against.
    pub fn names(&self) -> Result<Vec<Name>> {
        Ok(self
            .conn()
            .prepare(
                "SELECT jid, name, 1 FROM chats WHERE is_group = 1 AND name <> ''
                 UNION SELECT jid, name, 1 FROM contacts WHERE name <> ''
                 UNION SELECT jid, push_name, 0 FROM contacts
                    WHERE push_name <> '' AND push_name IS NOT name",
            )?
            .query_map([], |r| {
                Ok(Name {
                    jid: r.get(0)?,
                    name: r.get(1)?,
                    trusted: r.get(2)?,
                })
            })?
            .collect::<Result<_, _>>()?)
    }

    pub fn counts(&self) -> Result<(i64, i64)> {
        Ok(self.conn().query_row(
            "SELECT (SELECT COUNT(*) FROM chats), (SELECT COUNT(*) FROM messages)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }
}

const SELECT_MESSAGE: &str = concat!(
    "SELECT m.id, m.chat_jid, COALESCE(NULLIF(c.name,''), ",
    name_of!("m.chat_jid"),
    ", ''), m.sender_jid, COALESCE(",
    name_of!("m.sender_jid"),
    ", ''), m.from_me, m.timestamp, m.kind, m.text,
     (SELECT q.n FROM messages q WHERE q.chat_jid = m.chat_jid AND q.id = m.quoted_id),
     m.edited, m.deleted, m.n, m.seq, m.media
     FROM messages m LEFT JOIN chats c ON c.jid = m.chat_jid"
);

fn select(
    conn: &Connection,
    me: Option<&str>,
    sql: &str,
    args: impl rusqlite::Params,
) -> Result<Vec<Message>> {
    let mut found: Vec<Message> = conn
        .prepare(sql)?
        .query_map(args, read_message)?
        .collect::<Result<_, _>>()?;
    for m in &mut found {
        m.reactions = reactions(conn, me, &m.chat_jid, &m.id)?;
        if let Some(text) = m.text.take() {
            m.text = Some(name_mentions(conn, me, &text)?);
        }
    }
    Ok(found)
}

fn read_message(r: &Row<'_>) -> rusqlite::Result<Message> {
    let chat_jid: String = r.get(1)?;
    let mut chat_name: String = r.get(2)?;
    let sender_jid: Option<String> = r.get(3)?;
    let mut sender_name: String = r.get(4)?;
    let from_me: bool = r.get(5)?;
    if chat_name.is_empty() {
        chat_name = user_part(&chat_jid);
    }
    if from_me {
        sender_name = "Me".into();
    } else if sender_name.is_empty() {
        sender_name = sender_jid.as_deref().map_or("Unknown".into(), user_part);
    }
    Ok(Message {
        n: r.get(12)?,
        seq: r.get(13)?,
        media: r.get(14)?,
        id: r.get(0)?,
        chat_jid,
        chat_name,
        sender_jid,
        sender_name,
        from_me,
        timestamp: r.get(6)?,
        kind: r.get(7)?,
        text: r.get(8)?,
        reply_to: r.get(9)?,
        edited: r.get(10)?,
        deleted: r.get(11)?,
        reactions: Vec::new(),
    })
}

fn person(conn: &Connection, me: Option<&str>, jid: &str) -> Result<Option<String>> {
    if me == Some(jid) {
        return Ok(Some("Me".into()));
    }
    Ok(conn
        .prepare_cached(concat!("SELECT ", name_of!("?1")))?
        .query_row([jid], |r| r.get(0))?)
}

fn reactions(
    conn: &Connection,
    me: Option<&str>,
    chat_jid: &str,
    id: &str,
) -> Result<Vec<(String, String)>> {
    let rows: Vec<(String, String)> = conn
        .prepare_cached(
            "SELECT emoji, sender_jid FROM reactions
             WHERE chat_jid = ?1 AND message_id = ?2 ORDER BY timestamp",
        )?
        .query_map([chat_jid, id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    rows.into_iter()
        .map(|(emoji, jid)| {
            let name = person(conn, me, &jid)?.unwrap_or_else(|| user_part(&jid));
            Ok((emoji, name))
        })
        .collect()
}

/// The numbers behind each `@` in a text, as WhatsApp writes mentions.
pub fn mentioned_numbers(text: &str) -> Vec<&str> {
    text.split('@')
        .skip(1)
        .map(|rest| &rest[..rest.bytes().take_while(u8::is_ascii_digit).count()])
        .filter(|digits| (7..=20).contains(&digits.len()))
        .collect()
}

/// `@160000000000001` -> `@Ann`
fn name_mentions(conn: &Connection, me: Option<&str>, text: &str) -> Result<String> {
    let mut numbers = mentioned_numbers(text);
    // Longest first, so that no number is replaced inside a longer one.
    numbers.sort_by_key(|n| std::cmp::Reverse(n.len()));
    let mut out = text.to_string();
    for number in numbers {
        let hidden = format!("{number}@lid");
        let mut jid = Writer(conn).canonical(&hidden)?;
        if jid == hidden && person(conn, me, &hidden)?.is_none() {
            jid = format!("{number}@s.whatsapp.net");
        }
        if let Some(name) = person(conn, me, &jid)? {
            out = out.replace(&format!("@{number}"), &format!("@{name}"));
        }
    }
    Ok(out)
}

/// Write operations, always inside a [`Store::batch`] transaction.
pub struct Writer<'a>(&'a Connection);

impl Writer<'_> {
    fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .0
            .prepare_cached("SELECT value FROM settings WHERE key = ?1")?
            .query_row([key], |r| r.get(0))
            .optional()?)
    }

    fn set(&self, key: &str, value: &str) -> Result<()> {
        self.0.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [key, value],
        )?;
        Ok(())
    }

    fn keep(&self) -> Result<Keep> {
        self.setting("keep")?
            .map_or(Ok(Keep::default()), |v| v.parse())
    }

    pub fn set_keep(&self, keep: &Keep) -> Result<()> {
        self.set("keep", &keep.to_string())
    }

    fn auto_media(&self) -> Result<AutoMedia> {
        Ok(match self.setting("media")?.as_deref() {
            Some("all") => AutoMedia::All,
            Some("selected") => AutoMedia::Selected,
            _ => AutoMedia::Off,
        })
    }

    pub fn set_auto_media(&self, mode: AutoMedia) -> Result<()> {
        self.set(
            "media",
            match mode {
                AutoMedia::Off => "off",
                AutoMedia::Selected => "selected",
                AutoMedia::All => "all",
            },
        )?;
        self.drop_unwanted_fetches()
    }

    pub fn set_media_chats(&self, jids: &[String]) -> Result<()> {
        self.0.execute("DELETE FROM media_chats", [])?;
        for jid in jids {
            self.0.execute(
                "INSERT OR IGNORE INTO media_chats (jid) VALUES (?1)",
                [self.canonical(jid)?],
            )?;
        }
        self.drop_unwanted_fetches()
    }

    fn drop_unwanted_fetches(&self) -> Result<()> {
        let keep = match self.auto_media()? {
            AutoMedia::All => return Ok(()),
            AutoMedia::Selected => "SELECT jid FROM media_chats",
            AutoMedia::Off => "SELECT NULL WHERE 0",
        };
        self.0.execute(
            &format!("UPDATE messages SET fetch = 0 WHERE fetch > 0 AND chat_jid NOT IN ({keep})"),
            [],
        )?;
        Ok(())
    }

    fn wants_media(&self, chat: &str, kind: &str) -> Result<bool> {
        if !matches!(kind, "image" | "video") {
            return Ok(false);
        }
        Ok(match self.auto_media()? {
            AutoMedia::Off => false,
            AutoMedia::All => true,
            AutoMedia::Selected => self
                .0
                .prepare_cached("SELECT 1 FROM media_chats WHERE jid = ?1")?
                .exists([chat])?,
        })
    }

    pub fn set_media_to(&self, target: &Target) -> Result<()> {
        self.set("media_to", &target.to_string())
    }

    /// Remembers where a file was saved. If its message was deleted in the
    /// meantime, the file goes straight to the trash.
    pub fn media(&self, n: i64, location: &str) -> Result<()> {
        let kept = self.0.execute(
            "UPDATE messages SET media = ?2, fetch = 0 WHERE n = ?1 AND deleted = 0",
            params![n, location],
        )?;
        if kept == 0 {
            self.0
                .execute("INSERT OR IGNORE INTO media_trash VALUES (?1)", [location])?;
        }
        Ok(())
    }

    pub fn canonical(&self, jid: &str) -> Result<String> {
        if !jid.ends_with("@lid") {
            return Ok(jid.to_string());
        }
        Ok(self
            .0
            .prepare_cached("SELECT pn FROM lid_map WHERE lid = ?1")?
            .query_row([jid], |r| r.get(0))
            .optional()?
            .unwrap_or_else(|| jid.to_string()))
    }

    /// Learns that two JIDs are the same person and moves anything stored
    /// under the hidden one to the phone-number one.
    pub fn map_lid(&self, lid: &str, pn: &str) -> Result<()> {
        if !lid.ends_with("@lid") || !pn.ends_with("@s.whatsapp.net") {
            return Ok(());
        }
        let changed = self
            .0
            .prepare_cached(
                "INSERT INTO lid_map (lid, pn) VALUES (?1, ?2)
                 ON CONFLICT (lid) DO UPDATE SET pn = excluded.pn WHERE pn <> excluded.pn",
            )?
            .execute([lid, pn])?;
        if changed == 0 {
            return Ok(());
        }
        for (table, column) in [
            ("messages", "chat_jid"),
            ("reactions", "chat_jid"),
            ("reactions", "sender_jid"),
            ("chats", "jid"),
            ("contacts", "jid"),
            ("media_chats", "jid"),
        ] {
            self.0.execute(
                &format!("UPDATE OR IGNORE {table} SET {column} = ?2 WHERE {column} = ?1"),
                [lid, pn],
            )?;
            // Whatever could not move already exists under the phone number.
            self.0
                .execute(&format!("DELETE FROM {table} WHERE {column} = ?1"), [lid])?;
        }
        self.0.execute(
            "UPDATE messages SET sender_jid = ?2 WHERE sender_jid = ?1",
            [lid, pn],
        )?;
        Ok(())
    }

    pub fn chat(&self, jid: &str, name: Option<&str>) -> Result<()> {
        let jid = self.canonical(jid)?;
        self.0
            .prepare_cached(
                "INSERT INTO chats (jid, name, is_group) VALUES (?1, ?2, ?3)
                 ON CONFLICT (jid) DO UPDATE SET name = COALESCE(excluded.name, name)",
            )?
            .execute(params![
                jid,
                name.filter(|n| !n.is_empty()),
                jid.ends_with("@g.us")
            ])?;
        Ok(())
    }

    pub fn contact(&self, jid: &str, name: Option<&str>, push_name: Option<&str>) -> Result<()> {
        let (name, push_name) = (
            name.filter(|n| !n.is_empty()),
            push_name.filter(|n| !n.is_empty()),
        );
        if name.is_none() && push_name.is_none() {
            return Ok(());
        }
        self.0
            .prepare_cached(
                "INSERT INTO contacts (jid, name, push_name) VALUES (?1, ?2, ?3)
                 ON CONFLICT (jid) DO UPDATE SET
                    name = COALESCE(excluded.name, name),
                    push_name = COALESCE(excluded.push_name, push_name)",
            )?
            .execute(params![self.canonical(jid)?, name, push_name])?;
        Ok(())
    }

    /// Stores a message once. A redelivery never undoes an edit or deletion.
    pub fn message(&self, m: &NewMessage) -> Result<()> {
        self.chat(&m.chat_jid, None)?;
        if self.keep()?.cutoff()?.is_some_and(|c| m.timestamp < c) {
            return Ok(());
        }
        let chat = self.canonical(&m.chat_jid)?;
        let fetch = if self.wants_media(&chat, &m.kind)? {
            FETCH_TRIES
        } else {
            0
        };
        let sender = m
            .sender_jid
            .as_deref()
            .map(|s| self.canonical(s))
            .transpose()?;
        self.0
            .prepare_cached(
                "INSERT INTO messages
                    (chat_jid, id, sender_jid, from_me, timestamp, kind, text, quoted_id, proto, fetch)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT (chat_jid, id) DO UPDATE SET
                    sender_jid = COALESCE(sender_jid, excluded.sender_jid)",
            )?
            .execute(params![
                chat,
                m.id,
                sender,
                m.from_me,
                m.timestamp,
                m.kind,
                m.text,
                m.quoted_id,
                m.proto,
                fetch
            ])?;
        Ok(())
    }

    /// An empty emoji removes the sender's reaction, as in the protocol.
    pub fn reaction(&self, chat: &str, id: &str, sender: &str, emoji: &str, ts: i64) -> Result<()> {
        let (chat, sender) = (self.canonical(chat)?, self.canonical(sender)?);
        if emoji.is_empty() {
            self.0.execute(
                "DELETE FROM reactions WHERE chat_jid = ?1 AND message_id = ?2 AND sender_jid = ?3",
                [&chat, id, &sender],
            )?;
        } else {
            self.0
                .prepare_cached(
                    "INSERT INTO reactions (chat_jid, message_id, sender_jid, emoji, timestamp)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT DO UPDATE SET emoji = excluded.emoji, timestamp = excluded.timestamp
                     WHERE excluded.timestamp >= timestamp",
                )?
                .execute(params![chat, id, sender, emoji, ts])?;
        }
        Ok(())
    }

    /// Applies an edit, but only when it comes from the original author.
    pub fn edit(
        &self,
        chat: &str,
        id: &str,
        sender: Option<&str>,
        from_me: bool,
        text: &str,
    ) -> Result<bool> {
        let sender = sender.map(|s| self.canonical(s)).transpose()?;
        Ok(self.0.execute(
            "UPDATE messages SET text = ?5, edited = 1
             WHERE chat_jid = ?1 AND id = ?2 AND deleted = 0
               AND from_me = ?4 AND (from_me = 1 OR sender_jid = ?3)",
            params![self.canonical(chat)?, id, sender, from_me, text],
        )? > 0)
    }

    /// Applies "delete for everyone" from the original author and drops the
    /// content from disk.
    pub fn revoke(
        &self,
        chat: &str,
        id: &str,
        sender: Option<&str>,
        from_me: bool,
    ) -> Result<bool> {
        let sender = sender.map(|s| self.canonical(s)).transpose()?;
        Ok(self.0.execute(
            "UPDATE messages SET deleted = 1, text = NULL, proto = NULL, media = NULL, fetch = 0
             WHERE chat_jid = ?1 AND id = ?2
               AND from_me = ?4 AND (from_me = 1 OR sender_jid = ?3)",
            params![self.canonical(chat)?, id, sender, from_me],
        )? > 0)
    }
}

#[cfg(test)]
impl Store {
    /// For tests with fixed dates, which would otherwise be forgotten.
    pub fn forever(path: &Path) -> Self {
        let store = Self::open(path).unwrap();
        store.batch(|w| w.set_keep(&Keep(None))).unwrap();
        store
    }

    pub fn find(&self, chat: &str, id: &str) -> Message {
        let sql = format!("{SELECT_MESSAGE} WHERE m.chat_jid = ?1 AND m.id = ?2");
        select(&self.conn(), None, &sql, [chat, id])
            .unwrap()
            .pop()
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANN: &str = "31600000001@s.whatsapp.net";
    const BOB: &str = "31600000002@s.whatsapp.net";
    const ME: &str = "31600000009@s.whatsapp.net";
    const ME_LID: &str = "160000000000009@lid";
    const GROUP: &str = "120363000000000001@g.us";

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::forever(&dir.path().join("t.db"));
        (dir, store)
    }

    fn msg(chat: &str, id: &str, sender: &str, ts: i64, text: &str) -> NewMessage {
        NewMessage {
            chat_jid: chat.into(),
            id: id.into(),
            sender_jid: Some(sender.into()),
            from_me: sender == ME,
            timestamp: ts,
            kind: "text".into(),
            text: Some(text.into()),
            ..Default::default()
        }
    }

    fn all(limit: u32) -> MessageFilter {
        MessageFilter {
            limit,
            ..Default::default()
        }
    }

    fn ids(found: Vec<Message>) -> Vec<String> {
        found.into_iter().map(|m| m.id).collect()
    }

    #[test]
    fn group_messages_keep_their_real_sender() {
        let (_d, s) = store();
        s.batch(|w| {
            w.chat(GROUP, Some("Book club 📚"))?;
            w.contact(ANN, Some("Ann"), None)?;
            w.contact(BOB, None, Some("bobby"))?;
            w.message(&msg(GROUP, "1", ANN, 10, "hi"))?;
            w.message(&msg(GROUP, "2", BOB, 20, "hello"))
        })
        .unwrap();
        let got = s.messages(None, &all(10)).unwrap();
        let names: Vec<_> = got.iter().map(|m| m.sender_name.as_str()).collect();
        assert_eq!(names, ["Ann", "bobby"]);
        assert_eq!(got[0].chat_name, "Book club 📚");
    }

    #[test]
    fn chats_are_found_by_name_and_sorted_by_activity() {
        let (_d, s) = store();
        s.batch(|w| {
            w.chat(GROUP, Some("Book club 📚"))?;
            w.contact(ANN, Some("Ann"), None)?;
            w.message(&msg(GROUP, "1", ANN, 10, "old"))?;
            w.message(&msg(ANN, "2", ANN, 20, "new"))
        })
        .unwrap();
        let names = |q| -> Vec<String> {
            let found = s.chats(None, q, 10).unwrap();
            found.into_iter().map(|m| m.chat_name).collect()
        };
        assert_eq!(names(None), ["Ann", "Book club 📚"]);
        assert_eq!(names(Some("book")), ["Book club 📚"]);
        assert!(names(Some("%")).is_empty());
    }

    #[test]
    fn learning_a_lid_merges_the_two_chats() {
        let (_d, s) = store();
        let lid = "160000000000001@lid";
        s.batch(|w| {
            w.message(&msg(lid, "1", lid, 10, "hidden"))?;
            w.reaction(lid, "1", lid, "👍", 11)?;
            w.message(&msg(ANN, "2", ANN, 20, "visible"))?;
            w.map_lid(lid, ANN)?;
            w.message(&msg(lid, "3", lid, 30, "later"))
        })
        .unwrap();
        assert_eq!(s.chats(None, None, 10).unwrap().len(), 1);
        let got = s.messages(None, &all(10)).unwrap();
        assert_eq!(got.len(), 3);
        for m in &got {
            assert_eq!(
                (m.chat_jid.as_str(), m.sender_jid.as_deref()),
                (ANN, Some(ANN))
            );
        }
        assert_eq!(got[0].reactions[0].0, "👍");
    }

    #[test]
    fn mentions_are_shown_as_names() {
        let (_d, s) = store();
        s.batch(|w| {
            w.map_lid(ME_LID, ME)?;
            w.contact(ANN, Some("Ann"), None)?;
            w.message(&msg(
                GROUP,
                "1",
                BOB,
                10,
                "@160000000000009 ask @31600000001 or @31699999999, mail a@b.nl",
            ))
        })
        .unwrap();
        let got = s.messages(Some(ME), &all(1)).unwrap();
        assert_eq!(
            got[0].text.as_deref(),
            Some("@Me ask @Ann or @31699999999, mail a@b.nl")
        );
    }

    #[test]
    fn waiting_skips_what_you_answered_or_reacted_to() {
        let (_d, s) = store();
        let cat = "31600000003@s.whatsapp.net";
        s.batch(|w| {
            w.map_lid(ME_LID, ME)?;
            w.message(&msg(ANN, "open", ANN, 10, "coming?"))?;
            w.message(&msg(BOB, "paid", BOB, 20, "please pay"))?;
            w.reaction(BOB, "paid", ME, "👍", 21)?;
            w.message(&msg(cat, "q", cat, 30, "hi"))?;
            w.message(&msg(cat, "a", ME, 31, "hello"))?;
            w.message(&msg(GROUP, "old", ANN, 40, "@160000000000009 which time?"))?;
            w.message(&msg(GROUP, "mine", ME, 41, "seven works"))?;
            w.message(&msg(GROUP, "chatter", BOB, 42, "nice"))?;
            w.message(&NewMessage {
                quoted_id: Some("mine".into()),
                ..msg(GROUP, "reply", ANN, 43, "great idea")
            })
        })
        .unwrap();
        assert_eq!(ids(s.waiting(ME, 10).unwrap()), ["reply", "open"]);
    }

    #[test]
    fn reactions_can_be_replaced_and_removed() {
        let (_d, s) = store();
        s.batch(|w| {
            w.message(&msg(ANN, "1", ANN, 10, "hi"))?;
            w.reaction(ANN, "1", BOB, "👍", 11)?;
            w.reaction(ANN, "1", BOB, "🎉", 12)
        })
        .unwrap();
        assert_eq!(
            s.find(ANN, "1").reactions,
            [("🎉".to_string(), "31600000002".to_string())]
        );
        s.batch(|w| w.reaction(ANN, "1", BOB, "", 13)).unwrap();
        assert!(s.find(ANN, "1").reactions.is_empty());
    }

    #[test]
    fn only_the_author_can_edit_or_delete() {
        let (_d, s) = store();
        s.batch(|w| {
            let mut m = msg(GROUP, "1", ANN, 10, "original");
            m.proto = Some(vec![1]);
            w.message(&m)?;
            assert!(!w.edit(GROUP, "1", Some(BOB), false, "forged")?);
            assert!(!w.revoke(GROUP, "1", Some(BOB), false)?);
            assert!(w.edit(GROUP, "1", Some(ANN), false, "fixed")?);
            // A redelivered original must not undo the edit.
            w.message(&m)
        })
        .unwrap();
        let m = s.find(GROUP, "1");
        assert_eq!((m.text.as_deref(), m.edited), (Some("fixed"), true));
        s.batch(|w| w.revoke(GROUP, "1", Some(ANN), false).map(drop))
            .unwrap();
        let m = s.find(GROUP, "1");
        assert!(m.deleted && m.text.is_none());
        assert!(s.proto(m.n).unwrap().is_none());
    }

    #[test]
    fn message_filters_combine() {
        let (_d, s) = store();
        s.batch(|w| {
            w.message(&msg(GROUP, "1", ANN, 10, "100% sure"))?;
            w.message(&msg(GROUP, "2", BOB, 20, "1000 sure"))?;
            w.message(&msg(ANN, "3", ANN, 30, "sure"))
        })
        .unwrap();
        let find = |f| ids(s.messages(None, &f).unwrap());
        let last = s.find(ANN, "3").n;
        assert_eq!(find(all(2)), ["2", "3"]);
        assert_eq!(
            find(MessageFilter {
                query: Some("100%".into()),
                ..all(9)
            }),
            ["1"]
        );
        assert_eq!(
            find(MessageFilter {
                after: Some(20),
                before: Some(30),
                ..all(9)
            }),
            ["2"]
        );
        assert_eq!(
            find(MessageFilter {
                before_n: Some(last),
                ..all(1)
            }),
            ["2"]
        );
    }

    #[test]
    fn periods_are_read_and_written() {
        assert_eq!(Keep::default().to_string(), "1 month");
        for (given, stored) in [
            ("2 weeks", "2 weeks"),
            ("1months", "1 month"),
            ("Forever", "forever"),
        ] {
            assert_eq!(given.parse::<Keep>().unwrap().to_string(), stored);
        }
        for bad in ["", "0 days", "month", "3 hours", "-1 week", "99999 years"] {
            assert!(bad.parse::<Keep>().is_err(), "{bad}");
        }
    }

    #[test]
    fn old_messages_are_forgotten() {
        let (_d, s) = store();
        let now = jiff::Timestamp::now().as_second();
        let days = |d: i64| now - d * 86_400;
        s.batch(|w| {
            w.message(&msg(ANN, "old", ANN, days(40), "old"))?;
            w.reaction(ANN, "old", BOB, "👍", now)?;
            w.message(&msg(ANN, "recent", ANN, days(20), "recent"))?;
            w.message(&msg(ANN, "new", ANN, now, "new"))
        })
        .unwrap();
        let last = s.find(ANN, "new").n;
        assert_eq!(s.forget().unwrap(), 0, "kept forever");
        s.batch(|w| w.set_keep(&Keep::default())).unwrap();
        assert_eq!(s.forget().unwrap(), 1);
        assert_eq!(ids(s.messages(None, &all(9)).unwrap()), ["recent", "new"]);
        s.batch(|w| {
            // Late history must not bring it back, and numbers are not reused.
            w.message(&msg(ANN, "old", ANN, days(40), "old"))?;
            w.set_keep(&"1 day".parse()?)
        })
        .unwrap();
        s.forget().unwrap();
        assert_eq!(ids(s.messages(None, &all(9)).unwrap()), ["new"]);
        s.batch(|w| w.message(&msg(ANN, "next", ANN, now, "next")))
            .unwrap();
        assert!(s.find(ANN, "next").n > last);
    }

    #[test]
    fn the_feed_repeats_a_message_when_it_changes() {
        let (_d, s) = store();
        s.batch(|w| {
            w.message(&msg(ANN, "1", ANN, 10, "one"))?;
            w.message(&msg(ANN, "2", ANN, 20, "two"))
        })
        .unwrap();
        let first = s.feed(None, 0, 1).unwrap();
        assert_eq!(first[0].id, "1");
        let rest = s.feed(None, first[0].seq, 9).unwrap();
        assert_eq!(rest[0].id, "2");
        let seen = rest[0].seq;
        s.batch(|w| w.message(&msg(ANN, "2", ANN, 20, "two")))
            .unwrap();
        assert!(s.feed(None, seen, 9).unwrap().is_empty(), "redelivery");
        s.batch(|w| w.reaction(ANN, "1", BOB, "👍", 30)).unwrap();
        let changed = s.feed(None, seen, 9).unwrap();
        assert_eq!((changed.len(), changed[0].id.as_str()), (1, "1"));
        let seen = changed[0].seq;
        s.batch(|w| w.revoke(ANN, "2", Some(ANN), false).map(drop))
            .unwrap();
        assert!(s.feed(None, seen, 9).unwrap()[0].deleted);
    }

    #[test]
    fn media_is_fetched_only_where_wanted() {
        let (_d, s) = store();
        let image = |chat: &str, id: &str| NewMessage {
            kind: "image".into(),
            ..msg(chat, id, ANN, 10, "")
        };
        s.batch(|w| w.message(&image(ANN, "off"))).unwrap();
        assert!(s.next_fetch().unwrap().is_none(), "off by default");
        s.batch(|w| {
            w.set_auto_media(AutoMedia::Selected)?;
            w.set_media_chats(&[GROUP.into()])?;
            w.message(&image(ANN, "other"))?;
            w.message(&msg(GROUP, "text", ANN, 10, "hi"))?;
            w.message(&image(GROUP, "wanted"))
        })
        .unwrap();
        let n = s.find(GROUP, "wanted").n;
        for _ in 0..FETCH_TRIES {
            assert_eq!(s.next_fetch().unwrap(), Some(n));
            s.fetch_failed(n).unwrap();
        }
        assert!(s.next_fetch().unwrap().is_none(), "gives up");
        s.batch(|w| {
            w.set_auto_media(AutoMedia::All)?;
            w.message(&image(ANN, "all"))
        })
        .unwrap();
        assert!(s.next_fetch().unwrap().is_some());
        s.batch(|w| w.set_auto_media(AutoMedia::Off)).unwrap();
        assert!(s.next_fetch().unwrap().is_none(), "switching off cancels");
    }

    #[test]
    fn files_of_forgotten_messages_go_to_the_trash() {
        let (_d, s) = store();
        s.batch(|w| {
            for id in ["1", "2", "3"] {
                w.message(&msg(ANN, id, ANN, 10, "x"))?;
            }
            Ok(())
        })
        .unwrap();
        let n = |id: &str| s.find(ANN, id).n;
        let (one, two, three) = (n("1"), n("2"), n("3"));
        s.batch(|w| {
            w.media(one, "/a/1.jpg")?;
            w.media(two, "s3://b/2.jpg")?;
            w.revoke(ANN, "3", Some(ANN), false)?;
            // Finished downloading just after the message was deleted.
            w.media(three, "/a/3.jpg")
        })
        .unwrap();
        let empty = || {
            let mut all = Vec::new();
            while let Some(location) = s.next_trash().unwrap() {
                s.trash_removed(&location).unwrap();
                all.push(location);
            }
            all
        };
        assert_eq!(empty(), ["/a/3.jpg"]);
        s.batch(|w| w.revoke(ANN, "1", Some(ANN), false).map(drop))
            .unwrap();
        assert_eq!(empty(), ["/a/1.jpg"]);
        s.batch(|w| w.set_keep(&Keep::default())).unwrap();
        s.forget().unwrap();
        assert_eq!(empty(), ["s3://b/2.jpg"]);
    }

    #[test]
    fn a_chat_keeps_its_folder_when_renamed() {
        let (_d, s) = store();
        s.batch(|w| w.chat(GROUP, Some("Trip"))).unwrap();
        let first = s.folder(GROUP, "Trip").unwrap();
        assert_eq!(first, "Trip-120363000000000001");
        assert_eq!(s.folder(GROUP, "Holiday").unwrap(), first);
    }
}
