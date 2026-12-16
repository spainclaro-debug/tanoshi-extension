//! **UzayManga multisrc** — one Rust plugin covering every Keiyoushi
//! `lib-multisrc/uzaymanga` source (Turkish mirror family sharing a SvelteKit
//! backend).
//!
//! The sites expose SvelteKit's devalue-serialized `__data.json` endpoints:
//! objects reference strings/objects/arrays by integer indices into one flat
//! `data` array. The helpers below navigate that format.
//!
//! | operation | request |
//! |---|---|
//! | popular | `GET /manga/__data.json?page=N&sort=popular` |
//! | latest | `GET /__data.json?page=N` (`lastEpisodes.data`) |
//! | search | `GET /manga/__data.json?page=N&search=q` |
//! | details + chapters | `GET /manga/{slug}/__data.json` (`series`) |
//! | pages | `GET /manga/{series}/{chapter}/__data.json` (`episode.images`) |
//! | images | series images come from the site's per-site CDN host |
//!
//! A plugin registers one source, so the installed file name (`lib<key>.so`)
//! selects the site entry from the embedded `sites.json`.

use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use serde::Deserialize;
use serde_json::{Map, Value};
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod cache;

extension_utils::export_extension!(register, UzayManga, NAME);

const NAME: &str = "UzayManga";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";
const PAGE_SIZE: i64 = 20;

#[derive(Clone, Debug, Deserialize)]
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
    /// Image CDN host for this mirror (empty means the site host itself).
    #[serde(default)]
    pub cdn: String,
}

fn default_lang() -> String {
    "tr".to_string()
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
    fn image_base(&self) -> String {
        if self.cdn.trim().is_empty() {
            self.base()
        } else {
            self.cdn.trim_end_matches('/').to_string()
        }
    }
    fn image_url(&self, path: &str) -> String {
        if path.is_empty() {
            return String::new();
        }
        if path.starts_with("http://") || path.starts_with("https://") {
            return path.to_string();
        }
        format!("{}/{}", self.image_base(), path.trim_start_matches('/'))
    }
}

static SITES: OnceLock<Vec<Site>> = OnceLock::new();

fn sites() -> &'static [Site] {
    SITES.get_or_init(|| {
        serde_json::from_str(include_str!("../sites.json")).expect("embedded sites.json is valid")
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
    if let Ok(bytes) = std::fs::read("/proc/self/cmdline") {
        let args: Vec<String> = bytes
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect();
        if !args.is_empty() {
            return args;
        }
    }
    Vec::new()
}

fn own_library_path() -> Option<String> {
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        let address = selected_key as *const () as *mut libc::c_void;
        if libc::dladdr(address, &mut info) != 0 && !info.dli_fname.is_null() {
            return Some(
                std::ffi::CStr::from_ptr(info.dli_fname)
                    .to_string_lossy()
                    .into_owned(),
            );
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
    if let Some(path) = args
        .iter()
        .position(|arg| arg == "--plugin")
        .and_then(|index| args.get(index + 1))
        && let Some(key) = key_from_path(path)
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
    let Some(key) = selected_key() else {
        return sites().first().cloned().expect("sites.json is not empty");
    };
    match sites().iter().find(|site| site.key == key) {
        Some(site) => site.clone(),
        None => {
            let site = sites().first().cloned().expect("sites.json is not empty");
            log::warn!("{NAME}: unknown site key {key}, using {}", site.key);
            site
        }
    }
}

#[derive(Debug, Deserialize)]
struct SvelteResponse {
    #[serde(default)]
    nodes: Vec<SvelteNode>,
}

#[derive(Debug, Deserialize)]
struct SvelteNode {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    data: Option<Vec<Value>>,
}

/// Flat devalue data array plus index-resolution helpers.
struct Devalue(Vec<Value>);

impl Devalue {
    fn value(&self, index: i64) -> Option<&Value> {
        usize::try_from(index)
            .ok()
            .and_then(|index| self.0.get(index))
    }
    fn object(&self, index: i64) -> Option<&Map<String, Value>> {
        self.value(index).and_then(Value::as_object)
    }
    fn array(&self, index: i64) -> Option<&Vec<Value>> {
        self.value(index).and_then(Value::as_array)
    }
    fn string_at(&self, index: i64) -> Option<String> {
        self.value(index)
            .and_then(Value::as_str)
            .map(str::to_string)
    }
    fn resolve(&self, object: &Map<String, Value>, key: &str) -> Option<&Value> {
        let index = object.get(key)?.as_i64()?;
        self.value(index)
    }
    fn resolve_object<'a>(
        &'a self,
        object: &Map<String, Value>,
        key: &str,
    ) -> Option<&'a Map<String, Value>> {
        self.resolve(object, key).and_then(Value::as_object)
    }
    fn resolve_array<'a>(
        &'a self,
        object: &Map<String, Value>,
        key: &str,
    ) -> Option<&'a Vec<Value>> {
        self.resolve(object, key).and_then(Value::as_array)
    }
    fn resolve_string(&self, object: &Map<String, Value>, key: &str) -> Option<String> {
        self.resolve(object, key)
            .and_then(Value::as_str)
            .map(str::to_string)
    }
    fn resolve_int(&self, object: &Map<String, Value>, key: &str) -> Option<i64> {
        self.resolve(object, key).and_then(|value| match value {
            Value::Number(number) => number.as_i64(),
            Value::String(text) => text.parse().ok(),
            _ => None,
        })
    }
    /// SvelteKit dates serialize as `["Date", "2026-04-20T15:29:26.000Z"]`.
    fn resolve_date(&self, object: &Map<String, Value>, key: &str) -> i64 {
        self.resolve_array(object, key)
            .and_then(|array| array.get(1))
            .and_then(Value::as_str)
            .and_then(|date| chrono::DateTime::parse_from_rfc3339(date).ok())
            .map(|date| date.timestamp_millis())
            .unwrap_or(0)
    }
    fn root(&self) -> Option<&Map<String, Value>> {
        self.value(0).and_then(Value::as_object)
    }
}

