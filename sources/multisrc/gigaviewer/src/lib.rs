//! **GigaViewer multisrc** — one Rust plugin for the 17 reachable Keiyoushi
//! sources built on `lib-multisrc/gigaviewer` (~19 sources; the two with
//! bespoke listing code are not configured here).
//!
//! A Tanoshi plugin registers one source, so this binary is published once per
//! site in the extension catalog: every catalog entry points at the same `.so`
//! and the installed file name (`lib<key>.so`) selects the embedded
//! [`sites.json`](../sites.json) entry. The server starts the worker with
//! `--plugin <path>`; because `std::env::args()` is empty in a `dlopen`ed
//! library the plugin reads `/proc/self/cmdline` and falls back to `dladdr`.
//!
//! Live behaviour (verified with curl against comic-days / shonenjumpplus):
//! - series lists: `POST /graphql` with `node(id: base64("SerialGroup:<id>"))`
//!   lookups for the per-site `series_list_ids`; popular sorts by `likeCount`,
//!   latest by `latestEpisode.publishedAt`;
//! - search: `searchSeries(keyword:)` GraphQL query;
//! - details: `series(databaseId: $id)`, including episode/volume counts;
//! - chapters: `GET /api/viewer/pagination_readable_products?type=episode|volume&aggregate_id=…`;
//! - pages: `GET /episode/<id>` (or `/volume/<id>`) → `script#episode-json`
//!   `data-value` JSON → `readableProduct.pageStructure.pages` (`type == "main"`);
//! - pages with `choJuGiga == "baku"` are scrambled: the page URLs carry a
//!   `#scramble` marker and [`crate::parse::descramble_image`] unshuffles the
//!   GIFG 4×4 block permutation before returning the bytes.

use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use scraper::Html;
use serde::de::DeserializeOwned;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod parse;
use parse::*;

mod cache;

extension_utils::export_extension!(register, GigaViewer, NAME);

const NAME: &str = "GigaViewer";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";
/// Upper bound for one chapter listing (a year of daily releases is < 1000).
const MAX_PRODUCTS: i64 = 4096;

/// One site/source configuration from the embedded `sites.json`.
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
    /// GigaViewer serial-group (or `Genre:<id>`) ids shown as popular/latest.
    #[serde(default)]
    pub series_list_ids: Vec<String>,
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

    fn graphql_url(&self) -> String {
        format!("{}/graphql", self.base())
    }

    fn products_url(&self, kind: &str, series_id: &str, offset: i64) -> String {
        format!(
            "{}/api/viewer/pagination_readable_products?type={kind}&aggregate_id={}&sort_order=desc&offset={offset}",
            self.base(),
            urlencoding::encode(series_id)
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

/// Derive the site key from a plugin path (`lib<key>.so` / `<key>.so`).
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

/// Current process arguments; `std::env::args()` is empty in a `dlopen`ed
/// library on Android, so the kernel command line is read directly.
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

pub struct GigaViewer {
    site: Site,
    client: RateLimitedAgent,
    cache: cache::PerfCache,
}

impl Default for GigaViewer {
    fn default() -> Self {
        let site = selected_site();
        log::info!("{NAME}: selected site {} ({})", site.key, site.url);
        Self {
            site,
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), None),
            cache: cache::PerfCache::new(),
        }
    }
}

fn graphql_body(query: &str, variables: serde_json::Value) -> String {
    serde_json::json!({ "query": query, "variables": variables }).to_string()
}

impl GigaViewer {
    fn get_page(&self, url: &str) -> Result<Html> {
        log::debug!("{NAME}: GET {url}");
        let body = self
            .client
            .fetch_text_with_headers(url, &[("Referer", &self.site.referer())])
            .with_context(|| format!("requesting {url}"))?;
        Ok(Html::parse_document(&body))
    }

    fn post_graphql<T: DeserializeOwned>(
        &self,
        query: &str,
        variables: serde_json::Value,
    ) -> Result<T> {
        let url = self.site.graphql_url();
        log::debug!("{NAME}: POST {url}");
        let envelope: GraphQlEnvelope<T> = self
            .client
            .fetch_json_post(&url, &graphql_body(query, variables))
            .with_context(|| format!("requesting {url}"))?;
        envelope.into_data().with_context(|| format!("{NAME}: {url}"))
    }

