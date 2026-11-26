//! **ComiciViewer multisrc** — one Rust plugin for the 27 Keiyoushi sources
//! built on `lib-multisrc/comiciviewer`.
//!
//! Site selection is identical to the other multisrc ports: the installed file
//! name (`lib<key>.so`) picks the entry from the embedded
//! [`sites.json`](../sites.json); because `std::env::args()` is empty inside a
//! `dlopen`ed library the worker's `/proc/self/cmdline` (`--plugin <path>`) is
//! read instead, with a `dladdr` fallback.
//!
//! Live behaviour (from the Keiyoushi theme; the host sites currently answer
//! 403 "access restricted" to non-Japanese networks, so this port is written
//! against the upstream contract and could not be verified from here):
//! - latest: `GET /series/list/up/<page>` HTML, `div.series-list-item` entries;
//! - popular: `GET /ranking/manga` with `rsc: 1`, the React-server-component
//!   payload is scanned for the `series-list mode-ranking` object;
//! - search: `GET /api/search?q=&page=&size=`;
//! - details/chapters: `GET /api/episodes?seriesHash=&episodeFrom=1&episodeTo=9999`
//!   plus `GET /api/series/access?seriesHash=` for locked-episode flags;
//! - pages: `GET /api/episodes/<id>` → direct `content` images, or the
//!   `comici-viewer-id` viewer API (`/api/book/contentsInfo`) for viewer
//!   episodes; pages carry `#scramble=<tiles>` when the CDN shuffles tiles.

use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use scraper::Html;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod dto;
use dto::*;

extension_utils::export_extension!(register, ComiciViewer, NAME);

const NAME: &str = "ComiciViewer";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";
const SEARCH_PAGE_SIZE: i64 = 24;
const RANKING_PATH: &str = "/ranking/manga";

#[derive(Clone, Debug, serde::Deserialize)]
pub struct Site {
    pub key: String,
    pub name: String,
    pub url: String,
    pub id: i64,
    #[serde(default = "default_lang")]
    pub lang: String,
    #[serde(default)]
    pub nsfw: bool,
    #[serde(default)]
    pub icon: Option<String>,
}

fn default_lang() -> String {
    "ja".to_string()
}

impl Site {
    fn base(&self) -> String {
        self.url.trim_end_matches('/').to_string()
    }

    fn referer(&self) -> String {
        format!("{}/", self.base())
    }

    fn icon(&self) -> String {
        self.icon
            .clone()
            .unwrap_or_else(|| format!("{}/favicon.ico", self.base()))
    }

    fn api(&self) -> String {
        format!("{}/api", self.base())
    }
}

static SITES: OnceLock<Vec<Site>> = OnceLock::new();

fn sites() -> &'static [Site] {
    SITES.get_or_init(|| {
        serde_json::from_str(include_str!("../sites.json"))
            .expect("embedded sites.json must be valid")
    })
}

fn key_from_path(path: &str) -> Option<String> {
    let file = std::path::Path::new(path)
        .file_name()?
        .to_string_lossy()
        .to_string();
    let stem = file
        .strip_suffix(".so")
        .or_else(|| file.strip_suffix(".SO"))
        .unwrap_or(&file);
    let stem = stem.strip_prefix("lib").unwrap_or(stem);
    (!stem.is_empty()).then(|| stem.to_string())
}

fn process_args() -> Vec<String> {
    match std::fs::read("/proc/self/cmdline") {
        Ok(bytes) => bytes
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn own_library_path() -> Option<String> {
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        let address = selected_key as *const () as *mut libc::c_void;
        if libc::dladdr(address, &mut info) != 0 && !info.dli_fname.is_null() {
            let name = std::ffi::CStr::from_ptr(info.dli_fname).to_string_lossy();
            return Some(name.into_owned());
        }
    }
    None
}

fn selected_key() -> Option<String> {
    if let Ok(key) = std::env::var("TANOSHI_MULTISRC_SITE")
        && !key.trim().is_empty()
    {
        return Some(key.trim().to_string());
    }
    let args = process_args();
    log::debug!("{NAME}: process arguments: {args:?}");
    if let Some(key) = args
        .iter()
        .position(|arg| arg == "--plugin")
        .and_then(|index| args.get(index + 1))
        .and_then(|path| key_from_path(path))
    {
        return Some(key);
    }
    if let Some(key) = args
        .iter()
        .find(|arg| arg.ends_with(".so") || arg.ends_with(".SO"))
        .and_then(|path| key_from_path(path))
    {
        return Some(key);
    }
    own_library_path().and_then(|path| key_from_path(&path))
}

fn selected_site() -> Site {
    let fallback = || {
        sites()
            .first()
            .cloned()
            .expect("sites.json must not be empty")
    };
    let Some(key) = selected_key() else {
        log::warn!("{NAME}: no plugin name detected, using the first site");
        return fallback();
    };
    match sites().iter().find(|site| site.key == key) {
        Some(site) => site.clone(),
        None => {
            let site = fallback();
            log::warn!("{NAME}: unknown site key {key}, using {}", site.key);
            site
        }
    }
}

pub struct ComiciViewer {
    site: Site,
    client: RateLimitedAgent,
}

impl Default for ComiciViewer {
    fn default() -> Self {
        let site = selected_site();
        log::info!("{NAME}: selected site {} ({})", site.key, site.url);
        Self {
            site,
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), None),
        }
    }
}