impl UzayManga {
    fn fetch_devalue(&self, path_and_query: &str) -> Result<Devalue> {
        let url = format!("{}{}", self.site.base(), path_and_query);
        log::debug!("{NAME}: GET ({}) {url}", self.site.key);
        let body = self
            .client
            .fetch_text_with_headers(&url, &[("Referer", &self.site.referer())])
            .with_context(|| format!("{}: requesting {url}", self.site.key))?;
        let response: SvelteResponse =
            serde_json::from_str(&body).with_context(|| format!("decoding SvelteKit data {url}"))?;
        let data = response
            .nodes
            .into_iter()
            .rev()
            .find_map(|node| (node.kind == "data").then_some(node.data).flatten())
            .ok_or_else(|| anyhow!("{}: no data node at {url}", self.site.key))?;
        Ok(Devalue(data))
    }

    fn series_from(
        &self,
        devalue: &Devalue,
        series: &Map<String, Value>,
    ) -> Option<MangaInfo> {
        let title = devalue.resolve_string(series, "name")?;
        let slug = devalue.resolve_string(series, "slug")?;
        let image = devalue
            .resolve_string(series, "image")
            .unwrap_or_default();
        Some(MangaInfo {
            source_id: self.site.id,
            title,
            author: Vec::new(),
            genre: Vec::new(),
            status: None,
            description: None,
            path: format!("/manga/{slug}"),
            cover_url: self.site.image_url(&image),
        })
    }

    fn to_manga_list(&self, devalue: &Devalue, indices: &[Value]) -> Vec<MangaInfo> {
        indices
            .iter()
            .filter_map(|value| {
                let index = value.as_i64()?;
                let object = devalue.object(index)?;
                self.series_from(devalue, object)
            })
            .collect()
    }

    fn append_query(path: &str, params: &[(&str, String)]) -> String {
        let query = params
            .iter()
            .map(|(key, value)| format!("{key}={}", urlencoding::encode(value)))
            .collect::<Vec<_>>()
            .join("&");
        format!("{path}?{query}")
    }

