//! DeDe (`https://www.dede.city`) — Rust port of the Keiyoushi Tachiyomi
//! extension (Vietnamese site; `story` and `cosplay` entries).
//!
//! HTML endpoints verified live:
//! - popular: `GET /category?type=trending&page=N`
//! - latest: `GET /category?type=latest&page=N`
//! - search: `GET /api/v1/search-comic?q=` → JSON `{status, html}` (HTML fragment),
//!   blank query falls back to the default category listing
//! - details + chapters: `GET /story/<slug>` (or `/cosplay/<slug>`)
//! - pages: `GET <chapter url>` → `.chapter-content img`
//!
//! Responses are cached in a small bounded TTL cache (300 s, 64 entries).

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use scraper::{ElementRef, Html, Selector};
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod cache;
use cache::TtlCache;

extension_utils::export_extension!(register, DeDe, NAME);

const ID: i64 = 9145562989892633100;
const NAME: &str = "DeDe";
const BASE: &str = "https://www.dede.city";
const ICON_URL: &str = "https://www.dede.city/favicon.ico";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";
const CACHE_ENTRIES: usize = 64;
const CACHE_TTL_SECS: u64 = 300;

#[derive(Debug, Deserialize)]
struct SearchResponse {
    #[serde(default)]
    status: bool,
    #[serde(default)]
    html: String,
}

pub struct DeDe {
    client: RateLimitedAgent,
    cache: TtlCache,
}

impl Default for DeDe {
    fn default() -> Self {
        Self {
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), Some(3.0)),
            cache: TtlCache::new(CACHE_ENTRIES, Duration::from_secs(CACHE_TTL_SECS)),
        }
    }
}

fn sel(pattern: &str) -> Selector {
    Selector::parse(pattern).expect("static selector")
}

