use crate::common::config::Config;
use crate::modules::cache::{
  disk::{self, DiskCache},
  inflight::InflightMap,
  memory::{CacheEntry, MemoryCache},
  origin::OriginCache,
};
use crate::modules::metrics::Metrics;
use sha2::{Digest, Sha256};
use std::{
  sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
  },
  time::Duration,
};
use tokio::sync::Mutex;
use tracing::{debug, warn};

/// Indicates which cache tier served the response.
pub enum CacheHit {
  /// Served from in-process memory cache (fastest).
  L1,
  /// Served from on-disk cache; entry was promoted to L1.
  L2,
  Miss,
}

/// The results and the untouched sources on disk, which share one size limit.
struct DiskTiers {
  l2: DiskCache,
  origin: OriginCache,
  max_bytes: Option<u64>,
  /// Size at the last scan plus what was written since.
  total_bytes: AtomicU64,
  /// Unix timestamp of the last scan.
  total_bytes_as_of: AtomicU64,
  cleaning: Mutex<()>,
}

impl DiskTiers {
  /// Counts a write and starts a cleanup at once when it passes the limit.
  fn record_write(tiers: &Arc<Self>, size: usize) {
    let total = tiers.total_bytes.fetch_add(size as u64, Ordering::Relaxed) + size as u64;
    if tiers.max_bytes.is_some_and(|max| total > max) && tiers.cleaning.try_lock().is_ok() {
      let tiers = tiers.clone();
      tokio::spawn(async move { tiers.cleanup().await });
    }
  }

  async fn cleanup(&self) {
    let Ok(_cleaning) = self.cleaning.try_lock() else {
      return;
    };
    match disk::cleanup(&[&self.l2, self.origin.disk()], self.max_bytes).await {
      Ok(total) => {
        self.total_bytes.store(total, Ordering::Relaxed);
        self
          .total_bytes_as_of
          .store(disk::now_unix(), Ordering::Relaxed);
      }
      Err(e) => warn!(error = %e, "disk cache cleanup failed"),
    }
  }
}

/// Two-tier cache (memory L1 + disk L2) with in-flight request coalescing.
///
/// Keys are SHA-256 hex digests of the canonical request string. A "preliminary
/// key" (from params + URL before fetching) is used for cache lookup and
/// in-flight deduplication; the same key is used as the final storage key after
/// the result is computed.
pub struct CacheManager {
  l1: MemoryCache,
  disk: Arc<DiskTiers>,
  inflight: InflightMap,
  metrics: Arc<Metrics>,
}

impl CacheManager {
  pub fn new(cfg: &Config, metrics: Arc<Metrics>) -> Arc<Self> {
    let l1 = MemoryCache::new(
      cfg.cache_memory_max_mb,
      Duration::from_secs(cfg.cache_memory_ttl_secs),
    );
    let disk = Arc::new(DiskTiers {
      l2: DiskCache::new(cfg.cache_dir.clone(), cfg.cache_disk_ttl_secs),
      origin: OriginCache::new(&cfg.cache_dir, cfg.cache_disk_ttl_secs),
      max_bytes: cfg.cache_disk_max_mb.map(|mb| mb * 1024 * 1024),
      total_bytes: AtomicU64::new(0),
      total_bytes_as_of: AtomicU64::new(0),
      cleaning: Mutex::new(()),
    });
    Arc::new(Self {
      l1,
      disk,
      inflight: InflightMap::new(),
      metrics,
    })
  }

  pub fn preliminary_key(canonical: &str) -> String {
    let key = hex::encode(Sha256::digest(canonical.as_bytes()));
    debug!(key = %key, "computed preliminary cache key");
    key
  }

  #[tracing::instrument(skip(self), fields(key = %prelim_key))]
  pub async fn get(&self, prelim_key: &str) -> (Option<CacheEntry>, CacheHit) {
    if let Some(e) = self.l1.get(prelim_key).await {
      debug!(key = %prelim_key, bytes = e.bytes.len(), "L1 cache hit");
      self
        .metrics
        .cache_hits_total
        .with_label_values(&["memory"])
        .inc();
      self.record_cache_sizes();
      return (Some(e), CacheHit::L1);
    }
    if let Ok(Some(e)) = self.disk.l2.get(prelim_key).await {
      debug!(key = %prelim_key, bytes = e.bytes.len(), "L2 cache hit - promoting to L1");
      self.l1.set(prelim_key.to_string(), e.clone()).await;
      self
        .metrics
        .cache_hits_total
        .with_label_values(&["disk"])
        .inc();
      self.record_cache_sizes();
      return (Some(e), CacheHit::L2);
    }
    debug!(key = %prelim_key, "cache miss");
    self
      .metrics
      .cache_misses_total
      .with_label_values(&["memory"])
      .inc();
    self
      .metrics
      .cache_misses_total
      .with_label_values(&["disk"])
      .inc();
    self.record_cache_sizes();
    (None, CacheHit::Miss)
  }

  #[tracing::instrument(skip(self, entry), fields(key = %final_key, bytes = entry.bytes.len()))]
  pub async fn set(&self, final_key: &str, entry: CacheEntry) {
    debug!(key = %final_key, bytes = entry.bytes.len(), "storing entry to L1 and L2");
    let size = entry.bytes.len();
    let _ = self.disk.l2.set(final_key, entry.clone(), None).await;
    DiskTiers::record_write(&self.disk, size);
    self.l1.set(final_key.to_string(), entry).await;
    self.record_cache_sizes();
  }

  fn record_cache_sizes(&self) {
    self
      .metrics
      .cache_memory_size_bytes
      .set(self.l1.size_bytes() as f64);
    self
      .metrics
      .cache_disk_size_bytes
      .set(self.disk_total_bytes() as f64);
    self
      .metrics
      .cache_entries
      .with_label_values(&["memory"])
      .set(self.l1.item_count() as i64);
    // disk entry count is not tracked; DiskCache does not expose it
  }

  pub async fn get_origin(&self, url: &str) -> Option<CacheEntry> {
    self.disk.origin.get(url).await
  }

  pub async fn set_origin(&self, url: &str, entry: CacheEntry, ttl_override: Option<u64>) {
    let size = entry.bytes.len();
    self.disk.origin.set(url, entry, ttl_override).await;
    DiskTiers::record_write(&self.disk, size);
  }

  pub fn inflight(&self) -> &InflightMap {
    &self.inflight
  }

  pub fn memory_item_count(&self) -> u64 {
    self.l1.item_count()
  }

  pub fn disk_total_bytes(&self) -> u64 {
    self.disk.total_bytes.load(Ordering::Relaxed)
  }

  /// Unix timestamp (seconds) of the last disk-usage scan used for `disk_total_bytes`.
  pub fn disk_total_bytes_as_of(&self) -> u64 {
    self.disk.total_bytes_as_of.load(Ordering::Relaxed)
  }

  pub async fn run_cleanup(&self) {
    self.disk.cleanup().await;
  }
}
