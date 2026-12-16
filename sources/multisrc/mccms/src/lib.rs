//! **MCCMS multisrc** — one Rust plugin covering the Keiyoushi
//! `lib-multisrc/mccms` sources (漫城CMS).
//!
//! The sites expose a JSON listing API and server-rendered detail/chapter
//! pages:
//!
//! | operation | request |
//! |---|---|
//! | popular | `GET /api/data/comic?page=N&size=30&order=hits` |
//! | latest | `GET /api/data/comic?page=N&size=30&order=addtime` |
//! | search | `GET /api/data/comic?page=N&size=30&key=q` |
//! | details | `GET /{comic}.html` — og:title / og:image / comic-title |
//! | chapters | `GET /api/comic/chapter?mid=` + `GET /api/data/chapter?mid=` |
//! | pages | `GET /chapter_{mid}_{cid}.html` — `img.comic-image` |
//! | images | image CDN (`manhua.5um.net`, …) requires a site `Referer` |
//!
//! The Kotlin source uses the mobile host (`m.` prefix) for detail pages, but
//! that host is currently NXDOMAIN on the reachable mirror; the desktop pages
//! carry the same data, so this port scrapes those.

use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use scraper::Html;
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod cache;

extension_utils::export_extension!(register, Mccms, NAME);

const NAME: &str = "MCCMS";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";
const PAGE_SIZE: i64 = 30;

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
}

fn default_lang() -> String {
    "zh".to_string()
}

impl Site {
    fn base(&self) -> String {
        self.url.trim_end_matches('/').to_string()
    }
    fn referer(&self) -> String {
        format!("{}/", self.base())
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
            return Some(
                std::ffi::CStr::from_ptr(info.dli_fname)
                    .to_string_lossy()
                    .into_owned(),
            );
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

fn clean_path(url: &str) -> String {
    let url = url.trim();
    let url = url.strip_prefix("/index.php").unwrap_or(url);
    if url.starts_with('/') {
        url.to_string()
    } else {
        format!("/{url}")
    }
}

#[derive(Debug, Deserialize)]
struct ApiResponse<T> {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    data: Option<T>,
}

#[derive(Debug, Deserialize)]
struct MangaDto {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    pic: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    serialize: String,
    #[serde(default)]
    addtime: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    content: String,
}

#[derive(Debug, Deserialize)]
struct ApiChapter {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    link: String,
}

#[derive(Debug, Deserialize)]
struct ApiChapterDate {
    #[serde(default)]
    id: String,
    #[serde(default)]
    addtime: String,
}

fn timestamp(value: &str) -> i64 {
    chrono::NaiveDateTime::parse_from_str(value.trim(), "%Y-%m-%d %H:%M:%S")
        .map(|date| date.and_utc().timestamp_millis())
        .unwrap_or(0)
}

fn status_name(serialize: &str) -> Option<String> {
    let value = serialize.trim();
    if value.is_empty() {
        return None;
    }
    Some(
        match value {
            value if value.contains("连载") => "Ongoing",
            value if value.contains("完结") || value.to_ascii_lowercase().contains("complete") => {
                "Completed"
            }
            _ => "Unknown",
        }
        .to_string(),
    )
}

pub struct Mccms {
    site: Site,
    client: RateLimitedAgent,
    cache: cache::PerfCache,
}

impl Default for Mccms {
    fn default() -> Self {
        let site = selected_site();
        log::info!("{NAME}: selected site {} ({})", site.key, site.url);
        Self {
            site,
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), Some(2.0)),
            cache: cache::PerfCache::new(),
        }
    }
}

impl Mccms {
    fn fetch_text(&self, url: &str, xhr: bool) -> Result<String> {
        log::debug!("{NAME}: GET ({}) {url}", self.site.key);
        let referer = self.site.referer();
        let headers: Vec<(&str, &str)> = if xhr {
            vec![("X-Requested-With", "XMLHttpRequest"), ("Referer", &referer)]
        } else {
            vec![("Referer", &referer)]
        };
        self.client
            .fetch_text_with_headers(url, &headers)
            .with_context(|| format!("{}: requesting {url}", self.site.key))
    }

    fn fetch_json<T: for<'de> Deserialize<'de>>(&self, url: &str) -> Result<T> {
        let body = self.fetch_text(url, true)?;
        serde_json::from_str(&body).with_context(|| format!("{}: decoding JSON {url}", self.site.key))
    }

    fn fetch_document(&self, url: &str) -> Result<Html> {
        Ok(Html::parse_document(&self.fetch_text(url, false)?))
    }

    fn api_list(&self, page: i64, extra: &str) -> Result<Vec<MangaDto>> {
        let url = format!(
            "{}/api/data/comic?page={}&size={PAGE_SIZE}{extra}",
            self.site.base(),
            page.max(1)
        );
        let response: ApiResponse<Vec<MangaDto>> = self.fetch_json(&url)?;
        if response.code != 1 {
            bail!("{}: listing API rejected the request ({url})", self.site.key);
        }
        Ok(response.data.unwrap_or_default())
    }

