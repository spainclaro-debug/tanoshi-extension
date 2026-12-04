//! Asura Scans (`https://asurascans.com`) — Rust port of the Keiyoushi
//! Tachiyomi extension.
//!
//! The website HTML sits behind Cloudflare (403 for plain HTTP clients), but
//! the reader's public JSON API at `https://api.asurascans.com/api` is open, so
//! this port uses only the API:
//!
//! | operation | endpoint |
//! |---|---|
//! | popular | `GET /series?offset=…&limit=20&sort=popular&order=desc` |
//! | latest | `GET /series?offset=…&limit=20&sort=latest&order=desc` |
//! | search | `GET /series?offset=…&limit=20&search=…` |
//! | details | `GET /series/{slug}` → `series` |
//! | chapters | `GET /series/{slug}/chapters` → `data[]` (`is_premium`, `early_access_until`) |
//! | pages | `GET /series/{slug}/chapters/{number}` → `data.chapter.pages[]` |
//!
//! `MangaInfo.path` is the series slug; `ChapterInfo.path` is
//! `"{slug}|{number}"`. Premium and early-access chapters are skipped (the
//! API returns no pages for them). Scrambled pages — pages that carry `tiles`
//! metadata — get a `#{…}` fragment with the tile permutation; see
//! [`descramble_image`].

use anyhow::{Context, Result, anyhow, bail};
use image::ImageEncoder;
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use serde::de::DeserializeOwned;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod dto;
use dto::*;

extension_utils::export_extension!(register, AsuraScans, NAME);

const ID: i64 = 6247824327199706550;
const NAME: &str = "Asura Scans";
const URL: &str = "https://asurascans.com";
const API_URL: &str = "https://api.asurascans.com/api";
const ICON_URL: &str = "https://asurascans.com/favicon.ico";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const PER_PAGE: i64 = 20;
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";

pub struct AsuraScans {
    client: RateLimitedAgent,
}

impl Default for AsuraScans {
    fn default() -> Self {
        Self {
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), Some(1.0)),
        }
    }
}

fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn parse_millis(value: Option<&str>) -> i64 {
    value
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|date| date.timestamp_millis())
        .unwrap_or(0)
}

/// Render a chapter number the way the site does: `206.5`, never `206.50`.
fn format_number(number: f64) -> String {
    if number.fract() == 0.0 {
        format!("{}", number as i64)
    } else {
        number.to_string()
    }
}

