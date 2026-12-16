//! **Iken multisrc** — one Rust plugin for the Keiyoushi sources built on
//! `lib-multisrc/iken` (6 configured sites).
//!
//! Site selection follows the other multisrc ports: the installed file name
//! (`lib<key>.so`) selects the entry from the embedded [`sites.json`](../sites.json),
//! discovered from `TANOSHI_MULTISRC_SITE`, `/proc/self/cmdline`
//! (`--plugin <path>`), or `dladdr` (`std::env::args()` is empty inside a
//! `dlopen`ed library).
//!
//! All data comes from the site's `api.<site>/api` JSON API:
//!
//! | operation | endpoint |
//! |---|---|
//! | popular/latest/search | `GET /api/query?perPage=&searchTerm=&orderBy=&orderDirection=desc&page=` |
//! | details | `GET /api/post?postSlug=` (`post`, `totalChapterCount`) |
//! | chapters | `GET /api/chapters?postId=` (`post.chapters[]`) |
//! | pages | `GET /api/chapter?chapterId=` (`chapter.images[]`, sorted by `order`) |
//!
//! `MangaInfo.path` is `"{slug}#{postId}"`; `ChapterInfo.path` is
//! `"{chapterSlug}#{chapterId}"`. Locked/paid chapters are hidden by default.

use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod cache;

extension_utils::export_extension!(register, Iken, NAME);

const NAME: &str = "Iken";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";
const DEFAULT_PER_PAGE: i64 = 18;
/// Popular ordering from the theme's SortFilter defaults.
const POPULAR_SORT: &str = "totalViews";
const LATEST_SORT: &str = "lastChapterAddedAt";

#[derive(Clone, Debug, serde::Deserialize)]
pub struct Site {
    pub key: String,
    pub name: String,
    pub url: String,
    pub id: i64,
    #[serde(default = "default_lang")]
    pub lang: String,
    #[serde(default)]
    pub nsfw: bool,
    #[serde(default)]
    pub icon: Option<String>,
    /// API root, e.g. `https://api.orion-scans.com`.
    pub api_url: String,
    #[serde(default = "default_per_page")]
    pub per_page: i64,
    #[serde(default)]
    pub sort_by_filename: bool,
}

fn default_lang() -> String {
    "en".to_string()
}

fn default_per_page() -> i64 {
    DEFAULT_PER_PAGE
}

impl Site {
    fn base(&self) -> String {
        self.url.trim_end_matches('/').to_string()
    }

    fn api(&self) -> String {
        self.api_url.trim_end_matches('/').to_string()
    }

    fn icon(&self) -> String {
        self.icon
            .clone()
            .unwrap_or_else(|| format!("{}/favicon.ico", self.base()))
    }
}

static SITES: OnceLock<Vec<Site>> = OnceLock::new();

fn sites() -> &'static [Site] {
    SITES.get_or_init(|| {
        serde_json::from_str(include_str!("../sites.json"))
            .expect("embedded sites.json must be valid")
    })
}

fn key_from_path(path: &str) -> Option<String> {
    let file = std::path::Path::new(path)
        .file_name()?
        .to_string_lossy()
        .to_string();
    let stem = file
        .strip_suffix(".so")
        .or_else(|| file.strip_suffix(".SO"))
        .unwrap_or(&file);
    let stem = stem.strip_prefix("lib").unwrap_or(stem);
    (!stem.is_empty()).then(|| stem.to_string())
}

