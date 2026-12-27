use clap::Subcommand;

#[derive(Subcommand)]
pub enum Commands {
  /// Run the proxy server (default)
  Serve,
  /// Upgrade the binary to the latest release
  Upgrade,
  /// Encrypt a source URL for use with previewproxy
  EncryptUrl {
    /// The source URL to encrypt
    url: String,
    /// Hex-encoded AES key (16, 24, or 32 bytes) [env: SOURCE_URL_ENCRYPTION_KEY]
    #[arg(long, env = "SOURCE_URL_ENCRYPTION_KEY")]
    key: String,
  },
  /// Seal a source URL and its transforms into a request path
  SealUrl {
    /// The source URL to seal
    url: String,
    /// Transforms of the request in path style, for example `480x480,webp`
    #[arg(short, long, default_value = "")]
    transforms: String,
    /// Hex-encoded AES-SIV key (32 or 64 bytes)
    #[arg(long, env = "PP_SEALED_URL_KEY")]
    key: String,
  },
}
