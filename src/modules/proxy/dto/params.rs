use crate::common::errors::ProxyError;

#[derive(Debug, Clone, PartialEq)]
pub enum SeekMode {
  /// Absolute seconds from start (clamped >= 0). e.g. `t=5.0`
  Absolute(f32),
  /// Ratio of total duration 0.0-1.0 (clamped). e.g. `t=0.5r`
  Relative(f32),
  /// Middle of video (50% of duration via ffprobe). e.g. `t=auto`
  Auto,
}

#[derive(Debug, Clone, PartialEq)]
pub enum GifAnimRange {
  All,
  From(usize),
  Range(usize, usize),
  Last(usize),
}

#[derive(Debug, Clone, Default)]
pub struct TransformParams {
  /// Output width in pixels (max 8192).
  pub w: Option<u32>,
  /// Output height in pixels (max 8192).
  pub h: Option<u32>,
  /// Resize mode: `contain`, `cover`, `crop`, or `scale-down`.
  pub fit: Option<String>,
  /// Output format: `webp`, `jpeg`, `png`, `avif`, `gif`, `bmp`, `tiff`, `ico`, `jxl`.
  pub format: Option<String>,
  /// JPEG/WebP quality 1-100.
  pub q: Option<u32>,
  /// Clockwise rotation in degrees (e.g. 90, 180, 270).
  pub rotate: Option<u32>,
  /// Flip axis: `h` (horizontal) or `v` (vertical).
  pub flip: Option<String>,
  /// Gaussian blur radius 0-100.
  pub blur: Option<f32>,
  /// Convert to grayscale.
  pub grayscale: Option<bool>,
  /// Seek mode for video thumbnail extraction.
  pub seek: Option<SeekMode>,
  /// Brightness adjustment (-255 to 255).
  pub bright: Option<i32>,
  /// Contrast adjustment (-255 to 255).
  pub contrast: Option<i32>,
  /// Watermark image URL (http/https/s3/local).
  pub wm: Option<String>,
  /// Watermark opacity multiplier (0.0-1.0). Applied to image and text watermarks.
  pub wm_opacity: Option<f32>,
  /// Watermark position: ce no so ea we noea nowe soea sowe re
  pub wm_pos: Option<String>,
  /// Watermark X offset in pixels (tile spacing for re).
  pub wm_x: Option<i32>,
  /// Watermark Y offset in pixels (tile spacing for re).
  pub wm_y: Option<i32>,
  /// Watermark scale relative to base image width (default 0.15; 0 = no resize).
  pub wm_scale: Option<f32>,
  /// Text watermark content (URL-safe string). Takes lower priority than `wm`.
  pub wmt: Option<String>,
  /// Background hex color without `#`, e.g. `ffffff` (default), used to flatten
  /// transparency when the output format cannot store it (JPEG).
  pub bg: Option<String>,
  /// Text watermark hex color without `#`, e.g. `ff0000` (default `000000`).
  pub wmt_color: Option<String>,
  /// Text watermark font size in pixels (default 24).
  pub wmt_size: Option<u32>,
  /// Text watermark font family name (default `sans`).
  pub wmt_font: Option<String>,
  /// HMAC signature for request validation (excluded from canonical string).
  pub sig: Option<String>,
  /// Animated GIF frame range selection.
  pub gif_anim: Option<GifAnimRange>,
  /// Return all GIF frames but only transform frames in gif_anim range.
  pub gif_af: Option<bool>,
}

impl TransformParams {
  /// Parse from path wildcard string (everything after the leading slash in /*path).
  /// Splits at the last /https:// or /http:// to find image URL.
  pub fn from_path(path: &str) -> Result<(Self, String), ProxyError> {
    // The part before `/sealed/` must be transforms, so a source URL may contain that segment.
    if let Some((prefix, token)) = path.rsplit_once("/sealed/")
      && !token.contains('/')
      && let Ok(params) = parse_options(prefix.trim_matches('/'))
    {
      return Ok((params, format!("sealed/{token}")));
    }

    // Find last occurrence of each delimiter, in priority order
    let https_pos = path.rfind("/https://");
    let http_pos = path.rfind("/http://");
    let s3_pos = path.rfind("/s3:/");
    let local_pos = path.rfind("/local:/");
    // Also handle percent-encoded slash in local:/ delimiter
    let local_pct_pos = path
      .rfind("/local:%2F")
      .or_else(|| path.rfind("/local:%2f"));
    // The part before `/enc/` must be transforms, so a source URL may contain that segment.
    let enc_pos = path
      .rfind("/enc/")
      .filter(|pos| parse_options(path[..*pos].trim_matches('/')).is_ok());

    // Find last alias-style delimiter: /WORD:/ where WORD doesn't produce ://
    // Scan for ":/" occurrences and find the preceding "/" to get the split pos
    let alias_pos = {
      let bytes = path.as_bytes();
      let mut last: Option<usize> = None;
      let mut i = 0usize;
      while i + 1 < bytes.len() {
        if bytes[i] == b':' && bytes[i + 1] == b'/' && bytes.get(i + 2) != Some(&b'/') {
          // Walk back to find the preceding '/'
          if let Some(slash) = path[..i].rfind('/') {
            last = Some(slash);
          }
        }
        i += 1;
      }
      last
    };

    // enc/ takes priority: once found, everything after it is the encrypted blob
    // and must not be re-scanned for nested URL delimiters (e.g. alias:/ inside the blob).
    let split_pos = if let Some(pos) = enc_pos {
      Some(pos)
    } else {
      [
        https_pos,
        http_pos,
        s3_pos,
        local_pos,
        local_pct_pos,
        alias_pos,
      ]
      .into_iter()
      .flatten()
      .max()
    };

    let (opts_str, url) = if let Some(pos) = split_pos {
      (&path[..pos], &path[pos + 1..])
    } else {
      // No scheme delimiter found. If the segment before the first '/' parses as
      // valid transform options, the caller wrote e.g. `300x200/my/path.jpg` but
      // forgot to include an absolute URL — that is ambiguous, so we error.
      // Otherwise treat the whole path as a relative URL and let the service
      // resolve it against PP_DEFAULT_SOURCE_URL.
      if let Some(slash) = path.find('/') {
        let prefix = &path[..slash];
        if !prefix.is_empty() && parse_options(prefix).is_ok() {
          return Err(ProxyError::InvalidParams(
            "transform options require an absolute source URL (e.g. /300x200/https://...)"
              .to_string(),
          ));
        }
      }
      ("", path)
    };

    let url = urlencoding::decode(url)
      .unwrap_or_else(|_| url.into())
      .to_string();
    let params = parse_options(opts_str.trim_matches('/'))?;
    Ok((params, url))
  }

  /// Merge other's Some values into self (other takes precedence).
  pub fn merge_from(&mut self, other: TransformParams) {
    if other.w.is_some() {
      self.w = other.w;
    }
    if other.h.is_some() {
      self.h = other.h;
    }
    if other.fit.is_some() {
      self.fit = other.fit;
    }
    if other.format.is_some() {
      self.format = other.format;
    }
    if other.q.is_some() {
      self.q = other.q;
    }
    if other.rotate.is_some() {
      self.rotate = other.rotate;
    }
    if other.flip.is_some() {
      self.flip = other.flip;
    }
    if other.blur.is_some() {
      self.blur = other.blur;
    }
    if other.grayscale.is_some() {
      self.grayscale = other.grayscale;
    }
    if other.seek.is_some() {
      self.seek = other.seek;
    }
    if other.bright.is_some() {
      self.bright = other.bright;
    }
    if other.contrast.is_some() {
      self.contrast = other.contrast;
    }
    if other.wm.is_some() {
      self.wm = other.wm;
    }
    if other.wm_opacity.is_some() {
      self.wm_opacity = other.wm_opacity;
    }
    if other.wm_pos.is_some() {
      self.wm_pos = other.wm_pos;
    }
    if other.wm_x.is_some() {
      self.wm_x = other.wm_x;
    }
    if other.wm_y.is_some() {
      self.wm_y = other.wm_y;
    }
    if other.wm_scale.is_some() {
      self.wm_scale = other.wm_scale;
    }
    if other.wmt.is_some() {
      self.wmt = other.wmt;
    }
    if other.bg.is_some() {
      self.bg = other.bg;
    }
    if other.wmt_color.is_some() {
      self.wmt_color = other.wmt_color;
    }
    if other.wmt_size.is_some() {
      self.wmt_size = other.wmt_size;
    }
    if other.wmt_font.is_some() {
      self.wmt_font = other.wmt_font;
    }
    if other.sig.is_some() {
      self.sig = other.sig;
    }
    if other.gif_anim.is_some() {
      self.gif_anim = other.gif_anim;
    }
    if other.gif_af.is_some() {
      self.gif_af = other.gif_af;
    }
  }

  /// Canonical string for HMAC and cache key (excludes sig): the transforms, then the source URL.
  pub fn canonical_string(&self, url: &str) -> String {
    format!("{}:{url}", self.canonical_transforms())
  }

  /// Parses transforms written as in path-style requests, such as `480x480,webp`.
  pub fn from_options(options: &str) -> Result<Self, ProxyError> {
    parse_options(options)
  }

