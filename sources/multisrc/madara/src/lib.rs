//! **Madara multisrc** — one Rust plugin that covers every WordPress-Madara
//! source from Keiyoushi (`lib-multisrc/madara`, ~240 site/source entries).
//!
//! A Tanoshi plugin registers a single source, so this binary is published once
//! per site in the extension catalog: every catalog entry points at the same
//! `.so` and the installed file name selects the site configuration embedded in
//! [`sites.json`](../sites.json). The server starts an extension worker with
//! `--plugin <path>`; the plugin therefore reads its own file name
//! (`lib<key>.so` / `<key>.so`) and looks the key up in the embedded table.
//!
//! Behaviour per site (verified against live Madara installs):
//! - archive listings come either from `wp-admin/admin-ajax.php`
//!   (`action=madara_load_more`) or, for `MadaraNoAjax` sites, from the
//!   `/{mangaSubString}/` HTML archive;
//! - chapter lists are inline on the detail page, or fetched from
//!   `<detail>/ajax/chapters/` (MangaAjax), `action=manga_get_chapters`
//!   (AdminAjax) or the paginated ajax endpoint (MangaAjaxPaginated);
//! - reading pages are `div.reading-content img` and are downloaded with a
//!   site `Referer` (retried a few times for flaky CDNs).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use scraper::Html;
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod parse;

extension_utils::export_extension!(register, Madara, NAME);

const NAME: &str = "Madara";
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Archive page size. Verified live that the theme's ajax endpoint accepts 50
/// items (`posts_per_page=50` returned 50 cards on multiple sites, same request
/// shape as 25); sites that cap it simply return fewer items.
const PAGE_SIZE: i64 = 50;
/// Detail/chapter HTML reuse: `get_manga_detail` and `get_chapters` both load the
/// same series page, and a reader may re-open a chapter. Small bounded cache.
const PAGE_CACHE_TTL: Duration = Duration::from_secs(120);
const PAGE_CACHE_MAX: usize = 32;
/// Bounded TTL cache for search / popular / latest listing responses, keyed by
/// (mode, page, query) so repeated searches and refreshes are instant.
const LISTING_CACHE_TTL: Duration = Duration::from_secs(90);
const LISTING_CACHE_MAX: usize = 32;
/// Bounded TTL cache of parsed chapter lists per manga path.
const CHAPTER_CACHE_TTL: Duration = Duration::from_secs(120);
const CHAPTER_CACHE_MAX: usize = 32;
/// Bounded TTL cache of chapter page lists per chapter path.
const PAGES_CACHE_TTL: Duration = Duration::from_secs(120);
const PAGES_CACHE_MAX: usize = 32;
/// Pages fetched concurrently per batch when collecting a paginated chapter list.
const PAGINATED_BATCH: i64 = 4;
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";

