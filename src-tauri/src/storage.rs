use std::collections::HashMap;
use std::fs;
use std::sync::Mutex;
use tauri::Emitter;

#[derive(serde::Serialize, Clone, Debug)]
pub struct ProgressPayload {
    pub current: usize,
    pub total: usize,
    pub file_name: String,
}

#[derive(serde::Serialize, Clone, Debug)]
pub struct MediaFile {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub file_type: String,
    pub date: String,
    pub timestamp: u64,
    pub thumbnail_url: String,
}

#[derive(serde::Deserialize, Debug)]
pub struct ImportFile {
    pub source_path: String,
    pub file_type: String,
    pub is_favorite: bool,
}

#[derive(serde::Deserialize, Debug)]
pub struct DayImportConfig {
    pub date: String,
    pub suffix: String,
    pub files: Vec<ImportFile>,
}

#[derive(serde::Serialize, Clone, Debug)]
pub struct FolderPickResult {
    pub path: String,
    pub label: String,
}

#[derive(serde::Serialize, Clone, Debug)]
pub struct ImportResult {
    pub used_hardlinks: bool,
}

// ---------------------------------------------------------------------------
// Desktop Storage Implementation (Windows / macOS / Linux)
// ---------------------------------------------------------------------------
#[cfg(not(target_os = "android"))]
mod platform {
    use super::*;
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use rayon::prelude::*;

    pub fn select_folder(_app: &tauri::AppHandle, title: Option<String>) -> Option<FolderPickResult> {
        let mut dialog = rfd::FileDialog::new();
        if let Some(t) = title {
            dialog = dialog.set_title(&t);
        }
        dialog.pick_folder().map(|path| {
            let p = path.to_string_lossy().to_string();
            FolderPickResult { path: p.clone(), label: p }
        })
    }

