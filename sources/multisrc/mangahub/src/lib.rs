//! **MangaHub multisrc** — one Rust plugin covering every Keiyoushi
//! `lib-multisrc/mangahub` source.
//!
//! The site family is a single GraphQL backend: every mirror site has a short
//! source code (`mf01`, `m01`, …) that is passed as the `x` argument. Requests
//! carry an `x-mhub-access` key (also mirrored into the `mhub_access` cookie);
//! the upstream Kotlin source starts with a random 16-byte hex key and, when
//! the API rejects it (rate limit / invalid key), refreshes it from the
//! `Set-Cookie` header of a chapter page.
//!
//! | operation | query / endpoint |
//! |---|---|
//! | popular / latest / search | `POST /graphql` `search(x, q, genre, mod, offset)` |
//! | details | `POST /graphql` `manga(x, slug)` |
//! | chapters | the same `manga` query's `chapters` list |
//! | pages | `POST /graphql` `chapter(x, slug, number)` |
//! | images | `https://imgx.mghcdn.com/...`, covers on `thumb.mghcdn.com` |
//!
//! Page lists are JSON (`{"p": prefix, "i": [names]}` / array / object) and
//! are expanded onto the CDN host. AES-GCM `enc:v1` page lists are not
//! decrypted (would need a WebCrypto-equivalent implementation); such
//! chapters return a clear error and their site is simply not verified.

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

extension_utils::export_extension!(register, MangaHub, NAME);

const NAME: &str = "MangaHub";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const CDN: &str = "https://imgx.mghcdn.com";
const THUMB_CDN: &str = "https://thumb.mghcdn.com";
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";
const PAGE_SIZE: i64 = 30;

#[derive(Clone, Debug, Deserialize)]
pub struct Site {
    pub key: String,
    pub name: String,
    pub url: String,
    pub id: i64,
    #[serde(default = "default_en")]
    pub lang: String,
    #[serde(default)]
    pub nsfw: bool,
    #[serde(default)]
    pub icon: Option<String>,
    /// Keiyoushi `mangaSource` value (`mf01`, `m01`, …).
    pub source: String,
}

fn default_en() -> String {
    "en".to_string()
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

fn random_key() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(data) = std::fs::read("/dev/urandom") {
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = data.get(index).copied().unwrap_or_default();
        }
    } else {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = ((nanos >> (index % 16 * 8)) & 0xFF) as u8;
        }
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

fn agent(redirects: u32) -> ureq::Agent {
    ureq::Agent::config_builder()
        .user_agent(USER_AGENT)
        .max_redirects(redirects)
        .timeout_global(Some(Duration::from_secs(60)))
        .build()
        .into()
}

pub struct MangaHub {
    site: Site,
    client: ureq::Agent,
    no_redirect: ureq::Agent,
    api_key: Mutex<String>,
}