    /// Fetch every configured serial group and flatten their series.
    fn fetch_series_list(&self, ids: &[String]) -> Result<Vec<SeriesItem>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let variables = node_variables(ids);
        let query = series_list_query(variables.len());
        let mut value = serde_json::Map::new();
        for (name, encoded) in variables {
            value.insert(name, serde_json::Value::String(encoded));
        }
        let data: SeriesListData =
            self.post_graphql(&query, serde_json::Value::Object(value))?;
        let mut seen = std::collections::HashSet::new();
        let mut series: Vec<SeriesItem> = Vec::new();
        for node in data.nodes.into_values().flatten() {
            for edge in node.series.edges {
                if seen.insert(edge.node.database_id.clone()) {
                    series.push(edge.node);
                }
            }
        }
        Ok(series)
    }

    fn default_series_list(&self) -> Result<Vec<SeriesItem>> {
        self.fetch_series_list(&self.site.series_list_ids)
    }

    fn fetch_series_details(&self, series_id: &str) -> Result<SeriesDetails> {
        let data: SeriesData = self.post_graphql(
            SERIES_QUERY,
            serde_json::json!({ "id": series_id }),
        )?;
        Ok(data.series)
    }

    /// `path` is normally a series database id; older entries may be an episode
    /// or volume URL, in which case the series id is read from `js-valve`.
    fn resolve_series_id(&self, path: &str) -> Result<String> {
        let path = path.trim().trim_start_matches('/');
        if !path.is_empty() && path.chars().all(|c| c.is_ascii_digit()) {
            return Ok(path.to_string());
        }
        let url = if path.starts_with("http") {
            path.to_string()
        } else {
            format!("{}/{}", self.site.base(), path)
        };
        let document = self.get_page(&url)?;
        let selector = scraper::Selector::parse("script.js-valve").expect("static selector");
        document
            .select(&selector)
            .next()
            .and_then(|script| script.value().attr("data-giga_series"))
            .map(str::to_string)
            .ok_or_else(|| anyhow!("{NAME}: could not read the series id from {url}"))
    }

    fn fetch_readable_products(
        &self,
        series_id: &str,
        kind: &str,
        count: i64,
    ) -> Result<Vec<ReadableProduct>> {
        let limit = count.clamp(0, MAX_PRODUCTS);
        let mut products: Vec<ReadableProduct> = Vec::new();
        while (products.len() as i64) < limit {
            let url = self.site.products_url(kind, series_id, products.len() as i64);
            log::debug!("{NAME}: GET {url}");
            let page: Vec<ReadableProduct> = self
                .client
                .fetch_json(&url)
                .with_context(|| format!("requesting {url}"))?;
            if page.is_empty() {
                break;
            }
            products.extend(page);
        }
        products.truncate(limit.max(0) as usize);
        Ok(products)
    }

    fn chapter_page(&self, path: &str) -> Result<String> {
        let (kind, product_id) = path
            .split_once('/')
            .filter(|(kind, id)| {
                matches!(*kind, "episode" | "volume") && !id.trim().is_empty()
            })
            .ok_or_else(|| anyhow!("{NAME}: unexpected chapter path {path:?}"))?;
        Ok(format!("{}/{kind}/{}", self.site.base(), product_id.trim()))
    }
}

