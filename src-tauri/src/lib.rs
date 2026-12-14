#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod storage;

use std::fs;
use std::io::BufReader;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Mutex;
use lru::LruCache;
use tauri::Manager;

#[cfg(target_os = "android")]
pub const THUMBNAIL_CACHE_CAPACITY: usize = 200;
#[cfg(not(target_os = "android"))]
pub const THUMBNAIL_CACHE_CAPACITY: usize = 1000;

#[cfg(target_os = "android")]
pub const RAYON_THREADS: usize = 2;
#[cfg(not(target_os = "android"))]
pub const RAYON_THREADS: usize = 4;

#[cfg(target_os = "android")]
const RAW_SCAN_FULL_MAX: usize = 8 * 1024 * 1024;
#[cfg(not(target_os = "android"))]
const RAW_SCAN_FULL_MAX: usize = 32 * 1024 * 1024;

#[cfg(target_os = "android")]
const RAW_SCAN_THUMB_MAX: usize = 4 * 1024 * 1024;
#[cfg(not(target_os = "android"))]
const RAW_SCAN_THUMB_MAX: usize = 16 * 1024 * 1024;

// In-memory bounded LRU cache for extracted thumbnails
pub static THUMBNAIL_CACHE: std::sync::LazyLock<Mutex<LruCache<String, (Vec<u8>, String)>>> =
    std::sync::LazyLock::new(|| Mutex::new(LruCache::new(NonZeroUsize::new(THUMBNAIL_CACHE_CAPACITY).unwrap())));

// Find the offset of the TIFF header within a JPEG file by searching for "Exif\0\0"
fn find_tiff_header_offset_from_reader<R: std::io::Read + std::io::Seek>(reader: &mut R) -> Option<u64> {
    use std::io::SeekFrom;
    reader.seek(SeekFrom::Start(0)).ok()?;
    let mut buffer = [0u8; 65536];
    let bytes_read = reader.read(&mut buffer).ok()?;
    
    // Search for "Exif\0\0" signature prefix
    let signature = [0x45, 0x78, 0x69, 0x66, 0x00, 0x00];
    let pos = buffer[..bytes_read].windows(signature.len())
        .position(|window| window == signature)?;
        
    Some((pos + 6) as u64)
}

// Inject EXIF Orientation APP1 header into raw embedded JPEG previews if missing
fn inject_exif_orientation_if_missing(buffer: Vec<u8>, orientation: u32) -> Vec<u8> {
    if orientation <= 1 || buffer.len() < 4 || buffer[0] != 0xFF || buffer[1] != 0xD8 {
        return buffer;
    }
    // Check if JPEG buffer already has an APP1 EXIF segment (0xFF, 0xE1)
    if buffer[2] == 0xFF && buffer[3] == 0xE1 {
        return buffer;
    }

    let orient_low = (orientation & 0xFF) as u8;
    let orient_high = ((orientation >> 8) & 0xFF) as u8;
    let app1: [u8; 36] = [
        0xFF, 0xE1, // APP1 marker
        0x00, 0x20, // Length (32 bytes following marker length field)
        0x45, 0x78, 0x69, 0x66, 0x00, 0x00, // "Exif\0\0"
        0x49, 0x49, // Little Endian ("II")
        0x2A, 0x00, // Fixed 42
        0x08, 0x00, 0x00, 0x00, // Offset to IFD0 (8)
        0x01, 0x00, // 1 field count
        0x12, 0x01, // Tag 0x0112 (Orientation)
        0x03, 0x00, // Type 3 (SHORT)
        0x01, 0x00, 0x00, 0x00, // Count 1
        orient_low, orient_high, 0x00, 0x00, // Value + 2 bytes padding
        0x00, 0x00, 0x00, 0x00, // Offset to next IFD (NULL)
    ];

    let mut result = Vec::with_capacity(buffer.len() + app1.len());
    result.extend_from_slice(&buffer[0..2]);
    result.extend_from_slice(&app1);
    result.extend_from_slice(&buffer[2..]);
    result
}