  /// The transforms in canonical form (excludes sig).
  /// Clients sign this string, so the order of the keys is part of the public contract.
  /// Free text is escaped, so one string describes exactly one request.
  pub fn canonical_transforms(&self) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(v) = &self.blur {
      parts.push(format!("blur={v}"));
    }
    if let Some(v) = &self.bright {
      parts.push(format!("bright={v}"));
    }
    if let Some(v) = &self.contrast {
      parts.push(format!("contrast={v}"));
    }
    if let Some(v) = &self.fit {
      parts.push(format!("fit={v}"));
    }
    if let Some(v) = &self.flip {
      parts.push(format!("flip={v}"));
    }
    if let Some(v) = &self.format {
      parts.push(format!("format={v}"));
    }
    if self.gif_af == Some(true) {
      parts.push("gif_af=1".to_string());
    }
    if let Some(r) = &self.gif_anim {
      let s = match r {
        GifAnimRange::All => "gif_anim=all".to_string(),
        GifAnimRange::From(x) => format!("gif_anim={x}"),
        GifAnimRange::Range(x, y) => format!("gif_anim={x}-{y}"),
        GifAnimRange::Last(n) => format!("gif_anim=-{n}"),
      };
      parts.push(s);
    }
    if let Some(v) = &self.grayscale {
      parts.push(format!("grayscale={}", if *v { 1 } else { 0 }));
    }
    if let Some(v) = &self.h {
      parts.push(format!("h={v}"));
    }
    if let Some(v) = &self.q {
      parts.push(format!("q={v}"));
    }
    if let Some(v) = &self.rotate {
      parts.push(format!("rotate={v}"));
    }
    match &self.seek {
      Some(SeekMode::Auto) => parts.push("seek=auto".to_string()),
      Some(SeekMode::Relative(r)) => parts.push(format!("seek={r}r")),
      Some(SeekMode::Absolute(s)) => parts.push(format!("seek={s}")),
      None => {}
    }
    if let Some(v) = &self.w {
      parts.push(format!("w={v}"));
    }
    if let Some(v) = &self.wm {
      parts.push(format!("wm={}", escape_source(v)));
    }
    if let Some(v) = self.wm_opacity {
      parts.push(format!("wm_opacity={:.4}", v));
    }
    if let Some(v) = &self.wm_pos {
      parts.push(format!("wm_pos={}", escape_free_text(v)));
    }
    if let Some(v) = self.wm_x {
      parts.push(format!("wm_x={v}"));
    }
    if let Some(v) = self.wm_y {
      parts.push(format!("wm_y={v}"));
    }
    if let Some(v) = self.wm_scale {
      parts.push(format!("wm_scale={:.4}", v));
    }
    if let Some(v) = &self.wmt {
      parts.push(format!("wmt={}", escape_free_text(v)));
    }
    if let Some(v) = &self.bg {
      parts.push(format!("bg={}", escape_free_text(v)));
    }
    if let Some(v) = &self.wmt_color {
      parts.push(format!("wmt_color={}", escape_free_text(v)));
    }
    if let Some(v) = self.wmt_size {
      parts.push(format!("wmt_size={v}"));
    }
    if let Some(v) = &self.wmt_font {
      parts.push(format!("wmt_font={}", escape_free_text(v)));
    }
    parts.join("&")
  }

  /// Returns true if any transform option is set.
  pub fn has_transforms(&self) -> bool {
    self.w.is_some()
      || self.h.is_some()
      || self.fit.is_some()
      || self.format.is_some()
      || self.q.is_some()
      || self.rotate.is_some()
      || self.flip.is_some()
      || self.blur.is_some()
      || self.grayscale.is_some()
      || self.seek.is_some()
      || self.bright.is_some()
      || self.contrast.is_some()
      || self.wm.is_some()
      || self.wmt.is_some()
      || self.gif_anim.is_some()
  }

  /// Returns true if any transform other than format/quality/sig is set.
  /// Used by allow-skips to determine if re-encoding is forced.
  pub fn has_non_format_transforms(&self) -> bool {
    self.w.is_some()
      || self.h.is_some()
      || self.fit.is_some()
      || self.rotate.is_some()
      || self.flip.is_some()
      || self.blur.is_some()
      || self.grayscale.is_some()
      || self.seek.is_some()
      || self.bright.is_some()
      || self.contrast.is_some()
      || self.wm.is_some()
      || self.wmt.is_some()
      || self.gif_anim.is_some()
      || self.gif_af.is_some()
  }
}

/// Percent-encodes the characters that separate the parts of a canonical string.
fn escape_free_text(value: &str) -> String {
  value
    .replace('%', "%25")
    .replace('&', "%26")
    .replace(':', "%3A")
}

/// `escape_free_text` for a source URL, whose scheme stays readable.
fn escape_source(url: &str) -> String {
  match url.split_once(":/") {
    Some((scheme, rest))
      if !scheme.is_empty()
        && scheme
          .chars()
          .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.' | '_')) =>
    {
      format!("{scheme}:/{}", escape_free_text(rest))
    }
    _ => escape_free_text(url),
  }
}

fn parse_gif_anim_value(s: &str) -> Result<GifAnimRange, ProxyError> {
  if s.is_empty() || s == "all" {
    return Ok(GifAnimRange::All);
  }
  if let Some(rest) = s.strip_prefix('-') {
    let n = rest
      .parse::<usize>()
      .map_err(|_| ProxyError::InvalidParams("invalid gif_anim".to_string()))?;
    return Ok(GifAnimRange::Last(n));
  }
  // split_once takes only the first '-'; "1-2-3" correctly fails at y_str.parse
  if let Some((x_str, y_str)) = s.split_once('-') {
    let x = x_str
      .parse::<usize>()
      .map_err(|_| ProxyError::InvalidParams("invalid gif_anim".to_string()))?;
    let y = y_str
      .parse::<usize>()
      .map_err(|_| ProxyError::InvalidParams("invalid gif_anim".to_string()))?;
    return Ok(GifAnimRange::Range(x, y));
  }
  let x = s
    .parse::<usize>()
    .map_err(|_| ProxyError::InvalidParams("invalid gif_anim".to_string()))?;
  Ok(GifAnimRange::From(x))
}

pub(crate) const MAX_IMAGE_ALLOC: u64 = 256 * 1024 * 1024;
pub(crate) const MAX_GIF_FRAMES: usize = 256;
const MAX_WATERMARK_SIZE: u32 = 512;
const MAX_WATERMARK_SCALE: f32 = 1.0;
pub(crate) const MAX_DIMENSION: u32 = 8192;
pub(crate) const MAX_SOURCE_DIMENSION: u32 = 16384;
const MAX_BLUR: f32 = 100.0;

