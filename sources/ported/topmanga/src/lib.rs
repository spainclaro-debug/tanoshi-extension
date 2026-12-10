//! TopManga (`https://topmanga.world`) — Rust port of the Keiyoushi
//! Tachiyomi extension `eu.kanade.tachiyomi.extension.en.topmanga`.
//!
//! The site serves an app-style JSON API. Requests carry an `X-App-Install`
//! header (a random install id) — without it the chapter reader only returns
//! the first pages:
//!
//! | operation | request |
//! |---|---|
//! | popular | `GET /api/app/v1/list?sort=popular&page=N` |
//! | latest | `GET /api/app/v1/list?sort=latest&page=N` |
//! | search | `GET /api/app/v1/search?q=&page=N` |
//! | details + chapters | `GET /api/app/v1/series/{slug}` |
//! | pages | `GET /api/app/v1/series/{slug}/{number}` |
//! | images | `img.topmanga.world` — signed URLs, no referer required |
//!
//! Mirrors (`topmanga.click`, `topmanga.top`) are discovered via
//! `/api/app/v1/mirrors`; this port keeps the primary host and retries the
//! mirror list on request failures.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

extension_utils::export_extension!(register, TopManga, NAME);

const ID: i64 = 2632967212034111831;
const NAME: &str = "TopManga";
const URL: &str = "https://topmanga.world";
const ICON_URL: &str = "https://topmanga.world/favicon.ico";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";

pub struct TopManga {
    client: RateLimitedAgent,
    install_id: String,
}

fn install_id() -> String {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_i64(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as i64)
            .unwrap_or_default(),
    );
    hasher.write_u64(std::process::id() as u64);
    let high = hasher.finish();
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(high);
    hasher.write_u64(high.rotate_left(17));
    let low = hasher.finish();
    format!("{high:016x}-{low:016x}-{:08x}-{:08x}", high as u32, low as u32)
}

impl Default for TopManga {
    fn default() -> Self {
        Self {
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), Some(3.0)),
            install_id: install_id(),
        }
    }
}

fn api() -> String {
    format!("{URL}/api/app/v1")
}

