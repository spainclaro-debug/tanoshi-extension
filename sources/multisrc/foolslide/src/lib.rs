//! **FoolSlide multisrc** — one Rust plugin covering every Keiyoushi
//! `lib-multisrc/foolslide` source.
//!
//! A Tanoshi plugin registers a single source; this shared `.so` is published
//! once per site and the installed file name (`lib<key>.so`) selects the site
//! entry from the embedded `sites.json` (see the multisrc guide: env var, then
//! `--plugin <path>` in /proc/self/cmdline, then dladdr on our own code).
//!
//! Behaviour per site (verified against live FoolSlide installs):
//! - popular: `GET {modifier}/directory/{page}/`; latest: `{modifier}/latest/{page}/`
//! - search: `POST {modifier}/search/` form field `search`
//! - detail: author/synopsis from `div.info` bold labels; cover from
//!   `div.thumbnail img`
//! - chapters: `div.group div.element, div.list div.element`
//! - pages: the reader page embeds `var pages = [{...,"url":"..."}]`
//! - sites behind the "Adult content notice" gate are re-fetched as
//!   `POST` with `adult=true` + `Origin` (the Kotlin interceptor behaviour)

use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use scraper::Html;
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod cache;

extension_utils::export_extension!(register, FoolSlide, NAME);

const NAME: &str = "FoolSlide";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";

#[derive(Clone, Debug, Deserialize)]
pub struct Site {
    pub key: String,
    pub name: String,
    pub url: String,
    pub id: i64,
    #[serde(default = "default_en")]
    pub lang: String,
    #[serde(default)]
    pub nsfw: bool,
    #[serde(default)]
    pub icon: Option<String>,
    /// Extra URL prefix used by some readers (`/slide`).
    #[serde(default)]
    pub modifier: String,
}

fn default_en() -> String {
    "en".to_string()
}

impl Site {
    fn base(&self) -> String {
        self.url.trim_end_matches('/').to_string()
    }
    fn referer(&self) -> String {
        format!("{}/", self.base())
    }
    fn prefixed(&self, path: &str) -> String {
        format!("{}{}{}", self.base(), self.modifier, path)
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
        serde_json::from_str(include_str!("../sites.json")).expect("embedded sites.json is valid")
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
        return sites().first().cloned().expect("sites.json is not empty");
    };
    match sites().iter().find(|site| site.key == key) {
        Some(site) => site.clone(),
        None => {
            let site = sites().first().cloned().expect("sites.json is not empty");
            log::warn!("{NAME}: unknown site key {key}, using {}", site.key);
            site
        }
    }
}

pub struct FoolSlide {
    site: Site,
    client: RateLimitedAgent,
    cache: cache::PerfCache,
}

impl Default for FoolSlide {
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

fn absolute(base: &str, url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    if url.starts_with("https://") || url.starts_with("http://") {
        return Some(url.to_string());
    }
    if let Some(rest) = url.strip_prefix("//") {
        return Some(format!("https://{rest}"));
    }
    Some(format!("{}/{}", base.trim_end_matches('/'), url.trim_start_matches('/')))
}

fn site_path(base: &str, url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    for prefix in [format!("{base}/"), base.to_string()] {
        if let Some(rest) = url.strip_prefix(&prefix) {
            return Some(format!("/{}", rest.trim_start_matches('/')));
        }
    }
    for scheme in ["https://", "http://"] {
        if let Some(rest) = url.strip_prefix(scheme) {
            return rest
                .find('/')
                .map(|index| rest[index..].to_string())
                .or_else(|| Some("/".to_string()));
        }
    }
    Some(if url.starts_with('/') {
        url.to_string()
    } else {
        format!("/{url}")
    })
}

impl FoolSlide {
    fn fetch_text(&self, url: &str) -> Result<String> {
        log::debug!("{NAME}: GET ({}) {url}", self.site.key);
        self.client
            .fetch_text_with_headers(url, &[("Referer", &self.site.referer())])
            .with_context(|| format!("{}: requesting {url}", self.site.key))
    }

    /// Fetch a content page, replaying the Kotlin "Adult" interceptor as a
    /// form POST when the reader shows its adult-content notice.
    fn fetch_content(&self, url: &str) -> Result<String> {
        let body = self.fetch_text(url)?;
        if !body.contains("Adult content notice") && !body.contains("Aviso de contenido adulto") {
            return Ok(body);
        }
        log::debug!("{NAME}: adult gate on {url}, retrying as POST adult=true");
        let (body, _cookies) = self
            .client
            .post_form_with_headers(
                url,
                &[("adult", "true")],
                &[("Referer", &self.site.referer()), ("Origin", &self.site.base())],
            )
            .with_context(|| format!("{}: requesting {url} (adult)", self.site.key))?;
        Ok(body)
    }

