//! **PizzaReader multisrc** — one Rust plugin covering the Keiyoushi
//! `pizzareader` theme sources (reader.hastateam.com, bluesolo.org,
//! manga-corporation.com, gtothegreatsite, lupiteam.net, phoenixscans.com,
//! tuttoanimemanga.net, …).
//!
//! The theme is a thin wrapper over the shared JSON API exposed by every site:
//! - `GET /api/comics` -> `{comics:[…]}` (popular; latest = same list filtered
//!   to comics with a last chapter and sorted by `last_chapter.published_on`);
//! - `GET /api/search/<query>` -> `{comics:[…]}`;
//! - `GET /api<comic.url>` -> `{comic:{…}}` (details + chapters);
//! - `GET /api<chapter.url>` -> `{chapter:{pages:[…]}}`.
//!
//! A Tanoshi plugin registers one source, so this binary is published once per
//! site and the installed file name selects the embedded site configuration.
//! `std::env::args()` is empty inside a `dlopen`ed library on Android/Termux,
//! so the key comes from `TANOSHI_MULTISRC_SITE`, `/proc/self/cmdline` and
//! finally `dladdr`.

use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod cache;

extension_utils::export_extension!(register, PizzaReader, NAME);

const NAME: &str = "PizzaReader";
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
}

impl Site {
    fn base(&self) -> String {
        self.url.trim_end_matches('/').to_string()
    }