fn split_names(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or_default()
        .split(['/', ','])
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

fn push_unique(values: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if !value.is_empty() && !values.iter().any(|existing| existing == value) {
        values.push(value.to_string());
    }
}

fn status_name(status: Option<&str>) -> Option<String> {
    let status = status?.trim().to_ascii_lowercase();
    if status.is_empty() {
        return None;
    }
    Some(
        match status.as_str() {
            "ongoing" => "Ongoing",
            "completed" => "Completed",
            "hiatus" => "Hiatus",
            "dropped" | "axed" => "Cancelled",
            _ => "Unknown",
        }
        .to_string(),
    )
}

fn format_count(count: i64) -> String {
    if count >= 1_000_000 {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    } else if count >= 1_000 {
        format!("{:.1}K", count as f64 / 1_000.0)
    } else {
        count.to_string()
    }
}

/// Strip the inline HTML the API puts in `description`.
fn html_to_text(html: &str) -> String {
    let document = scraper::Html::parse_fragment(html);
    let selector = scraper::Selector::parse("p").expect("static selector");
    let paragraphs: Vec<String> = document
        .select(&selector)
        .filter_map(extension_utils::description_text)
        .collect();
    if paragraphs.is_empty() {
        document
            .root_element()
            .text()
            .collect::<Vec<_>>()
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        paragraphs.join("\n\n")
    }
}

fn alternative_titles(series: &Series) -> Vec<String> {
    let mut titles: Vec<String> = Vec::new();
    if let Some(alt_titles) = series.alt_titles.as_deref() {
        for title in alt_titles {
            push_unique(&mut titles, title);
        }
    }
    if let Some(alternative) = series.alternative_titles.as_deref() {
        let split: Vec<&str> = if alternative.contains('•') {
            alternative.split('•').collect()
        } else {
            alternative.split(',').collect()
        };
        for title in split {
            push_unique(&mut titles, title);
        }
    }
    titles
}

fn build_description(series: &Series) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();

    let mut metadata: Vec<String> = Vec::new();
    if let Some(rank) = series.popularity_rank {
        metadata.push(format!("Rank: #{rank}"));
    }
    if let Some(rating) = series.rating {
        metadata.push(format!("Rating: {rating:.2}"));
    }
    if let Some(count) = series.bookmark_count {
        metadata.push(format!("Bookmarks: {}", format_count(count)));
    }
    if !metadata.is_empty() {
        parts.push(metadata.join(" • "));
    }

    if let Some(description) = series.description.as_deref() {
        let text = html_to_text(description);
        let text = text.trim();
        if !text.is_empty() {
            parts.push(text.to_string());
        }
    }

    let alt_titles = alternative_titles(series);
    if !alt_titles.is_empty() {
        let mut section = String::from("Alternative Titles:");
        for title in &alt_titles {
            section.push_str("\n- ");
            section.push_str(title);
        }
        parts.push(section);
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

impl Series {
    fn into_manga(self, source_id: i64) -> MangaInfo {
        let cover_url = self
            .cover
            .clone()
            .or_else(|| self.cover_url.clone())
            .unwrap_or_default();

        let mut author: Vec<String> = Vec::new();
        for name in split_names(self.author.as_deref()) {
            push_unique(&mut author, &name);
        }
        for name in split_names(self.artist.as_deref()) {
            push_unique(&mut author, &name);
        }

        let mut genre: Vec<String> = Vec::new();
        if let Some(kind) = self.kind.as_deref().map(str::trim).filter(|kind| !kind.is_empty()) {
            let mut chars = kind.chars();
            let capitalized = match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            };
            push_unique(&mut genre, &capitalized);
        }
        for tag in self.genres.as_deref().unwrap_or_default() {
            push_unique(&mut genre, &tag.name);
        }

        let description = build_description(&self);
        MangaInfo {
            source_id,
            title: self.title,
            author,
            genre,
            status: status_name(self.status.as_deref()),
            description,
            path: self.slug,
            cover_url,
        }
    }
}

impl Chapter {
    /// Premium chapters are never readable; early-access chapters are locked
    /// until their timer runs out (the API returns no pages for both).
    fn is_locked(&self, now_millis: i64) -> bool {
        if self.is_premium {
            return true;
        }
        self.early_access_until
            .as_deref()
            .and_then(|until| chrono::DateTime::parse_from_rfc3339(until).ok())
            .map(|until| until.timestamp_millis() > now_millis)
            .unwrap_or(false)
    }

    fn into_chapter(self, slug: &str, source_id: i64) -> ChapterInfo {
        let number_text = format_number(self.number);
        let mut title = format!("Chapter {number_text}");
        if let Some(subtitle) = self
            .title
            .as_deref()
            .map(str::trim)
            .filter(|subtitle| !subtitle.is_empty())
        {
            title.push_str(" - ");
            title.push_str(subtitle);
        }
        ChapterInfo {
            source_id,
            title,
            path: format!("{slug}|{number_text}"),
            number: self.number,
            scanlator: None,
            uploaded: parse_millis(self.published_at.as_deref())
                .max(parse_millis(self.created_at.as_deref())),
        }
    }
}

/// A stored chapter path is `"{slug}|{number}"`.
fn split_chapter_path(path: &str) -> Result<(&str, &str)> {
    match path.split_once('|') {
        Some((slug, number)) if !slug.trim().is_empty() && !number.trim().is_empty() => {
            Ok((slug.trim(), number.trim()))
        }
        _ => bail!("{NAME}: unexpected chapter path {path:?} (refresh the chapter list)"),
    }
}

impl AsuraScans {
    fn get_json<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
        log::debug!("{NAME}: GET {url}");
        self.client
            .fetch_json::<T>(url)
            .with_context(|| format!("requesting {url}"))
    }

    /// One page of the series listing.
    fn listing(
        &self,
        page: i64,
        sort: &str,
        query: Option<&str>,
    ) -> Result<Vec<MangaInfo>> {
        let page = page.max(1);
        let offset = (page - 1) * PER_PAGE;
        let mut url = format!("{API_URL}/series?offset={offset}&limit={PER_PAGE}");
        match query.map(str::trim).filter(|query| !query.is_empty()) {
            Some(query) => {
                url.push_str("&search=");
                url.push_str(&urlencoding::encode(query));
            }
            None => {
                url.push_str("&sort=");
                url.push_str(sort);
                url.push_str("&order=desc");
            }
        }
        let envelope: Envelope<Vec<Series>> = self.get_json(&url)?;
        Ok(envelope
            .data
            .unwrap_or_default()
            .into_iter()
            .map(|series| series.into_manga(ID))
            .collect())
    }

    fn series(&self, slug: &str) -> Result<Series> {
        let url = format!("{API_URL}/series/{}", urlencoding::encode(slug));
        let detail: SeriesDetail = self.get_json(&url)?;
        Ok(detail.series)
    }
}

