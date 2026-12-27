use crate::common::errors::ProxyError;
use crate::modules::AppState;
use crate::modules::cache::manager::{CacheHit, CacheManager};
use crate::modules::cache::memory::CacheEntry;
use crate::modules::proxy::{
  dto::{ProcessResult, params::TransformParams},
  fetchable::Fetchable,
};
use crate::modules::security::{allowlist::Allowlist, hmac, sealed_url};
use crate::modules::transform::pipeline::{self, resolve_content_type};
use bytes::Bytes;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tracing::Instrument;
use url::Url;

/// How a request names its source.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SourceForm {
  /// The URL itself.
  Plain,
  /// A blob of `encryption::encrypt`.
  Encrypted,
  /// A token of `sealed_url::seal`, which also vouches for the transforms.
  Sealed,
}

/// How long a client may take to accept the next part of a streamed source.
const CLIENT_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Copies the body of `resp` to the client and to the cache writer. An error is
/// returned and also goes to the cache writer, which then drops what it has.
async fn tee_body(
  resp: reqwest::Response,
  client_tx: &mpsc::Sender<Bytes>,
  cache_tx: &mpsc::Sender<Result<Bytes, ProxyError>>,
  max_bytes: u64,
) -> Result<(), ProxyError> {
  use futures::StreamExt;
  let fail = async |error: ProxyError| {
    let _ = cache_tx.send(Err(error.clone())).await;
    Err(error)
  };
  let mut body = resp.bytes_stream();
  let mut forwarded = 0u64;
  while let Some(chunk) = body.next().await {
    let bytes = match chunk {
      Ok(bytes) => bytes,
      Err(e) => return fail(ProxyError::InternalError(e.to_string())).await,
    };
    forwarded = forwarded.saturating_add(bytes.len() as u64);
    if forwarded > max_bytes {
      return fail(ProxyError::SourceTooLarge).await;
    }
    if client_tx
      .send_timeout(bytes.clone(), CLIENT_STALL_TIMEOUT)
      .await
      .is_err()
    {
      return fail(ProxyError::InternalError("client_disconnected".to_string())).await;
    }
    let _ = cache_tx.send(Ok(bytes)).await;
  }
  Ok(())
}

/// Per-request service that orchestrates allowlist checks, HMAC verification,
/// cache lookup/storage, in-flight coalescing, fetching, and image transforms.
#[derive(Clone)]
pub struct ProxyService {
  fetcher: Arc<dyn Fetchable>,
  http_fetcher: Arc<crate::modules::proxy::sources::http::HttpFetcher>,
  cache: Arc<CacheManager>,
  allowlist: Arc<Allowlist>,
  hmac_key: Option<String>,
  source_url_encryption_key: Option<Vec<u8>>,
  sealed_url_key: Option<Vec<u8>>,
  default_source_url: Option<String>,
  ffmpeg_path: String,
  ffprobe_path: String,
  max_source_bytes: u64,
  input_disallow: std::collections::HashSet<crate::common::config::DisallowedInput>,
  output_disallow: std::collections::HashSet<crate::common::config::DisallowedOutput>,
  transform_disallow: std::collections::HashSet<crate::common::config::DisallowedTransform>,
  best_format: crate::common::config::BestFormatConfig,
  metrics: Arc<crate::modules::metrics::Metrics>,
  transforms: Arc<Semaphore>,
}

impl ProxyService {
  pub fn new(state: &AppState) -> Self {
    let allowlist = state.allowlist.clone();
    Self {
      fetcher: state.fetcher.clone(),
      http_fetcher: state.http_fetcher.clone(),
      cache: state.cache.clone(),
      allowlist,
      hmac_key: state.cfg.hmac_key.clone(),
      source_url_encryption_key: state.cfg.source_url_encryption_key.clone(),
      sealed_url_key: state.cfg.sealed_url_key.clone(),
      default_source_url: state.cfg.default_source_url.clone(),
      ffmpeg_path: state.cfg.ffmpeg_path.clone(),
      ffprobe_path: state.cfg.ffprobe_path.clone(),
      max_source_bytes: state.cfg.max_source_bytes,
      input_disallow: state.cfg.input_disallow.clone(),
      output_disallow: state.cfg.output_disallow.clone(),
      transform_disallow: state.cfg.transform_disallow.clone(),
      best_format: state.cfg.best_format.clone(),
      metrics: state.metrics.clone(),
      transforms: state.transforms.clone(),
    }
  }

  fn resolve_url(
    &self,
    raw: &str,
    form: SourceForm,
    params: &TransformParams,
  ) -> Result<String, ProxyError> {
    use crate::modules::security::encryption;

    let url = match form {
      SourceForm::Plain => raw.to_string(),
      SourceForm::Encrypted => {
        let key = self
          .source_url_encryption_key
          .as_ref()
          .ok_or_else(|| ProxyError::InvalidParams("invalid encrypted url".into()))?;
        encryption::decrypt(key, raw)
          .map_err(|_| ProxyError::InvalidParams("invalid encrypted url".into()))?
      }
      SourceForm::Sealed => {
        let key = self
          .sealed_url_key
          .as_ref()
          .ok_or_else(|| ProxyError::InvalidParams("sealed URLs are not enabled".into()))?;
        sealed_url::open(key, &params.canonical_transforms(), raw)
          .map_err(|_| ProxyError::InvalidSignature)?
      }
    };

    let has_scheme = url.contains("://") || url.contains(":/");
    if has_scheme {
      return Ok(url);
    }

    let base = self
      .default_source_url
      .as_deref()
      .ok_or_else(|| ProxyError::InvalidParams("Invalid source URL".to_string()))?;

    crate::modules::proxy::sources::alias::validate_source_path(&url)?;
    let base = base.trim_end_matches('/');
    let path = url.trim_start_matches('/');
    Ok(format!("{base}/{path}"))
  }

  /// Runs a request to its end in a task of its own. A caller that stops waiting, such as a request
  /// that timed out, leaves the work and its concurrency permit in place, so the permits always
  /// count the work that is really going on.
  pub async fn process(
    &self,
    params: TransformParams,
    raw_url: String,
    form: SourceForm,
    permit: OwnedSemaphorePermit,
    queued_at: Instant,
  ) -> Result<ProcessResult, ProxyError> {
    let service = self.clone();
    tokio::spawn(
      async move { service.run(params, raw_url, form, permit, queued_at).await }.in_current_span(),
    )
    .await
    .map_err(|e| ProxyError::InternalError(format!("request task: {e}")))?
  }