fn xhr_headers(referer: &str) -> [(&str, &str); 2] {
    [("X-Requested-With", "XMLHttpRequest"), ("Referer", referer)]
}

impl ComiciViewer {
    fn get_text(&self, url: &str, headers: &[(&str, &str)]) -> Result<String> {
        log::debug!("{NAME}: GET {url}");
        self.client
            .fetch_text_with_headers(url, headers)
            .with_context(|| format!("requesting {url}"))
    }

    fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T> {
        let referer = self.site.referer();
        let body = self.get_text(url, &xhr_headers(&referer))?;
        serde_json::from_str(&body).with_context(|| format!("parsing {url}"))
    }

    fn get_page(&self, url: &str) -> Result<Html> {
        let body = self.get_text(url, &[("Referer", &self.site.referer())])?;
        Ok(Html::parse_document(&body))
    }

    /// Latest updates (and the search-with-empty-query fallback): the theme's
    /// `/series/list/up/<page>` HTML listing.
    fn listing_page(&self, page: i64) -> Result<Vec<MangaInfo>> {
        let page = page.max(1);
        let url = format!("{}/series/list/up/{page}", self.site.base());
        let document = self.get_page(&url)?;
        let item =
            scraper::Selector::parse("div.series-list-item").expect("static selector");
        let link =
            scraper::Selector::parse("a.series-list-item-link").expect("static selector");
        let title = scraper::Selector::parse("div.series-list-item-h span[data-e2e=sliTitle]")
            .expect("static selector");
        let image =
            scraper::Selector::parse("img.series-list-item-img").expect("static selector");

        let mangas: Vec<MangaInfo> = document
            .select(&item)
            .filter_map(|entry| {
                let href = entry.select(&link).next()?.value().attr("href")?;
                let title_text = entry.select(&title).next().map(|el| {
                    el.text().collect::<String>().trim().to_string()
                })?;
                if title_text.is_empty() {
                    return None;
                }
                let cover_url = entry
                    .select(&image)
                    .next()
                    .and_then(|el| el.value().attr("src"))
                    .map(str::to_string)
                    .unwrap_or_default();
                Some(MangaInfo {
                    source_id: self.site.id,
                    title: title_text,
                    author: Vec::new(),
                    genre: Vec::new(),
                    status: None,
                    description: None,
                    path: series_hash(href)?,
                    cover_url,
                })
            })
            .collect();
        Ok(mangas)
    }

    /// Popular: the `/ranking/manga` React-server-components payload, looking
    /// for the `series-list mode-ranking` object (falls back to the latest
    /// listing if the payload shape changes).
    fn ranking(&self) -> Result<Vec<MangaInfo>> {
        let url = format!("{}{RANKING_PATH}", self.site.base());
        let referer = self.site.referer();
        let body = self.get_text(&url, &[("rsc", "1"), ("Referer", &referer)])?;
        let entries = parse_rsc_ranking(&body);
        if entries.is_empty() {
            log::warn!("{NAME}: no ranking entries parsed from {url}, falling back to latest");
            return self.listing_page(1);
        }
        Ok(entries
            .into_iter()
            .map(|entry| MangaInfo {
                source_id: self.site.id,
                title: entry.title,
                author: Vec::new(),
                genre: Vec::new(),
                status: None,
                description: None,
                path: entry.hash,
                cover_url: entry.cover,
            })
            .collect())
    }