impl Extension for AsuraScans {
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
        self.listing(page, "popular", None)
    }

    fn get_latest_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        self.listing(page, "latest", None)
    }

    fn search_manga(
        &self,
        page: i64,
        query: Option<String>,
        _filters: Option<Vec<Input>>,
    ) -> Result<Vec<MangaInfo>> {
        match query.as_deref().map(str::trim).filter(|query| !query.is_empty()) {
            Some(query) => self.listing(page, "popular", Some(query)),
            // Browsing with an empty query shows the latest updates.
            None => self.listing(page, "latest", None),
        }
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let slug = path.trim().trim_matches('/');
        let slug = slug.rsplit('/').next().unwrap_or(slug);
        Ok(self.series(slug)?.into_manga(ID))
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let slug = path.trim().trim_matches('/');
        let slug = slug.rsplit('/').next().unwrap_or(slug);
        let url = format!("{API_URL}/series/{}/chapters", urlencoding::encode(slug));
        let envelope: Envelope<Vec<Chapter>> = self.get_json(&url)?;
        let now = now_millis();
        Ok(envelope
            .data
            .unwrap_or_default()
            .into_iter()
            .filter(|chapter| !chapter.is_locked(now))
            .map(|chapter| chapter.into_chapter(slug, ID))
            .collect())
    }

    fn get_pages(&self, path: String) -> Result<Vec<String>> {
        let (slug, number) = split_chapter_path(&path)?;
        let url = format!(
            "{API_URL}/series/{}/chapters/{}",
            urlencoding::encode(slug),
            urlencoding::encode(number)
        );
        let envelope: ChapterPagesEnvelope = self.get_json(&url)?;
        let data = envelope.data;
        if data.chapter.pages.is_empty() {
            let gate = data.access_gate.as_deref().unwrap_or_default().trim();
            return Err(if gate.is_empty() {
                anyhow!("{NAME}: chapter has no readable pages (premium or early access)")
            } else {
                anyhow!("{NAME}: chapter is gated ({gate})")
            });
        }
        Ok(data
            .chapter
            .pages
            .iter()
            .map(|page| match PageData::from_page(page) {
                Some(page_data) => match serde_json::to_string(&page_data) {
                    Ok(fragment) => format!("{}#{fragment}", page.url),
                    Err(_) => page.url.clone(),
                },
                None => page.url.clone(),
            })
            .collect())
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        let (raw_url, fragment) = match url.split_once('#') {
            Some((raw, fragment)) => (raw.to_string(), Some(fragment.to_string())),
            None => (url.clone(), None),
        };
        let referer = format!("{URL}/");
        log::debug!("{NAME}: GET image {raw_url}");
        let bytes = self
            .client
            .fetch_image_with_headers(&raw_url, Some(&referer), &[])
            .with_context(|| format!("downloading {raw_url}"))?;
        let Some(fragment) = fragment else {
            return Ok(bytes);
        };
        let Ok(page_data) = serde_json::from_str::<PageData>(&fragment) else {
            return Ok(bytes);
        };
        match descramble_image(&bytes, &page_data) {
            Ok(descrambled) => Ok(extension_utils::bytes::Bytes::from(descrambled)),
            Err(error) => {
                log::warn!("{NAME}: could not descramble {raw_url}: {error:#}");
                Ok(bytes)
            }
        }
    }
}

