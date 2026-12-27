use crate::common::config::Config;
use crate::common::errors::ProxyError;
use crate::modules::AppState;
use crate::modules::cache::manager::CacheHit;
use crate::modules::cache::memory::CacheEntry;
use crate::modules::proxy::fallback::FallbackImage;
use crate::modules::proxy::{
  dto::{
    ProcessResult,
    params::{TransformParams, from_query},
  },
  service::{ProxyService, SourceForm},
};
use axum::{
  Router,
  extract::{Path, Query, State},
  http::{HeaderMap, StatusCode, header},
  response::{IntoResponse, Response},
  routing::get,
};
use futures::StreamExt;
use std::collections::HashMap;
use std::time::Instant;
use tokio::sync::OwnedSemaphorePermit;

/// Registers the two proxy entry points:
/// - `GET /proxy?url=<image_url>&<params>` - query-string style
/// - `GET /<params>/<image_url>` - path style (params encoded in path prefix)
pub fn router() -> Router<AppState> {
  Router::new()
    .route("/proxy", get(handle_query))
    .route("/{*path}", get(handle_path))
    .layer(axum::middleware::map_response(
      |mut response: Response| async move {
        secure_headers(response.headers_mut());
        response
      },
    ))
}

/// Handles `GET /proxy?url=...` requests.
///
/// Acquires a concurrency permit before processing; returns 503 with
/// `Retry-After: 1` immediately if all permits are exhausted.
async fn handle_query(
  State(state): State<AppState>,
  Query(query): Query<HashMap<String, String>>,
) -> Response {
  let queued_at = Instant::now();
  let permit = match state.concurrency.clone().try_acquire_owned() {
    Ok(p) => p,
    Err(_) => return concurrency_limit_response(&state),
  };
  let resp = handle_query_inner(state.clone(), query, permit, queued_at)
    .await
    .unwrap_or_else(|e| e.into_response());
  state
    .metrics
    .status_codes_total
    .with_label_values(&[resp.status().as_str()])
    .inc();
  resp
}

/// Handles `GET /<params>/<image_url>` requests.
///
/// Path params are parsed from the URL prefix; any additional query-string
/// params are merged in (query-string wins on conflicts). Acquires a
/// concurrency permit with the same 503 behaviour as `handle_query`.
async fn handle_path(
  State(state): State<AppState>,
  Path(path): Path<String>,
  Query(query): Query<HashMap<String, String>>,
) -> Response {
  let queued_at = Instant::now();
  let permit = match state.concurrency.clone().try_acquire_owned() {
    Ok(p) => p,
    Err(_) => return concurrency_limit_response(&state),
  };
  let resp = handle_path_inner(state.clone(), path, query, permit, queued_at)
    .await
    .unwrap_or_else(|e| e.into_response());
  state
    .metrics
    .status_codes_total
    .with_label_values(&[resp.status().as_str()])
    .inc();
  resp
}

async fn handle_query_inner(
  state: AppState,
  query: HashMap<String, String>,
  permit: OwnedSemaphorePermit,
  queued_at: Instant,
) -> Result<Response, ProxyError> {
  let (raw_url, form) = match (query.get("sealed"), query.get("url")) {
    (Some(token), _) => (token.clone(), SourceForm::Sealed),
    (None, Some(url)) if query.contains_key("enc") => (url.clone(), SourceForm::Encrypted),
    (None, Some(url)) => (url.clone(), SourceForm::Plain),
    (None, None) => {
      return Err(ProxyError::InvalidParams(
        "missing `url` query param".to_string(),
      ));
    }
  };
  let params = from_query(&query)?;
  let service = ProxyService::new(&state);
  let result = service
    .process(params, raw_url, form, permit, queued_at)
    .await;
  match result {
    Ok(r) => Ok(build_response(r, &state.cfg)),
    Err(ref e) if is_upstream_error(e) => {
      if let Some(fallback) = &state.fallback {
        Ok(build_fallback_response(fallback, e, &state.cfg))
      } else {
        Err(result.unwrap_err())
      }
    }
    Err(e) => Err(e),
  }
}

