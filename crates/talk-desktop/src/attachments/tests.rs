#[cfg(target_os = "linux")]
use std::cell::Cell;
#[cfg(windows)]
use std::ffi::OsStr;
#[cfg(any(target_os = "linux", windows))]
use std::fs;
#[cfg(target_os = "linux")]
use std::io::Write;
#[cfg(any(target_os = "linux", windows))]
use std::path::Path;
use std::path::PathBuf;
#[cfg(any(target_os = "linux", windows))]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(target_os = "linux")]
use std::time::{Duration, SystemTime};

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};

use super::*;

#[cfg(any(target_os = "linux", windows))]
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

#[cfg(any(target_os = "linux", windows))]
struct TempDir {
    path: PathBuf,
}

#[cfg(any(target_os = "linux", windows))]
impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "talk-attachments-{}-{id}-{label}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.path.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }
}

#[cfg(any(target_os = "linux", windows))]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn sample_unicode_path() -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from("C:\\Users\\Naïve Dir\\naïve file.txt")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/tmp/Ünïcode dir/naïve file.txt")
    }
}

#[test]
fn path_accepts_absolute_unicode_without_filesystem_io() {
    let original = sample_unicode_path();
    for name in [" notes.txt", "notes.txt "] {
        assert!(AttachmentPath::new(original.with_file_name(name)).is_err());
    }
    let path = AttachmentPath::new(&original).unwrap();
    assert_eq!(path.as_path(), original.as_path());
    assert_eq!(path.file_name(), original.file_name().unwrap());
    assert_eq!(path.to_path_buf(), original);

    let single = vec![original];
    assert_eq!(AttachmentPath::from_paths(&single).unwrap(), path);
}

#[test]
fn path_requires_exactly_one_drop_path() {
    assert_eq!(
        AttachmentPath::from_paths(&[]).unwrap_err(),
        PathError::NotSingle
    );
    let two = [PathBuf::from("a"), PathBuf::from("b")];
    assert_eq!(
        AttachmentPath::from_paths(&two).unwrap_err(),
        PathError::NotSingle
    );
    let relative = [PathBuf::from("docs/file.txt")];
    assert_eq!(
        AttachmentPath::from_paths(&relative).unwrap_err(),
        PathError::NotAbsolute
    );
}

#[cfg(not(windows))]
#[test]
fn path_rejects_adversarial_posix_spellings() {
    let cases = [
        ("", PathError::NotAbsolute),
        ("docs/file.txt", PathError::NotAbsolute),
        ("./file", PathError::NotAbsolute),
        ("../file", PathError::NotAbsolute),
        ("/tmp/./file", PathError::DotSegment),
        ("/tmp/../file", PathError::DotSegment),
        ("/tmp/.", PathError::DotSegment),
        ("/tmp/..", PathError::DotSegment),
        ("/tmp/file/", PathError::EmptySegment),
        ("/tmp//file", PathError::EmptySegment),
        ("/", PathError::NotFile),
        ("//server/share/file", PathError::Network),
        ("/tmp/a\\b", PathError::Backslash),
        ("C:\\Users\\Ada Lovelace\\file.txt", PathError::Backslash),
        ("/tmp/a\0b", PathError::Control),
        ("/tmp/a\nb", PathError::Control),
        ("/tmp/a\tb", PathError::Control),
        ("/tmp/a\u{7f}b", PathError::Control),
        ("/tmp/a\u{85}b", PathError::Control),
    ];
    for (path, expected) in cases {
        assert_eq!(
            AttachmentPath::new(path).unwrap_err(),
            expected,
            "path: {path:?}"
        );
    }

    for bidi in [
        '\u{061c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
        '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
    ] {
        let path = format!("/tmp/{bidi}file");
        assert_eq!(
            AttachmentPath::new(&path).unwrap_err(),
            PathError::Bidi,
            "bidi: U+{:04X}",
            bidi as u32
        );
    }

    let long_component = format!("/tmp/{}", "a".repeat(256));
    assert_eq!(
        AttachmentPath::new(long_component).unwrap_err(),
        PathError::ComponentTooLong
    );

    let mut segments = vec!["a".repeat(255); 15];
    segments.push("b".repeat(254));
    let boundary = format!("/{}", segments.join("/"));
    assert_eq!(boundary.len(), 4095);
    assert!(AttachmentPath::new(&boundary).is_ok());

    let too_long = format!("/{}", vec!["a".repeat(255); 16].join("/"));
    assert_eq!(
        AttachmentPath::new(&too_long).unwrap_err(),
        PathError::TooLong
    );

    use std::os::unix::ffi::OsStringExt;
    let mut raw = b"/tmp/".to_vec();
    raw.push(0xff);
    let invalid = PathBuf::from(std::ffi::OsString::from_vec(raw));
    assert_eq!(
        AttachmentPath::new(invalid).unwrap_err(),
        PathError::NotUnicode
    );
}

