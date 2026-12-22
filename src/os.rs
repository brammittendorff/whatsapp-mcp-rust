//! Everything that differs per operating system: private files, the local
//! connection between client and service, and starting that service.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

/// Random bytes as hexadecimal text, for secrets.
pub fn random_hex<const N: usize>() -> anyhow::Result<String> {
    let mut random = [0u8; N];
    getrandom::fill(&mut random).map_err(|e| anyhow::anyhow!("no random numbers: {e}"))?;
    Ok(random.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn clients_reach_the_service_one_after_another() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("data");
        private_dir(&dir).unwrap();
        assert!(connect(&dir).await.is_err(), "nothing listens yet");
        let mut listener = Listener::bind(&dir).unwrap();
        for text in ["one", "two"] {
            let mut client = connect(&dir).await.unwrap();
            let mut server = listener.accept().await.unwrap();
            client.write_all(text.as_bytes()).await.unwrap();
            let mut got = [0; 3];
            server.read_exact(&mut got).await.unwrap();
            assert_eq!(got, text.as_bytes());
            // An answer still arrives when the service hangs up right after it.
            server.write_all(b"answer").await.unwrap();
            drop(server);
            let mut rest = Vec::new();
            client.read_to_end(&mut rest).await.unwrap();
            assert_eq!(rest, b"answer");
        }
        drop(listener);
        assert!(connect(&dir).await.is_err(), "the service is gone");
    }
}