// Helper: Parse a valid JPEG stream from a buffer slice, returning (total_length, width, height)
fn find_valid_jpeg_at(data: &[u8], start: usize) -> Option<(usize, u32, u32)> {
    if start + 4 >= data.len() || data[start] != 0xFF || data[start + 1] != 0xD8 {
        return None;
    }
    let mut pos = start + 2;
    let mut width = 0u32;
    let mut height = 0u32;

    while pos + 4 < data.len() {
        if data[pos] != 0xFF {
            return None;
        }
        let marker = data[pos + 1];
        pos += 2;

        if marker == 0xD8 { // SOI
            continue;
        }
        if marker == 0xD9 { // EOI
            return Some((pos - start, width, height));
        }

        if marker == 0xDA { // SOS - Start of Scan
            if pos + 2 > data.len() {
                return None;
            }
            let sos_len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
            pos += sos_len;

            while pos + 1 < data.len() {
                if data[pos] == 0xFF {
                    let next = data[pos + 1];
                    if next == 0xD9 {
                        return Some((pos + 2 - start, width, height));
                    } else if next == 0x00 || (0xD0..=0xD7).contains(&next) {
                        pos += 2;
                        continue;
                    } else if next == 0xFF {
                        pos += 1;
                        continue;
                    } else {
                        pos += 2;
                        continue;
                    }
                } else {
                    pos += 1;
                }
            }
            return None;
        }

        if pos + 2 > data.len() {
            return None;
        }
        let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        if len < 2 || pos + len > data.len() {
            return None;
        }

        if (marker == 0xC0 || marker == 0xC1 || marker == 0xC2) && len >= 7 {
            let h = u16::from_be_bytes([data[pos + 3], data[pos + 4]]) as u32;
            let w = u16::from_be_bytes([data[pos + 5], data[pos + 6]]) as u32;
            width = w;
            height = h;
        }

        pos += len;
    }
    None
}

pub const URI_PATH_SET: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'<')
    .add(b'>')
    .add(b'`')
    .add(b'#')
    .add(b'?')
    .add(b'{')
    .add(b'}')
    .add(b'%');

pub fn build_asset_url(path_str: &str) -> String {
    let encoded = percent_encoding::utf8_percent_encode(path_str, URI_PATH_SET).to_string();
    #[cfg(target_os = "windows")]
    {
        format!("http://vault-asset.localhost/{}", encoded)
    }
    #[cfg(target_os = "android")]
    {
        let clean = encoded.strip_prefix('/').unwrap_or(&encoded);
        format!("http://vault-asset.localhost/{}", clean)
    }
    #[cfg(not(any(target_os = "windows", target_os = "android")))]
    {
        let clean = encoded.strip_prefix('/').unwrap_or(&encoded);
        format!("vault-asset://localhost/{}", clean)
    }
}

pub fn normalize_asset_path(raw_path: &str) -> String {
    let decoded = percent_encoding::percent_decode_str(raw_path).decode_utf8_lossy();
    let mut final_path = decoded.into_owned();

    // Windows drive letters: /C:/path or /c:/path -> C:/path
    if final_path.starts_with('/') && final_path.len() >= 3 && final_path.chars().nth(2) == Some(':') {
        final_path.remove(0);
    } else if final_path.starts_with("//") {
        // Unix absolute path if double-slashed: //home/user -> /home/user
        final_path.remove(0);
    }

    final_path
}