async fn handle_path_inner(
  state: AppState,
  path: String,
  query: HashMap<String, String>,
  permit: OwnedSemaphorePermit,
  queued_at: Instant,
) -> Result<Response, ProxyError> {
  let (mut params, raw_url) = TransformParams::from_path(&path)?;
  let (raw_url, form) = if let Some(blob) = raw_url.strip_prefix("enc/") {
    (blob.to_string(), SourceForm::Encrypted)
  } else if let Some(token) = raw_url.strip_prefix("sealed/") {
    (token.to_string(), SourceForm::Sealed)
  } else {
    (raw_url, SourceForm::Plain)
  };
  if !query.is_empty() {
    let query_params = from_query(&query)?;
    params.merge_from(query_params);
  }
  let svc = ProxyService::new(&state);
  let result = svc.process(params, raw_url, form, permit, queued_at).await;
  match result {
    Ok(r) => Ok(build_response(r, &state.cfg)),
    Err(ref e) if is_upstream_error(e) => {
      if let Some(fallback) = &state.fallback {
        Ok(build_fallback_response(fallback, e, &state.cfg))
      } else {
        Err(result.unwrap_err())
      }
    }
    Err(e) => Err(e),
  }
}

fn is_upstream_error(e: &ProxyError) -> bool {
  matches!(
    e,
    ProxyError::UpstreamNotFound | ProxyError::UpstreamTimeout | ProxyError::TooManyRedirects
  )
}

fn secure_headers(headers: &mut HeaderMap) {
  headers.insert("x-content-type-options", "nosniff".parse().unwrap());
  if headers
    .get(header::CONTENT_TYPE)
    .and_then(|value| value.to_str().ok())
    .is_some_and(|value| {
      value
        .split(';')
        .next()
        .unwrap_or(value)
        .trim()
        .eq_ignore_ascii_case("image/svg+xml")
    })
  {
    headers.insert(
      "content-security-policy",
      "default-src 'none'; style-src 'unsafe-inline'; sandbox"
        .parse()
        .unwrap(),
    );
  }
}

fn concurrency_limit_response(state: &AppState) -> Response {
  tracing::warn!("503 Service Unavailable - concurrency limit reached");
  let response = (
    StatusCode::SERVICE_UNAVAILABLE,
    [(header::RETRY_AFTER, "1")],
    axum::body::Body::empty(),
  )
    .into_response();
  state
    .metrics
    .status_codes_total
    .with_label_values(&[response.status().as_str()])
    .inc();
  response
}

fn build_fallback_response(fallback: &FallbackImage, err: &ProxyError, cfg: &Config) -> Response {
  let ttl = cfg.fallback_image_ttl.unwrap_or(cfg.ttl);
  let cache_control = format!("public, max-age={ttl}");

  let status = if cfg.fallback_image_http_code == 0 {
    err.clone().into_response().status()
  } else {
    StatusCode::from_u16(cfg.fallback_image_http_code).unwrap_or(StatusCode::OK)
  };

  let ct: axum::http::HeaderValue = fallback
    .content_type
    .parse()
    .unwrap_or_else(|_| "application/octet-stream".parse().unwrap());

  let mut headers = HeaderMap::new();
  headers.insert(header::CONTENT_TYPE, ct);
  headers.insert(header::CONTENT_LENGTH, fallback.bytes.len().into());
  headers.insert(header::CACHE_CONTROL, cache_control.parse().unwrap());
  headers.insert("x-fallback", "true".parse().unwrap());

  secure_headers(&mut headers);
  (status, headers, fallback.bytes.clone()).into_response()
}

