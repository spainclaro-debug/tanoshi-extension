//! Fropi (`https://fropi.net`) — Rust port of the Keiyoushi Tachiyomi
//! extension `eu.kanade.tachiyomi.extension.en.fropi`.
//!
//! JSON API on `https://api.fropi.net/v1` with opaque cursor pagination:
//!
//! | operation | request |
//! |---|---|
//! | popular | `GET /v1/series?limit=50&sort=popularity` |
//! | latest | `GET /v1/updates?limit=50` |
//! | search | `GET /v1/series?limit=50&q={query}` |
//! | details | `GET /v1/series/{slug}` |
//! | chapters | `GET /v1/series/{slug}/chapters?limit=50` followed via `nextCursor` |
//! | pages | `GET /v1/series/{slug}/chapters/{id}` |
//! | images | `m1.relay-core.com` — 403 without `Referer: https://fropi.net/` |
//!
//! Page N is reached by walking `nextCursor` from page 1 (the API has no
//! page numbers). A bounded 2-minute TTL cache keyed by request URL covers
//! listings, detail and chapter requests.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

extension_utils::export_extension!(register, Fropi, NAME);

const ID: i64 = 2370228991502152715;
const NAME: &str = "Fropi";
const URL: &str = "https://fropi.net";
const API_URL: &str = "https://api.fropi.net/v1";
const ICON_URL: &str = "https://fropi.net/favicon.ico";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const PAGE_SIZE: i64 = 50;
const TTL: Duration = Duration::from_secs(120);
const CACHE_MAX: usize = 64;
const MAX_PAGES: i64 = 30;
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";

#[derive(Debug, Deserialize)]
struct Paged<T> {
    items: Vec<T>,
    #[serde(default, rename = "nextCursor")]
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CoverDto {
    url: String,
}

#[derive(Debug, Deserialize)]
struct SeriesDto {
    slug: String,
    title: String,
    #[serde(default, rename = "altTitles")]
    alt_titles: Vec<String>,
    #[serde(default, rename = "type")]
    r#type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    cover: Option<CoverDto>,
    #[serde(default)]
    genres: Vec<String>,
    #[serde(default)]
    rating: Option<f64>,
    #[serde(default)]
    votes: Option<i64>,
    #[serde(default)]
    views: Option<i64>,
    #[serde(default)]
    likes: Option<i64>,
    #[serde(default)]
    year: Option<i64>,
    #[serde(default, rename = "ageRating")]
    age_rating: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    authors: Vec<String>,
    #[serde(default)]
    artists: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    publishers: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct UpdateDto {
    series: SeriesDto,
}

#[derive(Debug, Deserialize)]
struct AccessDto {
    #[serde(default)]
    locked: bool,
}

#[derive(Debug, Deserialize)]
struct ChapterDto {
    id: String,
    #[serde(default)]
    number: f64,
    #[serde(default)]
    season: Option<i64>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    translator: Option<String>,
    #[serde(default)]
    access: Option<AccessDto>,
    #[serde(default, rename = "publishedAt")]
    published_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChapterDetailDto {
    #[serde(default)]
    pages: Vec<PageDto>,
}

#[derive(Debug, Deserialize)]
struct PageDto {
    url: String,
}

fn type_label(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn status_name(status: &str) -> Option<String> {
    Some(
        match status.to_ascii_lowercase().as_str() {
            "ongoing" => "Ongoing",
            "completed" => "Completed",
            "hiatus" => "Hiatus",
            "cancelled" | "canceled" => "Cancelled",
            _ => return None,
        }
        .to_string(),
    )
}

impl SeriesDto {
    fn to_manga(&self) -> MangaInfo {
        let mut genre: Vec<String> = Vec::new();
        if let Some(kind) = self.r#type.as_deref().map(type_label).filter(|kind| !kind.is_empty()) {
            genre.push(kind);
        }
        for name in self.genres.iter().chain(self.tags.iter()) {
            let name = name.trim();
            if !name.is_empty() && !genre.iter().any(|existing| existing.eq_ignore_ascii_case(name)) {
                genre.push(name.to_string());
            }
        }
        let mut description = String::new();
        if let Some(rating) = self.rating {
            description.push_str(&format!(
                "Rating: {:.1}/5{}\n\n",
                rating,
                self.votes
                    .map(|votes| format!(" ({votes} votes)"))
                    .unwrap_or_default()
            ));
        }
        let mut info: Vec<String> = Vec::new();
        if let Some(year) = self.year {
            info.push(year.to_string());
        }
        if let Some(age) = self.age_rating.as_deref().filter(|age| *age != "all_ages") {
            info.push(type_label(age));
        }
        if let Some(likes) = self.likes {
            info.push(format!("{likes} likes"));
        }
        if let Some(views) = self.views {
            info.push(format!("{views} views"));
        }
        if !info.is_empty() {
            description.push_str(&info.join(" · "));
            description.push_str("\n\n");
        }
        if let Some(text) = self.description.as_deref().map(str::trim).filter(|text| !text.is_empty()) {
            description.push_str(text);
        }
        if !self.alt_titles.is_empty() {
            description.push_str("\n\nAlternative Titles:\n");
            for title in &self.alt_titles {
                description.push_str(&format!("- {title}\n"));
            }
        }
        if !self.publishers.is_empty() {
            description.push_str(&format!("\nPublishers: {}", self.publishers.join(", ")));
        }
        MangaInfo {
            source_id: ID,
            title: self.title.clone(),
            author: self.authors.clone(),
            genre,
            status: self.status.as_deref().and_then(status_name),
            description: (!description.trim().is_empty()).then(|| description.trim().to_string()),
            path: self.slug.clone(),
            cover_url: self.cover.as_ref().map(|cover| cover.url.clone()).unwrap_or_default(),
        }
    }
}

struct Cache {
    entries: Mutex<HashMap<String, (Instant, String)>>,
}

impl Cache {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
    fn get(&self, key: &str) -> Option<String> {
        let mut map = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match map.get(key) {
            Some((at, value)) if at.elapsed() < TTL => Some(value.clone()),
            Some(_) => {
                map.remove(key);
                None
            }
            None => None,
        }
    }
    fn put(&self, key: String, value: String) {
        let mut map = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if map.len() >= CACHE_MAX {
            map.retain(|_, (at, _)| at.elapsed() < TTL);
            while map.len() >= CACHE_MAX {
                if let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, (at, _))| *at)
                    .map(|(key, _)| key.clone())
                {
                    map.remove(&oldest);
                } else {
                    break;
                }
            }
        }
        map.insert(key, (Instant::now(), value));
    }
}

pub struct Fropi {
    client: RateLimitedAgent,
    cache: Cache,
}

impl Default for Fropi {
    fn default() -> Self {
        Self {
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), None),
            cache: Cache::new(),
        }
    }
}

