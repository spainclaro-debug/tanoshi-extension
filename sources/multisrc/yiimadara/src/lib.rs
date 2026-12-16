//! **YiiMadara multisrc** — one Rust plugin covering every Keiyoushi
//! `lib-multisrc/yiimadara` source (7 modules / 12 sources).
//!
//! Yii2 sites that copy Madara's markup:
//!
//! | operation | endpoint |
//! |---|---|
//! | popular | `GET /{directory}/page-or-{n}/?orderby=trending` (or `/hot-manga`) |
//! | latest | `GET /{directory}/{page}` with no `orderby` |
//! | search | `GET /search?{param}={query}&page={n}` |
//! | details | `GET /{manga_path}/{slug}` — `.post-title h1`, `.post-content_item` |
//! | chapters | `ul.row-content-chapter li` |
//! | pages | `.read-content img` |
//!
//! Per-site path/pagination/raw behaviour lives in `sites.json`; the installed
//! plugin file name selects the site. Raw entries are filtered per source
//! language exactly like the original (`en` hides raws, `ko` shows only raws).

use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use scraper::Html;
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod parse;

mod cache;

extension_utils::export_extension!(register, YiiMadara, NAME);

const NAME: &str = "YiiMadara";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";

#[derive(Clone, Debug, Deserialize)]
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
    /// Detail URL segment (`manga` by default).
    #[serde(default = "default_manga_path")]
    pub manga_path: String,
    /// Catalog route; `None` when the site has no directory page.
    #[serde(default)]
    pub directory_path: Option<String>,
    /// Paginate as `/{path}/page/{n}` instead of `/{path}/{n}`.
    #[serde(default)]
    pub page_segment: bool,
    /// Only the directory paginates with `/page/{n}` (`MangaDNA`).
    #[serde(default)]
    pub directory_paginated: bool,
    #[serde(default)]
    pub trailing_slash: bool,
    #[serde(default = "default_search_param")]
    pub search_param: String,
    #[serde(default)]
    pub completed_path: Option<String>,
    #[serde(default)]
    pub raw_path: Option<String>,
    /// `SHOW` / `HIDE` / `ONLY`; derived from the language when absent.
    #[serde(default)]
    pub raw_entries: Option<String>,
    /// `directory` (default) or `hot_manga`.
    #[serde(default = "default_popular_mode")]
    pub popular_mode: String,
    /// `page` when latest paginates as `/page/{n}`.
    #[serde(default)]
    pub latest_path: Option<String>,
}

fn default_lang() -> String {
    "all".to_string()
}
fn default_manga_path() -> String {
    "manga".to_string()
}
fn default_search_param() -> String {
    "q".to_string()
}
fn default_popular_mode() -> String {
    "directory".to_string()
}

impl Default for Site {
    fn default() -> Self {
        Self {
            key: String::new(),
            name: String::new(),
            url: String::new(),
            id: 0,
            lang: default_lang(),
            nsfw: false,
            icon: None,
            manga_path: default_manga_path(),
            directory_path: Some("manga".to_string()),
            page_segment: false,
            directory_paginated: false,
            trailing_slash: false,
            search_param: default_search_param(),
            completed_path: Some("completed".to_string()),
            raw_path: None,
            raw_entries: None,
            popular_mode: default_popular_mode(),
            latest_path: None,
        }
    }
}

impl Site {
    fn base(&self) -> String {
        self.url.trim_end_matches('/').to_string()
    }

    fn icon(&self) -> String {
        self.icon
            .clone()
            .unwrap_or_else(|| format!("{}/favicon.ico", self.base()))
    }

    fn raw_entries(&self) -> String {
        if let Some(entries) = &self.raw_entries {
            return entries.clone();
        }
        match self.lang.as_str() {
            "en" => "HIDE".to_string(),
            "ko" => "ONLY".to_string(),
            _ => "SHOW".to_string(),
        }
    }

    /// Reader path used for one listing page.
    fn list_url(&self, path: &str, page: i64) -> String {
        let path = path.trim_matches('/');
        if self.directory_paginated && Some(path) == self.directory_path.as_deref() {
            return format!("{}/{}/page/{}", self.base(), path, page.max(1));
        }
        let mut url = format!("{}/{}", self.base(), path);
        if self.page_segment {
            url.push_str("/page");
        }
        url.push_str(&format!("/{}", page.max(1)));
        if self.trailing_slash {
            url.push('/');
        }
        url
    }

    fn detail_url(&self, path: &str) -> String {
        let path = path.trim();
        let mut url = if path.starts_with("http") {
            path.to_string()
        } else {
            format!("{}/{}", self.base(), parse::site_relative(&self.base(), path))
        };
        if self.trailing_slash && !url.ends_with('/') {
            url.push('/');
        }
        url
    }
}

static SITES: OnceLock<Vec<Site>> = OnceLock::new();

