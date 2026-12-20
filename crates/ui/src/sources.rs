//! Keyless, legal, free external wallpaper source clients powered by native Windows `WinHttp`:
//!
//! 1. **Wallhaven** (`wallhaven.cc/api/v1`) — SFW 4K/8K/Ultrawide static wallpapers (keyless).
//! 2. **NASA Live Loops** (`images-api.nasa.gov`) — Public Domain HD space/Earth/ISS MP4 video loops.
//! 3. **Wikimedia Commons Loops** (`commons.wikimedia.org/w/api.php`) — CC0 / Public Domain / CC-BY
//!    looped videos & timelapses with automatic author and license attribution.
//!
//! Downloads are stored cleanly under `%LOCALAPPDATA%\frame-rust\downloads\<source>-<id>\` with a
//! valid `project.json` + `preview.jpg` so they behave identically to installed wallpapers.

use std::collections::BTreeSet;
use std::ffi::c_void;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_NO_PROXY,
    WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP, WINHTTP_QUERY_CONTENT_LENGTH,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpAddRequestHeaders,
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption, WinHttpSetTimeouts,
};
use windows::core::PCWSTR;

const USER_AGENT: &str = concat!(
    "frame-rust/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/aliumutidiz/frame-rust)"
);
const MAX_JSON_BYTES: usize = 8 * 1024 * 1024;
const MAX_WALLPAPER_DOWNLOAD_BYTES: usize = 150 * 1024 * 1024;

/// Query parameters for browsing a keyless external wallpaper provider.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalSourceQuery {
    /// Provider slug: `"wallhaven"`, `"nasa"`, or `"wikimedia"`.
    pub source: String,
    /// Optional search keyword.
    #[serde(default)]
    pub search: String,
    /// Optional sort mode (used by Wallhaven: `"toplist"`, `"views"`, `"favorites"`, `"date_added"`, `"random"`).
    #[serde(default)]
    pub sort: String,
    /// Optional minimum resolution filter (e.g. `"1920x1080"`, `"2560x1440"`, `"3840x2160"`).
    #[serde(default)]
    pub resolution: String,
    /// When `true`, hides the Anime category on Wallhaven.
    #[serde(default)]
    pub hide_anime: bool,
    /// 1-based page number.
    #[serde(default = "default_page")]
    pub page: u32,
}

fn default_page() -> u32 {
    1
}

/// One wallpaper entry returned by an external free provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalWallpaperItem {
    /// Stable provider-scoped ID (e.g. `"wh:9dp318"`, `"nasa:GSFC_20171208_Archive_e001435"`, `"wm:a1b2c3d4"`).
    pub id: String,
    /// Provider slug (`"wallhaven"`, `"nasa"`, `"wikimedia"`).
    pub source: String,
    /// Display title.
    pub title: String,
    /// Human-readable description or metadata summary.
    pub description: String,
    /// Thumbnail preview URL.
    pub preview_url: String,
    /// Direct download URL (or NASA asset manifest URL resolved on download).
    pub download_url: String,
    /// Canonical attribution/source page URL.
    pub source_url: String,
    /// Creator / agency credit.
    pub author: String,
    /// Content license label (e.g. `"Public Domain (NASA)"`, `"CC0"`, `"Wallhaven Artist"`).
    pub license: String,
    /// `"Video"` or `"Image"`.
    pub wallpaper_type: String,
    /// Resolution string (e.g. `"3840 x 2160"`), if reported.
    pub resolution: Option<String>,
    /// File size in bytes when known (`0` if unknown).
    pub file_size_bytes: u64,
    /// Display tags.
    pub tags: Vec<String>,
    /// `true` if already downloaded into the local library.
    pub installed: bool,
}

/// Live chunked download progress event pushed to `frame-ui` while fetching an external wallpaper.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalDownloadProgress {
    /// External wallpaper item ID (e.g. `"wh-21j38m"`).
    pub id: String,
    /// Stage identifier: `"connecting"`, `"downloading"`, or `"saving"`.
    pub stage: String,
    /// Completion percentage (`0..=100`).
    pub percent: u8,
    /// Bytes downloaded so far.
    pub downloaded_bytes: u64,
    /// Expected total bytes when reported by `Content-Length` (`0` if unknown).
    pub total_bytes: u64,
    /// Human-readable status text.
    pub message: String,
}

/// Page response pushed back to `frame-ui` after a background fetch.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalSourcePageResult {
    /// Provider slug (`"wallhaven"`, `"nasa"`, `"wikimedia"`).
    pub source: String,
    /// Current 1-based page.
    pub page: u32,
    /// Estimated total pages.
    pub total_pages: u32,
    /// Total matching items (if reported).
    pub total_count: u64,
    /// Items on this page.
    pub items: Vec<ExternalWallpaperItem>,
    /// Optional error message if the request failed.
    pub error: Option<String>,
}

/// Base directory storing wallpapers downloaded from free keyless external sources.
#[must_use]
pub fn external_downloads_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("frame-rust").join("downloads")
}