    fn series_data(&self, series_hash: &str) -> Result<SeriesData> {
        let url = format!(
            "{}/episodes?seriesHash={}&episodeFrom=1&episodeTo=9999",
            self.site.api(),
            urlencoding::encode(series_hash)
        );
        let response: ApiResponse = self.get_json(&url)?;
        Ok(response.series)
    }

    fn series_access(&self, series_hash: &str) -> Vec<EpisodeAccess> {
        let url = format!(
            "{}/series/access?seriesHash={}",
            self.site.api(),
            urlencoding::encode(series_hash)
        );
        match self.get_json::<AccessApiResponse>(&url) {
            Ok(response) => response.series_access.episode_accesses,
            Err(error) => {
                log::warn!("{NAME}: access lookup failed for {series_hash}: {error:#}");
                Vec::new()
            }
        }
    }

    fn viewer_pages(&self, viewer_id: &str, content_id: i64) -> Result<Vec<String>> {
        let mut url = format!(
            "{}/book/contentsInfo?comici-viewer-id={}&contentId={content_id}&page-from=0",
            self.site.api(),
            urlencoding::encode(viewer_id)
        );
        let first: ViewerResponse = self.get_json(&format!("{url}&page-to=0"))?;
        let total = first.total_pages.max(1);
        url.push_str(&format!("&page-to={total}"));
        let response: ViewerResponse = self.get_json(&url)?;
        let mut pages = response.result;
        pages.sort_by_key(|page| page.sort);
        Ok(pages
            .into_iter()
            .map(|page| match page.scramble.as_deref() {
                Some(scramble) if !scramble.is_empty() => {
                    format!("{}#scramble={scramble}", page.image_url)
                }
                _ => page.image_url,
            })
            .collect())
    }
}

fn series_hash(href: &str) -> Option<String> {
    let path = href.split(['?', '#']).next().unwrap_or(href);
    let mut segments = path.split('/').filter(|segment| !segment.is_empty());
    while let Some(segment) = segments.next() {
        if segment == "series" {
            return segments.next().map(str::to_string);
        }
    }
    None
}

struct RankingEntry {
    title: String,
    hash: String,
    cover: String,
}

/// Parse a ranking entry out of the React-server-component stream.
///
/// The theme extracts the JSON object whose `className` is
/// `series-list mode-ranking`; every child is a tuple whose third element is
/// the series hash and which embeds an image object (`alt`/`src`/`srcSet`).
fn parse_rsc_ranking(body: &str) -> Vec<RankingEntry> {
    // RSC payload chunks are JSON strings inside `self.__next_f.push([...])`.
    let mut text = String::with_capacity(body.len());
    for chunk in body.split("self.__next_f.push(").skip(1) {
        let Some(start) = chunk.find('[') else { continue };
        let Some(end) = chunk[start..].find(')') else { continue };
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&chunk[start..start + end])
            && let Some(serde_json::Value::String(payload)) = value.get(1)
        {
            text.push_str(payload);
        }
    }
    let haystack = if text.is_empty() {
        body.to_string()
    } else {
        text
    };

    let marker = "series-list mode-ranking";
    let mut search_from = 0;
    while let Some(offset) = haystack[search_from..].find(marker) {
        let position = search_from + offset;
        search_from = position + marker.len();
        let Some(start) = enclosing_object_start(&haystack, position) else {
            continue;
        };
        let Some(end) = enclosing_object_end(&haystack, start) else {
            continue;
        };
        let Ok(object) = serde_json::from_str::<serde_json::Value>(&haystack[start..end]) else {
            continue;
        };
        let entries = ranking_entries(&object);
        if !entries.is_empty() {
            return entries;
        }
    }
    Vec::new()
}

fn enclosing_object_start(text: &str, before: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut index = before;
    while index > 0 {
        index -= 1;
        match bytes[index] {
            b'}' => depth += 1,
            b'{' if depth == 0 => return Some(index),
            b'{' => depth -= 1,
            _ => {}
        }
    }
    None
}

fn enclosing_object_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for (index, byte) in bytes.iter().enumerate().skip(start) {
        if in_string {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            _ => {}
        }
    }
    None
}

