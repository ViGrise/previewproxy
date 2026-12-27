use crate::common::{config::Config, config::Environment, config::telemetry, middlewares};
use crate::modules::AppState;
use crate::modules::cache::manager::CacheManager;
use crate::modules::proxy::fallback::FallbackImage;
use crate::modules::proxy::fetchable::Fetchable;
use crate::modules::proxy::retry::RetryFetcher;
use crate::modules::proxy::router::SourceRouter;
use crate::modules::proxy::sources::http::HttpFetcher;
use crate::modules::proxy::sources::{AliasSource, LocalSource, S3Source};
use crate::modules::security::allowlist::Allowlist;
use axum::Router;
use std::sync::Arc;
use tokio::sync::Semaphore;

/// Builds the application router with all middleware layers applied.
///
/// Middleware is applied bottom-to-top (request_id wraps everything,
/// normalize_path is innermost). Sources are selected via [`SourceRouter`]:
/// S3 and local filesystem are only initialized when enabled in config.
pub async fn router(
  cfg: Config,
  cache: Arc<CacheManager>,
  metrics: Arc<crate::modules::metrics::Metrics>,
) -> Router {
  let allowlist = Arc::new(Allowlist::new(cfg.allowed_hosts.clone()));
  let check_private = cfg.env == Environment::Production;
  let http = Arc::new(HttpFetcher::new(
    cfg.fetch_timeout_secs,
    cfg.max_source_bytes,
    allowlist.clone(),
    check_private,
  ));
  let http_fetcher = http.clone(); // clone before http is moved into SourceRouter

  let s3 = if cfg.s3_enabled {
    Some(Arc::new(S3Source::new(
      cfg.s3_bucket.clone().unwrap(),
      cfg.s3_region.clone(),
      cfg.s3_access_key_id.clone().unwrap(),
      cfg.s3_secret_access_key.clone().unwrap(),
      cfg.s3_endpoint.clone(),
      cfg.max_source_bytes,
    )))
  } else {
    None
  };

  let local = if cfg.local_enabled {
    Some(Arc::new(
      LocalSource::new(cfg.local_base_dir.as_deref().unwrap(), cfg.max_source_bytes)
        .await
        .unwrap_or_else(|e| panic!("Failed to initialize LocalSource: {e}")),
    ))
  } else {
    None
  };

  let alias = cfg.url_aliases.as_ref().map(|aliases| {
    let alias_http = Arc::new(
      HttpFetcher::new(
        cfg.fetch_timeout_secs,
        cfg.max_source_bytes,
        Arc::new(Allowlist::new(vec![])),
        true,
      )
      .with_trusted_first_hop(),
    );
    let alias_s3 = s3.clone().map(|x| x as Arc<dyn Fetchable>);
    let alias_local = local.clone().map(|x| x as Arc<dyn Fetchable>);
    Arc::new(AliasSource::new(
      aliases.clone(),
      alias_http,
      alias_s3,
      alias_local,
    ))
  });

  let fetcher: Arc<dyn Fetchable> = Arc::new(RetryFetcher::new(
    Arc::new(SourceRouter::new(http, s3, local, alias)),
    cfg.fetch_retry_count,
    cfg.fetch_retry_delay_ms,
    metrics.clone(),
  ));

  let cors_layer = middlewares::cors_layer(&cfg.cors_allow_origin, cfg.cors_max_age_secs);

  let concurrency = Arc::new(Semaphore::new(cfg.max_concurrent_requests));
  let transforms = Arc::new(Semaphore::new(cfg.max_concurrent_transforms));

  let fallback = FallbackImage::load(&cfg).await;

  let app_state = AppState {
    allowlist,
    cfg,
    cache,
    fetcher,
    http_fetcher,
    concurrency,
    transforms,
    metrics,
    fallback,
  };

  let trace_layer = telemetry::trace_layer();
  let request_id_layer = middlewares::request_id_layer();
  let propagate_request_id_layer = middlewares::propagate_request_id_layer();
  let timeout_layer = middlewares::timeout_layer();
  let normalize_path_layer = middlewares::normalize_path_layer();

  let router = crate::modules::router(app_state.clone());

  Router::new()
    .merge(router)
    .layer(normalize_path_layer)
    .layer(cors_layer)
    .layer(timeout_layer)
    .layer(propagate_request_id_layer)
    .layer(trace_layer)
    .layer(request_id_layer)
}
