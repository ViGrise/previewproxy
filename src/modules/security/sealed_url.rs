use aes_siv::{
  KeyInit,
  siv::{Aes128Siv, Aes256Siv},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use thiserror::Error;

#[derive(Error, Debug, PartialEq)]
pub enum SealedUrlError {
  #[error("the key must have 32 or 64 bytes")]
  InvalidKeyLength,
  #[error("the token is not valid for this key and these transforms")]
  NotAuthentic,
}

/// Seals a source URL and its transforms into a URL-safe token with AES-SIV (RFC 5297).
///
/// The token hides `url` and is valid only together with `transforms`, the canonical transforms of
/// the request. The same input always gives the same token, so CDNs can cache by URL. `key` holds
/// 32 bytes for AES-128 or 64 bytes for AES-256.
pub fn seal(key: &[u8], transforms: &str, url: &str) -> Result<String, SealedUrlError> {
  let headers = [transforms.as_bytes()];
  let sealed = match key.len() {
    32 => siv::<Aes128Siv>(key)?.encrypt(headers, url.as_bytes()),
    64 => siv::<Aes256Siv>(key)?.encrypt(headers, url.as_bytes()),
    _ => return Err(SealedUrlError::InvalidKeyLength),
  };
  sealed
    .map(|bytes| URL_SAFE_NO_PAD.encode(bytes))
    .map_err(|_| SealedUrlError::NotAuthentic)
}

/// Returns the source URL of a token that `seal` made with the same key and transforms.
pub fn open(key: &[u8], transforms: &str, token: &str) -> Result<String, SealedUrlError> {
  let sealed = URL_SAFE_NO_PAD
    .decode(token)
    .map_err(|_| SealedUrlError::NotAuthentic)?;
  let headers = [transforms.as_bytes()];
  let url = match key.len() {
    32 => siv::<Aes128Siv>(key)?.decrypt(headers, &sealed),
    64 => siv::<Aes256Siv>(key)?.decrypt(headers, &sealed),
    _ => return Err(SealedUrlError::InvalidKeyLength),
  };
  url
    .ok()
    .and_then(|bytes| String::from_utf8(bytes).ok())
    .ok_or(SealedUrlError::NotAuthentic)
}

fn siv<S: KeyInit>(key: &[u8]) -> Result<S, SealedUrlError> {
  S::new_from_slice(key).map_err(|_| SealedUrlError::InvalidKeyLength)
}

#[cfg(test)]
mod tests {
  use super::*;

  const URL: &str = "https://cdn.example.com/photo.jpg";

  #[test]
  fn test_opens_only_with_the_same_key_and_transforms() {
    for length in [32, 64] {
      let key = vec![7u8; length];
      let token = seal(&key, "format=webp&w=480", URL).unwrap();
      assert_eq!(open(&key, "format=webp&w=480", &token).unwrap(), URL);
      for (key, transforms) in [
        (&key, "format=webp&w=4800"),
        (&key, ""),
        (&vec![8u8; length], "format=webp&w=480"),
      ] {
        assert_eq!(
          open(key, transforms, &token),
          Err(SealedUrlError::NotAuthentic)
        );
      }
    }
  }

  #[test]
  fn test_same_input_gives_the_same_token() {
    let key = [7u8; 64];
    assert_eq!(seal(&key, "w=480", URL), seal(&key, "w=480", URL));
    assert_ne!(seal(&key, "w=480", URL), seal(&key, "w=960", URL));
  }

  #[test]
  fn test_malformed_tokens_are_rejected() {
    for token in ["", "abc", "!!!", "AAAAAAAAAAAAAAAAAAAAAAAAAAAA"] {
      assert_eq!(
        open(&[7u8; 64], "", token),
        Err(SealedUrlError::NotAuthentic),
        "{token}"
      );
    }
  }
}