/// Converts a `ProcessResult` into an HTTP response.
/// Cached results get `Cache-Control` and `X-Cache: HIT-L1/HIT-L2` headers.
/// Streamed results get `X-Cache: MISS` and body is forwarded as a chunked stream.
fn build_response(result: ProcessResult, cfg: &Config) -> Response {
  match result {
    ProcessResult::Cached(entry, hit) => {
      let x_cache = match hit {
        crate::modules::cache::manager::CacheHit::L1 => "HIT-L1",
        crate::modules::cache::manager::CacheHit::L2 => "HIT-L2",
        crate::modules::cache::manager::CacheHit::Miss => "MISS",
      };
      tracing::info!(
        x_cache = x_cache,
        content_type = entry.content_type.as_str(),
        bytes = entry.bytes.len(),
        "response built from cache"
      );
      build_cached_response(entry, hit, cfg)
    }
    ProcessResult::Stream { body, content_type } => {
      tracing::info!(
        x_cache = "MISS",
        content_type = content_type.as_str(),
        "response built as stream"
      );
      let ct: axum::http::HeaderValue = content_type
        .parse()
        .unwrap_or_else(|_| "application/octet-stream".parse().unwrap());
      let mut headers = axum::http::HeaderMap::new();
      headers.insert(axum::http::header::CONTENT_TYPE, ct);
      headers.insert(
        header::CACHE_CONTROL,
        format!("public, max-age={}", cfg.ttl).parse().unwrap(),
      );
      headers.insert("x-cache", "MISS".parse().unwrap());
      secure_headers(&mut headers);
      let mapped =
        body.map(|r| r.map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>));
      (headers, axum::body::Body::from_stream(mapped)).into_response()
    }
  }
}

fn build_cached_response(entry: CacheEntry, hit: CacheHit, cfg: &Config) -> Response {
  let x_cache = match hit {
    CacheHit::L1 => "HIT-L1",
    CacheHit::L2 => "HIT-L2",
    CacheHit::Miss => "MISS",
  };
  let content_length = entry.bytes.len();
  let cache_control = format!("public, max-age={}", cfg.ttl);

  let mut headers = HeaderMap::new();
  let ct_value = entry
    .content_type
    .parse()
    .unwrap_or_else(|_| "application/octet-stream".parse().unwrap());
  headers.insert(header::CONTENT_TYPE, ct_value);
  headers.insert(header::CONTENT_LENGTH, content_length.into());
  headers.insert(header::CACHE_CONTROL, cache_control.parse().unwrap());
  headers.insert("x-cache", x_cache.parse().unwrap());

  secure_headers(&mut headers);
  (headers, entry.bytes).into_response()
}

#[cfg(test)]
mod concurrency_tests {
  use crate::common::config::Configuration;
  use crate::modules::AppState;
  use crate::modules::cache::manager::CacheManager;
  use crate::modules::proxy::sources::http::HttpFetcher;
  use crate::modules::security::allowlist::Allowlist;
  use axum::http::StatusCode;
  use base64::Engine;
  use std::net::{Ipv4Addr, SocketAddr};
  use std::sync::Arc;
  use tokio::sync::Semaphore;
  use tower::ServiceExt;

  pub(super) fn make_state(permits: usize) -> AppState {
    let cfg = Arc::new(Configuration {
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
      cache_dir: "/tmp/previewproxy-ctrl-test".to_string(),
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
      max_concurrent_requests: permits,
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
      HttpFetcher::new(10, 1_000_000, Arc::new(Allowlist::new(vec![])), true)
        .with_private_ip_check(false),
    );
    let metrics = crate::modules::metrics::Metrics::new("");
    AppState {
      allowlist: Arc::new(Allowlist::new(cfg.allowed_hosts.clone())),
      cache: CacheManager::new(&cfg, metrics.clone()),
      fetcher: http.clone(),
      http_fetcher: http,
      concurrency: Arc::new(Semaphore::new(permits)),
      transforms: Arc::new(Semaphore::new(4)),
      cfg,
      metrics,
      fallback: None,
    }
  }

  fn make_state_with_enc_key(permits: usize, enc_key: Option<Vec<u8>>) -> AppState {
    let base = make_state(permits);
    let mut cfg = (*base.cfg).clone();
    cfg.source_url_encryption_key = enc_key;
    AppState {
      cfg: std::sync::Arc::new(cfg),
      ..base
    }
  }

  #[tokio::test]
  async fn test_appstate_has_fallback_none_by_default() {
    let state = make_state(1);
    assert!(state.fallback.is_none());
  }

  #[tokio::test]
  async fn test_path_encrypted_url_decrypts_and_proxies() {
    use http_body_util::BodyExt;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(vec![1u8; 10])
          .insert_header("content-type", "image/png"),
      )
      .mount(&server)
      .await;

    let key = b"01234567890123456789012345678901".to_vec(); // 32 bytes
    let blob = crate::modules::security::encryption::encrypt(&key, &server.uri()).unwrap();
    let state = make_state_with_enc_key(256, Some(key));
    let app = crate::modules::router(state);

    let req = axum::http::Request::builder()
      .uri(format!("/enc/{blob}"))
      .body(axum::body::Body::empty())
      .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let _ = resp.into_body().collect().await.unwrap();
  }