    fn scan_directory(dir: &Path, files: &mut Vec<PathBuf>) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                        let name_lower = name.to_lowercase();
                        if name_lower == "thmbnl" || name_lower == "sony" || name_lower == "favoris" {
                            continue;
                        }
                    }
                    scan_directory(&path, files);
                } else {
                    files.push(path);
                }
            }
        }
    }

    pub fn scan_source(app: &tauri::AppHandle, source_path: String) -> Result<HashMap<String, Vec<MediaFile>>, String> {
        let src_dir = Path::new(&source_path);
        if !src_dir.exists() || !src_dir.is_dir() {
            return Err("Le dossier source n'existe pas ou n'est pas valide.".to_string());
        }

        let mut file_paths = Vec::new();
        scan_directory(src_dir, &mut file_paths);

        let total_files = file_paths.len();
        let progress_counter = AtomicUsize::new(0);
        let last_emit = Mutex::new(std::time::Instant::now());

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(crate::RAYON_THREADS)
            .build()
            .map_err(|e| format!("Erreur initialisation thread pool: {:?}", e))?;

        let media_files: Vec<MediaFile> = pool.install(|| {
            file_paths
                .into_par_iter()
                .filter_map(|path| {
                    let app = app.clone();
                    let name = path.file_name()?.to_str()?.to_string();

                    if name.starts_with('.') || name == "Thumbs.db" || name == "desktop.ini" {
                        return None;
                    }

                    let path_str = path.to_string_lossy().replace('\\', "/");
                    let path_lower = path_str.to_lowercase();
                    if path_lower.contains("/thmbnl/") || path_lower.contains("/sony/") {
                        return None;
                    }

                    let metadata = fs::metadata(&path).ok()?;
                    let size = metadata.len();
                    let file_type = crate::get_file_type(&path).to_string();

                    if file_type == "autres" {
                        return None;
                    }

                    let fallback_ts_ms = metadata
                        .created()
                        .or_else(|_| metadata.modified())
                        .ok()
                        .and_then(|st| st.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);

                    let opened = if file_type != "video" {
                        fs::File::open(&path).ok()
                    } else {
                        None
                    };
                    let (date, timestamp) = crate::get_capture_info_from_file(opened, &file_type, fallback_ts_ms);
                    let thumbnail_url = crate::build_asset_url(&path_str);

                    let current = progress_counter.fetch_add(1, Ordering::Relaxed) + 1;
                    if current == total_files || current % 10 == 0 {
                        if let Ok(mut last) = last_emit.try_lock() {
                            if last.elapsed() >= std::time::Duration::from_millis(50) || current == total_files {
                                *last = std::time::Instant::now();
                                let _ = app.emit("scan-progress", ProgressPayload {
                                    current,
                                    total: total_files,
                                    file_name: name.clone(),
                                });
                            }
                        }
                    }

                    Some(MediaFile {
                        path: path.to_string_lossy().to_string(),
                        name,
                        size,
                        file_type,
                        date,
                        timestamp,
                        thumbnail_url,
                    })
                })
                .collect()
        });

        let mut grouped: HashMap<String, Vec<MediaFile>> = HashMap::new();
        for media_file in media_files {
            grouped.entry(media_file.date.clone()).or_default().push(media_file);
        }

        Ok(grouped)
    }

    pub fn start_import(
        app: &tauri::AppHandle,
        destination: String,
        days: Vec<DayImportConfig>,
        delete_source: bool,
    ) -> Result<ImportResult, String> {
        let dest_dir = Path::new(&destination);
        if !dest_dir.exists() {
            fs::create_dir_all(dest_dir)
                .map_err(|e| format!("Impossible de créer le dossier de destination: {:?}", e))?;
        }

        struct ImportTask {
            source_path: PathBuf,
            target_path: PathBuf,
            favoris_path: Option<PathBuf>,
            file_name: String,
        }

        let mut tasks = Vec::new();
        let mut created_dirs = HashSet::new();

        for day in &days {
            let folder_name = if day.suffix.trim().is_empty() {
                day.date.clone()
            } else {
                format!("{} - {}", day.date, day.suffix.trim())
            };

            let day_dir = dest_dir.join(folder_name);
            let jpg_dir = day_dir.join("jpg");
            let raw_dir = day_dir.join("raw");
            let video_dir = day_dir.join("video");
            let favoris_dir = day_dir.join("favoris");

            for file in &day.files {
                let src_path = PathBuf::from(&file.source_path);
                if !src_path.exists() {
                    continue;
                }

                let file_name = match src_path.file_name() {
                    Some(name) => name.to_string_lossy().into_owned(),
                    None => continue,
                };

                let type_dir = match file.file_type.as_str() {
                    "jpg" => &jpg_dir,
                    "raw" => &raw_dir,
                    "video" => &video_dir,
                    _ => continue,
                };

                if created_dirs.insert(type_dir.clone()) && !type_dir.exists() {
                    fs::create_dir_all(type_dir)
                        .map_err(|e| format!("Erreur lors de la création du dossier {:?}: {:?}", type_dir, e))?;
                }

                let favoris_path = if file.is_favorite {
                    if created_dirs.insert(favoris_dir.clone()) && !favoris_dir.exists() {
                        fs::create_dir_all(&favoris_dir)
                            .map_err(|e| format!("Erreur lors de la création du dossier favoris {:?}: {:?}", favoris_dir, e))?;
                    }
                    Some(favoris_dir.join(&file_name))
                } else {
                    None
                };

                tasks.push(ImportTask {
                    source_path: src_path,
                    target_path: type_dir.join(&file_name),
                    favoris_path,
                    file_name,
                });
            }
        }

        let total_files = tasks.len();
        if total_files == 0 {
            return Ok(ImportResult { used_hardlinks: true });
        }

        let progress_counter = AtomicUsize::new(0);
        let last_emit = Mutex::new(std::time::Instant::now());

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(crate::RAYON_THREADS)
            .build()
            .map_err(|e| format!("Erreur initialisation thread pool: {:?}", e))?;

        let used_hardlinks = std::sync::atomic::AtomicBool::new(true);

        let copy_result: Result<(), String> = pool.install(|| {
            tasks.into_par_iter().try_for_each(|task| {
                fs::copy(&task.source_path, &task.target_path)
                    .map_err(|e| format!("Erreur lors de la copie de {:?} vers {:?}: {:?}", task.source_path, task.target_path, e))?;

                if let Some(ref fav_path) = task.favoris_path {
                    if fs::hard_link(&task.target_path, fav_path).is_err() {
                        used_hardlinks.store(false, Ordering::Relaxed);
                        let _ = fs::copy(&task.target_path, fav_path);
                    }
                }

                if delete_source {
                    if let Err(e) = fs::remove_file(&task.source_path) {
                        eprintln!("Impossible de supprimer le fichier source original {:?}: {:?}", task.source_path, e);
                    }
                }

                let current = progress_counter.fetch_add(1, Ordering::Relaxed) + 1;
                if current == total_files || current % 5 == 0 {
                    if let Ok(mut last) = last_emit.try_lock() {
                        if last.elapsed() >= std::time::Duration::from_millis(50) || current == total_files {
                            *last = std::time::Instant::now();
                            let _ = app.emit("import-progress", ProgressPayload {
                                current,
                                total: total_files,
                                file_name: task.file_name,
                            });
                        }
                    }
                }

                Ok(())
            })
        });

        copy_result?;

        Ok(ImportResult {
            used_hardlinks: used_hardlinks.load(Ordering::Relaxed),
        })
    }

    pub fn cache_key_for_request(request_path: &str) -> String {
        crate::normalize_asset_path(request_path)
    }

    pub fn open_asset_file(_app: &tauri::AppHandle, request_path: &str) -> Result<(fs::File, String), String> {
        let final_path = crate::normalize_asset_path(request_path);
        let file = fs::File::open(&final_path)
            .map_err(|e| format!("Failed to open asset path {}: {:?}", final_path, e))?;
        Ok((file, final_path))
    }

    pub fn get_asset_file_size(_app: &tauri::AppHandle, request_path: &str) -> Option<(u64, String)> {
        let final_path = crate::normalize_asset_path(request_path);
        let size = fs::metadata(&final_path).ok()?.len();
        Some((size, final_path))
    }
}

