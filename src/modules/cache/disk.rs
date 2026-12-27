use crate::modules::cache::memory::CacheEntry;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::fs;
use tracing::debug;

#[derive(Serialize, Deserialize)]
struct Meta {
  content_type: String,
  created_at: u64,
  /// Per-entry TTL in seconds. None means use the DiskCache instance default.
  #[serde(default)]
  ttl_secs: Option<u64>,
}

/// Persistent on-disk cache stored as sharded flat files.
///
/// Each entry is two files under `<dir>/<key[..2]>/`:
/// - `<key>.bin` - raw image bytes
/// - `<key>.meta` - JSON with `content_type` and `created_at` (unix seconds)
///
/// Sharding by the first two hex characters of the SHA-256 key limits the
/// number of files per directory. `ttl_secs = 0` means every entry is
/// treated as immediately expired (effectively disabling disk caching).
/// `cleanup` bounds the size of one or more of these caches together.
pub struct DiskCache {
  dir: String,
  ttl_secs: u64,
}

impl DiskCache {
  pub fn new(dir: String, ttl_secs: u64) -> Self {
    Self { dir, ttl_secs }
  }

  fn shard_dir(&self, key: &str) -> PathBuf {
    let prefix = &key[..2.min(key.len())];
    Path::new(&self.dir).join(prefix)
  }

  fn bin_path(&self, key: &str) -> PathBuf {
    self.shard_dir(key).join(format!("{key}.bin"))
  }

  fn meta_path(&self, key: &str) -> PathBuf {
    self.shard_dir(key).join(format!("{key}.meta"))
  }

  #[tracing::instrument(skip(self), fields(key = %key))]
  pub async fn get(&self, key: &str) -> Result<Option<CacheEntry>> {
    let meta_path = self.meta_path(key);
    if !meta_path.exists() {
      return Ok(None);
    }
    let meta_bytes = fs::read(&meta_path).await?;
    let meta: Meta = serde_json::from_slice(&meta_bytes)?;
    let now = now_unix();
    let age = now.saturating_sub(meta.created_at);
    let effective_ttl = meta.ttl_secs.unwrap_or(self.ttl_secs);
    let expired = if effective_ttl == 0 {
      true
    } else {
      age >= effective_ttl
    };
    if expired {
      debug!(key = %key, age_secs = age, ttl_secs = self.ttl_secs, path = %meta_path.display(), "disk cache TTL expired - removing entry");
      let _ = fs::remove_file(self.bin_path(key)).await;
      let _ = fs::remove_file(&meta_path).await;
      return Ok(None);
    }
    let bin_path = self.bin_path(key);
    let bytes = fs::read(&bin_path).await?;
    debug!(key = %key, bytes = bytes.len(), path = %bin_path.display(), "disk cache read hit");
    Ok(Some(CacheEntry {
      bytes,
      content_type: meta.content_type,
    }))
  }

  #[tracing::instrument(skip(self, entry), fields(key = %key, bytes = entry.bytes.len()))]
  pub async fn set(&self, key: &str, entry: CacheEntry, ttl_override: Option<u64>) -> Result<()> {
    let shard = self.shard_dir(key);
    fs::create_dir_all(&shard).await?;
    let meta = Meta {
      content_type: entry.content_type,
      created_at: now_unix(),
      ttl_secs: ttl_override,
    };
    let bin_path = self.bin_path(key);
    debug!(key = %key, bytes = entry.bytes.len(), path = %bin_path.display(), "writing entry to disk cache");
    fs::write(self.meta_path(key), serde_json::to_vec(&meta)?).await?;
    fs::write(&bin_path, &entry.bytes).await?;
    Ok(())
  }

  /// Removes expired entries and returns the live ones.
  #[tracing::instrument(skip(self))]
  async fn scan(&self) -> Result<Vec<LiveEntry>> {
    let now = now_unix();
    let mut live = Vec::new();
    let dir_path = Path::new(&self.dir);
    if !dir_path.exists() {
      return Ok(live);
    }

    let mut dir = fs::read_dir(dir_path).await?;
    while let Some(shard) = dir.next_entry().await? {
      if !shard.file_type().await?.is_dir() {
        continue;
      }
      let mut shard_dir = fs::read_dir(shard.path()).await?;
      while let Some(f) = shard_dir.next_entry().await? {
        let name = f.file_name().into_string().unwrap_or_default();
        let Some(key) = name.strip_suffix(".meta") else {
          continue;
        };
        let bin = shard.path().join(format!("{key}.bin"));
        let Ok(meta_bytes) = fs::read(f.path()).await else {
          continue;
        };
        let Ok(meta) = serde_json::from_slice::<Meta>(&meta_bytes) else {
          continue;
        };
        let age = now.saturating_sub(meta.created_at);
        let effective_ttl = meta.ttl_secs.unwrap_or(self.ttl_secs);
        if effective_ttl == 0 || age >= effective_ttl {
          debug!(key = %key, age_secs = age, ttl_secs = effective_ttl, "disk cleanup: evicting TTL-expired entry");
          let _ = fs::remove_file(&bin).await;
          let _ = fs::remove_file(f.path()).await;
          continue;
        }
        live.push(LiveEntry {
          created_at: meta.created_at,
          size: fs::metadata(&bin).await.map(|m| m.len()).unwrap_or(0),
          bin,
          meta: f.path(),
        });
      }
    }
    Ok(live)
  }
}

