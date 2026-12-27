use super::color_profile::to_srgb;
use crate::common::errors::ProxyError;
use image::DynamicImage;
use std::io::Cursor;

#[tracing::instrument(skip(bytes), fields(input_bytes = bytes.len()))]
pub fn dispatch(mime: &str, bytes: &[u8]) -> Result<DynamicImage, ProxyError> {
  tracing::debug!(
    detected_format = mime,
    input_bytes = bytes.len(),
    "decode: dispatching"
  );
  match mime {
    "image/svg+xml" => decode_svg(bytes),
    "image/vnd.adobe.photoshop" | "image/x-photoshop" => decode_psd(bytes),
    "image/heic" | "image/heif" => decode_heic(bytes),
    "application/pdf" => decode_pdf(bytes),
    "image/jxl" => decode_jxl(bytes),
    _ => decode_via_image_crate(bytes),
  }
}

pub(super) fn decode_via_image_crate(bytes: &[u8]) -> Result<DynamicImage, ProxyError> {
  use image::ImageDecoder;

  tracing::trace!("Decoding image using the image crate");
  let mut reader = image::ImageReader::new(Cursor::new(bytes))
    .with_guessed_format()
    .map_err(|e| ProxyError::InternalError(e.to_string()))?;
  reader.limits(image_limits());
  let failed = |e: image::ImageError| ProxyError::InternalError(e.to_string());
  let mut decoder = reader.into_decoder().map_err(failed)?;
  let mut limits = image_limits();
  limits.reserve(decoder.total_bytes()).map_err(failed)?;
  decoder.set_limits(limits).map_err(failed)?;
  // The output carries no EXIF data, so the pixels take the orientation that EXIF asks for.
  let orientation = decoder.orientation().map_err(failed)?;
  let icc_profile = decoder.icc_profile().map_err(failed)?;
  let img = DynamicImage::from_decoder(decoder).map_err(failed)?;
  let mut img = to_srgb(img, icc_profile.as_deref());
  img.apply_orientation(orientation);
  Ok(img)
}

pub(crate) fn image_limits() -> image::Limits {
  use crate::modules::proxy::dto::params::{MAX_IMAGE_ALLOC, MAX_SOURCE_DIMENSION};
  let mut limits = image::Limits::default();
  limits.max_image_width = Some(MAX_SOURCE_DIMENSION);
  limits.max_image_height = Some(MAX_SOURCE_DIMENSION);
  limits.max_alloc = Some(MAX_IMAGE_ALLOC);
  limits
}

/// Applies the limits of `image_limits` to decoders that take none of their own.
fn check_dimensions(width: u32, height: u32) -> Result<(), ProxyError> {
  use crate::modules::proxy::dto::params::{MAX_IMAGE_ALLOC, MAX_SOURCE_DIMENSION};
  if width > MAX_SOURCE_DIMENSION
    || height > MAX_SOURCE_DIMENSION
    || u64::from(width) * u64::from(height) * 4 > MAX_IMAGE_ALLOC
  {
    return Err(ProxyError::SourceTooLarge);
  }
  Ok(())
}

/// Width and height from the fixed-size header of a PSD file.
fn psd_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
  let field = |at: usize| Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
  Some((field(18)?, field(14)?))
}

fn decode_svg(bytes: &[u8]) -> Result<DynamicImage, ProxyError> {
  use resvg::tiny_skia::{Pixmap, Transform};
  use resvg::usvg::{ImageHrefResolver, Options, Resolvers, Tree};

  let resolvers = Resolvers {
    // An SVG may embed images as data URLs; references to files of this host stay unresolved.
    image_href: ImageHrefResolver {
      resolve_data: ImageHrefResolver::default_data_resolver(),
      resolve_string: Box::new(|_, _, _| None),
    },
    ..Resolvers::default()
  };
  tracing::trace!("Parsing SVG data");
  let tree = Tree::from_data(bytes, &Options::default(), &resolvers)
    .map_err(|e| ProxyError::InternalError(format!("svg parse: {e}")))?;

  let size = tree.size();
  let width = if size.width() > 0.0 {
    size.width() as u32
  } else {
    1024
  };
  let height = if size.height() > 0.0 {
    size.height() as u32
  } else {
    1024
  };
  let width = width.min(4096);
  let height = height.min(4096);

  tracing::trace!(
    "Rendering SVG to pixmap with dimensions {}x{}",
    width,
    height
  );
  let mut pixmap = Pixmap::new(width, height)
    .ok_or_else(|| ProxyError::InternalError("svg: failed to create pixmap".to_string()))?;

  resvg::render(&tree, Transform::default(), &mut pixmap.as_mut());

  tracing::trace!("Converting SVG pixmap to RGBA image");
  let rgba = image::RgbaImage::from_raw(width, height, pixmap.data().to_vec())
    .ok_or_else(|| ProxyError::InternalError("svg: pixmap to image failed".to_string()))?;

  Ok(DynamicImage::ImageRgba8(rgba))
}

