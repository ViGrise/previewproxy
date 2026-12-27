use image::DynamicImage;
use moxcms::{ColorProfile, DataColorSpace, Layout, TransformOptions};

/// Converts an image from the RGB color space of its ICC profile to sRGB, the space that viewers
/// assume for an image without a profile. An image that this cannot convert stays as it is.
pub fn to_srgb(img: DynamicImage, icc_profile: Option<&[u8]>) -> DynamicImage {
  let Some(profile) = icc_profile.and_then(|icc| ColorProfile::new_from_slice(icc).ok()) else {
    return img;
  };
  // Decoders turn CMYK into RGB without the profile, which then does not describe the pixels.
  if profile.color_space != DataColorSpace::Rgb || !img.color().has_color() {
    return img;
  }
  let Ok(transform) = profile.create_transform_8bit(
    Layout::Rgba,
    &ColorProfile::new_srgb(),
    Layout::Rgba,
    TransformOptions::default(),
  ) else {
    tracing::warn!("ICC profile is not usable, colors stay unconverted");
    return img;
  };

  // Most profiles describe sRGB itself. Their images keep their exact pixels.
  let probe: Vec<u8> = (0..125u32)
    .flat_map(|i| [i % 5, i / 5 % 5, i / 25].map(|step| (step * 63) as u8))
    .collect::<Vec<_>>()
    .chunks(3)
    .flat_map(|rgb| [rgb[0], rgb[1], rgb[2], 255])
    .collect();
  let mut converted = vec![0; probe.len()];
  let is_srgb = transform.transform(&probe, &mut converted).is_ok()
    && probe
      .iter()
      .zip(&converted)
      .all(|(before, after)| before.abs_diff(*after) <= 1);
  if is_srgb {
    return img;
  }

  let source = img.into_rgba8();
  let mut target = image::RgbaImage::new(source.width(), source.height());
  match transform.transform(source.as_raw(), &mut target) {
    Ok(()) => target.into(),
    Err(_) => source.into(),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn pixel_after(profile: ColorProfile, color: [u8; 4]) -> [u8; 4] {
    let img = image::RgbaImage::from_pixel(4, 4, image::Rgba(color));
    let icc = profile.encode().unwrap();
    to_srgb(img.into(), Some(&icc)).to_rgba8().get_pixel(1, 1).0
  }

  #[test]
  fn test_display_p3_becomes_srgb() {
    // Display P3 (200, 100, 50) is (215, 93, 31) in sRGB.
    let [r, g, b, a] = pixel_after(ColorProfile::new_display_p3(), [200, 100, 50, 128]);
    assert!(
      r.abs_diff(215) <= 1 && g.abs_diff(93) <= 1 && b.abs_diff(31) <= 1,
      "{r} {g} {b}"
    );
    assert_eq!(a, 128);
  }

  #[test]
  fn test_srgb_keeps_its_exact_pixels() {
    let color = [201, 99, 51, 255];
    assert_eq!(pixel_after(ColorProfile::new_srgb(), color), color);
  }

  #[test]
  fn test_broken_profile_leaves_the_image() {
    let img = DynamicImage::new_rgb8(2, 2);
    assert_eq!(to_srgb(img.clone(), Some(b"not a profile")), img);
  }
}