/// Fetches one page from the requested external free wallpaper provider.
#[must_use]
pub fn fetch_external_source_page(
    query: &ExternalSourceQuery,
    installed_ids: &BTreeSet<String>,
) -> ExternalSourcePageResult {
    let page = query.page.max(1);
    let source = query.source.trim().to_ascii_lowercase();
    let res = match source.as_str() {
        "wallhaven" => fetch_wallhaven_page(query, installed_ids),
        "nasa" => fetch_nasa_page(query, installed_ids),
        "wikimedia" => fetch_wikimedia_page(query, installed_ids),
        other => Err(format!("Unsupported external source `{other}`")),
    };

    match res {
        Ok(ok) => ok,
        Err(err) => ExternalSourcePageResult {
            source,
            page,
            total_pages: 1,
            total_count: 0,
            items: Vec::new(),
            error: Some(err),
        },
    }
}

/// Downloads an external free wallpaper into `%LOCALAPPDATA%\frame-rust\downloads\<slug>\`,
/// generating a valid `project.json` + local `preview.jpg`, and returns the installed folder path.
pub fn download_external_wallpaper(item: &ExternalWallpaperItem) -> Result<PathBuf, String> {
    download_external_wallpaper_with_progress(item, |_| {})
}

/// Same as [`download_external_wallpaper`], streaming live byte-level progress callbacks for UI animation.
pub fn download_external_wallpaper_with_progress<F>(
    item: &ExternalWallpaperItem,
    mut on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(ExternalDownloadProgress),
{
    let slug = sanitize_folder_slug(&item.id);
    if slug.is_empty() {
        return Err("Invalid external wallpaper identifier".to_string());
    }
    let dir = external_downloads_dir().join(&slug);
    fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create download folder `{}`: {e}", dir.display()))?;

    on_progress(ExternalDownloadProgress {
        id: item.id.clone(),
        stage: "connecting".to_string(),
        percent: 0,
        downloaded_bytes: 0,
        total_bytes: item.file_size_bytes,
        message: if item.source == "nasa" {
            "Resolving NASA HD video stream…".to_string()
        } else {
            "Connecting to media server…".to_string()
        },
    });

    let media_url = if item.source == "nasa" {
        resolve_nasa_mp4_url(&item.download_url)?
    } else {
        item.download_url.clone()
    };

    validate_allowed_download_url(&media_url)?;
    let ext = infer_media_extension(&media_url, &item.wallpaper_type);
    let media_filename = format!("wallpaper.{ext}");
    let media_path = dir.join(&media_filename);

    if !media_path.is_file() {
        let tmp_path = dir.join(format!("{media_filename}.tmp"));
        let item_id = item.id.clone();
        let fallback_total = item.file_size_bytes;
        let mut last_emit = Instant::now();
        let mut last_pct: u8 = 255;
        download_url_to_file_with_progress(
            &media_url,
            &tmp_path,
            MAX_WALLPAPER_DOWNLOAD_BYTES,
            |downloaded, header_total| {
                let total = if header_total > 0 {
                    header_total
                } else {
                    fallback_total
                };
                let pct = downloaded
                    .saturating_mul(100)
                    .checked_div(total)
                    .map_or(0, |p| p.min(99) as u8);
                if last_pct == 255
                    || pct >= last_pct.saturating_add(2)
                    || last_emit.elapsed().as_millis() >= 60
                {
                    last_pct = pct;
                    last_emit = Instant::now();
                    on_progress(ExternalDownloadProgress {
                        id: item_id.clone(),
                        stage: "downloading".to_string(),
                        percent: pct,
                        downloaded_bytes: downloaded,
                        total_bytes: total,
                        message: "Downloading wallpaper…".to_string(),
                    });
                }
            },
        )?;
        if media_path.exists() {
            let _ = fs::remove_file(&media_path);
        }
        fs::rename(&tmp_path, &media_path).map_err(|e| format!("Failed to save download: {e}"))?;
    }

    on_progress(ExternalDownloadProgress {
        id: item.id.clone(),
        stage: "saving".to_string(),
        percent: 100,
        downloaded_bytes: item.file_size_bytes,
        total_bytes: item.file_size_bytes,
        message: "Finalizing & launching wallpaper…".to_string(),
    });

    // Save a local preview image so the Installed grid renders offline and instantaneously.
    let preview_name = if !item.preview_url.is_empty()
        && validate_allowed_download_url(&item.preview_url).is_ok()
    {
        let p_ext = infer_image_extension(&item.preview_url);
        let p_name = format!("preview.{p_ext}");
        let p_path = dir.join(&p_name);
        if !p_path.is_file() {
            let tmp = dir.join(format!("{p_name}.tmp"));
            if download_url_to_file(&item.preview_url, &tmp, 16 * 1024 * 1024).is_ok() {
                let _ = fs::rename(&tmp, &p_path);
            } else {
                let _ = fs::remove_file(&tmp);
            }
        }
        if p_path.is_file() {
            Some(p_name)
        } else if item.wallpaper_type.eq_ignore_ascii_case("Image") {
            Some(media_filename.clone())
        } else {
            None
        }
    } else if item.wallpaper_type.eq_ignore_ascii_case("Image") {
        Some(media_filename.clone())
    } else {
        None
    };

    let mut desc_parts = Vec::new();
    if !item.description.trim().is_empty() {
        desc_parts.push(item.description.trim().to_string());
    }
    if !item.author.trim().is_empty() {
        desc_parts.push(format!("Credit: {}", item.author.trim()));
    }
    if !item.license.trim().is_empty() {
        desc_parts.push(format!("License: {}", item.license.trim()));
    }
    if !item.source_url.trim().is_empty() {
        desc_parts.push(format!("Source: {}", item.source_url.trim()));
    }

    let project_json = serde_json::json!({
        "title": item.title,
        "type": "video",
        "file": media_filename,
        "preview": preview_name,
        "description": desc_parts.join(" · "),
        "contentrating": "Everyone",
        "tags": item.tags,
        "workshopid": item.id,
    });
    let pretty = serde_json::to_string_pretty(&project_json)
        .map_err(|e| format!("Failed to encode project.json: {e}"))?;
    fs::write(dir.join("project.json"), pretty)
        .map_err(|e| format!("Failed to write project.json: {e}"))?;

    Ok(dir)
}

// ── Provider 1: Wallhaven API v1 (Keyless SFW) ───────────────────────────────

fn fetch_wallhaven_page(
    query: &ExternalSourceQuery,
    installed_ids: &BTreeSet<String>,
) -> Result<ExternalSourcePageResult, String> {
    let page = query.page.max(1);
    let categories = if query.hide_anime { "101" } else { "111" };
    let sorting = match query.sort.as_str() {
        "views" | "favorites" | "date_added" | "random" | "relevance" => query.sort.as_str(),
        _ => "toplist",
    };

    let mut path =
        format!("/api/v1/search?categories={categories}&purity=100&sorting={sorting}&page={page}");
    if sorting == "toplist" {
        path.push_str("&topRange=1M");
    }
    if !query.search.trim().is_empty() {
        path.push_str("&q=");
        path.push_str(&url_encode_component(query.search.trim()));
    }
    if !query.resolution.trim().is_empty() {
        let res = query.resolution.replace(' ', "");
        path.push_str("&atleast=");
        path.push_str(&url_encode_component(&res));
    }

    let body = http_get_bytes("wallhaven.cc", &path, MAX_JSON_BYTES)?;
    let root: Value = serde_json::from_slice(&body)
        .map_err(|e| format!("Invalid Wallhaven JSON response: {e}"))?;
    parse_wallhaven_response(&root, page, installed_ids)
}

fn parse_wallhaven_response(
    root: &Value,
    fallback_page: u32,
    installed_ids: &BTreeSet<String>,
) -> Result<ExternalSourcePageResult, String> {
    let data = root
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| "Wallhaven response missing `data` array".to_string())?;
    let meta = root.get("meta");
    let page = meta
        .and_then(|m| m.get("current_page"))
        .and_then(Value::as_u64)
        .map_or(fallback_page, |n| n as u32);
    let total_pages = meta
        .and_then(|m| m.get("last_page"))
        .and_then(Value::as_u64)
        .map_or(1, |n| (n as u32).max(1));
    let total_count = meta
        .and_then(|m| m.get("total"))
        .and_then(Value::as_u64)
        .unwrap_or(data.len() as u64);

    let mut items = Vec::with_capacity(data.len());
    for entry in data {
        let Some(raw_id) = entry.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(download_url) = entry.get("path").and_then(Value::as_str) else {
            continue;
        };
        let preview_url = entry
            .get("thumbs")
            .and_then(|t| t.get("large").or_else(|| t.get("original")))
            .and_then(Value::as_str)
            .unwrap_or(download_url)
            .to_string();
        let resolution = entry
            .get("resolution")
            .and_then(Value::as_str)
            .map(|r| r.replace('x', " x "));
        let category = entry
            .get("category")
            .and_then(Value::as_str)
            .unwrap_or("general");
        let cat_label = capitalize(category);
        let views = entry.get("views").and_then(Value::as_u64).unwrap_or(0);
        let favs = entry.get("favorites").and_then(Value::as_u64).unwrap_or(0);
        let file_size_bytes = entry.get("file_size").and_then(Value::as_u64).unwrap_or(0);
        let source_url = entry
            .get("url")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("https://wallhaven.cc/w/{raw_id}"));
        let id = format!("wh-{raw_id}");
        let res_tag = resolution.clone().unwrap_or_else(|| "HD".to_string());
        let title = format!("Wallhaven {raw_id} ({res_tag})");

        items.push(ExternalWallpaperItem {
            installed: installed_ids.contains(&id),
            id,
            source: "wallhaven".to_string(),
            title,
            description: format!(
                "{cat_label} wallpaper on Wallhaven · {views} views · {favs} favorites."
            ),
            preview_url,
            download_url: download_url.to_string(),
            source_url,
            author: "Wallhaven Community".to_string(),
            license: "Personal Use (Wallhaven)".to_string(),
            wallpaper_type: "Image".to_string(),
            resolution,
            file_size_bytes,
            tags: vec!["Wallhaven".to_string(), cat_label],
        });
    }

    Ok(ExternalSourcePageResult {
        source: "wallhaven".to_string(),
        page,
        total_pages,
        total_count,
        items,
        error: None,
    })
}