/// Re-assemble a tile-shuffled page.
///
/// The API ships `tiles` where `tiles[w] = j` means "source tile w becomes
/// destination tile j"; tiles are laid out in `tile_cols × tile_rows` cells.
fn descramble_tiles(
    source: &image::RgbaImage,
    page_data: &PageData,
) -> Result<image::RgbaImage> {
    let (width, height) = source.dimensions();
    let cols = page_data.tile_cols.max(1);
    let rows = page_data.tile_rows.max(1);
    let tile_width = width / cols;
    let tile_height = height / rows;
    if tile_width == 0 || tile_height == 0 {
        bail!("image {width}x{height} is too small to split into {cols}x{rows} tiles");
    }
    let cells = cols.saturating_mul(rows);
    let mut output = image::RgbaImage::new(tile_width * cols, tile_height * rows);
    for (index, &destination) in page_data.tiles.iter().enumerate() {
        let index = index as u32;
        if index >= cells || destination >= cells {
            continue;
        }
        let src_col = index % cols;
        let src_row = index / cols;
        let dst_col = destination % cols;
        let dst_row = destination / cols;
        for y in 0..tile_height {
            for x in 0..tile_width {
                let pixel = source.get_pixel(
                    src_col * tile_width + x,
                    src_row * tile_height + y,
                );
                output.put_pixel(dst_col * tile_width + x, dst_row * tile_height + y, *pixel);
            }
        }
    }
    Ok(output)
}

/// Decode, descramble and re-encode a scrambled page.
///
/// JPEG 95 is used when every tile is present (the common case, small output);
/// PNG is used when the permutation leaves holes so transparency survives.
fn descramble_image(bytes: &[u8], page_data: &PageData) -> Result<Vec<u8>> {
    let source = image::load_from_memory(bytes)
        .map_err(|error| anyhow!("decoding scrambled page: {error}"))?
        .to_rgba8();
    let output = descramble_tiles(&source, page_data)?;
    let cells = page_data.tile_cols.max(1).saturating_mul(page_data.tile_rows.max(1));
    let complete = page_data.tiles.len() as u32 >= cells;

    let mut encoded = Vec::new();
    if complete {
        let rgb = image::DynamicImage::ImageRgba8(output).to_rgb8();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut encoded, 95);
        encoder
            .encode_image(&rgb)
            .map_err(|error| anyhow!("encoding descrambled page: {error}"))?;
    } else {
        let encoder = image::codecs::png::PngEncoder::new(&mut encoded);
        encoder
            .write_image(
                output.as_raw(),
                output.width(),
                output.height(),
                image::ExtendedColorType::Rgba8,
            )
            .map_err(|error| anyhow!("encoding descrambled page: {error}"))?;
    }
    Ok(encoded)
}

#[cfg(test)]
mod test {
    use super::*;
    use image::{Rgba, RgbaImage};

