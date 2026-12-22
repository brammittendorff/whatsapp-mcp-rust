//! Turns WhatsApp protobuf messages into rows for the local archive.

use anyhow::Result;
use whatsapp_rust::Jid;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::proto_helpers::MessageExt;
use whatsapp_rust::waproto::{codec, whatsapp as wa};

use crate::store::{NewMessage, Writer};

/// Who sent a message where, already stripped of device numbers.
#[derive(Clone)]
pub struct Envelope {
    pub chat: String,
    pub id: String,
    pub sender: Option<String>,
    pub from_me: bool,
    pub timestamp: i64,
}

/// Status updates, channels and broadcast lists are not conversations.
pub fn is_conversation(chat: &str) -> bool {
    ["@s.whatsapp.net", "@g.us", "@lid"]
        .iter()
        .any(|s| chat.ends_with(s))
}

/// `31612345678:12@s.whatsapp.net` -> `31612345678@s.whatsapp.net`
pub fn plain(jid: &str) -> String {
    jid.parse::<Jid>()
        .map(|j| j.to_non_ad_string())
        .unwrap_or_else(|_| jid.to_string())
}

/// Kind and readable text of a message, or `None` for protocol noise.
fn describe(m: &wa::Message) -> Option<(&'static str, Option<String>)> {
    let caption = || m.get_caption().map(str::to_string);
    if let Some(text) = m.text_content() {
        return Some(("text", Some(text.to_string())));
    }
    if m.image_message.is_set() {
        return Some(("image", caption()));
    }
    if m.video_message.is_set() || m.ptv_message.is_set() {
        return Some(("video", caption()));
    }
    if let Some(a) = m.audio_message.as_option() {
        let kind = if a.ptt == Some(true) {
            "voice"
        } else {
            "audio"
        };
        return Some((kind, None));
    }
    if let Some(d) = m.document_message.as_option() {
        let text = [d.file_name.clone(), caption()];
        let text: Vec<_> = text.into_iter().flatten().collect();
        return Some(("document", (!text.is_empty()).then(|| text.join("\n"))));
    }
    if m.sticker_message.is_set() {
        return Some(("sticker", None));
    }
    if let Some(l) = m.location_message.as_option() {
        let place = [l.name.clone(), l.address.clone()];
        let mut text: Vec<_> = place.into_iter().flatten().collect();
        if let (Some(lat), Some(lon)) = (l.degrees_latitude, l.degrees_longitude) {
            text.push(format!("{lat},{lon}"));
        }
        return Some(("location", Some(text.join("\n"))));
    }
    if let Some(c) = m.contact_message.as_option() {
        return Some(("contact", c.display_name.clone()));
    }
    let poll = [
        &m.poll_creation_message,
        &m.poll_creation_message_v2,
        &m.poll_creation_message_v3,
    ];
    if let Some(p) = poll.into_iter().find_map(|p| p.as_option()) {
        let mut text = vec![p.name.clone().unwrap_or_default()];
        text.extend(
            p.options
                .iter()
                .filter_map(|o| Some(format!("- {}", o.option_name.as_ref()?))),
        );
        return Some(("poll", Some(text.join("\n"))));
    }
    None
}

fn quoted_id(m: &wa::Message) -> Option<String> {
    let contexts = [
        m.extended_text_message.as_option().map(|x| &x.context_info),
        m.image_message.as_option().map(|x| &x.context_info),
        m.video_message.as_option().map(|x| &x.context_info),
        m.audio_message.as_option().map(|x| &x.context_info),
        m.document_message.as_option().map(|x| &x.context_info),
        m.sticker_message.as_option().map(|x| &x.context_info),
    ];
    contexts
        .into_iter()
        .flatten()
        .find_map(|c| c.as_option()?.stanza_id.clone())
}

pub fn message(w: &Writer<'_>, e: &Envelope, message: &wa::Message) -> Result<()> {
    if !is_conversation(&e.chat) {
        return Ok(());
    }
    // Never archive content that was meant to be seen once.
    if message.is_view_once() {
        return w.message(&row(e, "view_once", None));
    }
    let m = message.get_base_message();
    let sender = e.sender.as_deref();

    if let Some(r) = m.reaction_message.as_option() {
        if let (Some(target), Some(sender)) =
            (r.key.as_option().and_then(|k| k.id.as_deref()), sender)
        {
            w.reaction(
                &e.chat,
                target,
                sender,
                r.text.as_deref().unwrap_or(""),
                e.timestamp,
            )?;
        }
        return Ok(());
    }
    if let Some(p) = m.protocol_message.as_option() {
        use wa::message::protocol_message::Type;
        let Some(target) = p.key.as_option().and_then(|k| k.id.as_deref()) else {
            return Ok(());
        };
        match p.r#type {
            Some(Type::REVOKE) => {
                w.revoke(&e.chat, target, sender, e.from_me)?;
            }
            Some(Type::MESSAGE_EDIT) => {
                let edited = p.edited_message.as_option().map(|m| m.get_base_message());
                if let Some((_, Some(text))) = edited.and_then(describe) {
                    w.edit(&e.chat, target, sender, e.from_me, &text)?;
                }
            }
            _ => {}
        }
        return Ok(());
    }
    if let Some((kind, text)) = describe(m) {
        w.message(&NewMessage {
            quoted_id: quoted_id(m),
            proto: Some(codec::message_to_vec(m)),
            ..row(e, kind, text)
        })?;
    }
    Ok(())
}