// ---------------------------------------------------------------------------
// Android Storage Implementation (SAF via tauri-plugin-android-fs)
// ---------------------------------------------------------------------------
#[cfg(target_os = "android")]
mod platform {
    use super::*;
    use std::path::Path;
    use std::sync::LazyLock;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use rayon::prelude::*;
    use tauri_plugin_android_fs::{AndroidFsExt, Entry, FileAccessMode, FsUri};

    #[derive(Clone)]
    struct AndroidFileRecord {
        uri: FsUri,
        size: u64,
        name: String,
    }

    static FILE_ID_COUNTER: AtomicU64 = AtomicU64::new(1);
    static ANDROID_FILE_REGISTRY: LazyLock<Mutex<HashMap<String, AndroidFileRecord>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    fn parse_saf_source_id(raw: &str) -> Option<&str> {
        let stripped = raw.strip_prefix("saf-file://")?;
        stripped.split('/').next()
    }

    fn parse_android_asset_id(request_path: &str) -> Option<(&str, &str)> {
        let trimmed = request_path.trim_start_matches('/');
        let after_prefix = trimmed.strip_prefix("android-asset/")?;
        let mut parts = after_prefix.splitn(2, '/');
        let id = parts.next()?;
        let name = parts.next().unwrap_or("");
        if id.is_empty() {
            return None;
        }
        Some((id, name))
    }

    fn resolve_dir_uri(source: &str) -> Result<FsUri, String> {
        let trimmed = source.trim();
        if trimmed.starts_with('{') {
            FsUri::from_json_str(trimmed)
                .map_err(|e| format!("URI de dossier Android invalide: {:?}", e))
        } else {
            Ok(FsUri::from_uri(trimmed))
        }
    }

    pub async fn select_folder(app: tauri::AppHandle, _title: Option<String>) -> Option<FolderPickResult> {
        let api = app.android_fs_async();
        let selected = api.picker().pick_dir(None, false).await.ok()??;
        let _ = api.picker().persist_uri_permission(&selected).await;
        let label = api.get_name(&selected).await.unwrap_or_else(|_| "Dossier sélectionné".to_string());
        let path = selected.to_json_string().ok()?;
        Some(FolderPickResult { path, label })
    }

