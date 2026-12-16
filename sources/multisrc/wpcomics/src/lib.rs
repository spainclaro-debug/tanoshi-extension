//! **WPComics multisrc** — one Rust plugin for the Keiyoushi `wpcomics` theme
//! (the Vietnamese/Indonesian/Japanese "WPComics" clones). Listings share the
//! `div.items div.item` / `div.item` card markup; details expose
//! `h1.title-detail` / `h1.title-manga` plus `article#item-detail`; chapters are
//! a `div.list-chapter li.row` list or a site API call; pages are `<img>` tags
//! inside `.page-chapter`/`.reading-detail` containers.
//!
//! Per-site URLs (popular/latest/search) are stored in `sites.json` as URL
//! templates with `{page}`/`{q}` placeholders, so the plugin still selects its
//! site from its own filename as required by the multisrc scheme.
//!
//! `std::env::args()` is empty in a `dlopen`ed library on Android/Termux: the
//! key comes from `TANOSHI_MULTISRC_SITE`, `/proc/self/cmdline` and `dladdr`.

use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use scraper::{ElementRef, Html, Selector};
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod cache;

extension_utils::export_extension!(register, WPComics, NAME);

const NAME: &str = "WPComics";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";

#[derive(Clone, Debug, Deserialize)]
pub struct Site {
    pub key: String,
    pub name: String,
    pub url: String,
    pub id: i64,
    #[serde(default)]
    pub lang: String,
    #[serde(default)]
    pub nsfw: bool,
    #[serde(default)]
    pub icon: String,
    pub slug: String,
    pub popular_url: String,
    pub latest_url: String,
    pub search_url: String,
    #[serde(default)]
    pub page_extra: String,
    #[serde(default)]
    pub chapter_mode: String,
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

    fn fill(&self, template: &str, page: i64, query: &str) -> String {
        template
            .replace("{page}", &page.max(1).to_string())
            .replace("{q}", &urlencoding::encode(query.trim()))
    }

    fn absolute(&self, path: &str) -> String {
        let path = path.trim();
        if path.starts_with("http://") || path.starts_with("https://") {
            path.to_string()
        } else if path.starts_with("//") {
            format!("https:{path}")
        } else if path.starts_with('/') {
            format!("{}{}", self.base(), path)
        } else {
            format!("{}/{}", self.base(), path)
        }
    }

    fn path_of(&self, url: &str) -> String {
        let url = url.trim();
        if let Some(rest) = url
            .strip_prefix("http://")
            .or_else(|| url.strip_prefix("https://"))
        {
            if let Some(index) = rest.find('/') {
                return rest[index..].to_string();
            }
            return "/".to_string();
        }
        if url.starts_with("//") {
            if let Some(index) = url[2..].find('/') {
                return url[2 + index..].to_string();
            }
        }
        if url.starts_with('/') {
            url.to_string()
        } else {
            format!("/{url}")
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

/* ------------------------------- parsing -------------------------------- */

fn selector(pattern: &str) -> Option<Selector> {
    Selector::parse(pattern).ok()
}

fn select<'a>(html: &'a Html, pattern: &str) -> Vec<ElementRef<'a>> {
    match selector(pattern) {
        Some(selector) => html.select(&selector).collect(),
        None => Vec::new(),
    }
}

fn select_in<'a>(element: &'a ElementRef<'a>, pattern: &str) -> Vec<ElementRef<'a>> {
    match selector(pattern) {
        Some(selector) => element.select(&selector).collect(),
        None => Vec::new(),
    }
}

fn first<'a>(html: &'a Html, pattern: &str) -> Option<ElementRef<'a>> {
    select(html, pattern).into_iter().next()
}

fn first_in<'a>(element: &'a ElementRef<'a>, pattern: &str) -> Option<ElementRef<'a>> {
    select_in(element, pattern).into_iter().next()
}

fn text(element: ElementRef<'_>) -> String {
    element.text().collect::<String>().trim().to_string()
}

fn attr(element: ElementRef<'_>, name: &str) -> Option<String> {
    element.value().attr(name).map(str::to_string)
}

/// `img` URL from any of the supported lazy-load attributes.
fn image_url(element: ElementRef<'_>, site: &Site) -> Option<String> {
    for name in ["data-original", "data-src", "data-lazy-src", "src"] {
        if let Some(value) = attr(element, name) {
            let value = value.trim();
            if value.is_empty() || value.starts_with("data:") {
                continue;
            }
            return Some(site.absolute(value));
        }
    }
    None
}

