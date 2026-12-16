//! HTML scraping for the WordPress **Madara** theme (Keiyoushi `lib-multisrc/madara`).
//!
//! The selectors below follow the theme markup and were verified against many
//! live Madara installs (archive ajax payloads, detail pages, chapter pages).
//! Site-specific values (source id, base URL, manga path segment) are passed in
//! through [`Site`].

use scraper::{ElementRef, Html, Selector};
use tanoshi_lib::prelude::{ChapterInfo, MangaInfo};

use crate::Site;

/// Card selectors used by the theme for archive items.
const CARD_SELECTORS: [&str; 3] = [
    "div.page-item-detail",
    ".manga__item",
    ".c-tabs-item__content",
];

fn selector(value: &str) -> Selector {
    Selector::parse(value).expect("static selector")
}

/// Parse a selector coming from `sites.json`. Site configs may carry Jsoup-only
/// extensions (`:contains(...)`, `:containsOwn(...)`) that the `scraper` crate
/// does not implement; those are skipped and the caller falls back to the
/// theme's default selector instead of panicking.
fn site_selector(value: &str) -> Option<Selector> {
    match Selector::parse(value) {
        Ok(selector) => Some(selector),
        Err(error) => {
            log::warn!("ignoring unsupported site selector {value:?}: {error}");
            None
        }
    }
}