impl Default for MangaHub {
    fn default() -> Self {
        let site = selected_site();
        log::info!("{NAME}: selected site {} ({})", site.key, site.url);
        Self {
            site,
            client: agent(5),
            no_redirect: agent(0),
            api_key: Mutex::new(random_key()),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct SearchData {
    search: Option<SearchRows>,
}
#[derive(Debug, Default, Deserialize)]
struct SearchRows {
    #[serde(default)]
    rows: Vec<SearchRow>,
}
#[derive(Debug, Deserialize)]
struct SearchRow {
    title: String,
    slug: String,
    #[serde(default)]
    image: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct MangaData {
    manga: Option<MangaObject>,
}
#[derive(Debug, Default, Deserialize)]
struct MangaObject {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    artist: Option<String>,
    #[serde(default)]
    genres: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    alternative_title: Option<String>,
    #[serde(default)]
    chapters: Option<Vec<MangaChapter>>,
}
#[derive(Debug, Deserialize)]
struct MangaChapter {
    number: f64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    date: String,
}

#[derive(Debug, Deserialize)]
struct ChapterData {
    chapter: Option<ChapterObject>,
}
#[derive(Debug, Deserialize)]
struct ChapterObject {
    pages: String,
    #[serde(rename = "mangaID")]
    #[allow(dead_code)]
    manga_id: i64,
    #[allow(dead_code)]
    number: f64,
}

fn is_api_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("rate limit")
        || lower.contains("api key")
        || lower.contains("encryption")
}

impl MangaHub {
    fn key(&self) -> String {
        self.api_key
            .lock()
            .map(|key| key.clone())
            .unwrap_or_default()
    }

    fn set_key(&self, key: String) {
        if let Ok(mut current) = self.api_key.lock() {
            *current = key;
        }
    }

    fn refresh_key(&self) {
        let old = self.key();
        // A chapter page answers 302 with `Set-Cookie: mhub_access=<key>`; the
        // Kotlin source retries once with `?reloadKey=1`.
        let slug_number = 1000 + (now_millis().unsigned_abs() % 2000);
        let url = format!(
            "{}/chapter/martial-peak/chapter-{slug_number}",
            self.site.base()
        );
        for attempt in 0..2 {
            let target = if attempt == 0 {
                format!("{url}?reloadKey=1")
            } else {
                url.clone()
            };
            let response = self
                .no_redirect
                .get(&target)
                .header("Referer", &self.site.referer())
                .call();
            let response = match response {
                Ok(response) => response,
                Err(error) => {
                    log::debug!("{NAME}: key refresh request failed: {error}");
                    continue;
                }
            };
            let key = response
                .headers()
                .get_all("set-cookie")
                .iter()
                .filter_map(|value| value.to_str().ok())
                .find_map(|cookie| {
                    cookie
                        .split(';')
                        .find_map(|part| part.trim().strip_prefix("mhub_access="))
                        .map(str::to_string)
                });
            if let Some(key) = key.filter(|key| !key.is_empty() && key != &old) {
                log::debug!("{NAME}: refreshed API key");
                self.set_key(key);
                return;
            }
        }
        log::debug!("{NAME}: could not refresh API key");
    }

    fn graphql(&self, query: &str) -> Result<serde_json::Value> {
        for attempt in 0..2 {
            let key = self.key();
            let body = serde_json::json!({ "query": query }).to_string();
            log::debug!("{NAME}: POST {}/graphql", self.site.base());
            let response = self
                .client
                .post(format!("{}/graphql", self.site.base()))
                .header("Accept", "application/json")
                .header("Content-Type", "application/json")
                .header("x-mhub-access", &key)
                .header("Cookie", &format!("mhub_access={key}"))
                .send(body.as_str());
            let mut response = match response {
                Ok(response) => response,
                Err(error) => {
                    return Err(anyhow!("{NAME}: GraphQL request failed: {error}"));
                }
            };
            let text = response
                .body_mut()
                .read_to_string()
                .context("reading GraphQL response")?;
            let value: serde_json::Value =
                serde_json::from_str(&text).context("decoding GraphQL response")?;
            if let Some(errors) = value.get("errors").and_then(|errors| errors.as_array()) {
                let message = errors
                    .iter()
                    .filter_map(|error| error.get("message").and_then(|m| m.as_str()))
                    .collect::<Vec<_>>()
                    .join("; ");
                if is_api_error(&message) && attempt == 0 {
                    self.refresh_key();
                    continue;
                }
                bail!("{NAME}: GraphQL error: {message}");
            }
            return Ok(value);
        }
        bail!("{NAME}: GraphQL request failed after API key refresh")
    }

    fn data_of<T: for<'de> Deserialize<'de>>(&self, query: &str) -> Result<T> {
        let value = self.graphql(query)?;
        let data = value
            .get("data")
            .cloned()
            .ok_or_else(|| anyhow!("{NAME}: GraphQL response without data"))?;
        serde_json::from_value(data).context("decoding GraphQL data")
    }

    fn list(&self, page: i64, order: &str, query: &str) -> Result<Vec<MangaInfo>> {
        let offset = (page.max(1) - 1) * PAGE_SIZE;
        let escaped = serde_json::to_string(query).context("escaping query")?;
        let graphql = format!(
            "{{ search(x: {}, q: {}, genre: \"all\", mod: {}, hideNSFW: false, hideYaoi: false, offset: {offset}) {{ rows {{ title, slug, image }} }} }}",
            self.site.source, escaped, order
        );
        let data: SearchData = self.data_of(&graphql)?;
        let rows = data.search.map(|search| search.rows).unwrap_or_default();
        Ok(rows
            .into_iter()
            .map(|row| MangaInfo {
                source_id: self.site.id,
                title: row.title,
                author: Vec::new(),
                genre: Vec::new(),
                status: None,
                description: None,
                path: format!("/manga/{}", row.slug),
                cover_url: row
                    .image
                    .filter(|image| !image.is_empty())
                    .map(|image| format!("{THUMB_CDN}/{image}"))
                    .unwrap_or_default(),
            })
            .collect())
    }

    fn manga_query(&self, slug: &str) -> Result<MangaData> {
        let escaped = serde_json::to_string(slug).context("escaping slug")?;
        let graphql = format!(
            "{{ manga(x: {}, slug: {escaped}) {{ title, slug, status, image, author, artist, genres, description, alternativeTitle, chapters {{ number, title, date }} }} }}",
            self.site.source
        );
        self.data_of(&graphql)
    }

    fn chapter_number(chapter: &MangaChapter) -> String {
        format!("{}", chapter.number)
            .trim_end_matches(".0")
            .to_string()
    }

    fn chapter_object(manga: MangaObject) -> Result<MangaInfo> {
        let title = manga
            .title
            .filter(|title| !title.is_empty())
            .ok_or_else(|| anyhow!("{NAME}: manga without title"))?;
        let slug = manga.slug.unwrap_or_default();
        let mut description = manga.description.unwrap_or_default();
        if let Some(alternatives) = manga.alternative_title {
            let alternatives: Vec<String> = alternatives
                .split(';')
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map(str::to_string)
                .collect();
            if !alternatives.is_empty() {
                if !description.is_empty() {
                    description.push_str("\n\n");
                }
                description.push_str("Alternative Names:\n");
                for title in alternatives {
                    description.push_str(&format!("- {title}\n"));
                }
                description = description.trim().to_string();
            }
        }
        let status = match manga.status.as_deref() {
            Some("ongoing") => Some("Ongoing".to_string()),
            Some("completed") => Some("Completed".to_string()),
            _ => None,
        };
        let genre = manga
            .genres
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|genre| !genre.is_empty())
            .map(str::to_string)
            .collect();
        let author = manga
            .author
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|author| !author.is_empty())
            .map(str::to_string)
            .collect();
        Ok(MangaInfo {
            source_id: 0,
            title,
            author,
            genre,
            status,
            description: (!description.is_empty()).then_some(description),
            path: format!("/manga/{slug}"),
            cover_url: manga
                .image
                .filter(|image| !image.is_empty())
                .map(|image| format!("{THUMB_CDN}/{image}"))
                .unwrap_or_default(),
        })
    }
}

impl Extension for MangaHub {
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
        self.list(page, "POPULAR", "")
    }