// Helper: Collect all valid embedded JPEG candidates from EXIF IFDs
fn collect_exif_jpeg_candidates<R: std::io::Read + std::io::Seek>(
    exifreader: Option<&exif::Exif>,
    file: &mut R,
    base_offset: u64,
) -> Vec<(u64, usize)> {
    use std::io::SeekFrom;
    let mut candidates: Vec<(u64, usize)> = Vec::new();

    if let Some(r) = exifreader {
        for ifd_idx in [
            exif::In::PRIMARY,
            exif::In(1),
            exif::In(2),
            exif::In(3),
            exif::In(4),
            exif::In(5),
        ] {
            if let (Some(off), Some(len)) = (
                r.get_field(exif::Tag::JPEGInterchangeFormat, ifd_idx)
                    .and_then(|f| f.value.get_uint(0)),
                r.get_field(exif::Tag::JPEGInterchangeFormatLength, ifd_idx)
                    .and_then(|f| f.value.get_uint(0)),
            ) {
                if len > 0 {
                    candidates.push((base_offset + off as u64, len as usize));
                }
            }
            if let (Some(off), Some(len)) = (
                r.get_field(exif::Tag::StripOffsets, ifd_idx)
                    .and_then(|f| f.value.get_uint(0)),
                r.get_field(exif::Tag::StripByteCounts, ifd_idx)
                    .and_then(|f| f.value.get_uint(0)),
            ) {
                if len > 0 {
                    candidates.push((base_offset + off as u64, len as usize));
                }
            }
        }
    }

    // Filter to candidates that start with valid JPEG SOI [0xFF, 0xD8]
    let mut valid = Vec::new();
    for (off, len) in candidates {
        if len >= 4 && file.seek(SeekFrom::Start(off)).is_ok() {
            let mut magic = [0u8; 2];
            if file.read_exact(&mut magic).is_ok() && magic == [0xFF, 0xD8] {
                valid.push((off, len));
            }
        }
    }
    valid
}