    fn api(&self) -> String {
        format!("{}/api", self.base())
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

/* --------------------------------- DTOs --------------------------------- */

#[derive(Debug, Deserialize)]
struct ResultsDto {
    #[serde(default)]
    comics: Vec<ComicDto>,
}

#[derive(Debug, Deserialize)]
struct ResultDto {
    #[serde(default)]
    comic: Option<ComicDto>,
}

#[derive(Debug, Deserialize)]
struct ReaderDto {
    #[serde(default)]
    chapter: Option<ChapterDto>,
}

#[derive(Debug, Deserialize)]
struct ComicDto {
    #[serde(default)]
    title: String,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    artist: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    genres: Vec<GenreDto>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    thumbnail: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    chapters: Vec<ChapterDto>,
    #[serde(default)]
    last_chapter: Option<ChapterDto>,
}

#[derive(Debug, Deserialize)]
struct GenreDto {
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct ChapterDto {
    #[serde(default)]
    chapter: Option<i64>,
    #[serde(default)]
    subchapter: Option<i64>,
    #[serde(default)]
    full_title: String,
    #[serde(default)]
    pages: Vec<String>,
    #[serde(default)]
    published_on: String,
    #[serde(default)]
    teams: Vec<Option<TeamDto>>,
    #[serde(default)]
    url: String,
}

#[derive(Debug, Deserialize)]
struct TeamDto {
    #[serde(default)]
    name: String,
}

fn plain_title(title: &str) -> String {
    title.trim().to_string()
}

fn status_of(comic: &ComicDto) -> Option<String> {
    let status = comic.status.as_deref().unwrap_or("");
    let value = if status.starts_with("In cors") || status.starts_with("On goin") {
        "Ongoing"
    } else if status.starts_with("Complet") || status.starts_with("Conclus") || status.starts_with("Conclud") {
        "Completed"
    } else if status.starts_with("Licenzi") || status.starts_with("License") {
        "Licensed"
    } else {
        return None;
    };
    Some(value.to_string())
}

fn manga_from_comic(site: &Site, comic: &ComicDto) -> MangaInfo {
    MangaInfo {
        source_id: site.id,
        title: plain_title(&comic.title),
        author: comic
            .author
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .map(|value| vec![value.to_string()])
            .unwrap_or_default(),
        genre: comic
            .genres
            .iter()
            .map(|genre| genre.name.clone())
            .filter(|name| !name.is_empty())
            .collect(),
        status: status_of(comic),
        description: comic
            .description
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string),
        path: comic.url.clone(),
        cover_url: comic.thumbnail.clone(),
    }
}

fn chapter_from_dto(chapter: &ChapterDto) -> ChapterInfo {
    let number = chapter.chapter.unwrap_or(-1) as f64
        + format!(
            "0.{}",
            chapter.subchapter.unwrap_or(0).to_string()
        )
        .parse::<f64>()
        .unwrap_or(0.0);
    let scanlator = chapter
        .teams
        .iter()
        .flatten()
        .map(|team| team.name.clone())
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>();
    ChapterInfo {
        source_id: 0, // replaced by the caller
        title: if chapter.full_title.is_empty() {
            "Chapter".to_string()
        } else {
            chapter.full_title.clone()
        },
        path: chapter.url.clone(),
        number,
        scanlator: if scanlator.is_empty() {
            None
        } else {
            Some(scanlator.join(" & "))
        },
        uploaded: parse_datetime(&chapter.published_on),
    }
}

fn parse_datetime(raw: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(raw.trim())
        .map(|date| date.timestamp())
        .unwrap_or(0)
}

pub struct PizzaReader {
    site: Site,
    client: RateLimitedAgent,
    cache: cache::PerfCache,
}

impl Default for PizzaReader {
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

impl PizzaReader {
    fn api_get(&self, path: &str) -> Result<String> {
        let url = format!("{}{}", self.site.api(), path);
        log::debug!("{NAME}: GET {url}");
        let referer = self.site.referer();
        let headers = [
            ("Accept", "application/json"),
            ("X-Requested-With", "XMLHttpRequest"),
            ("Referer", referer.as_str()),
        ];
        self.client
            .fetch_text_with_headers(&url, &headers)
            .with_context(|| format!("{}: requesting {url}", self.site.key))
    }

    fn comic_detail(&self, path: &str) -> Result<ComicDto> {
        let body = self.api_get(path)?;
        let parsed: ResultDto = serde_json::from_str(&body)
            .with_context(|| format!("{}: parsing comic {path}", self.site.key))?;
        parsed
            .comic
            .ok_or_else(|| anyhow!("{}: comic missing in {path}", self.site.key))
    }

    fn results(&self, path: &str) -> Result<Vec<MangaInfo>> {
        let body = self.api_get(path)?;
        let parsed: ResultsDto = serde_json::from_str(&body)
            .with_context(|| format!("{}: parsing comics {path}", self.site.key))?;
        Ok(parsed
            .comics
            .iter()
            .map(|comic| manga_from_comic(&self.site, comic))
            .collect())
    }
}

impl Extension for PizzaReader {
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

    fn get_popular_manga(&self, _page: i64) -> Result<Vec<MangaInfo>> {
        let __key = format!("popular:{}", _page.max(1));
        if let Some(__cached) = self.cache.get_listing::<Vec<MangaInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<MangaInfo>> = (move || -> Result<Vec<MangaInfo>> {
            self.results("/comics")
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn get_latest_manga(&self, _page: i64) -> Result<Vec<MangaInfo>> {
        let __key = format!("latest:{}", _page.max(1));
        if let Some(__cached) = self.cache.get_listing::<Vec<MangaInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<MangaInfo>> = (move || -> Result<Vec<MangaInfo>> {
            let body = self.api_get("/comics")?;
            let parsed: ResultsDto = serde_json::from_str(&body)
                .with_context(|| format!("{}: parsing comics", self.site.key))?;
            let mut comics: Vec<&ComicDto> = parsed
                .comics
                .iter()
                .filter(|comic| comic.last_chapter.is_some())
                .collect();
            comics.sort_by(|left, right| {
                let left = left
                    .last_chapter
                    .as_ref()
                    .map(|chapter| chapter.published_on.clone())
                    .unwrap_or_default();
                let right = right
                    .last_chapter
                    .as_ref()
                    .map(|chapter| chapter.published_on.clone())
                    .unwrap_or_default();
                right.cmp(&left)
            });
            Ok(comics
                .into_iter()
                .take(10)
                .map(|comic| manga_from_comic(&self.site, comic))
                .collect())
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn search_manga(
        &self,
        _page: i64,
        query: Option<String>,
        _filters: Option<Vec<Input>>,
    ) -> Result<Vec<MangaInfo>> {
        let __key = format!("search:{}:{}", query.clone().unwrap_or_default().trim().to_lowercase(), _page.max(1));
        if let Some(__cached) = self.cache.get_listing::<Vec<MangaInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<MangaInfo>> = (move || -> Result<Vec<MangaInfo>> {
            let query = query.unwrap_or_default();
            self.results(&format!("/search/{}", urlencoding::encode(query.trim())))
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let comic = self.comic_detail(&path)?;
        Ok(manga_from_comic(&self.site, &comic))
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let __key = format!("chapters:{}", path.trim());
        if let Some(__cached) = self.cache.get_chapter::<Vec<ChapterInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<ChapterInfo>> = (move || -> Result<Vec<ChapterInfo>> {
            let comic = self.comic_detail(&path)?;
            let mut chapters: Vec<ChapterInfo> = comic
                .chapters
                .iter()
                .map(|chapter| {
                    let mut info = chapter_from_dto(chapter);
                    info.source_id = self.site.id;
                    info
                })
                .collect();
            if chapters.is_empty() {
                return Err(anyhow!("{}: no chapters for {path}", self.site.key));
            }
            chapters.reverse();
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
            let body = self.api_get(&path)?;
            let parsed: ReaderDto = serde_json::from_str(&body)
                .with_context(|| format!("{}: parsing pages {path}", self.site.key))?;
            let pages: Vec<String> = parsed
                .chapter
                .map(|chapter| {
                    chapter
                        .pages
                        .into_iter()
                        .filter(|page| !page.trim().is_empty())
                        .collect()
                })
                .unwrap_or_default();
            if pages.is_empty() {
                return Err(anyhow!("{}: no pages for {path}", self.site.key));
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
