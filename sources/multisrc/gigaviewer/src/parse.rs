//! Wire types and pure helpers for the GigaViewer theme (`/graphql` +
//! `pagination_readable_products` + `episode-json`).

use anyhow::{Result, anyhow, bail};
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, MangaInfo};

/// GraphQL variables that address a serial group (or genre) node id.
pub fn node_variables(ids: &[String]) -> Vec<(String, String)> {
    ids.iter()
        .enumerate()
        .map(|(index, id)| {
            let node_id = if id.contains(':') {
                id.clone()
            } else {
                format!("SerialGroup:{id}")
            };
            (format!("id{index}"), base64_encode(node_id.as_bytes()))
        })
        .collect()
}

/// One GraphQL query that fetches every serial group listed in `ids`.
pub fn series_list_query(count: usize) -> String {
    let definitions: Vec<String> = (0..count).map(|i| format!("$id{i}: ID!")).collect();
    let nodes: Vec<String> = (0..count)
        .map(|i| format!("id{i}: node(id: $id{i}) {{ ... on SerialGroup {{ series {{ edges {{ node {{ {ITEM} }} }} }} }} }}", ITEM = SERIES_LIST_ITEM_FIELDS))
        .collect();
    format!(
        "query({}) {{ {} }}",
        definitions.join(", "),
        nodes.join(" ")
    )
}

const SERIES_LIST_ITEM_FIELDS: &str = "databaseId title thumbnailUri firstEpisode { permalink } latestEpisode { publishedAt } latestVolume { thumbnailUri } likeCount";

pub const SEARCH_QUERY: &str = "query Search($keyword: String!) { searchSeries(keyword: $keyword) { edges { node { databaseId title thumbnailUri firstEpisode { permalink } latestEpisode { publishedAt } latestVolume { thumbnailUri } likeCount } } } }";

pub const SERIES_QUERY: &str = "query Series($id: String!) { series(databaseId: $id) { databaseId title author { name } description thumbnailUri firstEpisode { permalink } firstVolume { permalink } latestVolume { thumbnailUri } episodes: readableProducts(types: [EPISODE], first: 0) { totalCount } volumes: readableProducts(types: [VOLUME], first: 0) { totalCount } } }";

#[derive(Debug, Deserialize)]
pub struct GraphQlEnvelope<T> {
    pub data: Option<T>,
    #[serde(default)]
    pub errors: Option<Vec<GraphQlError>>,
}

#[derive(Debug, Deserialize)]
pub struct GraphQlError {
    pub message: String,
}