    fn series(status: &str, author: &str) -> Series {
        Series {
            slug: "test-series".to_string(),
            title: "Test Series".to_string(),
            alt_titles: Some(vec!["Alt One".to_string()]),
            alternative_titles: None,
            description: Some("<p>Hello <b>world</b>.</p><p>Second.</p>".to_string()),
            cover: Some("https://cdn/cover.webp".to_string()),
            cover_url: None,
            status: Some(status.to_string()),
            kind: Some("manhwa".to_string()),
            author: Some(author.to_string()),
            artist: Some("Studio X".to_string()),
            popularity_rank: Some(1),
            bookmark_count: Some(90_164),
            rating: Some(9.61),
            genres: Some(vec![Genre {
                name: "Action".to_string(),
            }]),
        }
    }

    #[test]
    fn formats_numbers_like_the_site() {
        assert_eq!(format_number(102.0), "102");
        assert_eq!(format_number(206.5), "206.5");
        assert_eq!(format_number(0.0), "0");
    }

    #[test]
    fn maps_statuses() {
        assert_eq!(status_name(Some("ongoing")).as_deref(), Some("Ongoing"));
        assert_eq!(status_name(Some("completed")).as_deref(), Some("Completed"));
        assert_eq!(status_name(Some("hiatus")).as_deref(), Some("Hiatus"));
        assert_eq!(status_name(Some("dropped")).as_deref(), Some("Cancelled"));
        assert_eq!(status_name(Some("axed")).as_deref(), Some("Cancelled"));
        assert_eq!(status_name(Some("weird")).as_deref(), Some("Unknown"));
        assert_eq!(status_name(None), None);
    }

    #[test]
    fn splits_chapter_paths() {
        assert_eq!(
            split_chapter_path("damn-reincarnation|102").unwrap(),
            ("damn-reincarnation", "102")
        );
        assert_eq!(
            split_chapter_path("murim-login|206.5").unwrap(),
            ("murim-login", "206.5")
        );
        assert!(split_chapter_path("damn-reincarnation").is_err());
    }

    #[test]
    fn builds_detail_fields() {
        let manga = series("ongoing", "Park Jungyeol/ wooden horse").into_manga(ID);
        assert_eq!(manga.path, "test-series");
        assert_eq!(manga.status.as_deref(), Some("Ongoing"));
        assert_eq!(
            manga.author,
            ["Park Jungyeol", "wooden horse", "Studio X"]
        );
        assert_eq!(manga.genre, ["Manhwa", "Action"]);
        let description = manga.description.unwrap();
        assert!(description.starts_with("Rank: #1 • Rating: 9.61 • Bookmarks: 90.2K"));
        assert!(description.contains("Hello world.\n\nSecond."));
        assert!(description.contains("Alternative Titles:\n- Alt One"));
    }

    #[test]
    fn chapter_lock_rules() {
        let locked = Chapter {
            number: 1.0,
            title: None,
            is_premium: true,
            early_access_until: None,
            published_at: None,
            created_at: None,
        };
        assert!(locked.is_locked(now_millis()));

        let mut future = Chapter {
            number: 1.0,
            title: None,
            is_premium: false,
            early_access_until: Some("2999-01-01T00:00:00Z".to_string()),
            published_at: None,
            created_at: None,
        };
        assert!(future.is_locked(now_millis()));
        future.early_access_until = Some("2000-01-01T00:00:00Z".to_string());
        assert!(!future.is_locked(now_millis()));
    }

