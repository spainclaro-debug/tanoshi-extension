//! Huaka Comic (`https://app.huakacomic.com`) — Rust port of the Keiyoushi
//! Tachiyomi extension (Chinese NSFW comic site; JSON BFF API).
//!
//! Endpoints verified live under `https://app.huakacomic.com/api/bff`:
//! - popular: `GET /comics?pageSize=25&sort=most_read`
//! - latest: `GET /comics?pageSize=25&sort=updated`
//! - search: `GET /comic-search?pageSize=25&sort=relevance&query=`
//! - details: `GET /comics/{id}`
//! - chapters: `GET /episodes?comicId=&sortOrder=desc&pageSize=25` (paged)
//! - pages: `GET /comic-pages?episodeId=&pageSize=25&mediaSize=read_hd` (paged)
//!
//! Lists are cursor-paged: `nextPageToken` of page N is sent as `pageToken` for
//! page N+1 (the cursor for each list URL is remembered, bounded to 8 entries
//! as in the original). `MangaInfo.path` is `"{id}#{huaCode}"` so chapters can
//! be fetched without an extra lookup; `ChapterInfo.path` is the episode id.
//!
//! Responses are cached in a small bounded TTL cache (300 s, 64 entries).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod cache;
use cache::TtlCache;

extension_utils::export_extension!(register, HuakaComic, NAME);

const ID: i64 = 7060339542565623367;
const NAME: &str = "Huaka Comic";
const BASE: &str = "https://app.huakacomic.com";
const SITE: &str = "https://app.huakacomic.com/zh-CN";
const API: &str = "https://app.huakacomic.com/api/bff";
const ICON_URL: &str = "https://app.huakacomic.com/favicon.ico";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";
const CACHE_ENTRIES: usize = 64;
const CACHE_TTL_SECS: u64 = 300;
const PAGE_SIZE: &str = "25";
const MAX_CURSOR_LISTS: usize = 8;
const MAX_PAGES_LOOP: usize = 200;

#[derive(Debug, Deserialize)]
struct ApiResponse<T> {
    data: T,
}

#[derive(Debug, Deserialize)]
struct ComicList {
    #[serde(default)]
    comics: Vec<Comic>,
    #[serde(rename = "nextPageToken", default)]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ComicDetails {
    comic: Comic,
    #[serde(default)]
    creator: Option<Creator>,
}

#[derive(Debug, Deserialize)]
struct Creator {
    #[serde(rename = "displayName", default)]
    display_name: String,
}

#[derive(Debug, Deserialize)]
struct Comic {
    id: String,
    #[serde(rename = "huaCode", default)]
    hua_code: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    authors: Vec<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(rename = "translationTeams", default)]
    translation_teams: Vec<String>,
    #[serde(default)]
    categories: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    languages: Vec<String>,
    #[serde(default)]
    finished: bool,
    #[serde(rename = "totalReads", default)]
    total_reads: Option<i64>,
    #[serde(rename = "totalLikes", default)]
    total_likes: Option<i64>,
    #[serde(rename = "totalBookmarks", default)]
    total_bookmarks: Option<i64>,
    #[serde(rename = "thumbnailUrl", default)]
    thumbnail_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct EpisodeList {
    #[serde(default)]
    episodes: Vec<Episode>,
    #[serde(rename = "nextPageToken", default)]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Episode {
    id: String,
    #[serde(default)]
    title: String,
    #[serde(rename = "createdAt", default)]
    created_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PageList {
    #[serde(default)]
    pages: Vec<Page>,
    #[serde(rename = "nextPageToken", default)]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Page {
    #[serde(rename = "mediaUrl")]
    media_url: String,
}

pub struct HuakaComic {
    client: RateLimitedAgent,
    cache: TtlCache,
    cursors: Mutex<HashMap<String, String>>,
}

impl Default for HuakaComic {
    fn default() -> Self {
        Self {
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), Some(2.0)),
            cache: TtlCache::new(CACHE_ENTRIES, Duration::from_secs(CACHE_TTL_SECS)),
            cursors: Mutex::new(HashMap::new()),
        }
    }
}

fn parse_millis(value: Option<&str>) -> i64 {
    value
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|date| date.timestamp_millis())
        .unwrap_or(0)
}

fn push_unique(values: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if !value.is_empty() && !values.iter().any(|existing| existing == value) {
        values.push(value.to_string());
    }
}

fn is_hex_id(value: &str) -> bool {
    value.len() == 24 && value.chars().all(|c| c.is_ascii_hexdigit())
}

fn language_label(code: &str) -> String {
    match code {
        "zh_cn" => "简体中文",
        "zh_tw" | "zh_hk" => "繁體中文",
        "ja" => "日本語",
        "en" => "English",
        "ko" => "한국어",
        other => other,
    }
    .to_string()
}