fn listing(site: &Site, html: &Html) -> Vec<MangaInfo> {
    let mut cards = select(html, "div.items div.item");
    if cards.is_empty() {
        cards = select(html, "div.item, li.row");
    }
    let mut results: Vec<MangaInfo> = Vec::new();
    for card in cards {
        let link = first_in(&card, ".slide-caption h3 a")
            .or_else(|| first_in(&card, "h3 a"))
            .or_else(|| first_in(&card, "a"));
        let Some(link) = link else { continue };
        let Some(href) = attr(link, "href") else {
            continue;
        };
        let title = text(link);
        if title.is_empty() {
            continue;
        }
        let cover_url = first_in(&card, "img")
            .and_then(|image| image_url(image, site))
            .unwrap_or_default();
        results.push(MangaInfo {
            source_id: site.id,
            title,
            author: Vec::new(),
            genre: Vec::new(),
            status: None,
            description: None,
            path: site.path_of(&href),
            cover_url,
        });
    }
    results
}

fn detail(site: &Site, html: &Html, path: &str) -> MangaInfo {
    let title = first(html, "h1.title-detail, h1.title-manga, h1")
        .map(text)
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| site.name.clone());
    let info = first(html, "article#item-detail, .detail-info, #item-detail");
    let cover_url = first(
        html,
        "article#item-detail div.col-image img, img.image-comic, .detail-info img, img[itemprop=image]",
    )
    .and_then(|image| image_url(image, site))
    .unwrap_or_default();
    let mut author: Vec<String> = Vec::new();
    let mut genre: Vec<String> = Vec::new();
    let mut status = None;
    if let Some(info) = info {
        if let Some(author_text) = first_in(&info, "li.author p.col-xs-8, li.author p.col-sm-8, li.author p")
            .map(text)
            .filter(|value| !value.is_empty() && value != "Đang cập nhật" && value != "Sedang diperbarui")
        {
            author.push(author_text);
        }
        for anchor in select_in(&info, "li.kind p a, li.category p a, .genres a") {
            let name = text(anchor);
            if !name.is_empty() && !genre.contains(&name) {
                genre.push(name);
            }
        }
        let status_text = first_in(&info, "li.status p.col-xs-8, li.status p.col-sm-8, li.status p")
            .map(text)
            .unwrap_or_default();
        let lower = status_text.to_lowercase();
        if lower.contains("ongoing") || lower.contains("đang") || lower.contains("連載") {
            status = Some("Ongoing".to_string());
        } else if lower.contains("complete") || lower.contains("hoàn thành") || lower.contains("full") || lower.contains("完結") {
            status = Some("Completed".to_string());
        }
    }
    let description = first(html, "div.detail-content, p.detail-summary, .summary__content")
        .map(|element| text(element))
        .filter(|value| !value.is_empty());
    MangaInfo {
        source_id: site.id,
        title,
        author,
        genre,
        status,
        description,
        path: path.to_string(),
        cover_url,
    }
}

fn parse_chapters(site: &Site, html: &Html, broad: bool) -> Vec<ChapterInfo> {
    let mut rows = select(html, "div.list-chapter li.row:not(.heading), li.wp-manga-chapter");
    if rows.is_empty() && broad {
        rows = select(html, "li.row:not(.heading)");
    }
    let mut results: Vec<ChapterInfo> = Vec::new();
    for row in rows {
        let Some(link) = first_in(&row, "a") else { continue };
        let Some(href) = attr(link, "href") else {
            continue;
        };
        let title = text(link);
        if title.is_empty() {
            continue;
        }
        let uploaded = first_in(&row, ".col-xs-4, .col-xs-3, .chapters + div, .chapter-release-date")
            .map(text)
            .map(|value| parse_relative_date(site, &value))
            .unwrap_or(0);
        let number = chapter_number(&title);
        results.push(ChapterInfo {
            source_id: site.id,
            title,
            path: site.path_of(&href),
            number,
            scanlator: None,
            uploaded,
        });
    }
    results
}

fn chapter_number(title: &str) -> f64 {
    let digits: String = title
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    digits.parse().unwrap_or(-1.0)
}