fn row(e: &Envelope, kind: &str, text: Option<String>) -> NewMessage {
    NewMessage {
        chat_jid: e.chat.clone(),
        id: e.id.clone(),
        sender_jid: e.sender.clone(),
        from_me: e.from_me,
        timestamp: e.timestamp,
        kind: kind.into(),
        text,
        ..Default::default()
    }
}

/// Stores one live message, learning names and hidden-number pairs from it.
pub fn live(w: &Writer<'_>, inbound: &InboundMessage) -> Result<()> {
    let info = &inbound.info;
    let source = &info.source;
    let sender = source.sender.to_non_ad_string();
    let chat = source.chat.to_non_ad_string();
    if let Some(alt) = &source.sender_alt {
        pair(w, &sender, &alt.to_non_ad_string())?;
    }
    if let Some(alt) = &source.recipient_alt {
        pair(w, &chat, &alt.to_non_ad_string())?;
    }
    if !source.is_from_me {
        w.contact(&sender, None, Some(info.push_name.as_str()))?;
    }
    let envelope = Envelope {
        chat,
        id: info.id.to_string(),
        sender: Some(sender),
        from_me: source.is_from_me,
        timestamp: info.timestamp.as_secs(),
    };
    message(w, &envelope, &inbound.message)
}

/// Records a LID/phone pair regardless of the order it is given in.
pub fn pair(w: &Writer<'_>, a: &str, b: &str) -> Result<()> {
    if a.ends_with("@lid") {
        w.map_lid(a, b)
    } else {
        w.map_lid(b, a)
    }
}

/// Stores the non-conversation part of a history chunk: number pairs first,
/// so that later rows land under the right JID.
pub fn history_people(w: &Writer<'_>, h: &wa::HistorySync) -> Result<()> {
    for m in &h.phone_number_to_lid_mappings {
        if let (Some(pn), Some(lid)) = (&m.pn_jid, &m.lid_jid) {
            w.map_lid(&plain(lid), &plain(pn))?;
        }
    }
    for p in &h.pushnames {
        // The server sends "-" for contacts without a name.
        if let (Some(id), Some(name)) = (&p.id, p.pushname.as_deref().filter(|n| *n != "-")) {
            w.contact(&plain(id), None, Some(name))?;
        }
    }
    Ok(())
}

pub fn history_chat(w: &Writer<'_>, c: &wa::Conversation, me: Option<&str>) -> Result<()> {
    let chat = plain(&c.id);
    if !is_conversation(&chat) {
        return Ok(());
    }
    if chat.ends_with("@g.us") {
        w.chat(&chat, c.name.as_deref())?;
    } else {
        w.contact(&chat, c.name.as_deref(), None)?;
    }
    // History comes newest first; store it in the order it was written.
    for entry in c
        .messages
        .iter()
        .rev()
        .filter_map(|m| m.message.as_option())
    {
        history_message(w, &chat, entry, me)?;
    }
    Ok(())
}