impl Comic {
    fn into_manga(self, creator: Option<&Creator>) -> MangaInfo {
        let path = format!("{}#{}", self.id, self.hua_code);
        let mut genre: Vec<String> = Vec::new();
        for category in &self.categories {
            push_unique(&mut genre, category);
        }
        for tag in &self.tags {
            push_unique(&mut genre, tag);
        }

        let mut parts: Vec<String> = Vec::new();
        let mut stats: Vec<String> = Vec::new();
        if let Some(reads) = self.total_reads {
            stats.push(format!("{reads} 阅读"));
        }
        if let Some(likes) = self.total_likes {
            stats.push(format!("{likes} 点赞"));
        }
        if let Some(bookmarks) = self.total_bookmarks {
            stats.push(format!("{bookmarks} 收藏"));
        }
        if !stats.is_empty() {
            parts.push(stats.join(" • "));
        }
        if let Some(description) = self.description.as_deref().map(str::trim).filter(|text| !text.is_empty()) {
            parts.push(description.to_string());
        }
        let mut fields: Vec<String> = Vec::new();
        if !self.hua_code.trim().is_empty() {
            fields.push(format!("花号: {}", self.hua_code.trim()));
        }
        if !self.translation_teams.is_empty() {
            fields.push(format!("汉化组: {}", self.translation_teams.join(", ")));
        }
        if let Some(creator) = creator.map(|creator| creator.display_name.trim()).filter(|name| !name.is_empty()) {
            fields.push(format!("骑士: {creator}"));
        }
        if !self.languages.is_empty() {
            fields.push(format!(
                "语言: {}",
                self.languages
                    .iter()
                    .map(|code| language_label(code))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !fields.is_empty() {
            parts.push(fields.join("\n"));
        }
        let description = if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n\n"))
        };

        let cover_url = self
            .thumbnail_url
            .map(|url| url.replace("_thumb.", "_read."))
            .unwrap_or_default();

        MangaInfo {
            source_id: ID,
            title: self.title.trim().to_string(),
            author: self.authors,
            genre,
            status: Some(if self.finished { "Completed" } else { "Ongoing" }.to_string()),
            description,
            path,
            cover_url,
        }
    }
}

fn comic_id_from_path(path: &str) -> Option<String> {
    let path = path.trim();
    if let Some((id, _)) = path.split_once('#') {
        let id = id.trim();
        if is_hex_id(id) {
            return Some(id.to_string());
        }
    }
    if is_hex_id(path) {
        return Some(path.to_string());
    }
    None
}

impl HuakaComic {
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
        let referer = format!("{BASE}/");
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

    fn get_api<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T> {
        let body = self.cached_text(url)?;
        serde_json::from_str::<ApiResponse<T>>(&body)
            .map(|response| response.data)
            .with_context(|| format!("parsing {url}"))
    }

    fn store_cursor(&self, key: &str, token: &str) {
        let mut cursors = self
            .cursors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cursors.len() >= MAX_CURSOR_LISTS && !cursors.contains_key(key) {
            if let Some(oldest) = cursors.keys().next().cloned() {
                cursors.remove(&oldest);
            }
        }
        cursors.insert(key.to_string(), token.to_string());
    }

    fn cursor(&self, key: &str) -> Option<String> {
        self.cursors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(key)
            .cloned()
    }

    /// One page of a cursor-paged list.
    fn comic_page(&self, base_url: &str, page: i64) -> Result<Vec<MangaInfo>> {
        let url = if page <= 1 {
            base_url.to_string()
        } else {
            let token = self
                .cursor(base_url)
                .ok_or_else(|| anyhow!("{NAME}: list expired, refresh the source"))?;
            format!("{base_url}&pageToken={}", urlencoding::encode(&token))
        };
        let list: ComicList = self.get_api(&url)?;
        if let Some(token) = list.next_page_token.as_deref().filter(|token| !token.is_empty()) {
            self.store_cursor(base_url, token);
        }
        Ok(list
            .comics
            .into_iter()
            .map(|comic| comic.into_manga(None))
            .collect())
    }

    fn comic_list_url(&self, sort: &str) -> String {
        format!("{API}/comics?pageSize={PAGE_SIZE}&sort={sort}")
    }

    fn resolve_id(&self, path: &str) -> Result<String> {
        if let Some(id) = comic_id_from_path(path) {
            return Ok(id);
        }
        // Old/foreign path: a huaCode like HC0001581 — search it.
        let code = path.trim().trim_matches('/').rsplit('/').next().unwrap_or(path.trim());
        if code.is_empty() {
            return Err(anyhow!("{NAME}: invalid comic path {path:?}"));
        }
        let url = format!("{API}/comic-search?query={}", urlencoding::encode(code));
        let list: ComicList = self.get_api(&url)?;
        list.comics
            .into_iter()
            .find(|comic| comic.hua_code.eq_ignore_ascii_case(code))
            .map(|comic| comic.id)
            .ok_or_else(|| anyhow!("{NAME}: comic {code} not found"))
    }

    fn comic_details(&self, id: &str) -> Result<ComicDetails> {
        let url = format!("{API}/comics/{}", urlencoding::encode(id));
        self.get_api(&url)
    }

    fn episodes(&self, comic_id: &str) -> Result<Vec<ChapterInfo>> {
        let mut chapters: Vec<ChapterInfo> = Vec::new();
        let mut token: Option<String> = None;
        for _ in 0..MAX_PAGES_LOOP {
            let mut url = format!(
                "{API}/episodes?comicId={}&sortOrder=desc&pageSize={PAGE_SIZE}",
                urlencoding::encode(comic_id)
            );
            if let Some(token) = token.as_deref() {
                url.push_str("&pageToken=");
                url.push_str(&urlencoding::encode(token));
            }
            let list: EpisodeList = self.get_api(&url)?;
            for episode in list.episodes {
                chapters.push(ChapterInfo {
                    source_id: ID,
                    title: episode.title.trim().to_string(),
                    path: episode.id,
                    number: -1.0,
                    scanlator: None,
                    uploaded: parse_millis(episode.created_at.as_deref()),
                });
            }
            token = list.next_page_token.filter(|token| !token.is_empty());
            if token.is_none() {
                break;
            }
        }
        Ok(chapters)
    }
}

impl Extension for HuakaComic {
    fn get_source_info(&self) -> SourceInfo {
        SourceInfo {
            id: ID,
            name: NAME.to_string(),
            url: SITE.to_string(),
            version: VERSION,
            icon: ICON_URL,
            languages: Lang::Single("zh".to_string()),
            nsfw: true,
        }
    }

    fn get_popular_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        self.comic_page(&self.comic_list_url("most_read"), page)
    }

    fn get_latest_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        self.comic_page(&self.comic_list_url("updated"), page)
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
        let base_url = format!(
            "{API}/comic-search?pageSize={PAGE_SIZE}&sort=relevance&query={}",
            urlencoding::encode(query)
        );
        self.comic_page(&base_url, page)
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let id = self.resolve_id(&path)?;
        let details = self.comic_details(&id)?;
        Ok(details.comic.into_manga(details.creator.as_ref()))
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let id = self.resolve_id(&path)?;
        let chapters = self.episodes(&id)?;
        Ok(chapters)
    }

