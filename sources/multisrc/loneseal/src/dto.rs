//! Wire types for the LoneSeal JSON API (`api.<site>/api`).
//!
//! The live API is loose about number types (chapter numbers and ratings are
//! sometimes JSON numbers, sometimes strings; `is_scrambled` is bool or 0/1),
//! so the fields go through tolerant deserializers.

use serde::Deserialize;

fn de_number<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Number {
        Float(f64),
        Text(String),
    }
    match Number::deserialize(deserializer)? {
        Number::Float(value) => Ok(value),
        Number::Text(text) => text
            .trim()
            .parse::<f64>()
            .map_err(serde::de::Error::custom),
    }
}

fn de_opt_number<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Number {
        Float(f64),
        Text(String),
        Null,
    }
    match Number::deserialize(deserializer)? {
        Number::Float(value) => Ok(Some(value)),
        Number::Text(text) => Ok(text.trim().parse::<f64>().ok()),
        Number::Null => Ok(None),
    }
}

#[derive(Debug, Deserialize)]
pub struct SearchResponse {
    #[serde(default)]
    pub data: Vec<Manga>,
}

#[derive(Debug, Deserialize)]
pub struct Manga {
    pub title: String,
    pub slug: String,
    #[serde(rename = "poster_image_url", default)]
    pub poster_image_url: Option<String>,
}

/// `GET /comic/home-sections?sections=latest_comic_updates`
#[derive(Debug, Deserialize)]
pub struct HomeSections {
    #[serde(rename = "latest_comic_updates", default)]
    pub latest_comic_updates: Vec<LatestUpdate>,
}

#[derive(Debug, Deserialize)]
pub struct LatestUpdate {
    #[serde(rename = "series_title", default)]
    pub series_title: String,
    #[serde(rename = "series_slug", default)]
    pub series_slug: String,
    #[serde(rename = "poster_image_url", default)]
    pub poster_image_url: Option<String>,
}

/// `GET /series/comic/{slug}` — details plus the full chapter list (`units`).
#[derive(Debug, Deserialize)]
pub struct SeriesDetails {
    pub title: String,
    pub slug: String,
    #[serde(default)]
    pub synopsis: Option<String>,
    #[serde(rename = "poster_image_url", default)]
    pub poster_image_url: Option<String>,
    #[serde(rename = "comic_status", default)]
    pub comic_status: Option<String>,
    #[serde(rename = "author_name", default)]
    pub author_name: Option<String>,
    #[serde(rename = "artist_name", default)]
    pub artist_name: Option<String>,
    #[serde(rename = "primary_genre", default)]
    pub primary_genre: Option<String>,
    #[serde(rename = "comic_subtype", default)]
    pub comic_subtype: Option<String>,
    #[serde(rename = "alternative_titles", default)]
    pub alternative_titles: Option<serde_json::Value>,
    #[serde(
        rename = "rating_average",
        default,
        deserialize_with = "de_opt_number"
    )]
    pub rating_average: Option<f64>,
    #[serde(rename = "rating_count", default)]
    pub rating_count: Option<i64>,
    #[serde(rename = "age_rating", default)]
    pub age_rating: Option<String>,
    #[serde(rename = "release_year", default)]
    pub release_year: Option<i64>,
    #[serde(rename = "publisher_name", default)]
    pub publisher_name: Option<String>,
    #[serde(default)]
    pub genres: Vec<Genre>,
    #[serde(default)]
    pub units: Vec<Unit>,
}

#[derive(Debug, Deserialize)]
pub struct Genre {
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Deserialize)]
pub struct Unit {
    pub slug: String,
    #[serde(deserialize_with = "de_number")]
    pub number: f64,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(rename = "created_at", default)]
    pub created_at: Option<String>,
    #[serde(rename = "is_locked", default)]
    pub is_locked: bool,
}

/// `GET /series/comic/{slug}/chapter/{chapterSlug}`
#[derive(Debug, Deserialize)]
pub struct ChapterPagesResponse {
    #[serde(default)]
    pub chapter: ChapterPages,
}

#[derive(Debug, Default, Deserialize)]
pub struct ChapterPages {
    #[serde(rename = "login_required", default)]
    pub login_required: Option<bool>,
    #[serde(rename = "password_required", default)]
    pub password_required: Option<bool>,
    #[serde(rename = "is_locked", default)]
    pub is_locked: Option<bool>,
    #[serde(rename = "rate_limited", default)]
    pub rate_limited: Option<bool>,
    /// Boolean on some sites, `0`/`1` on others.
    #[serde(rename = "is_scrambled", default)]
    pub is_scrambled: Option<serde_json::Value>,
    #[serde(default)]
    pub pages: Vec<PageEntry>,
}

impl ChapterPages {
    pub fn scrambled(&self) -> bool {
        match self.is_scrambled.as_ref() {
            Some(serde_json::Value::Bool(value)) => *value,
            Some(serde_json::Value::Number(number)) => number.as_i64() == Some(1),
            _ => false,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct PageEntry {
    #[serde(rename = "image_url")]
    pub image_url: String,
    #[serde(rename = "scramble_data", default)]
    pub scramble_data: Option<String>,
}