// Extract embedded JPEG preview from an already opened EXIF/TIFF container file
pub fn get_embedded_jpeg_from_file(file: &mut fs::File, high_res: bool) -> Option<Vec<u8>> {
    use std::io::{Seek, SeekFrom, Read};
    file.seek(SeekFrom::Start(0)).ok()?;

    let (base_offset, exifreader, orientation, candidates) = {
        let mut reader = BufReader::with_capacity(65536, &mut *file);

        // Detect if file is a JPEG to find TIFF header offset within APP1
        let is_jpeg = {
            let mut magic = [0u8; 2];
            if reader.read_exact(&mut magic).is_ok() {
                magic[0] == 0xFF && magic[1] == 0xD8
            } else {
                false
            }
        };
        let _ = reader.seek(SeekFrom::Start(0));

        let base_offset = if is_jpeg {
            find_tiff_header_offset_from_reader(&mut reader).unwrap_or(0)
        } else {
            0
        };
        let _ = reader.seek(SeekFrom::Start(0));

        let exifreader = exif::Reader::new().read_from_container(&mut reader).ok();
        let orientation = exifreader.as_ref().and_then(|r| {
            r.get_field(exif::Tag::Orientation, exif::In::PRIMARY)
                .and_then(|f| f.value.get_uint(0))
        }).unwrap_or(1);

        let candidates = collect_exif_jpeg_candidates(exifreader.as_ref(), &mut reader, base_offset);
        (base_offset, exifreader, orientation, candidates)
    };
    let _ = (base_offset, exifreader);

    if high_res {
        // High-resolution lightbox preview:
        // 1. Try large candidates from EXIF (>= 50 KB), sorted by size descending
        let mut large_candidates: Vec<_> = candidates.iter().filter(|c| c.1 >= 50_000).cloned().collect();
        large_candidates.sort_by(|a, b| b.1.cmp(&a.1));
        for (offset, length) in large_candidates {
            if file.seek(SeekFrom::Start(offset)).is_ok() {
                let mut buffer = vec![0u8; length];
                if file.read_exact(&mut buffer).is_ok() {
                    if buffer.len() >= 4 && buffer[0] == 0xFF && buffer[1] == 0xD8 {
                        return Some(inject_exif_orientation_if_missing(buffer, orientation));
                    }
                }
            }
        }

        // 2. Scan the first RAW_SCAN_FULL_MAX bytes of the RAW container for full-resolution embedded JPEGs
        if file.seek(SeekFrom::Start(0)).is_ok() {
            let mut scan_buf = vec![0u8; RAW_SCAN_FULL_MAX];
            let bytes_read = file.read(&mut scan_buf).unwrap_or(0);
            let slice = &scan_buf[..bytes_read];

            let mut best_large_jpeg: Option<Vec<u8>> = None;
            let mut best_any_jpeg: Option<Vec<u8>> = None;
            let mut max_pixels = 0u64;
            let mut max_len = 0usize;
            let mut any_max_pixels = 0u64;
            let mut any_max_len = 0usize;

            let mut pos = 0;
            while pos + 4 < slice.len() {
                if slice[pos] == 0xFF && slice[pos + 1] == 0xD8 && slice[pos + 2] == 0xFF {
                    if let Some((len, w, h)) = find_valid_jpeg_at(slice, pos) {
                        let pixels = (w as u64) * (h as u64);
                        if pixels > max_pixels || (pixels == max_pixels && len > max_len) {
                            if len > 50_000 || pixels >= 1000 * 700 {
                                max_pixels = pixels;
                                max_len = len;
                                best_large_jpeg = Some(slice[pos..pos + len].to_vec());
                            }
                        }
                        if pixels > any_max_pixels || (pixels == any_max_pixels && len > any_max_len) {
                            any_max_pixels = pixels;
                            any_max_len = len;
                            best_any_jpeg = Some(slice[pos..pos + len].to_vec());
                        }
                        pos += len;
                        continue;
                    }
                }
                pos += 1;
            }

            if let Some(raw_jpeg) = best_large_jpeg.or(best_any_jpeg) {
                return Some(inject_exif_orientation_if_missing(raw_jpeg, orientation));
            }
        }

        // 3. Fallback: If no high-res preview found, return any candidate from EXIF (largest first)
        let mut all_sorted = candidates;
        all_sorted.sort_by(|a, b| b.1.cmp(&a.1));
        for (offset, length) in all_sorted {
            if file.seek(SeekFrom::Start(offset)).is_ok() {
                let mut buffer = vec![0u8; length];
                if file.read_exact(&mut buffer).is_ok() {
                    if buffer.len() >= 4 && buffer[0] == 0xFF && buffer[1] == 0xD8 {
                        return Some(inject_exif_orientation_if_missing(buffer, orientation));
                    }
                }
            }
        }
    } else {
        // Thumbnail mode (high_res = false):
        // 1. If we have EXIF candidates, prefer standard thumbnail sizes (>= 10KB), or any candidate
        if !candidates.is_empty() {
            let mut sorted = candidates;
            sorted.sort_by(|a, b| a.1.cmp(&b.1));
            let best_thumb = sorted.iter().find(|c| c.1 >= 10_000).unwrap_or(&sorted[0]);
            if file.seek(SeekFrom::Start(best_thumb.0)).is_ok() {
                let mut buffer = vec![0u8; best_thumb.1];
                if file.read_exact(&mut buffer).is_ok() {
                    if buffer.len() >= 4 && buffer[0] == 0xFF && buffer[1] == 0xD8 {
                        return Some(inject_exif_orientation_if_missing(buffer, orientation));
                    }
                }
            }
        }

        // 2. Scan fallback: scan first RAW_SCAN_THUMB_MAX bytes for the first valid embedded JPEG thumbnail
        if file.seek(SeekFrom::Start(0)).is_ok() {
            let mut scan_buf = vec![0u8; RAW_SCAN_THUMB_MAX];
            let bytes_read = file.read(&mut scan_buf).unwrap_or(0);
            let slice = &scan_buf[..bytes_read];

            let mut pos = 0;
            while pos + 4 < slice.len() {
                if slice[pos] == 0xFF && slice[pos + 1] == 0xD8 && slice[pos + 2] == 0xFF {
                    if let Some((len, _w, _h)) = find_valid_jpeg_at(slice, pos) {
                        let raw_jpeg = slice[pos..pos + len].to_vec();
                        return Some(inject_exif_orientation_if_missing(raw_jpeg, orientation));
                    }
                }
                pos += 1;
            }
        }
    }

    None
}