  /// Full request pipeline:
  ///
  /// 1. HMAC signature verification (skipped for sealed URLs and when no key is configured)
  /// 2. Allowlist check on image URL and watermark URL hosts
  /// 3. Cache lookup (L1 then L2); returns immediately on hit
  /// 4. In-flight deduplication: wait on existing request for the same key
  /// 5. **Streaming path** (HTTP source, no transforms, no disallowed inputs): tee the upstream
  ///    response body directly to the client while writing to cache in the
  ///    background; the concurrency permit is held until the download ends
  /// 6. **Buffered path**: fetch full source bytes, run the transform
  ///    pipeline, store the result in cache, return `ProcessResult::Cached`
  ///
  /// Video and PDF sources always take the buffered path, with or without
  /// requested transforms.
  async fn run(
    &self,
    params: TransformParams,
    raw_url: String,
    form: SourceForm,
    permit: OwnedSemaphorePermit,
    queued_at: Instant,
  ) -> Result<ProcessResult, ProxyError> {
    self.metrics.requests_total.inc();
    self.metrics.requests_in_progress.inc();
    self.metrics.update_utilization();

    struct RequestGuard {
      metrics: Arc<crate::modules::metrics::Metrics>,
      start: Instant,
    }
    impl Drop for RequestGuard {
      fn drop(&mut self) {
        self.metrics.requests_in_progress.dec();
        self.metrics.update_utilization();
        self
          .metrics
          .request_duration_seconds
          .observe(self.start.elapsed().as_secs_f64());
      }
    }
    let _request_guard = RequestGuard {
      metrics: self.metrics.clone(),
      start: Instant::now(),
    };

    self
      .metrics
      .request_span_duration_seconds
      .with_label_values(&["queue"])
      .observe(queued_at.elapsed().as_secs_f64());

    let image_url = self.resolve_url(&raw_url, form, &params)?;
    // A hidden origin stays out of the logs, which name the source as the request does.
    let logged_url = match form {
      SourceForm::Plain => image_url.clone(),
      SourceForm::Encrypted => format!("enc/{raw_url}"),
      SourceForm::Sealed => format!("sealed/{raw_url}"),
    };

    // 1. Compute canonical once
    let canonical = params.canonical_string(&image_url);

    // 2. HMAC check: if self.hmac_key is Some, verify params.sig against canonical_string.
    // A sealed URL is authentic by itself. With only a sealed URL key, nothing else is.
    if form == SourceForm::Sealed {
      tracing::info!(url = logged_url.as_str(), "sealed URL: valid");
    } else if self.hmac_key.is_none() && self.sealed_url_key.is_some() {
      tracing::info!("request is not sealed");
      return Err(ProxyError::InvalidSignature);
    } else if let Some(key) = &self.hmac_key {
      match &params.sig {
        None => {
          tracing::info!(url = logged_url.as_str(), "HMAC check: missing signature");
          return Err(ProxyError::InvalidSignature);
        }
        Some(sig) if !hmac::verify(key, &canonical, sig) => {
          tracing::info!(url = logged_url.as_str(), "HMAC check: invalid signature");
          return Err(ProxyError::InvalidSignature);
        }
        _ => {
          tracing::info!(url = logged_url.as_str(), "HMAC check: signature valid");
        }
      }
    }

    // 3. Allowlist check for image URL host (HTTP/HTTPS only)
    if image_url.starts_with("http://") || image_url.starts_with("https://") {
      let image_host = Url::parse(&image_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .unwrap_or_default();
      if !self.allowlist.is_allowed(&image_host) {
        tracing::info!(url = logged_url.as_str(), "allowlist: host denied");
        return Err(ProxyError::HostNotAllowed);
      }
      tracing::info!(url = logged_url.as_str(), "allowlist: host allowed");
    }

    // 4. Allowlist check for watermark URL host (HTTP/HTTPS only)
    if let Some(wm_url) = &params.wm
      && (wm_url.starts_with("http://") || wm_url.starts_with("https://"))
    {
      let wm_host = Url::parse(wm_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .unwrap_or_default();
      if !self.allowlist.is_allowed(&wm_host) {
        return Err(ProxyError::HostNotAllowed);
      }
    }

    // 5. Cache lookup
    let prelim_key = CacheManager::preliminary_key(&canonical);

    let (cached, hit) = self.cache.get(&prelim_key).await;
    if let Some(entry) = cached {
      let tier = match hit {
        CacheHit::L1 => "L1",
        CacheHit::L2 => "L2",
        CacheHit::Miss => "MISS",
      };
      tracing::info!(url = logged_url.as_str(), cache_hit = tier, "cache hit");
      return Ok(ProcessResult::Cached(entry, hit));
    }
    tracing::info!(url = logged_url.as_str(), cache_hit = "MISS", "cache miss");

    // 6. Singleflight: check if already inflight, or start one
    if self.cache.inflight().is_inflight(&prelim_key)
      && let Some(result) = self.cache.inflight().wait(&prelim_key).await
    {
      tracing::info!(url = logged_url.as_str(), "joined inflight request");
      return result.map(|entry| ProcessResult::Cached(entry, CacheHit::Miss));
    }
    let guard = self.cache.inflight().start(prelim_key.clone());

    // --- Streaming path: HTTP source, no transforms ---
    let is_http = image_url.starts_with("http://") || image_url.starts_with("https://");
    let needs_best = params.format.as_deref() == Some("best")
      || (params.format.is_none() && self.best_format.by_default);
    // The check of disallowed inputs reads the bytes, so it needs the whole source.
    let streams = is_http && !params.has_transforms() && !needs_best;
    if streams && self.input_disallow.is_empty() {
      let resp = match self.http_fetcher.fetch_streaming(&image_url).await {
        Ok(r) => r,
        Err(e) => {
          guard.complete(Err(e.clone()));
          let error_type = if matches!(e, ProxyError::UpstreamTimeout) {
            "timeout"
          } else {
            "downloading"
          };
          self
            .metrics
            .errors_total
            .with_label_values(&[error_type])
            .inc();
          return Err(e);
        }
      };

      let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
        .unwrap_or_default();

      if content_type.starts_with("video/") || content_type == "application/pdf" {
        drop(resp);
        // fall through to buffered path
      } else if content_type.starts_with("image/") {
        let origin_ttl = crate::modules::cache::origin::OriginCache::extract_ttl(resp.headers());
        let image_url_bg = image_url.clone();
        let (client_tx, client_rx) = mpsc::channel::<Bytes>(8);
        let (copied_tx, copied_rx) = tokio::sync::oneshot::channel::<Result<(), ProxyError>>();
        let (cache_tx, mut cache_rx) = mpsc::channel::<Result<Bytes, ProxyError>>(8);

        let max_bytes = self.max_source_bytes;
        // Tee task: drives reqwest body -> both channels, bounded by max_bytes. It holds the permit
        // while the source downloads; a client that stops reading ends the download.
        tokio::spawn(async move {
          let copied = tee_body(resp, &client_tx, &cache_tx, max_bytes).await;
          drop(permit);
          let _ = copied_tx.send(copied);
          drop(client_tx);
          drop(cache_tx);
        });

        // Cache writer task: accumulates, writes on clean close, discards on error
        let cache = self.cache.clone();
        let max_bytes = self.max_source_bytes;
        let content_type_bg = content_type.clone();
        let canonical_bg = canonical.clone();
        tokio::spawn(async move {
          let mut buf: Vec<u8> = Vec::new();
          loop {
            match cache_rx.recv().await {
              Some(Ok(b)) => {
                buf.extend_from_slice(&b);
                if buf.len() as u64 > max_bytes {
                  guard.complete(Err(ProxyError::SourceTooLarge));
                  return;
                }
              }
              Some(Err(e)) => {
                guard.complete(Err(e));
                return;
              }
              None => {
                let entry = CacheEntry {
                  bytes: buf,
                  content_type: content_type_bg.clone(),
                };
                let key = CacheManager::preliminary_key(&canonical_bg);
                cache.set(&key, entry.clone()).await;
                // Also write to origin cache with TTL from response headers
                cache
                  .set_origin(&image_url_bg, entry.clone(), origin_ttl)
                  .await;
                guard.complete(Ok(entry));
                return;
              }
            }
          }
        });

        // A download that stopped early ends in an error, so the client does not take the part it
        // got for the whole source.
        let stream = futures::stream::unfold(Some((client_rx, copied_rx)), |state| async move {
          let (mut rx, copied) = state?;
          if let Some(bytes) = rx.recv().await {
            return Some((Ok(bytes), Some((rx, copied))));
          }
          let interrupted = ProxyError::InternalError("download interrupted".to_string());
          let error = copied.await.unwrap_or(Err(interrupted)).err()?;
          Some((Err(error), None))
        });

        return Ok(ProcessResult::Stream {
          body: Box::pin(stream),
          content_type,
        });
      } else {
        guard.complete(Err(ProxyError::NotAnImage));
        return Err(ProxyError::NotAnImage);
      }
    }
    // --- End streaming path (video/PDF fell through to here) ---

    // Check origin cache for HTTP/S3 sources before fetching
    let is_s3 = image_url.starts_with("s3:/");
    let mut origin_hit = false;
    let origin_entry_opt = if is_http || is_s3 {
      self.cache.get_origin(&image_url).await
    } else {
      None
    };

    // 7. Fetch (or restore from origin cache)
    tracing::info!(url = logged_url.as_str(), "fetch start");
    let download_start = Instant::now();

    let (mut src_bytes, mut src_ct) = if let Some(origin_entry) = origin_entry_opt {
      origin_hit = true;
      tracing::info!(
        url = logged_url.as_str(),
        bytes = origin_entry.bytes.len(),
        "origin cache hit - skipping fetch"
      );
      self
        .metrics
        .cache_hits_total
        .with_label_values(&["origin"])
        .inc();
      (origin_entry.bytes, Some(origin_entry.content_type))
    } else {
      let fetch_result = self.fetcher.fetch(&image_url).await;
      let fetch_elapsed = download_start.elapsed().as_secs_f64();
      let source_label = if image_url.starts_with("http://") || image_url.starts_with("https://") {
        "http"
      } else if image_url.starts_with("s3:/") {
        "s3"
      } else if image_url.starts_with("local:/") {
        "local"
      } else {
        "alias"
      };
      self
        .metrics
        .request_span_duration_seconds
        .with_label_values(&["downloading"])
        .observe(fetch_elapsed);
      self
        .metrics
        .source_fetch_duration_seconds
        .with_label_values(&[source_label])
        .observe(fetch_elapsed);
      match fetch_result {
        Ok(v) => {
          tracing::info!(
            url = logged_url.as_str(),
            bytes = v.0.len(),
            content_type = v.1.as_deref().unwrap_or(""),
            "fetch complete"
          );
          v
        }
        Err(e) => {
          guard.complete(Err(e.clone()));
          let error_type = if matches!(e, ProxyError::UpstreamTimeout) {
            "timeout"
          } else {
            "downloading"
          };
          self
            .metrics
            .errors_total
            .with_label_values(&[error_type])
            .inc();
          return Err(e);
        }
      }
    };
    // Write raw bytes to origin cache for HTTP/S3 on fetch miss (best-effort, default TTL)
    if (is_http || is_s3)
      && !origin_hit
      && let Some(ref ct) = src_ct
    {
      let origin_entry = crate::modules::cache::memory::CacheEntry {
        bytes: src_bytes.clone(),
        content_type: ct.clone(),
      };
      self.cache.set_origin(&image_url, origin_entry, None).await;
    }
    self
      .metrics
      .buffer_size_bytes
      .observe(src_bytes.len() as f64);

    // The label comes from the source, so the content itself decides as well.
    if let Err(e) = self.check_input_content(&src_bytes) {
      guard.complete(Err(e.clone()));
      return Err(e);
    }

    // Decoded images take far more memory than their files, so only a few exist at a time.
    let _transform_slot = self
      .transforms
      .acquire()
      .await
      .map_err(|e| ProxyError::InternalError(e.to_string()))?;

    // 8. Video interception (extract first/seeked frame and continue as PNG)
    let is_video = src_ct
      .as_deref()
      .map(|ct| ct.starts_with("video/"))
      .unwrap_or_else(|| crate::modules::proxy::video::is_video_magic(&src_bytes));

    if is_video
      && self
        .input_disallow
        .contains(&crate::common::config::DisallowedInput::Video)
    {
      guard.complete(Err(ProxyError::TransformDisabled("video".to_string())));
      return Err(ProxyError::TransformDisabled("video".to_string()));
    }

    if is_video {
      use crate::modules::proxy::dto::params::SeekMode;
      use crate::modules::proxy::video::{extract_frame, probe_duration};

      let t_secs = match &params.seek {
        None => 0.0,
        Some(SeekMode::Absolute(s)) => *s,
        Some(SeekMode::Relative(r)) => match probe_duration(&src_bytes, &self.ffprobe_path).await {
          Ok(dur) => dur * r,
          Err(_) => {
            tracing::warn!("ffprobe failed for relative seek, falling back to t=0.0");
            0.0
          }
        },
        Some(SeekMode::Auto) => match probe_duration(&src_bytes, &self.ffprobe_path).await {
          Ok(dur) => dur * 0.5,
          Err(_) => {
            tracing::warn!("ffprobe failed for auto seek, falling back to t=0.0");
            0.0
          }
        },
      };

      match extract_frame(&src_bytes, t_secs, &self.ffmpeg_path).await {
        Ok(frame) => match crate::modules::proxy::video::frame_to_png_bytes(frame) {
          Ok(png_bytes) => {
            src_bytes = png_bytes;
            src_ct = Some("image/png".to_string());
          }
          Err(e) => {
            guard.complete(Err(e.clone()));
            self
              .metrics
              .errors_total
              .with_label_values(&["processing"])
              .inc();
            return Err(e);
          }
        },
        Err(e) => {
          guard.complete(Err(e.clone()));
          self
            .metrics
            .errors_total
            .with_label_values(&["processing"])
            .inc();
          return Err(e);
        }
      }
    }

    // Input disallow check of the declared content type.
    if let Some(ref ct) = src_ct
      && let Err(e) = self.check_input_disallow(ct)
    {
      guard.complete(Err(e.clone()));
      return Err(e);
    }

    // 9. Force pipeline for PDF to rasterize first page even without transform flags.
    let is_pdf =
      src_ct.as_deref() == Some("application/pdf") || (!is_video && src_bytes.starts_with(b"%PDF"));

    // 10. If has_transforms or is_pdf or best_format: run_pipeline(); else resolve_content_type()
    let run_pipeline_flag = params.has_transforms() || is_pdf || needs_best;
    if run_pipeline_flag {
      tracing::info!(
        url = logged_url.as_str(),
        bytes = src_bytes.len(),
        content_type = src_ct.as_deref().unwrap_or(""),
        "transform pipeline start"
      );
    }
    let pipeline_result = if run_pipeline_flag {
      self.metrics.images_in_progress.inc();
      let transform_start = Instant::now();
      let transform_label = if is_video {
        "video"
      } else if is_pdf {
        "pdf"
      } else if needs_best {
        "best"
      } else {
        "resize"
      };
      let result = pipeline::run_pipeline(
        params,
        src_bytes,
        src_ct,
        self.fetcher.clone(),
        &self.output_disallow,
        &self.transform_disallow,
        &self.best_format,
      )
      .await
      .map(|(bytes, ct)| CacheEntry {
        bytes,
        content_type: ct,
      });
      self.metrics.images_in_progress.dec();
      let pipeline_elapsed = transform_start.elapsed().as_secs_f64();
      self
        .metrics
        .request_span_duration_seconds
        .with_label_values(&["processing"])
        .observe(pipeline_elapsed);
      self
        .metrics
        .transform_duration_seconds
        .with_label_values(&[transform_label])
        .observe(pipeline_elapsed);
      if let Ok(ref entry) = result {
        tracing::info!(
          url = logged_url.as_str(),
          bytes = entry.bytes.len(),
          content_type = entry.content_type.as_str(),
          "transform pipeline complete"
        );
      }
      result
    } else {
      resolve_content_type(src_ct.as_deref(), &src_bytes).map(|ct| CacheEntry {
        bytes: src_bytes,
        content_type: ct,
      })
    };

    let entry = match pipeline_result {
      Ok(e) => e,
      Err(e) => {
        guard.complete(Err(e.clone()));
        self
          .metrics
          .errors_total
          .with_label_values(&["processing"])
          .inc();
        return Err(e);
      }
    };

    // 11. Write to cache
    self.cache.set(&prelim_key, entry.clone()).await;

    // 12. Call guard.complete(Ok(entry.clone()))
    guard.complete(Ok(entry.clone()));

    // 13. Return Ok(ProcessResult::Cached(entry, CacheHit::Miss))
    Ok(ProcessResult::Cached(entry, CacheHit::Miss))
  }

  /// Checks the format that the magic bytes show against the input disallow list.
  fn check_input_content(&self, bytes: &[u8]) -> Result<(), ProxyError> {
    use crate::common::config::DisallowedInput;
    if self.input_disallow.is_empty() {
      return Ok(());
    }
    if infer::is_video(bytes) && self.input_disallow.contains(&DisallowedInput::Video) {
      return Err(ProxyError::TransformDisabled("video".to_string()));
    }
    match resolve_content_type(None, bytes) {
      Ok(content_type) => self.check_input_disallow(&content_type),
      Err(_) => Ok(()),
    }
  }

  /// Check if a content-type is in the input disallow list.
  /// Does NOT handle `video/*` MIME types - video is blocked via `DisallowedInput::Video`
  /// before the video extraction path, not through this function.
  /// Returns `Ok(())` for unknown or unrecognized content types.
  fn check_input_disallow(&self, content_type: &str) -> Result<(), ProxyError> {
    use crate::common::config::DisallowedInput;
    let token = match content_type {
      "image/jpeg" => Some(DisallowedInput::Jpeg),
      "image/png" => Some(DisallowedInput::Png),
      "image/gif" => Some(DisallowedInput::Gif),
      "image/webp" => Some(DisallowedInput::Webp),
      "image/avif" => Some(DisallowedInput::Avif),
      "image/jxl" => Some(DisallowedInput::Jxl),
      "image/bmp" => Some(DisallowedInput::Bmp),
      "image/tiff" => Some(DisallowedInput::Tiff),
      "application/pdf" => Some(DisallowedInput::Pdf),
      "image/vnd.adobe.photoshop" => Some(DisallowedInput::Psd),
      _ => None,
    };
    if let Some(t) = token
      && self.input_disallow.contains(&t)
    {
      let name = format!("{t:?}").to_lowercase();
      return Err(ProxyError::TransformDisabled(name));
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::common::config::Configuration;
  use crate::modules::cache::manager::CacheManager;
  use crate::modules::proxy::fetchable::Fetchable;
  use std::net::{Ipv4Addr, SocketAddr};
  use std::sync::Arc;

  fn make_test_configuration() -> Arc<Configuration> {
    Arc::new(Configuration {
      env: crate::common::config::Environment::Development,
      listen_address: SocketAddr::from((Ipv4Addr::UNSPECIFIED, 8080)),
      app_port: 8080,
      hmac_key: None,
      source_url_encryption_key: None,
      sealed_url_key: None,
      allowed_hosts: vec![],
      fetch_timeout_secs: 10,
      fetch_retry_count: 0,
      fetch_retry_delay_ms: 0,
      max_source_bytes: 1_000_000,
      cache_memory_max_mb: 16,
      cache_memory_ttl_secs: 60,
      cache_dir: "/tmp/previewproxy-test".to_string(),
      cache_disk_ttl_secs: 60,
      cache_disk_max_mb: None,
      cache_cleanup_interval_secs: 600,
      s3_enabled: false,
      s3_bucket: None,
      s3_region: "us-east-1".to_string(),
      s3_access_key_id: None,
      s3_secret_access_key: None,
      s3_endpoint: None,
      local_enabled: false,
      local_base_dir: None,
      ffmpeg_path: "ffmpeg".to_string(),
      ffprobe_path: "ffprobe".to_string(),
      cors_allow_origin: vec!["*".to_string()],
      cors_max_age_secs: 600,
      max_concurrent_requests: 256,
      max_concurrent_transforms: 4,
      input_disallow: std::collections::HashSet::new(),
      output_disallow: std::collections::HashSet::new(),
      transform_disallow: std::collections::HashSet::new(),
      url_aliases: None,
      best_format: Default::default(),
      prometheus_bind: None,
      prometheus_namespace: String::new(),
      fallback_image_data: None,
      fallback_image_path: None,
      fallback_image_url: None,
      fallback_image_http_code: 200,
      fallback_image_ttl: None,
      ttl: 86400,
      default_source_url: None,
    })
  }

  struct MockFetcher {
    error: ProxyError,
  }

  #[async_trait::async_trait]
  impl Fetchable for MockFetcher {
    async fn fetch(&self, _url: &str) -> Result<(Vec<u8>, Option<String>), ProxyError> {
      Err(self.error.clone())
    }
  }

  fn make_service_with_allowlist(allowed_hosts: Vec<String>) -> ProxyService {
    let fetcher: Arc<dyn Fetchable> = Arc::new(MockFetcher {
      error: ProxyError::InvalidParams("source not configured".to_string()),
    });
    let mut cfg = (*make_test_configuration()).clone();
    cfg.allowed_hosts = allowed_hosts.clone();
    let cfg = Arc::new(cfg);
    let cache = CacheManager::new(&cfg, crate::modules::metrics::Metrics::new(""));
    ProxyService {
      fetcher,
      http_fetcher: Arc::new(
        crate::modules::proxy::sources::http::HttpFetcher::new(
          10,
          1_000_000,
          Arc::new(crate::modules::security::allowlist::Allowlist::new(vec![])),
          true,
        )
        .with_private_ip_check(false),
      ),
      cache,
      allowlist: Arc::new(Allowlist::new(allowed_hosts)),
      hmac_key: None,
      source_url_encryption_key: None,
      sealed_url_key: None,
      default_source_url: None,
      ffmpeg_path: "ffmpeg".to_string(),
      ffprobe_path: "ffprobe".to_string(),
      max_source_bytes: 1_000_000,
      input_disallow: std::collections::HashSet::new(),
      output_disallow: std::collections::HashSet::new(),
      transform_disallow: std::collections::HashSet::new(),
      best_format: crate::common::config::BestFormatConfig::default(),
      metrics: crate::modules::metrics::Metrics::new(""),
      transforms: Arc::new(tokio::sync::Semaphore::new(4)),
    }
  }

  #[tokio::test]
  async fn test_s3_image_url_skips_allowlist() {
    // Allowlist only allows "example.com"; s3:/ URL should bypass allowlist entirely.
    let svc = make_service_with_allowlist(vec!["example.com".to_string()]);
    let params = TransformParams::default();
    let result = svc
      .process(
        params,
        "s3:/some/key.jpg".to_string(),
        SourceForm::Plain,
        Arc::new(tokio::sync::Semaphore::new(1))
          .try_acquire_owned()
          .unwrap(),
        std::time::Instant::now(),
      )
      .await;
    // Should NOT be HostNotAllowed - it should reach the fetcher and return the mock error.
    assert!(
      !matches!(result, Err(ProxyError::HostNotAllowed)),
      "expected s3 URL to bypass allowlist, but got HostNotAllowed"
    );
  }

  #[tokio::test]
  async fn test_local_watermark_url_skips_allowlist() {
    // Allowlist only allows "example.com"; local:/ watermark URL should bypass allowlist.
    let svc = make_service_with_allowlist(vec!["example.com".to_string()]);
    // Use a mock HTTP image URL that IS allowed, with a local:/ watermark.
    // But since the fetcher is a mock that always errors, we just verify not HostNotAllowed.
    // Actually, the image URL is also not http - let's use a non-http image too to keep it simple.
    let params = TransformParams {
      wm: Some("local:/watermarks/logo.png".to_string()),
      ..TransformParams::default()
    };
    let result = svc
      .process(
        params,
        "s3:/images/photo.jpg".to_string(),
        SourceForm::Plain,
        Arc::new(tokio::sync::Semaphore::new(1))
          .try_acquire_owned()
          .unwrap(),
        std::time::Instant::now(),
      )
      .await;
    assert!(
      !matches!(result, Err(ProxyError::HostNotAllowed)),
      "expected local:/ watermark to bypass allowlist, but got HostNotAllowed"
    );
  }

  #[tokio::test]
  async fn test_video_content_type_triggers_video_decode_error() {
    struct VideoMockFetcher;

    #[async_trait::async_trait]
    impl Fetchable for VideoMockFetcher {
      async fn fetch(&self, _url: &str) -> Result<(Vec<u8>, Option<String>), ProxyError> {
        let mut bytes = vec![0x00, 0x00, 0x00, 0x20];
        bytes.extend_from_slice(b"ftyp");
        bytes.extend(vec![0u8; 100]);
        Ok((bytes, Some("video/mp4".to_string())))
      }
    }

    let cfg = make_test_configuration();
    let fetcher: Arc<dyn Fetchable> = Arc::new(VideoMockFetcher);
    let cache = CacheManager::new(&cfg, crate::modules::metrics::Metrics::new(""));
    let svc = ProxyService {
      fetcher,
      http_fetcher: Arc::new(
        crate::modules::proxy::sources::http::HttpFetcher::new(
          10,
          1_000_000,
          Arc::new(crate::modules::security::allowlist::Allowlist::new(vec![])),
          true,
        )
        .with_private_ip_check(false),
      ),
      cache,
      allowlist: Arc::new(Allowlist::new(vec![])),
      hmac_key: None,
      source_url_encryption_key: None,
      sealed_url_key: None,
      default_source_url: None,
      ffmpeg_path: "ffmpeg".to_string(),
      ffprobe_path: "ffprobe".to_string(),
      max_source_bytes: 1_000_000,
      input_disallow: std::collections::HashSet::new(),
      output_disallow: std::collections::HashSet::new(),
      transform_disallow: std::collections::HashSet::new(),
      best_format: crate::common::config::BestFormatConfig::default(),
      metrics: crate::modules::metrics::Metrics::new(""),
      transforms: Arc::new(tokio::sync::Semaphore::new(4)),
    };

    let params = TransformParams::default();
    let result = svc
      .process(
        params,
        "s3:/v.mp4".to_string(),
        SourceForm::Plain,
        Arc::new(tokio::sync::Semaphore::new(1))
          .try_acquire_owned()
          .unwrap(),
        std::time::Instant::now(),
      )
      .await;
    assert!(
      matches!(result, Err(ProxyError::VideoDecodeError)),
      "expected VideoDecodeError for invalid video content"
    );
  }

  #[tokio::test]
  async fn test_video_disallowed_returns_transform_disabled() {
    use crate::common::config::DisallowedInput;

    struct VideoMockFetcher2;
    #[async_trait::async_trait]
    impl Fetchable for VideoMockFetcher2 {
      async fn fetch(&self, _url: &str) -> Result<(Vec<u8>, Option<String>), ProxyError> {
        let mut bytes = vec![0x00, 0x00, 0x00, 0x20];
        bytes.extend_from_slice(b"ftyp");
        bytes.extend(vec![0u8; 100]);
        Ok((bytes, Some("video/mp4".to_string())))
      }
    }

    let cfg = make_test_configuration();
    let fetcher: Arc<dyn Fetchable> = Arc::new(VideoMockFetcher2);
    let cache = CacheManager::new(&cfg, crate::modules::metrics::Metrics::new(""));
    let mut input_disallow = std::collections::HashSet::new();
    input_disallow.insert(DisallowedInput::Video);
    let svc = ProxyService {
      fetcher,
      http_fetcher: Arc::new(
        crate::modules::proxy::sources::http::HttpFetcher::new(
          10,
          1_000_000,
          Arc::new(crate::modules::security::allowlist::Allowlist::new(vec![])),
          true,
        )
        .with_private_ip_check(false),
      ),
      cache,
      allowlist: Arc::new(Allowlist::new(vec![])),
      hmac_key: None,
      source_url_encryption_key: None,
      sealed_url_key: None,
      default_source_url: None,
      ffmpeg_path: "ffmpeg".to_string(),
      ffprobe_path: "ffprobe".to_string(),
      max_source_bytes: 1_000_000,
      input_disallow,
      output_disallow: std::collections::HashSet::new(),
      transform_disallow: std::collections::HashSet::new(),
      best_format: crate::common::config::BestFormatConfig::default(),
      metrics: crate::modules::metrics::Metrics::new(""),
      transforms: Arc::new(tokio::sync::Semaphore::new(4)),
    };
    let params = TransformParams::default();
    let result = svc
      .process(
        params,
        "s3:/v.mp4".to_string(),
        SourceForm::Plain,
        Arc::new(tokio::sync::Semaphore::new(1))
          .try_acquire_owned()
          .unwrap(),
        std::time::Instant::now(),
      )
      .await;
    assert!(
      matches!(result, Err(ProxyError::TransformDisabled(_))),
      "expected TransformDisabled for disallowed video input, got: {result:?}"
    );
  }
}

#[cfg(test)]
mod streaming_tests {
  use super::*;
  use crate::modules::cache::manager::CacheManager;
  use crate::modules::proxy::dto::params::TransformParams;
  use crate::modules::proxy::sources::http::HttpFetcher;
  use crate::modules::security::allowlist::Allowlist;
  use futures::StreamExt;
  use std::sync::Arc;
  use tokio::sync::Semaphore;
  use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

  #[tokio::test]
  async fn security_chunked_stream_limit() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
      let (mut socket, _) = listener.accept().await.unwrap();
      let mut request = [0; 4096];
      let _request_len = socket.read(&mut request).await.unwrap();
      let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\nc8\r\n{}\r\n0\r\n\r\n",
        "a".repeat(200)
      );
      socket.write_all(response.as_bytes()).await.unwrap();
    });
    let (svc, cache) = make_svc(50);
    let url = format!("http://{address}/image.png");
    let result = svc
      .process(
        TransformParams::default(),
        url.clone(),
        SourceForm::Plain,
        permit(),
        std::time::Instant::now(),
      )
      .await
      .unwrap();
    let ProcessResult::Stream { mut body, .. } = result else {
      panic!("expected stream")
    };
    let mut forwarded = 0;
    let mut exceeded = false;
    while let Some(chunk) = body.next().await {
      match chunk {
        Ok(bytes) => forwarded += bytes.len(),
        Err(ProxyError::SourceTooLarge) => exceeded = true,
        Err(error) => panic!("unexpected error: {error}"),
      }
    }
    assert!(exceeded);
    assert!(forwarded <= 50);
    let key = CacheManager::preliminary_key(&TransformParams::default().canonical_string(&url));
    assert!(cache.get(&key).await.0.is_none());
  }