fn parse_options(opts: &str) -> Result<TransformParams, ProxyError> {
  let mut p = TransformParams::default();
  if opts.is_empty() {
    return Ok(p);
  }
  for token in opts.split(',') {
    let token = token.trim();
    if token.is_empty() {
      continue;
    }
    // WxH
    if let Some((w_str, h_str)) = token.split_once('x')
      && let (Ok(w), Ok(h)) = (w_str.parse::<u32>(), h_str.parse::<u32>())
    {
      p.w = Some(w);
      p.h = Some(h);
      continue;
    }
    // q80
    if let Some(rest) = token.strip_prefix('q')
      && let Ok(v) = rest.parse::<u32>()
    {
      p.q = Some(v);
      continue;
    }
    // r90 r180 r270
    if let Some(rest) = token.strip_prefix('r')
      && let Ok(v) = rest.parse::<u32>()
    {
      p.rotate = Some(v);
      continue;
    }
    // blur:5
    if let Some(val) = token.strip_prefix("blur:")
      && let Ok(v) = val.parse::<f32>()
    {
      p.blur = Some(v);
      continue;
    }
    // seek:5.0 / seek:0.5r / seek:auto
    if let Some(val) = token.strip_prefix("seek:") {
      if val == "auto" {
        p.seek = Some(SeekMode::Auto);
        continue;
      }
      if let Some(rel) = val.strip_suffix('r')
        && let Ok(v) = rel.parse::<f32>()
      {
        if !v.is_finite() {
          return Err(ProxyError::InvalidParams("invalid seek".into()));
        }
        p.seek = Some(SeekMode::Relative(v.clamp(0.0, 1.0)));
        continue;
      }
      if let Ok(v) = val.parse::<f32>() {
        if !v.is_finite() {
          return Err(ProxyError::InvalidParams("invalid seek".into()));
        }
        p.seek = Some(SeekMode::Absolute(v.max(0.0)));
        continue;
      }
    }
    // bright:10
    if let Some(val) = token.strip_prefix("bright:")
      && let Ok(v) = val.parse::<i32>()
    {
      p.bright = Some(v);
      continue;
    }
    // contrast:5
    if let Some(val) = token.strip_prefix("contrast:")
      && let Ok(v) = val.parse::<i32>()
    {
      p.contrast = Some(v);
      continue;
    }
    // wm:https://...
    if let Some(val) = token.strip_prefix("wm:") {
      p.wm = Some(val.to_string());
      continue;
    }
    // wm_opacity:0.5
    if let Some(val) = token.strip_prefix("wm_opacity:")
      && let Ok(v) = val.parse::<f32>()
    {
      p.wm_opacity = Some(v.clamp(0.0, 1.0));
      continue;
    }
    // wm_pos:ce
    if let Some(val) = token.strip_prefix("wm_pos:") {
      p.wm_pos = Some(val.to_string());
      continue;
    }
    // wm_x:10
    if let Some(val) = token.strip_prefix("wm_x:")
      && let Ok(v) = val.parse::<i32>()
    {
      p.wm_x = Some(v);
      continue;
    }
    // wm_y:-5
    if let Some(val) = token.strip_prefix("wm_y:")
      && let Ok(v) = val.parse::<i32>()
    {
      p.wm_y = Some(v);
      continue;
    }
    // wm_scale:0.15
    if let Some(val) = token.strip_prefix("wm_scale:")
      && let Ok(v) = val.parse::<f32>()
    {
      p.wm_scale = Some(v.max(0.0));
      continue;
    }
    // wmt:text
    if let Some(val) = token.strip_prefix("wmt:") {
      p.wmt = Some(val.to_string());
      continue;
    }
    // bg:ffffff
    if let Some(val) = token.strip_prefix("bg:") {
      p.bg = Some(val.to_string());
      continue;
    }
    // wmt_color:ff0000
    if let Some(val) = token.strip_prefix("wmt_color:") {
      p.wmt_color = Some(val.to_string());
      continue;
    }
    // wmt_size:24
    if let Some(val) = token.strip_prefix("wmt_size:")
      && let Ok(v) = val.parse::<u32>()
    {
      p.wmt_size = Some(v);
      continue;
    }
    // wmt_font:sans
    if let Some(val) = token.strip_prefix("wmt_font:") {
      p.wmt_font = Some(val.to_string());
      continue;
    }
    // sig:hash
    if let Some(val) = token.strip_prefix("sig:") {
      p.sig = Some(val.to_string());
      continue;
    }
    // gif_anim / gif_anim:X / gif_anim:X-Y / gif_anim:-N
    if token == "gif_anim" {
      p.gif_anim = Some(GifAnimRange::All);
      continue;
    }
    if let Some(val) = token.strip_prefix("gif_anim:") {
      p.gif_anim = Some(parse_gif_anim_value(val)?);
      continue;
    }
    // gif_af
    if token == "gif_af" {
      p.gif_af = Some(true);
      continue;
    }
    match token {
      "contain" | "cover" | "crop" | "scale-down" => {
        p.fit = Some(token.to_string());
      }
      "webp" | "jpeg" | "png" | "avif" | "gif" | "bmp" | "tiff" | "ico" | "jxl" => {
        p.format = Some(token.to_string());
      }
      "fliph" => {
        p.flip = Some("h".to_string());
      }
      "flipv" => {
        p.flip = Some("v".to_string());
      }
      "grayscale" => {
        p.grayscale = Some(true);
      }
      _ => {
        // Try key=value or key:value syntax (= takes priority over :)
        let sep_pos = token
          .find('=')
          .or_else(|| token.find(':').filter(|_| token.contains(':')));
        let Some(sep) = sep_pos else {
          return Err(ProxyError::InvalidParams(format!(
            "Unknown option: {token}"
          )));
        };
        let key = &token[..sep];
        let val = &token[sep + 1..];
        match key {
          "w" => {
            p.w = Some(
              val
                .parse::<u32>()
                .map_err(|_| ProxyError::InvalidParams("invalid w".to_string()))?,
            )
          }
          "h" => {
            p.h = Some(
              val
                .parse::<u32>()
                .map_err(|_| ProxyError::InvalidParams("invalid h".to_string()))?,
            )
          }
          "q" => {
            p.q = Some(
              val
                .parse::<u32>()
                .map_err(|_| ProxyError::InvalidParams("invalid q".to_string()))?,
            )
          }
          "r" | "rotate" => {
            p.rotate = Some(
              val
                .parse::<u32>()
                .map_err(|_| ProxyError::InvalidParams("invalid rotate".to_string()))?,
            )
          }
          "fit" => match val {
            "contain" | "cover" | "crop" | "scale-down" => p.fit = Some(val.to_string()),
            _ => {
              return Err(ProxyError::InvalidParams(format!("invalid fit: {val}")));
            }
          },
          "format" => match val {
            "jpeg" | "png" | "webp" | "avif" | "gif" | "bmp" | "tiff" | "ico" | "jxl" | "best" => {
              p.format = Some(val.to_string())
            }
            _ => {
              return Err(ProxyError::InvalidParams(format!("invalid format: {val}")));
            }
          },
          "flip" => match val {
            "h" | "v" => p.flip = Some(val.to_string()),
            _ => {
              return Err(ProxyError::InvalidParams(format!("invalid flip: {val}")));
            }
          },
          "grayscale" => p.grayscale = Some(val == "1" || val.eq_ignore_ascii_case("true")),
          "blur" => {
            p.blur = Some(
              val
                .parse::<f32>()
                .map_err(|_| ProxyError::InvalidParams("invalid blur".to_string()))?,
            )
          }
          "bright" => {
            p.bright = Some(
              val
                .parse::<i32>()
                .map_err(|_| ProxyError::InvalidParams("invalid bright".to_string()))?,
            )
          }
          "contrast" => {
            p.contrast = Some(
              val
                .parse::<i32>()
                .map_err(|_| ProxyError::InvalidParams("invalid contrast".to_string()))?,
            )
          }
          "seek" => {
            if val == "auto" {
              p.seek = Some(SeekMode::Auto);
            } else if let Some(rel) = val.strip_suffix('r') {
              let ratio = rel
                .parse::<f32>()
                .map_err(|_| ProxyError::InvalidParams("invalid seek".to_string()))?;
              if !ratio.is_finite() {
                return Err(ProxyError::InvalidParams("invalid seek".into()));
              }
              p.seek = Some(SeekMode::Relative(ratio.clamp(0.0, 1.0)));
            } else {
              let secs = val
                .parse::<f32>()
                .map_err(|_| ProxyError::InvalidParams("invalid seek".to_string()))?;
              if !secs.is_finite() {
                return Err(ProxyError::InvalidParams("invalid seek".into()));
              }
              p.seek = Some(SeekMode::Absolute(secs.max(0.0)));
            }
          }
          "wm" => p.wm = Some(val.to_string()),
          "wm_opacity" => {
            p.wm_opacity = Some(
              val
                .parse::<f32>()
                .map_err(|_| ProxyError::InvalidParams("invalid wm_opacity".to_string()))?
                .clamp(0.0, 1.0),
            )
          }
          "wm_pos" => p.wm_pos = Some(val.to_string()),
          "wm_x" => {
            p.wm_x = Some(
              val
                .parse::<i32>()
                .map_err(|_| ProxyError::InvalidParams("invalid wm_x".to_string()))?,
            )
          }
          "wm_y" => {
            p.wm_y = Some(
              val
                .parse::<i32>()
                .map_err(|_| ProxyError::InvalidParams("invalid wm_y".to_string()))?,
            )
          }
          "wm_scale" => {
            p.wm_scale = Some(
              val
                .parse::<f32>()
                .map_err(|_| ProxyError::InvalidParams("invalid wm_scale".to_string()))?
                .max(0.0),
            )
          }
          "wmt" => p.wmt = Some(val.to_string()),
          "bg" => p.bg = Some(val.to_string()),
          "wmt_color" => p.wmt_color = Some(val.to_string()),
          "wmt_size" => {
            p.wmt_size = Some(
              val
                .parse::<u32>()
                .map_err(|_| ProxyError::InvalidParams("invalid wmt_size".to_string()))?,
            )
          }
          "wmt_font" => p.wmt_font = Some(val.to_string()),
          "sig" => p.sig = Some(val.to_string()),
          "gif_anim" => p.gif_anim = Some(parse_gif_anim_value(val)?),
          "gif_af" => p.gif_af = Some(val == "1" || val.eq_ignore_ascii_case("true")),
          _ => {
            return Err(ProxyError::InvalidParams(format!(
              "Unknown option: {token}"
            )));
          }
        }
      }
    }
  }
  if p.wm_scale.is_some_and(|value| !value.is_finite()) {
    return Err(ProxyError::InvalidParams("invalid wm_scale".into()));
  }
  p.wm_scale = p
    .wm_scale
    .map(|value| value.clamp(0.0, MAX_WATERMARK_SCALE));
  p.wmt_size = p.wmt_size.map(|value| value.min(MAX_WATERMARK_SIZE));
  p.w = p.w.map(|v| v.min(MAX_DIMENSION));
  p.h = p.h.map(|v| v.min(MAX_DIMENSION));
  p.blur = p.blur.map(|v| v.clamp(0.0, MAX_BLUR));
  Ok(p)
}

