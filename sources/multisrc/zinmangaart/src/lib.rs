//! **ZinMangaArt multisrc** — one Rust plugin for the Keiyoushi sources built
//! on `lib-multisrc/zinmangaart` (7 configured sites, Madara-like WordPress).
//!
//! Site selection: installed file name (`lib<key>.so`) → `TANOSHI_MULTISRC_SITE`
//! → `/proc/self/cmdline` `--plugin <path>` → `dladdr`.
//!
//! Endpoints (verified live on zinmanga.art / clanmanhwa.com):
//! - popular: `GET {search_path}?s=&post_type=wp-manga&orderby=views`
//! - latest: `GET {search_path}?s=&post_type=wp-manga&orderby=latest`
//! - search: `GET {search_path}?s=<q>&post_type=wp-manga&orderby=latest` (page N → `page/N/`)
//! - details: `GET /manga/<slug>/` (title, genres, ld+json authors, status, description)
//! - chapters: `GET /api/comics/<slug>/chapters?per_page=100&order=desc&page=N`
//! - pages: `GET /manga/<slug>/<chapter_slug>/` → `.reading-content .page-break img`
//!
//! `MangaInfo.path` is `"/manga/<slug>"`, `ChapterInfo.path` is
//! `"/manga/<slug>/<chapter_slug>/"`, so both legacy and current URL layouts
//! resolve through the same stored paths.

use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use scraper::{Html, Selector};
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

extension_utils::export_extension!(register, ZinMangaArt, NAME);

const NAME: &str = "ZinMangaArt";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";
const MAX_CHAPTER_PAGES: i64 = 100;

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
    #[serde(default = "default_search_path")]
    pub search_path: String,
}

fn default_lang() -> String {
    "en".to_string()
}

fn default_search_path() -> String {
    "/".to_string()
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

fn sel(pattern: &str) -> Selector {
    Selector::parse(pattern).expect("static selector")
}

fn clean_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn absolute(base: &str, href: &str) -> String {
    let href = href.trim();
    if href.starts_with("http://") || href.starts_with("https://") {
        href.to_string()
    } else if href.starts_with('/') {
        format!("{base}{href}")
    } else {
        format!("{base}/{href}")
    }
}

fn slug_from_manga_url(href: &str) -> Option<String> {
    let href = href.split(['?', '#']).next().unwrap_or(href);
    let after = href.split_once("/manga/").map(|(_, rest)| rest)?;
    let slug = after.split('/').next().unwrap_or_default().trim();
    (!slug.is_empty()).then(|| slug.to_string())
}

fn unescape(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&#039;", "'")
        .replace("&#39;", "'")
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
}

#[derive(Debug, serde::Deserialize)]
struct ChapterListResponse {
    data: ChapterData,
}

#[derive(Debug, serde::Deserialize)]
struct ChapterData {
    #[serde(default)]
    chapters: Vec<ChapterDto>,
    #[serde(rename = "last_page", default = "one")]
    last_page: i64,
}

fn one() -> i64 {
    1
}

#[derive(Debug, serde::Deserialize)]
struct ChapterDto {
    #[serde(rename = "chapter_name", default)]
    chapter_name: String,
    #[serde(rename = "chapter_slug", default)]
    chapter_slug: String,
    #[serde(rename = "chapter_num", default)]
    chapter_num: Option<f64>,
    #[serde(rename = "updated_at", default)]
    updated_at: Option<String>,
}

fn parse_millis(value: Option<&str>) -> i64 {
    value
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|date| date.timestamp_millis())
        .unwrap_or(0)
}

fn status_name(value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase();
    if value.is_empty() {
        return None;
    }
    Some(
        match value.as_str() {
            "ongoing" => "Ongoing",
            "completed" => "Completed",
            "drop" | "dropped" => "Cancelled",
            _ => "Unknown",
        }
        .to_string(),
    )
}

pub struct ZinMangaArt {
    site: Site,
    client: RateLimitedAgent,
}

impl Default for ZinMangaArt {
    fn default() -> Self {
        let site = selected_site();
        log::info!("{NAME}: selected site {} ({})", site.key, site.url);
        Self {
            site,
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), Some(1.0)),
        }
    }
}

impl ZinMangaArt {
    fn get_html(&self, url: &str) -> Result<Html> {
        log::debug!("{NAME}: GET {url}");
        let body = self
            .client
            .fetch_text_with_headers(url, &[("Referer", &format!("{}/", self.site.base()))])
            .with_context(|| format!("requesting {url}"))?;
        Ok(Html::parse_document(&body))
    }

    fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T> {
        log::debug!("{NAME}: GET {url}");
        let referer = format!("{}/", self.site.base());
        let body = self
            .client
            .fetch_text_with_headers(
                url,
                &[
                    ("Referer", referer.as_str()),
                    ("X-Requested-With", "XMLHttpRequest"),
                ],
            )
            .with_context(|| format!("requesting {url}"))?;
        serde_json::from_str(&body).with_context(|| format!("parsing {url}"))
    }

