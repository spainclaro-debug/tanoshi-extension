//! Thrive.moe (`https://thrive.moe`) — Rust port of the Keiyoushi Tachiyomi
//! extension (Indonesian site that re-hosts MangaDex chapters).
//!
//! The site is a Next.js app; pages carry the data in the `__NEXT_DATA__`
//! script (`props.pageProps`):
//!
//! | operation | source |
//! |---|---|
//! | popular | `GET /` → `pageProps.terpopuler` |
//! | latest | `GET /` → `pageProps.terbaru` |
//! | search | `GET /api/search?q=` → `res[]` |
//! | details + chapters | `GET /title/{id}` → `pageProps` (`chapterlist`, `rec`) |
//! | pages | `GET /read/{chapterId}` → `pageProps` (`manga_id`, `prefix`, `image[]`) |
//!
//! Images live on `cdn.thrive.moe`: MangaDex page hosts are rewritten to the
//! CDN, relative page names go under `/data/{prefix}/`, and covers are the
//! MangaDex cover path with `.512.jpg` appended.
//!
//! Responses are cached in a small bounded TTL cache (300 s, 64 entries).

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use scraper::Html;
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod cache;
use cache::TtlCache;

extension_utils::export_extension!(register, ThriveMoe, NAME);

const ID: i64 = 7393757347027318072;
const NAME: &str = "Thrive.moe";
const URL: &str = "https://thrive.moe";
const CDN: &str = "https://cdn.thrive.moe";
const ICON_URL: &str = "https://thrive.moe/favicon.ico";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";
const CACHE_ENTRIES: usize = 64;
const CACHE_TTL_SECS: u64 = 300;

#[derive(Debug, Deserialize)]
struct HomeDto {
    #[serde(default)]
    terpopuler: Vec<MangaItem>,
    #[serde(default)]
    terbaru: Vec<MangaItem>,
}

#[derive(Debug, Deserialize)]
struct SearchDto {
    #[serde(default)]
    res: Vec<MangaItem>,
}

#[derive(Debug, Deserialize)]
struct MangaItem {
    #[serde(rename = "id", alias = "manga_id", default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    cover: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct TitleDto {
    id: String,
    title: String,
    #[serde(rename = "alt_title", default)]
    alt_title: String,
    #[serde(default)]
    desc: std::collections::BTreeMap<String, String>,
    #[serde(rename = "desc_ID", default)]
    desc_id: String,
    #[serde(default)]
    image: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    demographic: Option<String>,
    #[serde(default)]
    language: String,
    #[serde(default)]
    author: Vec<String>,
    #[serde(default)]
    artist: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(rename = "chapterlist", default)]
    chapters: Vec<ChapterDto>,
}

#[derive(Debug, Deserialize)]
struct ChapterDto {
    #[serde(rename = "chapter_id")]
    chapter_id: String,
    #[serde(rename = "chapter_number", default)]
    chapter_number: Option<String>,
    #[serde(rename = "chapter_title", default)]
    chapter_title: Option<String>,
    #[serde(default)]
    scanlator: Option<String>,
    #[serde(rename = "created_at", default)]
    created_at: String,
}

#[derive(Debug, Deserialize)]
struct ReadDto {
    #[serde(rename = "manga_id", default)]
    _manga_id: String,
    #[serde(default)]
    prefix: Option<String>,
    #[serde(default)]
    image: Vec<String>,
}

pub struct ThriveMoe {
    client: RateLimitedAgent,
    cache: TtlCache,
}

impl Default for ThriveMoe {
    fn default() -> Self {
        Self {
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), Some(2.0)),
            cache: TtlCache::new(CACHE_ENTRIES, Duration::from_secs(CACHE_TTL_SECS)),
        }
    }
}

fn host_of(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    Some(rest.split(['/', '?', '#']).next().unwrap_or_default())
}

fn path_of(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    rest.find('/').map(|index| &rest[index..])
}

fn parse_millis(value: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.timestamp_millis())
        .unwrap_or(0)
}

/// MangaDex cover paths are re-served by the Thrive CDN at `.512.jpg`.
fn cover_url(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    if raw.contains("://") {
        let path = path_of(raw).unwrap_or("/");
        let path = path.split(['?', '#']).next().unwrap_or(path);
        format!("{CDN}{path}.512.jpg")
    } else {
        raw.to_string()
    }
}

fn status_name(status: &str) -> Option<String> {
    let status = status.trim().to_ascii_lowercase();
    if status.is_empty() {
        return None;
    }
    Some(
        match status.as_str() {
            "ongoing" => "Ongoing",
            "completed" => "Completed",
            "hiatus" => "Hiatus",
            "cancelled" => "Cancelled",
            _ => "Unknown",
        }
        .to_string(),
    )
}

fn push_unique(values: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if !value.is_empty() && !values.iter().any(|existing| existing == value) {
        values.push(value.to_string());
    }
}