/// One site/source configuration from the embedded `sites.json`.
#[derive(Clone, Debug, Deserialize)]
pub struct Site {
    /// Catalog/plugin key, e.g. `madara-toonily`.
    pub key: String,
    /// Display name shown by the server, e.g. `Toonily`.
    pub name: String,
    /// Site root, no trailing slash, e.g. `https://toonily.com`.
    pub url: String,
    /// Keiyoushi numeric source id (unique across plugins).
    pub id: i64,
    /// Keiyoushi language code (`en`, `es`, `all`, …).
    #[serde(default = "default_string_en")]
    pub lang: String,
    #[serde(default)]
    pub nsfw: bool,
    #[serde(default)]
    pub icon: Option<String>,
    /// Madara `mangaSubString` (`manga` by default).
    #[serde(default = "default_sub")]
    pub sub: String,
    /// `ajax` (default) or `html` (`MadaraNoAjax` sites).
    #[serde(default = "default_listing")]
    pub listing: String,
    /// `inline` (default), `ajax`, `admin` or `ajax_paginated`.
    #[serde(default = "default_chapters")]
    pub chapters: String,
    /// Query parameter of the paginated chapter ajax endpoint (`t` by default,
    /// MadaraDex-style sites override it).
    #[serde(default = "default_ajax_param")]
    pub ajax_param: String,
    /// Optional per-site CSS overrides for the theme's default selectors.
    #[serde(default)]
    pub archive_selector: Option<String>,
    #[serde(default)]
    pub archive_link: Option<String>,
    #[serde(default)]
    pub title_selector: Option<String>,
    #[serde(default)]
    pub author_selector: Option<String>,
    #[serde(default)]
    pub genre_selector: Option<String>,
    #[serde(default)]
    pub status_selector: Option<String>,
    #[serde(default)]
    pub description_selector: Option<String>,
    #[serde(default)]
    pub cover_selector: Option<String>,
    #[serde(default)]
    pub chapter_selector: Option<String>,
    #[serde(default)]
    pub pages_selector: Option<String>,
    /// Optional raw `Cookie` header sent with every request (some sites gate the
    /// theme markup behind a preference cookie, e.g. `mtp_view=classic`).
    #[serde(default)]
    pub cookies: Option<String>,
    /// Madara ajax `template` form value; a few sites override the theme's
    /// `madara-core/content/content-archive` (e.g. `wp-manga/content/content-archive`).
    #[serde(default = "default_ajax_template")]
    pub ajax_template: String,
}

fn default_string_en() -> String {
    "en".to_string()
}
fn default_sub() -> String {
    "manga".to_string()
}
fn default_listing() -> String {
    "ajax".to_string()
}
fn default_chapters() -> String {
    "inline".to_string()
}
fn default_ajax_param() -> String {
    "t".to_string()
}
fn default_ajax_template() -> String {
    "madara-core/content/content-archive".to_string()
}

impl Site {
    fn referer(&self) -> String {
        format!("{}/", self.url.trim_end_matches('/'))
    }

    fn base(&self) -> String {
        self.url.trim_end_matches('/').to_string()
    }

    fn detail_url(&self, slug: &str) -> String {
        format!("{}/{}/{}/", self.base(), self.sub, slug)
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

/// Key of the installed plugin, from the env var tests use or the process
/// arguments (`--plugin <path>` in the server's worker, argv[1] in the harness).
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
/// read the kernel command line directly and fall back to `dladdr` on our own
/// code (which yields the loaded library path, including its symlink name).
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
    log::debug!("{NAME}: process arguments: {args:?}");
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

/// One cached HTML body, keyed by URL (or listing cache key).
struct CachedPage {
    fetched: Instant,
    body: String,
}

/// Cached chapter entry (`ChapterInfo` is not `Clone` in tanoshi-lib 0.38).
struct CachedChapter {
    title: String,
    path: String,
    number: f64,
    scanlator: Option<String>,
    uploaded: i64,
}

struct CachedChapters {
    fetched: Instant,
    chapters: Vec<CachedChapter>,
}

struct CachedPages {
    fetched: Instant,
    pages: Vec<String>,
}

pub struct Madara {
    site: Site,
    client: RateLimitedAgent,
    page_cache: Mutex<HashMap<String, CachedPage>>,
    listing_cache: Mutex<HashMap<String, CachedPage>>,
    chapters_cache: Mutex<HashMap<String, CachedChapters>>,
    pages_cache: Mutex<HashMap<String, CachedPages>>,
}

impl Default for Madara {
    fn default() -> Self {
        let site = selected_site();
        log::info!("{NAME}: selected site {} ({})", site.key, site.url);
        Self {
            site,
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), None),
            page_cache: Mutex::new(HashMap::new()),
            listing_cache: Mutex::new(HashMap::new()),
            chapters_cache: Mutex::new(HashMap::new()),
            pages_cache: Mutex::new(HashMap::new()),
        }
    }
}

/// Remove the oldest entries until the map has room for one more.
fn evict_oldest<V>(map: &mut HashMap<String, V>, max: usize, at: impl Fn(&V) -> Instant) {
    while map.len() >= max {
        let Some(oldest) = map.iter().min_by_key(|(_, value)| at(value)).map(|(key, _)| key.clone())
        else {
            break;
        };
        map.remove(&oldest);
    }
}

