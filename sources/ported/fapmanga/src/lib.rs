//! FapManga (`https://fapmanga.com`) — Rust port of the Keiyoushi Tachiyomi
//! extension (Vietnamese NSFW manga site).
//!
//! HTML endpoints verified live:
//! - popular: `GET /truyen-hentai?sort=popular`
//! - latest: `GET /truyen-hentai`
//! - search: `GET /?s=<query>`
//! - details + chapters: `GET /truyen-hentai/<slug>`
//! - pages: `GET <chapter url>` → `#reader img`
//!
//! List entries are `article.manga-card`; details come from `.manga-hero-*`;
//! chapter list is `#chapterList .chapter-list-item`; page images are served
//! from `cdn.fapmanga.com` (query string stripped like the original).
//!
//! Responses are cached in a small bounded TTL cache (300 s, 64 entries).

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use scraper::{ElementRef, Html, Selector};
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod cache;
use cache::TtlCache;

extension_utils::export_extension!(register, FapManga, NAME);

const ID: i64 = 8874628939406641898;
const NAME: &str = "FapManga";
const BASE: &str = "https://fapmanga.com";
const ICON_URL: &str = "https://fapmanga.com/favicon.ico";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";
const CACHE_ENTRIES: usize = 64;
const CACHE_TTL_SECS: u64 = 300;

pub struct FapManga {
    client: RateLimitedAgent,
    cache: TtlCache,
}

