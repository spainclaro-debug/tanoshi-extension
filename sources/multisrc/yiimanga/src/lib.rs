//! **Yiimanga multisrc** — one Rust plugin covering every Keiyoushi
//! `lib-multisrc/yiimanga` source (12 modules).
//!
//! | operation | endpoint |
//! |---|---|
//! | popular | `GET /{popular_path}/page/{n}/?order=views` (or latest) |
//! | latest | `GET /page/{n}/` — `.latest-list .latest-item` cards |
//! | search | `GET /search/?{param}={query}&page={n}` |
//! | details | `GET /{manga_path}/{slug}/` — `h1.main-info-title` |
//! | chapters | `ul.chapter-list li` (`.row-content-chapter`, `.list-items` fallbacks) |
//! | pages | `.reading-content img` / `.read-content img` |
//!
//! Per-site differences (`manga_path`, `popular_path`, `search_param` and the
//! `homepage_items` popular variant) live in `sites.json`; the installed plugin
//! file name selects the site.

use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use scraper::Html;
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod parse;

mod cache;

extension_utils::export_extension!(register, Yiimanga, NAME);

const NAME: &str = "Yiimanga";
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
    /// Detail URL segment (`manga`, `comic`, `webtoon`, `read`, ...).
    pub manga_path: String,
    /// Catalog route for popular listings, when the site has one.
    #[serde(default)]
    pub popular_path: Option<String>,
    /// `catalog` (default) or `homepage_items`.
    #[serde(default = "default_popular_mode")]
    pub popular_mode: String,
    /// Search query parameter (`s` by default, `q` on several sites).
    #[serde(default = "default_search_param")]
    pub search_param: String,
}

fn default_lang() -> String {
    "en".to_string()
}
fn default_popular_mode() -> String {
    "catalog".to_string()
}
fn default_search_param() -> String {
    "s".to_string()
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

pub struct Yiimanga {
    site: Site,
    client: RateLimitedAgent,
    cache: cache::PerfCache,
}

impl Default for Yiimanga {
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

impl Yiimanga {
    fn get_page(&self, url: &str) -> Result<Html> {
        log::debug!("{NAME}: GET {url}");
        let body = self
            .client
            .fetch_text_with_headers(url, &[("Referer", &self.site.base())])
            .with_context(|| format!("{}: requesting {url}", self.site.key))?;
        Ok(Html::parse_document(&body))
    }

    fn latest_page(&self, page: i64) -> Result<Vec<MangaInfo>> {
        let url = format!("{}/page/{}/", self.site.base(), page.max(1));
        Ok(self.listing_or_empty(&url))
    }

    /// Listing fetch that degrades to an empty page instead of failing the
    /// whole source when one listing route is unreachable.
    fn listing_or_empty(&self, url: &str) -> Vec<MangaInfo> {
        match self.get_page(url) {
            Ok(document) => parse::listing(&self.site, &document),
            Err(error) => {
                log::warn!("{NAME}: listing failed for {}: {error:#}", self.site.key);
                Vec::new()
            }
        }
    }
}

impl Extension for Yiimanga {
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
            if self.site.popular_mode == "homepage_items" {
                let document = self.get_page(&format!("{}/", self.site.base()))?;
                return Ok(parse::homepage_items(&self.site, &document));
            }
            match &self.site.popular_path {
                Some(path) => {
                    let url = format!(
                        "{}/{}/page/{}/?order=views",
                        self.site.base(),
                        path.trim_matches('/'),
                        page.max(1)
                    );
                    Ok(self.listing_or_empty(&url))
                }
                None => self.latest_page(page),
            }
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
            self.latest_page(page)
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
                return self.latest_page(page);
            }
            let url = format!(
                "{}/search/?{}={}&page={}",
                self.site.base(),
                urlencoding::encode(&self.site.search_param),
                urlencoding::encode(query),
                page.max(1)
            );
            Ok(self.listing_or_empty(&url))
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let url = parse::absolute(&self.site.base(), &path);
        let url = if url.ends_with('/') {
            url
        } else {
            format!("{url}/")
        };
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
            let url = parse::absolute(&self.site.base(), &path);
            let url = if url.ends_with('/') {
                url
            } else {
                format!("{url}/")
            };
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
            let url = parse::absolute(&self.site.base(), &path);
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