// ── Provider 2: NASA Image & Video Library (Public Domain, Keyless) ──────────

fn fetch_nasa_page(
    query: &ExternalSourceQuery,
    installed_ids: &BTreeSet<String>,
) -> Result<ExternalSourcePageResult, String> {
    let page = query.page.max(1);
    let q = if query.search.trim().is_empty() {
        "timelapse"
    } else {
        query.search.trim()
    };
    let path = format!(
        "/search?q={}&media_type=video&page={page}&page_size=24",
        url_encode_component(q)
    );
    let body = http_get_bytes("images-api.nasa.gov", &path, MAX_JSON_BYTES)?;
    let root: Value = serde_json::from_slice(&body)
        .map_err(|e| format!("Invalid NASA API JSON response: {e}"))?;
    parse_nasa_response(&root, page, installed_ids)
}

fn parse_nasa_response(
    root: &Value,
    page: u32,
    installed_ids: &BTreeSet<String>,
) -> Result<ExternalSourcePageResult, String> {
    let collection = root
        .get("collection")
        .ok_or_else(|| "NASA API response missing `collection`".to_string())?;
    let total_count = collection
        .get("metadata")
        .and_then(|m| m.get("total_hits"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_pages = ((total_count.min(2400)).div_ceil(24) as u32).max(1);
    let entries = collection
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut items = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(meta) = entry
            .get("data")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        else {
            continue;
        };
        let Some(nasa_id) = meta.get("nasa_id").and_then(Value::as_str) else {
            continue;
        };
        let title = meta
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(nasa_id)
            .trim()
            .to_string();
        let raw_desc = meta
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let description = truncate_chars(&strip_html_basic(raw_desc), 260);
        let center = meta.get("center").and_then(Value::as_str).unwrap_or("NASA");
        let preview_url = entry
            .get("links")
            .and_then(Value::as_array)
            .and_then(|links| {
                links
                    .iter()
                    .find(|l| l.get("rel").and_then(Value::as_str) == Some("preview"))
                    .or_else(|| links.first())
            })
            .and_then(|l| l.get("href"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace("http://", "https://")
            .replace(' ', "%20");
        let manifest_url = format!(
            "https://images-api.nasa.gov/asset/{}",
            url_encode_component(nasa_id)
        );
        let mut tags: Vec<String> = meta
            .get("keywords")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .take(4)
                    .collect()
            })
            .unwrap_or_default();
        if !tags.iter().any(|t| t.eq_ignore_ascii_case("Space")) {
            tags.insert(0, "Space".to_string());
        }
        let id = format!("nasa-{}", sanitize_folder_slug(nasa_id));

        items.push(ExternalWallpaperItem {
            installed: installed_ids.contains(&id),
            id,
            source: "nasa".to_string(),
            title,
            description,
            preview_url,
            download_url: manifest_url,
            source_url: format!("https://images.nasa.gov/details/{nasa_id}"),
            author: format!("NASA ({center})"),
            license: "Public Domain (NASA)".to_string(),
            wallpaper_type: "Video".to_string(),
            resolution: Some("HD MP4".to_string()),
            file_size_bytes: 0,
            tags,
        });
    }

    Ok(ExternalSourcePageResult {
        source: "nasa".to_string(),
        page,
        total_pages,
        total_count,
        items,
        error: None,
    })
}

fn resolve_nasa_mp4_url(manifest_url: &str) -> Result<String, String> {
    validate_allowed_download_url(manifest_url)?;
    let (host, path) = split_https_url(manifest_url)?;
    let body = http_get_bytes(&host, &path, MAX_JSON_BYTES)?;
    let root: Value = serde_json::from_slice(&body)
        .map_err(|e| format!("Failed to parse NASA asset manifest: {e}"))?;
    let hrefs: Vec<String> = root
        .get("collection")
        .and_then(|c| c.get("items"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|it| it.get("href").and_then(Value::as_str))
                .map(|s| s.replace("http://", "https://").replace(' ', "%20"))
                .filter(|s| s.to_ascii_lowercase().ends_with(".mp4"))
                .collect()
        })
        .unwrap_or_default();
    if hrefs.is_empty() {
        return Err("No MP4 video stream found in this NASA asset".to_string());
    }
    // Prefer balanced HD `~medium.mp4`, then `~large.mp4`, then `~orig.mp4`, then any `.mp4`.
    for preferred in ["~medium.mp4", "~large.mp4", "~orig.mp4", "~small.mp4"] {
        if let Some(hit) = hrefs
            .iter()
            .find(|u| u.to_ascii_lowercase().ends_with(preferred))
        {
            return Ok(hit.clone());
        }
    }
    Ok(hrefs[0].clone())
}

