//! **Mangaverse multisrc** — one Rust plugin covering every Keiyoushi
//! `lib-multisrc/mangaverse` source (2 modules / 15 language sources).
//!
//! The theme is a WordPress site whose home page renders the series grid; pages
//! beyond the first and the rest of the chapter list come from
//! `wp-admin/admin-ajax.php` (`action=mangaverse_load_more`) with a nonce read
//! from `script#mangaverse-load-more-js-extra`.
//!
//! | operation | endpoint |
//! |---|---|
//! | popular | `GET /{lang}/` then `POST admin-ajax.php type=series_grid` |
//! | latest | the theme has none; the popular grid is returned |
//! | search | `GET /{lang}/?s=&lang=` |
//! | details | `GET /{lang}/manga/{slug}.html` |
//! | chapters | inline `article.chapter-item` + `type=series` load-more |
//! | pages | chapter page `.entry-content figure > img[data-src]` |
//!
//! The installed plugin file name selects the site (`sites.json`).

use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result, anyhow};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use scraper::Html;
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod parse;

mod cache;

extension_utils::export_extension!(register, Mangaverse, NAME);

const NAME: &str = "Mangaverse";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";
/// Guard for the series/chapter "load more" loops.
const MAX_MORE_PAGES: i64 = 30;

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
    /// Path segment of the site's language (`en`, `pt-br`, ...).
    pub site_lang: String,
}

fn default_lang() -> String {
    "all".to_string()
}

impl Site {
    fn base(&self) -> String {
        self.url.trim_end_matches('/').to_string()
    }

    fn lang_base(&self) -> String {
        format!("{}/{}/", self.base(), self.site_lang)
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
    if let Ok(key) = std::env::var("TANOSHI_MULTISRC_SITE") {
        if !key.trim().is_empty() {
            return Some(key.trim().to_string());
        }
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

pub struct Mangaverse {
    site: Site,
    client: RateLimitedAgent,
    nonce: Mutex<Option<String>>,
    cache: cache::PerfCache,
}

impl Default for Mangaverse {
    fn default() -> Self {
        let site = selected_site();
        log::info!("{NAME}: selected site {} ({})", site.key, site.url);
        Self {
            site,
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), None),
            cache: cache::PerfCache::new(),
            nonce: Mutex::new(None),
        }
    }
}

#[derive(Debug, Deserialize)]
struct LoadMoreDto {
    data: LoadMoreData,
}

#[derive(Debug, Deserialize)]
struct LoadMoreData {
    html: String,
    #[serde(default)]
    has_more: bool,
}

impl Mangaverse {
    fn get_page(&self, url: &str) -> Result<Html> {
        log::debug!("{NAME}: GET {url}");
        let body = self
            .client
            .fetch_text_with_headers(url, &[("Referer", &self.site.base())])
            .with_context(|| format!("{}: requesting {url}", self.site.key))?;
        Ok(Html::parse_document(&body))
    }

    fn load_more(&self, nonce: &str, page: i64, kind: &str, category: Option<&str>) -> Result<LoadMoreData> {
        let url = format!("{}/wp-admin/admin-ajax.php", self.site.base());
        let lang = self.site.site_lang.clone();
        let page = page.to_string();
        let mut form: Vec<(&str, String)> = vec![
            ("action", "mangaverse_load_more".to_string()),
            ("nonce", nonce.to_string()),
            ("lang", lang),
            ("type", kind.to_string()),
            ("page", page),
        ];
        if let Some(category) = category {
            form.push(("category_id", category.to_string()));
            form.push(("order", "desc".to_string()));
        }
        let borrowed: Vec<(&str, &str)> = form
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect();
        let referer = self.site.lang_base();
        let (body, _cookies) = self
            .client
            .post_form_with_headers(
                &url,
                &borrowed,
                &[
                    ("Referer", &referer),
                    ("X-Requested-With", "XMLHttpRequest"),
                ],
            )
            .with_context(|| format!("{}: posting load-more for {}", self.site.key, self.site.key))?;
        let payload: LoadMoreDto =
            serde_json::from_str(&body).context("decoding mangaverse load-more response")?;
        Ok(payload.data)
    }

    fn nonce(&self) -> Result<String> {
        if let Ok(nonce) = self.nonce.lock() {
            if let Some(nonce) = nonce.as_ref() {
                return Ok(nonce.clone());
            }
        }
        let document = self.get_page(&self.site.lang_base())?;
        let nonce = parse::nonce(&document)
            .ok_or_else(|| anyhow!("{}: could not find the load-more nonce", self.site.key))?;
        if let Ok(mut cache) = self.nonce.lock() {
            *cache = Some(nonce.clone());
        }
        Ok(nonce)
    }

    fn series_grid(&self, page: i64) -> Result<Vec<MangaInfo>> {
        let page = page.max(1);
        if page == 1 {
            let document = self.get_page(&self.site.lang_base())?;
            if let Some(nonce) = parse::nonce(&document)
                && let Ok(mut cache) = self.nonce.lock()
            {
                *cache = Some(nonce);
            }
            return Ok(parse::series_cards(&self.site, &document));
        }
        let nonce = self.nonce()?;
        let data = self.load_more(&nonce, page, "series_grid", None)?;
        let fragment = Html::parse_fragment(&data.html);
        Ok(parse::series_cards(&self.site, &fragment))
    }
}

impl Extension for Mangaverse {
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
            self.series_grid(page)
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
            // The theme mixes every language in its chapter feed, so the original
            // exposes no separate latest list; the series grid is language-scoped.
            self.series_grid(page)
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
            if page > 1 {
                return Ok(Vec::new());
            }
            let query = query.unwrap_or_default();
            let query = query.trim();
            if query.is_empty() {
                return self.series_grid(1);
            }
            let url = format!(
                "{}/?s={}&lang={}",
                self.site.lang_base().trim_end_matches('/'),
                urlencoding::encode(query),
                urlencoding::encode(&self.site.site_lang)
            );
            match self.get_page(&url) {
                Ok(document) => Ok(parse::search_cards(&self.site, &document)),
                Err(error) => {
                    log::warn!("{NAME}: search failed for {}: {error:#}", self.site.key);
                    Ok(Vec::new())
                }
            }
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let url = parse::absolute(&self.site.base(), &path);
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
            let document = self.get_page(&url)?;
            let mut chapters = parse::chapters(&self.site, &document, &url);

            if let Some(category) = parse::load_more_category(&document) {
                let nonce = self.nonce()?;
                let mut page = 2;
                while page <= MAX_MORE_PAGES {
                    let Ok(data) = self.load_more(&nonce, page, "series", Some(&category)) else {
                        break;
                    };
                    if data.html.trim().is_empty() {
                        break;
                    }
                    let fragment = Html::parse_fragment(&data.html);
                    let more = parse::chapters(&self.site, &fragment, &url);
                    if more.is_empty() {
                        break;
                    }
                    for chapter in more {
                        if !chapters.iter().any(|existing| existing.path == chapter.path) {
                            chapters.push(chapter);
                        }
                    }
                    if !data.has_more {
                        break;
                    }
                    page += 1;
                }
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