  fn make_svc(max_bytes: u64) -> (ProxyService, Arc<CacheManager>) {
    let cfg = Arc::new(crate::common::config::Configuration {
      env: crate::common::config::Environment::Development,
      listen_address: "0.0.0.0:8080".parse().unwrap(),
      app_port: 8080,
      hmac_key: None,
      source_url_encryption_key: None,
      sealed_url_key: None,
      allowed_hosts: vec![],
      fetch_timeout_secs: 10,
      fetch_retry_count: 0,
      fetch_retry_delay_ms: 0,
      max_source_bytes: max_bytes,
      cache_memory_max_mb: 16,
      cache_memory_ttl_secs: 60,
      cache_dir: "/tmp/previewproxy-svc-stream-test".to_string(),
      cache_disk_ttl_secs: 0,
      cache_disk_max_mb: None,
      cache_cleanup_interval_secs: 600,
      s3_enabled: false,
      s3_bucket: None,
      s3_region: "us-east-1".to_string(),
      s3_access_key_id: None,
      s3_secret_access_key: None,
      s3_endpoint: None,
      local_enabled: false,
      local_base_dir: None,
      ffmpeg_path: "ffmpeg".to_string(),
      ffprobe_path: "ffprobe".to_string(),
      cors_allow_origin: vec!["*".to_string()],
      cors_max_age_secs: 600,
      max_concurrent_requests: 256,
      max_concurrent_transforms: 4,
      input_disallow: std::collections::HashSet::new(),
      output_disallow: std::collections::HashSet::new(),
      transform_disallow: std::collections::HashSet::new(),
      url_aliases: None,
      best_format: Default::default(),
      prometheus_bind: None,
      prometheus_namespace: String::new(),
      fallback_image_data: None,
      fallback_image_path: None,
      fallback_image_url: None,
      fallback_image_http_code: 200,
      fallback_image_ttl: None,
      ttl: 86400,
      default_source_url: None,
    });
    let http = Arc::new(
      HttpFetcher::new(10, max_bytes, Arc::new(Allowlist::new(vec![])), true)
        .with_private_ip_check(false),
    );
    let cache = CacheManager::new(&cfg, crate::modules::metrics::Metrics::new(""));
    let svc = ProxyService {
      fetcher: http.clone(),
      http_fetcher: http,
      cache: cache.clone(),
      allowlist: Arc::new(Allowlist::new(vec![])),
      hmac_key: None,
      source_url_encryption_key: None,
      sealed_url_key: None,
      default_source_url: None,
      ffmpeg_path: "ffmpeg".to_string(),
      ffprobe_path: "ffprobe".to_string(),
      max_source_bytes: max_bytes,
      input_disallow: std::collections::HashSet::new(),
      output_disallow: std::collections::HashSet::new(),
      transform_disallow: std::collections::HashSet::new(),
      best_format: crate::common::config::BestFormatConfig::default(),
      metrics: crate::modules::metrics::Metrics::new(""),
      transforms: Arc::new(tokio::sync::Semaphore::new(4)),
    };
    (svc, cache)
  }

