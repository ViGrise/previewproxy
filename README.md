<p align="center">
  <img src="docs/img/logo.svg" alt="PreviewProxy" />
</p>

<p align="center">
  <a href="https://github.com/ViGrise/previewproxy/releases/latest"><img src="https://img.shields.io/github/v/release/ViGrise/previewproxy?label=release&color=blue" alt="Latest Release"></a>
  <a href="https://github.com/ViGrise/previewproxy/actions"><img src="https://img.shields.io/github/actions/workflow/status/ViGrise/previewproxy/ci.yml?branch=main&label=CI" alt="CI"></a>
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/rust-stable-orange.svg?logo=rust" alt="Rust"></a>
  <a href="https://github.com/tokio-rs/axum"><img src="https://img.shields.io/badge/axum-0.8-blue.svg" alt="Axum"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache%202.0-blue.svg" alt="License: Apache 2.0"></a>
  <a href="https://github.com/ViGrise/previewproxy/pkgs/container/previewproxy"><img src="https://img.shields.io/badge/ghcr.io-previewproxy-blue?logo=docker" alt="GitHub Container Registry"></a>
  <a href="https://github.com/ViGrise/previewproxy/stargazers"><img src="https://img.shields.io/github/stars/ViGrise/previewproxy?style=social" alt="GitHub stars"></a>
  <a href="https://github.com/ViGrise/previewproxy/issues"><img src="https://img.shields.io/github/issues/ViGrise/previewproxy" alt="GitHub issues"></a>
</p>

A fast, self-hosted image proxy written in Rust. Fetch images from HTTP URLs, S3 buckets, or local storage - transform them on-the-fly and serve them with multi-tier caching.

## Features

- **On-the-fly transforms** - resize, crop, rotate, flip, grayscale, brightness/contrast, blur, watermark, format conversion (JPEG, PNG, WebP, AVIF, JXL)
- **Correct orientation** - transformed photos are turned as their EXIF data asks
- **Correct colors** - transformed images with an ICC color profile, such as Display P3 photos, are converted to sRGB
- **Multiple sources** - remote HTTP URLs, S3-compatible buckets, and local filesystem
- **Two request styles** - path-style (`/300x200,webp/https://example.com/img.jpg`) and query-style (`/proxy?url=...&w=300&h=200`)
- **Animated GIF pipeline** - output all frames of an animated GIF, optionally applying transforms to a selected frame range
- **Video thumbnail extraction** - extract a frame from MP4, MKV, AVI and pass it through the normal transform pipeline
- **Multi-tier cache** - L1 in-memory (moka) + L2 disk with singleflight dedup
- **Security** - domain allowlist, optional HMAC request signing, sealed URLs (AES-SIV), source URL encryption (AES-CBC), configurable CORS origins, SSRF protection (private IP blocking, per-hop allowlist re-validation on redirects), input/output/transform disallow lists.

## Request Styles

### Path-style

```
GET /{transforms}/{image-url}
```

Transforms are comma-separated tokens before the image URL:

```bash
# Resize to 300x200
GET /300x200/https://example.com/photo.jpg
# Resize and convert to WebP
GET /300x200,webp/https://example.com/photo.jpg
# Grayscale only
GET /,grayscale/https://example.com/photo.jpg
# Grayscale and blur
GET /,grayscale,blur:0.8/https://example.com/photo.jpg
```

### Query-style

```
GET /proxy?url=https://example.com/photo.jpg&w=300&h=200&format=webp
```

Query params take precedence when both styles are combined.

## Transform Parameters