// ── Provider 3: Wikimedia Commons Looped Videos (CC0 / Public Domain / CC-BY) ─

const WIKIMEDIA_DEFAULT_CATEGORIES: &[&str] = &[
    "Category:Time-lapse_videos",
    "Category:Looped_videos",
    "Category:Videos_of_clouds",
    "Category:Videos_of_water",
    "Category:Videos_of_nature",
    "Category:Videos_of_night_skies",
];

fn fetch_wikimedia_page(
    query: &ExternalSourceQuery,
    installed_ids: &BTreeSet<String>,
) -> Result<ExternalSourcePageResult, String> {
    let page = query.page.max(1);
    let trimmed = query.search.trim();
    let (path, cat_total_pages) = if trimmed.is_empty() {
        let idx = ((page - 1) as usize).min(WIKIMEDIA_DEFAULT_CATEGORIES.len() - 1);
        let cat = WIKIMEDIA_DEFAULT_CATEGORIES[idx];
        (
            format!(
                "/w/api.php?action=query&generator=categorymembers&gcmtitle={}&gcmtype=file&gcmlimit=16&prop=imageinfo&iiprop=url|size|mime|extmetadata&iiextmetadatafilter=LicenseShortName|Artist|ImageDescription&iiurlwidth=360&format=json",
                url_encode_component(cat)
            ),
            Some(WIKIMEDIA_DEFAULT_CATEGORIES.len() as u32),
        )
    } else {
        let offset = (page - 1) * 16;
        let full_q = format!("filetype:video {trimmed}");
        (
            format!(
                "/w/api.php?action=query&generator=search&gsrnamespace=6&gsrsearch={}&gsrlimit=16&gsroffset={offset}&prop=imageinfo&iiprop=url|size|mime|extmetadata&iiextmetadatafilter=LicenseShortName|Artist|ImageDescription&iiurlwidth=360&format=json",
                url_encode_component(&full_q)
            ),
            None,
        )
    };

    let body = http_get_bytes("commons.wikimedia.org", &path, MAX_JSON_BYTES)?;
    let root: Value = serde_json::from_slice(&body)
        .map_err(|e| format!("Invalid Wikimedia Commons JSON response: {e}"))?;
    let mut parsed = parse_wikimedia_response(&root, page, installed_ids)?;
    if let Some(tp) = cat_total_pages {
        parsed.total_pages = tp;
    }
    Ok(parsed)
}

