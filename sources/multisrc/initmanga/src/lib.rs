//! **InitManga multisrc** — one Rust plugin covering the Keiyoushi
//! `lib-multisrc/initmanga` sources.
//!
//! Themes are WordPress sites with an `initmanga` plugin:
//!
//! | operation | endpoint / selectors |
//! |---|---|
//! | popular / latest | `GET /{popular_slug}/` and `/{latest_slug}/` (`/page/N/` after page 1) |
//! | search | `GET /wp-json/initlise/v1/search?term=&page=` (filters `post_type == "manga"`) |
//! | details | `GET /{dir}/{slug}/` — `h1`, `#manga-description`, `#genre-tags a`, og:image |
//! | chapters | `GET /wp-json/initmanga/v1/chapters?manga_id=&per_page=50&paged=N` |
//! | pages | chapter HTML embeds an AES-CBC payload; key = PBKDF2-HMAC-SHA512(`decryption_key`, `salt`, 999, 256) |
//!
//! Locked chapters (coin/login) are listed but cannot be read; chapters that
//! use the separate chapter-key API or the `imip` image protector return a
//! clear error instead of fake pages.

use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use scraper::Html;
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

mod cache;

extension_utils::export_extension!(register, InitManga, NAME);

const NAME: &str = "InitManga";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";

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
    #[serde(default = "default_dir")]
    pub dir: String,
    #[serde(default = "default_popular")]
    pub popular_slug: String,
    #[serde(default = "default_latest")]
    pub latest_slug: String,
    #[serde(default = "default_offset")]
    pub utc_offset: i64,
    #[serde(default = "default_author")]
    pub author_label: String,
    #[serde(default = "default_artist")]
    pub artist_label: String,
    #[serde(default = "default_chapter")]
    pub chapter_prefix: String,
    #[serde(default = "default_alt")]
    pub alt_title_label: String,
}