    #[test]
    fn page_data_fragment_round_trip() {
        let page = Page {
            url: "https://cdn/page.webp".to_string(),
            tiles: Some(vec![3, 0, 1, 2]),
            tile_cols: Some(2),
            tile_rows: Some(2),
        };
        let data = PageData::from_page(&page).unwrap();
        let fragment = serde_json::to_string(&data).unwrap();
        assert_eq!(fragment, r#"{"tiles":[3,0,1,2],"tileCols":2,"tileRows":2}"#);
        assert_eq!(serde_json::from_str::<PageData>(&fragment).unwrap(), data);
        let plain = Page {
            tiles: None,
            ..page
        };
        assert!(PageData::from_page(&plain).is_none());
    }

    #[test]
    fn descramble_image_pipeline_round_trips() {
        let colors = [
            Rgba([255, 0, 0, 255]),
            Rgba([0, 255, 0, 255]),
            Rgba([0, 0, 255, 255]),
            Rgba([255, 255, 255, 255]),
        ];
        // Original image: tile i is a solid colour (2x2 grid of 2x2 tiles).
        let mut original = RgbaImage::new(4, 4);
        for tile in 0..4u32 {
            for y in 0..2u32 {
                for x in 0..2u32 {
                    original.put_pixel((tile % 2) * 2 + x, (tile / 2) * 2 + y, colors[tile as usize]);
                }
            }
        }
        // Scrambled page the CDN would serve: destination tile j holds source tile w.
        let tiles = [2u32, 3, 0, 1];
        let mut scrambled = RgbaImage::new(4, 4);
        for (w, &j) in tiles.iter().enumerate() {
            let w = w as u32;
            for y in 0..2u32 {
                for x in 0..2u32 {
                    scrambled.put_pixel(
                        (j % 2) * 2 + x,
                        (j / 2) * 2 + y,
                        *original.get_pixel((w % 2) * 2 + x, (w / 2) * 2 + y),
                    );
                }
            }
        }
        let mut encoded = Vec::new();
        image::DynamicImage::ImageRgba8(scrambled)
            .write_to(&mut std::io::Cursor::new(&mut encoded), image::ImageFormat::Png)
            .unwrap();

        let page_data = PageData {
            tiles: tiles.to_vec(),
            tile_cols: 2,
            tile_rows: 2,
        };
        let fixed = descramble_image(&encoded, &page_data).unwrap();
        let decoded = image::load_from_memory(&fixed).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (4, 4));
        for (tile, expected) in colors.iter().enumerate() {
            let pixel = decoded.get_pixel(((tile as u32) % 2) * 2, ((tile as u32) / 2) * 2);
            // JPEG 95 keeps flat colours very close; allow a small tolerance.
            for channel in 0..3 {
                let diff = (pixel[channel] as i32 - expected[channel] as i32).abs();
                assert!(diff <= 8, "tile {tile} channel {channel} diff {diff}");
            }
        }
    }

    #[test]
    fn descrambles_tiles() {
        // 2x2 grid of 2x2 tiles; tile i is a solid colour.
        let colors = [
            Rgba([255, 0, 0, 255]),   // tile 0 red
            Rgba([0, 255, 0, 255]),   // tile 1 green
            Rgba([0, 0, 255, 255]),   // tile 2 blue
            Rgba([255, 255, 255, 255]), // tile 3 white
        ];
        let mut source = RgbaImage::new(4, 4);
        for tile in 0..4u32 {
            for y in 0..2u32 {
                for x in 0..2u32 {
                    source.put_pixel(
                        (tile % 2) * 2 + x,
                        (tile / 2) * 2 + y,
                        colors[tile as usize],
                    );
                }
            }
        }
        let data = PageData {
            tiles: vec![2, 3, 0, 1],
            tile_cols: 2,
            tile_rows: 2,
        };
        let output = descramble_tiles(&source, &data).unwrap();
        // source tile 2 -> destination 0, source 3 -> 1, source 0 -> 2, source 1 -> 3
        assert_eq!(output.get_pixel(0, 0), &colors[2]);
        assert_eq!(output.get_pixel(2, 0), &colors[3]);
        assert_eq!(output.get_pixel(0, 2), &colors[0]);
        assert_eq!(output.get_pixel(2, 2), &colors[1]);
    }
}
