//! Where downloaded media is saved: a folder on this machine or an S3 bucket.
//! Both get one subfolder per person or group.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::{ObjectStoreExt, path::Path as Key};

const S3: &str = "s3://";
const EXAMPLE: &str = if cfg!(windows) {
    r"C:\Users\me\WhatsApp"
} else {
    "/home/me/WhatsApp"
};

/// The destination chosen in the settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The `media` folder inside the data folder.
    Default,
    Folder(PathBuf),
    S3 {
        bucket: String,
        prefix: String,
    },
}

/// Saving failed, as opposed to getting the file from WhatsApp.
#[derive(Debug)]
pub struct NotSaved(pub String);

impl fmt::Display for NotSaved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotSaved {}

impl FromStr for Target {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let s = s.trim();
        if s == "default" {
            return Ok(Self::Default);
        }
        if let Some(rest) = s.strip_prefix(S3) {
            let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
            if bucket.is_empty() {
                bail!("Give a bucket, such as s3://my-bucket/whatsapp.");
            }
            let prefix = prefix.trim_matches('/');
            Key::parse(prefix).context("That prefix cannot be used")?;
            return Ok(Self::S3 {
                bucket: bucket.into(),
                prefix: prefix.into(),
            });
        }
        if !Path::new(s).is_absolute() {
            bail!("Use a full path such as {EXAMPLE}, s3://bucket/prefix, or default.");
        }
        Ok(Self::Folder(s.into()))
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Default => f.write_str("default"),
            Self::Folder(path) => write!(f, "{}", path.display()),
            Self::S3 { bucket, prefix } if prefix.is_empty() => write!(f, "{S3}{bucket}"),
            Self::S3 { bucket, prefix } => write!(f, "{S3}{bucket}/{prefix}"),
        }
    }
}

/// Folder for a chat: a readable name plus the number, which keeps two chats
/// with the same name apart. Names come from other people, so only letters,
/// digits and dashes are kept.
pub fn chat_folder(name: &str, jid: &str) -> String {
    let id = jid.split('@').next().unwrap_or(jid);
    let mut clean = String::new();
    for c in name.chars().take(40) {
        if c.is_alphanumeric() {
            clean.push(c);
        } else if !clean.is_empty() && !clean.ends_with('-') {
            clean.push('-');
        }
    }
    let clean = clean.trim_end_matches('-');
    if clean.is_empty() || clean == id {
        id.to_string()
    } else {
        format!("{clean}-{id}")
    }
}

/// Access keys, region and endpoint come from the usual `AWS_` variables.
fn bucket(name: &str) -> Result<AmazonS3> {
    let endpoint = std::env::var("AWS_ENDPOINT_URL").or_else(|_| std::env::var("AWS_ENDPOINT"));
    let local = endpoint.is_ok_and(|e| e.starts_with("http://"));
    AmazonS3Builder::from_env()
        .with_bucket_name(name)
        .with_allow_http(local)
        .build()
        .context("The S3 settings are incomplete")
}

fn split(location: &str) -> Option<Result<(AmazonS3, Key)>> {
    let (name, key) = location.strip_prefix(S3)?.split_once('/')?;
    Some(bucket(name).and_then(|b| Ok((b, Key::parse(key)?))))
}

/// Saves a file as `folder/name` and returns the location to remember.
pub async fn save(
    target: &Target,
    default: &Path,
    folder: &str,
    name: &str,
    bytes: Vec<u8>,
) -> Result<String, NotSaved> {
    let failed = |e: anyhow::Error| {
        // S3 errors repeat themselves over many lines; the code says enough.
        let full = format!("{e:#}");
        let code = full
            .split_once("<Code>")
            .and_then(|(_, rest)| rest.split_once("</Code>"));
        let reason = code.map_or(full.lines().next().unwrap_or_default(), |(code, _)| code);
        NotSaved(format!("Could not save it to {target}: {reason}"))
    };
    let dir = match target {
        Target::S3 {
            bucket: name_of,
            prefix,
        } => {
            let key = [prefix, folder, name]
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join("/");
            let put = async {
                bucket(name_of)?
                    .put(&Key::parse(&key)?, bytes.into())
                    .await?;
                Ok(format!("{S3}{name_of}/{key}"))
            };
            return put.await.map_err(failed);
        }
        Target::Folder(path) => path.as_path(),
        Target::Default => default,
    }
    .join(folder);
    let write = async {
        tokio::fs::create_dir_all(&dir).await?;
        let path = dir.join(name);
        tokio::fs::write(&path, bytes).await?;
        Ok(path.to_str().context("The path is not UTF-8")?.to_string())
    };
    write.await.map_err(failed)
}

