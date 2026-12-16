//! **SoloManga multisrc** — one Rust plugin for the Keiyoushi "single manga
//! per site" theme (`lib-multisrc/solomanga`, 6 configured sites).
//!
//! Every site is a WordPress one-manga blog: the front page is the series page
//! and also carries the chapter list widget. Site selection uses the multisrc
//! rule: installed file name (`lib<key>.so`) → `TANOSHI_MULTISRC_SITE` →
//! `/proc/self/cmdline` `--plugin <path>` → `dladdr`.
//!
//! - popular: the single manga (the theme has no catalogue)
//! - latest: also the single manga (upstream throws "unsupported"; Tanoshi
//!   expects a list, so the one entry is returned for both)
//! - search: the single manga when its title matches the query
//! - details/chapters: `GET {base}/` (`og:image`/`og:description`; chapters from
//!   the site's chapter-list selector)
//! - pages: `GET <chapter url>` → `.entry-content img, .post-single-content img`
//!   (`data-src` → `data-lazy-src` → `srcset` → `src`), filtered to image hosts

use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use scraper::{Html, Selector};
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod cache;

extension_utils::export_extension!(register, SoloManga, NAME);

const NAME: &str = "SoloManga";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";
const DEFAULT_CHAPTER_SELECTOR: &str = "#ceo_latest_comics_widget-3 a";
const BLOGGER_HOSTS: [&str; 2] = ["blogger.googleusercontent.com", "bp.blogspot.com"];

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
    /// Title of the one manga this source offers.
    pub manga_title: String,
    #[serde(default)]
    pub chapter_selector: Option<String>,
    #[serde(default)]
    pub image_hosts: Vec<String>,
    /// Some image hosts 403 when a site Referer is sent.
    #[serde(default)]
    pub no_referer: bool,
    /// Chapter link text lives in a child `<span>` (one site override).
    #[serde(default)]
    pub chapter_name_span: bool,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub genre: Option<String>,
    #[serde(default)]
    pub description_override: Option<String>,
}

