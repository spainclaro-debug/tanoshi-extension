use anyhow::{Context, Result, anyhow, bail, ensure};
use networking::build_rate_limited_ureq_agent;
use std::collections::HashSet;
use tanoshi_lib::prelude::{ChapterInfo, MangaInfo};

use crate::{
    CHAPTER_PAGE_LIMIT, Mangadex, NAME, REQUESTS_PER_SECOND, URL, cache,
    dto::{
        Collection, Entity, ResultsAtHome,
        manga::{Chapter, Manga},
    },
    mapping::{map_result_to_chapter, map_result_to_manga, map_result_to_pages},
    query,
};

impl Mangadex {

    /// JSON GET with the response body kept in the per-worker TTL cache.
    fn cached_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T> {
        if let Some(body) = cache::get(url) {
            log::debug!("{NAME}: cache hit {url}");
            return serde_json::from_str(&body)
                .with_context(|| format!("decoding MangaDex response from {url}"));
        }
        let body = self
            .client
            .fetch_text(url)
            .with_context(|| format!("invalid MangaDex response from {url}"))?;
        cache::put(url, &body);
        serde_json::from_str(&body)
            .with_context(|| format!("decoding MangaDex response from {url}"))
    }

    pub(super) fn get_manga_list(
        &self,
        mut page: i64,
        query: query::MangaList,
    ) -> Result<Vec<MangaInfo>> {
        if page < 1 {
            page = 1;
        }
        let offset = (page - 1) * 20;
        let query = query::MangaList {
            limit: 20,
            offset,
            ..query
        };

        let url = format!("{}/manga?{}", URL, query.to_query_string()?);

        let res: Collection<serde_json::Value> = self
            .cached_json(&url)
            .with_context(|| format!("invalid MangaDex listing API response from {url}"))?;
        ensure!(
            res.result == "ok",
            "MangaDex listing API did not report success: {url}"
        );
        let Collection {
            data,
            offset: response_offset,
            total,
            ..
        } = res;
        let raw_count = data.len();
        ensure!(
            response_offset >= 0 && total >= 0,
            "invalid MangaDex listing counts from {url}"
        );
        let mut manga = Vec::new();
        for (index, record) in data.into_iter().enumerate() {
            // Decode each browsing record separately so a malformed card does not
            // discard valid siblings. Detail and chapter reads remain strict.
            match serde_json::from_value::<Manga>(record)
                .context("invalid manga record")
                .and_then(map_result_to_manga)
            {
                Ok(info) => manga.push(info),
                Err(error) => log::warn!(
                    "Skipping MangaDex listing record {} from {url}: {error:#}",
                    index + 1
                ),
            }
        }
        let rejected = raw_count - manga.len();
        if rejected > 0 {
            log::warn!("MangaDex listing from {url}: rejected {rejected} of {raw_count} records");
        }
        if manga.is_empty() && (raw_count > 0 || response_offset < total) {
            bail!(
                "MangaDex listing from {url} contains no valid manga ({raw_count} records, {rejected} rejected, offset {response_offset}, total {total})"
            );
        }
        Ok(manga)
    }
    pub(super) fn fetch_detail(&self, path: String) -> Result<MangaInfo> {
        log::debug!("{NAME}: get_manga_detail path={path}");
        let mut request_url = extension_utils::source_request_url(URL, &path)?;
        request_url.query_pairs_mut().extend_pairs([
            ("includes[]", "author"),
            ("includes[]", "artist"),
            ("includes[]", "cover_art"),
        ]);
        let url = request_url.as_str();

        let res: Entity<Manga> = self
            .cached_json(&url)
            .with_context(|| format!("invalid MangaDex detail API response from {url}"))?;
        ensure!(
            res.result == "ok",
            "MangaDex detail API did not report success: {url}"
        );
        map_result_to_manga(res.data).with_context(|| format!("invalid MangaDex detail from {url}"))
    }

    pub(super) fn fetch_chapters(&self, path: String) -> Result<Vec<ChapterInfo>> {
        // MangaDex's feed now answers includeExternalUrl=1 with *only* external
        // chapters for some titles and includeExternalUrl=0 with only internal
        // ones for others. Try the external-inclusive feed first (filtering the
        // external records out), then the internal-only feed.
        let chapters = self.fetch_feed_chapters(path.clone(), true)?;
        if !chapters.is_empty() {
            return Ok(chapters);
        }
        self.fetch_feed_chapters(path, false)
    }

