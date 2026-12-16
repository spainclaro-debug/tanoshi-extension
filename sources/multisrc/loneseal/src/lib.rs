//! **LoneSeal multisrc** — one Rust plugin for the Keiyoushi sources built on
//! `lib-multisrc/loneseal` (4 configured sites).
//!
//! Site selection follows the other multisrc ports: the installed file name
//! (`lib<key>.so`) selects the entry from the embedded [`sites.json`](../sites.json),
//! discovered from `TANOSHI_MULTISRC_SITE`, `/proc/self/cmdline` (`--plugin <path>`),
//! or `dladdr` (`std::env::args()` is empty inside a `dlopen`ed library).
//!
//! All data comes from the site's JSON API (`api.<site>/api`, explicit
//! `api_url` per site in `sites.json`):
//!
//! | operation | endpoint |
//! |---|---|
//! | popular | `GET /search?type=COMIC&limit=20&page=N&sort=views&order=desc` |
//! | latest | `GET /comic/home-sections?sections=latest_comic_updates&updateLimit=240` |
//! | search | `GET /search?type=COMIC&limit=20&page=N&q=…` |
//! | details + chapters | `GET /series/comic/{slug}` (`units[]`) |
//! | pages | `GET /series/comic/{slug}/chapter/{chapterSlug}` |
//!
//! Scrambled pages carry `<cols>x<rows>:<order>` in `scramble_data`; the URL
//! fragment keeps it and [`descramble_image`] reassembles the tiles.

use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use image::ImageEncoder;
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod dto;
use dto::*;

mod cache;

extension_utils::export_extension!(register, LoneSeal, NAME);

const NAME: &str = "LoneSeal";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";
const PER_PAGE: i64 = 20;
/// Cap for the home-sections latest list (the API accepts up to 720).
const LATEST_LIMIT: i64 = 240;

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
    /// Root of the site's JSON API, no trailing slash.
    pub api_url: String,
    /// Append the site's chapter subtitle when it is not a bare "Chapter N".
    #[serde(default)]
    pub include_chapter_title: bool,
    /// Drop the ad pages Ainz Scans injects into some chapter page lists.
    #[serde(default)]
    pub filter_ads: bool,
}

fn default_lang() -> String {
    "id".to_string()
}

impl Site {
    fn base(&self) -> String {
        self.url.trim_end_matches('/').to_string()
    }

    fn api(&self) -> String {
        self.api_url.trim_end_matches('/').to_string()
    }

    fn referer(&self) -> String {
        format!("{}/", self.base())
    }

    fn icon(&self) -> String {
        self.icon
            .clone()
            .unwrap_or_else(|| format!("{}/favicon.ico", self.base()))
    }

    fn series_url(&self, series_slug: &str) -> String {
        format!("{}/series/comic/{}", self.api(), urlencoding::encode(series_slug))
    }

    fn chapter_url(&self, series_slug: &str, chapter_slug: &str) -> String {
        format!(
            "{}/series/comic/{}/chapter/{}",
            self.api(),
            urlencoding::encode(series_slug),
            urlencoding::encode(chapter_slug)
        )
    }

    fn search_url(&self, page: i64) -> String {
        format!(
            "{}/search?type=COMIC&limit={PER_PAGE}&page={}",
            self.api(),
            page.max(1)
        )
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

pub struct LoneSeal {
    site: Site,
    client: RateLimitedAgent,
    cache: cache::PerfCache,
}

impl Default for LoneSeal {
    fn default() -> Self {
        let site = selected_site();
        log::info!("{NAME}: selected site {} ({})", site.key, site.url);
        Self {
            site,
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), Some(1.0)),
            cache: cache::PerfCache::new(),
        }
    }
}

fn parse_millis(value: Option<&str>) -> i64 {
    value
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|date| date.timestamp_millis())
        .unwrap_or(0)
}

fn format_number(number: f64) -> String {
    if number.fract() == 0.0 {
        format!("{}", number as i64)
    } else {
        number.to_string()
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
            _ => "Unknown",
        }
        .to_string(),
    )
}