impl Fropi {
    fn get_text(&self, url: &str) -> Result<String> {
        if let Some(cached) = self.cache.get(url) {
            log::debug!("{NAME}: cache hit {url}");
            return Ok(cached);
        }
        log::debug!("{NAME}: GET {url}");
        let body = self
            .client
            .fetch_text_with_headers(url, &[("Referer", URL)])
            .with_context(|| format!("requesting {url}"))?;
        self.cache.put(url.to_string(), body.clone());
        Ok(body)
    }

    fn get_json<T: for<'de> Deserialize<'de>>(&self, url: &str) -> Result<T> {
        let body = self.get_text(url)?;
        serde_json::from_str(&body).with_context(|| format!("decoding JSON from {url}"))
    }

    /// Reach `page` of a cursor-paginated endpoint (walking `nextCursor`).
    fn paged_page<T: for<'de> Deserialize<'de>>(&self, base: &str, page: i64) -> Result<Option<Paged<T>>> {
        let target = page.clamp(1, MAX_PAGES);
        let mut url = base.to_string();
        for current in 1..=target {
            let dto: Paged<T> = self.get_json(&url)?;
            if current == target {
                return Ok(Some(dto));
            }
            let Some(cursor) = dto.next_cursor else {
                return Ok(None);
            };
            url = format!("{base}&cursor={}", urlencoding::encode(&cursor));
            if !base.contains('?') {
                url = format!("{base}?cursor={}", urlencoding::encode(&cursor));
            }
        }
        Ok(None)
    }

    fn series_page(&self, query: Option<&str>, sort: &str, page: i64) -> Result<Vec<MangaInfo>> {
        let mut base = format!("{API_URL}/series?limit={PAGE_SIZE}&sort={sort}");
        if let Some(query) = query.filter(|query| !query.is_empty()) {
            base.push_str(&format!("&q={}", urlencoding::encode(query)));
        }
        let Some(dto) = self.paged_page::<SeriesDto>(&base, page)? else {
            return Ok(Vec::new());
        };
        Ok(dto.items.iter().map(SeriesDto::to_manga).collect())
    }

