//! YuriIsland (`https://yuri-island.com`) — Rust port of the Keiyoushi
//! Tachiyomi extension `eu.kanade.tachiyomi.extension.es.yuriisland`.
//!
//! One local-catalogue JSON endpoint supplies everything:
//!
//! | operation | source |
//! |---|---|
//! | popular | `GET /api/library` — works sorted by `views` desc |
//! | latest | same — works sorted by `updated` desc |
//! | search | same — client-side filter on title / original / author / genres |
//! | details + chapters | same — works and chapters grouped by `workId` |
//! | pages | chapter `pages[]` ids → `GET /api/media/{pageId}` |
//! | images | `/api/media/{id}` — direct fetch works, site referer sent |
//!
//! The catalogue response is large (~80 KB) and the Kotlin source gives it a
//! 10-minute HTTP cache; this port keeps a bounded in-process TTL cache for
//! the catalogue (and a short cache for media lists) so repeated
//! popular/latest/search/detail/chapter calls only parse it once.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

extension_utils::export_extension!(register, YuriIsland, NAME);

const ID: i64 = 2221155126394885393;
const NAME: &str = "YuriIsland";
const URL: &str = "https://yuri-island.com";
const ICON_URL: &str = "https://yuri-island.com/favicon.ico";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const TTL: Duration = Duration::from_secs(600);
const CACHE_MAX: usize = 8;
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";

#[derive(Debug, Clone, Deserialize)]
struct CatalogDto {
    #[serde(default)]
    works: Vec<WorkDto>,
    #[serde(default)]
    chapters: Vec<ChapterDto>,
}

#[derive(Debug, Clone, Deserialize)]
struct WorkDto {
    id: String,
    title: String,
    #[serde(default, rename = "original")]
    alt_title: String,
    #[serde(default, rename = "type")]
    r#type: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    genres: Vec<String>,
    #[serde(default)]
    description: String,
    #[serde(default, rename = "coverId")]
    cover_id: String,
    #[serde(default)]
    updated: i64,
    #[serde(default)]
    views: i64,
}

#[derive(Debug, Clone, Deserialize)]
struct ChapterDto {
    id: String,
    #[serde(default, rename = "workId")]
    work_id: String,
    #[serde(default)]
    number: f64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    updated: i64,
    #[serde(default)]
    pages: Vec<String>,
}

fn status_name(status: &str) -> Option<String> {
    Some(
        match status.to_lowercase().as_str() {
            "en emisión" => "Ongoing",
            "finalizada" => "Completed",
            "pausada" => "Hiatus",
            _ => return None,
        }
        .to_string(),
    )
}

impl WorkDto {
    fn to_manga(&self) -> MangaInfo {
        let mut genre: Vec<String> = Vec::new();
        if !self.r#type.trim().is_empty() {
            genre.push(self.r#type.trim().to_string());
        }
        for name in &self.genres {
            let name = name.trim();
            if !name.is_empty() && !genre.iter().any(|existing| existing.eq_ignore_ascii_case(name)) {
                genre.push(name.to_string());
            }
        }
        MangaInfo {
            source_id: ID,
            title: self.title.clone(),
            author: (!self.author.trim().is_empty())
                .then(|| vec![self.author.trim().to_string()])
                .unwrap_or_default(),
            genre,
            status: status_name(&self.status),
            description: (!self.description.trim().is_empty()).then(|| self.description.trim().to_string()),
            path: self.id.clone(),
            cover_url: format!("{URL}/api/media/{}", self.cover_id),
        }
    }
}

impl ChapterDto {
    fn to_chapter(&self) -> ChapterInfo {
        ChapterInfo {
            source_id: ID,
            title: self.title.clone(),
            path: self.id.clone(),
            number: self.number,
            scanlator: None,
            uploaded: self.updated,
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

pub struct YuriIsland {
    client: RateLimitedAgent,
    cache: Cache,
}

impl Default for YuriIsland {
    fn default() -> Self {
        Self {
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), None),
            cache: Cache::new(),
        }
    }
}

impl YuriIsland {
    fn catalog(&self) -> Result<CatalogDto> {
        let key = "library".to_string();
        if let Some(cached) = self.cache.get(&key) {
            log::debug!("{NAME}: library cache hit");
            return serde_json::from_str(&cached).context("decoding cached library");
        }
        let url = format!("{URL}/api/library");
        log::debug!("{NAME}: GET {url}");
        let body = self
            .client
            .fetch_text_with_headers(&url, &[("Referer", &format!("{URL}/"))])
            .with_context(|| format!("requesting {url}"))?;
        let catalog: CatalogDto =
            serde_json::from_str(&body).with_context(|| format!("decoding {url}"))?;
        self.cache.put(key, body);
        Ok(catalog)
    }