    fn list(&self, page: i64, order: &str) -> Result<Vec<MangaInfo>> {
        let entries = self.api_list(page, &format!("&order={order}"))?;
        Ok(entries.into_iter().map(|manga| self.to_manga(manga)).collect())
    }

    fn to_manga(&self, manga: MangaDto) -> MangaInfo {
        MangaInfo {
            source_id: self.site.id,
            title: manga.name,
            author: manga
                .author
                .split(['/', ','])
                .map(str::trim)
                .filter(|author| !author.is_empty())
                .map(str::to_string)
                .collect(),
            genre: manga.tags,
            status: status_name(&manga.serialize),
            description: (!manga.content.trim().is_empty()).then(|| manga.content.trim().to_string()),
            path: clean_path(&manga.url),
            cover_url: manga.pic,
        }
    }

    fn manga_id_from(&self, document: &Html) -> Option<String> {
        let anchor = scraper::Selector::parse("a[href^='/chapter_']").ok()?;
        for link in document.select(&anchor) {
            let href = link.value().attr("href")?;
            let rest = href.strip_prefix("/chapter_")?;
            let id = rest
                .chars()
                .take_while(|character| character.is_ascii_digit())
                .collect::<String>();
            if !id.is_empty() {
                return Some(id);
            }
        }
        None
    }

    fn chapter_list(&self, manga_id: &str) -> Result<Vec<ChapterInfo>> {
        let base = self.site.base();
        let dates: ApiResponse<Vec<ApiChapterDate>> =
            self.fetch_json(&format!("{base}/api/data/chapter?mid={manga_id}"))?;
        let mut date_map = std::collections::HashMap::new();
        for date in dates.data.unwrap_or_default() {
            date_map.insert(date.id, timestamp(&date.addtime));
        }
        let response: ApiResponse<Vec<ApiChapter>> =
            self.fetch_json(&format!("{base}/api/comic/chapter?mid={manga_id}"))?;
        let chapters = response.data.unwrap_or_default();
        let mut chapters: Vec<ChapterInfo> = chapters
            .into_iter()
            .map(|chapter| ChapterInfo {
                source_id: self.site.id,
                title: chapter.name,
                path: clean_path(&chapter.link),
                number: 0.0,
                scanlator: None,
                uploaded: date_map.get(&chapter.id).copied().unwrap_or(0),
            })
            .collect();
        chapters.reverse();
        if chapters.is_empty() {
            bail!("{NAME}: no chapters for manga {manga_id}");
        }
        Ok(chapters)
    }
}

impl Extension for Mccms {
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
            self.list(page, "hits")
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
            self.list(page, "addtime")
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
                return self.get_popular_manga(page);
            }
            let entries = self.api_list(page, &format!("&key={}", urlencoding::encode(query)))?;
            Ok(entries.into_iter().map(|manga| self.to_manga(manga)).collect())
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let url = format!("{}{}", self.site.base(), clean_path(&path));
        let document = self.fetch_document(&url)?;
        let meta = |property: &str| -> Option<String> {
            scraper::Selector::parse(&format!("meta[property='{property}']"))
                .ok()
                .and_then(|selector| document.select(&selector).next())
                .and_then(|element| element.value().attr("content"))
                .map(str::to_string)
        };
        let title = meta("og:title")
            .or_else(|| {
                document
                    .select(&scraper::Selector::parse("h1, .comic-title").ok()?)
                    .next()
                    .map(|element| element.text().collect::<String>().trim().to_string())
            })
            .filter(|title| !title.is_empty())
            .ok_or_else(|| anyhow!("{}: no title at {url}", self.site.key))?;
        let cover_url = meta("og:image").unwrap_or_default();
        let description = meta("description").filter(|description| !description.is_empty());
        Ok(MangaInfo {
            source_id: self.site.id,
            title,
            author: Vec::new(),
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
            let url = format!("{}{}", self.site.base(), clean_path(&path));
            let document = self.fetch_document(&url)?;
            let manga_id = self
                .manga_id_from(&document)
                .ok_or_else(|| anyhow!("{}: manga id not found at {url}", self.site.key))?;
            self.chapter_list(&manga_id)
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
            let url = format!("{}{}", self.site.base(), clean_path(&path));
            let document = self.fetch_document(&url)?;
            let mut images: Vec<String> = Vec::new();
            if let Ok(selector) = scraper::Selector::parse("img.comic-image, .comic-content img") {
                for image in document.select(&selector) {
                    let source = image
                        .value()
                        .attr("data-src")
                        .or_else(|| image.value().attr("src"))
                        .map(str::trim)
                        .unwrap_or_default();
                    if source.is_empty() || source.starts_with("data:") {
                        continue;
                    }
                    let image = if source.starts_with("http") {
                        source.to_string()
                    } else {
                        format!("{}/{}", self.site.base(), source.trim_start_matches('/'))
                    };
                    if !images.contains(&image) {
                        images.push(image);
                    }
                }
            }
            if images.is_empty() {
                bail!("{NAME}: no page images at {url}");
            }
            Ok(images)
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_chapter(&__key, __ref);
        }
        __value
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        extension_utils::fetch_direct_image(
            &self.client,
            NAME,
            url,
            &self.site.referer(),
            NAME,
        )
    }
}