| Param       | Values                                                                    | Description                                                                                                                                                                       |
| ----------- | ------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `w`         | integer                                                                   | Output width in pixels                                                                                                                                                            |
| `h`         | integer                                                                   | Output height in pixels                                                                                                                                                           |
| `fit`       | `contain` (default), `cover`, `scale-down`                                              | Resize mode                                                                                                                                                         |
| `format`    | `jpeg`, `png`, `webp`, `avif`, `jxl`, `gif`, `bmp`, `tiff`, `ico`, `best` | Output format; `best` encodes in multiple formats and returns the smallest result                                                                                                 |
| `q`         | 1-100 (default: 85)                                                       | Compression quality of JPEG, WebP, AVIF and JXL. WebP is lossless at 100                                                                                                          |
| `rotate`    | `90`, `180`, `270`                                                        | Rotation degrees                                                                                                                                                                  |
| `flip`      | `h`, `v`                                                                  | Flip horizontal or vertical                                                                                                                                                       |
| `grayscale` | `true`                                                                    | Convert to grayscale                                                                                                                                                              |
| `bright`    | -100 to 100                                                               | Brightness adjustment                                                                                                                                                             |
| `contrast`  | -100 to 100                                                               | Contrast adjustment                                                                                                                                                               |
| `blur`      | float (sigma)                                                             | Gaussian blur                                                                                                                                                                     |
| `wm`        | URL                                                                       | Watermark image URL                                                                                                                                                               |
| `bg`        | hex color, e.g. `ffffff` (default)                                        | Background used to flatten transparency when the output is JPEG, which cannot store it. Formats with alpha (PNG, WebP, AVIF, JXL) keep the transparency. `best` never picks JPEG for a transparent image while another allowed format can store it |
| `seek`      | `5.0`, `0.5r`, `auto` (default: `0`)                                      | Video seek: absolute seconds, relative ratio, or auto (middle frame)                                                                                                              |
| `gif_anim`  | `all`, `N`, `N-M`, `-N`                                                   | Animated GIF: output all frames, apply transforms starting at frame N, to frame range N-M, or to last N frames                                                                    |
| `gif_af`    | `true`, `1`                                                               | GIF all-frames: output all frames, not just the `gif_anim` range; style transforms apply only to frames in range, geometric transforms (resize, rotate, flip) apply to all frames |
| `sig`       | string                                                                    | HMAC-SHA256 signature (if required)                                                                                                                                               |

## API Endpoints

| Method | Path      | Description                   |
| ------ | --------- | ----------------------------- |
| `GET`  | `/health` | Health check with cache stats |
| `GET`  | `/proxy`  | Query-style image proxy       |
| `GET`  | `/*path`  | Path-style image proxy        |

## Getting Started

### Linux / macOS

```shell
curl -s -o- https://raw.githubusercontent.com/ViGrise/previewproxy/main/install.sh | sudo -E bash
```

```shell
wget -qO- https://raw.githubusercontent.com/ViGrise/previewproxy/main/install.sh | sudo -E bash
```

Installs to `/usr/local/bin`. When the release publishes `SHA256SUMS`, the script checks the download against it. Override with env vars:

| Var           | Default          | Description                |
| ------------- | ---------------- | -------------------------- |
| `INSTALL_DIR` | `/usr/local/bin` | Destination directory      |
| `VERSION`     | `latest`         | Release tag, e.g. `v1.0.0` |

For macOS on Intel, v1.8.0 is the last release with a binary. Use the Docker image or build from source for later versions.

### Windows

```powershell
irm https://raw.githubusercontent.com/ViGrise/previewproxy/main/install.ps1 | iex
```

Installs to `%LOCALAPPDATA%\previewproxy\bin` and adds it to your user `PATH`. Override with flags:

| Flag          | Default                           | Description                |
| ------------- | --------------------------------- | -------------------------- |
| `-InstallDir` | `%LOCALAPPDATA%\previewproxy\bin` | Destination directory      |
| `-Version`    | `latest`                          | Release tag, e.g. `v1.0.0` |

### Docker

```shell
docker run -d -p 8080:8080 \
  -e PP_ALLOWED_HOSTS=img.example.com \
  -e PP_HMAC_KEY=mysecret \
  ghcr.io/vigrise/previewproxy:latest
```

Or with Docker Compose:

```shell
curl -O https://raw.githubusercontent.com/ViGrise/previewproxy/main/docker-compose.yml
curl -O https://raw.githubusercontent.com/ViGrise/previewproxy/main/.env.sample
cp .env.sample .env
# Edit .env as needed
docker-compose up -d
```

### Upgrade

To be upgrade to latest version, you can rerun the installation script or use the following command:

```shell
previewproxy upgrade
```

The command replaces the binary only when the download matches the checksum in the `SHA256SUMS` file of the release.

### CLI Reference