fn parse_wikimedia_response(
    root: &Value,
    page: u32,
    installed_ids: &BTreeSet<String>,
) -> Result<ExternalSourcePageResult, String> {
    if let Some(err_info) = root
        .get("error")
        .and_then(|e| e.get("info"))
        .and_then(Value::as_str)
    {
        return Err(format!("Wikimedia Commons: {err_info}"));
    }
    let pages_obj = root
        .get("query")
        .and_then(|q| q.get("pages"))
        .and_then(Value::as_object);
    let Some(pages) = pages_obj else {
        return Ok(ExternalSourcePageResult {
            source: "wikimedia".to_string(),
            page,
            total_pages: page,
            total_count: 0,
            items: Vec::new(),
            error: None,
        });
    };

    let mut items = Vec::new();
    for entry in pages.values() {
        let Some(raw_title) = entry.get("title").and_then(Value::as_str) else {
            continue;
        };
        let Some(ii) = entry
            .get("imageinfo")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        else {
            continue;
        };
        let mime = ii.get("mime").and_then(Value::as_str).unwrap_or("");
        if !matches!(mime, "video/webm" | "video/mp4" | "video/ogg") {
            continue;
        }
        let Some(download_url) = ii.get("url").and_then(Value::as_str) else {
            continue;
        };
        let extmeta = ii.get("extmetadata");
        let license = extmeta
            .and_then(|m| m.get("LicenseShortName"))
            .and_then(|v| v.get("value"))
            .and_then(Value::as_str)
            .map(strip_html_basic)
            .unwrap_or_default();
        if !is_open_wikimedia_license(&license) {
            continue;
        }
        let author = extmeta
            .and_then(|m| m.get("Artist"))
            .and_then(|v| v.get("value"))
            .and_then(Value::as_str)
            .map(strip_html_basic)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Wikimedia Commons Contributor".to_string());
        let desc = extmeta
            .and_then(|m| m.get("ImageDescription"))
            .and_then(|v| v.get("value"))
            .and_then(Value::as_str)
            .map(|s| truncate_chars(&strip_html_basic(s), 240))
            .unwrap_or_default();
        let preview_url = ii
            .get("thumburl")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let width = ii.get("width").and_then(Value::as_u64).unwrap_or(0);
        let height = ii.get("height").and_then(Value::as_u64).unwrap_or(0);
        let file_size_bytes = ii.get("size").and_then(Value::as_u64).unwrap_or(0);
        if file_size_bytes > MAX_WALLPAPER_DOWNLOAD_BYTES as u64 {
            continue;
        }
        let resolution = if width > 0 && height > 0 {
            Some(format!("{width} x {height}"))
        } else {
            None
        };
        let clean_title = raw_title
            .strip_prefix("File:")
            .unwrap_or(raw_title)
            .rsplit_once('.')
            .map_or(raw_title, |(stem, _)| stem)
            .replace('_', " ");
        let source_url = ii
            .get("descriptionurl")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                format!(
                    "https://commons.wikimedia.org/wiki/{}",
                    url_encode_component(raw_title)
                )
            });
        let id = format!("wm-{:012x}", fnv1a_64(raw_title.as_bytes()));

        items.push(ExternalWallpaperItem {
            installed: installed_ids.contains(&id),
            id,
            source: "wikimedia".to_string(),
            title: clean_title,
            description: desc,
            preview_url,
            download_url: download_url.to_string(),
            source_url,
            author: truncate_chars(&author, 80),
            license,
            wallpaper_type: "Video".to_string(),
            resolution,
            file_size_bytes,
            tags: vec!["Wikimedia".to_string(), "Loop".to_string()],
        });
    }

    items.sort_by(|a, b| a.title.cmp(&b.title));
    let has_more = root.get("continue").is_some();
    let total_pages = if has_more { page + 1 } else { page };
    let total_count = items.len() as u64;

    Ok(ExternalSourcePageResult {
        source: "wikimedia".to_string(),
        page,
        total_pages,
        total_count,
        items,
        error: None,
    })
}

