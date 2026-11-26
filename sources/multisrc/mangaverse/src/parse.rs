//! HTML/JSON scraping helpers for the Mangaverse theme.
//!
//! Verified against a live install: the home `series-grid`, the search results,
//! the series page (`h1.series-title`, `.series-header-thumbnail`,
//! `article.chapter-item`) and the chapter reader (`.entry-content figure img`).

use scraper::{ElementRef, Html, Selector};
use tanoshi_lib::prelude::{ChapterInfo, MangaInfo};

use crate::Site;

fn selector(value: &str) -> Selector {
    Selector::parse(value).expect("static selector")
}

fn text_of(element: &ElementRef<'_>) -> String {
    element
        .text()
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn attr(element: &ElementRef<'_>, name: &str) -> Option<String> {
    element.value().attr(name).map(str::to_string)
}

fn image_src(img: &ElementRef<'_>) -> Option<String> {
    ["data-src", "src"]
        .iter()
        .filter_map(|name| attr(img, name))
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty() && !value.starts_with("data:"))
}

/// Resolve a stored path or URL against the site root.
pub fn absolute(base: &str, path: &str) -> String {
    let path = path.trim();
    if path.starts_with("http") {
        path.to_string()
    } else {
        format!(
            "{}/{}",
            base.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }
}

/// Strip the site root from an absolute URL, leaving a site-relative path.
pub fn site_relative(base: &str, url: &str) -> String {
    let url = url.trim();
    let root = base.trim_end_matches('/');
    let path = url.strip_prefix(root).unwrap_or(url);
    path.split(['?', '#'])
        .next()
        .unwrap_or(path)
        .trim_matches('/')
        .to_string()
}

/// The `nonce` inside `script#mangaverse-load-more-js-extra`.
pub fn nonce(document: &Html) -> Option<String> {
    let script = document
        .select(&selector("script#mangaverse-load-more-js-extra"))
        .next()?;
    let data: String = script.text().collect();
    let start = data.find('{')?;
    let end = data.rfind('}')?;
    let value: serde_json::Value = serde_json::from_str(&data[start..=end]).ok()?;
    value
        .get("nonce")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

fn cover_from_style(style: &str) -> Option<String> {
    let start = style.find("url(")? + 4;
    let rest = style[start..].trim_start_matches(['"', '\'']);
    let end = rest.find([')', '"', '\''])?;
    Some(rest[..end].trim().to_string())
}

/// Drop WordPress's `-464x722` resize suffix so the full cover is shown.
fn original_size(url: &str) -> String {
    let Some(dot) = url.rfind('.') else {
        return url.to_string();
    };
    let (stem, extension) = url.split_at(dot);
    let Some(dash) = stem.rfind('-') else {
        return url.to_string();
    };
    let suffix = &stem[dash + 1..];
    let mut parts = suffix.split('x');
    let (Some(width), Some(height), None) = (parts.next(), parts.next(), parts.next()) else {
        return url.to_string();
    };
    if !width.is_empty()
        && !height.is_empty()
        && width.chars().all(|c| c.is_ascii_digit())
        && height.chars().all(|c| c.is_ascii_digit())
    {
        return format!("{}{}", &stem[..dash], extension);
    }
    url.to_string()
}

fn series_card(site: &Site, element: &ElementRef<'_>) -> Option<MangaInfo> {
    let link = element.select(&selector("a.series-card-link")).next()?;
    let href = attr(&link, "href")?;
    let path = site_relative(&site.base(), &href);
    if path.is_empty() {
        return None;
    }
    let title = element
        .select(&selector(".series-card-title"))
        .next()
        .map(|title| text_of(&title))
        .filter(|title| !title.is_empty())?;
    let cover_url = element
        .select(&selector(".series-card-thumb"))
        .next()
        .and_then(|thumb| attr(&thumb, "style"))
        .and_then(|style| cover_from_style(&style))
        .map(|url| original_size(&absolute(&site.base(), &url)))
        .unwrap_or_default();
    Some(MangaInfo {
        source_id: site.id,
        title,
        author: Vec::new(),
        genre: Vec::new(),
        status: None,
        description: None,
        path,
        cover_url,
    })
}

fn collect_cards(site: &Site, document: &Html, scope: &str) -> Vec<MangaInfo> {
    let mut out: Vec<MangaInfo> = Vec::new();
    for element in document.select(&selector(scope)) {
        if let Some(manga) = series_card(site, &element)
            && !out.iter().any(|existing| existing.path == manga.path)
        {
            out.push(manga);
        }
    }
    out
}

/// Series cards of the home grid (or of a load-more fragment).
pub fn series_cards(site: &Site, document: &Html) -> Vec<MangaInfo> {
    collect_cards(site, document, ".series-card")
}

/// Cards from the `?s=` search results block.
pub fn search_cards(site: &Site, document: &Html) -> Vec<MangaInfo> {
    if document
        .select(&selector(".search-series-results"))
        .next()
        .is_some()
    {
        collect_cards(site, document, ".search-series-results .series-card")
    } else {
        Vec::new()
    }
}

/// Parse a series page.
pub fn manga_detail(site: &Site, document: &Html, path: &str) -> MangaInfo {
    let title = document
        .select(&selector("h1.series-title"))
        .next()
        .map(|title| text_of(&title))
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| {
            path.rsplit('/')
                .next()
                .unwrap_or(path)
                .trim_end_matches(".html")
                .replace('-', " ")
        });

    let cover_url = document
        .select(&selector(".series-header-thumbnail img"))
        .next()
        .and_then(|img| image_src(&img))
        .map(|url| original_size(&absolute(&site.base(), &url)))
        .unwrap_or_default();

    let description = document
        .select(&selector(".series-description"))
        .next()
        .map(|block| {
            let paragraphs: Vec<String> = block
                .select(&selector("p"))
                .map(|p| text_of(&p))
                .filter(|text| !text.is_empty())
                .collect();
            if paragraphs.is_empty() {
                text_of(&block)
            } else {
                paragraphs.join("\n\n")
            }
        })
        .filter(|text| !text.is_empty());

    MangaInfo {
        source_id: site.id,
        title,
        author: Vec::new(),
        genre: Vec::new(),
        status: None,
        description,
        path: path.trim_start_matches('/').to_string(),
        cover_url,
    }
}

/// Chapters from `article.chapter-item` entries (page or load-more fragment).
pub fn chapters(site: &Site, document: &Html, base_url: &str) -> Vec<ChapterInfo> {
    let mut out: Vec<ChapterInfo> = Vec::new();
    for element in document.select(&selector("article.chapter-item")) {
        let Some(link) = element.select(&selector("a.chapter-link")).next() else {
            continue;
        };
        let Some(href) = attr(&link, "href") else {
            continue;
        };
        let title = element
            .select(&selector(".chapter-title"))
            .next()
            .map(|title| text_of(&title))
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| text_of(&link));
        if title.is_empty() {
            continue;
        }
        let path = absolute(base_url, &href);
        if out.iter().any(|existing| existing.path == path) {
            continue;
        }
        out.push(ChapterInfo {
            source_id: site.id,
            number: chapter_number(&title),
            title,
            path,
            scanlator: None,
            uploaded: 0,
        });
    }
    out
}