// Extract embedded JPEG preview from EXIF/TIFF containers (RAW or JPEG files)
pub fn get_embedded_jpeg(path: &Path, high_res: bool) -> Option<Vec<u8>> {
    let mut file = fs::File::open(path).ok()?;
    get_embedded_jpeg_from_file(&mut file, high_res)
}

fn get_raw_orientation_from_file(file: &mut fs::File) -> u32 {
    use std::io::{Seek, SeekFrom};
    if file.seek(SeekFrom::Start(0)).is_ok() {
        let mut reader = BufReader::with_capacity(32768, file);
        if let Ok(exifreader) = exif::Reader::new().read_from_container(&mut reader) {
            if let Some(field) = exifreader.get_field(exif::Tag::Orientation, exif::In::PRIMARY) {
                if let Some(val) = field.value.get_uint(0) {
                    return val;
                }
            }
        }
    }
    1
}

// Find and extract the embedded JPEG preview from Canon CR3 files (ISOBMFF format)
fn get_cr3_thumbnail_from_file(file: &mut fs::File) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(0)).ok()?;

    // Read the first 4 MB of the CR3 file (where preview boxes are located)
    let mut buffer = vec![0u8; 4 * 1024 * 1024];
    let bytes_read = file.read(&mut buffer).ok()?;

    // Find the "prvw" box type signature
    let prvw_sig = [0x70, 0x72, 0x76, 0x77];
    let prvw_pos = buffer[..bytes_read].windows(prvw_sig.len())
        .position(|window| window == prvw_sig)?;

    // Find the JPEG start marker [0xFF, 0xD8, 0xFF] starting from prvw_pos
    let jpeg_start_sig = [0xFF, 0xD8, 0xFF];
    let jpeg_start = buffer[prvw_pos..bytes_read].windows(jpeg_start_sig.len())
        .position(|window| window == jpeg_start_sig)
        .map(|pos| prvw_pos + pos)?;

    // Find the JPEG end marker [0xFF, 0xD9] starting from jpeg_start
    let jpeg_end_sig = [0xFF, 0xD9];
    let jpeg_end = buffer[jpeg_start..bytes_read].windows(jpeg_end_sig.len())
        .position(|window| window == jpeg_end_sig)
        .map(|pos| jpeg_start + pos + 2)?;

    let raw_jpeg = buffer[jpeg_start..jpeg_end].to_vec();
    let orientation = get_raw_orientation_from_file(file);
    Some(inject_exif_orientation_if_missing(raw_jpeg, orientation))
}

// Find and extract the embedded JPEG preview from Fujifilm RAF files
fn get_raf_thumbnail_from_file(file: &mut fs::File) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(0)).ok()?;

    // Read the first 4 MB of the RAF file (where preview bytes are located)
    let mut buffer = vec![0u8; 4 * 1024 * 1024];
    let bytes_read = file.read(&mut buffer).ok()?;
    if bytes_read <= 16 {
        return None;
    }

    // Search for the JPEG start marker [0xFF, 0xD8, 0xFF] after the 16-byte magic header
    let jpeg_start_sig = [0xFF, 0xD8, 0xFF];
    let jpeg_start = buffer[16..bytes_read].windows(jpeg_start_sig.len())
        .position(|window| window == jpeg_start_sig)
        .map(|pos| 16 + pos)?;

    // Find the JPEG end marker [0xFF, 0xD9] starting from jpeg_start
    let jpeg_end_sig = [0xFF, 0xD9];
    let jpeg_end = buffer[jpeg_start..bytes_read].windows(jpeg_end_sig.len())
        .position(|window| window == jpeg_end_sig)
        .map(|pos| jpeg_start + pos + 2)?;

    let raw_jpeg = buffer[jpeg_start..jpeg_end].to_vec();
    let orientation = get_raw_orientation_from_file(file);
    Some(inject_exif_orientation_if_missing(raw_jpeg, orientation))
}