/// Checks that files can be saved and removed, before it becomes the setting.
pub async fn check(target: &Target, default: &Path) -> Result<()> {
    let name = format!("test-{}", std::process::id());
    let saved = save(
        target,
        default,
        "whatsapp-mcp-test",
        &name,
        b"test".to_vec(),
    )
    .await?;
    remove(default, &saved)
        .await
        .context("Files can be saved there but not removed")
}

/// Reads a file back, or `None` when it is no longer there.
pub async fn load(location: &str) -> Result<Option<Vec<u8>>> {
    if let Some(place) = split(location) {
        let (store, key) = place?;
        return match store.get(&key).await {
            Ok(found) => Ok(Some(found.bytes().await?.to_vec())),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(e.into()),
        };
    }
    match tokio::fs::read(location).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Path of a locally saved file; version 0.1 stored only its name.
pub fn local(default: &Path, location: &str) -> Option<PathBuf> {
    (!location.starts_with(S3)).then(|| default.join(location))
}

pub async fn remove(default: &Path, location: &str) -> Result<()> {
    if let Some(place) = split(location) {
        let (store, key) = place?;
        return match store.delete(&key).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(e) => Err(e.into()),
        };
    }
    let path = local(default, location).context("Unknown location")?;
    match tokio::fs::remove_file(&path).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    // Leaves no empty chat folder behind; fails harmlessly when not empty.
    if let Some(parent) = path.parent().filter(|p| *p != default) {
        let _ = tokio::fs::remove_dir(parent).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destinations_are_read_and_written() {
        for good in ["default", EXAMPLE, "s3://bucket", "s3://bucket/a/b"] {
            assert_eq!(good.parse::<Target>().unwrap().to_string(), good);
        }
        let slash = "s3://bucket/a/".parse::<Target>().unwrap();
        assert_eq!(slash.to_string(), "s3://bucket/a");
        for bad in ["", "photos", "../x", "s3://", "s3://bucket/a/../b"] {
            assert!(bad.parse::<Target>().is_err(), "{bad}");
        }
    }

    #[test]
    fn chat_folders_are_readable_and_safe() {
        let jid = "31600000001@s.whatsapp.net";
        assert_eq!(chat_folder("Ann ♥ Smith", jid), "Ann-Smith-31600000001");
        assert_eq!(
            chat_folder("../../etc/passwd", jid),
            "etc-passwd-31600000001"
        );
        assert_eq!(chat_folder("🎉", jid), "31600000001");
        assert_eq!(chat_folder("31600000001", jid), "31600000001");
    }

    #[tokio::test]
    async fn local_files_are_saved_and_removed_with_their_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("photos");
        let target = Target::Folder(root.clone());
        check(&target, dir.path()).await.unwrap();
        let one = save(&target, dir.path(), "Ann-1", "a.jpg", vec![1])
            .await
            .unwrap();
        let two = save(&target, dir.path(), "Ann-1", "b.jpg", vec![2])
            .await
            .unwrap();
        assert_eq!(Path::new(&one), root.join("Ann-1").join("a.jpg"));
        assert_eq!(load(&one).await.unwrap(), Some(vec![1]));
        remove(dir.path(), &one).await.unwrap();
        remove(dir.path(), &one).await.unwrap();
        assert_eq!(load(&one).await.unwrap(), None);
        assert!(root.join("Ann-1").exists(), "b.jpg is still there");
        remove(dir.path(), &two).await.unwrap();
        assert!(!root.join("Ann-1").exists());
    }

    /// Needs a server: see the S3 step in `.github/workflows/ci.yml`.
    #[tokio::test]
    #[ignore]
    async fn s3_files_are_saved_and_removed() {
        let target: Target = std::env::var("TEST_S3").unwrap().parse().unwrap();
        let here = Path::new("/");
        check(&target, here).await.unwrap();
        let saved = save(&target, here, "Zoë-1", "a.jpg", vec![1])
            .await
            .unwrap();
        assert_eq!(saved, format!("{target}/Zoë-1/a.jpg"));
        assert_eq!(load(&saved).await.unwrap(), Some(vec![1]));
        remove(here, &saved).await.unwrap();
        assert_eq!(load(&saved).await.unwrap(), None);
        let wrong: Target = "s3://no-such-bucket".parse().unwrap();
        let error = check(&wrong, here).await.unwrap_err().to_string();
        assert_eq!(
            error,
            "Could not save it to s3://no-such-bucket: NoSuchBucket"
        );
    }
}