    fn page_ok(page: i64) -> bool {
        page <= 1
    }
}

impl Extension for YuriIsland {
    fn get_source_info(&self) -> SourceInfo {
        SourceInfo {
            id: ID,
            name: NAME.to_string(),
            url: URL.to_string(),
            version: VERSION,
            icon: ICON_URL,
            languages: Lang::Single("es".to_string()),
            nsfw: false,
        }
    }

    fn get_popular_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        if !Self::page_ok(page) {
            return Ok(Vec::new());
        }
        let mut works = self.catalog()?.works;
        works.sort_by(|left, right| right.views.cmp(&left.views));
        Ok(works.iter().map(WorkDto::to_manga).collect())
    }

    fn get_latest_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        if !Self::page_ok(page) {
            return Ok(Vec::new());
        }
        let mut works = self.catalog()?.works;
        works.sort_by(|left, right| right.updated.cmp(&left.updated));
        Ok(works.iter().map(WorkDto::to_manga).collect())
    }

    fn search_manga(
        &self,
        page: i64,
        query: Option<String>,
        _filters: Option<Vec<Input>>,
    ) -> Result<Vec<MangaInfo>> {
        if !Self::page_ok(page) {
            return Ok(Vec::new());
        }
        let query = query.unwrap_or_default();
        let query = query.trim();
        let catalog = self.catalog()?;
        let filtered: Vec<&WorkDto> = catalog
            .works
            .iter()
            .filter(|work| {
                query.is_empty()
                    || work.title.to_lowercase().contains(&query.to_lowercase())
                    || work.alt_title.to_lowercase().contains(&query.to_lowercase())
                    || work.author.to_lowercase().contains(&query.to_lowercase())
                    || work
                        .genres
                        .iter()
                        .any(|genre| genre.to_lowercase().contains(&query.to_lowercase()))
            })
            .collect();
        Ok(filtered.iter().map(|work| work.to_manga()).collect())
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let id = path.trim().trim_matches('/');
        let catalog = self.catalog()?;
        let work = catalog
            .works
            .iter()
            .find(|work| work.id == id)
            .ok_or_else(|| anyhow!("{NAME}: manga {id} not found in library"))?;
        Ok(work.to_manga())
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let id = path.trim().trim_matches('/');
        let catalog = self.catalog()?;
        let mut chapters: Vec<ChapterInfo> = catalog
            .chapters
            .iter()
            .filter(|chapter| chapter.work_id == id)
            .map(ChapterDto::to_chapter)
            .collect();
        chapters.sort_by(|left, right| {
            right
                .number
                .partial_cmp(&left.number)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        if chapters.is_empty() {
            bail!("{NAME}: no chapters for {id}");
        }
        Ok(chapters)
    }

    fn get_pages(&self, path: String) -> Result<Vec<String>> {
        let id = path.trim().trim_matches('/');
        let catalog = self.catalog()?;
        let chapter = catalog
            .chapters
            .iter()
            .find(|chapter| chapter.id == id)
            .ok_or_else(|| anyhow!("{NAME}: chapter {id} not found in library"))?;
        let pages: Vec<String> = chapter
            .pages
            .iter()
            .map(|page| format!("{URL}/api/media/{page}"))
            .collect();
        if pages.is_empty() {
            bail!("{NAME}: chapter {id} has no pages");
        }
        Ok(pages)
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        extension_utils::fetch_direct_image(
            &self.client,
            NAME,
            url,
            &format!("{URL}/"),
            NAME,
        )
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn maps_status() {
        assert_eq!(status_name("En emisión").as_deref(), Some("Ongoing"));
        assert_eq!(status_name("Finalizada").as_deref(), Some("Completed"));
        assert_eq!(status_name("Pausada").as_deref(), Some("Hiatus"));
        assert_eq!(status_name("otro"), None);
    }
}