fn decode_psd(bytes: &[u8]) -> Result<DynamicImage, ProxyError> {
  tracing::trace!("Decoding PSD data");
  if let Some((width, height)) = psd_dimensions(bytes) {
    check_dimensions(width, height)?;
  }
  let doc =
    psd::Psd::from_bytes(bytes).map_err(|e| ProxyError::InternalError(format!("psd: {e}")))?;
  let rgba_bytes = doc.rgba();
  let width = doc.width();
  let height = doc.height();

  tracing::trace!(
    "Converting PSD RGBA data to image with dimensions {}x{}",
    width,
    height
  );
  image::RgbaImage::from_raw(width, height, rgba_bytes)
    .map(DynamicImage::ImageRgba8)
    .ok_or_else(|| ProxyError::InternalError("psd: buffer size mismatch".to_string()))
}

fn decode_heic(bytes: &[u8]) -> Result<DynamicImage, ProxyError> {
  use libheif_rs::{ColorSpace, HeifContext, LibHeif, RgbChroma};

  tracing::trace!("Decoding HEIC data");
  let ctx = HeifContext::read_from_bytes(bytes).map_err(|_| ProxyError::HeicDecodeError)?;
  tracing::trace!("Successfully read HEIC context, decoding primary image");
  let handle = ctx
    .primary_image_handle()
    .map_err(|_| ProxyError::HeicDecodeError)?;
  check_dimensions(handle.width(), handle.height())?;
  let lib = LibHeif::new();
  tracing::trace!("Decoding HEIC image to RGBA format");
  let image = lib
    .decode(&handle, ColorSpace::Rgb(RgbChroma::Rgba), None)
    .map_err(|_| ProxyError::HeicDecodeError)?;

  tracing::trace!("Extracting RGBA data from decoded HEIC image");
  let plane = image
    .planes()
    .interleaved
    .ok_or(ProxyError::HeicDecodeError)?;
  let width = image.width();
  let height = image.height();
  check_dimensions(width, height)?;
  let stride = plane.stride;
  let row_bytes = (width * 4) as usize;

  let mut out = vec![0_u8; (width * height * 4) as usize];
  for y in 0..height as usize {
    let src_off = y * stride;
    let dst_off = y * row_bytes;
    out[dst_off..dst_off + row_bytes].copy_from_slice(&plane.data[src_off..src_off + row_bytes]);
  }

  tracing::trace!(
    "Converting HEIC RGBA data to image with dimensions {}x{}",
    width,
    height
  );
  let rgba = image::RgbaImage::from_raw(width, height, out).ok_or(ProxyError::HeicDecodeError)?;
  tracing::trace!("Successfully decoded HEIC image to RGBA format");
  let icc_profile = handle.color_profile_raw().map(|profile| profile.data);
  Ok(to_srgb(rgba.into(), icc_profile.as_deref()))
}

fn decode_jxl(bytes: &[u8]) -> Result<DynamicImage, ProxyError> {
  use image::ImageDecoder;
  use jxl_oxide::{JxlThreadPool, integration::JxlDecoder};

  tracing::trace!("Decoding JPEG XL data");
  let failed = |e: image::ImageError| ProxyError::InternalError(format!("jxl: {e}"));
  let mut decoder =
    JxlDecoder::with_thread_pool(Cursor::new(bytes), JxlThreadPool::none()).map_err(failed)?;
  let (width, height) = decoder.dimensions();
  check_dimensions(width, height)?;
  decoder.set_limits(image_limits()).map_err(failed)?;
  let icc_profile = decoder.icc_profile().map_err(failed)?;
  let img = DynamicImage::from_decoder(decoder).map_err(failed)?;
  let img = to_srgb(img, icc_profile.as_deref());
  // The source may hold 16-bit or float samples, which some encoders do not take.
  Ok(DynamicImage::ImageRgba8(img.into_rgba8()))
}