    fn fetch_feed_chapters(
        &self,
        path: String,
        include_external: bool,
    ) -> Result<Vec<ChapterInfo>> {
        log::debug!("{NAME}: get_chapters path={path} includeExternalUrl={include_external}");
        let mut feed_url = extension_utils::source_request_url(URL, &path)?;
        feed_url.set_path(&format!("{}/feed", feed_url.path().trim_end_matches('/')));

        // External chapters need a separate provider extension. Setting an include
        // filter disables MangaDex's implicit published-only filter, so retain it explicitly.
        // Creation order avoids reordering releases when chapter metadata is edited.
        let make_url = |offset: i64| -> String {
            let mut request_url = feed_url.clone();
            request_url.query_pairs_mut().extend_pairs([
                ("limit", CHAPTER_PAGE_LIMIT.to_string()),
                ("offset", offset.to_string()),
                ("contentRating[]", "safe".into()),
                ("contentRating[]", "suggestive".into()),
                ("contentRating[]", "erotica".into()),
                ("contentRating[]", "pornographic".into()),
                ("translatedLanguage[]", "en".into()),
                ("includes[]", "scanlation_group".into()),
                (
                    "includeExternalUrl",
                    if include_external { "1" } else { "0" }.into(),
                ),
                ("includeFuturePublishAt", "0".into()),
                ("order[createdAt]", "asc".into()),
            ]);
            request_url.as_str().to_string()
        };

        let fetch_page = |offset: i64| -> Result<Collection<Chapter>> {
            let url = make_url(offset);
            if let Some(body) = cache::get(&url) {
                log::debug!("{NAME}: cache hit {url}");
                return serde_json::from_str(&body)
                    .with_context(|| format!("decoding MangaDex chapter page {url}"));
            }
            log::debug!("{NAME}: GET {url}");
            let body = self
                .client
                .fetch_text(&url)
                .with_context(|| format!("invalid MangaDex chapter API response from {url}"))?;
            cache::put(&url, &body);
            serde_json::from_str(&body)
                .with_context(|| format!("decoding MangaDex chapter page {url}"))
        };

        // Validate one page exactly like the sequential reader did and return its
        // record count; `expected_total` is checked once known.
        let validate = |res: &Collection<Chapter>, offset: i64, expected_total: Option<i64>| -> Result<()> {
            if res.result != "ok" {
                bail!("MangaDex chapter API did not report success: {NAME} offset {offset}");
            }
            ensure!(
                res.offset == offset,
                "MangaDex chapter offset changed: requested {offset}, received {}: {NAME}",
                res.offset
            );
            ensure!(res.total >= 0, "negative MangaDex chapter total: {NAME}");
            ensure!(
                res.limit > 0 && res.limit <= CHAPTER_PAGE_LIMIT && res.data.len() <= res.limit as usize,
                "invalid MangaDex chapter page size: limit {}, records {}: {NAME}",
                res.limit,
                res.data.len()
            );
            if let Some(expected) = expected_total {
                ensure!(
                    res.total == expected,
                    "MangaDex chapter total changed from {expected} to {}; retry the refresh: {NAME}",
                    res.total
                );
            }
            let next_offset = offset
                .checked_add(res.data.len() as i64)
                .context("MangaDex chapter offset overflow")?;
            ensure!(
                next_offset <= res.total,
                "MangaDex chapter page exceeds total {}: {NAME}",
                res.total
            );
            ensure!(
                !res.data.is_empty() || offset == res.total,
                "MangaDex chapter feed ended early at {offset} of {}: {NAME}",
                res.total
            );
            Ok(())
        };

        let first = fetch_page(0)?;
        validate(&first, 0, None)?;
        let total = first.total;
        let limit = first.limit;

        let mut pages: Vec<(i64, Collection<Chapter>)> = vec![(0, first)];

        if total > 0 && limit > 0 {
            // Pages after the first are independent once `limit` and `total` are
            // known, so fetch them bounded-parallel (4 at a time) and keep order.
            let page_count = ((total + limit - 1) / limit) as usize;
            if page_count > 1 {
                let offsets: Vec<i64> = (1..page_count).map(|i| i as i64 * limit).collect();
                let mut failed: Option<anyhow::Error> = None;
                for chunk in offsets.chunks(4) {
                    let results: Vec<Result<(i64, Collection<Chapter>)>> =
                        std::thread::scope(|scope| {
                            let handles: Vec<_> = chunk
                                .iter()
                                .map(|&offset| {
                                    let url = make_url(offset);
                                    scope.spawn(move || -> Result<(i64, Collection<Chapter>)> {
                                        if let Some(body) = cache::get(&url) {
                                            log::debug!("{NAME}: cache hit {url}");
                                            let res = serde_json::from_str(&body).with_context(
                                                || format!("decoding MangaDex chapter page {url}"),
                                            )?;
                                            return Ok((offset, res));
                                        }
                                        log::debug!("{NAME}: parallel GET {url}");
                                        let client = build_rate_limited_ureq_agent(
                                            Some(concat!("Tanoshi-Extension/", env!("CARGO_PKG_VERSION"))),
                                            Some(REQUESTS_PER_SECOND),
                                        );
                                        let body = client.fetch_text(&url).with_context(|| {
                                            format!("invalid MangaDex chapter API response from {url}")
                                        })?;
                                        cache::put(&url, &body);
                                        let res = serde_json::from_str(&body).with_context(
                                            || format!("decoding MangaDex chapter page {url}"),
                                        )?;
                                        Ok((offset, res))
                                    })
                                })
                                .collect();
                            handles
                                .into_iter()
                                .map(|handle| {
                                    handle.join().unwrap_or_else(|_| {
                                        Err(anyhow!("MangaDex feed worker panicked"))
                                    })
                                })
                                .collect()
                        });
                    for result in results {
                        match result {
                            Ok(page) => pages.push(page),
                            Err(error) => {
                                failed = Some(error);
                                break;
                            }
                        }
                    }
                    if failed.is_some() {
                        break;
                    }
                }
                if let Some(error) = failed {
                    log::warn!("{NAME}: parallel feed fetch failed ({error:#}); retrying sequentially");
                    return Err(error);
                }
            }
        }

        // Validate pages and check that the precomputed offsets cover every record
        // exactly once; a short middle page means the offsets drifted, in which case
        // fall back to the original sequential walk.
        let mut valid = true;
        for (offset, page) in &pages {
            if validate(page, *offset, Some(total)).is_err() {
                valid = false;
                break;
            }
        }
        let covered: i64 = pages.iter().map(|(_, page)| page.data.len() as i64).sum();
        if valid && covered == total {
            let mut chapters = Vec::new();
            let mut seen_paths = HashSet::new();
            for (_, page) in pages {
                for (index, record) in page.data.into_iter().enumerate() {
                    if record
                        .attributes
                        .external_url
                        .as_deref()
                        .is_some_and(|url| !url.trim().is_empty())
                    {
                        continue;
                    }
                    let chapter = map_result_to_chapter(record).with_context(|| {
                        format!("invalid MangaDex chapter record {}", index + 1)
                    })?;
                    ensure!(
                        seen_paths.insert(chapter.path.clone()),
                        "MangaDex chapter feed repeated release {}; retry the refresh: {NAME}",
                        chapter.path
                    );
                    chapters.push(chapter);
                }
            }
            return Ok(chapters);
        }
        // Sequential fallback (offset advances by the actual number of records).
        let mut raw: Vec<(String, Chapter)> = Vec::new();
        let mut offset = 0;
        let mut expected_total = None;
        while offset <= total {
            let page = fetch_page(offset)?;
            validate(&page, offset, expected_total)?;
            if expected_total.is_none() {
                expected_total = Some(page.total);
            }
            let count = page.data.len() as i64;
            raw.extend(page.data.into_iter().map(|record| (String::new(), record)));
            let next_offset = offset + count;
            if next_offset >= total {
                break;
            }
            offset = next_offset;
        }
        let mut chapters = Vec::new();
        let mut seen_paths = HashSet::new();
        for (index, (_, record)) in raw.into_iter().enumerate() {
            if record
                .attributes
                .external_url
                .as_deref()
                .is_some_and(|url| !url.trim().is_empty())
            {
                continue;
            }
            let chapter = map_result_to_chapter(record)
                .with_context(|| format!("invalid MangaDex chapter record {}", index + 1))?;
            ensure!(
                seen_paths.insert(chapter.path.clone()),
                "MangaDex chapter feed repeated release {}; retry the refresh: {NAME}",
                chapter.path
            );
            chapters.push(chapter);
        }
        Ok(chapters)
    }

    pub(super) fn fetch_pages(&self, path: String) -> Result<Vec<String>> {
        log::debug!("{NAME}: get_pages path={path}");
        let mut request_url = extension_utils::source_request_url(URL, &path)?;
        let chapter_id = request_url
            .path()
            .strip_prefix("/chapter/")
            .unwrap_or(request_url.path().trim_start_matches('/'));
        let api_path = format!("/at-home/server/{chapter_id}");
        request_url.set_path(&api_path);
        let url = request_url.as_str();
        log::debug!("{NAME}: get_pages at-home url={url}");

        let res: ResultsAtHome = self
            .client_at_home
            .fetch_json(&url)
            .with_context(|| format!("invalid MangaDex At-Home API response from {url}"))?;
        map_result_to_pages(res).with_context(|| format!("invalid MangaDex pages from {url}"))
    }
}
