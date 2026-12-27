use crate::common::errors::ProxyError;
use crate::modules::transform::ops::alpha;
use bytemuck::cast_slice;
use image::{DynamicImage, ImageFormat};
use std::io::Cursor;

/// Encodes with the default background for formats that cannot store alpha.
pub fn encode(
  img: DynamicImage,
  format: &str,
  quality: u32,
) -> Result<(Vec<u8>, String), ProxyError> {
  encode_with_background(img, format, quality, alpha::DEFAULT_BACKGROUND)
}

/// Encodes the image. Transparency is flattened onto `background` for JPEG,
/// which cannot store it; every other format keeps the alpha channel.
#[tracing::instrument(skip(img))]
pub fn encode_with_background(
  img: DynamicImage,
  format: &str,
  quality: u32,
  background: [u8; 3],
) -> Result<(Vec<u8>, String), ProxyError> {
  let (fmt, content_type) = match format {
    "png" => (ImageFormat::Png, "image/png"),
    "gif" => (ImageFormat::Gif, "image/gif"),
    "bmp" => (ImageFormat::Bmp, "image/bmp"),
    "tiff" => (ImageFormat::Tiff, "image/tiff"),
    "ico" => (ImageFormat::Ico, "image/x-icon"),
    "webp" => {
      let bytes = encode_webp(&img, quality)?;
      tracing::debug!(
        format = "webp",
        output_bytes = bytes.len(),
        "encode: op applied"
      );
      return Ok((bytes, "image/webp".to_string()));
    }
    "avif" => {
      let rgba = img.to_rgba8();
      let (width, height) = rgba.dimensions();
      let px: &[ravif::RGBA8] = cast_slice(rgba.as_raw());
      let buf = ravif::Img::new(px, width as usize, height as usize);
      tracing::trace!("Encoding image to AVIF format using ravif");
      let encoded = ravif::Encoder::new()
        .with_quality(quality as f32)
        .with_speed(6)
        .encode_rgba(buf)
        .map_err(|e| ProxyError::InternalError(e.to_string()))?;
      let avif_bytes = encoded.avif_file.to_vec();
      tracing::debug!(
        format = "avif",
        output_bytes = avif_bytes.len(),
        "encode: op applied"
      );
      return Ok((avif_bytes, "image/avif".to_string()));
    }
    "jxl" => {
      let rgba = img.to_rgba8();
      let (width, height) = rgba.dimensions();
      tracing::trace!("Encoding image to JPEG XL format using jixel");
      let config = jixel::EncodeConfig::default()
        .with_quality(quality.clamp(1, 100) as f32)
        .with_num_threads(1);
      let jxl_bytes =
        jixel::encode_image_with_alpha(rgba.as_raw(), width as usize, height as usize, &config)
          .map_err(|e| ProxyError::InternalError(e.to_string()))?;
      tracing::debug!(
        format = "jxl",
        output_bytes = jxl_bytes.len(),
        "encode: op applied"
      );
      return Ok((jxl_bytes, "image/jxl".to_string()));
    }
    _ => (ImageFormat::Jpeg, "image/jpeg"),
  };

  let mut buf = Cursor::new(Vec::new());

  if fmt == ImageFormat::Jpeg {
    let img = if alpha::has_transparency(&img) {
      alpha::flatten(&img, background)
    } else {
      img
    };
    let encoder =
      image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality.clamp(1, 100) as u8);
    tracing::trace!("Encoding image to JPEG format with quality {}", quality);
    img
      .write_with_encoder(encoder)
      .map_err(|e| ProxyError::InternalError(e.to_string()))?;
  } else {
    tracing::trace!("Encoding image to {} format", fmt.to_mime_type());
    img
      .write_to(&mut buf, fmt)
      .map_err(|e| ProxyError::InternalError(e.to_string()))?;
  }

  let out = buf.into_inner();
  tracing::debug!(format, output_bytes = out.len(), "encode: op applied");
  Ok((out, content_type.to_string()))
}