    fn listing_url(&self, page: i64, orderby: &str, query: &str) -> String {
        let mut url = format!("{}{}", self.site.base(), self.site.search_path);
        if page > 1 {
            if !url.ends_with('/') {
                url.push('/');
            }
            url.push_str(&format!("page/{page}/"));
        }
        format!(
            "{url}?s={}&post_type=wp-manga&orderby={orderby}",
            urlencoding::encode(query)
        )
    }

    fn parse_manga_list(&self, document: &Html) -> Vec<MangaInfo> {
        let items = sel("div.page-item-detail, div.c-tabs-item__content");
        let link_sel = sel(".post-title a, .widget-title a");
        let img_sel = sel("img");
        let mut mangas: Vec<MangaInfo> = Vec::new();
        for item in document.select(&items) {
            let Some(link) = item.select(&link_sel).next() else {
                continue;
            };
            let href = link.value().attr("href").unwrap_or_default();
            let Some(slug) = slug_from_manga_url(href) else {
                continue;
            };
            let title = clean_text(&link.text().collect::<Vec<_>>().join(" "));
            if title.is_empty() || mangas.iter().any(|existing| existing.path == format!("/manga/{slug}")) {
                continue;
            }
            let cover_url = item
                .select(&img_sel)
                .next()
                .map(|img| {
                    let value = img
                        .value()
                        .attr("data-backup")
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .or_else(|| {
                            img.value()
                                .attr("data-src")
                                .map(str::trim)
                                .filter(|value| !value.is_empty())
                        })
                        .or_else(|| {
                            img.value()
                                .attr("src")
                                .map(str::trim)
                                .filter(|value| !value.is_empty())
                        })
                        .unwrap_or_default();
                    absolute(&self.site.base(), value)
                })
                .unwrap_or_default();
            mangas.push(MangaInfo {
                source_id: self.site.id,
                title,
                author: Vec::new(),
                genre: Vec::new(),
                status: None,
                description: None,
                path: format!("/manga/{slug}"),
                cover_url,
            });
        }
        mangas
    }

    fn listing(&self, page: i64, orderby: &str, query: &str) -> Result<Vec<MangaInfo>> {
        let url = self.listing_url(page, orderby, query);
        let document = self.get_html(&url)?;
        Ok(self.parse_manga_list(&document))
    }

    fn manga_url(&self, path: &str) -> Result<String> {
        let path = path.trim();
        if path.starts_with("http://") || path.starts_with("https://") {
            return Ok(path.to_string());
        }
        if path.starts_with("/manga/") {
            let slug = path.trim_end_matches('/').rsplit('/').next().unwrap_or(path);
            return Ok(format!("{}/manga/{}/", self.site.base(), slug));
        }
        let slug = path.trim_matches('/').rsplit('/').next().unwrap_or(path);
        if slug.is_empty() {
            return Err(anyhow!("{NAME}: invalid manga path {path:?}"));
        }
        Ok(format!("{}/manga/{}/", self.site.base(), slug))
    }

    fn slug(path: &str) -> String {
        path.trim().trim_end_matches('/').rsplit('/').next().unwrap_or(path).to_string()
    }
}

impl Extension for ZinMangaArt {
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

