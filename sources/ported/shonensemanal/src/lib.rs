//! El Shonen Semanal (`https://mangas.shonensemanal.cc`) — Rust port of the
//! Keiyoushi Tachiyomi extension `eu.kanade.tachiyomi.extension.es.shonensemanal`.
//!
//! The site is a static HTML catalogue: every manga entry lives in a JSON
//! array embedded on the homepage as `mangaDataJson = "[...]"` (a JSON string
//! containing JSON), so popular/search/details are answered from that single
//! catalogue and only chapters/pages need the individual pages:
//!
//! | operation | request |
//! |---|---|
//! | popular / search / details | `GET /` — `mangaDataJson` catalogue |
//! | latest | `GET /` — `#latestCarousel .carousel-item[data-manga-slug]` |
//! | chapters | `GET /manga/{slug}` — `a.manga-chapter-card` |
//! | pages | `GET {chapterUrl}` — `img.page-img[data-src]` |
//! | images | `data.shonensemanal.cc` — direct fetch works |

use anyhow::{Context, Result, anyhow, bail};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use scraper::Html;
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

extension_utils::export_extension!(register, ShonenSemanal, NAME);

const ID: i64 = 5653520993306857191;
const NAME: &str = "Shonen Semanal";
const URL: &str = "https://mangas.shonensemanal.cc";
const ICON_URL: &str = "https://mangas.shonensemanal.cc/favicon.ico";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";

pub struct ShonenSemanal {
    client: RateLimitedAgent,
}

impl Default for ShonenSemanal {
    fn default() -> Self {
        Self {
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), None),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
struct MangaDto {
    slug: String,
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    year: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    card_image: String,
    #[serde(default)]
    genre_name: String,
    #[serde(default)]
    tags: Vec<String>,
}

fn absolute(url: &str) -> String {
    let url = url.trim();
    if url.is_empty() || url.starts_with("http://") || url.starts_with("https://") {
        return url.to_string();
    }
    format!("{URL}/{}", url.trim_start_matches('/'))
}

/// Extract the homepage `mangaDataJson` catalogue.
fn parse_catalog(html: &str) -> Result<Vec<MangaDto>> {
    let marker = html
        .find("mangaDataJson")
        .ok_or_else(|| anyhow!("{NAME}: mangaDataJson not found on homepage"))?;
    let equals = html[marker..]
        .find('=')
        .ok_or_else(|| anyhow!("{NAME}: malformed mangaDataJson assignment"))?;
    let after_equals = marker + equals;
    let quote = html[after_equals..]
        .find('"')
        .ok_or_else(|| anyhow!("{NAME}: mangaDataJson value is not a string"))?;
    let start = after_equals + quote + 1;
    let end = html[start..]
        .find("]\";")
        .map(|index| index + start)
        .ok_or_else(|| anyhow!("{NAME}: unterminated mangaDataJson string"))?;
    let quoted = format!("\"{}]\"", &html[start..end]);
    let unescaped: String =
        serde_json::from_str(&quoted).context("unescaping mangaDataJson string")?;
    serde_json::from_str(&unescaped).context("decoding manga catalogue")
}

impl ShonenSemanal {
    fn fetch_text(&self, url: &str) -> Result<String> {
        log::debug!("{NAME}: GET {url}");
        self.client
            .fetch_text_with_headers(url, &[("Referer", URL)])
            .with_context(|| format!("requesting {url}"))
    }

    fn fetch_page(&self, url: &str) -> Result<Html> {
        Ok(Html::parse_document(&self.fetch_text(url)?))
    }

    fn catalog(&self) -> Result<Vec<MangaDto>> {
        parse_catalog(&self.fetch_text(URL)?)
    }

    fn to_manga(&self, manga: &MangaDto) -> MangaInfo {
        let mut genre: Vec<String> = Vec::new();
        if !manga.genre_name.trim().is_empty() {
            genre.push(manga.genre_name.trim().to_string());
        }
        genre.extend(
            manga
                .tags
                .iter()
                .map(|tag| tag.trim().to_string())
                .filter(|tag| !tag.is_empty()),
        );
        let mut description = String::new();
        if !manga.year.trim().is_empty() {
            description.push_str(&format!("Year: {}\n\n", manga.year.trim()));
        }
        if let Some(text) = manga.description.as_deref().map(str::trim).filter(|text| !text.is_empty())
        {
            description.push_str(text);
        }
        MangaInfo {
            source_id: ID,
            title: manga.name.clone(),
            author: {
                let author = manga.author.trim();
                if author.is_empty() {
                    Vec::new()
                } else {
                    vec![author.to_string()]
                }
            },
            genre,
            status: None,
            description: (!description.is_empty()).then(|| description.trim().to_string()),
            path: format!("/manga/{}", manga.slug),
            cover_url: absolute(&manga.card_image),
        }
    }
}

impl Extension for ShonenSemanal {
    fn get_source_info(&self) -> SourceInfo {
        SourceInfo {
            id: ID,
            name: NAME.to_string(),
            url: URL.to_string(),
            version: VERSION,
            icon: ICON_URL,
            languages: Lang::Single("es".to_string()),
            nsfw: false,
        }
    }