/// Encodes to WebP with loss, or without any loss at quality 100.
fn encode_webp(img: &DynamicImage, quality: u32) -> Result<Vec<u8>, ProxyError> {
  let quality = quality.clamp(1, 100);
  let encode = |encoder: webp::Encoder| {
    encoder
      .encode_simple(quality == 100, quality as f32)
      .map(|encoded| encoded.to_vec())
      .map_err(|e| ProxyError::InternalError(format!("webp: {e:?}")))
  };
  if alpha::has_transparency(img) {
    let rgba = img.to_rgba8();
    encode(webp::Encoder::from_rgba(
      rgba.as_raw(),
      rgba.width(),
      rgba.height(),
    ))
  } else {
    let rgb = img.to_rgb8();
    encode(webp::Encoder::from_rgb(
      rgb.as_raw(),
      rgb.width(),
      rgb.height(),
    ))
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use image::DynamicImage;

  #[test]
  fn test_encode_png() {
    let img = DynamicImage::new_rgb8(2, 2);
    let (bytes, ct) = encode(img, "png", 85).unwrap();
    assert_eq!(ct, "image/png");
    assert_eq!(&bytes[1..4], b"PNG");
  }

  #[test]
  fn test_encode_jpeg() {
    let img = DynamicImage::new_rgb8(2, 2);
    let (bytes, ct) = encode(img, "jpeg", 85).unwrap();
    assert_eq!(ct, "image/jpeg");
    assert_eq!(&bytes[0..2], &[0xFF, 0xD8]);
  }

  #[test]
  fn test_encode_gif() {
    let img = DynamicImage::new_rgb8(2, 2);
    let (bytes, ct) = encode(img, "gif", 85).unwrap();
    assert_eq!(ct, "image/gif");
    assert_eq!(&bytes[..3], b"GIF");
  }

  #[test]
  fn test_encode_bmp() {
    let img = DynamicImage::new_rgb8(2, 2);
    let (bytes, ct) = encode(img, "bmp", 85).unwrap();
    assert_eq!(ct, "image/bmp");
    assert_eq!(&bytes[..2], b"BM");
  }

  #[test]
  fn test_encode_tiff() {
    let img = DynamicImage::new_rgb8(2, 2);
    let (bytes, ct) = encode(img, "tiff", 85).unwrap();
    assert_eq!(ct, "image/tiff");
    assert!(bytes.starts_with(b"II") || bytes.starts_with(b"MM"));
  }

  #[test]
  fn test_encode_ico() {
    let img = DynamicImage::new_rgb8(16, 16);
    let (bytes, ct) = encode(img, "ico", 85).unwrap();
    assert_eq!(ct, "image/x-icon");
    assert_eq!(&bytes[..4], &[0x00, 0x00, 0x01, 0x00]);
  }

  #[test]
  fn test_encode_avif() {
    let img = DynamicImage::new_rgb8(2, 2);
    let (bytes, ct) = encode(img, "avif", 85).unwrap();
    assert_eq!(ct, "image/avif");
    assert!(!bytes.is_empty());
  }

  #[test]
  fn test_encode_jxl() {
    let img = DynamicImage::new_rgb8(4, 4);
    let (bytes, ct) = encode(img, "jxl", 85).unwrap();
    assert_eq!(ct, "image/jxl");
    assert!(!bytes.is_empty());
  }

  /// A picture with enough detail for the quality to change its size.
  fn detailed_image() -> DynamicImage {
    DynamicImage::ImageRgb8(image::RgbImage::from_fn(96, 96, |x, y| {
      let wave = ((x * x + y * 7) % 251) as u8;
      image::Rgb([wave, wave.wrapping_mul(3), (x + y) as u8])
    }))
  }

  #[test]
  fn test_webp_quality_changes_the_size() {
    let size = |quality| encode(detailed_image(), "webp", quality).unwrap().0.len();
    assert!(size(40) * 3 < size(95) * 2);
  }

  #[test]
  fn test_webp_at_quality_100_has_no_loss() {
    let img = detailed_image();
    let (bytes, _) = encode(img.clone(), "webp", 100).unwrap();
    assert_eq!(
      image::load_from_memory(&bytes).unwrap().to_rgb8(),
      img.to_rgb8()
    );
  }

  #[test]
  fn test_webp_and_jxl_keep_transparency() {
    let mut img = image::RgbaImage::from_pixel(31, 17, image::Rgba([200, 40, 40, 255]));
    img.put_pixel(3, 5, image::Rgba([0, 0, 0, 0]));
    for (format, mime) in [("webp", "image/webp"), ("jxl", "image/jxl")] {
      let (bytes, _) = encode(img.clone().into(), format, 85).unwrap();
      let decoded = crate::modules::transform::ops::decode::dispatch(mime, &bytes)
        .unwrap()
        .to_rgba8();
      assert_eq!(decoded.dimensions(), (31, 17), "{format}");
      assert_eq!(decoded.get_pixel(3, 5)[3], 0, "{format}");
      assert_eq!(decoded.get_pixel(20, 10)[3], 255, "{format}");
    }
  }

  #[test]
  fn test_jxl_quality_changes_the_size() {
    let size = |quality| encode(detailed_image(), "jxl", quality).unwrap().0.len();
    assert!(size(40) * 3 < size(95) * 2);
  }

  fn transparent_pixel_image() -> DynamicImage {
    DynamicImage::ImageRgba8(image::ImageBuffer::from_pixel(
      16,
      16,
      image::Rgba([0u8, 0, 0, 0]),
    ))
  }

  #[test]
  fn test_encode_jpeg_flattens_transparency_to_white() {
    let (bytes, _) = encode(transparent_pixel_image(), "jpeg", 90).unwrap();
    let px = image::load_from_memory(&bytes).unwrap().to_rgb8();
    assert!(px.get_pixel(8, 8).0.iter().all(|c| *c > 240));
  }

  #[test]
  fn test_encode_jpeg_uses_custom_background() {
    let (bytes, _) =
      encode_with_background(transparent_pixel_image(), "jpeg", 90, [255, 0, 0]).unwrap();
    let px = image::load_from_memory(&bytes).unwrap().to_rgb8();
    let p = px.get_pixel(8, 8);
    assert!(p[0] > 200 && p[1] < 60 && p[2] < 60, "{p:?}");
  }

  #[test]
  fn test_encode_png_keeps_transparency() {
    let (bytes, _) = encode(transparent_pixel_image(), "png", 90).unwrap();
    let decoded = image::load_from_memory(&bytes).unwrap();
    assert!(alpha::has_transparency(&decoded));
  }
}