    fn listing(&self, slug: &str, page: i64, sort: &str, search: Option<&str>) -> Result<Vec<MangaInfo>> {
        let mut params = vec![
            ("page", page.max(1).to_string()),
            ("x-sveltekit-invalidated", "001".to_string()),
            ("sort", sort.to_string()),
        ];
        if let Some(query) = search {
            params.push(("search", query.to_string()));
        }
        let devalue = self.fetch_devalue(&Self::append_query(
            &format!("/{slug}/__data.json"),
            &params,
        ))?;
        let root = devalue
            .root()
            .ok_or_else(|| anyhow!("{}: missing root data", self.site.key))?;
        let series = devalue
            .resolve_array(root, "series")
            .ok_or_else(|| anyhow!("{}: missing series list", self.site.key))?;
        Ok(self.to_manga_list(&devalue, series))
    }

    fn manga_path(slug: &str) -> String {
        format!("/manga/{slug}/__data.json?x-sveltekit-invalidated=001")
    }

    fn slug_from_path(path: &str) -> String {
        let path = path.trim().trim_start_matches('/');
        let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        let slug = match parts.first() {
            Some(&"manga") => parts.get(1).copied().unwrap_or_default(),
            _ => parts.first().copied().unwrap_or_default(),
        };
        slug.split(|character| character == '?' || character == '#')
            .next()
            .unwrap_or_default()
            .to_string()
    }
}

pub struct UzayManga {
    site: Site,
    client: RateLimitedAgent,
    cache: cache::PerfCache,
}

impl Default for UzayManga {
    fn default() -> Self {
        let site = selected_site();
        log::info!("{NAME}: selected site {} ({})", site.key, site.url);
        Self {
            site,
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), Some(3.0)),
            cache: cache::PerfCache::new(),
        }
    }
}