  fn permit() -> tokio::sync::OwnedSemaphorePermit {
    Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap()
  }

  #[tokio::test]
  async fn test_streaming_passthrough_no_transforms() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(vec![1u8; 50])
          .insert_header("content-type", "image/png"),
      )
      .mount(&server)
      .await;
    let (svc, _) = make_svc(1_000_000);
    let result = svc
      .process(
        TransformParams::default(),
        server.uri(),
        SourceForm::Plain,
        permit(),
        std::time::Instant::now(),
      )
      .await
      .unwrap();
    assert!(matches!(result, ProcessResult::Stream { .. }));
  }

  #[tokio::test]
  async fn test_streaming_falls_back_for_non_image() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(b"<html>".to_vec())
          .insert_header("content-type", "text/html"),
      )
      .mount(&server)
      .await;
    let (svc, _) = make_svc(1_000_000);
    let result = svc
      .process(
        TransformParams::default(),
        server.uri(),
        SourceForm::Plain,
        permit(),
        std::time::Instant::now(),
      )
      .await;
    assert!(matches!(result, Err(ProxyError::NotAnImage)));
  }

  #[tokio::test]
  async fn test_streaming_falls_back_for_video() {
    let server = MockServer::start().await;
    let mut body = vec![0x00, 0x00, 0x00, 0x20];
    body.extend_from_slice(b"ftyp");
    body.extend(vec![0u8; 100]);
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(body)
          .insert_header("content-type", "video/mp4"),
      )
      .mount(&server)
      .await;
    let (svc, _) = make_svc(1_000_000);
    let result = svc
      .process(
        TransformParams::default(),
        server.uri(),
        SourceForm::Plain,
        permit(),
        std::time::Instant::now(),
      )
      .await;
    assert!(
      matches!(result, Err(ProxyError::VideoDecodeError)),
      "expected VideoDecodeError proving video fell through to buffered path, got: {:?}",
      result
    );
  }

  #[tokio::test]
  async fn test_streaming_falls_back_for_pdf() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(b"%PDF-1.4 fake".to_vec())
          .insert_header("content-type", "application/pdf"),
      )
      .mount(&server)
      .await;
    let (svc, _) = make_svc(1_000_000);
    let result = svc
      .process(
        TransformParams::default(),
        server.uri(),
        SourceForm::Plain,
        permit(),
        std::time::Instant::now(),
      )
      .await;
    assert!(matches!(result, Err(ProxyError::PdfRenderError)));
  }

  #[tokio::test]
  async fn test_cache_not_written_when_client_drops_stream_early() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(vec![1u8; 8_000_000])
          .insert_header("content-type", "image/png"),
      )
      .mount(&server)
      .await;
    let (svc, cache) = make_svc(20_000_000);
    let url = server.uri();
    let result = svc
      .process(
        TransformParams::default(),
        url.clone(),
        SourceForm::Plain,
        permit(),
        std::time::Instant::now(),
      )
      .await
      .unwrap();
    if let ProcessResult::Stream { body, .. } = result {
      drop(body);
      tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    let canonical = TransformParams::default().canonical_string(&url);
    let prelim_key = CacheManager::preliminary_key(&canonical);
    let (entry, _) = cache.get(&prelim_key).await;
    assert!(
      entry.is_none(),
      "cache must not be written when stream is dropped before exhaustion"
    );
  }

  #[tokio::test]
  async fn test_streaming_falls_back_for_s3() {
    let (svc, _) = make_svc(1_000_000);
    let result = svc
      .process(
        TransformParams::default(),
        "s3:/some/key.jpg".to_string(),
        SourceForm::Plain,
        permit(),
        std::time::Instant::now(),
      )
      .await;
    assert!(!matches!(result, Ok(ProcessResult::Stream { .. })));
  }

  #[tokio::test]
  async fn test_cache_written_after_clean_stream() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(vec![1u8; 20])
          .insert_header("content-type", "image/png"),
      )
      .mount(&server)
      .await;
    let (svc, cache) = make_svc(1_000_000);
    let url = server.uri();
    let result = svc
      .process(
        TransformParams::default(),
        url.clone(),
        SourceForm::Plain,
        permit(),
        std::time::Instant::now(),
      )
      .await
      .unwrap();
    if let ProcessResult::Stream { mut body, .. } = result {
      while body.next().await.is_some() {}
      drop(body);
      tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    let canonical = TransformParams::default().canonical_string(&url);
    let prelim_key = CacheManager::preliminary_key(&canonical);
    let (entry, _) = cache.get(&prelim_key).await;
    assert!(
      entry.is_some(),
      "cache entry should exist after clean stream"
    );
  }

  #[tokio::test]
  async fn test_streaming_input_disallowed_returns_transform_disabled() {
    use crate::common::config::DisallowedInput;

    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(vec![1u8; 50])
          .insert_header("content-type", "image/png"),
      )
      .mount(&server)
      .await;

    let (mut svc, _cache) = make_svc(1_000_000);
    svc.input_disallow.insert(DisallowedInput::Png);

    let result = svc
      .process(
        TransformParams::default(),
        format!("{}/img.png", server.uri()),
        SourceForm::Plain,
        permit(),
        std::time::Instant::now(),
      )
      .await;

    assert!(
      matches!(result, Err(ProxyError::TransformDisabled(_))),
      "expected TransformDisabled for disallowed PNG in streaming path, got: {result:?}"
    );
  }

  #[tokio::test]
  async fn test_input_disallowed_by_content_under_another_label() {
    use crate::common::config::DisallowedInput;

    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(b"II*\x00\x08\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00".to_vec())
          .insert_header("content-type", "image/png"),
      )
      .mount(&server)
      .await;

    let (mut svc, _cache) = make_svc(1_000_000);
    svc.input_disallow.insert(DisallowedInput::Tiff);
    let result = svc
      .process(
        TransformParams::default(),
        format!("{}/img.png", server.uri()),
        SourceForm::Plain,
        permit(),
        std::time::Instant::now(),
      )
      .await;
    assert!(matches!(result, Err(ProxyError::TransformDisabled(_))));
  }

  #[tokio::test]
  async fn test_permit_stays_taken_after_the_caller_gives_up() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(vec![1u8; 50])
          .insert_header("content-type", "image/png")
          .set_delay(std::time::Duration::from_millis(600)),
      )
      .mount(&server)
      .await;

    let (svc, _cache) = make_svc(1_000_000);
    let permits = Arc::new(Semaphore::new(1));
    let request = svc.process(
      TransformParams {
        w: Some(10),
        ..Default::default()
      },
      format!("{}/img.png", server.uri()),
      SourceForm::Plain,
      permits.clone().try_acquire_owned().unwrap(),
      std::time::Instant::now(),
    );
    let gave_up = tokio::time::timeout(std::time::Duration::from_millis(100), request).await;
    assert!(gave_up.is_err());
    assert_eq!(permits.available_permits(), 0);

    let released = tokio::time::timeout(std::time::Duration::from_secs(5), permits.acquire()).await;
    assert!(released.is_ok(), "the permit returns when the work ends");
  }

  #[tokio::test]
  async fn test_client_that_stops_reading_releases_the_permit() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(vec![1u8; 8_000_000])
          .insert_header("content-type", "image/png"),
      )
      .mount(&server)
      .await;

    let (svc, _cache) = make_svc(20_000_000);
    let permits = Arc::new(Semaphore::new(1));
    let result = svc
      .process(
        TransformParams::default(),
        format!("{}/img.png", server.uri()),
        SourceForm::Plain,
        permits.clone().try_acquire_owned().unwrap(),
        std::time::Instant::now(),
      )
      .await
      .unwrap();
    let released = tokio::time::timeout(CLIENT_STALL_TIMEOUT * 2, permits.acquire()).await;
    assert!(released.is_ok());

    let ProcessResult::Stream { body, .. } = result else {
      panic!("expected a stream");
    };
    let parts: Vec<_> = body.collect().await;
    assert!(matches!(parts.last(), Some(Err(_))), "a cut body must fail");
  }

  #[tokio::test]
  async fn test_cache_not_written_when_max_bytes_exceeded() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(vec![1u8; 200])
          .insert_header("content-type", "image/png"),
      )
      .mount(&server)
      .await;
    let (svc, cache) = make_svc(50);
    let url = server.uri();
    let result = svc
      .process(
        TransformParams::default(),
        url.clone(),
        SourceForm::Plain,
        permit(),
        std::time::Instant::now(),
      )
      .await;
    assert!(matches!(result, Err(ProxyError::SourceTooLarge)));
    let canonical = TransformParams::default().canonical_string(&url);
    let prelim_key = CacheManager::preliminary_key(&canonical);
    let (entry, _) = cache.get(&prelim_key).await;
    assert!(entry.is_none());
  }
}