fn default_en() -> String {
    "en".to_string()
}
fn default_dir() -> String {
    "seri".to_string()
}
fn default_popular() -> String {
    "seri".to_string()
}
fn default_latest() -> String {
    "son-guncellemeler".to_string()
}
fn default_offset() -> i64 {
    3
}
fn default_author() -> String {
    "Yazar".to_string()
}
fn default_artist() -> String {
    "İllüstratör".to_string()
}
fn default_chapter() -> String {
    "Bölüm".to_string()
}
fn default_alt() -> String {
    "Alternatif Başlık".to_string()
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
    fn offset(&self) -> chrono::FixedOffset {
        chrono::FixedOffset::east_opt(self.utc_offset as i32 * 3600)
            .unwrap_or_else(|| chrono::FixedOffset::east_opt(0).expect("zero offset"))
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

fn absolute(base: &str, url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() || url.starts_with("data:") {
        return None;
    }
    if url.starts_with("https://") || url.starts_with("http://") {
        return Some(url.to_string());
    }
    if let Some(rest) = url.strip_prefix("//") {
        return Some(format!("https://{rest}"));
    }
    Some(format!(
        "{}/{}",
        base.trim_end_matches('/'),
        url.trim_start_matches('/')
    ))
}

fn site_path(base: &str, url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    for scheme in ["https://", "http://"] {
        if let Some(rest) = url.strip_prefix(scheme) {
            return rest
                .find('/')
                .map(|index| rest[index..].to_string())
                .or_else(|| Some("/".to_string()));
        }
    }
    Some(if url.starts_with('/') {
        url.to_string()
    } else {
        format!("/{url}")
    })
}

#[derive(Debug, Deserialize)]
struct SearchDto {
    title: String,
    url: String,
    #[serde(default)]
    thumb: Option<String>,
    #[serde(default)]
    post_type: String,
}

#[derive(Debug, Default, Deserialize)]
struct ChapterListDto {
    #[serde(default)]
    items: Vec<ChapterDto>,
    #[serde(default)]
    total_pages: i64,
}

#[derive(Debug, Deserialize)]
struct ChapterDto {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    number: f64,
    slug: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    lock_type: String,
    #[serde(default)]
    is_purchased: bool,
}

fn pbkdf2_sha512(password: &[u8], salt: &[u8], iterations: u32, out_len: usize) -> Vec<u8> {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha512;
    type HmacSha512 = Hmac<Sha512>;

    let mut output = Vec::with_capacity(out_len);
    let mut block: u32 = 1;
    while output.len() < out_len {
        let mut mac = HmacSha512::new_from_slice(password).expect("HMAC accepts any key length");
        mac.update(salt);
        mac.update(&block.to_be_bytes());
        let mut u = mac.finalize().into_bytes().to_vec();
        let mut t = u.clone();
        for _ in 1..iterations {
            let mut mac = HmacSha512::new_from_slice(password).expect("HMAC accepts any key length");
            mac.update(&u);
            u = mac.finalize().into_bytes().to_vec();
            for (left, right) in t.iter_mut().zip(u.iter()) {
                *left ^= *right;
            }
        }
        output.extend_from_slice(&t);
        block += 1;
    }
    output.truncate(out_len);
    output
}

fn aes_cbc_decrypt(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    use aes::Aes256;
    use cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
    type Aes256CbcDec = cbc::Decryptor<Aes256>;

    let mut buffer = data.to_vec();
    let decryptor = Aes256CbcDec::new_from_slices(key, iv)
        .map_err(|error| anyhow!("AES-CBC init failed: {error}"))?;
    let plain = decryptor
        .decrypt_padded::<Pkcs7>(&mut buffer)
        .map_err(|_| anyhow!("AES-CBC decrypt failed (bad padding)"))?;
    Ok(plain.to_vec())
}

fn json_object_in(script: &str) -> Option<&str> {
    let start = script.find('{')?;
    let end = script.rfind('}')?;
    (end > start).then(|| &script[start..=end])
}

fn decode_base64(value: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(value.trim())
        .with_context(|| "decoding base64 payload")
}

/// Value that follows a bold label in the manga info box.
fn info_value(document: &Html, label: &str) -> Option<String> {
    let selector = scraper::Selector::parse("div.manga-info-details").ok()?;
    let target = format!("{label}:");
    for element in document.select(&selector) {
        for child in element.children() {
            if let Some(text) = child.value().as_text() {
                if text.trim() == target {
                    let mut next = child.next_sibling();
                    while let Some(node) = next {
                        if let Some(text) = node.value().as_text() {
                            let value = text.trim();
                            if !value.is_empty() {
                                return Some(value.trim_start_matches(':').trim().to_string());
                            }
                        } else if let Some(element) = scraper::ElementRef::wrap(node) {
                            let value = element.text().collect::<String>().trim().to_string();
                            if !value.is_empty() {
                                return Some(value);
                            }
                        }
                        next = node.next_sibling();
                    }
                }
            }
        }
    }
    None
}

fn status_name(document: &Html) -> Option<String> {
    let mut key: Option<String> = None;
    if let Ok(selector) = scraper::Selector::parse("div.story-cover-wrap span.manga-status-ribbon")
        && let Some(ribbon) = document.select(&selector).next()
    {
        key = ribbon
            .value()
            .attr("class")
            .and_then(|classes| {
                classes
                    .split_whitespace()
                    .find(|class| class.starts_with("ribbon-"))
                    .map(|class| class.trim_start_matches("ribbon-").to_string())
            });
    }
    if key.is_none() {
        let marker = "\"name\":\"status\",\"value\":\"";
        for script in document.select(
            &scraper::Selector::parse("script[type='application/ld+json']").expect("selector"),
        ) {
            let text = script.text().collect::<String>();
            if let Some(start) = text.find(marker) {
                let rest = &text[start + marker.len()..];
                if let Some(end) = rest.find('"') {
                    key = Some(rest[..end].to_string());
                    break;
                }
            }
        }
    }
    if key.is_none() {
        key = document
            .select(&scraper::Selector::parse("#manga-status").expect("selector"))
            .next()
            .map(|element| {
                element
                    .text()
                    .collect::<String>()
                    .trim()
                    .to_lowercase()
                    .replace(' ', "_")
            });
    }
    let key = key?;
    Some(
        match key.as_str() {
            "ongoing" | "caught_up" => "Ongoing",
            "completed" => "Completed",
            "season_end" | "source_hiatus" => "Hiatus",
            "dropped" => "Cancelled",
            _ => "Unknown",
        }
        .to_string(),
    )
}

pub struct InitManga {
    site: Site,
    client: RateLimitedAgent,
    cache: cache::PerfCache,
}

impl Default for InitManga {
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

impl InitManga {
    fn fetch_text(&self, url: &str) -> Result<String> {
        log::debug!("{NAME}: GET ({}) {url}", self.site.key);
        self.client
            .fetch_text_with_headers(url, &[("Referer", &self.site.referer())])
            .with_context(|| format!("{}: requesting {url}", self.site.key))
    }

    fn fetch_json<T: for<'de> Deserialize<'de>>(&self, url: &str) -> Result<T> {
        serde_json::from_str(&self.fetch_text(url)?)
            .with_context(|| format!("{}: decoding JSON from {url}", self.site.key))
    }

    fn fetch_document(&self, url: &str) -> Result<Html> {
        Ok(Html::parse_document(&self.fetch_text(url)?))
    }

    fn listing(&self, slug: &str, page: i64) -> Result<Vec<MangaInfo>> {
        let base = self.site.base();
        let page = page.max(1);
        let url = if page > 1 {
            format!("{base}/{slug}/page/{page}/")
        } else {
            format!("{base}/{slug}/")
        };
        let document = self.fetch_document(&url)?;
        let cards = scraper::Selector::parse("div.manga-card, div.manga-item-grid > div.uk-panel")
            .expect("selector");
        let links = scraper::Selector::parse("h2 a, h3 a").expect("selector");
        let images = scraper::Selector::parse("img").expect("selector");
        let mut mangas = Vec::new();
        for card in document.select(&cards) {
            let Some(link) = card.select(&links).next() else {
                continue;
            };
            let title = link.text().collect::<String>().trim().to_string();
            let Some(path) = link.value().attr("href").and_then(|href| site_path(&base, href))
            else {
                continue;
            };
            if title.is_empty() {
                continue;
            }
            let cover_url = card
                .select(&images)
                .next()
                .and_then(|image| {
                    ["data-original-src", "data-src", "src"]
                        .into_iter()
                        .find_map(|attribute| image.value().attr(attribute))
                })
                .and_then(|src| absolute(&base, src))
                .unwrap_or_default();
            mangas.push(MangaInfo {
                source_id: self.site.id,
                title,
                author: Vec::new(),
                genre: Vec::new(),
                status: None,
                description: None,
                path,
                cover_url,
            });
        }
        Ok(mangas)
    }

    fn chapters(&self, path: &str) -> Result<Vec<ChapterInfo>> {
        let base = self.site.base();
        let url = format!("{}{}", base, path.trim_end_matches('/'));
        let document = self.fetch_document(&format!("{url}/"))?;
        let html = document.html();
        let manga_id = html
            .find("postid-")
            .map(|index| &html[index + "postid-".len()..])
            .map(|rest| {
                rest.chars()
                    .take_while(|character| character.is_ascii_digit())
                    .collect::<String>()
            })
            .filter(|id| !id.is_empty())
            .ok_or_else(|| anyhow!("{}: post id not found at {url}", self.site.key))?;

        let manga_path = path.trim_end_matches('/').to_string();
        let mut chapters = Vec::new();
        let mut page = 1;
        let mut total_pages = 1;
        while page <= total_pages && page <= 40 {
            let api = format!(
                "{base}/wp-json/initmanga/v1/chapters?manga_id={manga_id}&per_page=50&paged={page}"
            );
            let data: ChapterListDto = self.fetch_json(&api)?;
            if page == 1 {
                total_pages = data.total_pages.max(1);
            }
            if data.items.is_empty() {
                break;
            }
            for chapter in data.items {
                let number_text = format!("{}", chapter.number).trim_end_matches(".0").to_string();
                let title = chapter.title.unwrap_or_default().trim().to_string();
                let locked = chapter.lock_type != "none" && !chapter.is_purchased;
                let name = buildString(&self.site, &title, &number_text, locked);
                let uploaded = chrono::NaiveDateTime::parse_from_str(
                    &chapter.created_at,
                    "%Y-%m-%d %H:%M:%S",
                )
                .ok()
                .and_then(|date| {
                    date.and_local_timezone(self.site.offset())
                        .single()
                        .map(|date| date.timestamp_millis())
                })
                .unwrap_or(0);
                chapters.push(ChapterInfo {
                    source_id: self.site.id,
                    title: name,
                    path: format!("{manga_path}/{}/", chapter.slug.trim_matches('/')),
                    number: chapter.number,
                    scanlator: None,
                    uploaded,
                });
            }
            page += 1;
        }
        if chapters.is_empty() {
            bail!("{}: no chapters found for {url}", self.site.key);
        }
        Ok(chapters)
    }

    fn decrypt_chapter(&self, body: &str, chapter_url: &str) -> Result<Vec<String>> {
        let scripts: Vec<String> = {
            let document = Html::parse_document(body);
            document
                .select(&scraper::Selector::parse("script").expect("selector"))
                .map(|script| script.text().collect::<String>())
                .collect()
        };
        let payload_script = scripts
            .iter()
            .find(|script| script.contains("\"ciphertext\""))
            .ok_or_else(|| anyhow!("{}: no encrypted payload at {chapter_url}", self.site.key))?;
        let payload_json = json_object_in(payload_script)
            .ok_or_else(|| anyhow!("{}: malformed payload at {chapter_url}", self.site.key))?;
        let payload: serde_json::Value =
            serde_json::from_str(payload_json).context("decoding chapter payload")?;
        let ciphertext = payload
            .get("ciphertext")
            .and_then(|value| value.as_str())
            .ok_or_else(|| anyhow!("{}: payload without ciphertext", self.site.key))?;
        let iv = payload
            .get("iv")
            .and_then(|value| value.as_str())
            .ok_or_else(|| anyhow!("{}: payload without iv", self.site.key))?;
        let salt = payload.get("salt").and_then(|value| value.as_str());
        let Some(salt) = salt else {
            bail!(
                "{}: chapter uses the chapter-key API (no salt); reading requires a browser session",
                self.site.key
            );
        };

        let data_script = scripts
            .iter()
            .find(|script| script.contains("\"decryption_key\""))
            .ok_or_else(|| anyhow!("{}: no decryption key at {chapter_url}", self.site.key))?;
        let data_json = json_object_in(data_script)
            .ok_or_else(|| anyhow!("{}: malformed reader data", self.site.key))?;
        let data: serde_json::Value =
            serde_json::from_str(data_json).context("decoding reader data")?;
        let decryption_key = data
            .get("decryption_key")
            .and_then(|value| value.as_str())
            .ok_or_else(|| anyhow!("{}: reader data without decryption_key", self.site.key))?;

        let passphrase = decode_base64(decryption_key)?;
        let salt = hex::decode(salt).context("decoding salt hex")?;
        let key = pbkdf2_sha512(&passphrase, &salt, 999, 32);
        let iv = hex::decode(iv).context("decoding iv hex")?;
        let ciphertext = decode_base64(ciphertext)?;
        let plain = aes_cbc_decrypt(&key, &iv, &ciphertext)?;
        let content = String::from_utf8(plain)
            .map_err(|error| anyhow!("decrypted chapter is not UTF-8: {error}"))?;

        let fragment = Html::parse_fragment(&content);
        let base = self.site.base();
        let mut images = Vec::new();
        for image in fragment.select(&scraper::Selector::parse("img").expect("selector")) {
            if let Some(url) = ["data-original-src", "data-src", "src"]
                .into_iter()
                .find_map(|attribute| image.value().attr(attribute))
                .and_then(|src| absolute(&base, src))
                && !images.contains(&url)
            {
                images.push(url);
            }
        }
        for canvas in fragment.select(&scraper::Selector::parse("canvas[data-enc]").expect("selector"))
        {
            if let Some(encoded) = canvas.value().attr("data-enc") {
                let mut bytes = decode_base64(encoded)?;
                bytes.reverse();
                if let Ok(url) = String::from_utf8(bytes) {
                    if let Some(url) = absolute(&base, &url)
                        && !images.contains(&url)
                    {
                        images.push(url);
                    }
                }
            }
        }
        Ok(images)
    }
}

fn buildString(site: &Site, title: &str, number: &str, locked: bool) -> String {
    let mut name = String::new();
    if locked {
        name.push_str("🔒 ");
    }
    let lower = title.to_lowercase();
    if lower.starts_with("bölüm") || lower.starts_with("chapter") {
        name.push_str(title);
    } else {
        name.push_str(&site.chapter_prefix);
        name.push(' ');
        name.push_str(number);
        if !title.is_empty() {
            name.push_str(" - ");
            name.push_str(title);
        }
    }
    name
}

impl Extension for InitManga {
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
            self.listing(&self.site.popular_slug.clone(), page)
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
            self.listing(&self.site.latest_slug.clone(), page)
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
                return self.listing(&self.site.popular_slug.clone(), page);
            }
            let base = self.site.base();
            let url = format!(
                "{base}/wp-json/initlise/v1/search?term={}&page={}",
                urlencoding::encode(query),
                page.max(1)
            );
            let results: Vec<SearchDto> = self.fetch_json(&url)?;
            Ok(results
                .into_iter()
                .filter(|result| result.post_type == "manga")
                .filter_map(|result| {
                    let title = strip_tags(&result.title);
                    let path = site_path(&base, &result.url)?;
                    Some(MangaInfo {
                        source_id: self.site.id,
                        title,
                        author: Vec::new(),
                        genre: Vec::new(),
                        status: None,
                        description: None,
                        path,
                        cover_url: result.thumb.unwrap_or_default(),
                    })
                })
                .collect())
        })();
        if let Ok(__ref) = &__value {
            self.cache.put_listing(&__key, __ref);
        }
        __value
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let base = self.site.base();
        let url = format!("{}{}", base, path.trim_end_matches('/'));
        let document = self.fetch_document(&format!("{url}/"))?;
        let title = document
            .select(&scraper::Selector::parse("h1").expect("selector"))
            .next()
            .map(|element| element.text().collect::<String>().trim().to_string())
            .filter(|title| !title.is_empty())
            .ok_or_else(|| anyhow!("{}: no title at {url}", self.site.key))?;

        let mut description = String::new();
        if let Ok(selector) = scraper::Selector::parse("div#manga-description")
            && let Some(element) = document.select(&selector).next()
        {
            let blocks = scraper::Selector::parse("p, h1, h2, h3, h4, h5, h6, li").expect("selector");
            let texts: Vec<String> = element
                .select(&blocks)
                .map(|block| block.text().collect::<String>().trim().to_string())
                .filter(|text| !text.is_empty())
                .collect();
            if texts.is_empty() {
                description = element.text().collect::<String>().trim().to_string();
            } else {
                description = texts.join("\n\n");
            }
        }
        if let Ok(selector) = scraper::Selector::parse("span#comic-othername")
            && let Some(element) = document.select(&selector).next()
        {
            let alt = element.text().collect::<String>().trim().to_string();
            if !alt.is_empty() {
                if !description.is_empty() {
                    description.push_str("\n\n");
                }
                description.push_str(&format!("{}: {alt}", self.site.alt_title_label));
            }
        }

        let genre: Vec<String> = scraper::Selector::parse("div#genre-tags a:not(.uk-disabled)")
            .ok()
            .map(|selector| {
                document
                    .select(&selector)
                    .map(|element| element.text().collect::<String>().trim().to_string())
                    .filter(|genre| !genre.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let cover_url = document
            .select(
                &scraper::Selector::parse("meta[property='og:image']").expect("selector"),
            )
            .next()
            .and_then(|element| element.value().attr("content"))
            .and_then(|src| absolute(&base, src))
            .or_else(|| {
                scraper::Selector::parse("a.story-cover img")
                    .ok()
                    .and_then(|selector| document.select(&selector).next())
                    .and_then(|image| {
                        ["data-original-src", "data-src", "src"]
                            .into_iter()
                            .find_map(|attribute| image.value().attr(attribute))
                    })
                    .and_then(|src| absolute(&base, src))
            })
            .unwrap_or_default();

        Ok(MangaInfo {
            source_id: self.site.id,
            title,
            author: info_value(&document, &self.site.author_label)
                .into_iter()
                .collect(),
            genre,
            status: status_name(&document),
            description: (!description.is_empty()).then_some(description),
            path,
            cover_url,
        })
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let __key = format!("chapters:{}", path.trim());
        if let Some(__cached) = self.cache.get_chapter::<Vec<ChapterInfo>>(&__key) {
            log::debug!("{NAME}: cache hit {__key}");
            return Ok(__cached);
        }
        let __value: Result<Vec<ChapterInfo>> = (move || -> Result<Vec<ChapterInfo>> {
            self.chapters(&path)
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
            let base = self.site.base();
            let url = format!("{}{}", base, path.trim_end_matches('/'));
            let url = format!("{url}/");
            let body = self.fetch_text(&url)?;

            // Plain (non-encrypted) reader first.
            if !body.contains("\"ciphertext\"") {
                let document = Html::parse_document(&body);
                if let Ok(selector) = scraper::Selector::parse("div#chapter-content > img") {
                    let images: Vec<String> = document
                        .select(&selector)
                        .filter_map(|image| {
                            ["data-original-src", "data-src", "src"]
                                .into_iter()
                                .find_map(|attribute| image.value().attr(attribute))
                        })
                        .filter_map(|src| absolute(&base, src))
                        .collect();
                    if !images.is_empty() {
                        return Ok(images);
                    }
                }
                if body.contains("imip-protected-gallery") {
                    bail!(
                        "{}: chapter uses the imip image protector; reading requires the site's JS reader",
                        self.site.key
                    );
                }
                bail!("{}: no page images found at {url}", self.site.key);
            }
            let images = self.decrypt_chapter(&body, &url)?;
            if images.is_empty() {
                bail!("{}: decrypted chapter at {url} has no images", self.site.key);
            }
            Ok(images)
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

fn strip_tags(html: &str) -> String {
    let mut output = String::new();
    let mut in_tag = false;
    for character in html.chars() {
        match character {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => output.push(character),
            _ => {}
        }
    }
    output.trim().to_string()
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn pbkdf2_matches_known_vector() {
        // PBKDF2-HMAC-SHA512("password", "salt", 1, 64) reference value.
        let out = pbkdf2_sha512(b"password", b"salt", 1, 64);
        let hex = hex::encode(out);
        assert_eq!(
            &hex[..32],
            "867f70cf1ade02cff3752599a3a53dc4"
        );
    }
}