fn sites() -> &'static [Site] {
    SITES.get_or_init(|| {
        let mut sites: Vec<Site> = serde_json::from_str(include_str!("../sites.json"))
            .expect("embedded sites.json must be valid");
        // serde defaults for the optional catalog/raw paths: absent key means
        // "not supported", hence deserialize through Value-aware defaults.
        let raw: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../sites.json")).unwrap_or_default();
        for (site, value) in sites.iter_mut().zip(raw.iter()) {
            if value.get("directory_path").is_none() {
                site.directory_path = None;
            }
            if value.get("completed_path").is_none() {
                site.completed_path = None;
            }
            if value.get("raw_path").is_none() {
                site.raw_path = None;
            }
        }
        sites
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
    if stem.is_empty() {
        None
    } else {
        Some(stem.to_string())
    }
}

fn process_args() -> Vec<String> {
    if let Ok(bytes) = std::fs::read("/proc/self/cmdline") {
        return bytes
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect();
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
    if let Ok(key) = std::env::var("TANOSHI_MULTISRC_SITE")
        && !key.trim().is_empty()
    {
        return Some(key.trim().to_string());
    }
    let args = process_args();
    if let Some(path) = args
        .iter()
        .position(|arg| arg == "--plugin")
        .and_then(|index| args.get(index + 1))
        && let Some(key) = key_from_path(path)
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

pub struct YiiMadara {
    site: Site,
    client: RateLimitedAgent,
    cache: cache::PerfCache,
}

impl Default for YiiMadara {
    fn default() -> Self {
        let site = selected_site();
        log::info!("{NAME}: selected site {} ({})", site.key, site.url);
        Self {
            site,
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), None),
            cache: cache::PerfCache::new(),
        }
    }
}

impl YiiMadara {
    fn get_page(&self, url: &str) -> Result<Html> {
        log::debug!("{NAME}: GET {url}");
        let body = self
            .client
            .fetch_text_with_headers(url, &[("Referer", &self.site.base())])
            .with_context(|| format!("{}: requesting {url}", self.site.key))?;
        Ok(Html::parse_document(&body))
    }

    fn directory_page(&self, page: i64, order: Option<&str>) -> Result<Vec<MangaInfo>> {
        let path = self
            .site
            .directory_path
            .clone()
            .ok_or_else(|| anyhow!("{}: no directory path", self.site.key))?;
        let mut url = self.site.list_url(&path, page);
        if let Some(order) = order {
            url.push_str(&format!("?orderby={order}"));
        }
        Ok(self.listing_or_empty(
            &url,
            Some(path.as_str()) == self.site.raw_path.as_deref(),
        ))
    }

    /// Listing fetch that degrades to an empty page instead of failing the
    /// whole source when one listing route is unreachable.
    fn listing_or_empty(&self, url: &str, raw_listing: bool) -> Vec<MangaInfo> {
        match self.get_page(url) {
            Ok(document) => parse::listing(&self.site, &document, raw_listing),
            Err(error) => {
                log::warn!("{NAME}: listing failed for {}: {error:#}", self.site.key);
                Vec::new()
            }
        }
    }
}

impl Extension for YiiMadara {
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
            url: self.site.base(),
            version: VERSION,
            icon,
            languages,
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
            if self.site.popular_mode == "hot_manga" {
                let url = format!("{}/hot-manga?page={}", self.site.base(), page.max(1));
                return Ok(self.listing_or_empty(&url, false));
            }
            self.directory_page(page, Some("trending"))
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
            if self.site.latest_path.as_deref() == Some("page") {
                let url = self.site.list_url("page", page);
                return Ok(self.listing_or_empty(&url, false));
            }
            self.directory_page(page, None)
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
            let query = query.trim();
            if query.is_empty() {
                return self.directory_page(page, None);
            }
            let slash = if self.site.trailing_slash { "/" } else { "" };
            let url = format!(
                "{}/search{slash}?{}={}&page={}",
                self.site.base(),
                urlencoding::encode(&self.site.search_param),
                urlencoding::encode(&query.replace('\'', "’")),
                page.max(1)
            );
            Ok(self.listing_or_empty(&url, false))
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let url = self.site.detail_url(&path);
        let document = self.get_page(&url)?;
        Ok(parse::manga_detail(&self.site, &document, &path))
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let __key = format!("chapters:{}", path.trim());
        if let Some(__cached) = self.cache.get_chapter::<Vec<ChapterInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<ChapterInfo>> = (move || -> Result<Vec<ChapterInfo>> {
            let url = self.site.detail_url(&path);
            let document = self.get_page(&url)?;
            let chapters = parse::chapters(&self.site, &document);
            if chapters.is_empty() {
                return Err(anyhow!("{}: no chapters found at {url}", self.site.key));
            }
            Ok(chapters)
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
            let url = self.site.detail_url(&path);
            let document = self.get_page(&url)?;
            let pages = parse::pages(&document);
            if pages.is_empty() {
                return Err(anyhow!("{}: no page images found at {url}", self.site.key));
            }
            Ok(pages)
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_chapter(&__key, __ref);
        }
        __value
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        // Bounded retries with a small backoff: image CDNs of these sites are
        // flaky (connection resets / 404s for live files), so retry the plain
        // request and then once without a Referer before giving up.
        let referer = self.site.base();
        let mut last_error: Option<anyhow::Error> = None;
        for attempt in 1..=3u32 {
            let result = if attempt == 1 {
                self.client.fetch_image_with_headers(&url, Some(&referer), &[])
            } else {
                self.client.fetch_image_with_headers(&url, None, &[])
            };
            match result {
                Ok(bytes) => return Ok(bytes),
                Err(error) => {
                    log::debug!("{NAME}: image attempt {attempt} failed for {url}: {error:#}");
                    last_error = Some(error);
                    if attempt < 3 {
                        std::thread::sleep(std::time::Duration::from_millis(500));
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("{NAME}: no image bytes returned")))
            .with_context(|| format!("downloading {url}"))
    }
}