fn clean_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn element_text(element: ElementRef<'_>) -> String {
    clean_text(&element.text().collect::<Vec<_>>().join(" "))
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

/// Stored identity: the site-relative path (`/story/<slug>` or `/cosplay/<slug>`).
fn path_of(href: &str) -> Option<String> {
    let href = href.trim();
    if href.is_empty() {
        return None;
    }
    let path = if let Some(rest) = href.strip_prefix("http://").or_else(|| href.strip_prefix("https://")) {
        rest.find('/').map(|index| &rest[index..]).unwrap_or("/")
    } else if href.starts_with('/') {
        href
    } else {
        return None;
    };
    let path = path.split(['?', '#']).next().unwrap_or(path);
    (!path.is_empty()).then(|| path.to_string())
}

fn chapter_number(text: &str) -> f64 {
    let lowered = text.to_lowercase();
    let start = lowered
        .find("chương")
        .map(|index| index + "chương".len())
        .or_else(|| lowered.find("chap").map(|index| index + "chap".len()));
    let Some(start) = start else {
        return -1.0;
    };
    let digits_start = lowered[start..]
        .find(|c: char| c.is_ascii_digit())
        .map(|index| start + index);
    let Some(digits_start) = digits_start else {
        return -1.0;
    };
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
    number.trim_end_matches('.').parse().unwrap_or(-1.0)
}

fn status_from(value: Option<String>) -> Option<String> {
    let value = value?.trim().to_lowercase();
    if value.is_empty() {
        return None;
    }
    Some(
        match value.as_str() {
            "còn tiếp" | "đang tiến hành" => "Ongoing",
            "hoàn thành" | "đã hoàn thành" => "Completed",
            "tạm dừng" | "tạm ngưng" => "Hiatus",
            _ => "Unknown",
        }
        .to_string(),
    )
}

fn info_value(document: &Html, label: &str) -> Option<String> {
    for row in document.select(&sel(".if-desc__rating")) {
        let title = row
            .select(&sel(".if-desc-title"))
            .next()
            .map(element_text)
            .unwrap_or_default();
        if title == label {
            let value = row
                .select(&sel(".if-desc-info"))
                .next()
                .map(element_text)
                .unwrap_or_default();
            let value = value.trim().to_string();
            if !value.is_empty() && value != "N/A" {
                return Some(value);
            }
        }
    }
    None
}

fn push_unique(values: &mut Vec<String>, value: &str) {
    let value = clean_text(value);
    if !value.is_empty() && !values.iter().any(|existing| existing == &value) {
        values.push(value);
    }
}

impl DeDe {
    fn cached_text(&self, url: &str) -> Result<String> {
        let started = std::time::Instant::now();
        if let Some(value) = self.cache.get(url) {
            log::info!(
                "{NAME}: cache hit {url} ({}ms)",
                started.elapsed().as_millis() as u64
            );
            return Ok(value);
        }
        log::debug!("{NAME}: GET {url}");
        let referer = format!("{BASE}/");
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
        self.cache.insert(url, body.clone());
        log::info!(
            "{NAME}: fetched {url} in {}ms",
            started.elapsed().as_millis() as u64
        );
        Ok(body)
    }

    fn listing_url(&self, page: i64, kind: &str, category: &str) -> String {
        format!(
            "{BASE}{category}?type={kind}&page={}",
            page.max(1)
        )
    }

    fn parse_manga_list(&self, html: &str) -> Vec<MangaInfo> {
        let document = Html::parse_document(html);
        let items = sel(".list-comic .comic-item");
        let link_sel = sel("a.comic-item__title");
        let img_sel = sel("a.comic-item__thumb img");
        let mut mangas: Vec<MangaInfo> = Vec::new();
        for item in document.select(&items) {
            let Some(link) = item.select(&link_sel).next() else {
                continue;
            };
            let href = link.value().attr("href").unwrap_or_default();
            if !href.contains("/story/") && !href.contains("/cosplay/") {
                continue;
            }
            let title = element_text(link);
            if title.is_empty() {
                continue;
            }
            let Some(path) = path_of(href) else { continue };
            let cover_url = item
                .select(&img_sel)
                .next()
                .and_then(|img| img.value().attr("src"))
                .map(|src| absolute(BASE, src))
                .unwrap_or_default();
            mangas.push(MangaInfo {
                source_id: ID,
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

    fn manga_list(&self, page: i64, kind: &str, category: &str) -> Result<Vec<MangaInfo>> {
        let url = self.listing_url(page, kind, category);
        let html = self.cached_text(&url)?;
        Ok(self.parse_manga_list(&html))
    }

    fn search(&self, query: &str) -> Result<Vec<MangaInfo>> {
        let url = format!(
            "{BASE}/api/v1/search-comic?q={}",
            urlencoding::encode(query.trim())
        );
        let body = self.cached_text(&url)?;
        let response: SearchResponse =
            serde_json::from_str(&body).with_context(|| format!("parsing search {query:?}"))?;
        if !response.status {
            return Ok(Vec::new());
        }
        let fragment = Html::parse_fragment(&response.html);
        let items = sel(".searchBox__result-item");
        let link_sel = sel("a.searchBox__result-thumb");
        let title_sel = sel("a.searchBox__result-title");
        let img_sel = sel("img");
        let mut mangas: Vec<MangaInfo> = Vec::new();
        for item in fragment.select(&items) {
            let Some(link) = item.select(&link_sel).next() else {
                continue;
            };
            let href = link.value().attr("href").unwrap_or_default();
            if !href.contains("/story/") && !href.contains("/cosplay/") {
                continue;
            }
            let title = item
                .select(&title_sel)
                .next()
                .and_then(|node| node.value().attr("title"))
                .map(clean_text)
                .filter(|title| !title.is_empty());
            let Some(title) = title else { continue };
            let Some(path) = path_of(href) else { continue };
            let cover_url = item
                .select(&img_sel)
                .next()
                .and_then(|img| img.value().attr("src"))
                .map(|src| absolute(BASE, src))
                .unwrap_or_default();
            if mangas.iter().any(|existing| existing.path == path) {
                continue;
            }
            mangas.push(MangaInfo {
                source_id: ID,
                title,
                author: Vec::new(),
                genre: Vec::new(),
                status: None,
                description: None,
                path,
                cover_url,
            });
        }
        Ok(mangas)
    }

    fn detail_html(&self, path: &str) -> Result<(String, Html)> {
        let url = absolute(BASE, path);
        let html = self.cached_text(&url)?;
        let document = Html::parse_document(&html);
        Ok((url, document))
    }

    fn parse_detail(&self, document: &Html, path: &str) -> Result<MangaInfo> {
        let title = document
            .select(&sel(".if-desc__title h1"))
            .next()
            .map(|element| element_text(element))
            .filter(|title| !title.is_empty())
            .or_else(|| {
                document
                    .select(&sel("h1.h3-title"))
                    .next()
                    .map(|element| element_text(element))
                    .filter(|title| !title.is_empty())
            })
            .ok_or_else(|| anyhow!("{NAME}: missing manga title on {path}"))?;

        let author = info_value(document, "Tác giả")
            .map(|value| vec![value])
            .unwrap_or_default();
        let status = status_from(info_value(document, "Trạng thái"));

        let mut genres: Vec<String> = Vec::new();
        for element in document.select(&sel(".breadcumb_child a.breadcrumb-item")) {
            if element
                .value()
                .attr("href")
                .map(|href| href.contains("/category/"))
                .unwrap_or(false)
            {
                push_unique(&mut genres, &element_text(element));
            }
        }
        for element in document.select(&sel(".if-desc__tag a.story-info__tags-item")) {
            push_unique(&mut genres, &element_text(element));
        }

        let mut description_parts: Vec<String> = Vec::new();
        if let Some(rating) = document
            .select(&sel("#rating-score"))
            .next()
            .map(|element| element_text(element))
            .and_then(|text| text.parse::<f64>().ok())
        {
            description_parts.push(format!("Rating: {rating}/5"));
        }
        if let Some(views) = document
            .select(&sel(".if-desc__interact a"))
            .next()
            .map(|element| element_text(element))
            .filter(|text| !text.is_empty())
        {
            description_parts.push(format!("Lượt xem: {views}"));
        }
        let summary = document
            .select(&sel(".if-left-container"))
            .find(|container| {
                container
                    .select(&sel(".h3-title"))
                    .next()
                    .map(|element| element_text(element) == "Tóm tắt")
                    .unwrap_or(false)
            })
            .and_then(|container| container.select(&sel(".if-left__desc")).next())
            .and_then(extension_utils::description_text);
        if let Some(summary) = summary {
            description_parts.push(summary);
        }
        let description = if description_parts.is_empty() {
            None
        } else {
            Some(description_parts.join("\n\n"))
        };

        let cover_url = document
            .select(&sel(".if-thumbnail-img img"))
            .next()
            .and_then(|img| img.value().attr("src"))
            .map(|src| absolute(BASE, src))
            .unwrap_or_default();

        Ok(MangaInfo {
            source_id: ID,
            title,
            author,
            genre: genres,
            status,
            description,
            path: path.to_string(),
            cover_url,
        })
    }
}

impl Extension for DeDe {
    fn get_source_info(&self) -> SourceInfo {
        SourceInfo {
            id: ID,
            name: NAME.to_string(),
            url: BASE.to_string(),
            version: VERSION,
            icon: ICON_URL,
            languages: Lang::Single("vi".to_string()),
            nsfw: true,
        }
    }

    fn get_popular_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        self.manga_list(page, "trending", "/category")
    }

    fn get_latest_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        self.manga_list(page, "latest", "/category")
    }

    fn search_manga(
        &self,
        page: i64,
        query: Option<String>,
        _filters: Option<Vec<Input>>,
    ) -> Result<Vec<MangaInfo>> {
        let query = query.unwrap_or_default();
        let query = query.trim();
        if !query.is_empty() {
            if page > 1 {
                return Ok(Vec::new());
            }
            return self.search(query);
        }
        self.manga_list(page, "latest", "/category/truyen-tranh-han-quoc")
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let path = path.trim().to_string();
        let (_, document) = self.detail_html(&path)?;
        self.parse_detail(&document, &path)
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let path = path.trim().to_string();
        let (_, document) = self.detail_html(&path)?;
        let items = sel(".story-chapter__item");
        let link_sel = sel("a.story-chapter__link");
        let span_sel = sel("span");
        let mut chapters: Vec<ChapterInfo> = Vec::new();
        for item in document.select(&items) {
            let Some(link) = item
                .select(&link_sel)
                .next()
                .or_else(|| (item.value().name() == "a").then_some(item))
            else {
                continue;
            };
            let Some(href) = link.value().attr("href").map(str::to_string) else {
                continue;
            };
            let href = absolute(BASE, &href);
            let name = link
                .value()
                .attr("title")
                .map(clean_text)
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| element_text(link));
            if name.is_empty() {
                continue;
            }
            let Some(chapter_path) = path_of(&href) else { continue };
            let date_text = item
                .select(&span_sel)
                .last()
                .map(|span| element_text(span))
                .unwrap_or_default();
            let uploaded = chrono::NaiveDate::parse_from_str(date_text.trim(), "%d/%m/%Y")
                .ok()
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .map(|naive| (naive.and_utc().timestamp() + 7 * 3600) * 1000)
                .unwrap_or(0);
            chapters.push(ChapterInfo {
                source_id: ID,
                title: name.clone(),
                path: chapter_path,
                number: chapter_number(&name),
                scanlator: None,
                uploaded,
            });
        }
        if chapters.is_empty() {
            bail!("{NAME}: no chapters found on {path}");
        }
        Ok(chapters)
    }

    fn get_pages(&self, path: String) -> Result<Vec<String>> {
        let url = absolute(BASE, path.trim());
        let html = self.cached_text(&url)?;
        let document = Html::parse_document(&html);
        let mut pages: Vec<String> = Vec::new();
        for img in document.select(&sel(".chapter-content img")) {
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
            let resolved = absolute(BASE, src);
            if !pages.iter().any(|existing| existing == &resolved) {
                pages.push(resolved);
            }
        }
        if pages.is_empty() {
            bail!("{NAME}: no page images found at {url}");
        }
        Ok(pages)
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        let referer = format!("{BASE}/");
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
    fn extracts_paths() {
        assert_eq!(path_of("/story/abc"), Some("/story/abc".to_string()));
        assert_eq!(
            path_of("https://www.dede.city/story/abc?x=1"),
            Some("/story/abc".to_string())
        );
        assert_eq!(path_of(""), None);
    }

    #[test]
    fn parses_chapter_numbers() {
        assert_eq!(chapter_number("Chương 1-7"), 1.0);
        assert_eq!(chapter_number("Chương 12.5"), 12.5);
        assert_eq!(chapter_number("Triệu Đông Cơ Chương 5"), 5.0);
        assert_eq!(chapter_number("Oneshot"), -1.0);
    }

    #[test]
    fn maps_statuses() {
        assert_eq!(status_from(Some("Còn tiếp".into())).as_deref(), Some("Ongoing"));
        assert_eq!(status_from(Some("Hoàn thành".into())).as_deref(), Some("Completed"));
        assert_eq!(status_from(Some("Tạm dừng".into())).as_deref(), Some("Hiatus"));
        assert_eq!(status_from(None), None);
    }
}