fn push_unique(values: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if !value.is_empty() && !values.iter().any(|existing| existing == value) {
        values.push(value.to_string());
    }
}

/// Strip the inline HTML the API puts in `synopsis`.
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

fn alt_titles(value: Option<&serde_json::Value>) -> Vec<String> {
    let mut titles: Vec<String> = Vec::new();
    match value {
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                if let Some(title) = item.as_str() {
                    push_unique(&mut titles, title);
                }
            }
        }
        Some(serde_json::Value::String(raw)) => {
            if let Ok(items) = serde_json::from_str::<Vec<String>>(raw) {
                for title in items {
                    push_unique(&mut titles, &title);
                }
            }
        }
        _ => {}
    }
    titles
}

impl SeriesDetails {
    fn into_manga(self, source_id: i64) -> MangaInfo {
        let mut author: Vec<String> = Vec::new();
        for name in [self.author_name.as_deref(), self.artist_name.as_deref()]
            .into_iter()
            .flatten()
        {
            push_unique(&mut author, name);
        }

        let mut genre: Vec<String> = Vec::new();
        if let Some(primary) = self.primary_genre.as_deref() {
            push_unique(&mut genre, primary);
        }
        for tag in &self.genres {
            push_unique(&mut genre, &tag.name);
        }

        let mut parts: Vec<String> = Vec::new();
        let mut metadata: Vec<String> = Vec::new();
        if let Some(rating) = self.rating_average.filter(|rating| *rating > 0.0) {
            let votes = self.rating_count.unwrap_or(0);
            if votes > 0 {
                metadata.push(format!("Rating: {rating:.2} ({votes} votes)"));
            } else {
                metadata.push(format!("Rating: {rating:.2}"));
            }
        }
        if let Some(subtype) = self
            .comic_subtype
            .as_deref()
            .map(str::to_lowercase)
            .filter(|subtype| !subtype.is_empty())
        {
            let mut chars = subtype.chars();
            if let Some(first) = chars.next() {
                metadata.push(format!("{}{}", first.to_uppercase(), chars.as_str()));
            }
        }
        if let Some(age) = self.age_rating.as_deref() {
            push_unique(&mut metadata, age);
        }
        if let Some(year) = self.release_year {
            metadata.push(year.to_string());
        }
        if let Some(publisher) = self.publisher_name.as_deref() {
            push_unique(&mut metadata, &format!("Publisher: {publisher}"));
        }
        if !metadata.is_empty() {
            parts.push(metadata.join(" • "));
        }
        if let Some(synopsis) = self.synopsis.as_deref() {
            let text = html_to_text(synopsis);
            if !text.trim().is_empty() {
                parts.push(text.trim().to_string());
            }
        }
        let alternatives = alt_titles(self.alternative_titles.as_ref());
        if !alternatives.is_empty() {
            let mut section = String::from("Alternative Titles:");
            for title in &alternatives {
                section.push_str("\n- ");
                section.push_str(title);
            }
            parts.push(section);
        }

        MangaInfo {
            source_id,
            title: self.title.trim().to_string(),
            author,
            genre,
            status: status_name(self.comic_status.as_deref()),
            description: (!parts.is_empty()).then(|| parts.join("\n\n")),
            path: self.slug,
            cover_url: self.poster_image_url.unwrap_or_default(),
        }
    }

}

/// `true` when the chapter title is not already a bare "Chapter N"/"Ch. N".
fn is_bare_chapter_label(title: &str) -> bool {
    let lowered = title.trim().to_lowercase();
    let rest = lowered
        .strip_prefix("chapter")
        .or_else(|| lowered.strip_prefix("ch."))
        .or_else(|| lowered.strip_prefix("ch "));
    match rest {
        Some(rest) => {
            let rest = rest.trim();
            !rest.is_empty()
                && rest
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == '.' || c.is_whitespace())
        }
        None => false,
    }
}

