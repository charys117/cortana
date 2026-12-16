//! Downloading archived media into content-addressed files, optionally
//! encrypted (CAG1).

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use futures_util::stream;
use sha2::{Digest, Sha256};
use sqlx::Row;

use crate::discord::Bot;
use crate::mediacrypto::Encryptor;

/// Extension for a stored file: from the URL path, else the content type,
/// else ".bin" (archiver.get_extension).
pub fn extension(url: &str, content_type: Option<&str>) -> String {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let path = path
        .split_once("://")
        .map(|(_, rest)| rest.split_once('/').map(|(_, p)| p).unwrap_or(""))
        .unwrap_or(path);
    let base = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    // os.path.splitext: leading dots don't start an extension
    let trimmed = base.trim_start_matches('.');
    if let Some(idx) = trimmed.rfind('.') {
        return trimmed[idx..].to_string();
    }
    if let Some(ct) = content_type {
        let essence = ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if let Some(ext) = guess_extension(&essence) {
            return ext;
        }
    }
    ".bin".into()
}

fn guess_extension(mime: &str) -> Option<String> {
    // the common answers of Python's mimetypes.guess_extension
    let known = match mime {
        "image/jpeg" => ".jpg",
        "image/png" => ".png",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/svg+xml" => ".svg",
        "video/mp4" => ".mp4",
        "video/quicktime" => ".mov",
        "video/webm" => ".webm",
        "audio/mpeg" => ".mp3",
        "audio/ogg" => ".oga",
        "text/plain" => ".txt",
        "text/html" => ".html",
        "application/json" => ".json",
        "application/pdf" => ".pdf",
        "application/zip" => ".zip",
        _ => "",
    };
    if !known.is_empty() {
        return Some(known.into());
    }
    mime_guess::get_mime_extensions_str(mime)
        .and_then(|e| e.first())
        .map(|e| format!(".{e}"))
}

struct Pending {
    id: String,
    source_url: String,
    content_type: Option<String>,
    attempts: i32,
}

struct Stored {
    sha: String,
    key: String,
    size: i64,
    content_type: Option<String>,
}

impl Bot {
    /// Download attachments not yet stored (only `message_id`'s when given).
    /// Returns (downloaded, failed).
    pub async fn download_pending(&self, message_id: Option<i64>) -> Result<(u64, u64)> {
        let cfg = self.cfg();
        let max_attempts = cfg.archive_u64("max_download_attempts", 3) as i32;
        let concurrency = cfg.archive_u64("download_concurrency", 6).max(1) as usize;
        let chunk = cfg.archive_u64("chunk_size", 4 * 1024 * 1024).max(1) as usize;
        let Some(root) = cfg.media_root() else {
            return Ok((0, 0));
        };
        let rows = sqlx::query(
            "SELECT id, source_url, content_type, download_attempts FROM attachments \
             WHERE NOT downloaded AND download_attempts < $1 AND ($2::bigint IS NULL OR message_id = $2) ORDER BY id",
        )
        .bind(max_attempts)
        .bind(message_id)
        .fetch_all(&self.pool)
        .await?;
        let mut pending = Vec::new();
        {
            let mut inflight = self.inflight.lock().unwrap();
            for r in rows {
                let id: String = r.get(0);
                if inflight.insert(id.clone()) {
                    pending.push(Pending {
                        id,
                        source_url: r.get(1),
                        content_type: r.get(2),
                        attempts: r.get(3),
                    });
                }
            }
        }
        if pending.is_empty() {
            return Ok((0, 0));
        }
        let root = PathBuf::from(root);
        tokio::fs::create_dir_all(&root).await?;
        let results: Vec<(String, bool)> = stream::iter(pending)
            .map(|p| {
                let root = root.clone();
                async move {
                    let id = p.id.clone();
                    let ok = self.download_one(&root, &p, chunk).await;
                    self.inflight.lock().unwrap().remove(&id);
                    (id, ok)
                }
            })
            .buffer_unordered(concurrency)
            .collect()
            .await;
        let ok = results.iter().filter(|(_, ok)| *ok).count() as u64;
        Ok((ok, results.len() as u64 - ok))
    }

    async fn download_one(&self, root: &Path, p: &Pending, chunk: usize) -> bool {
        match self.fetch_to_store(root, p, chunk).await {
            Ok(stored) => {
                let res = sqlx::query(
                    "UPDATE attachments SET downloaded = true, content_hash = $2, storage_key = $3, encrypted = $4, \
                     size = $5, content_type = $6, downloaded_at = now() WHERE id = $1",
                )
                .bind(&p.id)
                .bind(&stored.sha)
                .bind(&stored.key)
                .bind(self.media_key.is_some())
                .bind(stored.size)
                .bind(&stored.content_type)
                .execute(&self.pool)
                .await;
                if let Err(e) = res {
                    tracing::warn!(id = %p.id, "recording a download failed: {e}");
                    return false;
                }
                true
            }
            Err(e) => {
                tracing::warn!(id = %p.id, "download failed: {e:#}");
                let _ = sqlx::query("UPDATE attachments SET download_attempts = $2 WHERE id = $1")
                    .bind(&p.id)
                    .bind(p.attempts + 1)
                    .execute(&self.pool)
                    .await;
                false
            }
        }
    }