#[cfg(windows)]
#[test]
fn path_policy_on_windows_accepts_drive_paths_and_rejects_ambiguous_ones() {
    let unicode = AttachmentPath::new("C:\\Users\\Ada Lovelace\\naïve file.txt").unwrap();
    assert_eq!(unicode.file_name(), OsStr::new("naïve file.txt"));
    assert!(AttachmentPath::new("C:/Users/Ada/file.txt").is_ok());

    let cases = [
        ("", PathError::NotAbsolute),
        ("docs\\file.txt", PathError::NotAbsolute),
        ("C:relative.txt", PathError::NotAbsolute),
        ("\\\\server\\share\\file", PathError::Network),
        ("//server/share/file", PathError::Network),
        ("\\\\?\\C:\\file", PathError::Network),
        ("\\\\.\\file", PathError::Network),
        ("C:\\", PathError::NotFile),
        ("C:\\dir\\", PathError::EmptySegment),
        ("C:\\dir\\\\file", PathError::EmptySegment),
        ("C:\\dir\\..\\file", PathError::DotSegment),
        ("C:\\dir\\.\\file", PathError::DotSegment),
        ("C:\\dir\\file:stream", PathError::Ambiguous),
        ("C:\\dir\\NuL.txt", PathError::Ambiguous),
        ("C:\\CONIN$\\data", PathError::Ambiguous),
        ("C:\\com³.txt", PathError::Ambiguous),
        ("C:\\prn .txt", PathError::Ambiguous),
        ("C:\\dir\\a<b", PathError::Ambiguous),
        ("C:\\dir\\file.", PathError::Ambiguous),
        ("C:\\dir\\file ", PathError::Ambiguous),
        ("C:\\dir\\bad\u{0}name", PathError::Control),
        ("C:\\dir\\\u{202e}txt", PathError::Bidi),
    ];
    for (path, expected) in cases {
        assert_eq!(
            AttachmentPath::new(path).unwrap_err(),
            expected,
            "path: {path:?}"
        );
    }
}

#[test]
fn path_rejects_control_and_bidi_on_every_platform() {
    assert_eq!(
        AttachmentPath::new("/tmp/a\u{1b}b").unwrap_err(),
        PathError::Control
    );
    assert_eq!(
        AttachmentPath::new("/tmp/a\u{2066}b").unwrap_err(),
        PathError::Bidi
    );
}

#[test]
fn confirmation_binds_account_room_and_title() {
    let target = ConfirmationTarget::new("acct-1", "room-1", "Équipe naïve").unwrap();
    let path = AttachmentPath::new(sample_unicode_path()).unwrap();
    let confirmation = FileConfirmation::new(target.clone(), path.clone());

    assert_eq!(confirmation.account_id(), "acct-1");
    assert_eq!(confirmation.room_token(), "room-1");
    assert_eq!(confirmation.room_title(), "Équipe naïve");
    assert_eq!(confirmation.target(), &target);
    assert_eq!(confirmation.path(), &path);
    assert!(confirmation.is_current_for(&target));

    let other_account = ConfirmationTarget::new("acct-2", "room-1", "Équipe naïve").unwrap();
    let other_room = ConfirmationTarget::new("acct-1", "room-2", "Équipe naïve").unwrap();
    let other_title = ConfirmationTarget::new("acct-1", "room-1", "Teàm").unwrap();
    assert!(!confirmation.is_current_for(&other_account));
    assert!(!confirmation.is_current_for(&other_room));
    assert!(!confirmation.is_current_for(&other_title));
}