/// Ainz Scans injects ad pages named like `997-1.jpg` / `00.1.jpg`.
fn looks_like_ad(filename: &str) -> bool {
    let stem = filename.split(['?', '#']).next().unwrap_or(filename);
    if stem == "00.0.jpg" || stem == "00.1.jpg" {
        return true;
    }
    let Some(stem) = stem.rsplit_once('.').map(|(stem, _)| stem) else {
        return false;
    };
    let mut chars = stem.chars();
    let (Some('9'), Some('9')) = (chars.next(), chars.next()) else {
        return false;
    };
    let rest: String = chars.collect();
    match rest.chars().next() {
        Some(third) if ('5'..='9').contains(&third) => {
            let after = &rest[third.len_utf8()..];
            after.is_empty() || (after.starts_with('-') && after[1..].chars().all(|c| c.is_ascii_digit()))
        }
        _ => false,
    }
}

#[derive(Debug, PartialEq)]
struct ScrambleKey {
    cols: u32,
    rows: u32,
    order: Vec<u32>,
}

impl ScrambleKey {
    /// `<cols>x<rows>:<order>` as found in `scramble_data`.
    fn parse(data: &str) -> Option<Self> {
        let (grid, order) = data.split_once(':')?;
        let (cols, rows) = grid.split_once('x')?;
        let cols: u32 = cols.trim().parse().ok()?;
        let rows: u32 = rows.trim().parse().ok()?;
        let order: Vec<u32> = order
            .split(',')
            .filter_map(|part| part.trim().parse::<u32>().ok())
            .collect();
        if cols == 0 || rows == 0 || order.len() != (cols * rows) as usize {
            return None;
        }
        Some(Self { cols, rows, order })
    }
}

impl LoneSeal {
    fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T> {
        log::debug!("{NAME}: GET {url}");
        self.client
            .fetch_json::<T>(url)
            .with_context(|| format!("requesting {url}"))
    }

    fn search(&self, page: i64, query: Option<&str>) -> Result<Vec<MangaInfo>> {
        let mut url = self.site.search_url(page);
        match query.map(str::trim).filter(|query| !query.is_empty()) {
            Some(query) => {
                url.push_str("&q=");
                url.push_str(&urlencoding::encode(query));
            }
            None => url.push_str("&sort=views&order=desc"),
        }
        let response: SearchResponse = self.get_json(&url)?;
        Ok(response
            .data
            .into_iter()
            .map(|manga| MangaInfo {
                source_id: self.site.id,
                title: manga.title.trim().to_string(),
                author: Vec::new(),
                genre: Vec::new(),
                status: None,
                description: None,
                path: manga.slug,
                cover_url: manga.poster_image_url.unwrap_or_default(),
            })
            .collect())
    }

    fn series(&self, series_slug: &str) -> Result<SeriesDetails> {
        self.get_json(&self.site.series_url(series_slug))
    }
}

impl Extension for LoneSeal {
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