fn process_args() -> Vec<String> {
    match std::fs::read("/proc/self/cmdline") {
        Ok(bytes) => bytes
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn own_library_path() -> Option<String> {
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        let address = selected_key as *const () as *mut libc::c_void;
        if libc::dladdr(address, &mut info) != 0 && !info.dli_fname.is_null() {
            let name = std::ffi::CStr::from_ptr(info.dli_fname).to_string_lossy();
            return Some(name.into_owned());
        }
    }
    None
}

fn selected_key() -> Option<String> {
    if let Ok(key) = std::env::var("TANOSHI_MULTISRC_SITE")
        && !key.trim().is_empty()
    {
        return Some(key.trim().to_string());
    }
    let args = process_args();
    log::debug!("{NAME}: process arguments: {args:?}");
    if let Some(key) = args
        .iter()
        .position(|arg| arg == "--plugin")
        .and_then(|index| args.get(index + 1))
        .and_then(|path| key_from_path(path))
    {
        return Some(key);
    }
    if let Some(key) = args
        .iter()
        .find(|arg| arg.ends_with(".so") || arg.ends_with(".SO"))
        .and_then(|path| key_from_path(path))
    {
        return Some(key);
    }
    own_library_path().and_then(|path| key_from_path(&path))
}

fn selected_site() -> Site {
    let fallback = || {
        sites()
            .first()
            .cloned()
            .expect("sites.json must not be empty")
    };
    let Some(key) = selected_key() else {
        log::warn!("{NAME}: no plugin name detected, using the first site");
        return fallback();
    };
    match sites().iter().find(|site| site.key == key) {
        Some(site) => site.clone(),
        None => {
            let site = fallback();
            log::warn!("{NAME}: unknown site key {key}, using {}", site.key);
            site
        }
    }
}

// ---------------------------------------------------------------------------
// Wire types (the API is loose about number types, so chapter numbers go
// through a tolerant deserializer).
// ---------------------------------------------------------------------------

fn de_number<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Number {
        Float(f64),
        Text(String),
    }
    match Number::deserialize(deserializer)? {
        Number::Float(value) => Ok(value),
        Number::Text(text) => text
            .trim()
            .parse::<f64>()
            .map_err(serde::de::Error::custom),
    }
}

#[derive(Debug, serde::Deserialize)]
struct SearchResponse {
    #[serde(default)]
    posts: Vec<Post>,
}

#[derive(Debug, serde::Deserialize)]
struct Post {
    id: i64,
    slug: String,
    #[serde(rename = "postTitle", default)]
    post_title: String,
    #[serde(rename = "postContent", default)]
    post_content: Option<String>,
    #[serde(rename = "isNovel", default)]
    is_novel: Option<bool>,
    #[serde(rename = "featuredImage", default)]
    featured_image: Option<String>,
    #[serde(rename = "alternativeTitles", default)]
    alternative_titles: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    artist: Option<String>,
    #[serde(rename = "seriesType", default)]
    series_type: Option<String>,
    #[serde(rename = "seriesStatus", default)]
    series_status: Option<String>,
    #[serde(default)]
    genres: Vec<Genre>,
}

#[derive(Debug, serde::Deserialize)]
struct Genre {
    #[serde(default)]
    name: String,
}

#[derive(Debug, serde::Deserialize)]
struct MangaResponse {
    post: Post,
}

#[derive(Debug, serde::Deserialize)]
struct ChaptersResponse {
    post: ChaptersPost,
}

#[derive(Debug, serde::Deserialize)]
struct ChaptersPost {
    #[serde(default)]
    chapters: Vec<Chapter>,
}

#[derive(Debug, serde::Deserialize)]
struct Chapter {
    id: i64,
    slug: String,
    #[serde(deserialize_with = "de_number")]
    number: f64,
    #[serde(default)]
    title: Option<String>,
    #[serde(rename = "createdAt", default)]
    created_at: Option<String>,
    #[serde(rename = "isLocked", default)]
    is_locked: Option<bool>,
    #[serde(rename = "isTimeLocked", default)]
    is_time_locked: Option<bool>,
    #[serde(rename = "isPermanentlyLocked", default)]
    is_permanently_locked: Option<bool>,
    #[serde(rename = "isShortLinkLocked", default)]
    is_short_link_locked: Option<bool>,
    #[serde(rename = "unlockAt", default)]
    unlock_at: Option<String>,
    #[serde(default)]
    price: Option<i64>,
}

#[derive(Debug, serde::Deserialize)]
struct PageResponse {
    chapter: Pages,
}

#[derive(Debug, serde::Deserialize)]
struct Pages {
    #[serde(default)]
    images: Vec<PageImage>,
    #[serde(rename = "isPermanentlyLocked", default)]
    is_permanently_locked: bool,
    #[serde(rename = "isLockedByCoins", default)]
    is_locked_by_coins: bool,
    #[serde(rename = "isShortLinkLocked", default)]
    is_short_link_locked: bool,
}

#[derive(Debug, serde::Deserialize)]
struct PageImage {
    url: String,
    #[serde(default)]
    order: Option<i64>,
}

// ---------------------------------------------------------------------------

fn parse_millis(value: Option<&str>) -> i64 {
    value
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|date| date.timestamp_millis())
        .unwrap_or(0)
}

fn format_number(number: f64) -> String {
    if number.fract() == 0.0 {
        format!("{}", number as i64)
    } else {
        number.to_string()
    }
}