fn default_lang() -> String {
    "en".to_string()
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

    fn chapter_selector(&self) -> &str {
        self.chapter_selector
            .as_deref()
            .unwrap_or(DEFAULT_CHAPTER_SELECTOR)
    }

    /// Registrable-ish part of the host (`w9.kaijimanga.com` → `kaijimanga.com`).
    fn domain(&self) -> String {
        let base = self.base();
        let host = base
            .split("://")
            .nth(1)
            .unwrap_or_default()
            .split('/')
            .next()
            .unwrap_or_default();
        host.split_once('.')
            .map(|(_, rest)| rest)
            .unwrap_or(host)
            .to_string()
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

pub struct SoloManga {
    site: Site,
    client: RateLimitedAgent,
    cache: cache::PerfCache,
}

impl Default for SoloManga {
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

/// The single manga entry this source exposes.
fn single_manga(site: &Site) -> MangaInfo {
    MangaInfo {
        source_id: site.id,
        title: site.manga_title.clone(),
        author: Vec::new(),
        genre: Vec::new(),
        status: None,
        description: None,
        path: "/".to_string(),
        cover_url: String::new(),
    }
}

/// Find the first `Chapter N` / `Ch. N` number in a chapter label.
fn parse_chapter_number(text: &str) -> Option<f64> {
    let lowered = text.to_lowercase();
    let start = lowered
        .find("chapter")
        .map(|index| index + "chapter".len())
        .or_else(|| lowered.find("ch.").map(|index| index + "ch.".len()))
        .or_else(|| lowered.find("ch ").map(|index| index + "ch ".len()))?;
    let digits_start = lowered[start..]
        .find(|c: char| c.is_ascii_digit())?
        + start;
    let mut number = String::new();
    let mut seen_dot = false;
    for character in lowered[digits_start..].chars() {
        if character.is_ascii_digit() {
            number.push(character);
        } else if character == '.' && !seen_dot {
            seen_dot = true;
            number.push(character);
        } else {
            break;
        }
    }
    number.trim_end_matches('.').parse().ok()
}

fn absolute_url(base: &str, href: &str) -> String {
    let href = href.trim();
    if href.starts_with("http://") || href.starts_with("https://") {
        href.to_string()
    } else if href.starts_with('/') {
        format!("{base}{href}")
    } else {
        format!("{base}/{href}")
    }
}

impl SoloManga {
    fn get_page(&self, url: &str) -> Result<Html> {
        log::debug!("{NAME}: GET {url}");
        let body = self
            .client
            .fetch_text_with_headers(url, &[("Referer", &self.site.referer())])
            .with_context(|| format!("requesting {url}"))?;
        Ok(Html::parse_document(&body))
    }

    fn homepage(&self) -> Result<Html> {
        self.get_page(&format!("{}/", self.site.base()))
    }

    fn details(&self, document: &Html) -> MangaInfo {
        let mut manga = single_manga(&self.site);
        let og_image = Selector::parse("meta[property='og:image']").expect("static selector");
        let og_description =
            Selector::parse("meta[property='og:description']").expect("static selector");
        manga.cover_url = document
            .select(&og_image)
            .next()
            .and_then(|element| element.value().attr("content"))
            .unwrap_or_default()
            .to_string();
        let description = self
            .site
            .description_override
            .clone()
            .or_else(|| {
                document
                    .select(&og_description)
                    .next()
                    .and_then(|element| element.value().attr("content"))
                    .map(str::to_string)
            })
            .filter(|description| !description.trim().is_empty());
        manga.description = description;
        let mut author = Vec::new();
        for name in [self.site.author.as_deref(), self.site.artist.as_deref()]
            .into_iter()
            .flatten()
        {
            let name = name.trim();
            if !name.is_empty() && !author.iter().any(|existing| existing == name) {
                author.push(name.to_string());
            }
        }
        manga.author = author;
        manga.genre = self
            .site
            .genre
            .as_deref()
            .map(|genre| {
                genre
                    .split(',')
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        manga.status = self.site.status.clone();
        manga
    }

    fn chapters(&self, document: &Html) -> Result<Vec<ChapterInfo>> {
        let selector = Selector::parse(self.site.chapter_selector()).expect("static selector");
        let span = Selector::parse("span").expect("static selector");
        let base = self.site.base();
        let chapters: Vec<ChapterInfo> = document
            .select(&selector)
            .filter_map(|element| {
                let href = element.value().attr("href")?;
                if href.trim().is_empty() {
                    return None;
                }
                let name = if self.site.chapter_name_span {
                    element
                        .select(&span)
                        .next()
                        .map(|span| span.text().collect::<String>())
                        .unwrap_or_else(|| element.text().collect())
                } else {
                    element.text().collect()
                };
                let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
                if name.is_empty() {
                    return None;
                }
                let number = parse_chapter_number(&name).unwrap_or(-1.0);
                Some(ChapterInfo {
                    source_id: self.site.id,
                    title: name,
                    path: absolute_url(&base, href),
                    number,
                    scanlator: None,
                    uploaded: 0,
                })
            })
            .collect();
        if chapters.is_empty() {
            return Err(anyhow!(
                "{NAME}: no chapters found with selector {:?}",
                self.site.chapter_selector()
            ));
        }
        Ok(chapters)
    }

    fn image_allowed(&self, url: &str) -> bool {
        if !url.starts_with("http") || url.contains("cropped-") {
            return false;
        }
        let domain = self.site.domain();
        BLOGGER_HOSTS.iter().any(|host| url.contains(host))
            || self.site.image_hosts.iter().any(|host| url.contains(host))
            || (!domain.is_empty() && url.contains(&domain))
    }
}

impl Extension for SoloManga {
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

    fn get_popular_manga(&self, _page: i64) -> Result<Vec<MangaInfo>> {
        let __key = format!("popular:{}", _page.max(1));
        if let Some(__cached) = self.cache.get_listing::<Vec<MangaInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<MangaInfo>> = (move || -> Result<Vec<MangaInfo>> {
            Ok(vec![single_manga(&self.site)])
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
            // The theme has a single manga and upstream marks "latest" unsupported;
            // return the same entry so the source works in every host surface.
            Ok(vec![single_manga(&self.site)])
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
            let query = query.trim();
            let manga = single_manga(&self.site);
            let matches = query.is_empty()
                || manga
                    .title
                    .to_lowercase()
                    .contains(&query.to_lowercase());
            Ok(if matches { vec![manga] } else { Vec::new() })
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn get_manga_detail(&self, _path: String) -> Result<MangaInfo> {
        let document = self.homepage()?;
        Ok(self.details(&document))
    }

    fn get_chapters(&self, _path: String) -> Result<Vec<ChapterInfo>> {
        let __key = format!("chapters:{}", _path.trim());
        if let Some(__cached) = self.cache.get_chapter::<Vec<ChapterInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<ChapterInfo>> = (move || -> Result<Vec<ChapterInfo>> {
            let document = self.homepage()?;
            self.chapters(&document)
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
            let url = path.trim();
            if url.is_empty() {
                return Err(anyhow!("{NAME}: empty chapter path"));
            }
            let document = self.get_page(url)?;
            let selector = Selector::parse(".entry-content img, .post-single-content img")
                .expect("static selector");
            let mut pages: Vec<String> = Vec::new();
            for element in document.select(&selector) {
                let candidate = element
                    .value()
                    .attr("data-src")
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .or_else(|| {
                        element
                            .value()
                            .attr("data-lazy-src")
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .map(str::to_string)
                    })
                    .or_else(|| {
                        element
                            .value()
                            .attr("srcset")
                            .map(|srcset| {
                                srcset
                                    .split(',')
                                    .next()
                                    .unwrap_or_default()
                                    .trim()
                                    .split(' ')
                                    .next()
                                    .unwrap_or_default()
                                    .to_string()
                            })
                            .filter(|value| !value.is_empty())
                    })
                    .or_else(|| {
                        element
                            .value()
                            .attr("src")
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .map(str::to_string)
                    });
                let Some(candidate) = candidate else { continue };
                if !self.image_allowed(&candidate) {
                    continue;
                }
                if !pages.iter().any(|existing| existing == &candidate) {
                    pages.push(candidate);
                }
            }
            if pages.is_empty() {
                return Err(anyhow!("{NAME}: no page images found at {url}"));
            }
            Ok(pages)
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_chapter(&__key, __ref);
        }
        __value
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        log::debug!("{NAME}: GET image {url}");
        let referer = self.site.referer();
        let bytes = if self.site.no_referer {
            self.client.fetch_image_with_headers(&url, None, &[])
        } else {
            self.client.fetch_image_with_headers(&url, Some(&referer), &[])
        };
        bytes.with_context(|| format!("downloading {url}"))
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn parses_chapter_numbers() {
        assert_eq!(parse_chapter_number("Chapter 12"), Some(12.0));
        assert_eq!(parse_chapter_number("Chapter 59.5"), Some(59.5));
        assert_eq!(parse_chapter_number("One Piece Chapter 1096"), Some(1096.0));
        assert_eq!(parse_chapter_number("Prologue"), None);
    }

    #[test]
    fn builds_absolute_chapter_urls() {
        assert_eq!(
            absolute_url("https://site.com", "/manga/x-chapter-1/"),
            "https://site.com/manga/x-chapter-1/"
        );
        assert_eq!(
            absolute_url("https://site.com", "manga/x-chapter-1/"),
            "https://site.com/manga/x-chapter-1/"
        );
        assert_eq!(
            absolute_url("https://site.com", "https://cdn/1.jpg"),
            "https://cdn/1.jpg"
        );
    }

    #[test]
    fn derives_site_domains() {
        let site = Site {
            key: "k".into(),
            name: "n".into(),
            url: "https://w9.kaijimanga.com".into(),
            id: 1,
            lang: "en".into(),
            nsfw: false,
            icon: None,
            manga_title: "t".into(),
            chapter_selector: None,
            image_hosts: Vec::new(),
            no_referer: false,
            chapter_name_span: false,
            author: None,
            artist: None,
            status: None,
            genre: None,
            description_override: None,
        };
        assert_eq!(site.domain(), "kaijimanga.com");
        assert_eq!(site.chapter_selector(), DEFAULT_CHAPTER_SELECTOR);
    }
}