    async fn fetch_to_store(&self, root: &Path, p: &Pending, chunk: usize) -> Result<Stored> {
        let tmp = root.join(format!(".tmp-{}", p.id));
        let result = self.fetch_to_tmp(&tmp, p, chunk).await;
        let (sha, size, response_type) = match result {
            Ok(v) => v,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(e);
            }
        };
        let ext = extension(&p.source_url, response_type.as_deref());
        let suffix = if self.media_key.is_some() { ".enc" } else { "" };
        let key = format!("{}/{sha}{ext}{suffix}", &sha[..2]);
        let path = root.join(&key);
        tokio::fs::create_dir_all(path.parent().unwrap()).await?;
        if tokio::fs::try_exists(&path).await? {
            tokio::fs::remove_file(&tmp).await?; // identical content already stored
        } else {
            tokio::fs::rename(&tmp, &path).await?;
        }
        Ok(Stored {
            sha,
            key,
            size,
            content_type: p.content_type.clone().or(response_type),
        })
    }

    /// Stream the download into `tmp` (encrypting fixed-size records off the
    /// async threads); returns (sha256 of plaintext, size, content type).
    async fn fetch_to_tmp(
        &self,
        tmp: &Path,
        p: &Pending,
        chunk: usize,
    ) -> Result<(String, i64, Option<String>)> {
        let resp = self
            .web
            .get(&p.source_url)
            .send()
            .await?
            .error_for_status()?;
        let response_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let mut writer = Some(ChunkWriter::create(tmp, self.media_key.as_ref())?);
        let mut hasher = Sha256::new();
        let mut size = 0i64;
        let mut buf: Vec<u8> = Vec::with_capacity(chunk.min(1 << 20));
        let mut body = resp.bytes_stream();
        while let Some(piece) = body.next().await {
            let piece = piece?;
            hasher.update(&piece);
            size += piece.len() as i64;
            let mut rest = &piece[..];
            while !rest.is_empty() {
                let take = (chunk - buf.len()).min(rest.len());
                buf.extend_from_slice(&rest[..take]);
                rest = &rest[take..];
                if buf.len() == chunk {
                    let full = std::mem::replace(&mut buf, Vec::with_capacity(chunk.min(1 << 20)));
                    let mut w = writer.take().unwrap();
                    w = tokio::task::spawn_blocking(move || w.write(&full).map(|_| w)).await??;
                    writer = Some(w);
                }
            }
        }
        let mut w = writer.take().unwrap();
        tokio::task::spawn_blocking(move || {
            if !buf.is_empty() {
                w.write(&buf)?;
            }
            w.finish()
        })
        .await??;
        Ok((hex::encode(hasher.finalize()), size, response_type))
    }
}

/// Writes plaintext chunks to a file, as CAG1 records when a key is set.
struct ChunkWriter {
    file: std::io::BufWriter<std::fs::File>,
    enc: Option<Encryptor>,
}

impl ChunkWriter {
    fn create(path: &Path, key: Option<&crate::mediacrypto::Key>) -> Result<Self> {
        let file =
            std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
        let mut file = std::io::BufWriter::new(file);
        let enc = match key {
            Some(k) => {
                let (enc, header) = Encryptor::new(k);
                file.write_all(&header)?;
                Some(enc)
            }
            None => None,
        };
        Ok(Self { file, enc })
    }

    fn write(&mut self, chunk: &[u8]) -> Result<()> {
        match &mut self.enc {
            Some(enc) => self.file.write_all(&enc.record(chunk)?)?,
            None => self.file.write_all(chunk)?,
        }
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.file.flush()?;
        self.file.get_ref().sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::extension;

    #[test]
    fn extensions_like_python() {
        assert_eq!(
            extension("https://cdn.discordapp.com/a/b/photo.PNG?ex=1", None),
            ".PNG"
        );
        assert_eq!(
            extension("https://x/y/noext", Some("image/jpeg; q=1")),
            ".jpg"
        );
        assert_eq!(extension("https://x/y/noext", None), ".bin");
        assert_eq!(extension("https://x/y/.hidden", None), ".bin");
        assert_eq!(extension("https://x/y/a.tar.gz", None), ".gz");
        assert_eq!(extension("https://x/dir/", Some("video/mp4")), ".mp4");
    }
}