// Extract capture date (YYYY-MM-DD) and UNIX timestamp in milliseconds (with EXIF SubSecTime precision)
pub fn get_capture_info_from_file(file: Option<fs::File>, file_type: &str, fallback_ts_ms: u64) -> (String, u64) {
    if file_type != "video" {
        if let Some(f) = file {
            let mut reader = BufReader::with_capacity(65536, f);
            if let Ok(exifreader) = exif::Reader::new().read_from_container(&mut reader) {
                if let Some(field) = exifreader.get_field(exif::Tag::DateTimeOriginal, exif::In::PRIMARY) {
                    let val_str = field.display_value().to_string();
                    let date_part = if val_str.len() >= 10 {
                        val_str.chars().take(10).collect::<String>().replace(':', "-")
                    } else {
                        "Unknown-Date".to_string()
                    };

                    // Try parsing full datetime for base seconds
                    let mut timestamp_sec = 0u64;
                    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(&val_str, "%Y-%m-%d %H:%M:%S") {
                        timestamp_sec = naive.and_utc().timestamp() as u64;
                    } else if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(&val_str, "%Y:%m:%d %H:%M:%S") {
                        timestamp_sec = naive.and_utc().timestamp() as u64;
                    }

                    if timestamp_sec > 0 {
                        // Extract SubSecTimeOriginal for sub-second precision (millisecond resolution)
                        let subsec_ms = if let Some(sub_field) = exifreader.get_field(exif::Tag::SubSecTimeOriginal, exif::In::PRIMARY)
                            .or_else(|| exifreader.get_field(exif::Tag::SubSecTime, exif::In::PRIMARY)) {
                            let s = sub_field.display_value().to_string();
                            let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
                            if digits.len() == 1 {
                                digits.parse::<u64>().unwrap_or(0) * 100
                            } else if digits.len() == 2 {
                                digits.parse::<u64>().unwrap_or(0) * 10
                            } else if digits.len() >= 3 {
                                digits[..3].parse::<u64>().unwrap_or(0)
                            } else {
                                0
                            }
                        } else {
                            0
                        };

                        return (date_part, timestamp_sec * 1000 + subsec_ms);
                    }
                }
            }
        }
    }

    // Fallback to provided creation/modification timestamp
    if fallback_ts_ms > 0 {
        let system_time = std::time::UNIX_EPOCH + std::time::Duration::from_millis(fallback_ts_ms);
        let datetime: chrono::DateTime<chrono::Local> = system_time.into();
        let date_str = datetime.format("%Y-%m-%d").to_string();
        return (date_str, fallback_ts_ms);
    }

    ("Unknown-Date".to_string(), 0)
}

// Classify file based on its extension
pub fn get_file_type(path: &Path) -> &'static str {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        match ext.to_lowercase().as_str() {
            "jpg" | "jpeg" | "webp" => "jpg",
            "cr3" | "cr2" | "arw" | "nef" | "dng" | "raf" | "orf" | "rw2" | "pef" => "raw",
            "mp4" | "mov" | "avi" | "mkv" => "video",
            _ => "autres",
        }
    } else {
        "autres"
    }
}

#[tauri::command]
async fn scan_source(app: tauri::AppHandle, source_path: String) -> Result<std::collections::HashMap<String, Vec<storage::MediaFile>>, String> {
    tauri::async_runtime::spawn_blocking(move || storage::scan_source(&app, source_path))
        .await
        .map_err(|e| format!("Erreur tâche scan: {:?}", e))?
}

#[tauri::command]
fn get_app_version(app: tauri::AppHandle) -> String {
    app.package_info().version.to_string()
}

#[tauri::command]
fn is_mobile() -> bool {
    cfg!(any(target_os = "android", target_os = "ios"))
}