    fn get_popular_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        let __key = format!("popular:{}", page.max(1));
        if let Some(__cached) = self.cache.get_listing::<Vec<MangaInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<MangaInfo>> = (move || -> Result<Vec<MangaInfo>> {
            self.search(page, None)
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn get_latest_manga(&self, _page: i64) -> Result<Vec<MangaInfo>> {
        let __key = format!("latest:{}", _page.max(1));
        if let Some(__cached) = self.cache.get_listing::<Vec<MangaInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<MangaInfo>> = (move || -> Result<Vec<MangaInfo>> {
            let url = format!(
                "{}/comic/home-sections?sections=latest_comic_updates&updateLimit={LATEST_LIMIT}",
                self.site.api()
            );
            let response: HomeSections = self.get_json(&url)?;
            Ok(response
                .latest_comic_updates
                .into_iter()
                .map(|update| MangaInfo {
                    source_id: self.site.id,
                    title: update.series_title.trim().to_string(),
                    author: Vec::new(),
                    genre: Vec::new(),
                    status: None,
                    description: None,
                    path: update.series_slug,
                    cover_url: update.poster_image_url.unwrap_or_default(),
                })
                .collect())
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn search_manga(
        &self,
        page: i64,
        query: Option<String>,
        _filters: Option<Vec<Input>>,
    ) -> Result<Vec<MangaInfo>> {
        let __key = format!("search:{}:{}", query.clone().unwrap_or_default().trim().to_lowercase(), page.max(1));
        if let Some(__cached) = self.cache.get_listing::<Vec<MangaInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<MangaInfo>> = (move || -> Result<Vec<MangaInfo>> {
            self.search(page, query.as_deref())
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let slug = path.trim().trim_matches('/');
        let slug = slug.rsplit('/').next().unwrap_or(slug);
        Ok(self.series(slug)?.into_manga(self.site.id))
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let __key = format!("chapters:{}", path.trim());
        if let Some(__cached) = self.cache.get_chapter::<Vec<ChapterInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<ChapterInfo>> = (move || -> Result<Vec<ChapterInfo>> {
            let slug = path.trim().trim_matches('/');
            let slug = slug.rsplit('/').next().unwrap_or(slug);
            let series = self.series(slug)?;
            let include_titles = self.site.include_chapter_title;
            let series_slug = series.slug.clone();
            let units = series.units;
            let any_unlocked = units.iter().any(|unit| !unit.is_locked);
            let chapters: Vec<ChapterInfo> = units
                .into_iter()
                .filter(|unit| !any_unlocked || !unit.is_locked)
                .map(|unit| {
                    let number = unit.number;
                    let mut title = format!("Chapter {}", format_number(number));
                    if include_titles
                        && let Some(subtitle) =
                            unit.title.as_deref().map(str::trim).filter(|subtitle| !subtitle.is_empty())
                        && !is_bare_chapter_label(subtitle)
                    {
                        title.push_str(" - ");
                        title.push_str(subtitle);
                    }
                    ChapterInfo {
                        source_id: self.site.id,
                        title,
                        path: format!("{series_slug}|{}", unit.slug),
                        number,
                        scanlator: None,
                        uploaded: parse_millis(unit.created_at.as_deref()),
                    }
                })
                .collect();
            if chapters.is_empty() {
                bail!("{NAME}: no chapters for {slug}");
            }
            Ok(chapters)
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_chapter(&__key, __ref);
        }
        __value
    }

    fn get_pages(&self, path: String) -> Result<Vec<String>> {
        let __key = format!("pages:{}", path.trim());
        if let Some(__cached) = self.cache.get_chapter::<Vec<String>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<String>> = (move || -> Result<Vec<String>> {
            let (series_slug, chapter_slug) = match path.split_once('|') {
                Some((series, chapter)) if !series.trim().is_empty() && !chapter.trim().is_empty() => {
                    (series.trim(), chapter.trim())
                }
                _ => bail!("{NAME}: unexpected chapter path {path:?} (refresh the chapter list)"),
            };
            let url = self.site.chapter_url(series_slug, chapter_slug);
            let response: ChapterPagesResponse = self.get_json(&url)?;
            let chapter = response.chapter;
            if chapter.pages.is_empty() {
                if chapter.login_required == Some(true) || chapter.password_required == Some(true) {
                    bail!("{NAME}: chapter requires login/password on the site");
                }
                if chapter.is_locked == Some(true) {
                    bail!("{NAME}: chapter is locked (premium)");
                }
                if chapter.rate_limited == Some(true) {
                    bail!("{NAME}: site is rate limiting, retry later");
                }
                bail!("{NAME}: chapter returned no pages");
            }
            if chapter.scrambled() && chapter.pages.iter().all(|page| page.scramble_data.is_none()) {
                bail!("{NAME}: pages are scrambled without a key from the site");
            }
            Ok(chapter
                .pages
                .into_iter()
                .filter_map(|page| {
                    if self.site.filter_ads {
                        let filename = page
                            .image_url
                            .split(['?', '#'])
                            .next()
                            .unwrap_or(&page.image_url)
                            .rsplit('/')
                            .next()
                            .unwrap_or_default();
                        if looks_like_ad(filename) {
                            return None;
                        }
                    }
                    Some(match page.scramble_data {
                        Some(key) if !key.trim().is_empty() => format!("{}#{}", page.image_url, key.trim()),
                        _ => page.image_url,
                    })
                })
                .collect())
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_chapter(&__key, __ref);
        }
        __value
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
        let Some(key) = ScrambleKey::parse(&fragment) else {
            return Ok(bytes);
        };
        match descramble_image(&bytes, &key) {
            Ok(descrambled) => Ok(extension_utils::bytes::Bytes::from(descrambled)),
            Err(error) => {
                log::warn!("{NAME}: could not descramble {raw_url}: {error:#}");
                Ok(bytes)
            }
        }
    }
}

fn descramble_tiles(
    source: &image::RgbaImage,
    key: &ScrambleKey,
) -> Result<image::RgbaImage> {
    let (width, height) = source.dimensions();
    let tile_width = width / key.cols.max(1);
    let tile_height = height / key.rows.max(1);
    if tile_width == 0 || tile_height == 0 {
        bail!(
            "image {width}x{height} is too small for a {}x{} tile grid",
            key.cols,
            key.rows
        );
    }
    let cells = key.cols.saturating_mul(key.rows);
    let mut output = image::RgbaImage::new(tile_width * key.cols, tile_height * key.rows);
    for (from, &to) in key.order.iter().enumerate() {
        let from = from as u32;
        if from >= cells || to >= cells {
            continue;
        }
        let src_col = from % key.cols;
        let src_row = from / key.cols;
        let dst_col = to % key.cols;
        let dst_row = to / key.cols;
        for y in 0..tile_height {
            for x in 0..tile_width {
                let pixel =
                    source.get_pixel(src_col * tile_width + x, src_row * tile_height + y);
                output.put_pixel(dst_col * tile_width + x, dst_row * tile_height + y, *pixel);
            }
        }
    }
    Ok(output)
}

fn descramble_image(bytes: &[u8], key: &ScrambleKey) -> Result<Vec<u8>> {
    let source = image::load_from_memory(bytes)
        .map_err(|error| anyhow!("decoding scrambled page: {error}"))?
        .to_rgba8();
    let output = descramble_tiles(&source, key)?;
    let cells = key.cols.saturating_mul(key.rows);
    let complete = key.order.len() as u32 >= cells;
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
    use image::Rgba;

    #[test]
    fn parses_scramble_keys() {
        let key = ScrambleKey::parse("4x6:0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23")
            .unwrap();
        assert_eq!(key.cols, 4);
        assert_eq!(key.rows, 6);
        assert_eq!(key.order.len(), 24);
        assert!(ScrambleKey::parse("4x6:1,2,3").is_none());
        assert!(ScrambleKey::parse("thumbnail").is_none());
    }

    #[test]
    fn detects_bare_chapter_labels() {
        assert!(is_bare_chapter_label("Chapter 62"));
        assert!(is_bare_chapter_label("ch. 12.5"));
        assert!(!is_bare_chapter_label("Chapter 62 - Tamat"));
        assert!(!is_bare_chapter_label("Prologue"));
    }

    #[test]
    fn detects_ads() {
        assert!(looks_like_ad("997-1.jpg"));
        assert!(looks_like_ad("995.jpg"));
        assert!(looks_like_ad("00.1.jpg"));
        assert!(!looks_like_ad("001-374-552047.jpeg"));
        assert!(!looks_like_ad("994.jpg"));
    }

    #[test]
    fn descrambles_tiles() {
        let colors = [
            Rgba([255, 0, 0, 255]),
            Rgba([0, 255, 0, 255]),
            Rgba([0, 0, 255, 255]),
            Rgba([255, 255, 255, 255]),
        ];
        let mut source = image::RgbaImage::new(4, 4);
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
        // order[from] = to: source 0 -> dest 2, source 1 -> dest 3, source 2 -> dest 0, source 3 -> dest 1
        let key = ScrambleKey {
            cols: 2,
            rows: 2,
            order: vec![2, 3, 0, 1],
        };
        let output = descramble_tiles(&source, &key).unwrap();
        assert_eq!(output.get_pixel(0, 0), &colors[2]);
        assert_eq!(output.get_pixel(2, 0), &colors[3]);
        assert_eq!(output.get_pixel(0, 2), &colors[0]);
        assert_eq!(output.get_pixel(2, 2), &colors[1]);
    }
}