impl Extension for GigaViewer {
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
        let __key = format!("popular:{}", _page.max(1));
        if let Some(__cached) = self.cache.get_listing::<Vec<MangaInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<MangaInfo>> = (move || -> Result<Vec<MangaInfo>> {
            let mut series = self.default_series_list()?;
            series.sort_by_key(|item| std::cmp::Reverse(item.like_count.unwrap_or(0)));
            Ok(series
                .into_iter()
                .filter_map(|item| item.into_manga(self.site.id))
                .collect())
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
            let mut series = self.default_series_list()?;
            series.sort_by_key(|item| std::cmp::Reverse(item.latest_published_at()));
            Ok(series
                .into_iter()
                .filter_map(|item| item.into_manga(self.site.id))
                .collect())
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn search_manga(
        &self,
        _page: i64,
        query: Option<String>,
        _filters: Option<Vec<Input>>,
    ) -> Result<Vec<MangaInfo>> {
        let __key = format!("search:{}:{}", query.clone().unwrap_or_default().trim().to_lowercase(), _page.max(1));
        if let Some(__cached) = self.cache.get_listing::<Vec<MangaInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<MangaInfo>> = (move || -> Result<Vec<MangaInfo>> {
            let query = query.as_deref().map(str::trim).unwrap_or_default();
            if query.is_empty() {
                let mut series = self.default_series_list()?;
                series.sort_by_key(|item| std::cmp::Reverse(item.like_count.unwrap_or(0)));
                return Ok(series
                    .into_iter()
                    .filter_map(|item| item.into_manga(self.site.id))
                    .collect());
            }
            let data: SearchData = self.post_graphql(
                parse::SEARCH_QUERY,
                serde_json::json!({ "keyword": query }),
            )?;
            let mut results: Vec<MangaInfo> = data
                .search_series
                .edges
                .into_iter()
                .map(|edge| edge.node)
                .filter_map(|item| item.into_manga(self.site.id))
                .collect();
            if results.is_empty() {
                // The search index can lag; fall back to the configured lists so a
                // keyword that is visible in them still resolves.
                let needle = query.to_lowercase();
                results = self
                    .default_series_list()?
                    .into_iter()
                    .filter(|item| item.title.to_lowercase().contains(&needle))
                    .filter_map(|item| item.into_manga(self.site.id))
                    .collect();
            }
            Ok(results)
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let series_id = self.resolve_series_id(&path)?;
        Ok(self.fetch_series_details(&series_id)?.into_manga(self.site.id))
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let __key = format!("chapters:{}", path.trim());
        if let Some(__cached) = self.cache.get_chapter::<Vec<ChapterInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<ChapterInfo>> = (move || -> Result<Vec<ChapterInfo>> {
            let series_id = self.resolve_series_id(&path)?;
            let details = self.fetch_series_details(&series_id)?;
            let mut products = self.fetch_readable_products(
                &series_id,
                "episode",
                details.episodes.total_count,
            )?;
            products.extend(self.fetch_readable_products(
                &series_id,
                "volume",
                details.volumes.total_count,
            )?);
            Ok(products
                .into_iter()
                .map(|product| {
                    let kind = product.kind().to_string();
                    product.into_chapter(self.site.id, &kind)
                })
                .collect())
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
            let url = self.chapter_page(&path)?;
            let document = self.get_page(&url)?;
            let selector =
                scraper::Selector::parse("script#episode-json").expect("static selector");
            let raw = document
                .select(&selector)
                .next()
                .and_then(|script| script.value().attr("data-value"))
                .ok_or_else(|| anyhow!("{NAME}: no episode-json on {url}"))?;
            let viewer: ViewerDto =
                serde_json::from_str(raw).with_context(|| format!("parsing {url}"))?;
            match viewer.readable_product.page_structure {
                Some(structure) => structure.image_urls(),
                None => bail!("{NAME}: chapter is unavailable or must be purchased"),
            }
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_chapter(&__key, __ref);
        }
        __value
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        // Bounded retries with a small backoff: image CDNs of these sites are
        // flaky (connection resets / 404s for live files), so retry the plain
        // request and then once without a Referer before giving up.
        let referer = self.site.referer();
        let mut last_error: Option<anyhow::Error> = None;
        for attempt in 1..=3u32 {
            let result = if attempt == 1 {
                self.client.fetch_image_with_headers(&url, Some(&referer), &[])
            } else {
                self.client.fetch_image_with_headers(&url, None, &[])
            };
            match result {
                Ok(bytes) => return Ok(bytes),
                Err(error) => {
                    log::debug!("{NAME}: image attempt {attempt} failed for {url}: {error:#}");
                    last_error = Some(error);
                    if attempt < 3 {
                        std::thread::sleep(std::time::Duration::from_millis(500));
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("{NAME}: no image bytes returned")))
            .with_context(|| format!("downloading {url}"))
    }
}
