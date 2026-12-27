use crate::modules::proxy::dto::params::TransformParams;
use crate::modules::security::sealed_url;
use anyhow::{Result, anyhow};

/// Returns the request path of `url` with `transforms`, written as in path-style requests.
pub fn run_seal_url(url: &str, transforms: &str, key_hex: &str) -> Result<String> {
  let key = hex::decode(key_hex).map_err(|e| anyhow!("invalid hex key: {e}"))?;
  let params = TransformParams::from_options(transforms)
    .map_err(|e| anyhow!("invalid transforms {transforms:?}: {e}"))?;
  let token = sealed_url::seal(&key, &params.canonical_transforms(), url)?;
  let prefix = if transforms.is_empty() {
    String::new()
  } else {
    format!("/{transforms}")
  };
  Ok(format!("{prefix}/sealed/{token}"))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn test_the_printed_path_opens_with_its_own_transforms() {
    let path = run_seal_url(
      "https://example.com/a.jpg",
      "480x480,webp,cover",
      &"07".repeat(64),
    )
    .unwrap();
    let (params, source) = TransformParams::from_path(path.trim_start_matches('/')).unwrap();
    let token = source.strip_prefix("sealed/").unwrap();
    assert_eq!(
      sealed_url::open(&[7u8; 64], &params.canonical_transforms(), token).unwrap(),
      "https://example.com/a.jpg"
    );
  }
}