impl Madara {
    /// Request headers for XHR calls, including the site's optional Cookie.
    fn xhr_headers(&self) -> Vec<(&'static str, String)> {
        let mut headers = vec![
            ("X-Requested-With", "XMLHttpRequest".to_string()),
            ("Referer", self.site.referer()),
        ];
        if let Some(cookies) = &self.site.cookies {
            headers.push(("Cookie", cookies.clone()));
        }
        headers
    }

    /// Plain GET headers (Referer + optional Cookie).
    fn page_headers(&self) -> Vec<(&'static str, String)> {
        let mut headers = vec![("Referer", self.site.referer())];
        if let Some(cookies) = &self.site.cookies {
            headers.push(("Cookie", cookies.clone()));
        }
        headers
    }

    fn borrowed<'a>(headers: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
        headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect()
    }

    fn get_text(&self, url: &str) -> Result<String> {
        log::debug!("{NAME}: GET {url}");
        let headers = self.page_headers();
        let borrowed = Self::borrowed(&headers);
        self.client
            .fetch_text_with_headers(url, &borrowed)
            .with_context(|| format!("{}: requesting {url}", self.site.key))
    }

    /// Detail/chapter page fetch with a bounded in-worker HTML cache.
    ///
    /// `get_manga_detail` and `get_chapters` both request the same series page,
    /// so this halves the requests of a typical detail+chapters flow.
    fn get_cached_page(&self, url: &str) -> Result<Html> {
        if let Ok(cache) = self.page_cache.lock() {
            if let Some(entry) = cache.get(url) {
                if entry.fetched.elapsed() < PAGE_CACHE_TTL {
                    log::debug!("{NAME}: cache hit for {url}");
                    return Ok(Html::parse_document(&entry.body));
                }
            }
        }
        let headers = self.page_headers();
        let borrowed = Self::borrowed(&headers);
        let body = self
            .client
            .fetch_text_with_headers(url, &borrowed)
            .with_context(|| format!("{}: requesting {url}", self.site.key))?;
        if let Ok(mut cache) = self.page_cache.lock() {
            cache.remove(url);
            if cache.len() >= PAGE_CACHE_MAX {
                if let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, entry)| entry.fetched)
                    .map(|(key, _)| key.clone())
                {
                    cache.remove(&oldest);
                }
            }
            cache.insert(
                url.to_string(),
                CachedPage {
                    fetched: Instant::now(),
                    body: body.clone(),
                },
            );
        }
        Ok(Html::parse_document(&body))
    }

    fn post_text(&self, url: &str, form: &[(&str, &str)]) -> Result<String> {
        log::debug!("{NAME}: POST {url}");
        let headers = self.xhr_headers();
        let borrowed = Self::borrowed(&headers);
        let (body, _cookies) = self
            .client
            .post_form_with_headers(url, form, &borrowed)
            .with_context(|| format!("{}: requesting {url}", self.site.key))?;
        Ok(body)
    }

    fn post(&self, url: &str, form: &[(&str, &str)]) -> Result<Html> {
        Ok(Html::parse_document(&self.post_text(url, form)?))
    }

    /// POST a form and parse the JSON `data.html` chapter list returned by the
    /// theme's `wp-manga-get-chapters` endpoint (ChapterMode.AdminAjaxGetChapters).
    fn post_admin_get_chapters(&self, url: &str, manga_id: i64) -> Result<Html> {
        let headers = self.xhr_headers();
        let borrowed = Self::borrowed(&headers);
        let id = manga_id.to_string();
        let form = [
            ("action", "wp-manga-get-chapters"),
            ("manga_id", id.as_str()),
            ("offset", "0"),
        ];
        let (body, _cookies) = self
            .client
            .post_form_with_headers(url, &form, &borrowed)
            .with_context(|| format!("{}: requesting {url}", self.site.key))?;
        let value: serde_json::Value = serde_json::from_str(&body)
            .with_context(|| format!("{}: decoding chapter JSON from {url}", self.site.key))?;
        let html = value
            .get("data")
            .and_then(|data| data.get("html"))
            .and_then(|html| html.as_str())
            .unwrap_or_default();
        Ok(Html::parse_document(html))
    }

    /// Cache key for a listing page: mode, page and normalized query.
    fn listing_key(page: i64, mode: &str, query: &str) -> String {
        format!("{mode}|{page}|{}", query.trim().to_lowercase())
    }

    /// One archive page: either the theme's admin-ajax endpoint or the HTML
    /// archive used by `MadaraNoAjax` sites. Responses are cached for a short TTL
    /// keyed by (mode, page, query), so repeated searches and refreshes are instant.
    fn archive(&self, page: i64, mode: &str, query: &str) -> Result<Vec<MangaInfo>> {
        let page = page.max(1);
        let key = Self::listing_key(page, mode, query);
        if let Ok(cache) = self.listing_cache.lock() {
            if let Some(entry) = cache.get(&key) {
                if entry.fetched.elapsed() < LISTING_CACHE_TTL {
                    log::debug!("{NAME}: listing cache hit {key}");
                    let document = Html::parse_document(&entry.body);
                    return Ok(parse::archive_items(&self.site, &document));
                }
            }
        }

        let body = if self.site.listing == "html" {
            let body = self.archive_html_body(page, mode, query)?;
            let document = Html::parse_document(&body);
            if page == 1 && parse::archive_items(&self.site, &document).is_empty() {
                log::debug!("{NAME}: empty HTML archive for {}, retrying ajax", self.site.key);
                self.archive_ajax_body(page, mode, query)?
            } else {
                body
            }
        } else {
            let body = self.archive_ajax_body(page, mode, query)?;
            let document = Html::parse_document(&body);
            if parse::archive_items(&self.site, &document).is_empty() {
                log::debug!("{NAME}: empty ajax archive for {}, retrying HTML", self.site.key);
                self.archive_html_body(page, mode, query)?
            } else {
                body
            }
        };

        if let Ok(mut cache) = self.listing_cache.lock() {
            cache.remove(&key);
            evict_oldest(&mut cache, LISTING_CACHE_MAX, |entry| entry.fetched);
            cache.insert(
                key,
                CachedPage {
                    fetched: Instant::now(),
                    body: body.clone(),
                },
            );
        }
        let document = Html::parse_document(&body);
        Ok(parse::archive_items(&self.site, &document))
    }

    /// Raw body of one ajax archive page.
    fn archive_ajax_body(&self, page: i64, mode: &str, query: &str) -> Result<String> {
        let page = page.max(1);
        let template = self.site.ajax_template.as_str();
        let mut form: Vec<(&str, String)> = vec![
            ("action", "madara_load_more".to_string()),
            ("page", (page - 1).to_string()),
            ("template", template.to_string()),
            ("vars[paged]", "1".to_string()),
            ("vars[template]", "archive".to_string()),
            ("vars[post_type]", "wp-manga".to_string()),
            ("vars[post_status]", "publish".to_string()),
            ("vars[posts_per_page]", PAGE_SIZE.to_string()),
        ];
        match mode {
            "popular" => {
                form.push(("vars[orderby]", "meta_value_num".to_string()));
                form.push(("vars[meta_key]", "_wp_manga_views".to_string()));
                form.push(("vars[order]", "DESC".to_string()));
            }
            "latest" => {
                form.push(("vars[orderby]", "meta_value_num".to_string()));
                form.push(("vars[meta_key]", "_latest_update".to_string()));
                form.push(("vars[order]", "DESC".to_string()));
            }
            _ => {
                if !query.is_empty() {
                    form.push(("vars[s]", urlencoding::encode(query).into_owned()));
                }
            }
        }
        let borrowed: Vec<(&str, &str)> = form
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect();
        let url = format!("{}/wp-admin/admin-ajax.php", self.site.base());
        self.post_text(&url, &borrowed)
    }

    /// Raw body of one HTML archive page (MadaraNoAjax sites).
    fn archive_html_body(&self, page: i64, mode: &str, query: &str) -> Result<String> {
        let base = self.site.base();
        let sub = &self.site.sub;
        let url = if mode == "search" && !query.is_empty() && page == 1 {
            format!("{base}/?s={}&post_type=wp-manga", urlencoding::encode(query))
        } else {
            let order = match mode {
                "popular" => "views",
                "latest" => "latest",
                _ => "",
            };
            let page_part = if page > 1 {
                format!("page/{page}/")
            } else {
                String::new()
            };
            if order.is_empty() {
                format!("{base}/{sub}/{page_part}")
            } else {
                format!("{base}/{sub}/{page_part}?m_orderby={order}")
            }
        };
        self.get_text(&url)
    }

    /// One page of a paginated chapter ajax list (`/ajax/chapters/?t=N`).
    fn paginated_chapters_page(&self, base_url: &str, page: i64) -> Result<Vec<ChapterInfo>> {
        let ajax = format!(
            "{}/ajax/chapters/?{}={page}",
            base_url.trim_end_matches('/'),
            self.site.ajax_param
        );
        let fragment = self.post(&ajax, &[])?;
        Ok(parse::chapters(&self.site, &fragment))
    }

    fn fetch_chapters(&self, slug: &str) -> Result<Vec<ChapterInfo>> {
        let url = self.site.detail_url(slug);
        let document = self.get_cached_page(&url)?;

        if parse::has_chapters(&self.site, &document) {
            return Ok(parse::chapters(&self.site, &document));
        }

        let mut chapters: Vec<ChapterInfo> = Vec::new();
        match self.site.chapters.as_str() {
            "ajax" => {
                let ajax = format!("{}/ajax/chapters/", url.trim_end_matches('/'));
                let fragment = self.post(&ajax, &[])?;
                chapters = parse::chapters(&self.site, &fragment);
            }
            "admin" | "ajax_paginated" if self.site.chapters == "admin" => {
                let html = document.html();
                let id = parse::post_id(&html)
                    .ok_or_else(|| anyhow!("{}: auth ajax chapter id not found", self.site.key))?;
                let ajax = format!("{}/wp-admin/admin-ajax.php", self.site.base());
                let form = [
                    ("action", "manga_get_chapters"),
                    ("manga", &id.to_string()),
                ];
                let fragment = self.post(&ajax, &form)?;
                chapters = parse::chapters(&self.site, &fragment);
            }
            "admin_get" => {
                let id = parse::post_id(&document.html()).ok_or_else(|| {
                    anyhow!("{}: wp-manga-get-chapters manga id not found", self.site.key)
                })?;
                let ajax = format!("{}/wp-admin/admin-ajax.php", self.site.base());
                let fragment = self.post_admin_get_chapters(&ajax, id)?;
                chapters = parse::chapters(&self.site, &fragment);
            }
            "ajax_paginated" => {
                // Page 1 then page 2 are fetched alone: two requests are enough to
                // detect the very common single-page lists (the old sequential loop
                // always fetched page 2 as well, and page 3 to detect the end).
                // Longer lists then fetch the remaining pages concurrently in
                // batches, still merging in page order and stopping at the first
                // page that adds nothing new (sites that ignore the page param).
                let base_url = url.trim_end_matches('/');
                let mut seen_paths: Vec<String> = Vec::new();
                let merge = |page_chapters: Vec<ChapterInfo>,
                                 seen_paths: &mut Vec<String>,
                                 chapters: &mut Vec<ChapterInfo>|
                 -> usize {
                    let mut added = 0usize;
                    for chapter in page_chapters {
                        if seen_paths.contains(&chapter.path) {
                            continue;
                        }
                        seen_paths.push(chapter.path.clone());
                        chapters.push(chapter);
                        added += 1;
                    }
                    added
                };

                let page1 = self.paginated_chapters_page(base_url, 1)?;
                let added = merge(page1, &mut seen_paths, &mut chapters);
                if added > 0 {
                    let page2 = self.paginated_chapters_page(base_url, 2)?;
                    let added2 = merge(page2, &mut seen_paths, &mut chapters);
                    if added2 > 0 {
                        let mut next: i64 = 3;
                        while next <= 50 {
                            let pages: Vec<i64> =
                                (next..(next + PAGINATED_BATCH).min(51)).collect();
                            let results: Vec<Result<Vec<ChapterInfo>>> = std::thread::scope(|scope| {
                                let handles: Vec<_> = pages
                                    .iter()
                                    .map(|page| {
                                        let page = *page;
                                        scope.spawn(move || self.paginated_chapters_page(base_url, page))
                                    })
                                    .collect();
                                handles
                                    .into_iter()
                                    .map(|handle| {
                                        handle.join().unwrap_or_else(|_| {
                                            Err(anyhow!("{}: paginated chapter fetch panicked", self.site.key))
                                        })
                                    })
                                    .collect()
                            });
                            let mut stop = false;
                            for result in results {
                                let page_chapters = result?;
                                if merge(page_chapters, &mut seen_paths, &mut chapters) == 0 {
                                    stop = true;
                                    break;
                                }
                            }
                            if stop {
                                break;
                            }
                            next += PAGINATED_BATCH;
                        }
                    }
                }
            }
            _ => {}
        }

        if chapters.is_empty() && self.site.chapters != "ajax" {
            let ajax = format!("{}/ajax/chapters/", url.trim_end_matches('/'));
            if let Ok(fragment) = self.post(&ajax, &[]) {
                chapters = parse::chapters(&self.site, &fragment);
            }
        }
        if chapters.is_empty() && self.site.chapters != "admin" {
            if let Some(id) = parse::post_id(&document.html()) {
                let ajax = format!("{}/wp-admin/admin-ajax.php", self.site.base());
                let id_string = id.to_string();
                let form = [("action", "manga_get_chapters"), ("manga", id_string.as_str())];
                if let Ok(fragment) = self.post(&ajax, &form) {
                    chapters = parse::chapters(&self.site, &fragment);
                }
            }
        }
        // A fallback mode can re-add chapters already collected above.
        let mut seen: Vec<String> = Vec::new();
        chapters.retain(|chapter| {
            if seen.contains(&chapter.path) {
                false
            } else {
                seen.push(chapter.path.clone());
                true
            }
        });

        if chapters.is_empty() {
            log::warn!("{NAME}: no chapters found for {} ({})", self.site.key, url);
        }

        Ok(chapters)
    }
}