fn chapter_number(title: &str) -> f64 {
    let tail = title.rsplit_once(", ").map(|(_, tail)| tail).unwrap_or(title);
    let mut best: Option<f64> = None;
    let mut current = String::new();
    for character in tail.chars() {
        if character.is_ascii_digit()
            || (character == '.' && !current.is_empty() && !current.contains('.'))
        {
            current.push(character);
        } else {
            if let Ok(value) = current.parse::<f64>() {
                best = Some(value);
            }
            current.clear();
        }
    }
    if let Ok(value) = current.parse::<f64>() {
        best = Some(value);
    }
    best.unwrap_or(-1.0)
}

/// `data-category` of the "Load More Chapters" button, when present.
pub fn load_more_category(document: &Html) -> Option<String> {
    let button = document.select(&selector("#load-more-series")).next()?;
    attr(&button, "data-category").filter(|value| !value.is_empty())
}

/// Reader images of a chapter page.
pub fn pages(document: &Html) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for img in document.select(&selector(".entry-content figure > img")) {
        if let Some(src) = image_src(&img)
            && !out.contains(&src)
        {
            out.push(src);
        }
    }
    if out.is_empty() {
        for img in document.select(&selector(".entry-content img")) {
            if let Some(src) = image_src(&img)
                && !out.contains(&src)
            {
                out.push(src);
            }
        }
    }
    out
}
