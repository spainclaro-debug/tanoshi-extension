//! **HentaiHand multisrc** — one Rust plugin covering every Keiyoushi
//! `hentaihand`-theme source (`lib-multisrc/hentaihand`): HentaiHand
//! (`hentaihand.com`) and nHentai.com (`nhentai.com`), for every language the
//! latest index publishes.
//!
//! A Tanoshi plugin registers a single source, so this binary is published once
//! per site in the extension catalog: every catalog entry points at the same
//! `.so` and the installed file name selects the site/source configuration
//! embedded in [`sites.json`](../sites.json). On Android/Termux the server
//! starts the worker with `--plugin <path>`; `std::env::args()` is empty inside
//! a `dlopen`ed library, so the plugin reads `/proc/self/cmdline`, falls back to
//! `dladdr` on its own code, and finally to `TANOSHI_MULTISRC_SITE` (tests).
//!
//! Both sites share one JSON API:
//! - listings/search: `GET /api/comics` (paged, `sort`/`order`/`q`, optional
//!   `languages[-1]=<id>` filters);
//! - details: `GET /api/comics/<slug>` (single chapter is embedded in the same
//!   payload — the theme's `chapters == false` path);
//! - pages: `GET /api/comics/<slug>/images` -> `images[].source_url`;
//! - images: plain CDN GET (`cdn.hentaihand.com` / `cdn.nhentai.com`).
//!
//! Verified against both live sites.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

extension_utils::export_extension!(register, HentaiHand, NAME);

const NAME: &str = "HentaiHand";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";
/// Details and the embedded chapter are resolved from the same API endpoint;
/// keep the response briefly so the two calls share one request.
const DETAIL_CACHE_TTL: Duration = Duration::from_secs(120);
const DETAIL_CACHE_MAX: usize = 16;
/// Plain-text queries are resolved to tag/artist/character ids (up to three
/// lookups); remember the result so repeated searches skip those requests.
const QUERY_CACHE_MAX: usize = 32;
/// Bounded per-attempt backoff for flaky image CDNs.
const IMAGE_RETRY_DELAY: Duration = Duration::from_millis(350);
/// One bounded retry for transient API failures (connection reset, timeout);
/// definite HTTP 4xx answers are never retried.
const TRANSIENT_RETRY_DELAY: Duration = Duration::from_millis(400);
/// Per-instance result caches: listings/search results, chapter lists and
/// page lists are bounded (FIFO) and expire after 90-120 s.
const LISTING_CACHE_TTL: Duration = Duration::from_secs(90);
const LISTING_CACHE_MAX: usize = 32;
const CHAPTER_CACHE_TTL: Duration = Duration::from_secs(120);
const CHAPTER_CACHE_MAX: usize = 32;
const PAGE_CACHE_TTL: Duration = Duration::from_secs(120);
const PAGE_CACHE_MAX: usize = 32;

/// Bounded FIFO TTL cache for parsed results. Every entry expires after `ttl`
/// and the cache never grows past `max` entries.
struct TtlCache<T> {
    entries: Mutex<Vec<(String, T, Instant)>>,
    ttl: Duration,
    max: usize,
}

impl<T: Clone> TtlCache<T> {
    fn new(ttl: Duration, max: usize) -> Self {
        Self {
            entries: Mutex::new(Vec::new()),
            ttl,
            max,
        }
    }

    fn get(&self, key: &str) -> Option<T> {
        let entries = self.entries.lock().ok()?;
        entries
            .iter()
            .find(|(cached_key, _, stored)| cached_key == key && stored.elapsed() < self.ttl)
            .map(|(_, value, _)| value.clone())
    }

    fn insert(&self, key: &str, value: T) {
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        entries
            .retain(|(cached_key, _, stored)| cached_key != key && stored.elapsed() < self.ttl);
        while entries.len() >= self.max {
            entries.remove(0);
        }
        entries.push((key.to_string(), value, Instant::now()));
    }
}

/// Cloneable listing snapshot (Tanoshi's `MangaInfo` is not `Clone`).
#[derive(Clone)]
struct CachedManga {
    title: String,
    path: String,
    cover_url: String,
}

impl CachedManga {
    fn from_info(manga: &MangaInfo) -> Self {
        Self {
            title: manga.title.clone(),
            path: manga.path.clone(),
            cover_url: manga.cover_url.clone(),
        }
    }

