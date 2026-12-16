//! ZealPlane (`https://www.zealplane.com`) — Rust port of the Keiyoushi
//! Tachiyomi extension `eu.kanade.tachiyomi.extension.all.zealplane`.
//!
//! The whole catalogue is one JSON endpoint, `GET https://api.zealplane.com/api/projects`
//! (a flat array of project/comic pages). Series are derived client-side by
//! grouping projects on the title before `" - "`:
//!
//! | operation | source |
//! |---|---|
//! | popular | `projects` grouped into series, sorted by summed `views` |
//! | latest | same, sorted by newest `createdAt` |
//! | search | same, series whose project names contain the query |
//! | details + chapters | `GET /details/{projectId}` selects the series; chapters are `/viewer/{projectId}` |
//! | pages | project `allImages` or `thumbnailImages + comicPages` |
//! | images | `res.cloudinary.com` / `zealplane.com` — direct fetch works |
//!
//! A bounded 5-minute TTL cache holds the parsed catalogue so repeated
//! popular/latest/search/detail calls in the same process do not refetch and
//! re-group 380 KB of JSON.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use networking::{RateLimitedAgent, build_rate_limited_ureq_agent};
use serde::Deserialize;
use tanoshi_lib::prelude::{ChapterInfo, Extension, Input, Lang, MangaInfo, SourceInfo};

extension_utils::export_extension!(register, ZealPlane, NAME);

const ID: i64 = 1110833543886426521;
const NAME: &str = "ZealPlane";
const URL: &str = "https://www.zealplane.com";
const API_URL: &str = "https://api.zealplane.com/api";
const ICON_URL: &str = "https://www.zealplane.com/favicon.ico";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const CACHE_TTL: Duration = Duration::from_secs(300);
const CACHE_MAX: usize = 8;
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Mobile Safari/537.36";

fn selector_cache_key() -> &'static str {
    "projects"
}

#[derive(Debug, Clone, Deserialize)]
struct ProjectDto {
    #[serde(rename = "projectId")]
    project_id: String,
    name: String,
    #[serde(rename = "chapterNumber")]
    chapter_number: Option<f64>,
    #[serde(rename = "chapterTitle")]
    chapter_title: Option<String>,
    description: Option<String>,
    #[serde(rename = "thumbnailImage")]
    thumbnail_image: Option<String>,
    #[serde(rename = "thumbnailImages", default)]
    thumbnail_images: Vec<String>,
    #[serde(rename = "comicPages", default)]
    comic_pages: Vec<String>,
    #[serde(rename = "allImages", default)]
    all_images: Vec<String>,
    author: Option<String>,
    publisher: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    subtags: Vec<String>,
    license: Option<String>,
    #[serde(rename = "licenseUrl")]
    license_url: Option<String>,
    #[serde(rename = "originalSource")]
    original_source: Option<String>,
    #[serde(default)]
    views: i64,
    #[serde(rename = "createdAt")]
    created_at: String,
}

#[derive(Debug, Clone)]
struct Series {
    projects: Vec<ProjectDto>,
}

impl ProjectDto {
    fn series_title(&self) -> String {
        self.name
            .split_once(" - ")
            .map(|(title, _)| title.trim())
            .unwrap_or(self.name.trim())
            .to_string()
    }
    fn part(&self) -> String {
        self.name
            .split_once(" - ")
            .map(|(_, part)| part.trim())
            .unwrap_or_default()
            .to_string()
    }
    fn created_millis(&self) -> i64 {
        chrono::DateTime::parse_from_rfc3339(&self.created_at)
            .map(|date| date.timestamp_millis())
            .unwrap_or(0)
    }
    fn pages(&self) -> Vec<String> {
        if !self.all_images.is_empty() {
            self.all_images.clone()
        } else {
            let mut pages = self.thumbnail_images.clone();
            pages.extend(self.comic_pages.iter().cloned());
            pages
        }
    }
}