impl<T> GraphQlEnvelope<T> {
    pub fn into_data(self) -> Result<T> {
        match self.data {
            Some(data) => Ok(data),
            None => {
                let message = self
                    .errors
                    .map(|errors| {
                        errors
                            .into_iter()
                            .map(|error| error.message)
                            .collect::<Vec<_>>()
                            .join("; ")
                    })
                    .filter(|message| !message.is_empty())
                    .unwrap_or_else(|| "empty GraphQL response".to_string());
                Err(anyhow!("GraphQL error: {message}"))
            }
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct SeriesListData {
    #[serde(flatten)]
    pub nodes: std::collections::BTreeMap<String, Option<SerialGroupNode>>,
}

#[derive(Debug, Deserialize)]
pub struct SerialGroupNode {
    pub series: SeriesConnection,
}

#[derive(Debug, Deserialize)]
pub struct SeriesConnection {
    pub edges: Vec<SeriesEdge>,
}

#[derive(Debug, Deserialize)]
pub struct SeriesEdge {
    pub node: SeriesItem,
}

#[derive(Debug, Deserialize)]
pub struct SeriesItem {
    #[serde(rename = "databaseId")]
    pub database_id: String,
    pub title: String,
    #[serde(rename = "thumbnailUri", default)]
    pub thumbnail_uri: Option<String>,
    #[serde(rename = "firstEpisode", default)]
    pub first_episode: Option<Permalink>,
    #[serde(rename = "firstVolume", default)]
    pub first_volume: Option<Permalink>,
    #[serde(rename = "latestEpisode", default)]
    pub latest_episode: Option<LatestEpisode>,
    #[serde(rename = "latestVolume", default)]
    pub latest_volume: Option<LatestVolume>,
    #[serde(rename = "likeCount", default)]
    pub like_count: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct Permalink {
    pub permalink: String,
}

#[derive(Debug, Deserialize)]
pub struct LatestEpisode {
    #[serde(rename = "publishedAt", default)]
    pub published_at: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct LatestVolume {
    #[serde(rename = "thumbnailUri", default)]
    pub thumbnail_uri: Option<String>,
}

impl SeriesItem {
    pub fn cover(&self) -> String {
        self.thumbnail_uri
            .clone()
            .or_else(|| self.latest_volume.as_ref().and_then(|v| v.thumbnail_uri.clone()))
            .unwrap_or_default()
    }

    /// Only series that have a readable entry (an episode or a volume) are
    /// usable; the first one also identifies the series page.
    pub fn permalink(&self) -> Option<&str> {
        self.first_episode
            .as_ref()
            .or(self.first_volume.as_ref())
            .map(|entry| entry.permalink.as_str())
    }

    pub fn latest_published_at(&self) -> i64 {
        self.latest_episode
            .as_ref()
            .and_then(|episode| episode.published_at.as_deref())
            .and_then(parse_timestamp)
            .unwrap_or(0)
    }

    pub fn into_manga(self, source_id: i64) -> Option<MangaInfo> {
        if self.permalink().is_none() {
            return None;
        }
        let cover_url = self.cover();
        Some(MangaInfo {
            source_id,
            title: self.title,
            author: Vec::new(),
            genre: Vec::new(),
            status: None,
            description: None,
            path: self.database_id,
            cover_url,
        })
    }
}

#[derive(Debug, Deserialize)]
pub struct SearchData {
    #[serde(rename = "searchSeries")]
    pub search_series: SeriesConnection,
}

#[derive(Debug, Deserialize)]
pub struct SeriesData {
    pub series: SeriesDetails,
}

#[derive(Debug, Deserialize)]
pub struct SeriesDetails {
    #[serde(rename = "databaseId")]
    pub database_id: String,
    pub title: String,
    #[serde(default)]
    pub author: Option<Author>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(rename = "thumbnailUri", default)]
    pub thumbnail_uri: Option<String>,
    #[serde(rename = "latestVolume", default)]
    pub latest_volume: Option<LatestVolume>,
    #[serde(default)]
    pub episodes: TotalCount,
    #[serde(default)]
    pub volumes: TotalCount,
}

#[derive(Debug, Default, Deserialize)]
pub struct Author {
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct TotalCount {
    #[serde(rename = "totalCount", default)]
    pub total_count: i64,
}

impl SeriesDetails {
    pub fn into_manga(self, source_id: i64) -> MangaInfo {
        let cover_url = self
            .thumbnail_uri
            .or_else(|| self.latest_volume.as_ref().and_then(|v| v.thumbnail_uri.clone()))
            .unwrap_or_default();
        MangaInfo {
            source_id,
            title: self.title,
            author: self
                .author
                .and_then(|author| author.name)
                .map(|name| vec![name])
                .unwrap_or_default(),
            genre: Vec::new(),
            status: None,
            description: self
                .description
                .filter(|text| !text.trim().is_empty())
                .map(|text| text.trim().to_string()),
            path: self.database_id,
            cover_url,
        }
    }
}

/// One entry of `/api/viewer/pagination_readable_products`.
#[derive(Debug, Deserialize)]
pub struct ReadableProduct {
    #[serde(rename = "readable_product_id")]
    pub readable_product_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(rename = "display_open_at", default)]
    pub display_open_at: Option<String>,
    #[serde(rename = "viewer_uri", default)]
    pub viewer_uri: String,
    #[serde(rename = "purchase_info", default)]
    pub purchase_info: PurchaseInfo,
}

#[derive(Debug, Default, Deserialize)]
pub struct PurchaseInfo {
    #[serde(rename = "can_read", default)]
    pub can_read: bool,
    #[serde(default)]
    pub unavailable: bool,
}

impl ReadableProduct {
    pub fn is_locked(&self) -> bool {
        !self.purchase_info.can_read && !self.purchase_info.unavailable
    }

    /// `episode` or `volume`, taken from the viewer URI.
    pub fn kind(&self) -> &str {
        self.viewer_uri
            .split('/')
            .find(|segment| *segment == "episode" || *segment == "volume")
            .unwrap_or("episode")
    }

    pub fn into_chapter(self, source_id: i64, kind: &str) -> ChapterInfo {
        let prefix = if self.purchase_info.unavailable {
            "🔒 "
        } else if self.is_locked() {
            "💴 "
        } else {
            ""
        };
        let volume_prefix = if kind == "volume" { "(Volume) " } else { "" };
        let uploaded = self
            .display_open_at
            .as_deref()
            .and_then(parse_timestamp)
            .unwrap_or(0);
        ChapterInfo {
            source_id,
            title: format!("{prefix}{volume_prefix}{}", self.title),
            path: format!("{kind}/{}", self.readable_product_id),
            number: -1.0,
            scanlator: None,
            uploaded,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ViewerDto {
    #[serde(rename = "readableProduct")]
    pub readable_product: ViewerReadableProduct,
}

#[derive(Debug, Deserialize)]
pub struct ViewerReadableProduct {
    #[serde(rename = "pageStructure", default)]
    pub page_structure: Option<PageStructure>,
}

#[derive(Debug, Deserialize)]
pub struct PageStructure {
    #[serde(default)]
    pub pages: Vec<PageEntry>,
    #[serde(rename = "choJuGiga", default)]
    pub cho_ju_giga: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PageEntry {
    #[serde(default)]
    pub src: Option<String>,
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
}

impl PageStructure {
    pub fn image_urls(self) -> Result<Vec<String>> {
        if self.pages.is_empty() {
            bail!("chapter page structure has no pages");
        }
        let scrambled = self.cho_ju_giga.as_deref() == Some("baku");
        let pages: Vec<String> = self
            .pages
            .into_iter()
            .filter(|page| page.kind.as_deref() == Some("main"))
            .filter_map(|page| page.src)
            .filter(|src| !src.trim().is_empty())
            .map(|src| {
                if scrambled {
                    format!("{src}#scramble")
                } else {
                    src
                }
            })
            .collect();
        if pages.is_empty() {
            bail!("chapter has no readable image pages");
        }
        Ok(pages)
    }
}

fn parse_timestamp(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.timestamp_millis())
}

/// Standard base64 (no line wrapping), used for GraphQL node ids.
pub fn base64_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let first = chunk[0] as u32;
        let second = chunk.get(1).copied().unwrap_or(0) as u32;
        let third = chunk.get(2).copied().unwrap_or(0) as u32;
        let combined = (first << 16) | (second << 8) | third;
        output.push(ALPHABET[((combined >> 18) & 63) as usize] as char);
        output.push(ALPHABET[((combined >> 12) & 63) as usize] as char);
        output.push(if chunk.len() > 1 {
            ALPHABET[((combined >> 6) & 63) as usize] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            ALPHABET[(combined & 63) as usize] as char
        } else {
            '='
        });
    }
    output
}

/// Descramble a GigaViewer `choJuGiga == "baku"` page.
///
/// The site shuffles 4×4 blocks of size `floor(size / 32) * 8`; the same
/// permutation is applied here with the colours decoded (and re-encoded as
/// JPEG 90, like the original interceptor).
pub fn descramble_image(bytes: &[u8]) -> Result<Vec<u8>> {
    const DIVIDE: u32 = 4;
    const MULTIPLE: u32 = 8;

    let source = image::load_from_memory(bytes)
        .map_err(|error| anyhow!("decoding scrambled image: {error}"))?
        .to_rgba8();
    let (width, height) = source.dimensions();
    let block_width = (width / (DIVIDE * MULTIPLE)).saturating_mul(MULTIPLE);
    let block_height = (height / (DIVIDE * MULTIPLE)).saturating_mul(MULTIPLE);
    if block_width == 0 || block_height == 0 {
        return Ok(bytes.to_vec());
    }
    let mut result = source.clone();
    for index in 0..(DIVIDE * DIVIDE) {
        let dst_block = (index % DIVIDE) * DIVIDE + (index / DIVIDE);
        let src_x = (index % DIVIDE) * block_width;
        let src_y = (index / DIVIDE) * block_height;
        let dst_x = (dst_block % DIVIDE) * block_width;
        let dst_y = (dst_block / DIVIDE) * block_height;
        for y in 0..block_height {
            for x in 0..block_width {
                let pixel = source.get_pixel(src_x + x, src_y + y);
                result.put_pixel(dst_x + x, dst_y + y, *pixel);
            }
        }
    }
    let mut output = Vec::new();
    let mut encoder =
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, 90);
    encoder
        .encode_image(&result)
        .map_err(|error| anyhow!("encoding descrambled image: {error}"))?;
    Ok(output)
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn base64_matches_standard_encoding() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(
            base64_encode(b"SerialGroup:13932016480029138639"),
            "U2VyaWFsR3JvdXA6MTM5MzIwMTY0ODAwMjkxMzg2Mzk="
        );
    }

    #[test]
    fn node_variables_base64_encode_serial_groups() {
        let variables = node_variables(&["42".to_string(), "Genre:7".to_string()]);
        assert_eq!(variables[0].0, "id0");
        assert_eq!(base64_encode(b"SerialGroup:42"), variables[0].1);
        assert_eq!(base64_encode(b"Genre:7"), variables[1].1);
    }
}