fn is_open_wikimedia_license(lic: &str) -> bool {
    let low = lic.to_ascii_lowercase();
    low.contains("cc0")
        || low.contains("public domain")
        || low.contains("pd-")
        || low.starts_with("pd")
        || low.contains("cc by")
        || low.contains("cc-by")
}

// ── Native Windows WinHttp Transport (RAII, Zero Extra Crates) ───────────────

struct WinHttpHandle(*mut c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Releases a valid WinHTTP handle owned by this RAII guard.
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn http_get_bytes(host: &str, path: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(64 * 1024);
    http_get_stream(host, path, max_bytes, |chunk, _| {
        out.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(out)
}

fn download_url_to_file(url: &str, dest: &Path, max_bytes: usize) -> Result<(), String> {
    download_url_to_file_with_progress(url, dest, max_bytes, |_, _| {})
}

fn download_url_to_file_with_progress<P>(
    url: &str,
    dest: &Path,
    max_bytes: usize,
    mut on_progress: P,
) -> Result<(), String>
where
    P: FnMut(u64, u64),
{
    validate_allowed_download_url(url)?;
    let (host, path) = split_https_url(url)?;
    let mut file = fs::File::create(dest)
        .map_err(|e| format!("Failed to create `{}`: {e}", dest.display()))?;
    let mut downloaded: u64 = 0;
    http_get_stream(&host, &path, max_bytes, |chunk, total_bytes| {
        file.write_all(chunk)
            .map_err(|e| format!("Failed writing download chunk: {e}"))?;
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        on_progress(downloaded, total_bytes);
        Ok(())
    })?;
    file.flush()
        .map_err(|e| format!("Failed flushing downloaded file: {e}"))
}

fn http_get_stream<F>(
    host: &str,
    path: &str,
    max_bytes: usize,
    mut on_chunk: F,
) -> Result<(), String>
where
    F: FnMut(&[u8], u64) -> Result<(), String>,
{
    // Try automatic proxy first; if Windows AutoProxy / VPN triggers a transport error before
    // any bytes are delivered, fall back cleanly to direct (`NO_PROXY`).
    let mut delivered_any = false;
    let first = http_get_stream_once(
        host,
        path,
        max_bytes,
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
        |chunk, total| {
            delivered_any = true;
            on_chunk(chunk, total)
        },
    );
    match first {
        Ok(()) => Ok(()),
        Err(first_err) if !delivered_any => http_get_stream_once(
            host,
            path,
            max_bytes,
            WINHTTP_ACCESS_TYPE_NO_PROXY,
            on_chunk,
        )
        .map_err(|_| first_err),
        Err(err) => Err(err),
    }
}

fn http_get_stream_once<F>(
    host: &str,
    path: &str,
    max_bytes: usize,
    access_type: WINHTTP_ACCESS_TYPE,
    mut on_chunk: F,
) -> Result<(), String>
where
    F: FnMut(&[u8], u64) -> Result<(), String>,
{
    let ua_w = encode_wide(USER_AGENT);
    let host_w = encode_wide(host);
    let safe_path = path.replace(' ', "%20");
    let path_w = encode_wide(&safe_path);
    let verb_w = encode_wide("GET");

    // SAFETY: All wide buffers outlive the WinHTTP calls; handles are closed on `Drop`.
    unsafe {
        let h_session = WinHttpOpen(
            PCWSTR::from_raw(ua_w.as_ptr()),
            access_type,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if h_session.is_null() {
            return Err("WinHttpOpen failed".to_string());
        }
        let session = WinHttpHandle(h_session);
        let _ = WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 30_000);

        let h_connect = WinHttpConnect(session.0, PCWSTR::from_raw(host_w.as_ptr()), 443, 0);
        if h_connect.is_null() {
            return Err(format!("WinHttpConnect({host}) failed"));
        }
        let connect = WinHttpHandle(h_connect);

        let h_req = WinHttpOpenRequest(
            connect.0,
            PCWSTR::from_raw(verb_w.as_ptr()),
            PCWSTR::from_raw(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if h_req.is_null() {
            return Err(format!("WinHttpOpenRequest({host}) failed"));
        }
        let req = WinHttpHandle(h_req);

        let redirect_policy = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP.to_le_bytes();
        let _ = WinHttpSetOption(
            Some(req.0),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&redirect_policy),
        );
        let accept_hdr = encode_wide("Accept: application/json, */*\r\n");
        let _ = WinHttpAddRequestHeaders(req.0, &accept_hdr[..accept_hdr.len() - 1], 0);

        WinHttpSendRequest(req.0, None, None, 0, 0, 0)
            .map_err(|e| format!("HTTP request to {host} failed: {e}"))?;
        WinHttpReceiveResponse(req.0, std::ptr::null_mut())
            .map_err(|e| format!("HTTP response from {host} failed: {e}"))?;

        let mut status: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        if WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(std::ptr::from_mut(&mut status).cast()),
            &mut status_len,
            std::ptr::null_mut(),
        )
        .is_ok()
            && !(200..300).contains(&status)
        {
            if status == 429 {
                return Err(format!(
                    "{host} rate limit reached (HTTP 429). Please wait a few seconds and retry."
                ));
            }
            return Err(format!("{host} returned HTTP {status}"));
        }

        let mut content_len: u32 = 0;
        let mut content_len_size = std::mem::size_of::<u32>() as u32;
        let total_expected_bytes: u64 = if WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(std::ptr::from_mut(&mut content_len).cast()),
            &mut content_len_size,
            std::ptr::null_mut(),
        )
        .is_ok()
        {
            u64::from(content_len)
        } else {
            0
        };

        let mut total_read = 0usize;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut avail: u32 = 0;
            WinHttpQueryDataAvailable(req.0, &mut avail)
                .map_err(|e| format!("WinHttpQueryDataAvailable failed: {e}"))?;
            if avail == 0 {
                break;
            }
            let want = (avail as usize).min(buf.len());
            let mut got: u32 = 0;
            WinHttpReadData(req.0, buf.as_mut_ptr().cast(), want as u32, &mut got)
                .map_err(|e| format!("WinHttpReadData failed: {e}"))?;
            if got == 0 {
                break;
            }
            total_read += got as usize;
            if total_read > max_bytes {
                return Err(format!(
                    "Download exceeded safety limit ({} MB)",
                    max_bytes / (1024 * 1024)
                ));
            }
            on_chunk(&buf[..got as usize], total_expected_bytes)?;
        }
        Ok(())
    }
}

/// Validates that a remote media/preview URL uses HTTPS on an allow-listed free provider host.
pub fn validate_allowed_download_url(url: &str) -> Result<(), String> {
    let (host, _) = split_https_url(url)?;
    let low = host.to_ascii_lowercase();
    let allowed = matches!(
        low.as_str(),
        "wallhaven.cc"
            | "w.wallhaven.cc"
            | "th.wallhaven.cc"
            | "images-api.nasa.gov"
            | "images-assets.nasa.gov"
            | "commons.wikimedia.org"
            | "upload.wikimedia.org"
            | "thumb.wikimedia.org"
    );
    if !allowed {
        return Err(format!("Untrusted download host `{host}` blocked"));
    }
    Ok(())
}

fn split_https_url(url: &str) -> Result<(String, String), String> {
    let rest = url
        .trim()
        .strip_prefix("https://")
        .ok_or_else(|| format!("Only HTTPS URLs are permitted (got `{url}`)"))?;
    let (host, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if host.is_empty() || host.contains('@') || host.contains(' ') {
        return Err(format!("Malformed HTTPS host in `{url}`"));
    }
    Ok((host.to_string(), path.replace(' ', "%20")))
}

fn encode_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn url_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn sanitize_folder_slug(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(64)
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

fn infer_media_extension(url: &str, wp_type: &str) -> &'static str {
    let base = url.split('?').next().unwrap_or(url).to_ascii_lowercase();
    for ext in ["mp4", "webm", "ogv", "jpg", "jpeg", "png", "webp", "gif"] {
        if base.ends_with(&format!(".{ext}")) {
            return if ext == "jpeg" { "jpg" } else { ext };
        }
    }
    if wp_type.eq_ignore_ascii_case("Video") {
        "mp4"
    } else {
        "jpg"
    }
}

fn infer_image_extension(url: &str) -> &'static str {
    let base = url.split('?').next().unwrap_or(url).to_ascii_lowercase();
    if base.ends_with(".png") {
        "png"
    } else if base.ends_with(".webp") {
        "webp"
    } else if base.ends_with(".gif") {
        "gif"
    } else {
        "jpg"
    }
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn strip_html_basic(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_allowed_https_hosts_and_blocks_untrusted_domains() {
        assert!(
            validate_allowed_download_url("https://w.wallhaven.cc/full/9d/wallhaven-9dp318.jpg")
                .is_ok()
        );
        assert!(
            validate_allowed_download_url(
                "https://images-assets.nasa.gov/video/demo/demo~medium.mp4"
            )
            .is_ok()
        );
        assert!(
            validate_allowed_download_url(
                "https://upload.wikimedia.org/wikipedia/commons/a/ab/Loop.webm"
            )
            .is_ok()
        );
        assert!(validate_allowed_download_url("http://w.wallhaven.cc/full/9d/a.jpg").is_err());
        assert!(validate_allowed_download_url("https://evil.example.com/payload.exe").is_err());
    }

    #[test]
    fn parses_wallhaven_nasa_and_wikimedia_payloads() {
        let installed = BTreeSet::new();

        let wh = serde_json::json!({
            "data": [{
                "id": "ab12cd",
                "url": "https://wallhaven.cc/w/ab12cd",
                "path": "https://w.wallhaven.cc/full/ab/wallhaven-ab12cd.png",
                "resolution": "3840x2160",
                "category": "general",
                "views": 1200,
                "favorites": 340,
                "file_size": 4_200_000,
                "thumbs": { "large": "https://th.wallhaven.cc/lg/ab/ab12cd.jpg" }
            }],
            "meta": { "current_page": 1, "last_page": 5, "total": 120 }
        });
        let wh_res = parse_wallhaven_response(&wh, 1, &installed).unwrap();
        assert_eq!(wh_res.items.len(), 1);
        assert_eq!(wh_res.items[0].id, "wh-ab12cd");
        assert_eq!(wh_res.items[0].resolution.as_deref(), Some("3840 x 2160"));
        assert_eq!(wh_res.total_pages, 5);

        let nasa = serde_json::json!({
            "collection": {
                "metadata": { "total_hits": 48 },
                "items": [{
                    "data": [{
                        "nasa_id": "GSFC_Earth_01",
                        "title": "Earth Horizon Orbit",
                        "description": "<p>HD Earth orbital loop.</p>",
                        "center": "GSFC",
                        "keywords": ["Earth", "Orbit"]
                    }],
                    "links": [{ "rel": "preview", "href": "https://images-assets.nasa.gov/video/GSFC_Earth_01/GSFC_Earth_01~thumb.jpg" }]
                }]
            }
        });
        let nasa_res = parse_nasa_response(&nasa, 1, &installed).unwrap();
        assert_eq!(nasa_res.items.len(), 1);
        assert_eq!(nasa_res.items[0].wallpaper_type, "Video");
        assert_eq!(nasa_res.items[0].license, "Public Domain (NASA)");
        assert_eq!(nasa_res.total_pages, 2);

        let wm = serde_json::json!({
            "query": {
                "pages": {
                    "10": {
                        "title": "File:Ocean_Wave_Loop.webm",
                        "imageinfo": [{
                            "url": "https://upload.wikimedia.org/wikipedia/commons/a/ab/Ocean_Wave_Loop.webm",
                            "thumburl": "https://upload.wikimedia.org/wikipedia/commons/thumb/a/ab/Ocean_Wave_Loop.webm/480px.jpg",
                            "descriptionurl": "https://commons.wikimedia.org/wiki/File:Ocean_Wave_Loop.webm",
                            "mime": "video/webm",
                            "width": 1920,
                            "height": 1080,
                            "size": 5_000_000,
                            "extmetadata": {
                                "LicenseShortName": { "value": "CC0" },
                                "Artist": { "value": "<a href='#'>Jane Doe</a>" },
                                "ImageDescription": { "value": "Seamless ocean wave" }
                            }
                        }]
                    }
                }
            }
        });
        let wm_res = parse_wikimedia_response(&wm, 1, &installed).unwrap();
        assert_eq!(wm_res.items.len(), 1);
        assert_eq!(wm_res.items[0].title, "Ocean Wave Loop");
        assert_eq!(wm_res.items[0].author, "Jane Doe");
        assert_eq!(wm_res.items[0].license, "CC0");

        let (nasa_host, nasa_path) = split_https_url(
            "https://images-assets.nasa.gov/video/Artemis I Stacking/Artemis I~medium.mp4",
        )
        .unwrap();
        assert_eq!(nasa_host, "images-assets.nasa.gov");
        assert_eq!(
            nasa_path,
            "/video/Artemis%20I%20Stacking/Artemis%20I~medium.mp4"
        );
    }
}