/// Parse from query string HashMap into TransformParams.
pub fn from_query(
  query: &std::collections::HashMap<String, String>,
) -> Result<TransformParams, ProxyError> {
  let mut p = TransformParams::default();
  macro_rules! parse_field {
    ($field:ident, $key:expr, $typ:ty) => {
      if let Some(v) = query.get($key) {
        p.$field = Some(
          v.parse::<$typ>()
            .map_err(|_| ProxyError::InvalidParams(format!("invalid {}", $key)))?,
        );
      }
    };
  }
  parse_field!(w, "w", u32);
  parse_field!(h, "h", u32);
  parse_field!(q, "q", u32);
  parse_field!(rotate, "rotate", u32);
  parse_field!(blur, "blur", f32);
  parse_field!(bright, "bright", i32);
  parse_field!(contrast, "contrast", i32);
  if let Some(fit) = query.get("fit") {
    match fit.as_str() {
      "contain" | "cover" | "crop" | "scale-down" => p.fit = Some(fit.clone()),
      _ => return Err(ProxyError::InvalidParams(format!("invalid fit: {fit}"))),
    }
  }
  if let Some(format) = query.get("format") {
    match format.as_str() {
      "jpeg" | "png" | "webp" | "avif" | "gif" | "bmp" | "tiff" | "ico" | "jxl" | "best" => {
        p.format = Some(format.clone())
      }
      _ => {
        return Err(ProxyError::InvalidParams(format!(
          "invalid format: {format}"
        )));
      }
    }
  }
  if let Some(flip) = query.get("flip") {
    match flip.as_str() {
      "h" | "v" => p.flip = Some(flip.clone()),
      _ => return Err(ProxyError::InvalidParams(format!("invalid flip: {flip}"))),
    }
  }
  if let Some(v) = query.get("wm") {
    p.wm = Some(v.clone());
  }
  if let Some(v) = query.get("wm_opacity") {
    p.wm_opacity = Some(
      v.parse::<f32>()
        .map_err(|_| ProxyError::InvalidParams("invalid wm_opacity".to_string()))?
        .clamp(0.0, 1.0),
    );
  }
  if let Some(v) = query.get("wm_pos") {
    p.wm_pos = Some(v.clone());
  }
  if let Some(v) = query.get("wm_x") {
    p.wm_x = Some(
      v.parse::<i32>()
        .map_err(|_| ProxyError::InvalidParams("invalid wm_x".to_string()))?,
    );
  }
  if let Some(v) = query.get("wm_y") {
    p.wm_y = Some(
      v.parse::<i32>()
        .map_err(|_| ProxyError::InvalidParams("invalid wm_y".to_string()))?,
    );
  }
  if let Some(v) = query.get("wm_scale") {
    p.wm_scale = Some(
      v.parse::<f32>()
        .map_err(|_| ProxyError::InvalidParams("invalid wm_scale".to_string()))?
        .max(0.0),
    );
  }
  if let Some(v) = query.get("wmt") {
    p.wmt = Some(v.clone());
  }
  if let Some(v) = query.get("bg") {
    p.bg = Some(v.clone());
  }
  if let Some(v) = query.get("wmt_color") {
    p.wmt_color = Some(v.clone());
  }
  if let Some(v) = query.get("wmt_size") {
    p.wmt_size = Some(
      v.parse::<u32>()
        .map_err(|_| ProxyError::InvalidParams("invalid wmt_size".to_string()))?,
    );
  }
  if let Some(v) = query.get("wmt_font") {
    p.wmt_font = Some(v.clone());
  }
  if let Some(v) = query.get("sig") {
    p.sig = Some(v.clone());
  }
  if let Some(v) = query.get("grayscale") {
    p.grayscale = Some(v == "1" || v.eq_ignore_ascii_case("true"));
  }
  if let Some(v) = query.get("seek") {
    if v == "auto" {
      p.seek = Some(SeekMode::Auto);
    } else if let Some(rel) = v.strip_suffix('r') {
      let ratio = rel
        .parse::<f32>()
        .map_err(|_| ProxyError::InvalidParams("invalid seek".to_string()))?;
      if !ratio.is_finite() {
        return Err(ProxyError::InvalidParams("invalid seek".into()));
      }
      p.seek = Some(SeekMode::Relative(ratio.clamp(0.0, 1.0)));
    } else {
      let secs = v
        .parse::<f32>()
        .map_err(|_| ProxyError::InvalidParams("invalid seek".to_string()))?;
      if !secs.is_finite() {
        return Err(ProxyError::InvalidParams("invalid seek".into()));
      }
      p.seek = Some(SeekMode::Absolute(secs.max(0.0)));
    }
  }
  if let Some(v) = query.get("gif_anim") {
    p.gif_anim = Some(parse_gif_anim_value(v)?);
  }
  if let Some(v) = query.get("gif_af") {
    p.gif_af = Some(v == "1" || v.eq_ignore_ascii_case("true"));
  }
  if p.wm_scale.is_some_and(|value| !value.is_finite()) {
    return Err(ProxyError::InvalidParams("invalid wm_scale".into()));
  }
  p.wm_scale = p
    .wm_scale
    .map(|value| value.clamp(0.0, MAX_WATERMARK_SCALE));
  p.wmt_size = p.wmt_size.map(|value| value.min(MAX_WATERMARK_SIZE));
  p.w = p.w.map(|v| v.min(MAX_DIMENSION));
  p.h = p.h.map(|v| v.min(MAX_DIMENSION));
  p.blur = p.blur.map(|v| v.clamp(0.0, MAX_BLUR));
  Ok(p)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn security_seek_and_watermark_limits() {
    for value in ["NaN", "inf", "-inf", "NaNr"] {
      let q = std::collections::HashMap::from([("seek".into(), value.into())]);
      assert!(from_query(&q).is_err(), "{value}");
      assert!(
        TransformParams::from_path(&format!("seek:{value}/https://example.com/v.mp4")).is_err()
      );
    }
    let q = std::collections::HashMap::from([
      ("wmt_size".into(), "99999".into()),
      ("wm_scale".into(), "999".into()),
    ]);
    let p = from_query(&q).unwrap();
    assert_eq!(p.wmt_size, Some(512));
    assert_eq!(p.wm_scale, Some(1.0));
  }

  #[test]
  fn test_path_parse_basic() {
    let (params, url) =
      TransformParams::from_path("300x200,webp,q80/https://example.com/img.jpg").unwrap();
    assert_eq!(params.w, Some(300));
    assert_eq!(params.h, Some(200));
    assert_eq!(params.format, Some("webp".to_string()));
    assert_eq!(params.q, Some(80));
    assert_eq!(url, "https://example.com/img.jpg");
  }

  #[test]
  fn test_path_no_options() {
    let (params, url) = TransformParams::from_path("https://example.com/img.jpg").unwrap();
    assert_eq!(params.w, None);
    assert_eq!(params.format, None);
    assert_eq!(url, "https://example.com/img.jpg");
  }

  #[test]
  fn test_watermark_url_split_uses_last_http() {
    // wm URL contains https:// - must split at the LAST /https://
    let (params, url) =
      TransformParams::from_path("wm:https://logo.png/https://example.com/img.jpg").unwrap();
    assert_eq!(params.wm, Some("https://logo.png".to_string()));
    assert_eq!(url, "https://example.com/img.jpg");
  }

  #[test]
  fn test_canonical_string_sorted() {
    let params = TransformParams {
      w: Some(300),
      format: Some("webp".to_string()),
      ..Default::default()
    };
    let s = params.canonical_string("https://example.com/img.jpg");
    assert_eq!(s, "format=webp&w=300:https://example.com/img.jpg");
  }

  #[test]
  fn test_canonical_string_describes_one_request() {
    let with_text = |text: &str| TransformParams {
      wmt: Some(text.to_string()),
      ..Default::default()
    };
    // The text of one request must not read as the source or as a parameter of another.
    assert_ne!(
      with_text("a:https://b.example/x").canonical_string("https://c.example/y"),
      with_text("a").canonical_string("https://b.example/x:https://c.example/y")
    );
    assert_ne!(
      with_text("a&wmt_font=serif").canonical_string("https://c.example/y"),
      TransformParams {
        wmt_font: Some("serif".to_string()),
        ..with_text("a")
      }
      .canonical_string("https://c.example/y")
    );
  }

  #[test]
  fn test_canonical_string_keeps_a_plain_watermark_url() {
    let params = TransformParams {
      wm: Some("https://example.com/logo.png".to_string()),
      ..Default::default()
    };
    assert_eq!(
      params.canonical_string("https://example.com/a.jpg"),
      "wm=https://example.com/logo.png:https://example.com/a.jpg"
    );
  }

  #[test]
  fn test_sealed_segment_inside_a_source_url_is_part_of_the_url() {
    let (params, url) =
      TransformParams::from_path("300x200/https://example.com/sealed/photo").unwrap();
    assert_eq!(params.w, Some(300));
    assert_eq!(url, "https://example.com/sealed/photo");
  }

  #[test]
  fn test_enc_segment_inside_a_source_url_is_part_of_the_url() {
    for (path, width) in [
      ("300x200/https://example.com/enc/photo.jpg", Some(300)),
      ("https://example.com/enc/photo.jpg", None),
    ] {
      let (params, url) = TransformParams::from_path(path).unwrap();
      assert_eq!(params.w, width);
      assert_eq!(url, "https://example.com/enc/photo.jpg");
    }
  }

  #[test]
  fn test_canonical_string_excludes_sig() {
    let params = TransformParams {
      w: Some(100),
      sig: Some("abc123".to_string()),
      ..Default::default()
    };
    let s = params.canonical_string("https://example.com/img.jpg");
    assert_eq!(s, "w=100:https://example.com/img.jpg");
  }

  #[test]
  fn test_query_merge_overrides_path() {
    let mut path_params = TransformParams {
      w: Some(100),
      h: Some(200),
      ..Default::default()
    };
    let query_params = TransformParams {
      w: Some(300),
      ..Default::default()
    };
    path_params.merge_from(query_params);
    assert_eq!(path_params.w, Some(300)); // query wins
    assert_eq!(path_params.h, Some(200)); // path kept
  }

  #[test]
  fn test_grayscale_canonical() {
    let params = TransformParams {
      grayscale: Some(true),
      ..Default::default()
    };
    let s = params.canonical_string("https://example.com/img.jpg");
    assert_eq!(s, "grayscale=1:https://example.com/img.jpg");
  }

  #[test]
  fn test_has_transforms_true() {
    let params = TransformParams {
      w: Some(100),
      ..Default::default()
    };
    assert!(params.has_transforms());
  }

  #[test]
  fn test_has_transforms_false() {
    let params = TransformParams::default();
    assert!(!params.has_transforms());
  }

  #[test]
  fn test_fliph_parsed() {
    let (params, _) = TransformParams::from_path("fliph/https://example.com/img.jpg").unwrap();
    assert_eq!(params.flip, Some("h".to_string()));
  }

  #[test]
  fn test_t_in_canonical_string() {
    let params = TransformParams {
      seek: Some(SeekMode::Absolute(5.0)),
      ..Default::default()
    };
    let s = params.canonical_string("https://example.com/v.mp4");
    assert!(
      s.contains("seek=5"),
      "canonical string must include seek: {s}"
    );
  }

  #[test]
  fn test_has_transforms_t_only() {
    let params = TransformParams {
      seek: Some(SeekMode::Absolute(3.0)),
      ..Default::default()
    };
    assert!(params.has_transforms());
  }

  #[test]
  fn test_format_gif_accepted() {
    let mut map = std::collections::HashMap::new();
    map.insert("format".to_string(), "gif".to_string());
    let p = super::from_query(&map).unwrap();
    assert_eq!(p.format, Some("gif".to_string()));
  }

  #[test]
  fn test_format_avif_now_accepted() {
    let mut map = std::collections::HashMap::new();
    map.insert("format".to_string(), "avif".to_string());
    let p = super::from_query(&map).unwrap();
    assert_eq!(p.format, Some("avif".to_string()));
  }

  #[test]
  fn test_format_jxl_accepted() {
    let mut map = std::collections::HashMap::new();
    map.insert("format".to_string(), "jxl".to_string());
    let p = super::from_query(&map).unwrap();
    assert_eq!(p.format, Some("jxl".to_string()));
  }

  #[test]
  fn test_t_from_query() {
    let mut map = std::collections::HashMap::new();
    map.insert("seek".to_string(), "2.5".to_string());
    let p = super::from_query(&map).unwrap();
    assert_eq!(p.seek, Some(SeekMode::Absolute(2.5)));
  }

  #[test]
  fn test_t_clamped_negative() {
    let mut map = std::collections::HashMap::new();
    map.insert("seek".to_string(), "-1.0".to_string());
    let p = super::from_query(&map).unwrap();
    assert_eq!(p.seek, Some(SeekMode::Absolute(0.0)));
  }

  #[test]
  fn test_t_from_path() {
    let (params, _) = TransformParams::from_path("seek:5.0/https://example.com/v.mp4").unwrap();
    assert_eq!(params.seek, Some(SeekMode::Absolute(5.0)));
  }

  #[test]
  fn test_t_merge_from() {
    let mut base = TransformParams {
      seek: Some(SeekMode::Absolute(1.0)),
      ..Default::default()
    };
    let other = TransformParams {
      seek: Some(SeekMode::Absolute(9.0)),
      ..Default::default()
    };
    base.merge_from(other);
    assert_eq!(base.seek, Some(SeekMode::Absolute(9.0)));
  }

  #[test]
  fn test_blur_parsed() {
    let (params, _) = TransformParams::from_path("blur:3.5/https://example.com/img.jpg").unwrap();
    assert_eq!(params.blur, Some(3.5));
  }

  #[test]
  fn test_s3_no_options() {
    let (params, url) = TransformParams::from_path("s3:/images/photo.jpg").unwrap();
    assert_eq!(params.w, None);
    assert_eq!(url, "s3:/images/photo.jpg");
  }

  #[test]
  fn test_has_transforms_best_format() {
    let p = TransformParams {
      format: Some("best".to_string()),
      ..Default::default()
    };
    assert!(p.has_transforms(), "format=best must count as a transform");
  }

  #[test]
  fn test_has_non_format_transforms_false_with_only_format() {
    let p = TransformParams {
      format: Some("best".to_string()),
      q: Some(85),
      sig: Some("abc".to_string()),
      ..Default::default()
    };
    assert!(!p.has_non_format_transforms());
  }

  #[test]
  fn test_has_non_format_transforms_true_with_resize() {
    let p = TransformParams {
      format: Some("best".to_string()),
      w: Some(100),
      ..Default::default()
    };
    assert!(p.has_non_format_transforms());
  }

  #[test]
  fn test_s3_with_options() {
    let (params, url) = TransformParams::from_path("300x200,webp/s3:/images/photo.jpg").unwrap();
    assert_eq!(params.w, Some(300));
    assert_eq!(params.h, Some(200));
    assert_eq!(params.format, Some("webp".to_string()));
    assert_eq!(url, "s3:/images/photo.jpg");
  }

  #[test]
  fn test_local_no_options() {
    let (params, url) = TransformParams::from_path("local:/srv/img.png").unwrap();
    assert_eq!(params.w, None);
    assert_eq!(url, "local:/srv/img.png");
  }

  #[test]
  fn test_local_percent_encoded_no_options() {
    let (params, url) = TransformParams::from_path("local:%2Fsrv%2Fimg.png").unwrap();
    assert_eq!(params.w, None);
    assert_eq!(url, "local:/srv/img.png");
  }

  #[test]
  fn test_local_percent_encoded_with_options() {
    let (params, url) = TransformParams::from_path("300x200/local:%2Fsrv%2Fimg.png").unwrap();
    assert_eq!(params.w, Some(300));
    assert_eq!(params.h, Some(200));
    assert_eq!(url, "local:/srv/img.png");
  }

  #[test]
  fn test_alias_no_options() {
    let (params, url) = TransformParams::from_path("mycdn:/path/img.jpg").unwrap();
    assert_eq!(params.w, None);
    assert_eq!(url, "mycdn:/path/img.jpg");
  }

  #[test]
  fn test_alias_with_options() {
    let (params, url) = TransformParams::from_path("300x200/mycdn:/path/img.jpg").unwrap();
    assert_eq!(params.w, Some(300));
    assert_eq!(params.h, Some(200));
    assert_eq!(url, "mycdn:/path/img.jpg");
  }

  #[test]
  fn test_watermark_s3_image_https() {
    let (params, url) =
      TransformParams::from_path("wm:s3:/overlay.png/https://example.com/img.jpg").unwrap();
    assert_eq!(params.wm, Some("s3:/overlay.png".to_string()));
    assert_eq!(url, "https://example.com/img.jpg");
  }

  #[test]
  fn test_from_query() {
    let mut map = std::collections::HashMap::new();
    map.insert("w".to_string(), "400".to_string());
    map.insert("format".to_string(), "webp".to_string());
    map.insert("grayscale".to_string(), "1".to_string());
    let params = from_query(&map).unwrap();
    assert_eq!(params.w, Some(400));
    assert_eq!(params.format, Some("webp".to_string()));
    assert_eq!(params.grayscale, Some(true));
  }

  #[test]
  fn test_seek_mode_absolute_path() {
    let (p, _) = TransformParams::from_path("seek:5.0/https://example.com/v.mp4").unwrap();
    assert!(matches!(p.seek, Some(SeekMode::Absolute(v)) if (v - 5.0).abs() < f32::EPSILON));
  }

  #[test]
  fn test_seek_mode_relative_path() {
    let (p, _) = TransformParams::from_path("seek:0.5r/https://example.com/v.mp4").unwrap();
    assert!(matches!(p.seek, Some(SeekMode::Relative(v)) if (v - 0.5).abs() < f32::EPSILON));
  }

  #[test]
  fn test_seek_mode_auto_path() {
    let (p, _) = TransformParams::from_path("seek:auto/https://example.com/v.mp4").unwrap();
    assert!(matches!(p.seek, Some(SeekMode::Auto)));
  }

  #[test]
  fn test_seek_mode_relative_clamped_above_one() {
    let (p, _) = TransformParams::from_path("seek:1.5r/https://example.com/v.mp4").unwrap();
    assert!(matches!(p.seek, Some(SeekMode::Relative(v)) if (v - 1.0).abs() < f32::EPSILON));
  }

  #[test]
  fn test_seek_mode_absolute_negative_clamped() {
    let (p, _) = TransformParams::from_path("seek:-1.0/https://example.com/v.mp4").unwrap();
    assert!(matches!(p.seek, Some(SeekMode::Absolute(v)) if (v - 0.0).abs() < f32::EPSILON));
  }

  #[test]
  fn test_seek_mode_auto_query() {
    let mut map = std::collections::HashMap::new();
    map.insert("seek".to_string(), "auto".to_string());
    let p = super::from_query(&map).unwrap();
    assert!(matches!(p.seek, Some(SeekMode::Auto)));
  }

  #[test]
  fn test_seek_mode_relative_query() {
    let mut map = std::collections::HashMap::new();
    map.insert("seek".to_string(), "0.3r".to_string());
    let p = super::from_query(&map).unwrap();
    assert!(matches!(p.seek, Some(SeekMode::Relative(v)) if (v - 0.3).abs() < 1e-5));
  }

  #[test]
  fn test_seek_mode_canonical_auto() {
    let p = TransformParams {
      seek: Some(SeekMode::Auto),
      ..Default::default()
    };
    assert_eq!(p.canonical_string("u"), "seek=auto:u");
  }

  #[test]
  fn test_seek_mode_canonical_relative() {
    let p = TransformParams {
      seek: Some(SeekMode::Relative(0.5)),
      ..Default::default()
    };
    assert_eq!(p.canonical_string("u"), "seek=0.5r:u");
  }

  #[test]
  fn test_seek_mode_canonical_absolute() {
    let p = TransformParams {
      seek: Some(SeekMode::Absolute(5.0)),
      ..Default::default()
    };
    assert_eq!(p.canonical_string("u"), "seek=5:u");
  }

  #[test]
  fn test_has_transforms_seek_auto() {
    let p = TransformParams {
      seek: Some(SeekMode::Auto),
      ..Default::default()
    };
    assert!(p.has_transforms());
  }

  #[test]
  fn test_gif_anim_has_transforms() {
    use super::GifAnimRange;
    let p = TransformParams {
      gif_anim: Some(GifAnimRange::All),
      ..Default::default()
    };
    assert!(p.has_transforms());
  }

  #[test]
  fn test_gif_anim_has_transforms_from_variant() {
    use super::GifAnimRange;
    let p = TransformParams {
      gif_anim: Some(GifAnimRange::From(1)),
      ..Default::default()
    };
    assert!(p.has_transforms());
  }

  #[test]
  fn test_gif_af_alone_does_not_trigger_has_transforms() {
    let p = TransformParams {
      gif_af: Some(true),
      ..Default::default()
    };
    assert!(!p.has_transforms());
  }

  #[test]
  fn test_gif_anim_canonical_all() {
    use super::GifAnimRange;
    let p = TransformParams {
      gif_anim: Some(GifAnimRange::All),
      ..Default::default()
    };
    assert_eq!(p.canonical_string("u"), "gif_anim=all:u");
  }

  #[test]
  fn test_gif_anim_canonical_from() {
    use super::GifAnimRange;
    let p = TransformParams {
      gif_anim: Some(GifAnimRange::From(2)),
      ..Default::default()
    };
    assert_eq!(p.canonical_string("u"), "gif_anim=2:u");
  }

  #[test]
  fn test_gif_anim_canonical_range() {
    use super::GifAnimRange;
    let p = TransformParams {
      gif_anim: Some(GifAnimRange::Range(1, 5)),
      ..Default::default()
    };
    assert_eq!(p.canonical_string("u"), "gif_anim=1-5:u");
  }

  #[test]
  fn test_gif_anim_canonical_last() {
    use super::GifAnimRange;
    let p = TransformParams {
      gif_anim: Some(GifAnimRange::Last(3)),
      ..Default::default()
    };
    assert_eq!(p.canonical_string("u"), "gif_anim=-3:u");
  }

  #[test]
  fn test_gif_af_canonical_true_included() {
    let p = TransformParams {
      gif_af: Some(true),
      ..Default::default()
    };
    assert!(p.canonical_string("u").contains("gif_af=1"));
  }

  #[test]
  fn test_gif_af_canonical_false_excluded() {
    let p = TransformParams {
      gif_af: Some(false),
      ..Default::default()
    };
    assert!(!p.canonical_string("u").contains("gif_af"));
  }

  // --- Parse tests (Task 2) ---

  #[test]
  fn test_gif_anim_path_all() {
    use super::GifAnimRange;
    let (p, _) = TransformParams::from_path("gif_anim/https://x.com/a.gif").unwrap();
    assert!(matches!(p.gif_anim, Some(GifAnimRange::All)));
  }

  #[test]
  fn test_gif_anim_path_from() {
    use super::GifAnimRange;
    let (p, _) = TransformParams::from_path("gif_anim:2/https://x.com/a.gif").unwrap();
    assert!(matches!(p.gif_anim, Some(GifAnimRange::From(2))));
  }

  #[test]
  fn test_gif_anim_path_range() {
    use super::GifAnimRange;
    let (p, _) = TransformParams::from_path("gif_anim:1-5/https://x.com/a.gif").unwrap();
    assert!(matches!(p.gif_anim, Some(GifAnimRange::Range(1, 5))));
  }

  #[test]
  fn test_gif_anim_path_last() {
    use super::GifAnimRange;
    let (p, _) = TransformParams::from_path("gif_anim:-3/https://x.com/a.gif").unwrap();
    assert!(matches!(p.gif_anim, Some(GifAnimRange::Last(3))));
  }

  #[test]
  fn test_gif_af_path() {
    let (p, _) = TransformParams::from_path("gif_af/https://x.com/a.gif").unwrap();
    assert_eq!(p.gif_af, Some(true));
  }

  #[test]
  fn test_gif_anim_query_all_keyword() {
    use super::GifAnimRange;
    let mut map = std::collections::HashMap::new();
    map.insert("gif_anim".to_string(), "all".to_string());
    let p = super::from_query(&map).unwrap();
    assert!(matches!(p.gif_anim, Some(GifAnimRange::All)));
  }

  #[test]
  fn test_gif_anim_query_all_empty() {
    use super::GifAnimRange;
    let mut map = std::collections::HashMap::new();
    map.insert("gif_anim".to_string(), "".to_string());
    let p = super::from_query(&map).unwrap();
    assert!(matches!(p.gif_anim, Some(GifAnimRange::All)));
  }

  #[test]
  fn test_gif_anim_query_from() {
    use super::GifAnimRange;
    let mut map = std::collections::HashMap::new();
    map.insert("gif_anim".to_string(), "2".to_string());
    let p = super::from_query(&map).unwrap();
    assert!(matches!(p.gif_anim, Some(GifAnimRange::From(2))));
  }

  #[test]
  fn test_gif_anim_query_range() {
    use super::GifAnimRange;
    let mut map = std::collections::HashMap::new();
    map.insert("gif_anim".to_string(), "1-5".to_string());
    let p = super::from_query(&map).unwrap();
    assert!(matches!(p.gif_anim, Some(GifAnimRange::Range(1, 5))));
  }

  #[test]
  fn test_gif_anim_query_last() {
    use super::GifAnimRange;
    let mut map = std::collections::HashMap::new();
    map.insert("gif_anim".to_string(), "-3".to_string());
    let p = super::from_query(&map).unwrap();
    assert!(matches!(p.gif_anim, Some(GifAnimRange::Last(3))));
  }

  #[test]
  fn test_gif_af_query() {
    let mut map = std::collections::HashMap::new();
    map.insert("gif_af".to_string(), "1".to_string());
    let p = super::from_query(&map).unwrap();
    assert_eq!(p.gif_af, Some(true));
  }

  #[test]
  fn test_gif_af_query_false() {
    let mut map = std::collections::HashMap::new();
    map.insert("gif_af".to_string(), "false".to_string());
    let p = super::from_query(&map).unwrap();
    assert_eq!(p.gif_af, Some(false));
  }

  #[test]
  fn test_gif_af_query_zero() {
    let mut map = std::collections::HashMap::new();
    map.insert("gif_af".to_string(), "0".to_string());
    let p = super::from_query(&map).unwrap();
    assert_eq!(p.gif_af, Some(false));
  }

  #[test]
  fn test_gif_anim_path_last_zero_parses_to_last_zero() {
    use super::GifAnimRange;
    // gif_anim:-0 must parse to Last(0) so the runtime error path is exercised
    let (p, _) = TransformParams::from_path("gif_anim:-0/https://x.com/a.gif").unwrap();
    assert!(matches!(p.gif_anim, Some(GifAnimRange::Last(0))));
  }

  #[test]
  fn test_gif_anim_query_last_zero_parses_to_last_zero() {
    use super::GifAnimRange;
    let mut map = std::collections::HashMap::new();
    map.insert("gif_anim".to_string(), "-0".to_string());
    let p = super::from_query(&map).unwrap();
    assert!(matches!(p.gif_anim, Some(GifAnimRange::Last(0))));
  }

  #[test]
  fn test_gif_anim_merge_from() {
    use super::GifAnimRange;
    let mut base = TransformParams {
      gif_anim: Some(GifAnimRange::All),
      ..Default::default()
    };
    let other = TransformParams {
      gif_anim: Some(GifAnimRange::From(2)),
      gif_af: Some(true),
      ..Default::default()
    };
    base.merge_from(other);
    assert!(matches!(base.gif_anim, Some(GifAnimRange::From(2))));
    assert_eq!(base.gif_af, Some(true));
  }

  // --- Path key=value and key:value syntax tests (RED phase) ---

  #[test]
  fn path_w_equals_syntax() {
    let (p, _) = TransformParams::from_path("w=32/https://example.com/img.jpg").unwrap();
    assert_eq!(p.w, Some(32));
  }

  #[test]
  fn path_h_equals_syntax() {
    let (p, _) = TransformParams::from_path("h=32/https://example.com/img.jpg").unwrap();
    assert_eq!(p.h, Some(32));
  }

  #[test]
  fn path_w_colon_syntax() {
    let (p, _) = TransformParams::from_path("w:32/https://example.com/img.jpg").unwrap();
    assert_eq!(p.w, Some(32));
  }

  #[test]
  fn path_h_colon_syntax() {
    let (p, _) = TransformParams::from_path("h:32/https://example.com/img.jpg").unwrap();
    assert_eq!(p.h, Some(32));
  }

  #[test]
  fn path_q_equals_syntax() {
    let (p, _) = TransformParams::from_path("q=80/https://example.com/img.jpg").unwrap();
    assert_eq!(p.q, Some(80));
  }

  #[test]
  fn path_r_equals_syntax() {
    let (p, _) = TransformParams::from_path("r=90/https://example.com/img.jpg").unwrap();
    assert_eq!(p.rotate, Some(90));
  }

  #[test]
  fn path_r_colon_syntax() {
    let (p, _) = TransformParams::from_path("r:90/https://example.com/img.jpg").unwrap();
    assert_eq!(p.rotate, Some(90));
  }

  #[test]
  fn path_rotate_equals_syntax() {
    let (p, _) = TransformParams::from_path("rotate=90/https://example.com/img.jpg").unwrap();
    assert_eq!(p.rotate, Some(90));
  }

  #[test]
  fn path_rotate_colon_syntax() {
    let (p, _) = TransformParams::from_path("rotate:90/https://example.com/img.jpg").unwrap();
    assert_eq!(p.rotate, Some(90));
  }

  #[test]
  fn path_fit_equals_syntax() {
    let (p, _) = TransformParams::from_path("fit=cover/https://example.com/img.jpg").unwrap();
    assert_eq!(p.fit, Some("cover".to_string()));
  }

  #[test]
  fn path_fit_colon_syntax() {
    let (p, _) = TransformParams::from_path("fit:cover/https://example.com/img.jpg").unwrap();
    assert_eq!(p.fit, Some("cover".to_string()));
  }

  #[test]
  fn path_format_equals_syntax() {
    let (p, _) = TransformParams::from_path("format=webp/https://example.com/img.jpg").unwrap();
    assert_eq!(p.format, Some("webp".to_string()));
  }

  #[test]
  fn path_format_colon_syntax() {
    let (p, _) = TransformParams::from_path("format:webp/https://example.com/img.jpg").unwrap();
    assert_eq!(p.format, Some("webp".to_string()));
  }

  #[test]
  fn path_flip_equals_syntax() {
    let (p, _) = TransformParams::from_path("flip=h/https://example.com/img.jpg").unwrap();
    assert_eq!(p.flip, Some("h".to_string()));
  }

  #[test]
  fn path_flip_colon_syntax() {
    let (p, _) = TransformParams::from_path("flip:h/https://example.com/img.jpg").unwrap();
    assert_eq!(p.flip, Some("h".to_string()));
  }

  #[test]
  fn path_grayscale_equals_syntax() {
    let (p, _) = TransformParams::from_path("grayscale=1/https://example.com/img.jpg").unwrap();
    assert_eq!(p.grayscale, Some(true));
  }

  #[test]
  fn path_grayscale_colon_syntax() {
    let (p, _) = TransformParams::from_path("grayscale:1/https://example.com/img.jpg").unwrap();
    assert_eq!(p.grayscale, Some(true));
  }

  #[test]
  fn path_blur_equals_syntax() {
    let (p, _) = TransformParams::from_path("blur=3.5/https://example.com/img.jpg").unwrap();
    assert_eq!(p.blur, Some(3.5));
  }

  #[test]
  fn path_bright_equals_syntax() {
    let (p, _) = TransformParams::from_path("bright=10/https://example.com/img.jpg").unwrap();
    assert_eq!(p.bright, Some(10));
  }

  #[test]
  fn path_contrast_equals_syntax() {
    let (p, _) = TransformParams::from_path("contrast=-5/https://example.com/img.jpg").unwrap();
    assert_eq!(p.contrast, Some(-5));
  }

  #[test]
  fn path_seek_equals_syntax() {
    let (p, _) = TransformParams::from_path("seek=5.0/https://example.com/v.mp4").unwrap();
    assert_eq!(p.seek, Some(SeekMode::Absolute(5.0)));
  }

  #[test]
  fn path_gif_anim_equals_syntax() {
    let (p, _) = TransformParams::from_path("gif_anim=2/https://example.com/a.gif").unwrap();
    assert!(matches!(p.gif_anim, Some(GifAnimRange::From(2))));
  }

  #[test]
  fn path_gif_af_equals_syntax() {
    let (p, _) = TransformParams::from_path("gif_af=1/https://example.com/a.gif").unwrap();
    assert_eq!(p.gif_af, Some(true));
  }

  #[test]
  fn path_wm_equals_syntax() {
    let (p, _) =
      TransformParams::from_path("wm=https://logo.png/https://example.com/img.jpg").unwrap();
    assert_eq!(p.wm, Some("https://logo.png".to_string()));
  }

  #[test]
  fn path_sig_equals_syntax() {
    let (p, _) = TransformParams::from_path("sig=abc123/https://example.com/img.jpg").unwrap();
    assert_eq!(p.sig, Some("abc123".to_string()));
  }

  // --- Path-style vs query-style parity tests ---
  // Each test verifies that equivalent path and query inputs produce the same TransformParams.

  fn q(pairs: &[(&str, &str)]) -> TransformParams {
    let map: std::collections::HashMap<String, String> = pairs
      .iter()
      .map(|(k, v)| (k.to_string(), v.to_string()))
      .collect();
    super::from_query(&map).unwrap()
  }

  fn p(path: &str) -> TransformParams {
    TransformParams::from_path(path).unwrap().0
  }

  #[test]
  fn parity_dimensions() {
    let path = p("300x200/https://example.com/img.jpg");
    let query = q(&[("w", "300"), ("h", "200")]);
    assert_eq!(path.w, query.w);
    assert_eq!(path.h, query.h);
  }

  #[test]
  fn parity_quality() {
    let path = p("q80/https://example.com/img.jpg");
    let query = q(&[("q", "80")]);
    assert_eq!(path.q, query.q);
  }

  #[test]
  fn parity_rotate() {
    let path = p("r90/https://example.com/img.jpg");
    let query = q(&[("rotate", "90")]);
    assert_eq!(path.rotate, query.rotate);
  }

  #[test]
  fn parity_blur() {
    let path = p("blur:3.5/https://example.com/img.jpg");
    let query = q(&[("blur", "3.5")]);
    assert_eq!(path.blur, query.blur);
  }

  #[test]
  fn parity_bright() {
    let path = p("bright:10/https://example.com/img.jpg");
    let query = q(&[("bright", "10")]);
    assert_eq!(path.bright, query.bright);
  }

  #[test]
  fn parity_contrast() {
    let path = p("contrast:-5/https://example.com/img.jpg");
    let query = q(&[("contrast", "-5")]);
    assert_eq!(path.contrast, query.contrast);
  }

  #[test]
  fn parity_fliph() {
    let path = p("fliph/https://example.com/img.jpg");
    let query = q(&[("flip", "h")]);
    assert_eq!(path.flip, query.flip);
  }

  #[test]
  fn parity_flipv() {
    let path = p("flipv/https://example.com/img.jpg");
    let query = q(&[("flip", "v")]);
    assert_eq!(path.flip, query.flip);
  }

  #[test]
  fn parity_grayscale() {
    let path = p("grayscale/https://example.com/img.jpg");
    let query = q(&[("grayscale", "1")]);
    assert_eq!(path.grayscale, query.grayscale);
  }

  #[test]
  fn parity_fit() {
    for fit in ["contain", "cover", "crop", "scale-down"] {
      let path = p(&format!("{fit}/https://example.com/img.jpg"));
      let query = q(&[("fit", fit)]);
      assert_eq!(path.fit, query.fit, "fit={fit}");
    }
  }

  #[test]
  fn parity_format() {
    for fmt in [
      "webp", "jpeg", "png", "avif", "gif", "bmp", "tiff", "ico", "jxl",
    ] {
      let path = p(&format!("{fmt}/https://example.com/img.jpg"));
      let query = q(&[("format", fmt)]);
      assert_eq!(path.format, query.format, "format={fmt}");
    }
  }

  #[test]
  fn parity_seek_absolute() {
    let path = p("seek:5.0/https://example.com/v.mp4");
    let query = q(&[("seek", "5.0")]);
    assert_eq!(path.seek, query.seek);
  }

  #[test]
  fn parity_seek_relative() {
    let path = p("seek:0.5r/https://example.com/v.mp4");
    let query = q(&[("seek", "0.5r")]);
    assert_eq!(path.seek, query.seek);
  }

  #[test]
  fn parity_seek_auto() {
    let path = p("seek:auto/https://example.com/v.mp4");
    let query = q(&[("seek", "auto")]);
    assert_eq!(path.seek, query.seek);
  }

  #[test]
  fn parity_gif_anim_all() {
    let path = p("gif_anim/https://example.com/a.gif");
    let query = q(&[("gif_anim", "all")]);
    assert_eq!(path.gif_anim, query.gif_anim);
  }

  #[test]
  fn parity_gif_anim_from() {
    let path = p("gif_anim:2/https://example.com/a.gif");
    let query = q(&[("gif_anim", "2")]);
    assert_eq!(path.gif_anim, query.gif_anim);
  }

  #[test]
  fn parity_gif_anim_range() {
    let path = p("gif_anim:1-5/https://example.com/a.gif");
    let query = q(&[("gif_anim", "1-5")]);
    assert_eq!(path.gif_anim, query.gif_anim);
  }

  #[test]
  fn parity_gif_anim_last() {
    let path = p("gif_anim:-3/https://example.com/a.gif");
    let query = q(&[("gif_anim", "-3")]);
    assert_eq!(path.gif_anim, query.gif_anim);
  }

  #[test]
  fn parity_gif_af() {
    let path = p("gif_af/https://example.com/a.gif");
    let query = q(&[("gif_af", "1")]);
    assert_eq!(path.gif_af, query.gif_af);
  }

  #[test]
  fn parity_wm() {
    let path = p("wm:https://logo.png/https://example.com/img.jpg");
    let query = q(&[("wm", "https://logo.png")]);
    assert_eq!(path.wm, query.wm);
  }

  #[test]
  fn parity_sig() {
    let path = p("sig:abc123/https://example.com/img.jpg");
    let query = q(&[("sig", "abc123")]);
    assert_eq!(path.sig, query.sig);
  }

  #[test]
  fn test_from_path_enc_with_params() {
    let (params, url) = TransformParams::from_path("300x200/enc/ENCRYPTEDBLOB123").unwrap();
    assert_eq!(params.w, Some(300));
    assert_eq!(params.h, Some(200));
    assert_eq!(url, "enc/ENCRYPTEDBLOB123");
  }

  #[test]
  fn test_from_path_enc_no_params() {
    let (params, url) = TransformParams::from_path("enc/ENCRYPTEDBLOB123").unwrap();
    assert!(params.w.is_none());
    assert_eq!(url, "enc/ENCRYPTEDBLOB123");
  }

  #[test]
  fn test_from_path_enc_url_starts_with_enc_prefix() {
    let (_, url) = TransformParams::from_path("q80/enc/someblob").unwrap();
    assert!(
      url.starts_with("enc/"),
      "url must start with enc/ for controller detection"
    );
  }

  #[test]
  fn test_from_path_enc_blob_containing_alias_url() {
    // Regression: alias-style delimiter inside the blob must not shadow /enc/
    let (params, url) = TransformParams::from_path("32x32/enc/cdn:/uploads/file.pdf").unwrap();
    assert_eq!(params.w, Some(32));
    assert_eq!(params.h, Some(32));
    assert_eq!(url, "enc/cdn:/uploads/file.pdf");
  }

  #[test]
  fn new_wm_fields_default_none() {
    let p = TransformParams::default();
    assert!(p.wm_opacity.is_none());
    assert!(p.wm_pos.is_none());
    assert!(p.wm_x.is_none());
    assert!(p.wm_y.is_none());
    assert!(p.wm_scale.is_none());
    assert!(p.wmt.is_none());
    assert!(p.wmt_color.is_none());
    assert!(p.wmt_size.is_none());
    assert!(p.wmt_font.is_none());
  }

  #[test]
  fn wmt_counts_as_transform() {
    let p = TransformParams {
      wmt: Some("hello".to_string()),
      ..Default::default()
    };
    assert!(p.has_transforms());
    assert!(p.has_non_format_transforms());
  }

  #[test]
  fn path_parse_wm_opacity() {
    let (p, _) = TransformParams::from_path("wm_opacity:0.5/https://example.com/img.jpg").unwrap();
    assert_eq!(p.wm_opacity, Some(0.5));
  }

  #[test]
  fn path_parse_wm_pos() {
    let (p, _) = TransformParams::from_path("wm_pos:ce/https://example.com/img.jpg").unwrap();
    assert_eq!(p.wm_pos, Some("ce".to_string()));
  }

  #[test]
  fn path_parse_wm_x_y_scale() {
    let (p, _) =
      TransformParams::from_path("wm_x:10,wm_y:-5,wm_scale:0.2/https://example.com/img.jpg")
        .unwrap();
    assert_eq!(p.wm_x, Some(10));
    assert_eq!(p.wm_y, Some(-5));
    assert_eq!(p.wm_scale, Some(0.2));
  }

  #[test]
  fn path_parse_wmt() {
    let (p, _) = TransformParams::from_path("wmt:Hello/https://example.com/img.jpg").unwrap();
    assert_eq!(p.wmt, Some("Hello".to_string()));
  }

  #[test]
  fn path_parse_wmt_styling() {
    let (p, _) = TransformParams::from_path(
      "wmt_color:ff0000,wmt_size:32,wmt_font:sans/https://example.com/img.jpg",
    )
    .unwrap();
    assert_eq!(p.wmt_color, Some("ff0000".to_string()));
    assert_eq!(p.wmt_size, Some(32));
    assert_eq!(p.wmt_font, Some("sans".to_string()));
  }

  #[test]
  fn query_parse_wm_new_params() {
    use std::collections::HashMap;
    let mut q = HashMap::new();
    q.insert("wm_opacity".to_string(), "0.8".to_string());
    q.insert("wm_pos".to_string(), "noea".to_string());
    q.insert("wm_x".to_string(), "5".to_string());
    q.insert("wm_y".to_string(), "-3".to_string());
    q.insert("wm_scale".to_string(), "0.1".to_string());
    q.insert("wmt".to_string(), "WM".to_string());
    q.insert("wmt_color".to_string(), "ffffff".to_string());
    q.insert("wmt_size".to_string(), "18".to_string());
    q.insert("wmt_font".to_string(), "sans".to_string());
    let p = from_query(&q).unwrap();
    assert_eq!(p.wm_opacity, Some(0.8));
    assert_eq!(p.wm_pos, Some("noea".to_string()));
    assert_eq!(p.wm_x, Some(5));
    assert_eq!(p.wm_y, Some(-3));
    assert_eq!(p.wm_scale, Some(0.1));
    assert_eq!(p.wmt, Some("WM".to_string()));
    assert_eq!(p.wmt_color, Some("ffffff".to_string()));
    assert_eq!(p.wmt_size, Some(18));
    assert_eq!(p.wmt_font, Some("sans".to_string()));
  }

  #[test]
  fn test_relative_path_no_scheme_parsed_as_url() {
    let (params, url) = TransformParams::from_path("build/logo.BnUd846k_Z10Q0xM.webp").unwrap();
    assert!(params.w.is_none());
    assert!(params.format.is_none());
    assert_eq!(url, "build/logo.BnUd846k_Z10Q0xM.webp");
  }

  #[test]
  fn test_relative_path_with_leading_slash_parsed_as_url() {
    let (params, url) = TransformParams::from_path("/assets/img.png").unwrap();
    assert!(params.w.is_none());
    assert_eq!(url, "/assets/img.png");
  }

  #[test]
  fn test_transforms_before_relative_path_errors() {
    // `300x200` is valid transform syntax but there is no absolute URL after it.
    let result = TransformParams::from_path("300x200/build/logo.webp");
    assert!(
      matches!(result, Err(ProxyError::InvalidParams(ref m)) if m.contains("absolute source URL")),
      "got: {result:?}"
    );
  }

  #[test]
  fn test_format_transform_before_relative_path_errors() {
    let result = TransformParams::from_path("webp/build/logo.webp");
    assert!(
      matches!(result, Err(ProxyError::InvalidParams(ref m)) if m.contains("absolute source URL")),
      "got: {result:?}"
    );
  }

  #[test]
  fn test_bg_parsed_from_path_token() {
    let (p, _) =
      TransformParams::from_path("300x200,bg:ff8800/https://example.com/img.png").unwrap();
    assert_eq!(p.bg, Some("ff8800".to_string()));
  }

  #[test]
  fn test_bg_in_canonical_string() {
    let params = TransformParams {
      bg: Some("ff8800".to_string()),
      ..Default::default()
    };
    // The cache key must differ per background.
    assert!(
      params
        .canonical_string("https://example.com/i.png")
        .contains("bg=ff8800")
    );
  }

  #[test]
  fn test_bg_counts_as_no_transform_by_itself() {
    // bg only changes how transparency is flattened, so alone it is not a transform.
    let params = TransformParams {
      bg: Some("ff8800".to_string()),
      ..Default::default()
    };
    assert!(!params.has_transforms());
  }
}
