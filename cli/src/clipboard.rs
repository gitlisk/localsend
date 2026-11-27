//! Publish a completed receive batch to the user's Wayland clipboard.
//!
//! The caller owns the received files and must retain them after publication:
//! file managers (and clipboard-history applications) read the offered URIs later.
//! This module never reads clipboard contents, launches files, or injects input.

#[cfg(target_os = "linux")]
pub use linux::{check_available, publish_files};

#[cfg(not(target_os = "linux"))]
pub fn check_available() -> anyhow::Result<()> {
    anyhow::bail!("Clipboard receiving currently requires Linux with a Wayland session")
}

#[cfg(not(target_os = "linux"))]
pub fn publish_files(_paths: &[std::path::PathBuf]) -> anyhow::Result<()> {
    check_available()
}

#[cfg(target_os = "linux")]
mod linux {
    use anyhow::{Context, Result, bail, ensure};
    use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Limits};
    use std::fs::{self, File};
    use std::io::{self, Cursor, Read, Seek, Write};
    use std::path::{Path, PathBuf};
    use url::Url;
    use wl_clipboard_rs::copy::{ClipboardType, MimeSource, MimeType, Options, Source};

    const MAX_FILES: usize = 1024;
    const MAX_URI_LIST_BYTES: usize = 1024 * 1024;
    const MAX_ENCODED_IMAGE_BYTES: u64 = 64 * 1024 * 1024;
    const MAX_IMAGE_DIMENSION: u32 = 16_384;
    const MAX_IMAGE_PIXELS: u64 = 32_000_000;
    const MAX_DECODED_IMAGE_BYTES: u64 = 128 * 1024 * 1024;
    const MAX_PNG_BYTES: usize = 128 * 1024 * 1024;

    struct Representation {
        mime: &'static str,
        bytes: Vec<u8>,
    }

    struct ClipboardOffer {
        representations: Vec<Representation>,
    }

    /// Check the session and data-control protocol without requesting clipboard data.
    ///
    /// The utility probes primary-selection support, but either boolean result means
    /// regular clipboard data-control is available. No selection is read or changed.
    pub fn check_available() -> Result<()> {
        ensure!(
            std::env::var_os("WAYLAND_DISPLAY").is_some()
                || std::env::var_os("WAYLAND_SOCKET").is_some(),
            "No Wayland session is available; run the receiver as a graphical-session user service"
        );
        wl_clipboard_rs::utils::is_primary_selection_supported()
            .context("Cannot access Wayland clipboard data-control in this session")?;
        Ok(())
    }

    /// Publish one atomic selection after validating every path and preparing its data.
    ///
    /// A single supported raster image offers PNG pixels as well as the original file.
    /// A batch offers all original files, never an arbitrary last-completed image.
    /// The library keeps a serving thread alive until another selection replaces it;
    /// consequently the calling receiver process must remain running.
    pub fn publish_files(paths: &[PathBuf]) -> Result<()> {
        prepare_and_publish(paths, |offer| {
            let sources = offer
                .representations
                .into_iter()
                .map(|representation| MimeSource {
                    source: Source::Bytes(representation.bytes.into_boxed_slice()),
                    mime_type: MimeType::Specific(representation.mime.into()),
                })
                .collect();

            let mut options = Options::new();
            options.clipboard(ClipboardType::Regular);
            // A URI list is text syntactically, but must not become a plain-text path
            // fallback in chat composers, terminals, and other ordinary text fields.
            options.omit_additional_text_mime_types(true);
            options.copy_multi(sources).context(
                "The files were received but could not be published to the Wayland clipboard",
            )
        })
    }

    fn prepare_and_publish(
        paths: &[PathBuf],
        publish: impl FnOnce(ClipboardOffer) -> Result<()>,
    ) -> Result<()> {
        // Keep all fallible file/image preparation before the only publishing call.
        let offer = prepare_files(paths)?;
        publish(offer)
    }

    fn prepare_files(paths: &[PathBuf]) -> Result<ClipboardOffer> {
        ensure!(!paths.is_empty(), "Cannot copy an empty receive batch");
        ensure!(
            paths.len() <= MAX_FILES,
            "Too many files in one clipboard batch"
        );

        let mut canonical_paths = Vec::with_capacity(paths.len());
        for path in paths {
            let metadata =
                fs::symlink_metadata(path).context("A received file is no longer available")?;
            ensure!(
                metadata.file_type().is_file(),
                "Clipboard batches must contain regular files, not directories or symbolic links"
            );
            canonical_paths.push(fs::canonicalize(path).context("Cannot resolve a received file")?);
        }

        let uris = file_uris(&canonical_paths)?;
        let mut representations = Vec::with_capacity(3);
        if canonical_paths.len() == 1
            && let Some(bytes) = prepare_image(&canonical_paths[0])?
        {
            representations.push(Representation {
                mime: "image/png",
                bytes,
            });
        }

        let uri_list = format!("{}\r\n", uris.join("\r\n"));
        representations.push(Representation {
            mime: "text/uri-list",
            bytes: uri_list.into_bytes(),
        });
        // This is a copy, never a cut/move. Some file managers use this target in
        // addition to the standard URI list to identify a file-copy operation.
        representations.push(Representation {
            mime: "x-special/gnome-copied-files",
            bytes: format!("copy\n{}", uris.join("\n")).into_bytes(),
        });
        Ok(ClipboardOffer { representations })
    }

    fn file_uris(paths: &[PathBuf]) -> Result<Vec<String>> {
        let mut uris = Vec::with_capacity(paths.len());
        let mut total_bytes = 0usize;
        for path in paths {
            let uri = Url::from_file_path(path)
                .map_err(|_| {
                    anyhow::anyhow!("A received file cannot be represented as a local file URI")
                })?
                .to_string();
            total_bytes = total_bytes
                .checked_add(uri.len() + 2)
                .context("Clipboard file list is too large")?;
            ensure!(
                total_bytes <= MAX_URI_LIST_BYTES,
                "Clipboard file list is too large"
            );
            uris.push(uri);
        }
        Ok(uris)
    }

    fn supported_image_format(format: ImageFormat) -> bool {
        matches!(
            format,
            ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP
        )
    }

    fn prepare_image(path: &Path) -> Result<Option<Vec<u8>>> {
        let mut file =
            File::open(path).context("Cannot read the received file for clipboard preparation")?;
        let mut header = Vec::with_capacity(32);
        Read::by_ref(&mut file)
            .take(32)
            .read_to_end(&mut header)
            .context("Cannot inspect the received file")?;
        let guessed_format = image::guess_format(&header).ok();
        let format = match guessed_format {
            Some(format) if supported_image_format(format) => format,
            _ => {
                // Do not silently publish a broken or mislabeled supported image as
                // a file-only selection. Unknown other file types remain file copies.
                if ImageFormat::from_path(path)
                    .ok()
                    .is_some_and(supported_image_format)
                {
                    bail!("The received image is not a valid PNG, JPEG, or WebP image");
                }
                return Ok(None);
            }
        };

        ensure!(
            file.metadata()
                .context("Cannot inspect the received image")?
                .len()
                <= MAX_ENCODED_IMAGE_BYTES,
            "Image exceeds the 64 MiB clipboard decoding limit"
        );
        file.rewind().context("Cannot read the received image")?;
        let mut encoded = Vec::new();
        file.take(MAX_ENCODED_IMAGE_BYTES + 1)
            .read_to_end(&mut encoded)
            .context("Cannot read the received image")?;
        // Also bound the read if the file grew after the metadata check.
        ensure!(
            encoded.len() as u64 <= MAX_ENCODED_IMAGE_BYTES,
            "Image exceeds the 64 MiB clipboard decoding limit"
        );
        normalize_image(&encoded, format).map(Some)
    }

    fn normalize_image(encoded: &[u8], format: ImageFormat) -> Result<Vec<u8>> {
        ensure!(
            encoded.len() as u64 <= MAX_ENCODED_IMAGE_BYTES,
            "Image exceeds the 64 MiB clipboard decoding limit"
        );
        let mut reader = ImageReader::with_format(Cursor::new(encoded), format);
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
        limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
        limits.max_alloc = Some(MAX_DECODED_IMAGE_BYTES);
        reader.limits(limits);
        let mut decoder = reader
            .into_decoder()
            .context("Cannot decode the received image")?;
        let (width, height) = decoder.dimensions();
        validate_image_size(width, height, decoder.total_bytes())?;
        let orientation = decoder
            .orientation()
            .context("Cannot read image orientation")?;

        // Dimensions and output bytes are explicitly bounded before allocating the
        // decoded image. The decoder's own intermediate-allocation budget is also
        // configured above (image documents max_alloc as a best-effort limit).
        let mut image =
            DynamicImage::from_decoder(decoder).context("Cannot decode the received image")?;
        image.apply_orientation(orientation);
        let rgba = image.into_rgba8();
        let mut png = BoundedBytes::new(MAX_PNG_BYTES);
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(
                rgba.as_raw(),
                rgba.width(),
                rgba.height(),
                image::ExtendedColorType::Rgba8,
            )
            .context("Cannot encode the image for the clipboard")?;
        Ok(png.bytes)
    }

    fn validate_image_size(width: u32, height: u32, decoded_bytes: u64) -> Result<()> {
        ensure!(
            width > 0
                && height > 0
                && width <= MAX_IMAGE_DIMENSION
                && height <= MAX_IMAGE_DIMENSION,
            "Image dimensions exceed the clipboard limit"
        );
        let pixels = u64::from(width) * u64::from(height);
        ensure!(
            pixels <= MAX_IMAGE_PIXELS,
            "Image exceeds the 32 megapixel clipboard limit"
        );
        ensure!(
            decoded_bytes <= MAX_DECODED_IMAGE_BYTES && pixels * 4 <= MAX_DECODED_IMAGE_BYTES,
            "Decoded image exceeds the clipboard memory limit"
        );
        Ok(())
    }

    struct BoundedBytes {
        bytes: Vec<u8>,
        limit: usize,
    }

    impl BoundedBytes {
        fn new(limit: usize) -> Self {
            Self {
                bytes: Vec::new(),
                limit,
            }
        }
    }

    impl Write for BoundedBytes {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let length = self.bytes.len().checked_add(buf.len()).ok_or_else(|| {
                io::Error::other("Encoded clipboard image exceeds its size limit")
            })?;
            if length > self.limit {
                return Err(io::Error::other(
                    "Encoded clipboard image exceeds its size limit",
                ));
            }
            if length > self.bytes.capacity() {
                let capacity = self
                    .bytes
                    .capacity()
                    .saturating_mul(2)
                    .max(length)
                    .min(self.limit);
                self.bytes
                    .try_reserve_exact(capacity - self.bytes.len())
                    .map_err(|_| io::Error::other("Cannot allocate the clipboard image"))?;
            }
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use image::{ImageBuffer, Rgba};

        struct TestDirectory(PathBuf);

        impl TestDirectory {
            fn new() -> Self {
                let path = std::env::temp_dir()
                    .join(format!("localsend-clipboard-test-{}", uuid::Uuid::new_v4()));
                fs::create_dir(&path).unwrap();
                Self(path)
            }

            fn file(&self, name: &str, contents: &[u8]) -> PathBuf {
                let path = self.0.join(name);
                fs::write(&path, contents).unwrap();
                path
            }
        }

        impl Drop for TestDirectory {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        fn png_bytes(width: u32, height: u32) -> Vec<u8> {
            let image = ImageBuffer::from_pixel(width, height, Rgba([20u8, 40, 60, 80]));
            let mut bytes = Cursor::new(Vec::new());
            DynamicImage::ImageRgba8(image)
                .write_to(&mut bytes, ImageFormat::Png)
                .unwrap();
            bytes.into_inner()
        }

        fn representation<'a>(offer: &'a ClipboardOffer, mime: &str) -> Option<&'a [u8]> {
            offer
                .representations
                .iter()
                .find(|item| item.mime == mime)
                .map(|item| item.bytes.as_slice())
        }

        #[test]
        fn single_image_offers_pixels_and_original_file_without_text_fallback() {
            let directory = TestDirectory::new();
            // Content detection works even without a recognized file extension.
            let file = directory.file("photo.data", &png_bytes(2, 3));
            let offer = prepare_files(std::slice::from_ref(&file)).unwrap();
            let png = representation(&offer, "image/png").unwrap();
            let image = image::load_from_memory_with_format(png, ImageFormat::Png)
                .unwrap()
                .into_rgba8();
            assert_eq!(image.dimensions(), (2, 3));
            assert_eq!(image.get_pixel(0, 0), &Rgba([20, 40, 60, 80]));
            let uri = Url::from_file_path(fs::canonicalize(&file).unwrap()).unwrap();
            assert_eq!(
                representation(&offer, "text/uri-list").unwrap(),
                format!("{uri}\r\n").as_bytes()
            );
            assert_eq!(
                representation(&offer, "x-special/gnome-copied-files").unwrap(),
                format!("copy\n{uri}").as_bytes()
            );
            assert!(representation(&offer, "text/plain").is_none());
        }

        #[test]
        fn file_uris_escape_unicode_reserved_characters_and_newlines() {
            let uris = file_uris(&[PathBuf::from("/tmp/pic ü #100%?\n.png")]).unwrap();
            assert_eq!(uris, ["file:///tmp/pic%20%C3%BC%20%23100%25%3F%0A.png"]);
            assert!(file_uris(&[PathBuf::from("relative.png")]).is_err());
        }

        #[test]
        fn batch_contains_every_original_and_no_arbitrary_image() {
            let directory = TestDirectory::new();
            let first = directory.file("first.png", &png_bytes(1, 1));
            let second = directory.file("second.png", &png_bytes(1, 2));
            let offer = prepare_files(&[first.clone(), second.clone()]).unwrap();
            let uris = String::from_utf8(representation(&offer, "text/uri-list").unwrap().to_vec())
                .unwrap();
            assert_eq!(uris.lines().count(), 2);
            assert!(uris.contains("first.png"));
            assert!(uris.contains("second.png"));
            assert!(representation(&offer, "image/png").is_none());
        }

        #[test]
        fn arbitrary_file_is_a_file_copy_without_executing_or_decoding_it() {
            let directory = TestDirectory::new();
            let file = directory.file("document.pdf", b"%PDF-1.7\n");
            let offer = prepare_files(&[file]).unwrap();
            assert_eq!(offer.representations.len(), 2);
            assert!(representation(&offer, "image/png").is_none());
            assert!(representation(&offer, "text/uri-list").is_some());
        }

        #[test]
        fn malformed_image_leaves_the_previous_selection_untouched() {
            let directory = TestDirectory::new();
            let file = directory.file("broken.png", b"\x89PNG\r\n\x1a\ntruncated");
            let mut selection = "previous selection";
            let result = prepare_and_publish(&[file], |_| {
                selection = "new selection";
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(selection, "previous selection");
        }

        #[test]
        fn oversized_encoded_image_leaves_the_previous_selection_untouched() {
            let directory = TestDirectory::new();
            let file = directory.file("oversized.png", &png_bytes(1, 1));
            File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_len(MAX_ENCODED_IMAGE_BYTES + 1)
                .unwrap();
            let mut selection = "previous selection";
            let result = prepare_and_publish(&[file], |_| {
                selection = "new selection";
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(selection, "previous selection");
        }

        #[test]
        fn oversized_image_headers_are_rejected_before_pixels_are_decoded() {
            // Keep an otherwise-valid tiny PNG, changing the dimensions and its
            // IHDR checksum. Neither input contains enough pixel data to allocate
            // its claimed dimensions; a limit error must occur before decoding.
            for (width, height) in [(MAX_IMAGE_DIMENSION + 1, 1u32), (8000, 8000)] {
                let mut encoded = png_bytes(1, 1);
                encoded[16..20].copy_from_slice(&width.to_be_bytes());
                encoded[20..24].copy_from_slice(&height.to_be_bytes());
                let mut crc = !0u32;
                for byte in &encoded[12..29] {
                    crc ^= u32::from(*byte);
                    for _ in 0..8 {
                        crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
                    }
                }
                encoded[29..33].copy_from_slice(&(!crc).to_be_bytes());
                let directory = TestDirectory::new();
                let file = directory.file("oversized.png", &encoded);
                let mut selection = "previous selection";
                let error = prepare_and_publish(&[file], |_| {
                    selection = "new selection";
                    Ok(())
                })
                .err()
                .expect("oversized PNG must fail before publication");
                assert!(format!("{error:#}").to_lowercase().contains("limit"));
                assert_eq!(selection, "previous selection");
            }
        }

        #[test]
        fn jpeg_exif_orientation_is_applied_before_publishing_png() {
            let rgb = image::RgbImage::from_pixel(2, 3, image::Rgb([40, 80, 120]));
            let mut jpeg = Cursor::new(Vec::new());
            DynamicImage::ImageRgb8(rgb)
                .write_to(&mut jpeg, ImageFormat::Jpeg)
                .unwrap();
            let jpeg = jpeg.into_inner();
            // APP1 with a little-endian TIFF Orientation=6 (rotate 90 degrees).
            let exif = [
                b'E', b'x', b'i', b'f', 0, 0, b'I', b'I', 42, 0, 8, 0, 0, 0, 1, 0, 0x12, 0x01, 3,
                0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0,
            ];
            let mut oriented = jpeg[..2].to_vec();
            oriented.extend_from_slice(&[0xff, 0xe1]);
            oriented.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
            oriented.extend_from_slice(&exif);
            oriented.extend_from_slice(&jpeg[2..]);
            let png = normalize_image(&oriented, ImageFormat::Jpeg).unwrap();
            let image = image::load_from_memory_with_format(&png, ImageFormat::Png).unwrap();
            assert_eq!((image.width(), image.height()), (3, 2));
        }

        #[test]
        fn webp_content_is_decoded_without_trusting_the_filename() {
            let image = ImageBuffer::from_pixel(2, 1, Rgba([30u8, 60, 90, 120]));
            let mut bytes = Cursor::new(Vec::new());
            DynamicImage::ImageRgba8(image)
                .write_to(&mut bytes, ImageFormat::WebP)
                .unwrap();
            let directory = TestDirectory::new();
            let file = directory.file("incorrect-extension.jpg", &bytes.into_inner());
            let offer = prepare_files(&[file]).unwrap();
            let image = image::load_from_memory_with_format(
                representation(&offer, "image/png").unwrap(),
                ImageFormat::Png,
            )
            .unwrap()
            .into_rgba8();
            assert_eq!(image.dimensions(), (2, 1));
            assert_eq!(image.get_pixel(0, 0), &Rgba([30, 60, 90, 120]));
        }

        #[test]
        fn rejects_symlinks_directories_empty_and_incomplete_batches() {
            let directory = TestDirectory::new();
            let file = directory.file("complete.bin", b"complete");
            let link = directory.0.join("symlink.bin");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(prepare_files(&[]).is_err());
            assert!(prepare_files(&[link]).is_err());
            assert!(prepare_files(std::slice::from_ref(&directory.0)).is_err());
            assert!(prepare_files(&[file, directory.0.join("missing.bin")]).is_err());
        }

        #[test]
        fn encoded_output_limit_is_enforced_without_partial_write() {
            let mut bytes = BoundedBytes::new(4);
            bytes.write_all(b"abc").unwrap();
            assert!(bytes.write_all(b"de").is_err());
            assert_eq!(bytes.bytes, b"abc");
        }
    }
}