    fn get_popular_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        self.listing(page, "views", "")
    }

    fn get_latest_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        self.listing(page, "latest", "")
    }

    fn search_manga(
        &self,
        page: i64,
        query: Option<String>,
        _filters: Option<Vec<Input>>,
    ) -> Result<Vec<MangaInfo>> {
        let query = query.unwrap_or_default();
        self.listing(page, "latest", query.trim())
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let url = self.manga_url(&path)?;
        let document = self.get_html(&url)?;
        let title = document
            .select(&sel("div.post-title h1"))
            .next()
            .map(|element| clean_text(&element.text().collect::<Vec<_>>().join(" ")))
            .filter(|title| !title.is_empty())
            .ok_or_else(|| anyhow!("{NAME}: missing title at {url}"))?;

        let cover_url = document
            .select(&sel(".summary_image img"))
            .next()
            .map(|img| {
                let value = img
                    .value()
                    .attr("data-backup")
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .or_else(|| {
                        img.value()
                            .attr("data-src")
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                    })
                    .or_else(|| {
                        img.value()
                            .attr("src")
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                    })
                    .unwrap_or_default();
                absolute(&self.site.base(), value)
            })
            .unwrap_or_default();

        let mut author: Vec<String> = Vec::new();
        for script in document.select(&sel("script[type=\"application/ld+json\"]")) {
            let raw: String = script.text().collect();
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw)
                && value.get("@type").and_then(|kind| kind.as_str()) == Some("Book")
                && let Some(authors) = value.get("author").and_then(|author| author.as_array())
            {
                for entry in authors {
                    if let Some(name) = entry.get("name").and_then(|name| name.as_str()) {
                        let name = unescape(name.trim());
                        if !name.is_empty() && !author.iter().any(|existing| existing == &name) {
                            author.push(name);
                        }
                    }
                }
                break;
            }
        }
        if author.is_empty() {
            for element in document.select(&sel(".author-content a")) {
                let name = unescape(&clean_text(&element.text().collect::<Vec<_>>().join(" ")));
                if !name.is_empty() && !author.iter().any(|existing| existing == &name) {
                    author.push(name);
                }
            }
        }

        let mut genre: Vec<String> = Vec::new();
        for element in document.select(&sel(".tab-summary .genres-content a")) {
            let name = clean_text(&element.text().collect::<Vec<_>>().join(" "));
            if !name.is_empty() && !genre.iter().any(|existing| existing == &name) {
                genre.push(name);
            }
        }

        let mut status_value = String::new();
        for item in document.select(&sel(".post-status .post-content_item")) {
            let heading = item
                .select(&sel(".summary-heading"))
                .next()
                .map(|element| clean_text(&element.text().collect::<Vec<_>>().join(" ")))
                .unwrap_or_default();
            if heading.to_lowercase().contains("status") {
                status_value = item
                    .select(&sel(".summary-content"))
                    .next()
                    .map(|element| clean_text(&element.text().collect::<Vec<_>>().join(" ")))
                    .unwrap_or_default();
                break;
            }
        }

        let description = document
            .select(&sel(".description-summary .summary__content"))
            .next()
            .and_then(extension_utils::description_text);

        let slug = Self::slug(&path);
        Ok(MangaInfo {
            source_id: self.site.id,
            title,
            author,
            genre,
            status: status_name(&status_value),
            description,
            path: format!("/manga/{slug}"),
            cover_url,
        })
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let slug = Self::slug(&path);
        let mut chapters: Vec<ChapterInfo> = Vec::new();
        let mut page = 1;
        let mut last_page = 1;
        while page <= last_page && page <= MAX_CHAPTER_PAGES {
            let url = format!(
                "{}/api/comics/{}/chapters?per_page=100&order=desc&page={page}",
                self.site.base(),
                urlencoding::encode(&slug)
            );
            let response: ChapterListResponse = self.get_json(&url)?;
            if page == 1 {
                last_page = response.data.last_page.max(1);
            }
            for chapter in response.data.chapters {
                if chapter.chapter_slug.trim().is_empty() {
                    continue;
                }
                let chapter_slug = chapter.chapter_slug.trim_matches('/');
                chapters.push(ChapterInfo {
                    source_id: self.site.id,
                    title: chapter.chapter_name.trim().to_string(),
                    path: format!("/manga/{slug}/{chapter_slug}/"),
                    number: chapter.chapter_num.unwrap_or(-1.0),
                    scanlator: None,
                    uploaded: parse_millis(chapter.updated_at.as_deref()),
                });
            }
            page += 1;
        }
        if chapters.is_empty() {
            bail!("{NAME}: no chapters found for {slug}");
        }
        Ok(chapters)
    }

    fn get_pages(&self, path: String) -> Result<Vec<String>> {
        let url = if path.trim().starts_with("http") {
            path.trim().to_string()
        } else if path.trim().starts_with('/') {
            format!("{}{}", self.site.base(), path.trim())
        } else {
            format!("{}/{}", self.site.base(), path.trim())
        };
        let document = self.get_html(&url)?;
        let mut pages: Vec<String> = Vec::new();
        for img in document.select(&sel(".reading-content .page-break img")) {
            let src = img
                .value()
                .attr("data-src")
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    img.value()
                        .attr("src")
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                });
            let Some(src) = src else { continue };
            let resolved = absolute(&self.site.base(), src);
            if resolved.contains("data:") || resolved.contains("placeholder") {
                continue;
            }
            pages.push(resolved);
        }
        if pages.is_empty() {
            bail!("{NAME}: no page images found at {url}");
        }
        Ok(pages)
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        let referer = format!("{}/", self.site.base());
        log::debug!("{NAME}: GET image {url}");
        self.client
            .fetch_image_with_headers(&url, Some(&referer), &[])
            .with_context(|| format!("downloading {url}"))
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn extracts_manga_slugs() {
        assert_eq!(
            slug_from_manga_url("https://www.zinmanga.art/manga/tales-of-demons-and-gods/").as_deref(),
            Some("tales-of-demons-and-gods")
        );
        assert_eq!(slug_from_manga_url("https://site/manga-genre/action"), None);
    }

    #[test]
    fn maps_statuses() {
        assert_eq!(status_name("Ongoing").as_deref(), Some("Ongoing"));
        assert_eq!(status_name("completed").as_deref(), Some("Completed"));
        assert_eq!(status_name("drop").as_deref(), Some("Cancelled"));
        assert_eq!(status_name(""), None);
    }
}
