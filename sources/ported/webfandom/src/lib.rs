//! Web Fandom (`https://webfandom.ru`) — Rust port of the Keiyoushi
//! Tachiyomi extension `eu.kanade.tachiyomi.extension.ru.webfandom`.
//!
//! The site exposes a public Django-REST-style JSON API:
//!
//! | operation | request |
//! |---|---|
//! | popular | `GET /api/v1/catalog/publications/?sort=-views&type=MANGA&limit=40&offset=` |
//! | latest | same with `sort=-date_publication` |
//! | search | same with `search={q}` |
//! | details | `GET /api/v1/catalog/publications/{slug}/` |
//! | chapters | `GET /api/v1/catalog/publications/{slug}/chapters/?ordering=desc&limit=100000` |
//! | pages | `GET /api/v1/catalog/publication_chapters/{chapterSlug}/` |
//! | images | relative `/media/...` paths on the site host, no referer required |

use anyhow::{Context, Result, bail};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

extension_utils::export_extension!(register, WebFandom, NAME);

const ID: i64 = 2360364354461725574;
const NAME: &str = "Web Fandom";
const URL: &str = "https://webfandom.ru";
const ICON_URL: &str = "https://webfandom.ru/favicon.ico";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const PAGE_SIZE: i64 = 40;
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";

pub struct WebFandom {
    client: RateLimitedAgent,
}

impl Default for WebFandom {
    fn default() -> Self {
        Self {
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), None),
        }
    }
}

fn absolute(path: &str) -> String {
    let path = path.trim();
    if path.is_empty() {
        return String::new();
    }
    if path.starts_with("http://") || path.starts_with("https://") {
        return path.to_string();
    }
    format!("{URL}/{}", path.trim_start_matches('/'))
}

#[derive(Debug, Deserialize)]
struct Wrapper<T> {
    #[serde(default)]
    count: i64,
    results: Vec<T>,
}

#[derive(Debug, Deserialize)]
struct CatalogManga {
    slug: String,
    #[serde(default)]
    image: Option<String>,
    name: String,
}

#[derive(Debug, Deserialize)]
struct FilterElement {
    name: String,
}

#[derive(Debug, Deserialize)]
struct MangaDto {
    slug: String,
    #[serde(default)]
    image: String,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    publication_status: String,
    #[serde(default)]
    authors: Vec<FilterElement>,
    #[serde(default)]
    genres: Vec<FilterElement>,
}

#[derive(Debug, Deserialize)]
struct ChapterResponseDto {
    slug: String,
    #[serde(default)]
    volume: i64,
    #[serde(default)]
    chapter: f64,
    #[serde(default)]
    date_create: String,
}

#[derive(Debug, Deserialize)]
struct PagesResponseDto {
    #[serde(default)]
    content: Vec<PageDto>,
}

#[derive(Debug, Deserialize)]
struct PageDto {
    #[serde(default)]
    number: i64,
    #[serde(default)]
    image: String,
}

fn status_name(status: &str) -> Option<String> {
    Some(
        match status {
            "FINISHED" => "Completed",
            "CONTINUES" => "Ongoing",
            "FROZEN" => "Hiatus",
            "NOT_TRANSLATOR" => "Cancelled",
            "LICENSED" => "Licensed",
            _ => return None,
        }
        .to_string(),
    )
}

impl WebFandom {
    fn api(&self) -> String {
        format!("{URL}/api/v1")
    }

    fn get_json<T: for<'de> Deserialize<'de>>(&self, url: &str) -> Result<T> {
        log::debug!("{NAME}: GET {url}");
        let body = self
            .client
            .fetch_text_with_headers(url, &[("Referer", URL)])
            .with_context(|| format!("requesting {url}"))?;
        serde_json::from_str(&body).with_context(|| format!("decoding JSON from {url}"))
    }

    fn to_manga(&self, manga: CatalogManga) -> MangaInfo {
        MangaInfo {
            source_id: ID,
            title: manga.name,
            author: Vec::new(),
            genre: Vec::new(),
            status: None,
            description: None,
            path: manga.slug,
            cover_url: absolute(manga.image.as_deref().unwrap_or_default()),
        }
    }