struct LiveEntry {
  created_at: u64,
  bin: PathBuf,
  meta: PathBuf,
  size: u64,
}

/// Removes expired entries from all `caches`, then the oldest ones of them together until their total
/// size fits `max_bytes`. Returns the size that is left.
pub async fn cleanup(caches: &[&DiskCache], max_bytes: Option<u64>) -> Result<u64> {
  let mut live = Vec::new();
  for cache in caches {
    live.extend(cache.scan().await?);
  }
  let mut total: u64 = live.iter().map(|entry| entry.size).sum();
  let Some(max) = max_bytes.filter(|max| total > *max) else {
    return Ok(total);
  };
  live.sort_by_key(|entry| entry.created_at);
  // Goes a little below the limit, so the next few writes need no scan of their own.
  let target = max / 10 * 9;
  for entry in live {
    if total <= target {
      break;
    }
    debug!(path = %entry.bin.display(), size_bytes = entry.size, total_bytes = total, max_bytes = max, "disk cleanup: evicting oldest entry to enforce size limit");
    let _ = fs::remove_file(&entry.bin).await;
    let _ = fs::remove_file(&entry.meta).await;
    total = total.saturating_sub(entry.size);
  }
  Ok(total)
}

pub(super) fn now_unix() -> u64 {
  std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .unwrap_or_default()
    .as_secs()
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::modules::cache::memory::CacheEntry;
  use tempfile::TempDir;

  #[tokio::test]
  async fn test_write_and_read() {
    let dir = TempDir::new().unwrap();
    let disk = DiskCache::new(dir.path().to_str().unwrap().to_string(), 86400);
    let entry = CacheEntry {
      bytes: vec![1, 2, 3],
      content_type: "image/png".to_string(),
    };
    disk.set("abc123def456", entry.clone(), None).await.unwrap();
    let result = disk.get("abc123def456").await.unwrap();
    assert!(result.is_some());
    assert_eq!(result.unwrap().bytes, vec![1, 2, 3]);
  }

  #[tokio::test]
  async fn test_stale_returns_none() {
    let dir = TempDir::new().unwrap();
    let disk = DiskCache::new(dir.path().to_str().unwrap().to_string(), 0); // 0s TTL = immediately stale
    let entry = CacheEntry {
      bytes: vec![1],
      content_type: "image/png".to_string(),
    };
    disk.set("stalekey0011", entry, None).await.unwrap();
    // Even with 0s TTL, entry is stale immediately
    tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
    let result = disk.get("stalekey0011").await.unwrap();
    assert!(result.is_none());
  }

  #[tokio::test]
  async fn test_miss() {
    let dir = TempDir::new().unwrap();
    let disk = DiskCache::new(dir.path().to_str().unwrap().to_string(), 86400);
    assert!(disk.get("nonexistent00").await.unwrap().is_none());
  }

  #[tokio::test]
  async fn test_per_entry_ttl_override() {
    let dir = TempDir::new().unwrap();
    // DiskCache default TTL = 1s, but entry stored with TTL = 86400s
    let disk = DiskCache::new(dir.path().to_str().unwrap().to_string(), 1);
    let entry = CacheEntry {
      bytes: vec![9, 8, 7],
      content_type: "image/png".to_string(),
    };
    disk.set("aabbccdd0011", entry, Some(86400)).await.unwrap();
    tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
    // Should NOT be expired because per-entry TTL = 86400s
    let result = disk.get("aabbccdd0011").await.unwrap();
    assert!(
      result.is_some(),
      "entry with long per-entry TTL should still be live"
    );
  }

  #[tokio::test]
  async fn test_per_entry_ttl_short() {
    let dir = TempDir::new().unwrap();
    // DiskCache default TTL = 86400s, but entry stored with TTL = 0s
    let disk = DiskCache::new(dir.path().to_str().unwrap().to_string(), 86400);
    let entry = CacheEntry {
      bytes: vec![1],
      content_type: "image/png".to_string(),
    };
    disk.set("aabbccdd0022", entry, Some(0)).await.unwrap();
    tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
    // Should be expired because per-entry TTL = 0s
    let result = disk.get("aabbccdd0022").await.unwrap();
    assert!(
      result.is_none(),
      "entry with TTL=0 should be expired immediately"
    );
  }

  #[tokio::test]
  async fn test_cleanup_bounds_several_caches_together() {
    let (first, second) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let caches =
      [&first, &second].map(|dir| DiskCache::new(dir.path().to_str().unwrap().to_string(), 86400));
    for cache in &caches {
      for key in ["aa01", "bb02", "cc03"] {
        let entry = CacheEntry {
          bytes: vec![0; 100],
          content_type: "image/png".to_string(),
        };
        cache.set(key, entry, None).await.unwrap();
      }
    }
    let left = cleanup(&[&caches[0], &caches[1]], Some(400)).await.unwrap();
    assert!(left <= 400, "{left}");
    let mut found = 0;
    for cache in &caches {
      found += cache.scan().await.unwrap().len() as u64 * 100;
    }
    assert_eq!(found, left);
  }
}