fn decode_pdf(bytes: &[u8]) -> Result<DynamicImage, ProxyError> {
  use pdfium_render::prelude::*;
  use std::{cell::RefCell, mem::ManuallyDrop, sync::Mutex};

  // PDFium is a C library with global process state - it cannot be re-initialized
  // after being dropped. The lock serializes initialization and rendering across
  // threads, and each spawn_blocking worker thread initializes its binding once.
  static PDFIUM_LOCK: Mutex<()> = Mutex::new(());
  let _guard = PDFIUM_LOCK
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner);
  thread_local! {
    // Bindings live for the process lifetime, including worker thread teardown.
    static PDFIUM: RefCell<Option<ManuallyDrop<Pdfium>>> = const { RefCell::new(None) };
  }

  PDFIUM.with(|cell| {
    let mut slot = cell.borrow_mut();
    if slot.is_none() {
      tracing::trace!("Initializing PDFium (once per thread)");
      *slot = Some(ManuallyDrop::new(Pdfium::new(
        Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path("./"))
          .or_else(|_| Pdfium::bind_to_system_library())
          .map_err(|_| ProxyError::PdfRenderError)?,
      )));
    }
    let pdfium = slot.as_ref().unwrap();

    tracing::trace!("Loading PDF document");
    let doc = pdfium
      .load_pdf_from_byte_slice(bytes, None)
      .map_err(|_| ProxyError::PdfRenderError)?;

    tracing::trace!("Accessing first page of PDF");
    let page = doc.pages().get(0).map_err(|_| ProxyError::PdfRenderError)?;

    let render_config = PdfRenderConfig::new()
      .set_target_width(1200)
      .set_maximum_height(1600);

    tracing::trace!("Rendering PDF page to bitmap");
    let bitmap = page
      .render_with_config(&render_config)
      .map_err(|_| ProxyError::PdfRenderError)?;

    tracing::trace!("Converting PDF bitmap to image");
    let img = bitmap.as_image().map_err(|_| ProxyError::PdfRenderError)?;

    Ok(DynamicImage::ImageRgba8(img.into_rgba8()))
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn security_image_dimension_limit() {
    use crate::modules::proxy::dto::params::MAX_SOURCE_DIMENSION;
    let mut bytes = Cursor::new(Vec::new());
    DynamicImage::new_rgba8(MAX_SOURCE_DIMENSION + 1, 1)
      .write_to(&mut bytes, image::ImageFormat::Png)
      .unwrap();
    assert!(decode_via_image_crate(bytes.get_ref()).is_err());
  }

  fn minimal_svg() -> Vec<u8> {
    br#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">
      <rect width="10" height="10" fill="red"/>
    </svg>"#
      .to_vec()
  }

  #[test]
  fn test_decode_svg() {
    let img = dispatch("image/svg+xml", &minimal_svg()).unwrap();
    assert_eq!(img.width(), 10);
    assert_eq!(img.height(), 10);
  }

  #[test]
  fn test_decode_svg_no_dimensions_uses_default() {
    let svg = br#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="10" height="10"/></svg>"#;
    let img = dispatch("image/svg+xml", svg).unwrap();
    assert!(img.width() > 0 && img.height() > 0);
  }

  #[test]
  fn test_dispatch_fallback_to_image_crate() {
    use crate::modules::transform::test_helpers::tiny_png_bytes;
    let img = dispatch("image/png", &tiny_png_bytes()).unwrap();
    assert!(img.width() > 0);
  }

  #[test]
  fn test_dispatch_unknown_mime_falls_back() {
    use crate::modules::transform::test_helpers::tiny_png_bytes;
    let img = dispatch("image/avif", &tiny_png_bytes());
    let _ = img;
  }

  #[test]
  #[ignore = "requires libheif system library and HEIC fixture"]
  fn test_decode_heic() {
    let bytes = std::fs::read("tests/fixtures/minimal.heic").unwrap();
    let img = dispatch("image/heic", &bytes).unwrap();
    assert!(img.width() > 0);
  }

  #[test]
  #[ignore = "requires pdfium runtime library and PDF fixture"]
  fn test_decode_pdf() {
    let bytes = std::fs::read("tests/fixtures/minimal.pdf").unwrap();
    let img = dispatch("application/pdf", &bytes).unwrap();
    assert!(img.width() > 0 && img.height() > 0);
  }

  fn svg_with_image(href: &str) -> Vec<u8> {
    format!(
      r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><image href="{href}" width="8" height="8"/></svg>"#
    )
    .into_bytes()
  }

  #[test]
  fn security_svg_reads_no_local_files() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let mut png = Cursor::new(Vec::new());
    image::RgbImage::from_pixel(8, 8, image::Rgb([255, 0, 0]))
      .write_to(&mut png, image::ImageFormat::Png)
      .unwrap();
    let mut file = tempfile::Builder::new().suffix(".png").tempfile().unwrap();
    std::io::Write::write_all(&mut file, png.get_ref()).unwrap();

    let local = decode_svg(&svg_with_image(file.path().to_str().unwrap())).unwrap();
    assert_eq!(local.to_rgba8().get_pixel(4, 4).0, [0, 0, 0, 0]);

    let embedded = format!("data:image/png;base64,{}", STANDARD.encode(png.get_ref()));
    let embedded = decode_svg(&svg_with_image(&embedded)).unwrap();
    assert_eq!(embedded.to_rgba8().get_pixel(4, 4).0, [255, 0, 0, 255]);
  }

  #[test]
  fn security_psd_dimension_limit() {
    let mut header = b"8BPS\x00\x01\x00\x00\x00\x00\x00\x00\x00\x04".to_vec();
    header.extend_from_slice(&30_000u32.to_be_bytes());
    header.extend_from_slice(&30_000u32.to_be_bytes());
    header.extend_from_slice(&[0, 8, 0, 3]);
    assert!(matches!(
      decode_psd(&header),
      Err(ProxyError::SourceTooLarge)
    ));
  }

  #[test]
  fn test_exif_orientation_is_applied() {
    use image::{ImageEncoder, codecs::jpeg::JpegEncoder};
    // Left half red and right half blue. Orientation 6 asks for a clockwise quarter turn.
    let stored = image::RgbImage::from_fn(32, 16, |x, _| {
      image::Rgb(if x < 16 { [255, 0, 0] } else { [0, 0, 255] })
    });
    let exif = b"II*\x00\x08\x00\x00\x00\x01\x00\x12\x01\x03\x00\x01\x00\x00\x00\x06\x00\x00\x00\x00\x00\x00\x00";
    let mut bytes = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut bytes, 95);
    encoder.set_exif_metadata(exif.to_vec()).unwrap();
    encoder
      .write_image(&stored, 32, 16, image::ExtendedColorType::Rgb8)
      .unwrap();

    let shown = dispatch("image/jpeg", &bytes).unwrap().to_rgb8();
    assert_eq!(shown.dimensions(), (16, 32));
    assert!(shown.get_pixel(8, 4)[0] > 200, "red is at the top");
    assert!(shown.get_pixel(8, 28)[2] > 200, "blue is at the bottom");
  }

  #[test]
  fn test_jpeg_with_a_wide_color_profile_becomes_srgb() {
    use image::{ImageEncoder, codecs::jpeg::JpegEncoder};
    let photo = image::RgbImage::from_pixel(16, 16, image::Rgb([200, 100, 50]));
    let mut bytes = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut bytes, 100);
    let profile = moxcms::ColorProfile::new_display_p3().encode().unwrap();
    encoder.set_icc_profile(profile).unwrap();
    encoder
      .write_image(&photo, 16, 16, image::ExtendedColorType::Rgb8)
      .unwrap();
    let decoded = dispatch("image/jpeg", &bytes).unwrap().to_rgb8();
    let [r, g, b] = decoded.get_pixel(8, 8).0;
    assert!(
      r.abs_diff(215) <= 3 && g.abs_diff(93) <= 3 && b.abs_diff(31) <= 3,
      "{r} {g} {b}"
    );
  }
}