    fn chapters(&self, slug: &str) -> Result<Vec<ChapterInfo>> {
        let base = format!("{API_URL}/series/{}/chapters?limit={PAGE_SIZE}", urlencoding::encode(slug));
        let mut url = base.clone();
        let mut all: Vec<ChapterDto> = Vec::new();
        let mut pages = 0;
        loop {
            let dto: Paged<ChapterDto> = self.get_json(&url)?;
            all.extend(dto.items);
            pages += 1;
            match dto.next_cursor {
                Some(cursor) if pages < MAX_PAGES => {
                    url = format!("{base}&cursor={}", urlencoding::encode(&cursor));
                }
                _ => break,
            }
        }
        let mut chapters: Vec<ChapterInfo> = all
            .into_iter()
            .filter(|chapter| !chapter.access.as_ref().is_some_and(|access| access.locked))
            .map(|chapter| {
                let number = format!("{}", chapter.number).trim_end_matches(".0").to_string();
                let mut title = String::new();
                if let Some(season) = chapter.season {
                    title.push_str(&format!("Season {season} "));
                }
                title.push_str(&format!("Chapter {number}"));
                if let Some(extra) = chapter.title.as_deref().map(str::trim).filter(|extra| !extra.is_empty()) {
                    title.push_str(&format!(": {extra}"));
                }
                let uploaded = chapter
                    .published_at
                    .as_deref()
                    .and_then(|date| chrono::DateTime::parse_from_rfc3339(date).ok())
                    .map(|date| date.timestamp_millis())
                    .unwrap_or(0);
                ChapterInfo {
                    source_id: ID,
                    title,
                    path: format!("{slug}/{}", chapter.id),
                    number: chapter.number,
                    scanlator: chapter.translator,
                    uploaded,
                }
            })
            .collect();
        chapters.reverse();
        if chapters.is_empty() {
            bail!("{NAME}: no readable chapters for {slug}");
        }
        Ok(chapters)
    }
}

impl Extension for Fropi {
    fn get_source_info(&self) -> SourceInfo {
        SourceInfo {
            id: ID,
            name: NAME.to_string(),
            url: URL.to_string(),
            version: VERSION,
            icon: ICON_URL,
            languages: Lang::Single("en".to_string()),
            nsfw: false,
        }
    }

    fn get_popular_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        self.series_page(None, "popularity", page.max(1))
    }

    fn get_latest_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        let base = format!("{API_URL}/updates?limit={PAGE_SIZE}");
        let Some(dto) = self.paged_page::<UpdateDto>(&base, page.max(1))? else {
            return Ok(Vec::new());
        };
        Ok(dto.items.iter().map(|update| update.series.to_manga()).collect())
    }

    fn search_manga(
        &self,
        page: i64,
        query: Option<String>,
        _filters: Option<Vec<Input>>,
    ) -> Result<Vec<MangaInfo>> {
        let query = query.unwrap_or_default();
        let query = query.trim();
        if query.is_empty() {
            return self.get_popular_manga(page);
        }
        self.series_page(Some(query), "popularity", page.max(1))
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let slug = path.trim().trim_matches('/');
        let url = format!("{API_URL}/series/{}", urlencoding::encode(slug));
        let series: SeriesDto = self.get_json(&url)?;
        Ok(series.to_manga())
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let slug = path.trim().trim_matches('/');
        self.chapters(slug)
    }

    fn get_pages(&self, path: String) -> Result<Vec<String>> {
        let path = path.trim().trim_matches('/');
        let (slug, id) = path
            .split_once('/')
            .ok_or_else(|| anyhow::anyhow!("{NAME}: invalid chapter path {path:?}"))?;
        let url = format!(
            "{API_URL}/series/{}/chapters/{}",
            urlencoding::encode(slug),
            urlencoding::encode(id)
        );
        let detail: ChapterDetailDto = self.get_json(&url)?;
        let pages: Vec<String> = detail
            .pages
            .into_iter()
            .map(|page| page.url)
            .filter(|url| !url.is_empty())
            .collect();
        if pages.is_empty() {
            bail!("{NAME}: no pages for {path} (chapter may be locked)");
        }
        Ok(pages)
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        // Covers and pages are hotlink-protected: 403 without the site referer.
        extension_utils::fetch_direct_image(&self.client, NAME, url, URL, NAME)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn maps_status_and_type() {
        assert_eq!(status_name("ongoing").as_deref(), Some("Ongoing"));
        assert_eq!(status_name("weird"), None);
        assert_eq!(type_label("manhwa"), "Manhwa");
    }

    #[test]
    fn builds_cursor_urls() {
        let base = "https://api.fropi.net/v1/series?limit=50";
        let url = format!("{base}&cursor={}", urlencoding::encode("abc+def"));
        assert_eq!(url, "https://api.fropi.net/v1/series?limit=50&cursor=abc%2Bdef");
    }
}