#[tauri::command]
async fn start_import(
    app: tauri::AppHandle,
    destination: String,
    days: Vec<storage::DayImportConfig>,
    delete_source: bool,
) -> Result<storage::ImportResult, String> {
    let result = tauri::async_runtime::spawn_blocking(move || {
        storage::start_import(&app, destination, days, delete_source)
    })
    .await
    .map_err(|e| format!("Erreur tâche import: {:?}", e))??;

    // Clear thumbnail cache if files were deleted/moved
    if delete_source {
        if let Ok(mut cache) = THUMBNAIL_CACHE.lock() {
            cache.clear();
        }
    }

    Ok(result)
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
fn select_folder(app: tauri::AppHandle, title: Option<String>) -> Option<storage::FolderPickResult> {
    storage::select_folder(&app, title)
}

#[cfg(target_os = "android")]
#[tauri::command]
async fn select_folder(app: tauri::AppHandle, title: Option<String>) -> Option<storage::FolderPickResult> {
    storage::select_folder(app, title).await
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init());

    #[cfg(target_os = "android")]
    let builder = builder.plugin(tauri_plugin_android_fs::init());

    builder
        .setup(|app| {
            if let Some(_window) = app.get_webview_window("main") {
                #[cfg(target_os = "windows")]
                let _ = window_vibrancy::apply_mica(&_window, None);
                
                #[cfg(target_os = "macos")]
                let _ = window_vibrancy::apply_vibrancy(
                    &_window,
                    window_vibrancy::NSVisualEffectMaterial::HudWindow,
                    None,
                    None,
                );
            }
            Ok(())
        })
        .register_uri_scheme_protocol("vault-asset", |ctx, request| {
            let uri = request.uri();
            let path_str = uri.path();
            
            let cache_key = storage::cache_key_for_request(path_str);
            let is_full = uri.query().map(|q| q.contains("full=true")).unwrap_or(false);
            
            let path = Path::new(&cache_key);
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
            
            let is_video = ext == "mp4" || ext == "mov" || ext == "avi" || ext == "mkv";
            
            let mut mime = mime_guess::from_path(&cache_key)
                .first_or_octet_stream()
                .to_string();

            // Handle range requests for video streaming / partial content
            let range_header = request.headers().get("range").and_then(|h| h.to_str().ok());
            let mut range_start = None;
            let mut range_end = None;
            if let Some(range_str) = range_header {
                if range_str.starts_with("bytes=") {
                    let parts: Vec<&str> = range_str["bytes=".len()..].split('-').collect();
                    if !parts.is_empty() {
                        if let Ok(start) = parts[0].trim().parse::<u64>() {
                            range_start = Some(start);
                        }
                    }
                    if parts.len() > 1 && !parts[1].trim().is_empty() {
                        if let Ok(end) = parts[1].trim().parse::<u64>() {
                            range_end = Some(end);
                        }
                    }
                }
            } else if is_video {
                // If it's a video file, default to starting from 0 to trigger chunked responses
                range_start = Some(0);
            }

            if let Some(start) = range_start {
                let (file_size, _) = match storage::get_asset_file_size(ctx.app_handle(), path_str) {
                    Some(info) => info,
                    None => {
                        return tauri::http::Response::builder()
                            .status(404)
                            .body(Vec::new())
                            .unwrap();
                    }
                };
                if start >= file_size {
                    return tauri::http::Response::builder()
                        .status(416) // Range Not Satisfiable
                        .header("Content-Range", format!("bytes */{}", file_size))
                        .body(Vec::new())
                        .unwrap();
                }

                let end = range_end.unwrap_or(file_size.saturating_sub(1)).min(file_size.saturating_sub(1));
                let max_chunk = 4 * 1024 * 1024; // Stream in 4MB chunks
                let chunk_size = ((end - start + 1) as usize).min(max_chunk);

                use std::io::{Seek, SeekFrom, Read};
                let (mut file, _) = match storage::open_asset_file(ctx.app_handle(), path_str) {
                    Ok(res) => res,
                    Err(_) => {
                        return tauri::http::Response::builder()
                            .status(404)
                            .body(Vec::new())
                            .unwrap();
                    }
                };

                if file.seek(SeekFrom::Start(start)).is_ok() {
                    let mut chunk = vec![0u8; chunk_size];
                    let mut bytes_read = 0;
                    if let Ok(n) = file.take(chunk_size as u64).read(&mut chunk) {
                        bytes_read = n;
                    }
                    chunk.truncate(bytes_read);

                    let actual_end = if bytes_read > 0 {
                        start + bytes_read as u64 - 1
                    } else {
                        start
                    };
                    return tauri::http::Response::builder()
                        .status(206) // Partial Content
                        .header("Content-Type", mime)
                        .header("Accept-Ranges", "bytes")
                        .header("Content-Range", format!("bytes {}-{}/{}", start, actual_end, file_size))
                        .header("Content-Length", bytes_read.to_string())
                        .header("Access-Control-Allow-Origin", "*")
                        .body(chunk)
                        .unwrap();
                }
            }

            // Check in-memory LRU thumbnail cache first for ultra-fast instant responses
            if !is_full && !is_video {
                if let Ok(mut cache) = THUMBNAIL_CACHE.lock() {
                    if let Some((cached_bytes, cached_mime)) = cache.get(&cache_key) {
                        return tauri::http::Response::builder()
                            .header("Content-Type", cached_mime.as_str())
                            .header("Cache-Control", "public, max-age=86400, immutable")
                            .header("Access-Control-Allow-Origin", "*")
                            .body(cached_bytes.clone())
                            .unwrap();
                    }
                }
            }

            let (mut file, key) = match storage::open_asset_file(ctx.app_handle(), path_str) {
                Ok(res) => res,
                Err(e) => {
                    eprintln!("Failed to open asset {}: {}", cache_key, e);
                    return tauri::http::Response::builder()
                        .status(404)
                        .body(Vec::new())
                        .unwrap();
                }
            };

            let mut file_data = None;

            // Try to extract embedded JPEG preview for RAW/JPG files to drastically reduce SD card reads.
            // If full=true is requested, we bypass thumbnail extraction for native images to load the full file.
            let is_native_image = ext == "jpg" || ext == "jpeg" || ext == "webp";
            let is_raw = ext == "arw" || ext == "nef" || ext == "cr2" || ext == "dng" || ext == "cr3" || ext == "raf" || ext == "orf" || ext == "rw2" || ext == "pef";
            let should_extract_thumbnail = if is_full && is_native_image {
                false
            } else {
                is_raw || is_native_image
            };

            if should_extract_thumbnail {
                let thumb_bytes = if ext == "cr3" {
                    get_cr3_thumbnail_from_file(&mut file).or_else(|| get_embedded_jpeg_from_file(&mut file, is_full))
                } else if ext == "raf" {
                    get_raf_thumbnail_from_file(&mut file).or_else(|| get_embedded_jpeg_from_file(&mut file, is_full))
                } else {
                    get_embedded_jpeg_from_file(&mut file, is_full)
                };

                if let Some(bytes) = thumb_bytes {
                    mime = "image/jpeg".to_string();
                    if !is_full {
                        if let Ok(mut cache) = THUMBNAIL_CACHE.lock() {
                            cache.put(key, (bytes.clone(), mime.clone()));
                        }
                    }
                    file_data = Some(bytes);
                }
            }

            let bytes = match file_data {
                Some(data) => data,
                None => {
                    if is_raw {
                        eprintln!("Aucun aperçu JPEG trouvé dans le fichier RAW : {}", cache_key);
                        return tauri::http::Response::builder()
                            .status(404)
                            .body(Vec::new())
                            .unwrap();
                    }
                    use std::io::{Read, Seek, SeekFrom};
                    let mut buf = Vec::new();
                    if file.seek(SeekFrom::Start(0)).is_err() || file.read_to_end(&mut buf).is_err() {
                        eprintln!("Failed to read asset path {}", cache_key);
                        return tauri::http::Response::builder()
                            .status(404)
                            .body(Vec::new())
                            .unwrap();
                    }
                    buf
                }
            };
            
            let mut res_builder = tauri::http::Response::builder()
                .header("Content-Type", mime)
                .header("Access-Control-Allow-Origin", "*");

            if !is_full {
                res_builder = res_builder.header("Cache-Control", "public, max-age=86400, immutable");
            }

            res_builder.body(bytes).unwrap()
        })
        .invoke_handler(tauri::generate_handler![scan_source, start_import, select_folder, get_app_version, is_mobile])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