#[test]
fn confirmation_target_rejects_unsafe_or_empty_fields() {
    assert_eq!(
        ConfirmationTarget::new("", "room", "Title").unwrap_err(),
        TargetError::EmptyAccount
    );
    assert_eq!(
        ConfirmationTarget::new("acct", "", "Title").unwrap_err(),
        TargetError::EmptyRoom
    );
    assert_eq!(
        ConfirmationTarget::new("acct", "room", "").unwrap_err(),
        TargetError::EmptyTitle
    );
    assert_eq!(
        ConfirmationTarget::new("acct", "room", "Title\nspoof").unwrap_err(),
        TargetError::Control
    );
    assert_eq!(
        ConfirmationTarget::new("acct", "room", "\u{202e}Title").unwrap_err(),
        TargetError::Bidi
    );
    let long = "a".repeat(1025);
    assert_eq!(
        ConfirmationTarget::new("acct", "room", long).unwrap_err(),
        TargetError::TooLong
    );
    assert!(ConfirmationTarget::new("acct", "room", "a".repeat(1024)).is_ok());
}

#[cfg(any(target_os = "linux", windows))]
fn read_confirmed(path: &Path) -> Result<Vec<u8>, ReadError> {
    let path = AttachmentPath::new(path).unwrap();
    read_attachment(&path, || false)
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn read_returns_exact_bytes_and_handles_unicode_and_empty_files() {
    let temp = TempDir::new("read");
    let content = b"a\0b\xff\n\x00tail";
    let path = temp.file("binary.bin", content);
    assert_eq!(read_confirmed(&path).unwrap(), content);

    let unicode_path = temp.file("naïve Ünïcode.txt", b"unicode");
    assert_eq!(read_confirmed(&unicode_path).unwrap(), b"unicode");

    let empty = temp.file("empty.bin", b"");
    assert_eq!(read_confirmed(&empty).unwrap(), Vec::<u8>::new());
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn read_enforces_16_mib_limit() {
    let temp = TempDir::new("limit");
    let exact = temp.path.join("exact.bin");
    let file = fs::File::create(&exact).unwrap();
    file.set_len(MAX_ATTACHMENT_BYTES).unwrap();
    drop(file);
    let bytes = read_confirmed(&exact).unwrap();
    assert_eq!(bytes.len() as u64, MAX_ATTACHMENT_BYTES);
    assert_eq!(bytes.first(), Some(&0));
    assert_eq!(bytes.last(), Some(&0));

    let oversized = temp.path.join("oversized.bin");
    let file = fs::File::create(&oversized).unwrap();
    file.set_len(MAX_ATTACHMENT_BYTES + 1).unwrap();
    drop(file);
    assert!(matches!(
        read_confirmed(&oversized),
        Err(ReadError::TooLarge)
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn read_rejects_directories_symlinks_and_fifos() {
    let temp = TempDir::new("kinds");
    let directory = temp.path.join("dir");
    fs::create_dir(&directory).unwrap();
    assert!(matches!(
        read_confirmed(&directory),
        Err(ReadError::NotRegular)
    ));

    let real = temp.file("real.txt", b"payload");
    let link = temp.path.join("link.txt");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let link_attachment = AttachmentPath::new(&link).unwrap();
    assert!(matches!(
        read_attachment(&link_attachment, || false),
        Err(ReadError::Io(_))
    ));

    let real_dir = temp.path.join("real-dir");
    fs::create_dir(&real_dir).unwrap();
    fs::write(real_dir.join("inside.txt"), b"payload").unwrap();
    let dir_link = temp.path.join("dir-link");
    std::os::unix::fs::symlink(&real_dir, &dir_link).unwrap();
    let through_link = dir_link.join("inside.txt");
    let through_attachment = AttachmentPath::new(&through_link).unwrap();
    assert!(matches!(
        read_attachment(&through_attachment, || false),
        Err(ReadError::Io(_))
    ));

    let fifo = temp.path.join("pipe");
    rustix::fs::mkfifoat(
        rustix::fs::CWD,
        fifo.as_path(),
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
    )
    .unwrap();
    let fifo_attachment = AttachmentPath::new(&fifo).unwrap();
    assert!(matches!(
        read_attachment(&fifo_attachment, || false),
        Err(ReadError::NotRegular)
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn read_reports_missing_file_as_io_error() {
    let temp = TempDir::new("missing");
    let missing = temp.path.join("absent.bin");
    assert!(matches!(
        read_confirmed(&missing),
        Err(ReadError::Io(std::io::ErrorKind::NotFound))
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn read_honours_cancellation_at_entry_mid_read_and_completion() {
    let missing = AttachmentPath::new("/tmp/talk-synthetic-never-created-attachment").unwrap();
    assert!(matches!(
        read_attachment(&missing, || true),
        Err(ReadError::Cancelled)
    ));

    let temp = TempDir::new("cancel");
    let large = temp.file("large.bin", &vec![7u8; 256 * 1024]);
    let large_attachment = AttachmentPath::new(&large).unwrap();
    let calls = Cell::new(0u32);
    let result = read_attachment(&large_attachment, || {
        let call = calls.get() + 1;
        calls.set(call);
        call >= 3
    });
    assert!(matches!(result, Err(ReadError::Cancelled)));
    assert!(calls.get() >= 3);

    let small = temp.file("small.bin", b"abc");
    let small_attachment = AttachmentPath::new(&small).unwrap();
    let calls = Cell::new(0u32);
    let result = read_attachment(&small_attachment, || {
        let call = calls.get() + 1;
        calls.set(call);
        call >= 3
    });
    assert!(matches!(result, Err(ReadError::Cancelled)));
    assert_eq!(calls.get(), 3);
}

#[cfg(target_os = "linux")]
#[test]
fn read_detects_short_read_extra_data_and_metadata_change() {
    let temp = TempDir::new("mutation");

    let short = temp.file("short.bin", b"abcdef");
    let short_attachment = AttachmentPath::new(&short).unwrap();
    let calls = Cell::new(0u32);
    let result = read_attachment(&short_attachment, || {
        let call = calls.get() + 1;
        calls.set(call);
        if call == 2 {
            let file = fs::OpenOptions::new().write(true).open(&short).unwrap();
            file.set_len(3).unwrap();
        }
        false
    });
    assert!(matches!(result, Err(ReadError::ShortRead)));

    let extra = temp.file("extra.bin", b"abcd");
    let extra_attachment = AttachmentPath::new(&extra).unwrap();
    let calls = Cell::new(0u32);
    let result = read_attachment(&extra_attachment, || {
        let call = calls.get() + 1;
        calls.set(call);
        if call == 2 {
            let mut file = fs::OpenOptions::new().append(true).open(&extra).unwrap();
            file.write_all(b"zz").unwrap();
        }
        false
    });
    assert!(matches!(result, Err(ReadError::ExtraRead)));

    let changed = temp.file("changed.bin", b"abcd");
    let changed_attachment = AttachmentPath::new(&changed).unwrap();
    let calls = Cell::new(0u32);
    let result = read_attachment(&changed_attachment, || {
        let call = calls.get() + 1;
        calls.set(call);
        if call == 2 {
            let before = fs::metadata(&changed).unwrap().modified().unwrap();
            let target = before
                .checked_add(Duration::from_secs(60))
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let file = fs::OpenOptions::new().write(true).open(&changed).unwrap();
            file.set_modified(target).unwrap();
        }
        false
    });
    assert!(matches!(result, Err(ReadError::Changed)));
}

fn encode_png(width: u32, height: u32, pixels: &[u8], color: ExtendedColorType) -> Vec<u8> {
    let mut bytes = Vec::new();
    PngEncoder::new(&mut bytes)
        .write_image(pixels, width, height, color)
        .unwrap();
    bytes
}

fn encode_jpeg_with_color(
    width: u32,
    height: u32,
    pixels: &[u8],
    color: ExtendedColorType,
) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut bytes, 95);
    encoder.encode(pixels, width, height, color).unwrap();
    bytes
}

fn encode_jpeg(width: u32, height: u32, pixels: &[u8]) -> Vec<u8> {
    encode_jpeg_with_color(width, height, pixels, ExtendedColorType::Rgb8)
}

#[test]
fn photo_previews_respect_camera_orientation() {
    // Little-endian TIFF with just the orientation tag, 90° clockwise.
    let exif = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
    let pixels = [0, 40, 100, 140, 180, 240];
    let mut jpeg = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, 98);
    encoder.set_exif_metadata(exif.to_vec()).unwrap();
    encoder
        .encode(&pixels, 3, 2, ExtendedColorType::L8)
        .unwrap();
    let mut png = Vec::new();
    let mut encoder = PngEncoder::new(&mut png);
    encoder.set_exif_metadata(exif.to_vec()).unwrap();
    encoder
        .write_image(&pixels, 3, 2, ExtendedColorType::L8)
        .unwrap();

    for encoded in [jpeg, png] {
        let photo = decode_preview(&encoded).unwrap();
        assert_eq!((photo.width(), photo.height()), (2, 3));
        assert_eq!(decode_enlarged(&encoded).unwrap(), photo);
        let (pixels, _) = photo.rgba().as_chunks::<4>();
        for (pixel, expected) in pixels.iter().zip([140, 0, 180, 40, 240, 100]) {
            assert!(pixel[0].abs_diff(expected) <= 5, "{pixel:?}");
            assert_eq!(pixel[3], 255);
        }
    }
}

#[test]
fn fractional_thumbnail_reduction_smooths_fine_stripes() {
    let mut stripes = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(96, 48);
    stripes
        .make_mut_bytes()
        .as_chunks_mut::<8>()
        .0
        .fill([0, 0, 0, 255, 255, 255, 255, 255]);
    let small = thumbnail(&stripes, 60, 60).unwrap();
    assert_eq!((small.width(), small.height()), (60, 30));
    for pixel in &small.as_slice()[3..57] {
        assert!(pixel.r.abs_diff(128) < 32, "{pixel:?}");
    }
    // Transparent blue must not leave a purple fringe on an opaque red icon.
    stripes
        .make_mut_bytes()
        .as_chunks_mut::<8>()
        .0
        .fill([255, 0, 0, 255, 0, 0, 255, 0]);
    let original = stripes.as_bytes().to_vec();
    let icon = thumbnail(&stripes, 60, 60).unwrap();
    assert_eq!(stripes.as_bytes(), original);
    let png = encode_png(96, 48, &original, ExtendedColorType::Rgba8);
    let decoded = decode_preview(&png)
        .unwrap()
        .into_thumbnail(60, 60)
        .unwrap();
    assert_eq!(decoded.as_bytes(), icon.as_bytes());
    let edge = icon.as_slice()[10];
    assert_eq!((edge.r, edge.g, edge.b), (255, 0, 0));
    assert!(edge.a.abs_diff(128) < 32);
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

#[test]
fn decode_png_returns_owned_rgba_and_converts_color_types() {
    let pixels = [
        255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 64, 10, 20, 30, 40,
    ];
    let png = encode_png(2, 2, &pixels, ExtendedColorType::Rgba8);
    let image = decode_preview(&png).unwrap();
    assert_eq!(image.width(), 2);
    assert_eq!(image.height(), 2);
    assert_eq!(image.rgba(), pixels);
    let (width, height, rgba) = image.into_parts();
    assert_eq!((width, height), (2, 2));
    assert_eq!(rgba, pixels);

    let rgb = encode_png(1, 1, &[200, 30, 40], ExtendedColorType::Rgb8);
    assert_eq!(decode_preview(&rgb).unwrap().rgba(), [200, 30, 40, 255]);

    let gray = encode_png(1, 1, &[100], ExtendedColorType::L8);
    assert_eq!(decode_preview(&gray).unwrap().rgba(), [100, 100, 100, 255]);
}

#[test]
fn decode_jpeg_returns_rgba_with_opaque_alpha() {
    let jpeg = encode_jpeg(1, 1, &[200, 30, 40]);
    let image = decode_preview(&jpeg).unwrap();
    assert_eq!((image.width(), image.height()), (1, 1));
    let rgba = image.into_rgba();
    assert_eq!(rgba.len(), 4);
    assert_eq!(rgba[3], 255);
    assert!((i16::from(rgba[0]) - 200).abs() <= 30);
    assert!((i16::from(rgba[1]) - 30).abs() <= 30);
    assert!((i16::from(rgba[2]) - 40).abs() <= 30);

    let gray = encode_jpeg_with_color(1, 1, &[100], ExtendedColorType::L8);
    let image = decode_preview(&gray).unwrap();
    assert_eq!((image.width(), image.height()), (1, 1));
    let rgba = image.into_rgba();
    assert_eq!(rgba.len(), 4);
    assert_eq!(rgba[3], 255);
    assert_eq!(rgba[0], rgba[1]);
    assert_eq!(rgba[1], rgba[2]);
    assert!((i16::from(rgba[0]) - 100).abs() <= 10);
}

#[test]
fn decode_jpeg_accepts_valid_trailing_padding() {
    let pixels: Vec<u8> = (0..8 * 8 * 3).map(|index| (index % 251) as u8).collect();
    let jpeg = encode_jpeg(8, 8, &pixels);
    let expected = decode_preview(&jpeg).unwrap();
    for padding in [
        &b"\0\0\0\0"[..],
        &b" \r\n\t\0"[..],
        &b"harmless trailing padding"[..],
    ] {
        let mut padded = jpeg.clone();
        padded.extend_from_slice(padding);
        assert_eq!(decode_preview(&padded).unwrap(), expected);
    }
}

#[test]
fn decode_accepts_maximum_dimensions() {
    let png = encode_png(
        MAX_PREVIEW_DIMENSION,
        MAX_PREVIEW_DIMENSION,
        &vec![10u8; (MAX_PREVIEW_DIMENSION * MAX_PREVIEW_DIMENSION * 4) as usize],
        ExtendedColorType::Rgba8,
    );
    let image = decode_preview(&png).unwrap();
    assert_eq!(
        (image.width(), image.height()),
        (MAX_PREVIEW_DIMENSION, MAX_PREVIEW_DIMENSION)
    );
    assert_eq!(
        image.rgba().len(),
        (MAX_PREVIEW_DIMENSION * MAX_PREVIEW_DIMENSION * 4) as usize
    );

    let jpeg = encode_jpeg(
        MAX_PREVIEW_DIMENSION,
        1,
        &vec![128u8; MAX_PREVIEW_DIMENSION as usize * 3],
    );
    let image = decode_preview(&jpeg).unwrap();
    assert_eq!((image.width(), image.height()), (MAX_PREVIEW_DIMENSION, 1));
}

#[test]
fn decode_rejects_oversized_dimensions_before_pixel_allocation() {
    let wide = encode_png(
        MAX_PREVIEW_DIMENSION + 1,
        1,
        &vec![1u8; (MAX_PREVIEW_DIMENSION + 1) as usize * 4],
        ExtendedColorType::Rgba8,
    );
    assert_eq!(
        decode_preview(&wide).unwrap_err(),
        PreviewError::DimensionsTooLarge
    );

    let tall = encode_png(
        1,
        MAX_PREVIEW_DIMENSION + 1,
        &vec![1u8; (MAX_PREVIEW_DIMENSION + 1) as usize * 4],
        ExtendedColorType::Rgba8,
    );
    assert_eq!(
        decode_preview(&tall).unwrap_err(),
        PreviewError::DimensionsTooLarge
    );

    let wide_jpeg = encode_jpeg(
        MAX_PREVIEW_DIMENSION + 1,
        1,
        &vec![128u8; (MAX_PREVIEW_DIMENSION + 1) as usize * 3],
    );
    assert_eq!(
        decode_preview(&wide_jpeg).unwrap_err(),
        PreviewError::DimensionsTooLarge
    );

    let tall_jpeg = encode_jpeg(
        1,
        MAX_PREVIEW_DIMENSION + 1,
        &vec![128u8; (MAX_PREVIEW_DIMENSION + 1) as usize * 3],
    );
    assert_eq!(
        decode_preview(&tall_jpeg).unwrap_err(),
        PreviewError::DimensionsTooLarge
    );

    // Valid CRC IHDR claiming 100000x100000 must fail on dimensions without
    // attempting to allocate that pixel buffer.
    let mut huge = encode_png(1, 1, &[10, 20, 30, 255], ExtendedColorType::Rgba8);
    assert_eq!(&huge[12..16], b"IHDR");
    huge[16..20].copy_from_slice(&100_000u32.to_be_bytes());
    huge[20..24].copy_from_slice(&100_000u32.to_be_bytes());
    let crc = crc32(&huge[12..29]);
    huge[29..33].copy_from_slice(&crc.to_be_bytes());
    assert_eq!(
        decode_preview(&huge).unwrap_err(),
        PreviewError::DimensionsTooLarge
    );
}

#[test]
fn decode_rejects_compressed_size_limit_and_non_images() {
    let png = encode_png(1, 1, &[1, 2, 3, 4], ExtendedColorType::Rgba8);
    let mut oversized = png.clone();
    oversized.resize(MAX_PREVIEW_BYTES + 1, 0);
    assert_eq!(
        decode_preview(&oversized).unwrap_err(),
        PreviewError::CompressedTooLarge
    );
    assert_eq!(
        decode_preview(&vec![0u8; MAX_PREVIEW_BYTES + 1]).unwrap_err(),
        PreviewError::CompressedTooLarge
    );

    for non_image in [
        &b""[..],
        &b"GIF89a"[..],
        &b"RIFF\0\0\0\0WEBP"[..],
        &b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>"[..],
        &b"not an image"[..],
    ] {
        assert_eq!(
            decode_preview(non_image).unwrap_err(),
            PreviewError::UnsupportedFormat,
            "input: {non_image:?}"
        );
    }
}

#[test]
fn decode_rejects_truncated_and_malformed_png_and_jpeg() {
    let pixels = [
        255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 64, 10, 20, 30, 40,
    ];
    let png = encode_png(2, 2, &pixels, ExtendedColorType::Rgba8);
    for truncated in [
        &png[..png.len() - 3],
        &png[..png.len() - 12],
        &png[..png.len() / 2],
    ] {
        assert!(matches!(
            decode_preview(truncated),
            Err(PreviewError::Malformed)
        ));
    }
    let mut trailing = png.clone();
    trailing.push(0);
    assert_eq!(
        decode_preview(&trailing).unwrap_err(),
        PreviewError::Malformed
    );

    let mut corrupted = png.clone();
    let idat = corrupted
        .windows(4)
        .position(|window| window == b"IDAT")
        .unwrap();
    corrupted[idat + 4] ^= 0xff;
    assert_eq!(
        decode_preview(&corrupted).unwrap_err(),
        PreviewError::Malformed
    );

    let jpeg = encode_jpeg(1, 1, &[200, 30, 40]);
    assert_eq!(&jpeg[jpeg.len() - 2..], &[0xff, 0xd9]);
    assert_eq!(
        decode_preview(&jpeg[..jpeg.len() - 2]).unwrap_err(),
        PreviewError::Malformed
    );
    assert_eq!(
        decode_preview(&jpeg[..jpeg.len() / 2]).unwrap_err(),
        PreviewError::Malformed
    );

    let big_pixels: Vec<u8> = (0..32 * 32 * 3).map(|index| (index % 251) as u8).collect();
    let big = encode_jpeg(32, 32, &big_pixels);
    let mut truncated_with_eoi = big[..big.len() / 2].to_vec();
    truncated_with_eoi.extend_from_slice(&[0xff, 0xd9]);
    assert_eq!(
        decode_preview(&truncated_with_eoi).unwrap_err(),
        PreviewError::Malformed
    );
    let mut malformed_marker = big.clone();
    let marker_in_scan = malformed_marker.len() - 16;
    malformed_marker[marker_in_scan] = 0xff;
    malformed_marker[marker_in_scan + 1] = 0x12;
    assert_eq!(
        decode_preview(&malformed_marker).unwrap_err(),
        PreviewError::Malformed
    );

    assert_eq!(
        decode_preview(&[0xff, 0xd8, 0xff, 0xd9]).unwrap_err(),
        PreviewError::Malformed
    );

    let mut bad_png = png.clone();
    bad_png[16..20].copy_from_slice(&0u32.to_be_bytes());
    bad_png[20..24].copy_from_slice(&0u32.to_be_bytes());
    let crc = crc32(&bad_png[12..29]);
    bad_png[29..33].copy_from_slice(&crc.to_be_bytes());
    assert_eq!(
        decode_preview(&bad_png).unwrap_err(),
        PreviewError::Malformed
    );
}

#[test]
fn bounded_reader_enforces_sizes_and_cancellation_for_document_streams() {
    use super::read::read_bounded;
    let read = |size| read_bounded(&b"abc"[..], size, || false);
    assert_eq!(read(None).unwrap(), b"abc");
    assert_eq!(read(Some(2)), Err(ReadError::ExtraRead));
    assert_eq!(read(Some(4)), Err(ReadError::ShortRead));
    assert_eq!(
        read(Some(MAX_ATTACHMENT_BYTES + 1)),
        Err(ReadError::TooLarge)
    );
    assert_eq!(
        read_bounded(std::io::repeat(0), None, || true),
        Err(ReadError::Cancelled)
    );
    assert_eq!(
        read_bounded(std::io::repeat(0), None, || false),
        Err(ReadError::TooLarge)
    );
}

#[test]
fn document_display_name_is_one_safe_upload_name() {
    assert!(valid_document_name("report ①.jpg"));
    for name in [
        " ",
        " report.jpg",
        "report.jpg ",
        ".",
        "..",
        "../test",
        "dir\\name",
        "a\u{202e}txt",
        "a\nb",
        "a\0b",
    ] {
        assert!(!valid_document_name(name));
    }
}