fn ranking_entries(object: &serde_json::Value) -> Vec<RankingEntry> {
    let Some(children) = object.get("children").and_then(|value| value.as_array()) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for child in children {
        let (hash, image) = match child {
            serde_json::Value::Array(tuple) => (
                tuple.get(2).and_then(|value| value.as_str()),
                find_image(child),
            ),
            serde_json::Value::Object(map) => (
                map.get("hash").and_then(|value| value.as_str()),
                find_image(child),
            ),
            _ => continue,
        };
        let (Some(hash), Some(image)) = (hash, image) else {
            continue;
        };
        let title = image
            .get("alt")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if title.is_empty() || hash.is_empty() {
            continue;
        }
        let cover = image
            .get("srcSet")
            .and_then(|value| value.as_str())
            .and_then(|src_set| {
                src_set.rsplit(", ").next().map(|candidate| {
                    candidate.split(' ').next().unwrap_or(candidate).to_string()
                })
            })
            .or_else(|| {
                image
                    .get("src")
                    .and_then(|value| value.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_default();
        entries.push(RankingEntry {
            title,
            hash: hash.to_string(),
            cover,
        });
    }
    entries
}

fn find_image(value: &serde_json::Value) -> Option<&serde_json::Map<String, serde_json::Value>> {
    match value {
        serde_json::Value::Object(map) => {
            if map.contains_key("src") && map.contains_key("alt") {
                return Some(map);
            }
            map.values().find_map(find_image)
        }
        serde_json::Value::Array(items) => items.iter().find_map(find_image),
        _ => None,
    }
}

/// ComiciViewer page images are 4×4 tile-shuffled; the permutation is the
/// `#scramble=<tiles>` fragment of the page URL. Re-encode as JPEG 90 like the
/// original interceptor.
fn descramble_image(bytes: &[u8], tiles: &[u32]) -> Result<Vec<u8>> {
    const GRID: u32 = 4;
    let source = image::load_from_memory(bytes)
        .map_err(|error| anyhow!("decoding scrambled image: {error}"))?
        .to_rgba8();
    let (width, height) = source.dimensions();
    if tiles.len() < 16 {
        return Ok(bytes.to_vec());
    }
    let tile_width = width / GRID;
    let tile_height = height / GRID;
    if tile_width == 0 || tile_height == 0 {
        return Ok(bytes.to_vec());
    }
    let mut result = source.clone();
    for (dest_index, source_index) in tiles.iter().enumerate().take(16) {
        let dest_x = (dest_index as u32 % GRID) * tile_width;
        let dest_y = (dest_index as u32 / GRID) * tile_height;
        let src_x = (*source_index % GRID) * tile_width;
        let src_y = (*source_index / GRID) * tile_height;
        for y in 0..tile_height {
            for x in 0..tile_width {
                let pixel = source.get_pixel(src_x + x, src_y + y);
                result.put_pixel(dest_x + x, dest_y + y, *pixel);
            }
        }
    }
    let mut output = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, 90);
    encoder
        .encode_image(&result)
        .map_err(|error| anyhow!("encoding descrambled image: {error}"))?;
    Ok(output)
}

fn scramble_tiles(fragment: &str) -> Option<Vec<u32>> {
    let value = fragment.strip_prefix("scramble=")?;
    let tiles: Vec<u32> = value
        .trim_matches(['[', ']'])
        .split(',')
        .filter_map(|part| part.trim().parse::<u32>().ok())
        .collect();
    (!tiles.is_empty()).then_some(tiles)
}

impl Extension for ComiciViewer {
    fn get_source_info(&self) -> SourceInfo {
        let icon: &'static str = Box::leak(self.site.icon().into_boxed_str());
        SourceInfo {
            id: self.site.id,
            name: self.site.name.clone(),
            url: self.site.url.clone(),
            version: VERSION,
            icon,
            languages: Lang::Single(self.site.lang.clone()),
            nsfw: self.site.nsfw,
        }
    }

    fn get_popular_manga(&self, _page: i64) -> Result<Vec<MangaInfo>> {
        self.ranking()
    }

    fn get_latest_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        self.listing_page(page)
    }

    fn search_manga(
        &self,
        page: i64,
        query: Option<String>,
        _filters: Option<Vec<Input>>,
    ) -> Result<Vec<MangaInfo>> {
        let query = query.as_deref().map(str::trim).unwrap_or_default();
        if query.is_empty() {
            return self.listing_page(page);
        }
        let page = page.max(1);
        let url = format!(
            "{}/search?q={}&page={page}&size={SEARCH_PAGE_SIZE}",
            self.site.api(),
            urlencoding::encode(query)
        );
        let response: SearchApiResponse = self.get_json(&url)?;
        Ok(response
            .search_result
            .series
            .series
            .into_iter()
            .map(|summary| {
                let mut manga = summary.into_manga();
                manga.source_id = self.site.id;
                manga
            })
            .collect())
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let hash = series_hash(&path).unwrap_or(path);
        let mut manga = self.series_data(&hash)?.summary.into_manga();
        manga.source_id = self.site.id;
        Ok(manga)
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let hash = series_hash(&path).unwrap_or(path);
        let series = self.series_data(&hash)?;
        let accesses = self.series_access(&hash);
        let by_id: std::collections::HashMap<&str, &EpisodeAccess> = accesses
            .iter()
            .map(|access| (access.episode_id.as_str(), access))
            .collect();
        Ok(series
            .episodes
            .into_iter()
            .rev()
            .map(|episode| {
                let access = by_id.get(episode.id.as_str()).copied();
                episode.into_chapter(self.site.id, access)
            })
            .collect())
    }

    fn get_pages(&self, path: String) -> Result<Vec<String>> {
        let episode_id = path.trim().rsplit('/').next().unwrap_or(path.trim());
        let url = format!("{}/episodes/{}", self.site.api(), urlencoding::encode(episode_id));
        let response: EpisodeDetailsApiResponse = self.get_json(&url)?;
        let episode = response.episode;
        if let Some(viewer_id) = episode
            .content
            .iter()
            .find(|content| content.kind.as_deref() == Some("viewer"))
            .and_then(|content| content.viewer_id.as_deref())
        {
            return self.viewer_pages(viewer_id, episode.content_id);
        }
        let pages: Vec<String> = episode
            .content
            .into_iter()
            .filter(|content| content.kind.as_deref() == Some("image"))
            .filter_map(|content| content.url)
            .filter(|url| !url.trim().is_empty())
            .collect();
        if pages.is_empty() {
            bail!("{NAME}: chapter is locked; log in on the website and buy it to read");
        }
        Ok(pages)
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        let (raw_url, fragment) = match url.split_once('#') {
            Some((raw, fragment)) => (raw.to_string(), Some(fragment.to_string())),
            None => (url.clone(), None),
        };
        let referer = self.site.referer();
        log::debug!("{NAME}: GET image {raw_url}");
        let bytes = self
            .client
            .fetch_image_with_headers(&raw_url, Some(&referer), &[])
            .with_context(|| format!("downloading {raw_url}"))?;
        let Some(fragment) = fragment else {
            return Ok(bytes);
        };
        let Some(tiles) = scramble_tiles(&fragment) else {
            return Ok(bytes);
        };
        match descramble_image(&bytes, &tiles) {
            Ok(descrambled) => Ok(extension_utils::bytes::Bytes::from(descrambled)),
            Err(error) => {
                log::warn!("{NAME}: could not descramble {raw_url}: {error:#}");
                Ok(bytes)
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn extracts_series_hashes() {
        assert_eq!(
            series_hash("https://site/series/abc123").as_deref(),
            Some("abc123")
        );
        assert_eq!(
            series_hash("/magazine/series/abc123/new").as_deref(),
            Some("abc123")
        );
        assert_eq!(series_hash("/ranking/manga"), None);
    }

    #[test]
    fn parses_rsc_ranking_children() {
        let payload = r#"self.__next_f.push([1,"3:{\"className\":\"series-list mode-ranking\",\"children\":[[\"$x\",{\"src\":\"a.jpg\",\"alt\":\"First\",\"srcSet\":\"a.jpg 1x, b.jpg 2x\"},\"hash1\"],[\"$y\",{\"src\":\"c.jpg\",\"alt\":\"Second\"},\"hash2\"]]}"])"#;
        let entries = parse_rsc_ranking(payload);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].title, "First");
        assert_eq!(entries[0].hash, "hash1");
        assert_eq!(entries[0].cover, "b.jpg");
        assert_eq!(entries[1].hash, "hash2");
    }

    #[test]
    fn parses_scramble_tiles() {
        assert_eq!(
            scramble_tiles("scramble=[1,2,3]"),
            Some(vec![1, 2, 3])
        );
        assert_eq!(scramble_tiles("thumbnail"), None);
    }
}
