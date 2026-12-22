//! What is kept, for how long, and which media is stored automatically.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::mcp::resolve;
use crate::media::Target;
use crate::store::{AutoMedia, Keep};
use crate::wa::WhatsApp;

#[derive(Debug, Serialize, ToSchema)]
pub struct Chat {
    pub address: String,
    pub name: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Settings {
    /// How long messages and media are kept.
    #[schema(example = "1 month")]
    pub keep: String,
    /// Which images and videos are stored automatically.
    pub media: AutoMedia,
    /// Where media is saved, with a subfolder per person or group: `default`,
    /// a folder, or `s3://bucket/prefix`.
    pub media_to: String,
    /// The groups and people used when `media` is `selected`.
    pub media_chats: Vec<Chat>,
}

/// Fields that are left out stay as they are.
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Change {
    /// Such as `2 weeks`, `3 months` or `forever`. A shorter period deletes
    /// older messages immediately.
    #[schema(example = "1 month")]
    pub keep: Option<String>,
    pub media: Option<AutoMedia>,
    /// `default`, a full path, or `s3://bucket/prefix`. Files that were saved
    /// before stay where they are.
    #[schema(example = "/home/me/WhatsApp")]
    pub media_to: Option<String>,
    /// Exact names, phone numbers or addresses. Replaces the current list.
    #[schema(example = json!(["Family", "+31612345678"]))]
    pub media_chats: Option<Vec<String>>,
}

pub fn get(app: &WhatsApp) -> Result<Settings> {
    Ok(Settings {
        keep: app.store.keep()?.to_string(),
        media: app.store.auto_media()?,
        media_to: app.store.media_to()?.to_string(),
        media_chats: app
            .store
            .media_chats()?
            .into_iter()
            .map(|(address, name)| Chat { address, name })
            .collect(),
    })
}

pub async fn change(app: &WhatsApp, change: Change) -> Result<Settings> {
    // Check everything first, so that a mistake changes nothing.
    let keep = change.keep.map(|k| k.parse::<Keep>()).transpose()?;
    let chats = change
        .media_chats
        .map(|all| {
            all.iter()
                .map(|c| resolve(&app.store, c, true))
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?;
    if change.media == Some(AutoMedia::Selected)
        && chats
            .as_ref()
            .map_or(app.store.media_chats()?.len(), Vec::len)
            == 0
    {
        bail!("Choose at least one group or person in media_chats.");
    }
    let target = change.media_to.map(|t| t.parse::<Target>()).transpose()?;
    if let Some(target) = &target {
        app.check_target(target).await?;
    }
    app.store.batch(|w| {
        if let Some(target) = &target {
            w.set_media_to(target)?;
        }
        if let Some(keep) = &keep {
            w.set_keep(keep)?;
        }
        if let Some(chats) = &chats {
            w.set_media_chats(chats)?;
        }
        if let Some(mode) = change.media {
            w.set_auto_media(mode)?;
        }
        Ok(())
    })?;
    if keep.is_some() {
        app.store.forget()?;
    }
    get(app)
}