Configuration is read from environment variables (`.env` file) or CLI flags - CLI flags take precedence. See [Environment Variables](https://platform.vigrise.com/docs/open-source-software/previewproxy/configuration/environment-variables) for full 
reference.

---

## Security

### Upstream Allowlist

Set `PP_ALLOWED_HOSTS` to a comma-separated list of trusted upstream domains. Wildcards match a single label:

```ini
PP_ALLOWED_HOSTS=img.example.com,*.cdn.example.com
```

Leave empty to allow any host (open mode - use only in trusted environments).

### HMAC Signing

Set `PP_HMAC_KEY` to require signed requests. The signature is computed as:

```
HMAC-SHA256(key, canonical_string)
```

where `canonical_string` is the `key=value` pairs of the request joined by `&`, followed by `:` and the decoded image URL. Leave out `sig` and the parameters that the request does not set. The pairs have this order:

```
blur, bright, contrast, fit, flip, format, gif_af, gif_anim, grayscale, h, q, rotate, seek, w,
wm, wm_opacity, wm_pos, wm_x, wm_y, wm_scale, wmt, bg, wmt_color, wmt_size, wmt_font
```

Encode the result as URL-safe base64 (no padding) and pass it as the `sig` parameter. Write `wm_opacity` and `wm_scale` with four decimals.

In the values of `wm`, `wm_pos`, `wmt`, `wmt_color`, `wmt_font` and `bg`, percent-encode `%`, `&` and `:` (`%25`, `%26`, `%3A`) in the canonical string. Keep the `:` after the scheme of a `wm` URL. An encrypted source URL is signed in its decrypted form.

### CORS

Set `PP_CORS_ALLOW_ORIGIN` to restrict which browser origins may access the proxy. Wildcards match a single subdomain label:

```ini
PP_CORS_ALLOW_ORIGIN=https://app.example.com,*.cdn.example.com
```

Leave as `*` (default) to allow any origin.

### Formats & Transforms Disallow Lists

Block specific input formats, output formats, or transforms via env vars. Each accepts a comma-separated list of tokens; unknown tokens are ignored with a warning.

**Input formats** (`PP_INPUT_DISALLOW_LIST`) - reject requests whose source image matches a blocked format, by its `Content-Type` or by its content (returns 400):

```ini
# Block video thumbnails and PDF inputs
PP_INPUT_DISALLOW_LIST=video,pdf
```

Tokens: `jpeg`, `png`, `gif`, `webp`, `avif`, `jxl`, `bmp`, `tiff`, `pdf`, `psd`, `video`

**Output formats** (`PP_OUTPUT_DISALLOW_LIST`) - reject requests that would produce a blocked format (returns 400). Defaults to empty (allow all):

```ini
# Allow all output formats
PP_OUTPUT_DISALLOW_LIST=
```

Tokens: `jpeg`, `png`, `gif`, `webp`, `avif`, `jxl`, `bmp`, `tiff`, `ico`

**Transforms** (`PP_TRANSFORM_DISALLOW_LIST`) - reject requests that apply a blocked transform (returns 400). Defaults to empty (allow all):

```ini
# Block watermarking and animated GIF processing only
PP_TRANSFORM_DISALLOW_LIST=watermark,gif_anim
```

Tokens: `resize`, `rotate`, `flip`, `grayscale`, `brightness`, `contrast`, `blur`, `watermark`, `gif_anim`

### SSRF Protection

Private, loopback, link-local, and reserved IP ranges (RFC 1918, RFC 6598, IPv6 ULA) are blocked, unless `PP_APP_ENV` is `development`. On redirects, each hop's resolved IP and host are re-validated before following, preventing bypass via open redirectors.

### Sealed URLs

A sealed URL hides the source URL and fixes the transforms of a request in one token. It needs no signature. Use sealed URLs for new integrations.

**Configure the key** (hex-encoded, 64 hex chars for AES-128 or 128 for AES-256):

```ini
# Generate a key
openssl rand -hex 64

PP_SEALED_URL_KEY=<hex-key>
```

While `PP_SEALED_URL_KEY` is set, previewproxy refuses each request that is not sealed and has no valid HMAC signature.

**Seal a URL** using the built-in CLI helper:

```bash
previewproxy seal-url "https://cdn.example.com/photo.jpg" --transforms 480x480,webp [--key <hex-key>]
# stdout: /480x480,webp/sealed/<token>
```

**Use sealed URLs in requests:**

```bash
# Path-style
GET /480x480,webp/sealed/<token>

# Query-style
GET /proxy?sealed=<token>&w=480&h=480&format=webp
```

**Seal a URL in your own code** with AES-SIV (RFC 5297):

- Associated data: one string, the canonical string of [HMAC Signing](#hmac-signing) without the final `:` and the image URL. Use an empty string for a request without transforms.
- Plaintext: the source URL.
- Token: the 16-byte tag and then the ciphertext, as URL-safe base64 without padding.

A token with other transforms, or a changed token, gets a `403` response. The same URL and transforms always give the same token, so a CDN can cache the response. Logs show the token instead of the source URL.

### Source URL Encryption

Set `PP_SOURCE_URL_ENCRYPTION_KEY` to hide upstream origins from request logs and CDN traces. Encrypt URLs with AES-CBC before putting them in requests; previewproxy decrypts server-side before fetching. Its own logs name such a source by its encrypted blob.

**Configure the key** (hex-encoded, 32/48/64 hex chars for AES-128/192/256):

```ini
# Generate a key
openssl rand -hex 32

PP_SOURCE_URL_ENCRYPTION_KEY=1eb5b0e971ad7f45324c1bb15c947cb207c43152fa5c6c7f35c4f36e0c18e0f1
```

**Encrypt a URL** using the built-in CLI helper:

```bash
# The key comes from PP_SOURCE_URL_ENCRYPTION_KEY or from --key
previewproxy encrypt-url "https://cdn.example.com/photo.jpg" [--key <hex-key>]
# stdout: <encrypted-blob>  (pipe-friendly)
# stderr: /enc/<encrypted-blob>  (ready-to-use path)
```

**Use encrypted URLs in requests:**

```bash
# Path-style
GET /300x200,webp/enc/<encrypted-blob>

# Query-style
GET /proxy?url=<encrypted-blob>&enc=1&w=300&h=200
```

The `enc` query flag (any value, or just its presence) signals that `url` is encrypted.

> **Note:** The same source URL always produces the same encrypted blob. The IV is the first 16 bytes of `HMAC-SHA256(key, url)`, which keeps CDN cache hits and lets previewproxy reject a blob that was changed or made with another IV. Rotate your key if you need to invalidate existing blobs.

> **Recommended:** Use with `PP_HMAC_KEY` signing, so that a client cannot change the transforms of an encrypted URL.

### URL Aliases

Map short scheme names to real HTTP base URLs to avoid exposing domains in requests:

```ini
PP_URL_ALIASES=mycdn=https://img.example.com,cdn2=https://other.com
```

Then use the alias scheme in path-style or query-style requests:

```bash
# Path-style with alias
GET /300x200,webp/mycdn:/photos/dog.jpg

# Query-style with alias
GET /proxy?url=mycdn:/photos/dog.jpg&w=300
```

- Aliases bypass `PP_ALLOWED_HOSTS` and private IP blocking.
- Base URL must be `http://` or `https://`

## Development

### Requirements

**Runtime**

- `ffmpeg` + `ffprobe` - video frame extraction and duration probing (`apt install ffmpeg` / `brew install ffmpeg`)

**Build-time native libs**

- `libheif` - HEIF/HEIC image support
- `libdav1d` - AV1 decoder (used by libheif)
- `pkg-config`, `cmake`, `nasm` - build toolchain

```shell
# Ubuntu / Debian
sudo apt install ffmpeg pkg-config cmake nasm libheif-dev libdav1d-dev

# macOS
brew install ffmpeg pkg-config cmake nasm libheif dav1d
```

### Commands

```shell
# Start dev server
cargo run

# Or with watch mode
cargo watch -q -x run

# Run tests
cargo test

# Format
cargo fmt

# Lint
cargo clippy
```

### Release builds

Releases build binaries for Linux, macOS on Apple Silicon, and Windows. To build them all from a pull request without a release, add the `release-build` label to it.

## Contributing

Contributions are welcome. Please open an issue or pull request at [github.com/ViGrise/previewproxy](https://github.com/ViGrise/previewproxy).

## License

Apache 2.0 - see [LICENSE](LICENSE).
