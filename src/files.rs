//! The files that the inbox keeps itself, like those of the messages that it
//! imported, in a directory, by their SHA-256. The messages point to them with
//! `inbox://` and the SHA-256 in hex, where Matrix has `mxc://` URLs.

use std::{fs, path::PathBuf};

use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};

pub struct Files(PathBuf);

impl Files {
    pub fn open(dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    /// Keeps a file, and gives its URL.
    pub fn store(&self, data: &[u8]) -> Result<String> {
        let hash = format!("{:x}", Sha256::digest(data));
        let path = self.0.join(&hash);
        if !path.exists() {
            // Whole or not at all.
            let partial = self.0.join(format!("{hash}.partial"));
            fs::write(&partial, data)?;
            fs::rename(partial, path)?;
        }
        Ok(format!("inbox://{hash}"))
    }

    /// The file at a URL, if the URL is one of the inbox's.
    pub async fn read(&self, url: &str) -> Result<Option<Vec<u8>>> {
        let Some(hash) = url.strip_prefix("inbox://") else {
            return Ok(None);
        };
        ensure!(
            hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "{url} is no file of the inbox"
        );
        Ok(Some(tokio::fs::read(self.0.join(hash)).await?))
    }
}