/// Extract the manga slug from a stored path or a full URL.
pub fn slug(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches('/');
    let without_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let without_scheme = without_query
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    // `/manga/<slug>/`, `<host>/manga/<slug>/`, `manga/<slug>` or a bare slug
    // all end in the manga slug.
    without_scheme
        .split('/')
        .filter(|part| !part.is_empty())
        .next_back()
        .unwrap_or_default()
        .to_string()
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
    element
        .value()
        .attr(name)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Prefer a lazyloaded image source over the placeholder `src`.
fn image_src(img: &ElementRef<'_>) -> Option<String> {
    ["data-src", "data-lazy-src", "data-mst-reader-src", "src"]
        .iter()
        .filter_map(|name| attr(img, name))
        .map(|value| value.trim().to_string())
        .find(|value| !value.contains("dflazy") && !value.starts_with("data:"))
}

fn first_text(document: &Html, selector_text: &str) -> Option<String> {
    document
        .select(&selector(selector_text))
        .next()
        .map(|element| text_of(&element))
        .filter(|text| !text.is_empty())
}

fn absolute(site: &Site, url: &str) -> String {
    let url = url.trim();
    if url.starts_with("http") {
        url.to_string()
    } else {
        format!("{}/{}", site.url.trim_end_matches('/'), url.trim_start_matches('/'))
    }
}

/// Parse the manga cards from an archive listing fragment for `site`.
/// Card selectors used by the theme for archive items, with a per-site override.
fn card_selectors(site: &Site) -> Vec<&str> {
    match site.archive_selector.as_deref() {
        Some(custom) if site_selector(custom).is_some() => vec![custom],
        Some(_) => CARD_SELECTORS.to_vec(),
        None => CARD_SELECTORS.to_vec(),
    }
}

/// Link selector inside an archive card.
fn card_link_selector(site: &Site) -> &str {
    match site.archive_link.as_deref() {
        Some(custom) if site_selector(custom).is_some() => custom,
        _ => ".post-title a",
    }
}

/// Parse the manga cards from an archive listing or search page.
pub fn archive_items(site: &Site, fragment: &Html) -> Vec<MangaInfo> {
    let mut out: Vec<MangaInfo> = archive_items_with(site, fragment, &card_selectors(site));
    if out.is_empty() {
        // Custom card selectors can be wrong on a site that actually renders the
        // default theme cards; fall back to the theme selectors.
        let fallback: Vec<&str> = CARD_SELECTORS.to_vec();
        if site.archive_selector.is_some() {
            out = archive_items_with(site, fragment, &fallback);
        }
    }
    out
}

fn archive_items_with(site: &Site, fragment: &Html, selectors: &[&str]) -> Vec<MangaInfo> {
    let mut out: Vec<MangaInfo> = Vec::new();
    let link_selector = card_link_selector(site);

    for card_selector in selectors {
        let cards = selector(card_selector);
        let mut found_any = false;

        for card in fragment.select(&cards) {
            let link = card
                .select(&selector(link_selector))
                .next()
                .or_else(|| card.select(&selector(".post-title a")).next())
                .or_else(|| card.select(&selector("a[href]")).next());
            let Some(link) = link else {
                continue;
            };
            let Some(href) = attr(&link, "href") else {
                continue;
            };

            let slug = slug(&href);
            if slug.is_empty() || out.iter().any(|manga| manga.path == slug) {
                continue;
            }

            let mut title = text_of(&link);
            if title.is_empty() {
                title = attr(&link, "title").unwrap_or_default();
            }

            let cover_url = card
                .select(&selector("img"))
                .find_map(|img| image_src(&img))
                .map(|src| absolute(site, &src))
                .unwrap_or_default();

            out.push(MangaInfo {
                source_id: site.id,
                title,
                author: Vec::new(),
                genre: Vec::new(),
                status: None,
                description: None,
                path: slug,
                cover_url,
            });
            found_any = true;
        }

        if found_any {
            break;
        }
    }

    out
}

/// Whether the document already carries an inline chapter list.
pub fn has_chapters(site: &Site, document: &Html) -> bool {
    let custom = site.chapter_selector.as_deref().and_then(site_selector);
    if let Some(selector) = custom {
        if document.select(&selector).next().is_some() {
            return true;
        }
    }
    document
        .select(&selector("li.wp-manga-chapter > a"))
        .next()
        .is_some()
}

/// Parse a manga detail page.
pub fn manga_detail(site: &Site, document: &Html, slug: &str) -> MangaInfo {
    let title = site
        .title_selector
        .as_deref()
        .and_then(site_selector)
        .and_then(|sel| {
            document
                .select(&sel)
                .next()
                .map(|element| text_of(&element))
                .filter(|text| !text.is_empty())
        })
        .or_else(|| first_text(document, "div.post-title h1"))
        .unwrap_or_else(|| slug.replace('-', " "));

    let mut author: Vec<String> = Vec::new();
    let author_selectors: Vec<&str> = match site.author_selector.as_deref() {
        Some(custom) if site_selector(custom).is_some() => vec![custom],
        _ => vec!["div.author-content > a", "div.manga-authors > a"],
    };
    for author_selector in author_selectors {
        for element in document.select(&selector(author_selector)) {
            let name = text_of(&element);
            if !name.is_empty() && !author.contains(&name) {
                author.push(name);
            }
        }
        if !author.is_empty() {
            break;
        }
    }

    let cover_selectors: Vec<&str> = match site.cover_selector.as_deref() {
        Some(custom) if site_selector(custom).is_some() => vec![custom],
        _ => vec!["div.summary_image img"],
    };
    let cover_url = cover_selectors
        .iter()
        .find_map(|sel| {
            document
                .select(&selector(sel))
                .next()
                .and_then(|img| image_src(&img))
        })
        .map(|src| absolute(site, &src))
        .unwrap_or_default();

    let mut genre: Vec<String> = Vec::new();
    let genre_selectors: Vec<&str> = match site.genre_selector.as_deref() {
        Some(custom) if site_selector(custom).is_some() => vec![custom],
        _ => vec!["div.genres-content a"],
    };
    for genre_selector in genre_selectors {
        for element in document.select(&selector(genre_selector)) {
            let name = text_of(&element);
            if !name.is_empty() && !genre.contains(&name) {
                genre.push(name);
            }
        }
        if !genre.is_empty() {
            break;
        }
    }

    let description = match site
        .description_selector
        .as_deref()
        .filter(|custom| site_selector(custom).is_some())
    {
        Some(custom) => first_text(document, custom),
        None => document
            .select(&selector(
                "div.description-summary div.summary__content, div.summary_content div.post-content_item > h5 + div, div.summary_content div.manga-excerpt, div.manga-summary",
            ))
            .next()
            .map(|element| text_of(&element))
            .filter(|text| !text.is_empty()),
    };

    // `:contains()` is a Jsoup extension that `scraper` does not implement, so
    // find the info row whose heading reads "Status" by hand.
    let status = match site
        .status_selector
        .as_deref()
        .filter(|custom| site_selector(custom).is_some())
    {
        Some(custom) => match first_text(document, custom) {
            // A custom status selector that matched nothing falls back to the
            // generic summary row.
            Some(value) => normalize_status(&value),
            None => find_summary_content(document, "status").and_then(|value| normalize_status(&value)),
        },
        None => find_summary_content(document, "status").and_then(|value| normalize_status(&value)),
    };

    MangaInfo {
        source_id: site.id,
        title,
        author,
        genre,
        status,
        description,
        path: slug.to_string(),
        cover_url,
    }
}

fn normalize_status(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    if lower.contains("ongoing") {
        Some("Ongoing".to_string())
    } else if lower.contains("completed") {
        Some("Completed".to_string())
    } else if lower.contains("dropped") || lower.contains("canceled") || lower.contains("cancelled") {
        Some("Cancelled".to_string())
    } else if lower.contains("on hold") || lower.contains("hiatus") {
        Some("Hiatus".to_string())
    } else if value.trim().is_empty() {
        None
    } else {
        Some(value.trim().to_string())
    }
}

/// Parse the chapter list, newest first, deduplicated by chapter path.
pub fn chapters(site: &Site, document: &Html) -> Vec<ChapterInfo> {
    let mut out: Vec<ChapterInfo> = Vec::new();
    let mut seen: Vec<String> = Vec::new();

    // Scope strictly to the manga's own chapter list: unscoped
    // `.chapter-item .chapter > a` also matches the site's "latest releases"
    // widget, which points at other manga.
    let chapter_selector = match site.chapter_selector.as_deref() {
        Some(custom) if site_selector(custom).is_some() => custom,
        _ => "li.wp-manga-chapter > a, .listing-chapters_wrap .chapter-item .chapter > a",
    };
    for element in document.select(&selector(chapter_selector)) {
        // Matched nodes can be the anchors themselves or list items wrapping one.
        let link = if element.value().name() == "a" {
            element
        } else {
            let Some(inner) = element.select(&selector("a[href]")).next() else {
                continue;
            };
            inner
        };
        let Some(href) = attr(&link, "href") else {
            continue;
        };
        // Locked premium chapters link to "#"/javascript: until bought; the theme
        // skips them as well.
        if href.starts_with('#') || href.starts_with("javascript:") {
            continue;
        }
        let path = href
            .trim_start_matches(&site.url)
            .trim_matches('/')
            .to_string();

        if path.is_empty() || seen.contains(&path) {
            continue;
        }
        seen.push(path.clone());

        let raw_title = text_of(&link);
        let number = chapter_number(&raw_title).unwrap_or(-1.0);
        out.push(ChapterInfo {
            source_id: site.id,
            title: if raw_title.is_empty() {
                format!("Chapter {number}")
            } else {
                raw_title
            },
            path,
            number,
            scanlator: None,
            uploaded: 0,
        });
    }

    out
}

/// Extract the WordPress post id used by some chapter ajax endpoints.
pub fn post_id(context: &str) -> Option<i64> {
    for marker in ["\"manga_id\":", "\"manga_id\": ", "data-manga-id=\""] {
        if let Some(index) = context.find(marker) {
            let tail = &context[index + marker.len()..];
            let digits: String = tail
                .trim_start_matches(['"', ' '])
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            if let Ok(value) = digits.parse() {
                return Some(value);
            }
        }
    }
    None
}

/// Extract page image URLs from a chapter reading page.
pub fn chapter_pages(site: &Site, document: &Html) -> anyhow::Result<Vec<String>> {
    if document
        .select(&selector("#chapter-protector-data"))
        .next()
        .is_some()
    {
        anyhow::bail!("{}: chapter is protected by the Madara chapter protector", site.key);
    }

    let mut out: Vec<String> = Vec::new();
    let page_selector = match site.pages_selector.as_deref() {
        Some(custom) if site_selector(custom).is_some() => custom,
        _ => "div.reading-content div.page-break img, div.reading-content img",
    };
    for img in document.select(&selector(page_selector)) {
        if let Some(src) = image_src(&img) {
            let src = absolute(site, &src);
            if !out.contains(&src) {
                out.push(src);
            }
        }
    }

    if out.is_empty() {
        if document
            .select(&selector(".content-blocked, .login-required"))
            .next()
            .is_some()
        {
            anyhow::bail!("{}: chapter requires an account/login", site.key);
        }
        anyhow::bail!("{}: no page images found", site.key);
    }
    Ok(out)
}

/// Pull a chapter number out of a label such as `Chapter 12.5` or `Vol. 2 Ch. 7`.
pub fn chapter_number(label: &str) -> Option<f64> {
    let mut best: Option<f64> = None;
    let mut current = String::new();

    for ch in label.chars() {
        if ch.is_ascii_digit() || (ch == '.' && !current.is_empty() && !current.contains('.')) {
            current.push(ch);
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
    best
}

/// Value of a Madara `post-content_item` row whose heading matches `label`.
fn find_summary_content(document: &Html, label: &str) -> Option<String> {
    for item in document.select(&selector("div.post-content_item")) {
        let heading = item
            .select(&selector(".summary-heading, h5"))
            .next()
            .map(|element| text_of(&element).to_ascii_lowercase())
            .unwrap_or_default();

        if heading.contains(label) {
            if let Some(value) = item.select(&selector(".summary-content")).next() {
                let text = text_of(&value);
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
    }
    None
}