#[cfg(test)]
mod url_resolution_tests {
  use super::*;

  fn svc_with_defaults(
    default_source_url: Option<String>,
    enc_key: Option<Vec<u8>>,
  ) -> ProxyService {
    use crate::common::config::Configuration;
    use crate::modules::cache::manager::CacheManager;
    use crate::modules::proxy::sources::http::HttpFetcher;
    use crate::modules::security::allowlist::Allowlist;
    use std::net::{Ipv4Addr, SocketAddr};

    let cfg = Arc::new(Configuration {
      env: crate::common::config::Environment::Development,
      listen_address: SocketAddr::from((Ipv4Addr::UNSPECIFIED, 8080)),
      app_port: 8080,
      hmac_key: None,
      source_url_encryption_key: enc_key.clone(),
      sealed_url_key: None,
      allowed_hosts: vec![],
      fetch_timeout_secs: 10,
      fetch_retry_count: 0,
      fetch_retry_delay_ms: 0,
      max_source_bytes: 1_000_000,
      cache_memory_max_mb: 16,
      cache_memory_ttl_secs: 60,
      cache_dir: "/tmp/previewproxy-url-test".to_string(),
      cache_disk_ttl_secs: 60,
      cache_disk_max_mb: None,
      cache_cleanup_interval_secs: 600,
      s3_enabled: false,
      s3_bucket: None,
      s3_region: "us-east-1".to_string(),
      s3_access_key_id: None,
      s3_secret_access_key: None,
      s3_endpoint: None,
      local_enabled: false,
      local_base_dir: None,
      ffmpeg_path: "ffmpeg".to_string(),
      ffprobe_path: "ffprobe".to_string(),
      cors_allow_origin: vec!["*".to_string()],
      cors_max_age_secs: 600,
      max_concurrent_requests: 256,
      max_concurrent_transforms: 4,
      input_disallow: std::collections::HashSet::new(),
      output_disallow: std::collections::HashSet::new(),
      transform_disallow: std::collections::HashSet::new(),
      url_aliases: None,
      best_format: Default::default(),
      prometheus_bind: None,
      prometheus_namespace: String::new(),
      fallback_image_data: None,
      fallback_image_path: None,
      fallback_image_url: None,
      fallback_image_http_code: 200,
      fallback_image_ttl: None,
      ttl: 86400,
      default_source_url: default_source_url.clone(),
    });
    let http = Arc::new(
      HttpFetcher::new(10, 1_000_000, Arc::new(Allowlist::new(vec![])), true)
        .with_private_ip_check(false),
    );
    let cache = CacheManager::new(&cfg, crate::modules::metrics::Metrics::new(""));
    ProxyService {
      fetcher: http.clone(),
      http_fetcher: http,
      cache,
      allowlist: Arc::new(Allowlist::new(vec![])),
      hmac_key: None,
      source_url_encryption_key: enc_key,
      sealed_url_key: None,
      default_source_url,
      ffmpeg_path: "ffmpeg".to_string(),
      ffprobe_path: "ffprobe".to_string(),
      max_source_bytes: 1_000_000,
      input_disallow: std::collections::HashSet::new(),
      output_disallow: std::collections::HashSet::new(),
      transform_disallow: std::collections::HashSet::new(),
      best_format: crate::common::config::BestFormatConfig::default(),
      metrics: crate::modules::metrics::Metrics::new(""),
      transforms: Arc::new(tokio::sync::Semaphore::new(4)),
    }
  }