impl Series {
    fn first(&self) -> &ProjectDto {
        &self.projects[0]
    }
    fn path(&self) -> String {
        format!("/details/{}", self.first().project_id)
    }
    fn views(&self) -> i64 {
        self.projects.iter().map(|project| project.views).sum()
    }
    fn newest(&self) -> i64 {
        self.projects
            .iter()
            .map(ProjectDto::created_millis)
            .max()
            .unwrap_or(0)
    }
    fn has_url(&self, url: &str) -> bool {
        url == self.path()
            || self
                .projects
                .iter()
                .any(|project| format!("/details/{}", project.project_id) == url)
    }
    fn to_manga(&self) -> MangaInfo {
        let first = self.first();
        let mut genre: Vec<String> = Vec::new();
        for tag in first
            .tags
            .iter()
            .chain(first.subtags.iter().filter(|subtag| !looks_like_chapter(subtag)))
        {
            let tag = tag.trim();
            if !tag.is_empty() && !genre.iter().any(|existing: &String| existing.eq_ignore_ascii_case(tag)) {
                genre.push(tag.to_string());
            }
        }
        let mut description = first
            .description
            .clone()
            .map(|html| strip_html(&html))
            .unwrap_or_default();
        if let Some(publisher) = first.publisher.as_deref().or(first.author.as_deref()) {
            if !publisher.trim().is_empty() {
                description.push_str(&format!("\n\nPublisher: {}", publisher.trim()));
            }
        }
        MangaInfo {
            source_id: ID,
            title: first.series_title(),
            author: first
                .author
                .clone()
                .filter(|author| !author.trim().is_empty())
                .into_iter()
                .collect(),
            genre,
            status: None,
            description: (!description.trim().is_empty()).then(|| description.trim().to_string()),
            path: self.path(),
            cover_url: first.thumbnail_image.clone().unwrap_or_default(),
        }
    }
    fn to_chapters(&self) -> Vec<ChapterInfo> {
        let single = self.projects.len() == 1;
        let mut chapters: Vec<ChapterInfo> = self
            .projects
            .iter()
            .map(|project| {
                let part = project.part();
                let name = [Some(part.clone()).filter(|part| !part.is_empty()), project.chapter_title.clone()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(": ");
                let number = project
                    .chapter_number
                    .or_else(|| chapter_number_from(&part))
                    .unwrap_or(if single { 1.0 } else { -1.0 });
                ChapterInfo {
                    source_id: ID,
                    title: if name.is_empty() {
                        "Chapter".to_string()
                    } else {
                        name
                    },
                    path: format!("/viewer/{}", project.project_id),
                    number,
                    scanlator: None,
                    uploaded: project.created_millis(),
                }
            })
            .collect();
        chapters.sort_by(|left, right| {
            right
                .number
                .partial_cmp(&left.number)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| right.uploaded.cmp(&left.uploaded))
        });
        chapters
    }
}

fn looks_like_chapter(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    for keyword in ["chapter ", "episode ", "issue "] {
        if let Some(rest) = lower.strip_prefix(keyword) {
            return rest.chars().next().is_some_and(|character| character.is_ascii_digit());
        }
    }
    false
}

fn chapter_number_from(part: &str) -> Option<f64> {
    let lower = part.to_ascii_lowercase();
    for keyword in ["chapter ", "episode ", "issue "] {
        if let Some(index) = lower.find(keyword) {
            let rest = &part[index + keyword.len()..];
            let digits: String = rest
                .chars()
                .take_while(|character| character.is_ascii_digit() || *character == '.')
                .collect();
            if let Ok(number) = digits.parse::<f64>() {
                return Some(number);
            }
        }
    }
    None
}

fn strip_html(html: &str) -> String {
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
    output
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

struct Cache {
    entries: Mutex<HashMap<String, (Instant, String)>>,
    ttl: Duration,
    max: usize,
}

impl Cache {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            ttl: CACHE_TTL,
            max: CACHE_MAX,
        }
    }
    fn get(&self, key: &str) -> Option<String> {
        let mut map = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match map.get(key) {
            Some((at, value)) if at.elapsed() < self.ttl => Some(value.clone()),
            Some(_) => {
                map.remove(key);
                None
            }
            None => None,
        }
    }
    fn put(&self, key: String, value: String) {
        let mut map = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if map.len() >= self.max {
            map.retain(|_, (at, _)| at.elapsed() < self.ttl);
            while map.len() >= self.max {
                if let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, (at, _))| *at)
                    .map(|(key, _)| key.clone())
                {
                    map.remove(&oldest);
                } else {
                    break;
                }
            }
        }
        map.insert(key, (Instant::now(), value));
    }
}

pub struct ZealPlane {
    client: RateLimitedAgent,
    cache: Cache,
}

impl Default for ZealPlane {
    fn default() -> Self {
        Self {
            client: build_rate_limited_ureq_agent(Some(USER_AGENT), None),
            cache: Cache::new(),
        }
    }
}

impl ZealPlane {
    fn fetch_projects(&self) -> Result<Vec<ProjectDto>> {
        let key = selector_cache_key().to_string();
        if let Some(cached) = self.cache.get(&key) {
            log::debug!("{NAME}: projects cache hit");
            return serde_json::from_str(&cached).context("decoding cached projects");
        }
        let url = format!("{API_URL}/projects");
        log::debug!("{NAME}: GET {url}");
        let body = self
            .client
            .fetch_text_with_headers(&url, &[("Referer", URL)])
            .with_context(|| format!("requesting {url}"))?;
        let projects: Vec<ProjectDto> =
            serde_json::from_str(&body).with_context(|| format!("decoding {url}"))?;
        self.cache.put(key, body);
        Ok(projects)
    }