impl Extension for UzayManga {
    fn get_source_info(&self) -> SourceInfo {
        let icon: &'static str = Box::leak(self.site.icon().into_boxed_str());
        SourceInfo {
            id: self.site.id,
            name: self.site.name.clone(),
            url: self.site.url.clone(),
            version: VERSION,
            icon,
            languages: if self.site.lang == "all" {
                Lang::All
            } else {
                Lang::Single(self.site.lang.clone())
            },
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
            self.listing("manga", page, "popular", None)
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn get_latest_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        let __key = format!("latest:{}", page.max(1));
        if let Some(__cached) = self.cache.get_listing::<Vec<MangaInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<MangaInfo>> = (move || -> Result<Vec<MangaInfo>> {
            let params = [
                ("page", page.max(1).to_string()),
                ("x-sveltekit-invalidated", "001".to_string()),
            ];
            let devalue = self.fetch_devalue(&Self::append_query("/__data.json", &params))?;
            let root = devalue
                .root()
                .ok_or_else(|| anyhow!("{}: missing root data", self.site.key))?;
            let last_episodes = devalue
                .resolve_object(root, "lastEpisodes")
                .ok_or_else(|| anyhow!("{}: missing lastEpisodes", self.site.key))?;
            let series = devalue
                .resolve_array(last_episodes, "data")
                .ok_or_else(|| anyhow!("{}: missing lastEpisodes.data", self.site.key))?;
            Ok(self.to_manga_list(&devalue, series))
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
            let query = query.unwrap_or_default();
            let query = query.trim();
            if query.is_empty() {
                return self.get_popular_manga(page);
            }
            self.listing("manga", page, "new", Some(query))
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let slug = Self::slug_from_path(&path);
        if slug.is_empty() {
            bail!("{NAME}: empty manga path");
        }
        let devalue = self.fetch_devalue(&Self::manga_path(&slug))?;
        let root = devalue
            .root()
            .ok_or_else(|| anyhow!("{}: missing root data", self.site.key))?;
        let series = devalue
            .resolve_object(root, "series")
            .ok_or_else(|| anyhow!("{}: manga {slug} not found", self.site.key))?;
        let mut manga = self
            .series_from(&devalue, series)
            .ok_or_else(|| anyhow!("{}: incomplete manga data for {slug}", self.site.key))?;
        manga.description = devalue.resolve_string(series, "description");
        manga.status = match devalue.resolve_int(series, "status") {
            Some(1) => Some("Ongoing".to_string()),
            Some(2) => Some("Completed".to_string()),
            Some(3) => Some("Hiatus".to_string()),
            _ => None,
        };
        if let Some(categories) = devalue.resolve_array(series, "resolvedCategories") {
            manga.genre = categories
                .iter()
                .filter_map(|value| {
                    let index = value.as_i64()?;
                    let object = devalue.object(index)?;
                    devalue.resolve_string(object, "title")
                })
                .collect();
        }
        Ok(manga)
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let __key = format!("chapters:{}", path.trim());
        if let Some(__cached) = self.cache.get_chapter::<Vec<ChapterInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<ChapterInfo>> = (move || -> Result<Vec<ChapterInfo>> {
            let slug = Self::slug_from_path(&path);
            if slug.is_empty() {
                bail!("{NAME}: empty manga path");
            }
            let devalue = self.fetch_devalue(&Self::manga_path(&slug))?;
            let root = devalue
                .root()
                .ok_or_else(|| anyhow!("{}: missing root data", self.site.key))?;
            let series = devalue
                .resolve_object(root, "series")
                .ok_or_else(|| anyhow!("{}: manga {slug} not found", self.site.key))?;
            let series_slug = devalue
                .resolve_string(series, "slug")
                .unwrap_or_else(|| slug.clone());
            let episodes = devalue
                .resolve_array(series, "SeriesEpisode")
                .ok_or_else(|| anyhow!("{}: manga {slug} has no episode list", self.site.key))?;
            let mut chapters = Vec::new();
            for value in episodes {
                let Some(index) = value.as_i64() else {
                    continue;
                };
                let Some(episode) = devalue.object(index) else {
                    continue;
                };
                let order = devalue.resolve_string(episode, "order");
                let name = devalue.resolve_string(episode, "name");
                let Some(episode_slug) = devalue.resolve_string(episode, "slug") else {
                    continue;
                };
                let title = match (order.as_deref(), name.as_deref()) {
                    (Some(order), Some(name)) if name != order => format!("Bölüm {order} - {name}"),
                    (Some(order), _) => format!("Bölüm {order}"),
                    (None, Some(name)) => name.to_string(),
                    (None, None) => "Bölüm".to_string(),
                };
                let number = order
                    .as_deref()
                    .and_then(|order| order.trim_end_matches(".0").parse::<f64>().ok())
                    .unwrap_or(0.0);
                chapters.push(ChapterInfo {
                    source_id: self.site.id,
                    title,
                    path: format!("/manga/{series_slug}/{episode_slug}"),
                    number,
                    scanlator: None,
                    uploaded: devalue.resolve_date(episode, "createdDate"),
                });
            }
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
            let path = path.trim().trim_start_matches('/');
            let path = path.split(['?', '#']).next().unwrap_or(path);
            let devalue = self.fetch_devalue(&format!(
                "/{path}/__data.json?x-sveltekit-invalidated=001"
            ))?;
            let root = devalue
                .root()
                .ok_or_else(|| anyhow!("{}: missing root data", self.site.key))?;
            let episode = devalue
                .resolve_object(root, "episode")
                .ok_or_else(|| anyhow!("{}: chapter {path} not found", self.site.key))?;
            let images = devalue
                .resolve_array(episode, "images")
                .ok_or_else(|| anyhow!("{}: chapter {path} has no images", self.site.key))?;
            let pages: Vec<String> = images
                .iter()
                .filter_map(|value| {
                    let index = value.as_i64()?;
                    devalue.string_at(index)
                })
                .filter(|page| !page.is_empty())
                .map(|page| self.site.image_url(&page))
                .collect();
            if pages.is_empty() {
                bail!("{NAME}: empty page list for {path}");
            }
            Ok(pages)
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_chapter(&__key, __ref);
        }
        __value
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        extension_utils::fetch_direct_image(
            &self.client,
            NAME,
            url,
            &self.site.referer(),
            NAME,
        )
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn resolves_paths() {
        assert_eq!(UzayManga::slug_from_path("/manga/abc"), "abc");
        assert_eq!(UzayManga::slug_from_path("manga/abc/"), "abc");
        assert_eq!(UzayManga::slug_from_path("/manga/abc?x=1"), "abc");
    }
}