  #[test]
  fn security_default_path_and_encryption_errors() {
    let svc = svc_with_defaults(Some("https://example.com/base".into()), Some(vec![0; 32]));
    for path in ["../secret", "%2e%2e/secret", "a\\secret"] {
      assert!(matches!(
        svc.resolve_url(path, SourceForm::Plain, &TransformParams::default()),
        Err(ProxyError::InvalidParams(_))
      ));
    }
    for blob in ["!", "AAAA", ""] {
      assert!(
        matches!(svc.resolve_url(blob, SourceForm::Encrypted, &TransformParams::default()), Err(ProxyError::InvalidParams(m)) if m == "invalid encrypted url")
      );
    }
  }

  #[test]
  fn test_resolve_url_absolute_http_unchanged() {
    let svc = svc_with_defaults(None, None);
    let result = svc
      .resolve_url(
        "https://cdn.example.com/img.jpg",
        SourceForm::Plain,
        &TransformParams::default(),
      )
      .unwrap();
    assert_eq!(result, "https://cdn.example.com/img.jpg");
  }

  #[test]
  fn test_resolve_url_s3_unchanged() {
    let svc = svc_with_defaults(None, None);
    let result = svc
      .resolve_url(
        "s3:/bucket/key.jpg",
        SourceForm::Plain,
        &TransformParams::default(),
      )
      .unwrap();
    assert_eq!(result, "s3:/bucket/key.jpg");
  }