    fn fetch_document(&self, url: &str) -> Result<Html> {
        Ok(Html::parse_document(&self.fetch_text(url)?))
    }

    fn parse_listing(&self, document: &Html) -> Vec<MangaInfo> {
        let group = scraper::Selector::parse("div.group").expect("selector");
        let link = scraper::Selector::parse("a[title]").expect("selector");
        let image = scraper::Selector::parse("img").expect("selector");
        let base = self.site.base();
        let mut mangas = Vec::new();
        for element in document.select(&group) {
            let Some(anchor) = element.select(&link).next() else {
                continue;
            };
            let title = anchor.text().collect::<String>().trim().to_string();
            let Some(path) = anchor.value().attr("href").and_then(|href| site_path(&base, href))
            else {
                continue;
            };
            if title.is_empty() {
                continue;
            }
            let cover_url = element
                .select(&image)
                .next()
                .and_then(|img| img.value().attr("src"))
                .and_then(|src| absolute(&base, src))
                .map(|url| url.replace("/thumb_", "/"))
                .unwrap_or_default();
            mangas.push(MangaInfo {
                source_id: self.site.id,
                title,
                author: Vec::new(),
                genre: Vec::new(),
                status: None,
                description: None,
                path,
                cover_url,
            });
        }
        mangas
    }

    fn search(&self, query: &str) -> Result<Vec<MangaInfo>> {
        let url = self.site.prefixed("/search/");
        let (body, _cookies) = self
            .client
            .post_form_with_headers(
                &url,
                &[("search", query)],
                &[("Referer", &self.site.referer()), ("Origin", &self.site.base())],
            )
            .with_context(|| format!("{}: requesting {url} (search {query:?})", self.site.key))?;
        Ok(self.parse_listing(&Html::parse_document(&body)))
    }