fn listing_items(items: Vec<MangaItem>) -> Vec<MangaInfo> {
    items
        .into_iter()
        .filter(|item| !item.id.trim().is_empty() && !item.title.trim().is_empty())
        .map(|item| MangaInfo {
            source_id: ID,
            title: item.title.trim().to_string(),
            author: Vec::new(),
            genre: item.tags.unwrap_or_default(),
            status: None,
            description: None,
            path: item.id,
            cover_url: item.cover.as_deref().map(cover_url).unwrap_or_default(),
        })
        .collect()
}

impl ThriveMoe {
    /// GET a page and return its `__NEXT_DATA__.props.pageProps` as JSON.
    fn page_props(&self, url: &str) -> Result<serde_json::Value> {
        let body = self.cached_text(url)?;
        let document = Html::parse_document(&body);
        let selector = scraper::Selector::parse("script#__NEXT_DATA__").expect("static selector");
        let script = document
            .select(&selector)
            .next()
            .ok_or_else(|| anyhow!("{NAME}: no __NEXT_DATA__ on {url}"))?;
        let json: String = script.text().collect();
        let root: serde_json::Value =
            serde_json::from_str(&json).with_context(|| format!("parsing __NEXT_DATA__ of {url}"))?;
        root.get("props")
            .and_then(|props| props.get("pageProps"))
            .cloned()
            .ok_or_else(|| anyhow!("{NAME}: missing pageProps on {url}"))
    }

    /// Cached text GET (cache key = URL).
    fn cached_text(&self, url: &str) -> Result<String> {
        let started = std::time::Instant::now();
        if let Some(value) = self.cache.get(url) {
            log::info!(
                "{NAME}: cache hit {url} ({}ms)",
                started.elapsed().as_millis() as u64
            );
            return Ok(value);
        }
        log::debug!("{NAME}: GET {url}");
        let referer = format!("{URL}/");
        let body = self
            .client
            .fetch_text_with_headers(
                url,
                &[
                    ("Referer", referer.as_str()),
                    ("X-Requested-With", "XMLHttpRequest"),
                ],
            )
            .with_context(|| format!("requesting {url}"))?;
        self.cache.insert(url, body.clone());
        log::info!(
            "{NAME}: fetched {url} in {}ms",
            started.elapsed().as_millis() as u64
        );
        Ok(body)
    }

    fn title(&self, id: &str) -> Result<TitleDto> {
        let url = format!("{URL}/title/{}", urlencoding::encode(id.trim()));
        let props = self.page_props(&url)?;
        serde_json::from_value(props).with_context(|| format!("parsing title {id}"))
    }
}

impl Extension for ThriveMoe {
    fn get_source_info(&self) -> SourceInfo {
        SourceInfo {
            id: ID,
            name: NAME.to_string(),
            url: URL.to_string(),
            version: VERSION,
            icon: ICON_URL,
            languages: Lang::Single("id".to_string()),
            nsfw: false,
        }
    }

