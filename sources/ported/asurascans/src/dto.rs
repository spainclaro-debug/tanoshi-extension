//! Wire types for the Asura Scans JSON API (`https://api.asurascans.com/api`).
//!
//! The website itself is behind Cloudflare, so the port uses only the public
//! API the site's own reader calls. Field names/optionality match the live
//! payloads verified with curl.

use serde::Deserialize;

/// Every list endpoint wraps its payload in `{data, meta}`; `meta` is not
/// needed (the Tanoshi host stops when a page comes back empty).
#[derive(Debug, Deserialize)]
pub struct Envelope<T> {
    #[serde(default)]
    pub data: Option<T>,
}

/// `GET /series` item and `GET /series/{slug}` object.
#[derive(Debug, Deserialize)]
pub struct Series {
    pub slug: String,
    pub title: String,
    #[serde(default)]
    pub alt_titles: Option<Vec<String>>,
    #[serde(default)]
    pub alternative_titles: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub cover: Option<String>,
    #[serde(default)]
    pub cover_url: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(rename = "popularity_rank", default)]
    pub popularity_rank: Option<i64>,
    #[serde(rename = "bookmark_count", default)]
    pub bookmark_count: Option<i64>,
    #[serde(default)]
    pub rating: Option<f64>,
    #[serde(default)]
    pub genres: Option<Vec<Genre>>,
}

#[derive(Debug, Deserialize)]
pub struct Genre {
    #[serde(default)]
    pub name: String,
}

/// `GET /series/{slug}` response: the series object plus related data.
#[derive(Debug, Deserialize)]
pub struct SeriesDetail {
    pub series: Series,
}

/// `GET /series/{slug}/chapters` item.
#[derive(Debug, Deserialize)]
pub struct Chapter {
    pub number: f64,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(rename = "is_premium", default)]
    pub is_premium: bool,
    #[serde(rename = "early_access_until", default)]
    pub early_access_until: Option<String>,
    #[serde(rename = "published_at", default)]
    pub published_at: Option<String>,
    #[serde(rename = "created_at", default)]
    pub created_at: Option<String>,
}

/// `GET /series/{slug}/chapters/{number}` response.
#[derive(Debug, Deserialize)]
pub struct ChapterPagesEnvelope {
    pub data: ChapterPagesData,
}

#[derive(Debug, Deserialize)]
pub struct ChapterPagesData {
    #[serde(default)]
    pub access_gate: Option<String>,
    pub chapter: ChapterPageList,
}

#[derive(Debug, Deserialize)]
pub struct ChapterPageList {
    #[serde(default)]
    pub pages: Vec<Page>,
}

#[derive(Debug, Deserialize)]
pub struct Page {
    pub url: String,
    #[serde(default)]
    pub tiles: Option<Vec<u32>>,
    #[serde(rename = "tile_cols", default)]
    pub tile_cols: Option<u32>,
    #[serde(rename = "tile_rows", default)]
    pub tile_rows: Option<u32>,
}

/// Scramble metadata carried in the URL fragment (`#{tiles,...}`).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageData {
    pub tiles: Vec<u32>,
    pub tile_cols: u32,
    pub tile_rows: u32,
}

impl PageData {
    /// Fragment data for a page, or `None` when the page is not scrambled.
    pub fn from_page(page: &Page) -> Option<Self> {
        let tiles = page.tiles.as_ref().filter(|tiles| !tiles.is_empty())?;
        Some(Self {
            tiles: tiles.clone(),
            tile_cols: page.tile_cols.unwrap_or(4),
            tile_rows: page.tile_rows.unwrap_or(5),
        })
    }
}