fn push_unique(values: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if !value.is_empty() && !values.iter().any(|existing| existing == value) {
        values.push(value.to_string());
    }
}

fn status_name(status: Option<&str>) -> Option<String> {
    let status = status?.trim().to_ascii_uppercase();
    Some(
        match status.as_str() {
            "ONGOING" | "COMING_SOON" | "MASS_RELEASED" => "Ongoing",
            "COMPLETED" => "Completed",
            "CANCELLED" | "DROPPED" => "Cancelled",
            _ => "Unknown",
        }
        .to_string(),
    )
}

fn html_to_text(html: &str) -> String {
    let document = scraper::Html::parse_fragment(html);
    let selector = scraper::Selector::parse("p").expect("static selector");
    let paragraphs: Vec<String> = document
        .select(&selector)
        .filter_map(extension_utils::description_text)
        .collect();
    if paragraphs.is_empty() {
        document
            .root_element()
            .text()
            .collect::<Vec<_>>()
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        paragraphs.join("\n\n")
    }
}

impl Post {
    fn is_novel(&self) -> bool {
        self.is_novel.unwrap_or(false)
            || self
                .series_type
                .as_deref()
                .map(|kind| kind.eq_ignore_ascii_case("novel"))
                .unwrap_or(false)
    }

    /// Listing conversion (no extra API calls): title, cover, path.
    fn into_list_manga(self, source_id: i64) -> Option<MangaInfo> {
        if self.is_novel() || self.slug.trim().is_empty() {
            return None;
        }
        Some(MangaInfo {
            source_id,
            title: self.post_title.trim().to_string(),
            author: Vec::new(),
            genre: Vec::new(),
            status: None,
            description: None,
            path: format!("{}#{}", self.slug, self.id),
            cover_url: self.featured_image.unwrap_or_default(),
        })
    }

    fn into_manga(self, source_id: i64) -> MangaInfo {
        let mut author: Vec<String> = Vec::new();
        for name in [self.author.as_deref(), self.artist.as_deref()]
            .into_iter()
            .flatten()
        {
            push_unique(&mut author, name);
        }
        let mut genre: Vec<String> = Vec::new();
        if let Some(kind) = self.series_type.as_deref() {
            let label = match kind.to_ascii_uppercase().as_str() {
                "MANGA" => Some("Manga"),
                "MANHUA" => Some("Manhua"),
                "MANHWA" => Some("Manhwa"),
                _ => None,
            };
            if let Some(label) = label {
                push_unique(&mut genre, label);
            }
        }
        for tag in &self.genres {
            push_unique(&mut genre, &tag.name);
        }
        let mut description = self
            .post_content
            .as_deref()
            .filter(|content| !content.is_empty())
            .map(|content| html_to_text(&content.replace('\n', "<br>")))
            .unwrap_or_default();
        if let Some(alternatives) = self
            .alternative_titles
            .as_deref()
            .filter(|alternatives| !alternatives.is_empty())
        {
            if !description.is_empty() {
                description.push_str("\n\n");
            }
            description.push_str("Alternative Names: ");
            description.push_str(alternatives);
        }
        let description = description.trim();
        MangaInfo {
            source_id,
            title: self.post_title.trim().to_string(),
            author,
            genre,
            status: status_name(self.series_status.as_deref()),
            description: (!description.is_empty()).then(|| description.to_string()),
            path: format!("{}#{}", self.slug, self.id),
            cover_url: self.featured_image.unwrap_or_default(),
        }
    }
}

impl Chapter {
    fn is_locked(&self, now_millis: i64) -> bool {
        if self.is_locked == Some(true)
            || self.is_time_locked == Some(true)
            || self.is_permanently_locked == Some(true)
            || self.is_short_link_locked == Some(true)
        {
            return true;
        }
        if self.price.unwrap_or(0) > 0 {
            return true;
        }
        self.unlock_at
            .as_deref()
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            .map(|until| until.timestamp_millis() > now_millis)
            .unwrap_or(false)
    }

    fn into_chapter(self, source_id: i64) -> ChapterInfo {
        let number = self.number;
        let mut title = format!("Chapter {}", format_number(number));
        if let Some(subtitle) = self
            .title
            .as_deref()
            .map(str::trim)
            .filter(|subtitle| !subtitle.is_empty())
        {
            title.push_str(" - ");
            title.push_str(subtitle);
        }
        ChapterInfo {
            source_id,
            title,
            path: format!("{}#{}", self.slug, self.id),
            number,
            scanlator: None,
            uploaded: parse_millis(self.created_at.as_deref()),
        }
    }
}