impl Extension for Madara {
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
        self.archive(page, "popular", "")
    }

    fn get_latest_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        self.archive(page, "latest", "")
    }

    fn search_manga(
        &self,
        page: i64,
        query: Option<String>,
        _filters: Option<Vec<Input>>,
    ) -> Result<Vec<MangaInfo>> {
        let query = query.unwrap_or_default();
        self.archive(page, "search", query.trim())
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let slug = parse::slug(&path);
        let url = self.site.detail_url(&slug);
        let document = self.get_cached_page(&url)?;
        Ok(parse::manga_detail(&self.site, &document, &slug))
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let slug = parse::slug(&path);
        let key = slug.clone();
        if let Ok(cache) = self.chapters_cache.lock() {
            if let Some(entry) = cache.get(&key) {
                if entry.fetched.elapsed() < CHAPTER_CACHE_TTL {
                    log::debug!("{NAME}: chapters cache hit for {slug}");
                    return Ok(entry
                        .chapters
                        .iter()
                        .map(|chapter| ChapterInfo {
                            source_id: self.site.id,
                            title: chapter.title.clone(),
                            path: chapter.path.clone(),
                            number: chapter.number,
                            scanlator: chapter.scanlator.clone(),
                            uploaded: chapter.uploaded,
                        })
                        .collect());
                }
            }
        }
        let chapters = self.fetch_chapters(&slug)?;
        if !chapters.is_empty() {
            if let Ok(mut cache) = self.chapters_cache.lock() {
                cache.remove(&key);
                evict_oldest(&mut cache, CHAPTER_CACHE_MAX, |entry| entry.fetched);
                cache.insert(
                    key,
                    CachedChapters {
                        fetched: Instant::now(),
                        chapters: chapters
                            .iter()
                            .map(|chapter| CachedChapter {
                                title: chapter.title.clone(),
                                path: chapter.path.clone(),
                                number: chapter.number,
                                scanlator: chapter.scanlator.clone(),
                                uploaded: chapter.uploaded,
                            })
                            .collect(),
                    },
                );
            }
        }
        Ok(chapters)
    }

    fn get_pages(&self, path: String) -> Result<Vec<String>> {
        let url = if path.starts_with("http") {
            path.clone()
        } else {
            format!("{}/{}", self.site.base(), path.trim_start_matches('/'))
        };
        if let Ok(cache) = self.pages_cache.lock() {
            if let Some(entry) = cache.get(&url) {
                if entry.fetched.elapsed() < PAGES_CACHE_TTL {
                    log::debug!("{NAME}: pages cache hit for {url}");
                    return Ok(entry.pages.clone());
                }
            }
        }
        let document = self.get_cached_page(&url)?;
        let pages = parse::chapter_pages(&self.site, &document)?;
        if let Ok(mut cache) = self.pages_cache.lock() {
            cache.remove(&url);
            evict_oldest(&mut cache, PAGES_CACHE_MAX, |entry| entry.fetched);
            cache.insert(
                url,
                CachedPages {
                    fetched: Instant::now(),
                    pages: pages.clone(),
                },
            );
        }
        Ok(pages)
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        let referer = self.site.referer();
        let image_headers: Vec<(&str, &str)> = match self.site.cookies.as_deref() {
            Some(cookies) => vec![("Cookie", cookies)],
            None => Vec::new(),
        };
        let mut last_error: Option<anyhow::Error> = None;
        let mut backoff = Duration::from_millis(250);
        let mut attempt = 1u32;
        while attempt <= 4 {
            // The last attempt drops the Referer for CDNs that reject it.
            let fetch = if attempt == 4 {
                self.client.fetch_image_with_headers(&url, None, &image_headers)
            } else {
                self.client.fetch_image_with_headers(&url, Some(&referer), &image_headers)
            };
            match fetch {
                Ok(bytes) => return Ok(bytes),
                Err(error) => {
                    let message = format!("{error:#}");
                    let transient = transient_image_error(&message);
                    log::warn!(
                        "{NAME}: image attempt {attempt} failed for {url} (transient={transient}): {message}"
                    );
                    last_error = Some(error);
                    if attempt < 4 && transient {
                        // Bounded backoff: 250ms, 500ms, 1s.
                        std::thread::sleep(backoff);
                        backoff = (backoff * 2).min(Duration::from_secs(2));
                        attempt += 1;
                    } else if attempt < 4
                        && (message.contains("http status: 403") || message.contains("http status: 401"))
                    {
                        // Hotlink protection: retry once without Referer instead of
                        // spending the remaining attempts in the same way.
                        attempt = 4;
                    } else {
                        // 404/410 (or another definitive client error): no fallback.
                        break;
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("{NAME}: no image bytes returned")))
            .with_context(|| format!("downloading {url}"))
    }
}

/// Whether an image fetch failed in a way worth retrying (5xx, 429, network)
/// rather than a definitive 4xx client error.
fn transient_image_error(message: &str) -> bool {
    for status in ["http status: 500", "http status: 502", "http status: 503", "http status: 504", "http status: 520", "http status: 521", "http status: 522", "http status: 523", "http status: 524", "http status: 429"] {
        if message.contains(status) {
            return true;
        }
    }
    ["timed out", "timeout", "connection", "connect", "broken pipe", "reset by peer", "dns"]
        .iter()
        .any(|needle| message.to_ascii_lowercase().contains(needle))
}