fn parse_relative_date(site: &Site, raw: &str) -> i64 {
    use chrono::{NaiveDate, NaiveDateTime, TimeZone, Utc};
    let raw = raw.trim();
    if raw.is_empty() {
        return 0;
    }
    for format in ["%d/%m/%Y", "%d-%m-%Y", "%Y-%m-%d", "%m/%d/%Y"] {
        if let Ok(date) = NaiveDate::parse_from_str(raw, format) {
            return date
                .and_hms_opt(0, 0, 0)
                .map(|date| Utc.from_utc_datetime(&date).timestamp())
                .unwrap_or(0);
        }
    }
    if let Ok(date) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S") {
        return Utc.from_utc_datetime(&date).timestamp();
    }
    let lower = raw.to_lowercase();
    let number: i64 = lower
        .split(|c: char| !c.is_ascii_digit())
        .find(|part| !part.is_empty())
        .and_then(|part| part.parse().ok())
        .unwrap_or(0);
    if number == 0 {
        return 0;
    }
    let seconds = if lower.contains("giây") || lower.contains("second") || lower.contains("detik") {
        1
    } else if lower.contains("phút") || lower.contains("minute") || lower.contains("menit") || lower.contains("分") {
        60
    } else if lower.contains("giờ") || lower.contains("hour") || lower.contains("jam") || lower.contains("時間") {
        3_600
    } else if lower.contains("ngày") || lower.contains("day") || lower.contains("hari") || lower.contains("日") || lower.contains("hari") {
        86_400
    } else if lower.contains("tuần") || lower.contains("week") || lower.contains("minggu") || lower.contains("週間") {
        604_800
    } else if lower.contains("tháng") || lower.contains("month") || lower.contains("bulan") || lower.contains("月") {
        2_592_000
    } else if lower.contains("năm") || lower.contains("year") || lower.contains("tahun") {
        31_536_000
    } else {
        return 0;
    };
    let _ = site;
    Utc::now().timestamp() - number * seconds
}

fn images(site: &Site, html: &Html) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    for image in select(
        html,
        "div.page-chapter img, #chapter-content img, .reading-detail img, #view-chapter img, .chapter-content img, .reading-content img, .content-chapter img, li.blocks-gallery-item img, .page-chapter img",
    ) {
        if let Some(url) = image_url(image, site) {
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
    }
    urls
}

pub struct WPComics {
    site: Site,
    client: RateLimitedAgent,
    cache: cache::PerfCache,
}

impl Default for WPComics {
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

impl WPComics {
    fn get_html(&self, url: &str) -> Result<Html> {
        log::debug!("{NAME}: GET {url}");
        let referer = self.site.referer();
        let body = self
            .client
            .fetch_text_with_headers(url, &[("Referer", referer.as_str())])
            .with_context(|| format!("{}: requesting {url}", self.site.key))?;
        Ok(Html::parse_document(&body))
    }

    fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<String> {
        log::debug!("{NAME}: POST {url}");
        let referer = self.site.referer();
        let origin = self.site.base();
        let headers = [
            ("X-Requested-With", "XMLHttpRequest"),
            ("Referer", referer.as_str()),
            ("Origin", origin.as_str()),
        ];
        let (body, _cookies) = self
            .client
            .post_form_with_headers(url, form, &headers)
            .with_context(|| format!("{}: posting {url}", self.site.key))?;
        Ok(body)
    }
}

impl Extension for WPComics {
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
        let __key = format!("popular:{}", page.max(1));
        if let Some(__cached) = self.cache.get_listing::<Vec<MangaInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<MangaInfo>> = (move || -> Result<Vec<MangaInfo>> {
            let url = self.site.fill(&self.site.popular_url, page, "");
            let html = self.get_html(&url)?;
            Ok(listing(&self.site, &html))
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
            let url = self.site.fill(&self.site.latest_url, page, "");
            let html = self.get_html(&url)?;
            Ok(listing(&self.site, &html))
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
            let url = self.site.fill(&self.site.search_url, page, &query);
            let html = self.get_html(&url)?;
            Ok(listing(&self.site, &html))
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let html = self.get_html(&self.site.absolute(&path))?;
        Ok(detail(&self.site, &html, &path))
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let __key = format!("chapters:{}", path.trim());
        if let Some(__cached) = self.cache.get_chapter::<Vec<ChapterInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<ChapterInfo>> = (move || -> Result<Vec<ChapterInfo>> {
            let html = self.get_html(&self.site.absolute(&path))?;
            let mut chapters = Vec::new();
            if self.site.chapter_mode == "post" {
                // LuotTruyen loads its chapter list through a form POST (the
                // inline list on the detail page is only the first/latest entry).
                let story_id = path
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or("")
                    .rsplit('-')
                    .next()
                    .unwrap_or("")
                    .to_string();
                let body = self.post_form(
                    &format!("{}/Story/ListChapterByStoryID", self.site.base()),
                    &[("StoryID", story_id.as_str())],
                )?;
                chapters = parse_chapters(&self.site, &Html::parse_fragment(&body), true);
            }
            if chapters.is_empty() {
                chapters = parse_chapters(&self.site, &html, false);
            }
            if chapters.is_empty() {
                return Err(anyhow!("{}: no chapters at {path}", self.site.key));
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
            let mut url = self.site.absolute(&path);
            if !self.site.page_extra.is_empty() {
                url.push_str(&self.site.page_extra);
            }
            let html = self.get_html(&url)?;
            let pages = images(&self.site, &html);
            if pages.is_empty() {
                return Err(anyhow!("{}: no pages at {url}", self.site.key));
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
