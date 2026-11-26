//! HTML scraping helpers for the Yiimanga theme.
//!
//! Verified against live installs: `.latest-list .latest-item` cards on
//! `/{popular_path}/page/{n}/?order=views` and `/page/{n}/`, the detail page's
//! `h1.main-info-title` / `.main-info-list` rows / `.short-desc-content`, the
//! `ul.chapter-list` entries and the `.reading-content img` reader.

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

fn listing_item(site: &Site, element: &ElementRef<'_>) -> Option<MangaInfo> {
    let link = element
        .select(&selector(".latest-right a"))
        .find(|link| link.select(&selector("h3, h4")).next().is_some())
        .or_else(|| element.select(&selector(".item-title a")).next())
        .or_else(|| element.select(&selector("a")).next())?;
    let href = attr(&link, "href")?;
    let path = site_relative(&site.base(), &href);
    if path.is_empty() {
        return None;
    }
    let title = text_of(&link);
    if title.is_empty() {
        return None;
    }
    let cover_url = element
        .select(&selector(".latest-left img, .item-img img"))
        .next()
        .and_then(|img| image_src(&img))
        .map(|src| absolute(&site.base(), &src))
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

/// Cards of a latest/popular listing page.
pub fn listing(site: &Site, document: &Html) -> Vec<MangaInfo> {
    let mut out: Vec<MangaInfo> = Vec::new();
    for element in document.select(&selector(".latest-list .latest-item, .list .list-item")) {
        if let Some(manga) = listing_item(site, &element)
            && !out.iter().any(|existing| existing.path == manga.path)
        {
            out.push(manga);
        }
    }
    out
}

/// Popular cards on sites that only render a `homepage_items` carousel.
pub fn homepage_items(site: &Site, document: &Html) -> Vec<MangaInfo> {
    let mut out: Vec<MangaInfo> = Vec::new();
    for element in document.select(&selector(".item-move")) {
        let Some(link) = element.select(&selector(".name a")).next() else {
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
        let cover_url = element
            .select(&selector("img"))
            .next()
            .and_then(|img| image_src(&img))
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

/// Value element of a `.main-info-list` row whose label matches.
fn info_row<'a>(document: &'a Html, labels: &[&str]) -> Option<ElementRef<'a>> {
    for row in document.select(&selector(".main-info-list li")) {
        let Some(heading) = row.select(&selector("h5")).next() else {
            continue;
        };
        let label = text_of(&heading);
        let label = label.trim().trim_end_matches(':').trim_end_matches(" -").trim();
        if !labels
            .iter()
            .any(|wanted| label.eq_ignore_ascii_case(wanted))
        {
            continue;
        }
        if let Some(value) = row.select(&selector("div")).next() {
            return Some(value);
        }
        return Some(row);
    }
    None
}

fn info_names(document: &Html, labels: &[&str]) -> Vec<String> {
    let Some(value) = info_row(document, labels) else {
        return Vec::new();
    };
    let links: Vec<String> = value.select(&selector("a")).map(|a| text_of(&a)).collect();
    if links.is_empty() {
        let text = text_of(&value);
        text.split(',')
            .map(|part| part.trim().to_string())
            .filter(|part| !part.is_empty())
            .collect()
    } else {
        links
            .into_iter()
            .filter(|name| !name.is_empty())
            .collect()
    }
}

fn info_value(document: &Html, labels: &[&str]) -> Option<String> {
    let value = info_row(document, labels)?;
    let text = text_of(&value);
    (!text.is_empty()).then_some(text)
}

/// Parse a manga detail page.
pub fn manga_detail(site: &Site, document: &Html, path: &str) -> MangaInfo {
    let title = document
        .select(&selector(
            "h1.main-info-title, .post-title h1, .manga-detail .info h1",
        ))
        .next()
        .map(|title| text_of(&title))
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| {
            path.trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or(path)
                .replace('-', " ")
        });

    let cover_url = document
        .select(&selector(
            "img.img-cover, .summary_image img, .manga-detail .poster img",
        ))
        .next()
        .and_then(|img| image_src(&img))
        .map(|src| absolute(&site.base(), &src))
        .unwrap_or_default();

    let status = info_value(document, &["Status", "Estado"]).map(|text| {
        let lower = text.to_ascii_lowercase();
        if lower.contains("ongoing") {
            "Ongoing".to_string()
        } else if lower.contains("completed") {
            "Completed".to_string()
        } else {
            text
        }
    });

    let description = document
        .select(&selector(
            ".short-desc-content, .dsct, .description-summary",
        ))
        .next()
        .map(|block| {
            let paragraphs: Vec<String> = block
                .select(&selector("p, li"))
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
        author: info_names(document, &["Author(s)", "Author", "Autores"]),
        genre: info_names(document, &["Genres", "Genre(s)", "Géneros"]),
        status,
        description,
        path: site_relative(&site.base(), path),
        cover_url,
    }
}

/// Chapter entries of a manga detail page.
pub fn chapters(site: &Site, document: &Html) -> Vec<ChapterInfo> {
    let mut out: Vec<ChapterInfo> = Vec::new();
    for element in document.select(&selector(
        "ul.chapter-list li, ul.row-content-chapter li, .list-items li.item",
    )) {
        let Some(link) = element.select(&selector("a[href]")).next() else {
            continue;
        };
        let Some(path) = attr(&link, "href") else {
            continue;
        };
        let path = absolute(&site.base(), &path);
        if out.iter().any(|existing| existing.path == path) {
            continue;
        }
        let title = element
            .select(&selector(
                ".chapter-name, .item a > span:first-child, .chapter-title",
            ))
            .next()
            .map(|title| text_of(&title))
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| text_of(&link));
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
    for img in document.select(&selector(".reading-content img, .read-content img")) {
        if let Some(src) = image_src(&img) {
            let src = absolute("", &src);
            if !out.contains(&src) {
                out.push(src);
            }
        }
    }
    out
}