  #[tokio::test]
  async fn test_query_encrypted_url_decrypts_and_proxies() {
    use http_body_util::BodyExt;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(vec![1u8; 10])
          .insert_header("content-type", "image/png"),
      )
      .mount(&server)
      .await;

    let key = b"01234567890123456789012345678901".to_vec();
    let blob = crate::modules::security::encryption::encrypt(&key, &server.uri()).unwrap();
    let state = make_state_with_enc_key(256, Some(key));
    let app = crate::modules::router(state);

    let encoded_blob = urlencoding::encode(&blob).to_string();
    let req = axum::http::Request::builder()
      .uri(format!("/proxy?url={encoded_blob}&enc=1"))
      .body(axum::body::Body::empty())
      .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let _ = resp.into_body().collect().await.unwrap();
  }

  #[tokio::test]
  async fn test_encrypted_url_no_key_returns_400() {
    let state = make_state_with_enc_key(256, None);
    let app = crate::modules::router(state);
    let req = axum::http::Request::builder()
      .uri("/enc/someblob")
      .body(axum::body::Body::empty())
      .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
  }

  #[tokio::test]
  async fn test_encrypted_url_bad_blob_returns_400() {
    let key = b"01234567890123456789012345678901".to_vec();
    let state = make_state_with_enc_key(256, Some(key));
    let app = crate::modules::router(state);
    let req = axum::http::Request::builder()
      .uri("/enc/!!!notvalidbase64!!!")
      .body(axum::body::Body::empty())
      .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
  }

  #[tokio::test]
  async fn test_changed_encrypted_url_always_gets_the_same_answer() {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use http_body_util::BodyExt;

    let key = b"01234567890123456789012345678901".to_vec();
    let blob =
      crate::modules::security::encryption::encrypt(&key, "https://example.com/a.png").unwrap();
    let raw = URL_SAFE_NO_PAD.decode(&blob).unwrap();
    let base = make_state_with_enc_key(256, Some(key));
    let mut cfg = (*base.cfg).clone();
    cfg.hmac_key = Some("secret".to_string());
    let app = crate::modules::router(AppState {
      cfg: Arc::new(cfg),
      ..base
    });

    let mut answers = std::collections::HashSet::new();
    for position in 0..raw.len() {
      for bit in 0..8 {
        let mut changed = raw.clone();
        changed[position] ^= 1 << bit;
        let req = axum::http::Request::builder()
          .uri(format!("/enc/{}", URL_SAFE_NO_PAD.encode(changed)))
          .body(axum::body::Body::empty())
          .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        answers.insert((status, resp.into_body().collect().await.unwrap().to_bytes()));
      }
    }
    assert_eq!(answers.len(), 1, "{answers:?}");
  }

  #[tokio::test]
  async fn test_sealed_url_is_bound_to_its_transforms() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(4, 4)
      .write_to(&mut png, image::ImageFormat::Png)
      .unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(png.into_inner())
          .insert_header("content-type", "image/png"),
      )
      .mount(&server)
      .await;

    let key = vec![7u8; 64];
    let token =
      crate::modules::security::sealed_url::seal(&key, "format=webp&w=2", &server.uri()).unwrap();
    let plain = urlencoding::encode(&server.uri()).to_string();

    for hmac_key in [None, Some("secret".to_string())] {
      let base = make_state(256);
      let mut cfg = (*base.cfg).clone();
      cfg.sealed_url_key = Some(key.clone());
      cfg.hmac_key = hmac_key;
      let app = crate::modules::router(AppState {
        cfg: Arc::new(cfg),
        ..base
      });
      for (uri, expected) in [
        (format!("/w=2,webp/sealed/{token}"), StatusCode::OK),
        (
          format!("/proxy?sealed={token}&w=2&format=webp"),
          StatusCode::OK,
        ),
        (format!("/w=3,webp/sealed/{token}"), StatusCode::FORBIDDEN),
        (
          format!("/w=2,webp/sealed/{token}?q=50"),
          StatusCode::FORBIDDEN,
        ),
        (
          format!("/proxy?url={plain}&w=2&format=webp"),
          StatusCode::FORBIDDEN,
        ),
      ] {
        let req = axum::http::Request::builder()
          .uri(&uri)
          .body(axum::body::Body::empty())
          .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), expected, "{uri}");
      }
    }
  }

  #[tokio::test]
  async fn test_query_enc_flag_no_key_returns_400() {
    let state = make_state_with_enc_key(256, None);
    let app = crate::modules::router(state);
    let req = axum::http::Request::builder()
      .uri("/proxy?url=someblob&enc=1")
      .body(axum::body::Body::empty())
      .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
  }

  #[tokio::test]
  async fn test_503_when_semaphore_exhausted() {
    let state = AppState {
      concurrency: Arc::new(Semaphore::new(0)), // 0 permits
      ..make_state(1)
    };
    let app = crate::modules::router(state);
    let req = axum::http::Request::builder()
      .uri("/proxy?url=https://example.com/img.jpg")
      .body(axum::body::Body::empty())
      .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
      response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok()),
      Some("1")
    );
  }

  #[tokio::test]
  async fn test_permit_restored_after_buffered_request() {
    let sem = Arc::new(Semaphore::new(1));
    let state = AppState {
      concurrency: sem.clone(),
      ..make_state(1)
    };
    assert_eq!(sem.available_permits(), 1);
    let app = crate::modules::router(state);
    let req = axum::http::Request::builder()
      .uri("/proxy?url=https://0.0.0.0/img.jpg") // will fail fast (HostNotAllowed or connect error)
      .body(axum::body::Body::empty())
      .unwrap();
    let _ = app.oneshot(req).await.unwrap();
    assert_eq!(sem.available_permits(), 1);
  }

  #[tokio::test]
  async fn test_transform_waits_for_its_turn_and_the_cache_does_not() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(4, 4)
      .write_to(&mut png, image::ImageFormat::Png)
      .unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(png.into_inner())
          .insert_header("content-type", "image/png"),
      )
      .mount(&server)
      .await;

    let transforms = Arc::new(Semaphore::new(1));
    let app = crate::modules::router(AppState {
      transforms: transforms.clone(),
      ..make_state(256)
    });
    let get = |width: u32| {
      let uri = format!(
        "/proxy?w={width}&url={}",
        urlencoding::encode(&server.uri())
      );
      let req = axum::http::Request::builder()
        .uri(uri)
        .body(axum::body::Body::empty())
        .unwrap();
      app.clone().oneshot(req)
    };
    assert_eq!(get(2).await.unwrap().status(), StatusCode::OK);

    let busy = transforms.acquire().await.unwrap();
    let mut waiting = tokio::spawn(get(3));
    let early = tokio::time::timeout(std::time::Duration::from_millis(300), &mut waiting).await;
    assert!(early.is_err(), "a transform starts only with a free slot");
    assert_eq!(get(2).await.unwrap().status(), StatusCode::OK);

    drop(busy);
    assert_eq!(waiting.await.unwrap().unwrap().status(), StatusCode::OK);
  }

  #[tokio::test]
  async fn test_permit_held_during_stream_released_after_exhaustion() {
    use http_body_util::BodyExt;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(vec![1u8; 20])
          .insert_header("content-type", "image/png"),
      )
      .mount(&server)
      .await;

    let sem = Arc::new(Semaphore::new(1));
    let state = AppState {
      concurrency: sem.clone(),
      ..make_state(1)
    };
    assert_eq!(sem.available_permits(), 1);

    let url = format!("/proxy?url={}", urlencoding::encode(&server.uri()));
    let app = crate::modules::router(state);
    let req = axum::http::Request::builder()
      .uri(&url)
      .body(axum::body::Body::empty())
      .unwrap();

    let resp = app.oneshot(req).await.unwrap();

    let _ = resp.into_body().collect().await.unwrap();

    assert_eq!(
      sem.available_permits(),
      1,
      "permit must be released after stream body is consumed"
    );
  }

  fn make_state_with_fallback(
    permits: usize,
    fallback: Option<Arc<crate::modules::proxy::fallback::FallbackImage>>,
  ) -> AppState {
    AppState {
      fallback,
      ..make_state(permits)
    }
  }

  #[tokio::test]
  async fn test_fallback_served_on_upstream_404() {
    use http_body_util::BodyExt;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(ResponseTemplate::new(404))
      .mount(&server)
      .await;

    let png_bytes = base64::engine::general_purpose::STANDARD
      .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwADhQGAWjR9awAAAABJRU5ErkJggg==")
      .unwrap();
    let fallback = Some(Arc::new(crate::modules::proxy::fallback::FallbackImage {
      bytes: bytes::Bytes::from(png_bytes.clone()),
      content_type: "image/png".to_string(),
    }));
    let state = make_state_with_fallback(256, fallback);
    let app = crate::modules::router(state);

    let url = format!("/proxy?url={}", urlencoding::encode(&server.uri()));
    let req = axum::http::Request::builder()
      .uri(&url)
      .body(axum::body::Body::empty())
      .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    assert_eq!(
      resp
        .headers()
        .get("x-fallback")
        .and_then(|v| v.to_str().ok()),
      Some("true")
    );
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body.as_ref(), png_bytes.as_slice());
  }

  #[tokio::test]
  async fn test_no_fallback_on_invalid_signature() {
    let mut cfg = (*make_state(1).cfg).clone();
    cfg.hmac_key = Some("secret".to_string());
    let fallback = Some(Arc::new(crate::modules::proxy::fallback::FallbackImage {
      bytes: bytes::Bytes::from(vec![1u8; 10]),
      content_type: "image/png".to_string(),
    }));
    let state = AppState {
      cfg: std::sync::Arc::new(cfg),
      fallback,
      ..make_state(1)
    };
    let app = crate::modules::router(state);
    let req = axum::http::Request::builder()
      .uri("/proxy?url=https://example.com/img.jpg")
      .body(axum::body::Body::empty())
      .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::FORBIDDEN);
    assert!(resp.headers().get("x-fallback").is_none());
  }

  #[tokio::test]
  async fn test_fallback_http_code_zero_uses_original_error_code() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(ResponseTemplate::new(404))
      .mount(&server)
      .await;

    let png_bytes = base64::engine::general_purpose::STANDARD
      .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwADhQGAWjR9awAAAABJRU5ErkJggg==")
      .unwrap();
    let fallback = Some(Arc::new(crate::modules::proxy::fallback::FallbackImage {
      bytes: bytes::Bytes::from(png_bytes),
      content_type: "image/png".to_string(),
    }));
    let mut cfg = (*make_state(1).cfg).clone();
    cfg.fallback_image_http_code = 0;
    let state = AppState {
      cfg: std::sync::Arc::new(cfg),
      fallback,
      ..make_state(256)
    };
    let app = crate::modules::router(state);

    let url = format!("/proxy?url={}", urlencoding::encode(&server.uri()));
    let req = axum::http::Request::builder()
      .uri(&url)
      .body(axum::body::Body::empty())
      .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND);
    assert_eq!(
      resp
        .headers()
        .get("x-fallback")
        .and_then(|v| v.to_str().ok()),
      Some("true")
    );
  }

  #[tokio::test]
  async fn test_streaming_x_cache_miss_header() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(vec![1u8; 10])
          .insert_header("content-type", "image/png"),
      )
      .mount(&server)
      .await;
    let state = make_state(256);
    let url = format!("/proxy?url={}", urlencoding::encode(&server.uri()));
    let app = crate::modules::router(state);
    let req = axum::http::Request::builder()
      .uri(&url)
      .body(axum::body::Body::empty())
      .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(
      resp.headers().get("x-cache").and_then(|v| v.to_str().ok()),
      Some("MISS")
    );
  }

  #[tokio::test]
  async fn test_every_response_carries_the_configured_ttl() {
    use http_body_util::BodyExt;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(vec![1u8; 10])
          .insert_header("content-type", "image/png"),
      )
      .mount(&server)
      .await;
    let base = make_state(256);
    let mut cfg = (*base.cfg).clone();
    cfg.ttl = 777;
    let app = crate::modules::router(AppState {
      cfg: Arc::new(cfg),
      ..base
    });

    let mut seen = Vec::new();
    for _ in 0..2 {
      let req = axum::http::Request::builder()
        .uri(format!("/proxy?url={}", urlencoding::encode(&server.uri())))
        .body(axum::body::Body::empty())
        .unwrap();
      let resp = app.clone().oneshot(req).await.unwrap();
      assert_eq!(resp.headers()["cache-control"], "public, max-age=777");
      seen.push(resp.headers()["x-cache"].to_str().unwrap().to_string());
      let _ = resp.into_body().collect().await.unwrap();
      tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert_eq!(seen, ["MISS", "HIT-L1"]);
  }

  #[tokio::test]
  async fn test_fallback_ttl_uses_fallback_image_ttl_when_set() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(ResponseTemplate::new(404))
      .mount(&server)
      .await;

    let png_bytes = base64::engine::general_purpose::STANDARD
      .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwADhQGAWjR9awAAAABJRU5ErkJggg==")
      .unwrap();
    let fallback = Some(Arc::new(crate::modules::proxy::fallback::FallbackImage {
      bytes: bytes::Bytes::from(png_bytes),
      content_type: "image/png".to_string(),
    }));

    let mut cfg = (*make_state(1).cfg).clone();
    cfg.fallback_image_ttl = Some(300);
    cfg.ttl = 86400;
    let state = AppState {
      cfg: std::sync::Arc::new(cfg),
      fallback,
      ..make_state(256)
    };
    let app = crate::modules::router(state);

    let url = format!("/proxy?url={}", urlencoding::encode(&server.uri()));
    let req = axum::http::Request::builder()
      .uri(&url)
      .body(axum::body::Body::empty())
      .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(
      resp
        .headers()
        .get("cache-control")
        .and_then(|v| v.to_str().ok()),
      Some("public, max-age=300")
    );
  }

  #[tokio::test]
  async fn test_query_enc_flag_passed_as_encrypted_true() {
    // When ?enc= is present and no key is configured, service returns 400 (proving encrypted=true was passed)
    let state = make_state_with_enc_key(256, None);
    let app = crate::modules::router(state);
    let req = axum::http::Request::builder()
      .uri("/proxy?url=anyblob&enc=1")
      .body(axum::body::Body::empty())
      .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
  }

  #[tokio::test]
  async fn test_path_enc_prefix_passed_as_encrypted_true() {
    let state = make_state_with_enc_key(256, None);
    let app = crate::modules::router(state);
    let req = axum::http::Request::builder()
      .uri("/enc/someblob")
      .body(axum::body::Body::empty())
      .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
  }

  fn make_state_with_default_source_url(server_uri: String) -> AppState {
    let mut cfg = (*make_state(256).cfg).clone();
    cfg.default_source_url = Some(server_uri);
    AppState {
      cfg: std::sync::Arc::new(cfg),
      ..make_state(256)
    }
  }

  #[tokio::test]
  async fn test_relative_url_resolved_via_default_source_url() {
    use http_body_util::BodyExt;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(vec![1u8; 10])
          .insert_header("content-type", "image/png"),
      )
      .mount(&server)
      .await;

    let state = make_state_with_default_source_url(server.uri());
    let app = crate::modules::router(state);

    let req = axum::http::Request::builder()
      .uri("/proxy?url=%2Fimg.png")
      .body(axum::body::Body::empty())
      .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let _ = resp.into_body().collect().await.unwrap();
  }

  #[tokio::test]
  async fn test_relative_url_without_default_source_url_returns_400() {
    let state = make_state(256);
    let app = crate::modules::router(state);

    let req = axum::http::Request::builder()
      .uri("/proxy?url=%2Fimg.png")
      .body(axum::body::Body::empty())
      .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
  }

  #[tokio::test]
  async fn test_fallback_ttl_falls_back_to_pp_ttl() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(ResponseTemplate::new(404))
      .mount(&server)
      .await;

    let png_bytes = base64::engine::general_purpose::STANDARD
      .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwADhQGAWjR9awAAAABJRU5ErkJggg==")
      .unwrap();
    let fallback = Some(Arc::new(crate::modules::proxy::fallback::FallbackImage {
      bytes: bytes::Bytes::from(png_bytes),
      content_type: "image/png".to_string(),
    }));

    let mut cfg = (*make_state(1).cfg).clone();
    cfg.fallback_image_ttl = None;
    cfg.ttl = 1234;
    let state = AppState {
      cfg: std::sync::Arc::new(cfg),
      fallback,
      ..make_state(256)
    };
    let app = crate::modules::router(state);

    let url = format!("/proxy?url={}", urlencoding::encode(&server.uri()));
    let req = axum::http::Request::builder()
      .uri(&url)
      .body(axum::body::Body::empty())
      .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(
      resp
        .headers()
        .get("cache-control")
        .and_then(|v| v.to_str().ok()),
      Some("public, max-age=1234")
    );
  }

  #[tokio::test]
  async fn test_path_style_relative_url_resolved_via_default_source_url() {
    use http_body_util::BodyExt;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
      .respond_with(
        ResponseTemplate::new(200)
          .set_body_bytes(vec![1u8; 10])
          .insert_header("content-type", "image/png"),
      )
      .mount(&server)
      .await;

    let state = make_state_with_default_source_url(server.uri());
    let app = crate::modules::router(state);

    let req = axum::http::Request::builder()
      .uri("/build/logo.BnUd846k_Z10Q0xM.webp")
      .body(axum::body::Body::empty())
      .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let _ = resp.into_body().collect().await.unwrap();
  }

  #[tokio::test]
  async fn test_path_style_relative_url_without_default_source_url_returns_400() {
    let state = make_state(256);
    let app = crate::modules::router(state);

    let req = axum::http::Request::builder()
      .uri("/build/logo.webp")
      .body(axum::body::Body::empty())
      .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
  }
}

#[cfg(test)]
mod security_tests {
  use super::*;
  #[test]
  fn security_svg_response_headers() {
    let cfg = super::concurrency_tests::make_state(1).cfg;
    let entry = CacheEntry {
      bytes: b"<svg/>".to_vec(),
      content_type: "image/svg+xml".into(),
    };
    let fallback = FallbackImage {
      bytes: bytes::Bytes::from_static(b"<svg/>"),
      content_type: "image/svg+xml".into(),
    };
    let responses = [
      build_cached_response(entry.clone(), CacheHit::L1, &cfg),
      build_response(ProcessResult::Cached(entry, CacheHit::Miss), &cfg),
      build_response(
        ProcessResult::Stream {
          body: Box::pin(futures::stream::empty()),
          content_type: "image/svg+xml".into(),
        },
        &cfg,
      ),
      build_fallback_response(&fallback, &ProxyError::UpstreamNotFound, &cfg),
    ];
    for response in responses {
      assert_eq!(response.headers()["x-content-type-options"], "nosniff");
      assert_eq!(
        response.headers()["content-security-policy"],
        "default-src 'none'; style-src 'unsafe-inline'; sandbox"
      );
    }
  }
}