    fn catalog(&self, page: i64, sort: &str, search: Option<&str>) -> Result<Vec<MangaInfo>> {
        let page = page.max(1);
        let mut params = vec![
            ("limit", PAGE_SIZE.to_string()),
            ("type", "MANGA".to_string()),
            ("sort", sort.to_string()),
        ];
        if page > 1 {
            params.push(("offset", ((page - 1) * PAGE_SIZE).to_string()));
        }
        if let Some(query) = search.filter(|query| !query.is_empty()) {
            params.push(("search", query.to_string()));
        }
        let query = params
            .iter()
            .map(|(key, value)| format!("{key}={}", urlencoding::encode(value)))
            .collect::<Vec<_>>()
            .join("&");
        let url = format!("{}/catalog/publications/?{query}", self.api());
        let data: Wrapper<CatalogManga> = self.get_json(&url)?;
        if data.results.is_empty() && page == 1 {
            bail!("{NAME}: no publications returned by {url}");
        }
        Ok(data.results.into_iter().map(|manga| self.to_manga(manga)).collect())
    }
}

impl Extension for WebFandom {
    fn get_source_info(&self) -> SourceInfo {
        SourceInfo {
            id: ID,
            name: NAME.to_string(),
            url: URL.to_string(),
            version: VERSION,
            icon: ICON_URL,
            languages: Lang::Single("ru".to_string()),
            nsfw: false,
        }
    }

    fn get_popular_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        self.catalog(page, "-views", None)
    }

    fn get_latest_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        self.catalog(page, "-date_publication", None)
    }

    fn search_manga(
        &self,
        page: i64,
        query: Option<String>,
        _filters: Option<Vec<Input>>,
    ) -> Result<Vec<MangaInfo>> {
        let query = query.unwrap_or_default();
        let query = query.trim();
        if query.is_empty() {
            return self.get_popular_manga(page);
        }
        self.catalog(page, "-views", Some(query))
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let slug = path.trim().trim_matches('/');
        let url = format!("{}/catalog/publications/{slug}/", self.api());
        let manga: MangaDto = self.get_json(&url)?;
        Ok(MangaInfo {
            source_id: ID,
            title: manga.name,
            author: manga.authors.into_iter().map(|author| author.name).collect(),
            genre: manga.genres.into_iter().map(|genre| genre.name).collect(),
            status: status_name(&manga.publication_status),
            description: (!manga.description.trim().is_empty())
                .then(|| manga.description.trim().to_string()),
            path: manga.slug,
            cover_url: absolute(&manga.image),
        })
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let slug = path.trim().trim_matches('/');
        let url = format!(
            "{}/catalog/publications/{slug}/chapters/?ordering=desc&limit=100000",
            self.api()
        );
        let data: Wrapper<ChapterResponseDto> = self.get_json(&url)?;
        let mut chapters: Vec<ChapterInfo> = data
            .results
            .into_iter()
            .filter(|chapter| !chapter.slug.is_empty())
            .map(|chapter| {
                let number = format!("{}", chapter.chapter).trim_end_matches(".0").to_string();
                let title = if chapter.volume > 0 {
                    format!("Том {} Глава {number}", chapter.volume)
                } else {
                    format!("Глава {number}")
                };
                let uploaded = chrono::DateTime::parse_from_rfc3339(&chapter.date_create)
                    .map(|date| date.timestamp_millis())
                    .unwrap_or(0);
                ChapterInfo {
                    source_id: ID,
                    title,
                    path: chapter.slug,
                    number: chapter.chapter,
                    scanlator: None,
                    uploaded,
                }
            })
            .collect();
        chapters.reverse();
        if chapters.is_empty() {
            bail!("{NAME}: no accessible chapters for {slug}");
        }
        Ok(chapters)
    }

    fn get_pages(&self, path: String) -> Result<Vec<String>> {
        let slug = path.trim().trim_matches('/');
        let url = format!("{}/catalog/publication_chapters/{slug}/", self.api());
        let data: PagesResponseDto = self.get_json(&url)?;
        let mut pages: Vec<(i64, String)> = data
            .content
            .into_iter()
            .map(|page| (page.number, absolute(&page.image)))
            .filter(|(_, image)| !image.is_empty())
            .collect();
        pages.sort_by_key(|(number, _)| *number);
        let pages: Vec<String> = pages.into_iter().map(|(_, image)| image).collect();
        if pages.is_empty() {
            bail!("{NAME}: empty page list for {slug}");
        }
        Ok(pages)
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        extension_utils::fetch_direct_image(&self.client, NAME, url, URL, NAME)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn resolves_media_paths() {
        assert_eq!(
            absolute("/media/catalog/x.webp"),
            "https://webfandom.ru/media/catalog/x.webp"
        );
        assert_eq!(absolute("https://cdn/x.webp"), "https://cdn/x.webp");
    }
}