    fn get_popular_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        if page > 1 {
            return Ok(Vec::new());
        }
        let catalog = self.catalog()?;
        if catalog.is_empty() {
            bail!("{NAME}: homepage catalogue is empty");
        }
        Ok(catalog.iter().map(|manga| self.to_manga(manga)).collect())
    }

    fn get_latest_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        if page > 1 {
            return Ok(Vec::new());
        }
        let html = self.fetch_text(URL)?;
        let catalog = parse_catalog(&html)?;
        let by_slug: std::collections::HashMap<&str, &MangaDto> =
            catalog.iter().map(|manga| (manga.slug.as_str(), manga)).collect();
        let document = Html::parse_document(&html);
        let selector = scraper::Selector::parse("#latestCarousel .carousel-item[data-manga-slug]")
            .expect("static selector");
        let latest: Vec<MangaInfo> = document
            .select(&selector)
            .filter_map(|item| item.value().attr("data-manga-slug"))
            .filter_map(|slug| by_slug.get(slug).map(|manga| self.to_manga(manga)))
            .collect();
        if latest.is_empty() {
            return self.get_popular_manga(1);
        }
        Ok(latest)
    }

    fn search_manga(
        &self,
        page: i64,
        query: Option<String>,
        _filters: Option<Vec<Input>>,
    ) -> Result<Vec<MangaInfo>> {
        if page > 1 {
            return Ok(Vec::new());
        }
        let query = query.unwrap_or_default();
        let query = query.trim().to_lowercase();
        let catalog = self.catalog()?;
        Ok(catalog
            .iter()
            .filter(|manga| query.is_empty() || manga.name.to_lowercase().contains(&query))
            .map(|manga| self.to_manga(manga))
            .collect())
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let slug = path.trim().trim_end_matches('/').rsplit('/').next().unwrap_or_default();
        let catalog = self.catalog()?;
        let manga = catalog
            .iter()
            .find(|manga| manga.slug == slug)
            .ok_or_else(|| anyhow!("{NAME}: manga {slug} is no longer in the site catalogue"))?;
        Ok(self.to_manga(manga))
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let slug = path.trim().trim_end_matches('/').rsplit('/').next().unwrap_or_default();
        let url = format!("{URL}/manga/{slug}");
        let document = self.fetch_page(&url)?;
        let selector = scraper::Selector::parse("a.manga-chapter-card").expect("static selector");
        let mut chapters: Vec<ChapterInfo> = document
            .select(&selector)
            .filter_map(|card| {
                let href = card.value().attr("href")?;
                let number_text = card.value().attr("data-chapter").unwrap_or_default();
                let title_extra = card.value().attr("data-title").unwrap_or_default();
                let number = card
                    .value()
                    .attr("data-sort-order")
                    .and_then(|order| order.parse::<f64>().ok())
                    .or_else(|| number_text.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let title = format!("{number_text} {title_extra}").trim().to_string();
                Some(ChapterInfo {
                    source_id: ID,
                    title: if title.is_empty() {
                        format!("Capítulo {number_text}")
                    } else {
                        title
                    },
                    path: absolute(href),
                    number,
                    scanlator: None,
                    uploaded: 0,
                })
            })
            .collect();
        chapters.reverse();
        if chapters.is_empty() {
            bail!("{NAME}: no chapters found at {url}");
        }
        Ok(chapters)
    }

    fn get_pages(&self, path: String) -> Result<Vec<String>> {
        let url = absolute(&path);
        let document = self.fetch_page(&url)?;
        let selector = scraper::Selector::parse("img.page-img").expect("static selector");
        let pages: Vec<String> = document
            .select(&selector)
            .filter_map(|image| {
                image
                    .value()
                    .attr("data-src")
                    .or_else(|| image.value().attr("src"))
            })
            .filter(|src| !src.is_empty() && !src.starts_with("/static/"))
            .map(|src| absolute(src))
            .collect();
        if pages.is_empty() {
            bail!("{NAME}: no page images at {url}");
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
    fn parses_embedded_catalogue() {
        let html = r#"<script>
            window.mangaDataJson = "[{\"slug\":\"a\",\"name\":\"A\",\"year\":\"2020\",\"author\":\"X\",\"card_image\":\"https://x/i.webp\",\"genre_name\":\"Accion\",\"tags\":[\"Tag\"]}]";
        </script>"#;
        let catalog = parse_catalog(html).expect("catalogue");
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].slug, "a");
        assert_eq!(catalog[0].name, "A");
    }
}