    fn series(&self) -> Result<Vec<Series>> {
        let mut projects = self.fetch_projects()?;
        projects.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.project_id.cmp(&right.project_id))
        });
        let mut groups: Vec<Series> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        for project in projects {
            let key = project.series_title().to_lowercase();
            if let Some(&position) = index.get(&key) {
                groups[position].projects.push(project);
            } else {
                index.insert(key, groups.len());
                groups.push(Series { projects: vec![project] });
            }
        }
        Ok(groups)
    }

    fn page(&self, page: i64) -> bool {
        page <= 1
    }
}

impl Extension for ZealPlane {
    fn get_source_info(&self) -> SourceInfo {
        SourceInfo {
            id: ID,
            name: NAME.to_string(),
            url: URL.to_string(),
            version: VERSION,
            icon: ICON_URL,
            languages: Lang::All,
            nsfw: false,
        }
    }

    fn get_popular_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        if !self.page(page) {
            return Ok(Vec::new());
        }
        let mut series = self.series()?;
        series.sort_by(|left, right| right.views().cmp(&left.views()));
        Ok(series.iter().map(Series::to_manga).collect())
    }

    fn get_latest_manga(&self, page: i64) -> Result<Vec<MangaInfo>> {
        if !self.page(page) {
            return Ok(Vec::new());
        }
        let mut series = self.series()?;
        series.sort_by(|left, right| right.newest().cmp(&left.newest()));
        Ok(series.iter().map(Series::to_manga).collect())
    }

    fn search_manga(
        &self,
        page: i64,
        query: Option<String>,
        _filters: Option<Vec<Input>>,
    ) -> Result<Vec<MangaInfo>> {
        if !self.page(page) {
            return Ok(Vec::new());
        }
        let query = query.unwrap_or_default();
        let query = query.trim().to_lowercase();
        let series = self.series()?;
        Ok(series
            .iter()
            .filter(|series| {
                query.is_empty()
                    || series
                        .projects
                        .iter()
                        .any(|project| project.name.to_lowercase().contains(&query))
            })
            .map(Series::to_manga)
            .collect())
    }

    fn get_manga_detail(&self, path: String) -> Result<MangaInfo> {
        let path = path.trim();
        let path = if path.starts_with('/') {
            path.trim_end_matches('/').to_string()
        } else {
            format!("/details/{}", path.trim_end_matches('/'))
        };
        let series = self.series()?;
        let series = series
            .iter()
            .find(|series| series.has_url(&path))
            .ok_or_else(|| anyhow!("{NAME}: this title is no longer on ZealPlane"))?;
        Ok(series.to_manga())
    }

    fn get_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        let path = path.trim();
        let path = if path.starts_with('/') {
            path.trim_end_matches('/').to_string()
        } else {
            format!("/details/{}", path.trim_end_matches('/'))
        };
        let series = self.series()?;
        let series = series
            .iter()
            .find(|series| series.has_url(&path))
            .ok_or_else(|| anyhow!("{NAME}: this title is no longer on ZealPlane"))?;
        let chapters = series.to_chapters();
        if chapters.is_empty() {
            bail!("{NAME}: no chapters for {path}");
        }
        Ok(chapters)
    }

    fn get_pages(&self, path: String) -> Result<Vec<String>> {
        let id = path.trim().trim_end_matches('/').rsplit('/').next().unwrap_or_default();
        let projects = self.fetch_projects()?;
        let project = projects
            .iter()
            .find(|project| project.project_id == id)
            .ok_or_else(|| anyhow!("{NAME}: this chapter is no longer on ZealPlane"))?;
        let pages = project.pages();
        if pages.is_empty() {
            bail!("{NAME}: no pages for project {id}");
        }
        Ok(pages)
    }

    fn get_image_bytes(&self, url: String) -> Result<extension_utils::bytes::Bytes> {
        extension_utils::fetch_direct_image(&self.client, NAME, url, URL, NAME)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn groups_series_titles() {
        let project = ProjectDto {
            project_id: "p1".to_string(),
            name: "Karate King - Chapter 1".to_string(),
            chapter_number: Some(1.0),
            chapter_title: Some("Title".to_string()),
            description: None,
            thumbnail_image: None,
            thumbnail_images: Vec::new(),
            comic_pages: Vec::new(),
            all_images: Vec::new(),
            author: None,
            publisher: None,
            tags: Vec::new(),
            subtags: Vec::new(),
            license: None,
            license_url: None,
            original_source: None,
            views: 1,
            created_at: "2026-08-27T07:10:30.714Z".to_string(),
        };
        assert_eq!(project.series_title(), "Karate King");
        assert_eq!(project.part(), "Chapter 1");
        assert_eq!(chapter_number_from("Chapter 12"), Some(12.0));
        assert!(looks_like_chapter("Chapter 12"));
        assert!(!looks_like_chapter("Martial Arts"));
    }
}