    struct ScannedAndroidEntry {
        uri: FsUri,
        name: String,
        size: u64,
        last_modified_ms: u64,
        rel_path_lower: String,
        file_type: &'static str,
    }

    fn scan_saf_recursive(
        api: &tauri_plugin_android_fs::api::api_sync::AndroidFs<tauri::Wry>,
        dir_uri: &FsUri,
        rel_prefix: &str,
        out: &mut Vec<ScannedAndroidEntry>,
    ) {
        let entries = match api.read_dir(dir_uri) {
            Ok(e) => e,
            Err(err) => {
                eprintln!("Impossible de lire le dossier SAF {:?}: {:?}", dir_uri.uri, err);
                return;
            }
        };

        for entry in entries {
            match entry {
                Entry::Dir { uri, name, .. } => {
                    let name_lower = name.to_lowercase();
                    if name.starts_with('.')
                        || name_lower == "thmbnl"
                        || name_lower == "sony"
                        || name_lower == "favoris"
                    {
                        continue;
                    }
                    let next_prefix = if rel_prefix.is_empty() {
                        name_lower
                    } else {
                        format!("{}/{}", rel_prefix, name_lower)
                    };
                    scan_saf_recursive(api, &uri, &next_prefix, out);
                }
                Entry::File { uri, name, len, last_modified, .. } => {
                    if name.starts_with('.') || name == "Thumbs.db" || name == "desktop.ini" {
                        continue;
                    }
                    let rel_lower = if rel_prefix.is_empty() {
                        name.to_lowercase()
                    } else {
                        format!("{}/{}", rel_prefix, name.to_lowercase())
                    };
                    if rel_lower.contains("/thmbnl/") || rel_lower.contains("/sony/") {
                        continue;
                    }
                    let file_type = crate::get_file_type(Path::new(&name));
                    if file_type == "autres" {
                        continue;
                    }
                    let last_modified_ms = last_modified
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);

                    out.push(ScannedAndroidEntry {
                        uri,
                        name,
                        size: len,
                        last_modified_ms,
                        rel_path_lower: rel_lower,
                        file_type,
                    });
                }
            }
        }
    }

    pub fn scan_source(app: &tauri::AppHandle, source_path: String) -> Result<HashMap<String, Vec<MediaFile>>, String> {
        let dir_uri = resolve_dir_uri(&source_path)?;
        let api = app.android_fs();

        // Reset registry and thumbnail cache on each fresh scan to keep mobile RAM bounded
        if let Ok(mut reg) = ANDROID_FILE_REGISTRY.lock() {
            reg.clear();
        }
        if let Ok(mut cache) = crate::THUMBNAIL_CACHE.lock() {
            cache.clear();
        }

        let mut entries = Vec::new();
        scan_saf_recursive(api, &dir_uri, "", &mut entries);

        let total_files = entries.len();
        let progress_counter = AtomicUsize::new(0);
        let last_emit = Mutex::new(std::time::Instant::now());

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(crate::RAYON_THREADS)
            .build()
            .map_err(|e| format!("Erreur initialisation thread pool: {:?}", e))?;

        let results: Vec<(String, AndroidFileRecord, MediaFile)> = pool.install(|| {
            entries
                .into_par_iter()
                .filter_map(|entry| {
                    let _ = &entry.rel_path_lower;
                    let api = app.android_fs();
                    let opened = if entry.file_type != "video" {
                        api.open_file(&entry.uri, FileAccessMode::Read).ok()
                    } else {
                        None
                    };
                    let (date, timestamp) = crate::get_capture_info_from_file(
                        opened,
                        entry.file_type,
                        entry.last_modified_ms,
                    );

                    let id = format!("f_{}", FILE_ID_COUNTER.fetch_add(1, Ordering::Relaxed));
                    let saf_path = format!("saf-file://{}/{}", id, entry.name);
                    let thumbnail_url = crate::build_asset_url(&format!("android-asset/{}/{}", id, entry.name));

                    let current = progress_counter.fetch_add(1, Ordering::Relaxed) + 1;
                    if current == total_files || current % 10 == 0 {
                        if let Ok(mut last) = last_emit.try_lock() {
                            if last.elapsed() >= std::time::Duration::from_millis(50) || current == total_files {
                                *last = std::time::Instant::now();
                                let _ = app.emit("scan-progress", ProgressPayload {
                                    current,
                                    total: total_files,
                                    file_name: entry.name.clone(),
                                });
                            }
                        }
                    }

                    let record = AndroidFileRecord {
                        uri: entry.uri,
                        size: entry.size,
                        name: entry.name.clone(),
                    };
                    let media = MediaFile {
                        path: saf_path,
                        name: entry.name,
                        size: entry.size,
                        file_type: entry.file_type.to_string(),
                        date,
                        timestamp,
                        thumbnail_url,
                    };
                    Some((id, record, media))
                })
                .collect()
        });

        let mut grouped: HashMap<String, Vec<MediaFile>> = HashMap::new();
        {
            let mut reg = ANDROID_FILE_REGISTRY
                .lock()
                .map_err(|_| "Verrou registre fichiers Android corrompu".to_string())?;
            for (id, record, media) in results {
                reg.insert(id, record);
                grouped.entry(media.date.clone()).or_default().push(media);
            }
        }

        Ok(grouped)
    }

    pub fn start_import(
        app: &tauri::AppHandle,
        destination: String,
        days: Vec<DayImportConfig>,
        delete_source: bool,
    ) -> Result<ImportResult, String> {
        let dest_root_uri = resolve_dir_uri(&destination)?;
        let api = app.android_fs();

        struct AndroidImportTask {
            id: String,
            src_uri: FsUri,
            target_dir_uri: FsUri,
            favoris_dir_uri: Option<FsUri>,
            file_name: String,
        }

        let reg_snapshot: HashMap<String, AndroidFileRecord> = ANDROID_FILE_REGISTRY
            .lock()
            .map_err(|_| "Verrou registre fichiers Android corrompu".to_string())?
            .clone();

        let mut dir_cache: HashMap<String, FsUri> = HashMap::new();
        let mut tasks = Vec::new();

        let mut get_or_create_dir = |rel_path: &str| -> Result<FsUri, String> {
            if let Some(uri) = dir_cache.get(rel_path) {
                return Ok(uri.clone());
            }
            let uri = api
                .create_dir_all(&dest_root_uri, rel_path)
                .map_err(|e| format!("Impossible de créer le dossier '{}': {:?}", rel_path, e))?;
            dir_cache.insert(rel_path.to_string(), uri.clone());
            Ok(uri)
        };

        for day in &days {
            let folder_name = if day.suffix.trim().is_empty() {
                day.date.clone()
            } else {
                format!("{} - {}", day.date, day.suffix.trim())
            };

            for file in &day.files {
                let Some(id) = parse_saf_source_id(&file.source_path) else {
                    continue;
                };
                let Some(record) = reg_snapshot.get(id) else {
                    continue;
                };

                let subdir = match file.file_type.as_str() {
                    "jpg" => "jpg",
                    "raw" => "raw",
                    "video" => "video",
                    _ => continue,
                };

                let type_rel = format!("{}/{}", folder_name, subdir);
                let target_dir_uri = get_or_create_dir(&type_rel)?;

                let favoris_dir_uri = if file.is_favorite {
                    let fav_rel = format!("{}/favoris", folder_name);
                    Some(get_or_create_dir(&fav_rel)?)
                } else {
                    None
                };

                tasks.push(AndroidImportTask {
                    id: id.to_string(),
                    src_uri: record.uri.clone(),
                    target_dir_uri,
                    favoris_dir_uri,
                    file_name: record.name.clone(),
                });
            }
        }

        let total_files = tasks.len();
        if total_files == 0 {
            return Ok(ImportResult { used_hardlinks: false });
        }

        let progress_counter = AtomicUsize::new(0);
        let last_emit = Mutex::new(std::time::Instant::now());

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(crate::RAYON_THREADS)
            .build()
            .map_err(|e| format!("Erreur initialisation thread pool: {:?}", e))?;

        let write_to_dir = |src_uri: &FsUri, dir_uri: &FsUri, file_name: &str| -> Result<(), String> {
            let target_file_uri = match api.resolve_file_uri(dir_uri, file_name) {
                Ok(existing) => existing,
                Err(_) => api
                    .create_new_file(dir_uri, file_name, None)
                    .map_err(|e| format!("Erreur création fichier '{}': {:?}", file_name, e))?,
            };
            api.copy(src_uri, &target_file_uri)
                .map_err(|e| format!("Erreur lors de la copie de '{}': {:?}", file_name, e))
        };

        let deleted_ids: Mutex<Vec<String>> = Mutex::new(Vec::new());

        let copy_result: Result<(), String> = pool.install(|| {
            tasks.into_par_iter().try_for_each(|task| {
                write_to_dir(&task.src_uri, &task.target_dir_uri, &task.file_name)?;

                if let Some(ref fav_dir) = task.favoris_dir_uri {
                    let _ = write_to_dir(&task.src_uri, fav_dir, &task.file_name);
                }

                if delete_source {
                    if let Err(e) = api.remove_file(&task.src_uri) {
                        eprintln!("Impossible de supprimer le fichier source original '{}': {:?}", task.file_name, e);
                    } else if let Ok(mut list) = deleted_ids.lock() {
                        list.push(task.id.clone());
                    }
                }

                let current = progress_counter.fetch_add(1, Ordering::Relaxed) + 1;
                if current == total_files || current % 5 == 0 {
                    if let Ok(mut last) = last_emit.try_lock() {
                        if last.elapsed() >= std::time::Duration::from_millis(50) || current == total_files {
                            *last = std::time::Instant::now();
                            let _ = app.emit("import-progress", ProgressPayload {
                                current,
                                total: total_files,
                                file_name: task.file_name,
                            });
                        }
                    }
                }

                Ok(())
            })
        });

        copy_result?;

        if delete_source {
            if let Ok(ids) = deleted_ids.lock() {
                if let Ok(mut reg) = ANDROID_FILE_REGISTRY.lock() {
                    for id in ids.iter() {
                        reg.remove(id);
                    }
                }
            }
        }

        Ok(ImportResult { used_hardlinks: false })
    }

    pub fn cache_key_for_request(request_path: &str) -> String {
        let decoded = crate::normalize_asset_path(request_path);
        if let Some((id, name)) = parse_android_asset_id(&decoded) {
            if name.is_empty() {
                id.to_string()
            } else {
                format!("{}/{}", id, name)
            }
        } else {
            decoded
        }
    }

    pub fn open_asset_file(app: &tauri::AppHandle, request_path: &str) -> Result<(fs::File, String), String> {
        let decoded = crate::normalize_asset_path(request_path);
        let (id, name) = parse_android_asset_id(&decoded)
            .ok_or_else(|| format!("Chemin asset Android invalide: {}", decoded))?;

        let record = ANDROID_FILE_REGISTRY
            .lock()
            .map_err(|_| "Verrou registre fichiers Android corrompu".to_string())?
            .get(id)
            .cloned()
            .ok_or_else(|| format!("Asset Android introuvable: {}", id))?;

        let file = app
            .android_fs()
            .open_file(&record.uri, FileAccessMode::Read)
            .map_err(|e| format!("Impossible d'ouvrir le fichier SAF {}: {:?}", record.name, e))?;

        let cache_key = if name.is_empty() { record.name } else { format!("{}/{}", id, name) };
        Ok((file, cache_key))
    }

    pub fn get_asset_file_size(_app: &tauri::AppHandle, request_path: &str) -> Option<(u64, String)> {
        let decoded = crate::normalize_asset_path(request_path);
        let (id, name) = parse_android_asset_id(&decoded)?;
        let record = ANDROID_FILE_REGISTRY.lock().ok()?.get(id)?.clone();
        let cache_key = if name.is_empty() { record.name } else { format!("{}/{}", id, name) };
        Some((record.size, cache_key))
    }
}

pub use platform::{cache_key_for_request, get_asset_file_size, open_asset_file, scan_source, select_folder, start_import};