fn slug_and_id(path: &str) -> (String, Option<i64>) {
    let path = path.trim().trim_matches('/');
    match path.split_once('#') {
        Some((slug, id)) => (slug.to_string(), id.parse::<i64>().ok()),
        None => (path.rsplit('/').next().unwrap_or(path).to_string(), None),
    }
}

fn chapter_id(path: &str) -> Result<i64> {
    path.trim()
        .rsplit('#')
        .next()
        .and_then(|id| id.parse::<i64>().ok())
        .ok_or_else(|| anyhow!("{NAME}: unexpected chapter path {path:?} (refresh the chapter list)"))
}

pub struct Iken {
    site: Site,
    client: RateLimitedAgent,
    cache: cache::PerfCache,
}

impl Default for Iken {
    fn default() -> Self {
        let site = selected_site();
        log::info!("{NAME}: selected site {} ({})", site.key, site.url);
        Self {
            site,
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), Some(1.0)),
            cache: cache::PerfCache::new(),
        }
    }
}

impl Iken {
    fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T> {
        log::debug!("{NAME}: GET {url}");
        self.client
            .fetch_json::<T>(url)
            .with_context(|| format!("requesting {url}"))
    }

    fn query(&self, page: i64, query: &str, sort: &str) -> Result<Vec<MangaInfo>> {
        let page = page.max(1);
        let url = format!(
            "{}/api/query?perPage={}&searchTerm={}&orderBy={sort}&orderDirection=desc&page={page}",
            self.site.api(),
            self.site.per_page,
            urlencoding::encode(query.trim())
        );
        let response: SearchResponse = self.get_json(&url)?;
        Ok(response
            .posts
            .into_iter()
            .filter_map(|post| post.into_list_manga(self.site.id))
            .collect())
    }

    fn fetch_post(&self, slug: &str) -> Result<MangaResponse> {
        let url = format!(
            "{}/api/post?postSlug={}",
            self.site.api(),
            urlencoding::encode(slug)
        );
        self.get_json(&url)
    }

    fn fetch_chapters(&self, post_id: i64) -> Result<Vec<Chapter>> {
        let url = format!("{}/api/chapters?postId={post_id}", self.site.api());
        let response: ChaptersResponse = self.get_json(&url)?;
        Ok(response.post.chapters)
    }
}

impl Extension for Iken {
    fn get_source_info(&self) -> SourceInfo {
        let icon: &'static str = Box::leak(self.site.icon().into_boxed_str());
        SourceInfo {
            id: self.site.id,
            name: self.site.name.clone(),
            url: self.site.url.clone(),
            version: VERSION,
            icon,
            languages: Lang::Single(self.site.lang.clone()),
            nsfw: self.site.nsfw,
        }
    }