    fn get_latest_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        self.list(page, "LATEST", "")
    }

    fn search_manga(
        &self,
        page: i64,
        query: Option<String>,
        _filters: Option<Vec<Input>>,
    ) -> Result<Vec<MangaInfo>> {
        let query = query.unwrap_or_default();
        self.list(page, "POPULAR", query.trim())
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let slug = path
            .trim()
            .strip_prefix("/manga/")
            .unwrap_or(path.trim())
            .trim_matches('/')
            .to_string();
        let data = self.manga_query(&slug)?;
        let manga = data
            .manga
            .ok_or_else(|| anyhow!("{NAME}: manga {slug} not found"))?;
        let mut info = MangaHub::chapter_object(manga)?;
        info.source_id = self.site.id;
        Ok(info)
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let slug = path
            .trim()
            .strip_prefix("/manga/")
            .unwrap_or(path.trim())
            .trim_matches('/')
            .to_string();
        let data = self.manga_query(&slug)?;
        let manga = data
            .manga
            .ok_or_else(|| anyhow!("{NAME}: manga {slug} not found"))?;
        let chapters = manga.chapters.unwrap_or_default();
        if chapters.is_empty() {
            bail!("{NAME}: no chapters for {slug}");
        }
        let mut list: Vec<ChapterInfo> = chapters
            .into_iter()
            .map(|chapter| {
                let number = MangaHub::chapter_number(&chapter);
                let title = chapter.title.trim().replace(['\n', '\r'], " ");
                let title = if title.contains(&number) {
                    title
                } else if !title.is_empty() {
                    format!("Chapter {number} - {title}")
                } else {
                    format!("Chapter {number}")
                };
                let uploaded = chrono::DateTime::parse_from_rfc3339(&chapter.date)
                    .map(|date| date.timestamp_millis())
                    .unwrap_or(0);
                ChapterInfo {
                    source_id: self.site.id,
                    title,
                    path: format!("/{slug}/chapter-{number}"),
                    number: chapter.number,
                    scanlator: None,
                    uploaded,
                }
            })
            .collect();
        list.reverse();
        Ok(list)
    }

    fn get_pages(&self, path: String) -> Result<Vec<String>> {
        let path = path.trim().trim_start_matches('/');
        let mut parts = path.split('/');
        let slug = parts.next().unwrap_or_default();
        let chapter_part = parts.next().unwrap_or_default();
        let number = chapter_part
            .strip_prefix("chapter-")
            .and_then(|number| number.parse::<f64>().ok())
            .ok_or_else(|| anyhow!("{NAME}: invalid chapter path {path:?}"))?;
        let escaped = serde_json::to_string(slug).context("escaping slug")?;
        let graphql = format!(
            "{{ chapter(x: {}, slug: {escaped}, number: {number}) {{ pages, mangaID, number }} }}",
            self.site.source
        );
        let data: ChapterData = self.data_of(&graphql)?;
        let chapter = data
            .chapter
            .ok_or_else(|| anyhow!("{NAME}: chapter {slug} #{number} not found"))?;
        if chapter.pages.starts_with("enc:v1") {
            bail!(
                "{NAME}: chapter pages are AES-GCM encrypted (enc:v1); not supported without a browser"
            );
        }
        let parsed: serde_json::Value =
            serde_json::from_str(&chapter.pages).context("decoding pages JSON")?;
        let mut pages: Vec<String> = Vec::new();
        match parsed {
            serde_json::Value::Object(object) => {
                if let Some(items) = object.get("i").and_then(|items| items.as_array()) {
                    let prefix = object
                        .get("p")
                        .and_then(|prefix| prefix.as_str())
                        .unwrap_or_default();
                    for item in items {
                        if let Some(item) = item.as_str() {
                            pages.push(format!("{prefix}{item}"));
                        }
                    }
                } else {
                    for value in object.values() {
                        if let Some(page) = value.as_str() {
                            pages.push(page.to_string());
                        }
                    }
                }
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    if let Some(page) = value.as_str() {
                        pages.push(page.to_string());
                    }
                }
            }
            _ => {}
        }
        let pages: Vec<String> = pages
            .into_iter()
            .filter(|page| !page.is_empty())
            .map(|page| {
                if page.starts_with("http://") || page.starts_with("https://") {
                    page
                } else {
                    format!("{CDN}/{}", page.trim_start_matches('/'))
                }
            })
            .collect();
        if pages.is_empty() {
            bail!("{NAME}: empty page list for {path}");
        }
        Ok(pages)
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        log::debug!("{NAME}: image {url}");
        let response = self
            .client
            .get(&url)
            .header("Referer", &self.site.referer())
            .call()
            .with_context(|| format!("{NAME}: requesting {url}"))?;
        let mut response = response;
        let bytes = response
            .body_mut()
            .read_to_vec()
            .with_context(|| format!("{NAME}: reading {url}"))?;
        Ok(bytes.into())
    }
}
