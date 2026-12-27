use crate::common::errors::ProxyError;
use crate::modules::proxy::dto::params::MAX_DIMENSION;
use image::{DynamicImage, imageops::FilterType};

fn scale_to(img: &DynamicImage, w: u32, h: u32, pick: fn(f64, f64) -> f64) -> f64 {
  pick(
    f64::from(w) / f64::from(img.width()),
    f64::from(h) / f64::from(img.height()),
  )
}

/// Bounds the buffer between the two passes of a resize, which is as wide as the source and as high
/// as the result.
fn check_working_size(source_w: u32, result_h: u32) -> Result<(), ProxyError> {
  if u64::from(source_w) * u64::from(result_h) > u64::from(MAX_DIMENSION).pow(2) {
    return Err(ProxyError::SourceTooLarge);
  }
  Ok(())
}

/// Fills `w` x `h` with the centre of the image. The crop comes first, so the work depends on the
/// result and stays small for a very long or very wide source.
fn resize_to_cover(img: &DynamicImage, w: u32, h: u32) -> Result<DynamicImage, ProxyError> {
  let scale = scale_to(img, w, h, f64::max);
  let crop_w = ((f64::from(w) / scale).round() as u32).clamp(1, img.width());
  let crop_h = ((f64::from(h) / scale).round() as u32).clamp(1, img.height());
  check_working_size(crop_w, h)?;
  let x = (img.width() - crop_w) / 2;
  let y = (img.height() - crop_h) / 2;
  Ok(
    img
      .crop_imm(x, y, crop_w, crop_h)
      .resize_exact(w, h, FilterType::Lanczos3),
  )
}

/// Resizes to `w` x `h`, which `scale-down` does only for a larger image; a missing or zero side follows from the aspect ratio. No side of the result
/// passes `MAX_DIMENSION`: an image whose derived side would is scaled to fit inside it.
#[tracing::instrument(skip(img), fields(orig_w = img.width(), orig_h = img.height()))]
pub fn resize(
  img: DynamicImage,
  w: Option<u32>,
  h: Option<u32>,
  fit: &str,
) -> Result<DynamicImage, ProxyError> {
  let (orig_w, orig_h) = (img.width(), img.height());
  let derive =
    |side: u32, from: u32, to: u32| ((side as f32 * (to as f32 / from as f32)) as u32).max(1);

  let (derived_w, derived_h) = match (w.filter(|w| *w > 0), h.filter(|h| *h > 0)) {
    (None, None) => return Ok(img),
    (None, Some(h)) => (derive(orig_w, orig_h, h), h),
    (Some(w), None) => (w, derive(orig_h, orig_w, w)),
    (Some(w), Some(h)) => (w, h),
  };
  let target_w = derived_w.min(MAX_DIMENSION);
  let target_h = derived_h.min(MAX_DIMENSION);
  let clamped = (target_w, target_h) != (derived_w, derived_h);

  let result = match fit {
    "scale-down" if scale_to(&img, target_w, target_h, f64::min) >= 1.0 => return Ok(img),
    "cover" | "crop" if !clamped => resize_to_cover(&img, target_w, target_h)?,
    _ => {
      let scale = scale_to(&img, target_w, target_h, f64::min);
      check_working_size(orig_w, (f64::from(orig_h) * scale).round() as u32)?;
      img.resize(target_w, target_h, FilterType::Lanczos3)
    }
  };
  tracing::debug!(target_w, target_h, fit, "resize: op applied");
  Ok(result)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::modules::transform::test_helpers::tiny_png_bytes;
  use image::ImageReader;
  use std::io::Cursor;

  fn load_tiny() -> image::DynamicImage {
    ImageReader::new(Cursor::new(tiny_png_bytes()))
      .with_guessed_format()
      .unwrap()
      .decode()
      .unwrap()
  }

  #[test]
  fn test_resize_both_dims() {
    let img = load_tiny();
    let result = resize(img, Some(10), Some(10), "contain").unwrap();
    assert_eq!(result.width(), 10);
    assert_eq!(result.height(), 10);
  }

  #[test]
  fn test_resize_no_dims_returns_unchanged() {
    let img = load_tiny();
    let (orig_w, orig_h) = (img.width(), img.height());
    let result = resize(img, None, None, "contain").unwrap();
    assert_eq!(result.width(), orig_w);
    assert_eq!(result.height(), orig_h);
  }

  #[test]
  fn test_derived_side_stays_within_limit() {
    let tall = DynamicImage::new_rgb8(1, 2000);
    let resized = resize(tall, Some(64), None, "contain").unwrap();
    assert_eq!((resized.width(), resized.height()), (4, MAX_DIMENSION));
  }

  #[test]
  fn test_cover_of_a_very_long_source_keeps_its_centre() {
    let mut strip = image::RgbImage::new(1, 16384);
    for y in 8000..8384 {
      strip.put_pixel(0, y, image::Rgb([255, 0, 0]));
    }
    let covered = resize(strip.into(), Some(256), Some(256), "cover")
      .unwrap()
      .into_rgb8();
    assert_eq!(covered.dimensions(), (256, 256));
    assert_eq!(covered.get_pixel(128, 128).0, [255, 0, 0]);
  }

  #[test]
  fn test_oversized_working_buffer_is_rejected() {
    assert!(check_working_size(16384, 4096).is_ok());
    assert!(check_working_size(16384, 4097).is_err());
  }

  #[test]
  fn test_scale_down_never_enlarges() {
    let size = |w, h| {
      let img = DynamicImage::new_rgb8(40, 20);
      let resized = resize(img, w, h, "scale-down").unwrap();
      (resized.width(), resized.height())
    };
    assert_eq!(size(Some(400), None), (40, 20));
    assert_eq!(size(Some(400), Some(10)), (20, 10));
    assert_eq!(size(Some(20), None), (20, 10));
  }
}