  #[test]
  fn test_resolve_url_local_unchanged() {
    let svc = svc_with_defaults(None, None);
    let result = svc
      .resolve_url(
        "local:/images/img.jpg",
        SourceForm::Plain,
        &TransformParams::default(),
      )
      .unwrap();
    assert_eq!(result, "local:/images/img.jpg");
  }

  #[test]
  fn test_resolve_url_alias_unchanged() {
    let svc = svc_with_defaults(None, None);
    let result = svc
      .resolve_url(
        "mycdn:/img.jpg",
        SourceForm::Plain,
        &TransformParams::default(),
      )
      .unwrap();
    assert_eq!(result, "mycdn:/img.jpg");
  }

  #[test]
  fn test_resolve_url_relative_prepends_base() {
    let svc = svc_with_defaults(Some("https://cdn.example.com".to_string()), None);
    let result = svc
      .resolve_url("/photo.jpg", SourceForm::Plain, &TransformParams::default())
      .unwrap();
    assert_eq!(result, "https://cdn.example.com/photo.jpg");
  }

  #[test]
  fn test_resolve_url_relative_base_trailing_slash() {
    let svc = svc_with_defaults(Some("https://cdn.example.com/".to_string()), None);
    let result = svc
      .resolve_url("/photo.jpg", SourceForm::Plain, &TransformParams::default())
      .unwrap();
    assert_eq!(result, "https://cdn.example.com/photo.jpg");
  }