    fn detail_body(&self, path: &str) -> Result<(String, String)> {
        let url = if path.starts_with("http") {
            path.to_string()
        } else {
            format!("{}{}", self.site.base(), path)
        };
        Ok((url.clone(), self.fetch_content(&url)?))
    }
}

fn text_after_bold(document: &Html) -> (Option<String>, Option<String>, Option<String>) {
    let selector = scraper::Selector::parse("div.info b").expect("selector");
    let (mut author, mut artist, mut description) = (None, None, None);
    for bold in document.select(&selector) {
        let label = bold.text().collect::<String>().trim().to_lowercase();
        let mut next = bold.next_sibling();
        let mut value = String::new();
        while let Some(node) = next {
            if let Some(text) = node.value().as_text() {
                let text = text.trim();
                if !text.is_empty() && text != ":" {
                    value = text.trim_start_matches(':').trim().to_string();
                    break;
                }
            } else {
                break;
            }
            next = node.next_sibling();
        }
        if value.is_empty() {
            continue;
        }
        if label.contains("author") || label.contains("autore") {
            author = Some(value.clone());
        } else if label.contains("artist") {
            artist = Some(value.clone());
        } else if label.contains("synopsis")
            || label.contains("description")
            || label.contains("trama")
        {
            description = Some(value);
        }
    }
    (author, artist, description)
}

fn chapter_date(text: &str) -> i64 {
    let date = text.split_once(", ").map(|(_, date)| date.trim()).unwrap_or(text.trim());
    if let Ok(parsed) = chrono::NaiveDate::parse_from_str(date, "%Y.%m.%d") {
        return parsed
            .and_hms_opt(0, 0, 0)
            .map(|dt| dt.and_utc().timestamp_millis())
            .unwrap_or(0);
    }
    let lower = date.to_lowercase();
    if let Some(rest) = lower.strip_suffix(" ago")
        && let Some((number, unit)) = rest.split_once(' ')
    {
        let Ok(number) = number.parse::<i64>() else {
            return 0;
        };
        let now = chrono::Utc::now();
        let delta = match unit.trim_end_matches('s') {
            "year" | "yr" => chrono::Duration::days(365 * number),
            "month" => chrono::Duration::days(30 * number),
            "week" | "wk" => chrono::Duration::weeks(number),
            "day" => chrono::Duration::days(number),
            "hour" | "hr" => chrono::Duration::hours(number),
            "minute" | "min" => chrono::Duration::minutes(number),
            _ => return 0,
        };
        return (now - delta).timestamp_millis();
    }
    0
}

impl Extension for FoolSlide {
    fn get_source_info(&self) -> SourceInfo {
        let icon: &'static str = Box::leak(self.site.icon().into_boxed_str());
        SourceInfo {
            id: self.site.id,
            name: self.site.name.clone(),
            url: self.site.url.clone(),
            version: VERSION,
            icon,
            languages: if self.site.lang == "all" {
                Lang::All
            } else {
                Lang::Single(self.site.lang.clone())
            },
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
            let page = page.max(1);
            let url = self.site.prefixed(&format!("/directory/{page}/"));
            let document = self.fetch_document(&url)?;
            Ok(self.parse_listing(&document))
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
            let page = page.max(1);
            let url = self.site.prefixed(&format!("/latest/{page}/"));
            let document = self.fetch_document(&url)?;
            Ok(self.parse_listing(&document))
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
            if query.is_empty() || page > 1 {
                return Ok(Vec::new());
            }
            self.search(query)
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let (url, body) = self.detail_body(&path)?;
        let document = Html::parse_document(&body);
        let first = |css: &str| -> Option<String> {
            scraper::Selector::parse(css)
                .ok()
                .and_then(|selector| document.select(&selector).next())
                .map(|element| element.text().collect::<String>().trim().to_string())
                .filter(|text| !text.is_empty())
        };
        let title = first("h1.title")
            .or_else(|| first("div.info h1"))
            .or_else(|| first("h1"))
            .ok_or_else(|| anyhow!("{}: no title found at {url}", self.site.key))?;
        let (author, _artist, description) = text_after_bold(&document);
        let base = self.site.base();
        let cover_url = scraper::Selector::parse("div.thumbnail img, table.thumb img")
            .ok()
            .and_then(|selector| document.select(&selector).next())
            .and_then(|img| img.value().attr("src"))
            .and_then(|src| absolute(&base, src))
            .map(|url| url.replace("/thumb_", "/"))
            .unwrap_or_default();
        Ok(MangaInfo {
            source_id: self.site.id,
            title,
            author: author.into_iter().collect(),
            genre: Vec::new(),
            status: None,
            description,
            path,
            cover_url,
        })
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let __key = format!("chapters:{}", path.trim());
        if let Some(__cached) = self.cache.get_chapter::<Vec<ChapterInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<ChapterInfo>> = (move || -> Result<Vec<ChapterInfo>> {
            let (url, body) = self.detail_body(&path)?;
            let document = Html::parse_document(&body);
            let selector = scraper::Selector::parse("div.group div.element, div.list div.element")
                .expect("selector");
            let anchor_selector = scraper::Selector::parse("a[title]").expect("selector");
            let date_selector = scraper::Selector::parse("div.meta_r").expect("selector");
            let base = self.site.base();
            let mut chapters = Vec::new();
            for element in document.select(&selector) {
                let Some(anchor) = element.select(&anchor_selector).next() else {
                    continue;
                };
                let title = anchor.text().collect::<String>().trim().to_string();
                let Some(chapter_path) = anchor
                    .value()
                    .attr("href")
                    .and_then(|href| site_path(&base, href))
                else {
                    continue;
                };
                let uploaded = element
                    .select(&date_selector)
                    .next()
                    .map(|element| chapter_date(&element.text().collect::<String>()))
                    .unwrap_or(0);
                chapters.push(ChapterInfo {
                    source_id: self.site.id,
                    title,
                    path: chapter_path,
                    number: 0.0,
                    scanlator: None,
                    uploaded,
                });
            }
            if chapters.is_empty() {
                bail!("{}: no chapters found at {url}", self.site.key);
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
            let url = if path.starts_with("http") {
                path.clone()
            } else {
                format!("{}{}", self.site.base(), path)
            };
            let body = self.fetch_content(&url)?;
            let start = body
                .find("var pages = ")
                .map(|index| index + "var pages = ".len())
                .ok_or_else(|| anyhow!("{}: no 'var pages' blob at {url}", self.site.key))?;
            let rest = &body[start..];
            let end = rest.find("];").map(|index| index + 1).unwrap_or(rest.len());
            let json = &rest[..end];
            let value: serde_json::Value =
                serde_json::from_str(json).with_context(|| format!("decoding page list at {url}"))?;
            let base = self.site.base();
            let pages: Vec<String> = value
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|page| page.get("url").and_then(|url| url.as_str()))
                .filter_map(|url| absolute(&base, url))
                .collect();
            if pages.is_empty() {
                bail!("{}: empty page list at {url}", self.site.key);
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
        let referer = self.site.referer();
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

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn parses_dates() {
        assert_eq!(chapter_date("by Seinagi, 2014.05.07"), 1399420800000);
        assert!(chapter_date("3 days ago") > 0);
        assert_eq!(chapter_date("garbage"), 0);
    }

    #[test]
    fn makes_site_paths() {
        assert_eq!(
            site_path("https://reader.example.org", "https://reader.example.org/read/a/en/0/1/"),
            Some("/read/a/en/0/1/".to_string())
        );
    }
}