    fn get_popular_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        let __key = format!("popular:{}", page.max(1));
        if let Some(__cached) = self.cache.get_listing::<Vec<MangaInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<MangaInfo>> = (move || -> Result<Vec<MangaInfo>> {
            self.query(page, "", POPULAR_SORT)
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn get_latest_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        let __key = format!("latest:{}", page.max(1));
        if let Some(__cached) = self.cache.get_listing::<Vec<MangaInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<MangaInfo>> = (move || -> Result<Vec<MangaInfo>> {
            self.query(page, "", LATEST_SORT)
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn search_manga(
        &self,
        page: i64,
        query: Option<String>,
        _filters: Option<Vec<Input>>,
    ) -> Result<Vec<MangaInfo>> {
        let __key = format!("search:{}:{}", query.clone().unwrap_or_default().trim().to_lowercase(), page.max(1));
        if let Some(__cached) = self.cache.get_listing::<Vec<MangaInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<MangaInfo>> = (move || -> Result<Vec<MangaInfo>> {
            let query = query.unwrap_or_default();
            let sort = if query.trim().is_empty() {
                LATEST_SORT
            } else {
                POPULAR_SORT
            };
            self.query(page, &query, sort)
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let (slug, _) = slug_and_id(&path);
        let response = self.fetch_post(&slug)?;
        Ok(response.post.into_manga(self.site.id))
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let __key = format!("chapters:{}", path.trim());
        if let Some(__cached) = self.cache.get_chapter::<Vec<ChapterInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<ChapterInfo>> = (move || -> Result<Vec<ChapterInfo>> {
            let (slug, id) = slug_and_id(&path);
            let post_id = match id {
                Some(id) => id,
                None => self.fetch_post(&slug)?.post.id,
            };
            let chapters = self.fetch_chapters(post_id)?;
            let now = chrono::Utc::now().timestamp_millis();
            let any_unlocked = chapters.iter().any(|chapter| !chapter.is_locked(now));
            Ok(chapters
                .into_iter()
                .filter(|chapter| !any_unlocked || !chapter.is_locked(now))
                .map(|chapter| chapter.into_chapter(self.site.id))
                .collect())
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_chapter(&__key, __ref);
        }
        __value
    }

    fn get_pages(&self, path: String) -> Result<Vec<String>> {
        let __key = format!("pages:{}", path.trim());
        if let Some(__cached) = self.cache.get_chapter::<Vec<String>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<String>> = (move || -> Result<Vec<String>> {
            let id = chapter_id(&path)?;
            let url = format!("{}/api/chapter?chapterId={id}", self.site.api());
            let response: PageResponse = self.get_json(&url)?;
            let chapter = response.chapter;
            if chapter.is_short_link_locked {
                bail!("{NAME}: chapter is locked behind a short link");
            }
            if chapter.is_locked_by_coins {
                bail!("{NAME}: chapter requires coins");
            }
            if chapter.is_permanently_locked {
                bail!("{NAME}: chapter is permanently locked");
            }
            if chapter.images.is_empty() {
                bail!("{NAME}: chapter returned no pages");
            }
            let mut images = chapter.images;
            if self.site.sort_by_filename {
                images.sort_by_key(|image| {
                    image
                        .url
                        .rsplit('/')
                        .next()
                        .and_then(|filename| {
                            let digits: String = filename
                                .chars()
                                .skip_while(|c| !c.is_ascii_digit())
                                .take_while(|c| c.is_ascii_digit())
                                .collect();
                            digits.parse::<i64>().ok()
                        })
                        .unwrap_or(i64::MAX)
                });
            } else {
                images.sort_by_key(|image| image.order.unwrap_or(i64::MAX));
            }
            Ok(images
                .into_iter()
                .map(|image| image.url.replace(' ', "%20"))
                .collect())
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_chapter(&__key, __ref);
        }
        __value
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        let referer = format!("{}/", self.site.base());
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
    fn parses_manga_paths() {
        let (slug, id) = slug_and_id("some-slug#135");
        assert_eq!(slug, "some-slug");
        assert_eq!(id, Some(135));
        let (slug, id) = slug_and_id("some-slug");
        assert_eq!(slug, "some-slug");
        assert_eq!(id, None);
    }

    #[test]
    fn parses_chapter_ids() {
        assert_eq!(chapter_id("chapter-43#1299").unwrap(), 1299);
        assert!(chapter_id("chapter-43").is_err());
    }

    #[test]
    fn maps_statuses() {
        assert_eq!(status_name(Some("ONGOING")).as_deref(), Some("Ongoing"));
        assert_eq!(status_name(Some("COMING_SOON")).as_deref(), Some("Ongoing"));
        assert_eq!(status_name(Some("COMPLETED")).as_deref(), Some("Completed"));
        assert_eq!(status_name(Some("CANCELLED")).as_deref(), Some("Cancelled"));
        assert_eq!(status_name(Some("MASS_RELEASED")).as_deref(), Some("Ongoing"));
    }

    #[test]
    fn formats_numbers() {
        assert_eq!(format_number(75.0), "75");
        assert_eq!(format_number(12.5), "12.5");
    }

    #[test]
    fn detects_locked_chapters() {
        let base = Chapter {
            id: 1,
            slug: "chapter-1".into(),
            number: 1.0,
            title: None,
            created_at: None,
            is_locked: None,
            is_time_locked: None,
            is_permanently_locked: None,
            is_short_link_locked: None,
            unlock_at: None,
            price: None,
        };
        let now = chrono::Utc::now().timestamp_millis();
        assert!(!base.is_locked(now));
        let paid = Chapter {
            price: Some(100),
            ..Chapter {
                id: 2,
                slug: "chapter-2".into(),
                number: 2.0,
                title: None,
                created_at: None,
                is_locked: None,
                is_time_locked: None,
                is_permanently_locked: None,
                is_short_link_locked: None,
                unlock_at: None,
                price: None,
            }
        };
        assert!(paid.is_locked(now));
    }
}
