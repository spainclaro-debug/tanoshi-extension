//! Wire types for the ComiciViewer theme (`/api/*` JSON + the RSC ranking
//! payload rendered by `/ranking/manga`).

use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, MangaInfo};

/// `/api/search` response.
#[derive(Debug, Deserialize)]
pub struct SearchApiResponse {
    #[serde(rename = "searchResult")]
    pub search_result: SearchResult,
}

#[derive(Debug, Deserialize)]
pub struct SearchResult {
    pub series: SeriesResult,
}

#[derive(Debug, Deserialize)]
pub struct SeriesResult {
    #[serde(default)]
    pub series: Vec<SeriesSummary>,
}

/// `/api/episodes?seriesHash=…` response: summary + episode list.
#[derive(Debug, Deserialize)]
pub struct ApiResponse {
    pub series: SeriesData,
}

#[derive(Debug, Deserialize)]
pub struct SeriesData {
    pub summary: SeriesSummary,
    #[serde(default)]
    pub episodes: Vec<Episode>,
}

#[derive(Debug, Deserialize)]
pub struct SeriesSummary {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub author: Option<Vec<Named>>,
    #[serde(default)]
    pub images: Option<Vec<ImageEntry>>,
    #[serde(rename = "tag", default)]
    pub tags: Option<Vec<Named>>,
    #[serde(rename = "isCompleted", default)]
    pub is_completed: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct Named {
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Deserialize)]
pub struct ImageEntry {
    #[serde(default)]
    pub url: Option<String>,
}

/// Description nodes are serialized as a JSON *string* containing a node list
/// (`[{ "children": [{ "text": "…" }] }]`).
#[derive(Debug, Deserialize)]
pub struct DescriptionNode {
    #[serde(default)]
    pub children: Vec<DescriptionChild>,
}

#[derive(Debug, Deserialize)]
pub struct DescriptionChild {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub children: Option<Vec<DescriptionChild>>,
}

impl DescriptionChild {
    fn resolve(&self) -> String {
        if let Some(text) = &self.text {
            return text.clone();
        }
        let inner = self
            .children
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(DescriptionChild::resolve)
            .collect::<String>();
        match &self.url {
            Some(url) => format!("[{inner}]({url})"),
            None => inner,
        }
    }
}

impl SeriesSummary {
    pub fn into_manga(self) -> MangaInfo {
        let description = self.description.as_deref().map(|raw| {
            serde_json::from_str::<Vec<DescriptionNode>>(raw)
                .map(|nodes| {
                    nodes
                        .into_iter()
                        .map(|node| {
                            node.children
                                .iter()
                                .map(DescriptionChild::resolve)
                                .collect::<String>()
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_else(|_| raw.to_string())
        });
        let author: Vec<String> = self
            .author
            .unwrap_or_default()
            .into_iter()
            .map(|entry| entry.name)
            .filter(|name| !name.trim().is_empty())
            .collect();
        MangaInfo {
            source_id: 0,
            title: self.name,
            author: author.clone(),
            genre: self
                .tags
                .unwrap_or_default()
                .into_iter()
                .map(|tag| tag.name)
                .filter(|name| !name.trim().is_empty())
                .collect(),
            status: Some(
                if self.is_completed.unwrap_or(false) {
                    "Completed"
                } else {
                    "Ongoing"
                }
                .to_string(),
            ),
            description: description
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty()),
            path: self.id,
            cover_url: self
                .images
                .unwrap_or_default()
                .into_iter()
                .find_map(|image| image.url)
                .unwrap_or_default(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct Episode {
    pub id: String,
    #[serde(rename = "title", default)]
    pub title: String,
    #[serde(rename = "datePublished", default)]
    pub date_published: Option<i64>,
}

impl Episode {
    pub fn into_chapter(self, source_id: i64, access: Option<&EpisodeAccess>) -> ChapterInfo {
        let prefix = match access {
            Some(access) if access.needs_login() => "➡️ ",
            Some(access) if access.is_locked() => "🔒 ",
            _ => "",
        };
        ChapterInfo {
            source_id,
            title: format!("{prefix}{}", self.title),
            path: self.id,
            number: -1.0,
            scanlator: None,
            uploaded: self.date_published.unwrap_or(0).saturating_mul(1000),
        }
    }
}

/// `/api/series/access?seriesHash=…` response.
#[derive(Debug, Deserialize)]
pub struct AccessApiResponse {
    #[serde(rename = "seriesAccess")]
    pub series_access: SeriesAccess,
}

#[derive(Debug, Deserialize)]
pub struct SeriesAccess {
    #[serde(rename = "episodeAccesses", default)]
    pub episode_accesses: Vec<EpisodeAccess>,
}

#[derive(Debug, Deserialize)]
pub struct EpisodeAccess {
    #[serde(rename = "episodeId")]
    pub episode_id: String,
    #[serde(rename = "hasAccess", default)]
    pub has_access: bool,
    #[serde(rename = "accessType", default)]
    pub access_type: Option<String>,
}

impl EpisodeAccess {
    pub fn is_locked(&self) -> bool {
        !self.has_access
    }

    pub fn needs_login(&self) -> bool {
        self.is_locked() && self.access_type.as_deref() == Some("memberOnlyFree")
    }
}

/// `/api/episodes/<episodeId>` response (chapter content).
#[derive(Debug, Deserialize)]
pub struct EpisodeDetailsApiResponse {
    pub episode: EpisodeDetails,
}

#[derive(Debug, Deserialize)]
pub struct EpisodeDetails {
    #[serde(default)]
    pub content: Vec<EpisodeContent>,
    #[serde(rename = "contentId")]
    pub content_id: i64,
}

#[derive(Debug, Deserialize)]
pub struct EpisodeContent {
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(rename = "viewerId", default)]
    pub viewer_id: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ViewerResponse {
    #[serde(default)]
    pub result: Vec<ViewerPage>,
    #[serde(rename = "totalPages", default)]
    pub total_pages: i64,
}

#[derive(Debug, Deserialize)]
pub struct ViewerPage {
    #[serde(rename = "imageUrl")]
    pub image_url: String,
    #[serde(default)]
    pub scramble: Option<String>,
    #[serde(default)]
    pub sort: i64,
}