  #[test]
  fn test_resolve_url_relative_no_leading_slash() {
    let svc = svc_with_defaults(Some("https://cdn.example.com".to_string()), None);
    let result = svc
      .resolve_url("photo.jpg", SourceForm::Plain, &TransformParams::default())
      .unwrap();
    assert_eq!(result, "https://cdn.example.com/photo.jpg");
  }

  #[test]
  fn test_resolve_url_relative_no_default_errors() {
    let svc = svc_with_defaults(None, None);
    let result = svc.resolve_url("/photo.jpg", SourceForm::Plain, &TransformParams::default());
    assert!(
      matches!(result, Err(ProxyError::InvalidParams(ref m)) if m.contains("Invalid source URL")),
      "got: {:?}",
      result
    );
  }

  #[test]
  fn test_resolve_url_encrypted_decrypts() {
    let key = b"01234567890123456789012345678901".to_vec();
    let plaintext = "https://cdn.example.com/img.jpg";
    let blob = crate::modules::security::encryption::encrypt(&key, plaintext).unwrap();
    let svc = svc_with_defaults(None, Some(key));
    let result = svc
      .resolve_url(&blob, SourceForm::Encrypted, &TransformParams::default())
      .unwrap();
    assert_eq!(result, plaintext);
  }

  #[test]
  fn test_resolve_url_encrypted_no_key_errors() {
    let svc = svc_with_defaults(None, None);
    let result = svc.resolve_url(
      "someblob",
      SourceForm::Encrypted,
      &TransformParams::default(),
    );
    assert!(
      matches!(result, Err(ProxyError::InvalidParams(ref m)) if m == "invalid encrypted url"),
      "got: {:?}",
      result
    );
  }

  #[test]
  fn test_resolve_url_encrypted_then_relative_prepends_base() {
    let key = b"01234567890123456789012345678901".to_vec();
    let blob = crate::modules::security::encryption::encrypt(&key, "/photo.jpg").unwrap();
    let svc = svc_with_defaults(Some("https://cdn.example.com".to_string()), Some(key));
    let result = svc
      .resolve_url(&blob, SourceForm::Encrypted, &TransformParams::default())
      .unwrap();
    assert_eq!(result, "https://cdn.example.com/photo.jpg");
  }
}