    fn to_info(&self, source_id: i64) -> MangaInfo {
        MangaInfo {
            source_id,
            title: self.title.clone(),
            author: Vec::new(),
            genre: Vec::new(),
            status: None,
            description: None,
            path: self.path.clone(),
            cover_url: self.cover_url.clone(),
        }
    }
}

/// Cloneable chapter snapshot (Tanoshi's `ChapterInfo` is not `Clone`).
#[derive(Clone)]
struct CachedChapter {
    title: String,
    path: String,
    number: f64,
    scanlator: Option<String>,
    uploaded: i64,
}

impl CachedChapter {
    fn from_info(chapter: &ChapterInfo) -> Self {
        Self {
            title: chapter.title.clone(),
            path: chapter.path.clone(),
            number: chapter.number,
            scanlator: chapter.scanlator.clone(),
            uploaded: chapter.uploaded,
        }
    }

    fn to_info(&self, source_id: i64) -> ChapterInfo {
        ChapterInfo {
            source_id,
            title: self.title.clone(),
            path: self.path.clone(),
            number: self.number,
            scanlator: self.scanlator.clone(),
            uploaded: self.uploaded,
        }
    }
}

/// One site/source configuration from the embedded `sites.json`.
#[derive(Clone, Debug, Deserialize)]
pub struct Site {
    /// Catalog/plugin key, e.g. `hentaihand-hentaihand-en`.
    pub key: String,
    /// Display name shown by the server, e.g. `HentaiHand`.
    pub name: String,
    /// Site root, no trailing slash, e.g. `https://hentaihand.com`.
    pub url: String,
    /// Keiyoushi numeric source id (unique across plugins).
    pub id: i64,
    /// Keiyoushi language code (`en`, `all`, `pt-BR`, …).
    #[serde(default)]
    pub lang: String,
    #[serde(default)]
    pub nsfw: bool,
    #[serde(default)]
    pub icon: String,
    /// Theme site slug (`hentaihand` or `nhentaicom`).
    pub slug: String,
}

impl Site {
    fn base(&self) -> String {
        self.url.trim_end_matches('/').to_string()
    }

    fn referer(&self) -> String {
        format!("{}/", self.base())
    }

    fn icon(&self) -> String {
        if self.icon.is_empty() {
            format!("{}/favicon.ico", self.base())
        } else {
            self.icon.clone()
        }
    }
}

static SITES: OnceLock<Vec<Site>> = OnceLock::new();

fn sites() -> &'static [Site] {
    SITES.get_or_init(|| {
        serde_json::from_str(include_str!("../sites.json"))
            .expect("embedded sites.json must be valid")
    })
}

/// Key of the installed plugin from a file path (`lib<key>.so` / `<key>.so`).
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
    if stem.is_empty() {
        None
    } else {
        Some(stem.to_string())
    }
}

/// Arguments of the current process.
///
/// `std::env::args()` is empty inside a `dlopen`ed library on Android/Termux, so
/// read the kernel command line directly.
fn process_args() -> Vec<String> {
    if let Ok(bytes) = std::fs::read("/proc/self/cmdline") {
        let args: Vec<String> = bytes
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect();
        if !args.is_empty() {
            return args;
        }
    }
    Vec::new()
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
    if let Ok(key) = std::env::var("TANOSHI_MULTISRC_SITE") {
        if !key.trim().is_empty() {
            return Some(key.trim().to_string());
        }
    }
    let args = process_args();
    log::info!("{NAME}: process arguments: {args:?}");
    if let Some(path) = args
        .iter()
        .position(|arg| arg == "--plugin")
        .and_then(|index| args.get(index + 1))
    {
        if let Some(key) = key_from_path(path) {
            return Some(key);
        }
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
    let Some(key) = selected_key() else {
        let site = sites().first().cloned().expect("sites.json must not be empty");
        log::warn!("{NAME}: no plugin name detected, using {}", site.key);
        return site;
    };
    match sites().iter().find(|site| site.key == key) {
        Some(site) => site.clone(),
        None => {
            let site = sites().first().cloned().expect("sites.json must not be empty");
            log::warn!("{NAME}: unknown site key {key}, using {}", site.key);
            site
        }
    }
}

/// Language ids understood by the API for this site, resolved from
/// `/api/languages` at runtime.
///
/// The Kotlin theme hard-codes legacy ids that no longer match the live API
/// (the current sites publish 22 languages on two pages), so the ids are
/// resolved by slug instead.
fn lang_slug(code: &str) -> Option<&'static str> {
    Some(match code {
        "zh" => "chinese",
        "en" => "english",
        "ja" => "japanese",
        "other" => "text-cleaned",
        "ar" => "arabic",
        "jv" => "javanese",
        "bg" => "bulgarian",
        "cs" => "czech",
        "uk" => "ukrainian",
        "sk" => "slovak",
        "eo" => "esperanto",
        "mn" => "mongolian",
        "la" => "latin",
        "ceb" => "cebuano",
        "tl" => "tagalog",
        "fi" => "finnish",
        "tr" => "turkish",
        "sr" => "serbian",
        "el" => "greek",
        "ko" => "korean",
        "ro" => "romanian",
        "pt-BR" => "portuguese-br",
        "pt" => "portuguese",
        "fr" => "french",
        "de" => "german",
        "es" => "spanish",
        "it" => "italian",
        "ru" => "russian",
        "pl" => "polish",
        "nl" => "dutch",
        "hu" => "hungarian",
        "id" => "indonesian",
        "vi" => "vietnamese",
        "th" => "thai",
        "hi" => "hindi",
        _ => return None,
    })
}