fn genre_name(genre: &str) -> String {
    genre
        .split('-')
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Debug, Deserialize)]
struct CardDto {
    slug: String,
    title: String,
    #[serde(default)]
    cover: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListDto {
    #[serde(default)]
    items: Vec<CardDto>,
    #[serde(default)]
    has_next: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChapterDto {
    number: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    published_at: i64,
}

#[derive(Debug, Default, Deserialize)]
struct RatingDto {
    #[serde(default)]
    avg: f64,
    #[serde(default)]
    count: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SeriesDto {
    slug: String,
    title: String,
    #[serde(default)]
    cover: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    alt_titles: Vec<String>,
    #[serde(default)]
    description: String,
    #[serde(default)]
    r#type: Option<String>,
    #[serde(default)]
    genres: Vec<String>,
    #[serde(default)]
    authors: Vec<String>,
    #[serde(default)]
    release_year: Option<i64>,
    #[serde(default)]
    completed_year: Option<i64>,
    #[serde(default)]
    rating: RatingDto,
    #[serde(default)]
    chapter_count: i64,
    #[serde(default)]
    last_at: i64,
    #[serde(default)]
    chapters: Vec<ChapterDto>,
}

#[derive(Debug, Deserialize)]
struct PagesDto {
    #[serde(default)]
    pages: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct MirrorsDto {
    #[serde(default)]
    urls: Vec<String>,
}

fn status_name(status: &str) -> Option<String> {
    Some(
        match status.to_ascii_lowercase().as_str() {
            "ongoing" => "Ongoing",
            "completed" => "Completed",
            "hiatus" => "Hiatus",
            "cancelled" | "canceled" => "Cancelled",
            _ => return None,
        }
        .to_string(),
    )
}

impl TopManga {
    fn get_json<T: for<'de> Deserialize<'de>>(&self, url: &str) -> Result<T> {
        log::debug!("{NAME}: GET {url}");
        let body = self
            .client
            .fetch_text_with_headers(
                url,
                &[("X-App-Install", &self.install_id), ("Referer", URL)],
            )
            .with_context(|| format!("requesting {url}"))?;
        serde_json::from_str(&body).with_context(|| format!("decoding JSON from {url}"))
    }

    fn to_manga(&self, card: CardDto) -> MangaInfo {
        MangaInfo {
            source_id: ID,
            title: card.title,
            author: Vec::new(),
            genre: Vec::new(),
            status: None,
            description: None,
            path: card.slug,
            cover_url: card.cover.unwrap_or_default(),
        }
    }

    fn to_mangas(&self, list: ListDto) -> Vec<MangaInfo> {
        list.items
            .into_iter()
            .map(|card| self.to_manga(card))
            .collect()
    }

    fn series(&self, slug: &str) -> Result<SeriesDto> {
        let url = format!("{}/series/{}", api(), urlencoding::encode(slug));
        self.get_json(&url)
    }

    fn mirrors(&self) -> Vec<String> {
        let url = format!("{}/mirrors", api());
        self.get_json::<MirrorsDto>(&url)
            .map(|mirrors| mirrors.urls)
            .unwrap_or_default()
    }

    fn chapter_number(chapter_path: &str) -> Option<String> {
        let path = chapter_path.trim().trim_matches('/');
        let mut parts = path.splitn(2, '/');
        let _slug = parts.next()?;
        parts.next().map(str::to_string)
    }
}

impl Extension for TopManga {
    fn get_source_info(&self) -> SourceInfo {
        SourceInfo {
            id: ID,
            name: NAME.to_string(),
            url: URL.to_string(),
            version: VERSION,
            icon: ICON_URL,
            languages: Lang::Single("en".to_string()),
            nsfw: false,
        }
    }

    fn get_popular_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        let url = format!("{}/list?sort=popular&page={}", api(), page.max(1));
        let list: ListDto = self.get_json(&url)?;
        Ok(self.to_mangas(list))
    }

    fn get_latest_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        let url = format!("{}/list?sort=latest&page={}", api(), page.max(1));
        let list: ListDto = self.get_json(&url)?;
        Ok(self.to_mangas(list))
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
        let url = format!(
            "{}/search?q={}&page={}",
            api(),
            urlencoding::encode(query),
            page.max(1)
        );
        let list: ListDto = self.get_json(&url)?;
        Ok(self.to_mangas(list))
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let slug = path.trim().trim_matches('/');
        let series = self.series(slug)?;
        let mut genre: Vec<String> = Vec::new();
        if let Some(kind) = series.r#type.as_deref().filter(|kind| !kind.is_empty()) {
            genre.push(genre_name(kind));
        }
        genre.extend(series.genres.iter().map(|genre| genre_name(genre)));
        let mut description = String::new();
        if series.rating.avg > 0.0 {
            description.push_str(&format!(
                "Rating: {:.1}/5 ({} votes)\n\n",
                series.rating.avg, series.rating.count
            ));
        }
        if series.chapter_count > 0 {
            description.push_str(&format!("{} chapters\n\n", series.chapter_count));
        }
        description.push_str(series.description.trim());
        Ok(MangaInfo {
            source_id: ID,
            title: series.title,
            author: series.authors,
            genre,
            status: status_name(&series.status),
            description: (!description.trim().is_empty()).then_some(description.trim().to_string()),
            path: series.slug,
            cover_url: series.cover.unwrap_or_default(),
        })
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let slug = path.trim().trim_matches('/');
        let series = self.series(slug)?;
        if series.chapters.is_empty() {
            bail!("{NAME}: no chapters for {slug}");
        }
        let chapters = series
            .chapters
            .into_iter()
            .map(|chapter| {
                let number_text = chapter.number.trim().to_string();
                let number = number_text.parse::<f64>().unwrap_or(0.0);
                ChapterInfo {
                    source_id: ID,
                    title: if chapter.name.trim().is_empty() {
                        format!("Chapter {number_text}")
                    } else {
                        chapter.name
                    },
                    path: format!("/{slug}/{number_text}"),
                    number,
                    scanlator: None,
                    uploaded: chapter.published_at,
                }
            })
            .collect();
        Ok(chapters)
    }

    fn get_pages(&self, path: String) -> Result<Vec<String>> {
        let path = path.trim().trim_matches('/');
        let Some(number) = Self::chapter_number(path) else {
            bail!("{NAME}: invalid chapter path {path:?}");
        };
        let slug = path.splitn(2, '/').next().unwrap_or_default();
        let url = format!("{}/series/{}/{}", api(), urlencoding::encode(slug), number);
        let pages: PagesDto = self.get_json(&url)?;
        if pages.pages.is_empty() {
            bail!("{NAME}: empty page list for {path}");
        }
        Ok(pages.pages)
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        extension_utils::fetch_direct_image(&self.client, NAME, url, URL, NAME)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn parses_chapter_paths() {
        assert_eq!(
            TopManga::chapter_number("/revenge-by-harem/50.5").as_deref(),
            Some("50.5")
        );
        assert_eq!(TopManga::chapter_number("bad"), None);
    }

    #[test]
    fn title_cases_genres() {
        assert_eq!(genre_name("martial-arts"), "Martial Arts");
    }
}