    fn get_pages(&self, path: String) -> Result<Vec<String>> {
        let episode_id = path.trim().trim_matches('/').rsplit('/').next().unwrap_or(path.trim());
        if episode_id.is_empty() {
            bail!("{NAME}: empty episode id");
        }
        let mut pages: Vec<String> = Vec::new();
        let mut token: Option<String> = None;
        for _ in 0..MAX_PAGES_LOOP {
            let mut url = format!(
                "{API}/comic-pages?episodeId={}&pageSize={PAGE_SIZE}&mediaSize=read_hd",
                urlencoding::encode(episode_id)
            );
            if let Some(token) = token.as_deref() {
                url.push_str("&pageToken=");
                url.push_str(&urlencoding::encode(token));
            }
            let list: PageList = self.get_api(&url)?;
            pages.extend(
                list.pages
                    .into_iter()
                    .map(|page| page.media_url)
                    .filter(|url| !url.trim().is_empty()),
            );
            token = list.next_page_token.filter(|token| !token.is_empty());
            if token.is_none() {
                break;
            }
        }
        if pages.is_empty() {
            bail!("{NAME}: episode returned no pages");
        }
        Ok(pages)
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        let referer = format!("{BASE}/");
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
    fn parses_comic_ids() {
        assert_eq!(
            comic_id_from_path("6973941d8370836c2a5a303e#HC0001581"),
            Some("6973941d8370836c2a5a303e".to_string())
        );
        assert_eq!(
            comic_id_from_path("6973941d8370836c2a5a303e"),
            Some("6973941d8370836c2a5a303e".to_string())
        );
        assert_eq!(comic_id_from_path("HC0001581"), None);
        assert!(!is_hex_id("short"));
    }

    #[test]
    fn translates_languages() {
        assert_eq!(language_label("zh_cn"), "简体中文");
        assert_eq!(language_label("zh_tw"), "繁體中文");
        assert_eq!(language_label("en"), "English");
        assert_eq!(language_label("xx"), "xx");
    }

    #[test]
    fn maps_cover_thumb_to_read() {
        let comic = Comic {
            id: "6973941d8370836c2a5a303e".into(),
            hua_code: "HC0001581".into(),
            title: "Test".into(),
            authors: vec!["a".into()],
            description: Some("d".into()),
            translation_teams: vec!["t".into()],
            categories: vec!["c".into()],
            tags: vec!["c".into(), "tag".into()],
            languages: vec!["zh_cn".into()],
            finished: false,
            total_reads: Some(10),
            total_likes: None,
            total_bookmarks: None,
            thumbnail_url: Some("https://cdn/x_thumb.webp".into()),
        };
        let manga = comic.into_manga(None);
        assert_eq!(manga.path, "6973941d8370836c2a5a303e#HC0001581");
        assert_eq!(manga.cover_url, "https://cdn/x_read.webp");
        assert_eq!(manga.genre, ["c", "tag"]);
        assert_eq!(manga.status.as_deref(), Some("Ongoing"));
    }
}