impl Default for FapManga {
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

fn element_text(element: &ElementRef<'_>) -> String {
    clean_text(&element.text().collect::<Vec<_>>().join(" "))
}

fn absolute(href: &str) -> String {
    let href = href.trim();
    if href.starts_with("http://") || href.starts_with("https://") {
        href.to_string()
    } else if href.starts_with('/') {
        format!("{BASE}{href}")
    } else {
        format!("{BASE}/{href}")
    }
}

fn without_query(url: &str) -> String {
    url.split(['?', '#']).next().unwrap_or(url).to_string()
}

fn path_of(href: &str) -> Option<String> {
    let href = href.trim();
    if href.is_empty() {
        return None;
    }
    let path = if let Some(rest) = href
        .strip_prefix("http://")
        .or_else(|| href.strip_prefix("https://"))
    {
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
    let Some(digits_start) = lowered[start..]
        .find(|c: char| c.is_ascii_digit())
        .map(|index| start + index)
    else {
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

impl FapManga {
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

    fn listing_url(&self, page: i64, sort: Option<&str>) -> String {
        let mut params: Vec<String> = Vec::new();
        if let Some(sort) = sort {
            params.push(format!("sort={sort}"));
        }
        if page > 1 {
            params.push(format!("page={page}"));
        }
        if params.is_empty() {
            format!("{BASE}/truyen-hentai")
        } else {
            format!("{BASE}/truyen-hentai?{}", params.join("&"))
        }
    }

    fn parse_manga_list(&self, html: &str) -> Vec<MangaInfo> {
        let document = Html::parse_document(html);
        let cards = sel("article.manga-card");
        let link_sel = sel("a.manga-card-link");
        let title_sel = sel(".title");
        let img_sel = sel("img");
        let mut mangas: Vec<MangaInfo> = Vec::new();
        for card in document.select(&cards) {
            let Some(link) = card.select(&link_sel).next() else {
                continue;
            };
            let href = link.value().attr("href").unwrap_or_default();
            let slug = href
                .split(['?', '#'])
                .next()
                .unwrap_or(href)
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_string();
            if slug.is_empty() {
                continue;
            }
            let title = link
                .value()
                .attr("title")
                .map(clean_text)
                .filter(|title| !title.is_empty())
                .or_else(|| {
                    link.select(&title_sel)
                        .next()
                        .map(|element| element_text(&element))
                        .filter(|title| !title.is_empty())
                });
            let Some(title) = title else { continue };
            let cover_url = card
                .select(&img_sel)
                .next()
                .and_then(|img| img.value().attr("src"))
                .map(|src| without_query(&absolute(src)))
                .unwrap_or_default();
            if mangas.iter().any(|existing| existing.path == slug) {
                continue;
            }
            mangas.push(MangaInfo {
                source_id: ID,
                title,
                author: Vec::new(),
                genre: Vec::new(),
                status: None,
                description: None,
                path: slug,
                cover_url,
            });
        }
        mangas
    }

    fn manga_list(&self, url: &str) -> Result<Vec<MangaInfo>> {
        let html = self.cached_text(url)?;
        Ok(self.parse_manga_list(&html))
    }

    fn detail_url(&self, slug: &str) -> String {
        format!("{BASE}/truyen-hentai/{}", urlencoding::encode(slug.trim()))
    }
}

impl Extension for FapManga {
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
        self.manga_list(&self.listing_url(page, Some("popular")))
    }

    fn get_latest_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        self.manga_list(&self.listing_url(page, None))
    }

    fn search_manga(
        &self,
        page: i64,
        query: Option<String>,
        _filters: Option<Vec<Input>>,
    ) -> Result<Vec<MangaInfo>> {
        let query = query.unwrap_or_default();
        let query = query.trim();
        let url = if !query.is_empty() {
            let mut url = format!("{BASE}/?s={}", urlencoding::encode(query));
            if page > 1 {
                url.push_str(&format!("&page={page}"));
            }
            url
        } else {
            self.listing_url(page, None)
        };
        self.manga_list(&url)
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let slug = path.trim().trim_matches('/').rsplit('/').next().unwrap_or(path.trim());
        let url = self.detail_url(slug);
        let html = self.cached_text(&url)?;
        let document = Html::parse_document(&html);
        let title = document
            .select(&sel(".manga-hero-info h1"))
            .next()
            .map(|element| element_text(&element))
            .filter(|title| !title.is_empty())
            .ok_or_else(|| anyhow!("{NAME}: title not found for {slug}"))?;
        let cover_url = document
            .select(&sel(".manga-hero-cover img"))
            .next()
            .and_then(|img| img.value().attr("src"))
            .map(|src| without_query(&absolute(src)))
            .unwrap_or_default();
        let description = document
            .select(&sel(".manga-hero-desc"))
            .next()
            .and_then(extension_utils::description_text);
        let mut genre: Vec<String> = Vec::new();
        for tag in document.select(&sel(".manga-hero-tags a")) {
            let name = element_text(&tag);
            if !name.is_empty() && !genre.iter().any(|existing| existing == &name) {
                genre.push(name);
            }
        }
        Ok(MangaInfo {
            source_id: ID,
            title,
            author: Vec::new(),
            genre,
            status: None,
            description,
            path: slug.to_string(),
            cover_url,
        })
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let slug = path.trim().trim_matches('/').rsplit('/').next().unwrap_or(path.trim());
        let url = self.detail_url(slug);
        let html = self.cached_text(&url)?;
        let document = Html::parse_document(&html);
        let items = sel("#chapterList .chapter-list-item");
        let title_sel = sel(".chapter-list-title");
        let mut chapters: Vec<ChapterInfo> = Vec::new();
        for item in document.select(&items) {
            let Some(link) = item
                .select(&sel("a"))
                .next()
                .or_else(|| (item.value().name() == "a").then_some(item))
            else {
                continue;
            };
            let href = link.value().attr("href").unwrap_or_default();
            let Some(chapter_path) = path_of(&absolute(href)) else {
                continue;
            };
            let mut name = link
                .select(&title_sel)
                .next()
                .map(|element| element_text(&element))
                .unwrap_or_default();
            if name.is_empty() {
                name = element_text(&link);
            }
            if name == "Đọc ngay" {
                name = "Oneshot".to_string();
            }
            if name.is_empty() {
                continue;
            }
            chapters.push(ChapterInfo {
                source_id: ID,
                title: name.clone(),
                path: chapter_path,
                number: chapter_number(&name),
                scanlator: None,
                uploaded: 0,
            });
        }
        if chapters.is_empty() {
            bail!("{NAME}: no chapters found for {slug}");
        }
        Ok(chapters)
    }

    fn get_pages(&self, path: String) -> Result<Vec<String>> {
        let url = absolute(path.trim());
        let html = self.cached_text(&url)?;
        let document = Html::parse_document(&html);
        let mut pages: Vec<String> = Vec::new();
        for img in document.select(&sel("#reader img")) {
            let Some(src) = img
                .value()
                .attr("src")
                .map(str::trim)
                .filter(|src| !src.is_empty())
            else {
                continue;
            };
            let resolved = without_query(&absolute(src));
            if !resolved.contains("truyen.gif") && !pages.iter().any(|existing| existing == &resolved)
            {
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
    fn extracts_paths_and_strips_query() {
        assert_eq!(
            path_of("https://fapmanga.com/truyen-hentai/a/chap-1?x=1"),
            Some("/truyen-hentai/a/chap-1".to_string())
        );
        assert_eq!(
            without_query("https://cdn.fapmanga.com/a/1.jpg?width=1000&quality=85"),
            "https://cdn.fapmanga.com/a/1.jpg"
        );
    }

    #[test]
    fn parses_chapter_numbers() {
        assert_eq!(chapter_number("Chương 22: Quá khứ"), 22.0);
        assert_eq!(chapter_number("Chap 5.5"), 5.5);
        assert_eq!(chapter_number("Oneshot"), -1.0);
    }
}