fn history_message(
    w: &Writer<'_>,
    chat: &str,
    m: &wa::WebMessageInfo,
    me: Option<&str>,
) -> Result<()> {
    let Some(key) = m.key.as_option() else {
        return Ok(());
    };
    let Some(id) = key.id.clone() else {
        return Ok(());
    };
    let from_me = key.from_me == Some(true);
    let participant = m.participant.as_deref().or(key.participant.as_deref());
    let sender = if from_me {
        me.map(str::to_string)
    } else if let Some(p) = participant.filter(|p| !p.is_empty()) {
        Some(plain(p))
    } else if chat.ends_with("@g.us") {
        // Unknown is honest; the group itself never sends messages.
        None
    } else {
        Some(chat.to_string())
    };
    if let (false, Some(sender)) = (from_me, &sender) {
        w.contact(sender, None, m.push_name.as_deref())?;
    }
    let timestamp = m.message_timestamp.unwrap_or(0) as i64;
    let envelope = Envelope {
        chat: chat.to_string(),
        id: id.clone(),
        sender,
        from_me,
        timestamp,
    };
    if let Some(body) = m.message.as_option() {
        message(w, &envelope, body)?;
    }
    for r in &m.reactions {
        let Some(rk) = r.key.as_option() else {
            continue;
        };
        let by = if rk.from_me == Some(true) {
            me.map(str::to_string)
        } else {
            rk.participant
                .as_deref()
                .filter(|p| !p.is_empty())
                .map(plain)
                .or_else(|| (!chat.ends_with("@g.us")).then(|| chat.to_string()))
        };
        if let (Some(by), Some(emoji)) = (by, &r.text) {
            let ts = r.sender_timestamp_ms.map_or(timestamp, |ms| ms / 1000);
            w.reaction(chat, &id, &by, emoji, ts)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{MessageFilter, Store};
    use whatsapp_rust::wacore::proto_helpers::MessageBuilderExt;
    use whatsapp_rust::waproto::protobuf::MessageField;

    const ANN: &str = "31600000001@s.whatsapp.net";
    const ME: &str = "31600000009@s.whatsapp.net";
    const GROUP: &str = "120363000000000001@g.us";

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::forever(&dir.path().join("t.db"));
        (dir, store)
    }

    fn env(id: &str, sender: &str) -> Envelope {
        Envelope {
            chat: GROUP.into(),
            id: id.into(),
            sender: Some(sender.into()),
            from_me: sender == ME,
            timestamp: 100,
        }
    }

    fn key(id: &str, participant: Option<&str>, from_me: bool) -> MessageField<wa::MessageKey> {
        let mut k = wa::MessageKey::default();
        k.id = Some(id.into());
        k.remote_jid = Some(GROUP.into());
        k.participant = participant.map(Into::into);
        k.from_me = Some(from_me);
        MessageField::some(k)
    }

    #[test]
    fn device_numbers_are_removed() {
        assert_eq!(plain("31600000001:12@s.whatsapp.net"), ANN);
        assert_eq!(plain(GROUP), GROUP);
    }

    #[test]
    fn reaction_is_attached_to_its_message() {
        let (_d, s) = store();
        let mut reaction = wa::message::ReactionMessage::default();
        reaction.key = key("1", None, false);
        reaction.text = Some("👍".into());
        let mut m = wa::Message::default();
        m.reaction_message = MessageField::some(reaction);
        s.batch(|w| {
            message(w, &env("1", ANN), &wa::Message::text("lunch?"))?;
            message(w, &env("2", ME), &m)
        })
        .unwrap();
        let all = s
            .messages(
                None,
                &MessageFilter {
                    limit: 10,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].reactions[0].0, "👍");
    }

    #[test]
    fn revoke_removes_the_content() {
        let (_d, s) = store();
        let mut p = wa::message::ProtocolMessage::default();
        p.key = key("1", None, false);
        p.r#type = Some(wa::message::protocol_message::Type::REVOKE);
        let mut m = wa::Message::default();
        m.protocol_message = MessageField::some(p);
        s.batch(|w| {
            message(w, &env("1", ANN), &wa::Message::text("oops"))?;
            message(w, &env("2", ANN), &m)
        })
        .unwrap();
        let got = s.find(GROUP, "1");
        assert!(got.deleted && got.text.is_none());
    }

    #[test]
    fn view_once_content_is_not_archived() {
        let (_d, s) = store();
        let mut image = wa::message::ImageMessage::default();
        image.view_once = Some(true);
        image.caption = Some("secret".into());
        let mut m = wa::Message::default();
        m.image_message = MessageField::some(image);
        s.batch(|w| message(w, &env("1", ANN), &m)).unwrap();
        let got = s.find(GROUP, "1");
        assert_eq!(
            (got.kind.as_str(), got.text.as_deref()),
            ("view_once", None)
        );
        assert!(s.proto(got.n).unwrap().is_none());
    }

    #[test]
    fn status_updates_are_ignored() {
        let (_d, s) = store();
        let e = Envelope {
            chat: "status@broadcast".into(),
            ..env("1", ANN)
        };
        s.batch(|w| message(w, &e, &wa::Message::text("story")))
            .unwrap();
        assert_eq!(s.counts().unwrap(), (0, 0));
    }

    #[test]
    fn history_resolves_senders_and_reactions() {
        let (_d, s) = store();
        let lid = "160000000000001@lid";
        let mut people = wa::HistorySync::default();
        let mut mapping = wa::PhoneNumberToLIDMapping::default();
        mapping.pn_jid = Some(ANN.into());
        mapping.lid_jid = Some(lid.into());
        people.phone_number_to_lid_mappings.push(mapping);
        let mut push = wa::Pushname::default();
        push.id = Some(ANN.into());
        push.pushname = Some("Ann".into());
        people.pushnames.push(push);

        let mut info = wa::WebMessageInfo::default();
        info.key = key("1", Some(lid), false);
        info.message = MessageField::some(wa::Message::text("what about the which time?"));
        info.message_timestamp = Some(100);
        let mut reaction = wa::Reaction::default();
        reaction.key = key("9", None, true);
        reaction.text = Some("🛷".into());
        info.reactions.push(reaction);
        let mut entry = wa::HistorySyncMsg::default();
        entry.message = MessageField::some(info);
        let mut chat = wa::Conversation::default();
        chat.id = GROUP.into();
        chat.name = Some("Book club".into());
        chat.messages.push(entry);

        s.batch(|w| {
            history_people(w, &people)?;
            history_chat(w, &chat, Some(ME))
        })
        .unwrap();
        let got = s.find(GROUP, "1");
        assert_eq!(got.sender_name, "Ann");
        assert_eq!(got.sender_jid.as_deref(), Some(ANN));
        assert_eq!(got.chat_name, "Book club");
        assert_eq!(got.reactions[0].0, "🛷");
    }
}