/* ------------------------------- API DTOs ------------------------------- */

#[derive(Debug, Deserialize)]
struct ResponseDto<T> {
    data: T,
    #[serde(default)]
    next_page_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ComicDto {
    slug: String,
    title: String,
    #[serde(default)]
    image_url: Option<String>,
    #[serde(default)]
    thumb_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NameDto {
    name: String,
}

#[derive(Debug, Deserialize)]
struct ComicDetailDto {
    title: String,
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    image_url: Option<String>,
    #[serde(default)]
    thumb_url: Option<String>,
    #[serde(default)]
    artists: Option<Vec<NameDto>>,
    #[serde(default)]
    authors: Option<Vec<NameDto>>,
    #[serde(default)]
    tags: Option<Vec<NameDto>>,
    #[serde(default)]
    relationships: Option<Vec<NameDto>>,
    #[serde(default)]
    groups: Option<Vec<NameDto>>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    alternative_title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    pages: Option<i64>,
    #[serde(default)]
    category: Option<NameDto>,
    #[serde(default)]
    language: Option<NameDto>,
    #[serde(default)]
    parodies: Option<Vec<NameDto>>,
    #[serde(default)]
    characters: Option<Vec<NameDto>>,
}

#[derive(Debug, Deserialize)]
struct ImagesDto {
    #[serde(default)]
    images: Vec<ImageDto>,
}

#[derive(Debug, Deserialize)]
struct ImageDto {
    page: i64,
    source_url: String,
}

/// Trimmed names joined with `, ` like the Kotlin `List<NameDto>.toNames()`.
fn names(values: &Option<Vec<NameDto>>) -> Option<String> {
    let values = values.as_ref()?;
    if values.is_empty() {
        return None;
    }
    Some(
        values
            .iter()
            .map(|value| value.name.trim())
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
            .join(", "),
    )
}

/// `manga.url` in the theme is `/en/comic/<slug>`.
fn path_for(slug: &str) -> String {
    format!("/en/comic/{slug}")
}

fn slug_from_path(path: &str) -> String {
    let path = path.trim();
    if let Some(rest) = path.split("/en/comic/").nth(1) {
        return rest.trim_matches('/').to_string();
    }
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
        .to_string()
}

pub struct HentaiHand {
    site: Site,
    client: RateLimitedAgent,
    /// Cached `/api/languages` table (`slug`, `id`).
    languages: Mutex<Option<Vec<(String, i64)>>>,
    /// Language ids for [`Site::lang`], derived once from `languages`.
    lang_ids: Mutex<Option<Vec<i64>>>,
    /// Recent `/api/comics/<slug>` bodies (`slug`, `json`, fetched-at).
    detail_cache: Mutex<Vec<(String, String, Instant)>>,
    /// Query -> resolved `(lookup uri, id)`; `None` marks a genuine miss so
    /// repeated searches for the same unknown term stay cheap.
    query_cache: Mutex<Vec<(String, Option<(&'static str, i64)>)>>,
    /// Parsed listing/search results, keyed by request path (or `search:<page>:<query>`).
    listings: TtlCache<Vec<CachedManga>>,
    /// Chapter lists keyed by manga path.
    chapters: TtlCache<Vec<CachedChapter>>,
    /// Page lists keyed by chapter/manga path.
    pages: TtlCache<Vec<String>>,
}

impl Default for HentaiHand {
    fn default() -> Self {
        let site = selected_site();
        log::info!("{NAME}: selected site {} ({})", site.key, site.url);
        // nhentai.com sits behind Cloudflare bot management, which answers
        // HTTP 403 to a browser User-Agent sent over a non-browser TLS
        // fingerprint. The theme's own OkHttp client is not affected, but our
        // HTTP stack is, so that host identifies honestly instead.
        let user_agent = if site.slug == "nhentaicom" {
            None
        } else {
            Some(USER_AGENT)
        };
        Self {
            site,
            client: build_rate_limited_ureq_agent(user_agent, None),
            languages: Mutex::new(None),
            lang_ids: Mutex::new(None),
            detail_cache: Mutex::new(Vec::new()),
            query_cache: Mutex::new(Vec::new()),
            listings: TtlCache::new(LISTING_CACHE_TTL, LISTING_CACHE_MAX),
            chapters: TtlCache::new(CHAPTER_CACHE_TTL, CHAPTER_CACHE_MAX),
            pages: TtlCache::new(PAGE_CACHE_TTL, PAGE_CACHE_MAX),
        }
    }
}

impl HentaiHand {
    fn api_get(&self, path: &str) -> Result<String> {
        let url = format!("{}{}", self.site.base(), path);
        let referer = self.site.referer();
        let headers = [("Accept", "application/json"), ("Referer", referer.as_str())];
        let mut last_error: Option<anyhow::Error> = None;
        for attempt in 1..=2u32 {
            log::debug!("{NAME}: GET {url} (attempt {attempt})");
            match self.client.fetch_text_with_headers(&url, &headers) {
                Ok(body) => return Ok(body),
                Err(error) => {
                    let retryable = !format!("{error:#}").contains("http status: 4");
                    last_error = Some(error);
                    if !retryable || attempt == 2 {
                        break;
                    }
                    std::thread::sleep(TRANSIENT_RETRY_DELAY);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("{NAME}: requesting {url}")))
            .with_context(|| format!("{}: requesting {url}", self.site.key))
    }

    fn comic_url(
        &self,
        page: i64,
        mode: &str,
        query: Option<&str>,
        include_languages: bool,
    ) -> Result<String> {
        let mut path = format!("/api/comics?page={page}");
        match mode {
            "popular" => path.push_str("&sort=popularity&order=desc&duration=all"),
            "latest" => path.push_str("&sort=uploaded_at&order=desc&duration=all"),
            _ => {
                path.push_str("&sort=uploaded_at&order=desc&duration=all");
                if let Some(query) = query.filter(|query| !query.is_empty()) {
                    if let Some((uri, id)) = self.lookup_filter_id(query) {
                        path.push_str(&format!("&{uri}%5B0%5D={id}"));
                    } else {
                        path.push_str("&q=");
                        path.push_str(&urlencoding::encode(query));
                    }
                }
            }
        }
        if include_languages {
            for (index, id) in self.resolved_lang_ids().iter().enumerate() {
                path.push_str(&format!(
                    "&languages%5B{}%5D={id}",
                    -(index as i64) - 1
                ));
            }
        }
        Ok(path)
    }

    /// Resolve a plain-text query to a tag/artist/character id (exact match
    /// first, in the theme's lookup order), mirroring the Kotlin theme so that
    /// a text search returns the same results.
    fn lookup_filter_id(&self, query: &str) -> Option<(&'static str, i64)> {
        let cache_key = query.trim().to_lowercase();
        if let Ok(cache) = self.query_cache.lock() {
            if let Some((_, cached)) = cache.iter().find(|(key, _)| *key == cache_key) {
                return *cached;
            }
        }
        let mut failed = false;
        for uri in ["tags", "artists", "characters"] {
            let path = format!("/api/{uri}?q={}", urlencoding::encode(query));
            let body = match self.api_get(&path) {
                Ok(body) => body,
                Err(error) => {
                    log::debug!("{NAME}: lookup {uri} failed: {error:#}");
                    failed = true;
                    continue;
                }
            };
            let results: ResponseDto<Vec<LookupDto>> = match serde_json::from_str(&body) {
                Ok(results) => results,
                Err(error) => {
                    log::debug!("{NAME}: lookup {uri} parse failed: {error}");
                    failed = true;
                    continue;
                }
            };
            if let Some(exact) = results
                .data
                .iter()
                .find(|item| item.name.eq_ignore_ascii_case(query.trim()))
            {
                self.store_query_lookup(&cache_key, Some((uri, exact.id)));
                return Some((uri, exact.id));
            }
        }
        // Like the upstream theme (Dec-17): cache a genuine miss, but never a
        // miss caused by a transient lookup failure (which would pin the query
        // to the less reliable plain-text `q` search).
        if !failed {
            self.store_query_lookup(&cache_key, None);
        }
        None
    }

    fn store_query_lookup(&self, key: &str, value: Option<(&'static str, i64)>) {
        let Ok(mut cache) = self.query_cache.lock() else {
            return;
        };
        cache.retain(|(cached_key, _)| cached_key != key);
        while cache.len() >= QUERY_CACHE_MAX {
            cache.remove(0);
        }
        cache.push((key.to_string(), value));
    }

    fn cached_detail_body(&self, slug: &str) -> Option<String> {
        let cache = self.detail_cache.lock().ok()?;
        cache
            .iter()
            .find(|(cached_slug, _, stored)| {
                cached_slug == slug && stored.elapsed() < DETAIL_CACHE_TTL
            })
            .map(|(_, body, _)| body.clone())
    }

    fn store_detail_body(&self, slug: &str, body: &str) {
        let Ok(mut cache) = self.detail_cache.lock() else {
            return;
        };
        cache.retain(|(cached_slug, _, stored)| {
            cached_slug != slug && stored.elapsed() < DETAIL_CACHE_TTL
        });
        while cache.len() >= DETAIL_CACHE_MAX {
            cache.remove(0);
        }
        cache.push((slug.to_string(), body.to_string(), Instant::now()));
    }

    /// Ids of the configured language, resolved from `/api/languages` (the
    /// bootstrap table is fetched once per instance and the derived id list is
    /// cached as well).
    fn resolved_lang_ids(&self) -> Vec<i64> {
        if self.site.lang == "all" {
            return Vec::new();
        }
        if let Ok(cached) = self.lang_ids.lock() {
            if let Some(ids) = cached.as_ref() {
                return ids.clone();
            }
        }
        let Some(slug) = lang_slug(&self.site.lang) else {
            log::warn!(
                "{NAME}: language {} is not published by the live site",
                self.site.lang
            );
            return Vec::new();
        };
        let mut guard = match self.languages.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.is_none() {
            *guard = Some(self.fetch_languages());
        }
        let table = guard.as_ref().map(|table| table.as_slice()).unwrap_or(&[]);
        let ids: Vec<i64> = table
            .iter()
            .filter(|(language_slug, _)| language_slug == slug)
            .map(|(_, id)| *id)
            .collect();
        if ids.is_empty() {
            log::warn!(
                "{NAME}: language {} ({slug}) is not available on {}",
                self.site.lang,
                self.site.base()
            );
        }
        if let Ok(mut cached) = self.lang_ids.lock() {
            *cached = Some(ids.clone());
        }
        ids
    }

    fn fetch_languages(&self) -> Vec<(String, i64)> {
        let mut table: Vec<(String, i64)> = Vec::new();
        let mut page = 1;
        while page <= 10 {
            let path = format!("/api/languages?page={page}");
            let body = match self.api_get(&path) {
                Ok(body) => body,
                Err(error) => {
                    log::warn!("{NAME}: fetching languages failed: {error:#}");
                    break;
                }
            };
            let response: ResponseDto<Vec<LanguageDto>> = match serde_json::from_str(&body) {
                Ok(response) => response,
                Err(error) => {
                    log::warn!("{NAME}: parsing languages failed: {error}");
                    break;
                }
            };
            table.extend(
                response
                    .data
                    .into_iter()
                    .map(|language| (language.slug, language.id)),
            );
            if response.next_page_url.is_none() {
                break;
            }
            page += 1;
        }
        table
    }

    fn parse_listing(&self, body: &str) -> Result<Vec<MangaInfo>> {
        let response: ResponseDto<Vec<ComicDto>> = serde_json::from_str(body)
            .context("parsing HentaiHand comics response")?;
        Ok(response
            .data
            .into_iter()
            .map(|comic| MangaInfo {
                source_id: self.site.id,
                title: comic.title,
                author: Vec::new(),
                genre: Vec::new(),
                status: None,
                description: None,
                path: path_for(&comic.slug),
                cover_url: comic
                    .image_url
                    .or(comic.thumb_url)
                    .unwrap_or_default(),
            })
            .collect())
    }

    fn detail(&self, path: &str) -> Result<ComicDetailDto> {
        let slug = slug_from_path(path);
        let body = match self.cached_detail_body(&slug) {
            Some(body) => {
                log::debug!("{NAME}: detail {slug} (cache hit)");
                body
            }
            None => {
                let body = self.api_get(&format!("/api/comics/{slug}"))?;
                self.store_detail_body(&slug, &body);
                body
            }
        };
        serde_json::from_str(&body).with_context(|| format!("{NAME}: parsing details for {slug}"))
    }
}

#[derive(Debug, Deserialize)]
struct LookupDto {
    id: i64,
    name: String,
}

#[derive(Debug, Deserialize)]
struct LanguageDto {
    id: i64,
    slug: String,
}

impl Extension for HentaiHand {
    fn get_source_info(&self) -> SourceInfo {
        let icon: &'static str = Box::leak(self.site.icon().into_boxed_str());
        let languages = if self.site.lang == "all" {
            Lang::All
        } else {
            Lang::Single(self.site.lang.clone())
        };
        SourceInfo {
            id: self.site.id,
            name: self.site.name.clone(),
            url: self.site.url.clone(),
            version: VERSION,
            icon,
            languages,
            nsfw: self.site.nsfw,
        }
    }

    fn get_popular_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        let page = page.max(1);
        let path = self.comic_url(page, "popular", None, true)?;
        let cache_key = format!("list:{path}");
        if let Some(cached) = self.listings.get(&cache_key) {
            log::debug!("{NAME}: popular page {page} (cache hit)");
            return Ok(cached.iter().map(|manga| manga.to_info(self.site.id)).collect());
        }
        let results = self.parse_listing(&self.api_get(&path)?)?;
        if !results.is_empty() {
            self.listings.insert(&cache_key, results.iter().map(CachedManga::from_info).collect());
        }
        Ok(results)
    }

    fn get_latest_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        let page = page.max(1);
        let path = self.comic_url(page, "latest", None, true)?;
        let cache_key = format!("list:{path}");
        if let Some(cached) = self.listings.get(&cache_key) {
            log::debug!("{NAME}: latest page {page} (cache hit)");
            return Ok(cached.iter().map(|manga| manga.to_info(self.site.id)).collect());
        }
        let results = self.parse_listing(&self.api_get(&path)?)?;
        if !results.is_empty() {
            self.listings.insert(&cache_key, results.iter().map(CachedManga::from_info).collect());
        }
        Ok(results)
    }

    fn search_manga(
        &self,
        page: i64,
        query: Option<String>,
        _filters: Option<Vec<Input>>,
    ) -> Result<Vec<MangaInfo>> {
        let page = page.max(1);
        let query = query.unwrap_or_default();
        let query = query.trim();
        let cache_key = format!("search:{page}:{query}");
        if let Some(cached) = self.listings.get(&cache_key) {
            log::debug!("{NAME}: search {query:?} page {page} (cache hit)");
            return Ok(cached.iter().map(|manga| manga.to_info(self.site.id)).collect());
        }
        let path = self.comic_url(page, "search", Some(query), true)?;
        let mut results = self.parse_listing(&self.api_get(&path)?)?;
        if results.is_empty() && !self.resolved_lang_ids().is_empty() {
            // A language-filtered search can legitimately be empty when the
            // site has no match in that language; fall back to a search across
            // every language so the source still returns real results.
            let fallback = self.comic_url(page, "search", Some(query), false)?;
            if fallback != path {
                log::debug!("{NAME}: no match for {query:?} in {}, retrying unfiltered", self.site.lang);
                results = self.parse_listing(&self.api_get(&fallback)?)?;
            }
        }
        self.listings.insert(&cache_key, results.iter().map(CachedManga::from_info).collect());
        Ok(results)
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let slug = slug_from_path(&path);
        let comic = self.detail(&path)?;
        let status = match comic.status.as_deref() {
            Some("ongoing") | Some("onhold") => Some("Ongoing".to_string()),
            Some("complete") | Some("canceled") => Some("Completed".to_string()),
            _ => Some("Completed".to_string()),
        };
        let author = names(&comic.authors)
            .or_else(|| names(&comic.artists))
            .map(|value| value.split(", ").map(str::to_string).collect())
            .unwrap_or_default();
        let mut genre: Vec<String> = Vec::new();
        for group in [&comic.tags, &comic.relationships] {
            if let Some(values) = group {
                for value in values {
                    let name = value.name.trim();
                    if !name.is_empty() {
                        genre.push(name.to_string());
                    }
                }
            }
        }
        let mut description_parts: Vec<String> = Vec::new();
        let mut push = |label: &str, value: Option<String>| {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                description_parts.push(format!("{label}: {value}"));
            }
        };
        push("Alternative Title", comic.alternative_title.clone());
        push("Groups", names(&comic.groups));
        push("Description", comic.description.clone());
        push("Pages", comic.pages.map(|pages| pages.to_string()));
        push("Category", comic.category.as_ref().map(|value| value.name.clone()));
        push("Language", comic.language.as_ref().map(|value| value.name.clone()));
        push("Parodies", names(&comic.parodies));
        push("Characters", names(&comic.characters));

        Ok(MangaInfo {
            source_id: self.site.id,
            title: comic.title,
            author,
            genre,
            status,
            description: if description_parts.is_empty() {
                None
            } else {
                Some(description_parts.join("\n\n"))
            },
            path: path_for(&slug),
            cover_url: comic.image_url.or(comic.thumb_url).unwrap_or_default(),
        })
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        if let Some(cached) = self.chapters.get(&path) {
            log::debug!("{NAME}: chapters {path} (cache hit)");
            return Ok(cached.iter().map(|chapter| chapter.to_info(self.site.id)).collect());
        }
        // The theme's `chapters = false`: details and the single chapter come
        // from the same endpoint (`/api/comics/<slug>`).
        let comic = self.detail(&path)?;
        let slug = comic.slug.unwrap_or_else(|| slug_from_path(&path));
        let chapters = vec![ChapterInfo {
            source_id: self.site.id,
            title: "Chapter".to_string(),
            path: slug,
            number: 1.0,
            scanlator: None,
            uploaded: 0,
        }];
        self.chapters.insert(&path, chapters.iter().map(CachedChapter::from_info).collect());
        Ok(chapters)
    }

    fn get_pages(&self, path: String) -> Result<Vec<String>> {
        if let Some(cached) = self.pages.get(&path) {
            log::debug!("{NAME}: pages {path} (cache hit)");
            return Ok(cached);
        }
        let slug = slug_from_path(&path);
        let body = self.api_get(&format!("/api/comics/{slug}/images"))?;
        let response: ImagesDto =
            serde_json::from_str(&body).with_context(|| format!("{NAME}: parsing pages for {slug}"))?;
        let mut images = response.images;
        images.sort_by_key(|image| image.page);
        let pages: Vec<String> = images
            .into_iter()
            .map(|image| image.source_url)
            .filter(|url| !url.is_empty())
            .collect();
        if pages.is_empty() {
            return Err(anyhow!("{NAME}: no pages found for {slug}"));
        }
        self.pages.insert(&path, pages.clone());
        Ok(pages)
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        let referer = self.site.referer();
        let mut last_error: Option<anyhow::Error> = None;
        for attempt in 1..=2u32 {
            let result = if attempt == 1 {
                self.client
                    .fetch_image_with_headers(&url, Some(&referer), &[])
            } else {
                self.client.fetch_image_with_headers(&url, None, &[])
            };
            match result {
                Ok(bytes) => return Ok(bytes),
                Err(error) => {
                    log::debug!("{NAME}: image attempt {attempt} failed for {url}: {error:#}");
                    last_error = Some(error);
                    if attempt < 2 {
                        std::thread::sleep(IMAGE_RETRY_DELAY);
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("{NAME}: no image bytes returned")))
            .with_context(|| format!("downloading {url}"))
    }
}
