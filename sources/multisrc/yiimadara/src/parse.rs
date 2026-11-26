//! HTML scraping helpers for the YiiMadara theme.
//!
//! Verified against a live install: `div.home-item` cards on the directory
//! pages, `.post-title h1` / `.summary_image img` / `.post-content_item` rows on
//! a detail page, `ul.row-content-chapter li` chapter entries and the
//! `.read-content img` reader.

use scraper::{ElementRef, Html, Selector};
use tanoshi_lib::prelude::{ChapterInfo, MangaInfo};

pub use crate::Site;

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

/// The theme's `imgUrl`: `data-src`, then `src`.
fn image_url(img: &ElementRef<'_>) -> Option<String> {
    ["data-src", "src"]
        .iter()
        .filter_map(|name| attr(img, name))
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty() && !value.starts_with("data:"))
}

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

fn is_raw(path: &str, title: &str) -> bool {
    path.trim_end_matches('/').ends_with("-raw") || title.to_ascii_lowercase().ends_with(" raw")
}

/// Cards of a directory listing page.
pub fn listing(site: &Site, document: &Html, raw_listing: bool) -> Vec<MangaInfo> {
    let mut out: Vec<MangaInfo> = Vec::new();
    for element in document.select(&selector(
        "div.page-item, div.page-item-detail, div.home-item, div.manga-item",
    )) {
        let Some(link) = element.select(&selector("h3 a")).next() else {
            continue;
        };
        let Some(href) = attr(&link, "href") else {
            continue;
        };
        let path = site_relative(&site.base(), &href);
        let title = text_of(&link);
        if path.is_empty() || title.is_empty() || out.iter().any(|manga| manga.path == path) {
            continue;
        }
        let raw = is_raw(&path, &title);
        let keep = match site.raw_entries().as_str() {
            "HIDE" => raw_listing || !raw,
            "ONLY" => raw_listing || raw,
            _ => true,
        };
        if !keep {
            continue;
        }
        let cover_url = element
            .select(&selector("img"))
            .next()
            .and_then(|img| image_url(&img))
            .map(|src| absolute(&site.base(), &src))
            .unwrap_or_default();
        out.push(MangaInfo {
            source_id: site.id,
            title,
            author: Vec::new(),
            genre: Vec::new(),
            status: None,
            description: None,
            path,
            cover_url,
        });
    }
    out
}

/// Value cell of a `.post-content_item` row (or of a `.minfo` row).
fn info_value(document: &Html, label: &str) -> Option<String> {
    for item in document.select(&selector(".post-content_item")) {
        let heading = item
            .select(&selector(".summary-heading, b"))
            .next()
            .map(|heading| text_of(&heading))
            .unwrap_or_default();
        if !heading.to_ascii_lowercase().starts_with(&label.to_ascii_lowercase()) {
            continue;
        }
        let value = item
            .select(&selector(".summary-content"))
            .next()
            .map(|value| text_of(&value))
            .unwrap_or_default();
        if !value.is_empty() {
            return Some(value);
        }
    }
    for item in document.select(&selector(".minfo")) {
        let own = text_of(&item);
        if !own.to_ascii_lowercase().starts_with(&label.to_ascii_lowercase()) {
            continue;
        }
        if let Some(value) = item.select(&selector("i")).next() {
            let text = text_of(&value);
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

fn info_names(document: &Html, label: &str) -> Vec<String> {
    let Some(value) = info_value(document, label) else {
        return Vec::new();
    };
    value
        .split(',')
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty() && part != "Updating" && part != "N/A")
        .collect()
}

fn clean_title(title: &str) -> String {
    let title = title.replace("18+", " ").replace("18 +", " ");
    title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

/// Parse a manga detail page.
pub fn manga_detail(site: &Site, document: &Html, path: &str) -> MangaInfo {
    let title = document
        .select(&selector(".post-title h1"))
        .next()
        .map(|heading| clean_title(&text_of(&heading)))
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| {
            path.trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or(path)
                .replace('-', " ")
        });

    let cover_url = document
        .select(&selector(".summary_image img"))
        .next()
        .and_then(|img| image_url(&img))
        .map(|src| absolute(&site.base(), &src))
        .unwrap_or_default();

    let mut genre = info_names(document, "Genre");
    if let Some(kind) = info_value(document, "Type") {
        let kind = kind.trim().to_string();
        if !kind.is_empty() && !genre.contains(&kind) {
            genre.push(kind);
        }
    }

    let status = info_value(document, "Status").map(|text| {
        let lower = text.to_ascii_lowercase();
        if lower.contains("ongoing") {
            "Ongoing".to_string()
        } else if lower.contains("completed") {
            "Completed".to_string()
        } else {
            text
        }
    });

    let synopsis = document
        .select(&selector(
            ".dsct, .ss-manga, .post-content_item .entry-content",
        ))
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

    let mut description = synopsis.unwrap_or_default();
    if let Some(alternative) = info_value(document, "Alternative") {
        let alternative = alternative.trim();
        if !alternative.is_empty() {
            if !description.is_empty() {
                description.push_str("\n\n");
            }
            description.push_str("Alternative names: ");
            description.push_str(alternative);
        }
    }

    MangaInfo {
        source_id: site.id,
        title,
        author: info_names(document, "Author"),
        genre,
        status,
        description: (!description.is_empty()).then_some(description),
        path: site_relative(&site.base(), path),
        cover_url,
    }
}

/// Chapter entries of a manga detail page.
pub fn chapters(site: &Site, document: &Html) -> Vec<ChapterInfo> {
    let mut out: Vec<ChapterInfo> = Vec::new();
    for element in document.select(&selector("ul.row-content-chapter li")) {
        let Some(link) = element.select(&selector("a")).next() else {
            continue;
        };
        let Some(href) = attr(&link, "href") else {
            continue;
        };
        let path = absolute(&site.base(), &href);
        if out.iter().any(|existing| existing.path == path) {
            continue;
        }
        let title = text_of(&link);
        if title.is_empty() {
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
    let mut best: Option<f64> = None;
    let mut current = String::new();
    for character in title.chars() {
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

/// Reader images of a chapter page.
pub fn pages(document: &Html) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for img in document.select(&selector(".read-content img, .reading-content img")) {
        if let Some(src) = image_url(&img) {
            let src = absolute("", &src);
            if !out.contains(&src) {
                out.push(src);
            }
        }
    }
    out
}