    fn get_popular_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        if page > 1 {
            return Ok(Vec::new());
        }
        let props = self.page_props(&format!("{URL}/"))?;
        let home: HomeDto = serde_json::from_value(props).context("parsing home")?;
        Ok(listing_items(home.terpopuler))
    }

    fn get_latest_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        if page > 1 {
            return Ok(Vec::new());
        }
        let props = self.page_props(&format!("{URL}/"))?;
        let home: HomeDto = serde_json::from_value(props).context("parsing home")?;
        Ok(listing_items(home.terbaru))
    }

    fn search_manga(
        &self,
        page: i64,
        query: Option<String>,
        _filters: Option<Vec<Input>>,
    ) -> Result<Vec<MangaInfo>> {
        let query = query.unwrap_or_default();
        let query = query.trim();
        if query.is_empty() || page > 1 {
            return Ok(Vec::new());
        }
        let url = format!("{URL}/api/search?q={}", urlencoding::encode(query));
        let body = self.cached_text(&url)?;
        let response: SearchDto =
            serde_json::from_str(&body).with_context(|| format!("parsing search for {query:?}"))?;
        Ok(listing_items(response.res))
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let id = path.trim().trim_matches('/').rsplit('/').next().unwrap_or(path.trim());
        let title = self.title(id)?;
        let mut author: Vec<String> = Vec::new();
        for name in &title.author {
            push_unique(&mut author, name);
        }
        for name in &title.artist {
            push_unique(&mut author, name);
        }
        let mut genre: Vec<String> = Vec::new();
        if let Some(kind) = match title.language.as_str() {
            "ja" => Some("Manga"),
            "ko" => Some("Manhwa"),
            "zh" | "zh-hk" => Some("Manhua"),
            _ => None,
        } {
            push_unique(&mut genre, kind);
        }
        if let Some(demographic) = title.demographic.as_deref() {
            let mut chars = demographic.trim().chars();
            if let Some(first) = chars.next() {
                push_unique(
                    &mut genre,
                    &format!("{}{}", first.to_uppercase(), chars.as_str()),
                );
            }
        }
        for tag in &title.tags {
            push_unique(&mut genre, tag);
        }

        let mut description = title
            .desc_id
            .trim()
            .to_string();
        if description.is_empty() {
            description = title
                .desc
                .get("en")
                .or_else(|| title.desc.get("id"))
                .cloned()
                .unwrap_or_default();
        }
        let mut parts: Vec<String> = Vec::new();
        if !description.trim().is_empty() {
            parts.push(description.trim().to_string());
        }
        if !title.alt_title.trim().is_empty() {
            parts.push(format!("Judul Alternatif: {}", title.alt_title.trim()));
        }
        if !title.id.trim().is_empty() {
            parts.push(format!("Tautan: [MangaDex](https://mangadex.org/title/{})", title.id));
        }
        let description = if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n\n"))
        };

        Ok(MangaInfo {
            source_id: ID,
            title: title.title.trim().to_string(),
            author,
            genre,
            status: status_name(&title.status),
            description,
            path: title.id,
            cover_url: cover_url(&title.image),
        })
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let id = path.trim().trim_matches('/').rsplit('/').next().unwrap_or(path.trim());
        let title = self.title(id)?;
        Ok(title
            .chapters
            .into_iter()
            .map(|chapter| {
                let number_text = chapter
                    .chapter_number
                    .as_deref()
                    .map(str::trim)
                    .filter(|number| !number.is_empty());
                let title_text = chapter
                    .chapter_title
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                let name = match (number_text, title_text) {
                    (Some(number), Some(title)) => format!("Chapter {number} - {title}"),
                    (Some(number), None) => format!("Chapter {number}"),
                    (None, Some(title)) => title.to_string(),
                    (None, None) => "Oneshot".to_string(),
                };
                ChapterInfo {
                    source_id: ID,
                    title: name,
                    path: chapter.chapter_id,
                    number: number_text
                        .and_then(|number| number.parse::<f64>().ok())
                        .unwrap_or(-1.0),
                    scanlator: chapter
                        .scanlator
                        .map(|value| value.trim().to_string())
                        .filter(|value| !value.is_empty()),
                    uploaded: parse_millis(&chapter.created_at),
                }
            })
            .collect())
    }

    fn get_pages(&self, path: String) -> Result<Vec<String>> {
        let chapter_id = path.trim().trim_matches('/').rsplit('/').next().unwrap_or(path.trim());
        if chapter_id.is_empty() {
            bail!("{NAME}: empty chapter id");
        }
        let url = format!("{URL}/read/{}", urlencoding::encode(chapter_id));
        let props = self.page_props(&url)?;
        let read: ReadDto = serde_json::from_value(props).with_context(|| format!("parsing read {chapter_id}"))?;
        if read.image.is_empty() {
            bail!("{NAME}: chapter returned no pages");
        }
        let pages: Vec<String> = read
            .image
            .into_iter()
            .map(|page| {
                if page.contains("://") {
                    match host_of(&page) {
                        Some("uploads.mangadex.org") | Some("cmdxd98sb0x3yprd.mangadex.network") => {
                            let path = path_of(&page).unwrap_or("/");
                            format!("{CDN}{path}")
                        }
                        _ => page,
                    }
                } else {
                    match read.prefix.as_deref().filter(|prefix| !prefix.is_empty()) {
                        Some(prefix) => format!("{CDN}/data/{prefix}/{page}"),
                        None => page,
                    }
                }
            })
            .collect();
        if pages.is_empty() {
            bail!("{NAME}: chapter returned no pages");
        }
        Ok(pages)
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        let referer = format!("{URL}/");
        log::debug!("{NAME}: GET image {url}");
        self.client
            .fetch_image_with_headers(&url, Some(&referer), &[])
            .with_context(|| format!("downloading {url}"))
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn cover_paths_use_cdn_512() {
        assert_eq!(
            cover_url("https://uploads.mangadex.org/covers/abc/def.jpg"),
            "https://cdn.thrive.moe/covers/abc/def.jpg.512.jpg"
        );
        assert_eq!(cover_url(""), "");
    }

    #[test]
    fn host_and_path_extraction() {
        assert_eq!(host_of("https://uploads.mangadex.org/covers/a"), Some("uploads.mangadex.org"));
        assert_eq!(path_of("https://uploads.mangadex.org/covers/a?x=1"), Some("/covers/a?x=1"));
        assert_eq!(host_of("not a url"), None);
    }

    #[test]
    fn status_mapping() {
        assert_eq!(status_name("ongoing").as_deref(), Some("Ongoing"));
        assert_eq!(status_name("COMPLETED").as_deref(), Some("Completed"));
        assert_eq!(status_name("").is_none(), true);
        assert_eq!(status_name("cancelled").as_deref(), Some("Cancelled"));
    }
}
