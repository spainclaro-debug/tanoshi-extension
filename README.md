# Tanoshi extensions

Prebuilt extensions (sources) for the **[Tanoshi Mobile Server APK](https://github.com/spainclaro-debug/tanoshi-mobile)** — the standalone Android app that bundles the Tanoshi manga server — **and for [Yakushi Server for iOS](https://github.com/spainclaro-debug/yakushi-ios)**, the same server running natively on iPhone. This is the extension repository both apps install from at runtime.

> **Two platform builds, one catalog shape.** Every published source exists in
> both directories:
>
> | Platform | Path | Format |
> | --- | --- | --- |
> | Android | `android/extensions/plugins/lib<name>.so` | `aarch64-linux-android` shared object for Tanoshi 0.40.0 / `tanoshi-lib` 0.38.0 |
> | iOS | `ios/extensions/plugins/<name>.dylib` | arm64 Mach-O dynamic library for [Yakushi Server for iOS](https://github.com/spainclaro-debug/yakushi-ios) (iOS 15+) |
>
> They **do not work** with the Termux package, the desktop/server builds of
> Tanoshi, Tachiyomi/Keiyoushi/Mihon, or on a non-arm64 iOS device. They are not
> APKs and not IPAs.

## Add this repository to the app

### Android (Tanoshi Mobile Server)

Open the app → **Sources** tab → **Add repository**, then paste either:

- GitHub repository link: **`https://github.com/spainclaro-debug/tanoshi-extension`**
- or the direct catalog URL: **`https://raw.githubusercontent.com/spainclaro-debug/tanoshi-extension/main/android/extensions/index.json`**

The app lists the extensions below and installs/updates them over HTTPS after
verifying the size and SHA-256 of each `.so`. Installing or removing an
extension requires restarting the server (the app shows a **Server restart
needed** prompt).

### iOS (Yakushi Server for iOS)

Open the app → the floating server button → **Sources** → **Repository** →
**Add repository…**, then paste the GitHub repository link or the catalog URL:

- **`https://raw.githubusercontent.com/spainclaro-debug/tanoshi-extension/main/ios/extensions/index.json`**

The iOS app probes `ios/extensions/index.json` first for the built-in default
repository, so with the GitHub link it finds the arm64 builds automatically. It
downloads the `.dylib`, verifies size and SHA-256, ad-hoc signs it with `ldid`,
installs it into the server's plugins directory and restarts the server. If a
repository only ships Android `.so` files the app says so instead of offering
binaries that cannot load.

Extensions are managed **only** in the app's Sources tab; the embedded Tanoshi
web UI does not offer install/uninstall actions.

## Included extensions

| Extension | Name | Kind |
| --- | --- | --- |
| MangaDex | mangadex | upstream Tanoshi extension |
| Guya | guya | upstream Tanoshi extension |
| Manhwa18.cc | manhwa18cc | upstream Tanoshi extension |
| WeebCentral | weebcentral | upstream Tanoshi extension |
| Atsumaru | atsumaru | Rust port (this repo's `sources/`) |
| QiScans | qiscans | Rust port (this repo's `sources/`) |
| MangaBall | mangaball | Rust port (this repo's `sources/`) |
| MadaraDex | madaradex | Rust port (this repo's `sources/`) |
| HentaiNexus | hentainexus | Rust port (this repo's `sources/`) |
| MangaPill | mangapill | Rust port (this repo's `sources/`) |
| Comick | comicklive | Rust port (this repo's `sources/`) |
| Flame Comics | flamecomics | Rust port (this repo's `sources/`) |
| MangaRead.org | mangaread | Rust port (this repo's `sources/`) |
| Mangasushi | mangasushi | Rust port (this repo's `sources/`) |

Only Android `arm64-v8a` is supported.

### Multisrc theme bundles

Beyond the individual ports above, the catalog also lists every **verified site of the
shared Keiyoushi scraper themes** (Madara, MangaThemesia, GalleryAdults, HentaiHand,
ZeistManga, MangaCatalog, Keyoapp, …). Those thousands of Keiyoushi sources share a
scraper implementation per theme, so they are published as one plugin binary per theme
with one catalog entry per site: all entries of a theme point at the same `.so`, and the
plugin selects its site configuration from the installed file name at runtime. Installing
one catalog entry still installs one extension (one Tanoshi source).

The catalog currently contains **454 installable entries** against the
Keiyoushi index of **2026-12-17**: 34 individual/upstream extensions (Asura Scans,
ZealPlane, Fropi, YuriIsland, Thrive.moe, DeDe, FapManga, Huaka Comic, Web Fandom,
TopManga, El Shonen Semanal and the adult gallery ports) and **420 verified theme
sources** (Madara 113, GalleryAdults 62, MangaThemesia 61, HentaiHand 38, ZeistManga 25,
MangaCatalog 15, Mangaverse 14, Gigaviewer 13, YiiManga 12, YiiMadara 12, Foolslide 7,
UzayManga 7, Masonry 6, ZinMangaArt 6, PizzaReader 5, Solomanga 5, Iken 4, Keyoapp 4,
Loneseal 4, WPComics 3, Kemono 3, MCCMS 1), of which **223 are NSFW/18+** sources. The
catalog includes **NSFW / 18+ sources**; they are reported as NSFW by the server. Every
entry was verified end-to-end against the live site (listings, details, chapters, pages,
image download) — except HentaiHand and Mitaku, which are currently behind a Cloudflare
challenge from our network and kept at their last verified state (flagged below).

### Upstream refresh notes (2026-12-10 → 2026-12-17)

- Every published source was re-checked live against the new Keiyoushi tree.
- **New individual ports (7):** ZealPlane (cached JSON projects API), Fropi (cursor-paged
  API), YuriIsland (single `/api/library` catalogue), Thrive.moe (Next.js pages + search
  API), DeDe (vi), FapManga (vi), Huaka Comic (zh, cursor-paged BFF API).
  New theme: **ZinMangaArt** (6 verified sites; AJAX chapter list).
- Skipped with live evidence: CloudInsect (pages composed with Android Canvas text
  rendering), EchoManga (WebView/JS canvas reader), Seanime (local self-hosted server).
- Refresh highlights: Madara 112→113 (228 sites; +6 recovered, −5 dead, 3 upstream
  removed; `ajax_template` config, `data-mst-reader-src` images, `ajax_paginated` now
  fetched in parallel batches), GalleryAdults 62, MangaThemesia 65→61 (sites down),
  ZeistManga 25, MangaCatalog 15, Keyoapp 4, Gigaviewer 12→13, YiiManga 12, YiiMadara 12,
  UzayManga 7, Loneseal 4, Iken 4, Solomanga 5, Foolslide 7, Kemono 3, WPComics 3,
  PizzaReader 5, Masonry 6, MCCMS 1, Mangaverse 14. InitManga (0 verified) and a few dead
  sites were dropped this round.
- **MadaraDex stays removed** (Turnstile + WebView reader); **Manhuarm** remains blocked
  (Cloudflare + complex reader); **ComicIViewer** remains geo-blocked (unpublished);
  **HentaiHand** (38) is still Cloudflare-challenged — last-known-good kept; **Mitaku**
  (1) returned Cloudflare 403 during verification — last-known-good kept, flagged.

### Performance work (2026-12-17): faster search and loading

- **Search & listing TTL caches** (bounded per worker, 90 s, 32 entries) in every theme
  bundle and individual port — repeated searches and popular/latest pages now return in
  ~0–40 ms instead of 250–750 ms (e.g. MangaThemesia search 1760→104 ms for a cold-ish
  second pass, 0 ms warm; GalleryAdults search 388→0 ms; Keyoapp search 1432→0.02 ms;
  Mangapill search 256→10 ms).
- **Chapter & page list caches** (120 s, 32 entries): reopening a chapter or its page
  list no longer refetches (Madara pages 1.4 s→0 ms warm; ZeistManga pages 1020→0.05 ms;
  Kemono chapters 2002→0.5 ms).
- **Comick** now caches pagination cursors per worker: page 2+ costs one request instead
  of re-walking from page 1 (latest page 2: 1310→527 ms cold, 701→4 ms warm; search
  page 2: 1595→391 ms cold).
- **MangaDex** feed pages are fetched 4-at-a-time in parallel (order-preserving):
  763 chapters in ~896 ms cold, 19 ms warm.
- **Madara** parallel `ajax_paginated` chapter pages, detail-page HTML cache, archive
  page size 50, and immediate 4xx image failure (no pointless retries).
- Kept previous wins: larger listing pages (Madara 50, Atsumaru/QiScans/galleries 100),
  detail→chapters single request, and bounded transient image retries.

Both the **Android catalog/plugins** and the **iOS (Yakushi) catalog/dylibs** were
regenerated from the refreshed sources.

**Install in batches.** Every installed extension starts its own worker process inside
> the server. Installing hundreds of extensions at once can exhaust a phone's memory;
> install/test in batches of roughly 10–20 and remove/disable the ones you do not need.
> The app's **Sources** tab shows what is installed; the server restart prompt applies
> after each batch.

The Rust ports are ports of [Keiyoushi](https://github.com/keiyoushi/extensions-source) Tachiyomi extensions. Every published entry was exercised end-to-end against the live site before being published: popular/latest/search listings, manga details, chapter lists, page lists and a real image download, through the same plugin ABI the server uses. Sites change and break over time; if a source stops working, update its port or open an issue.

## Repository layout

```
.
├── android/extensions/
│   ├── index.json                 # catalog the Android app fetches
│   └── plugins/lib<name>.so       # prebuilt Android extensions
├── ios/extensions/
│   ├── index.json                 # catalog the iOS app fetches (same sources)
│   └── plugins/<name>.dylib       # prebuilt arm64 iOS extensions
├── tanoshi-extensions.json        # same catalog at the repo root (convenience)
├── sources/
│   ├── ported/<name>/             # Rust source of each individually ported extension
│   ├── multisrc/<theme>/          # one Rust crate per Keiyoushi multisrc theme
│   │   ├── sites.json             # embedded site/source config table
│   │   └── verified.json          # sites verified live (only these are published)
│   └── template/                  # skeleton crate for porting a new source
├── patches/                       # patches applied to the tanoshi-extensions workspace
├── tools/
│   ├── build_extension.sh         # build a source into plugins/lib<name>.so
│   ├── catalog-meta.json          # human catalog fields (single source of truth)
│   ├── make_ios_repo.py           # generate ios/extensions/ from built .dylibs
│   ├── multisrc.json              # multisrc theme → plugin → sites/verified mapping
│   └── update_catalog.py          # regenerate both catalogs from the plugins
└── LICENSE
```

The app accepts this repository as a GitHub link because it looks for
`android/extensions/index.json` (or `tanoshi-extensions.json`) on `main`/`master`.

## Catalog format (`android/extensions/index.json`)

```json
{
  "version": 1,
  "updated": "2026-11-17",
  "extensions": [
    {
      "name": "mangadex",
      "displayName": "MangaDex",
      "description": "MangaDex source for the Tanoshi mobile server.",
      "url": "https://raw.githubusercontent.com/spainclaro-debug/tanoshi-extension/main/android/extensions/plugins/libmangadex.so",
      "sha256": "<64 lowercase hex characters>",
      "size": 4461728,
      "ported": false
    }
  ]
}
```

- `name` must be `^[a-z0-9][a-z0-9_-]{0,63}$`; it is also the installed file name.
  Multi-source entries use the per-site key (e.g. `madara-fastestmanga-en`) while
  pointing at the shared theme binary; the installed name selects the site.
- `url` must be HTTPS and point at the exact `.so`.
- `sha256` is optional in the app but should always be set here; the app verifies it when present.
- `size` must be the exact byte size.

Do not edit the catalogs by hand. Edit `tools/catalog-meta.json` (display names,
descriptions) if needed, drop the rebuilt `.so` into `android/extensions/plugins/`,
then regenerate both catalogs with the hashes and sizes filled in:

```bash
python3 tools/update_catalog.py          # rewrite android/extensions/index.json and tanoshi-extensions.json
# (multisrc entries are generated from sources/multisrc/*/verified.json automatically)
python3 tools/update_catalog.py --check  # verify the catalogs match the plugins (CI/pre-commit)
```

### iOS catalog (`ios/extensions/index.json`)

Same document, with an extra `ios` object per entry. `url`/`sha256` keep
pointing at the Android build so older clients keep working:

```json
{
  "name": "mangadex",
  "displayName": "MangaDex",
  "url": "https://raw.githubusercontent.com/…/android/extensions/plugins/libmangadex.so",
  "sha256": "<android build sha256>",
  "size": 4461728,
  "ios": {
    "url": "https://raw.githubusercontent.com/spainclaro-debug/tanoshi-extension/main/ios/extensions/plugins/mangadex.dylib",
    "sha256": "<ios build sha256>",
    "size": 3580920
  }
}
```

Generate it after building the arm64 dylibs (one dylib per plugin, shared by all
of its multisrc entries):

```bash
python3 tools/make_ios_repo.py \
    --repo . --plugins /path/to/ios-plugins \
    --out ios/extensions
```

`--plugins` is a directory of `<plugin>.dylib` files (no `lib` prefix). The
script writes `ios/extensions/index.json`, copies the dylibs into
`ios/extensions/plugins/`, and keeps every entry whose Android URL maps to a
built plugin.

## Porting / building a new extension

The ported extensions in `sources/ported/` are the reference implementations. To add a source:

1. Copy `sources/template/` to `sources/ported/<your-source>/` and rename the crate; implement the `Extension` trait methods (see `sources/README.md` and the ported crates).
2. Build it for Android from the repository root (Termux on the phone, or a desktop with the Android NDK and the `aarch64-linux-android` Rust target):

   ```bash
   bash tools/build_extension.sh --crate sources/ported/<your-source>
   ```

   The script clones `luigi311/tanoshi-extensions`, applies `patches/`, builds a 16 KB-aligned plugin, strips it to `android/extensions/plugins/lib<name>.so`, and prints the SHA-256, size and catalog entry.
3. Add the extension to `tools/catalog-meta.json` (a `name` entry with `displayName`, `description`, `ported: true`), then run `python3 tools/update_catalog.py`.
4. Commit and push. In the app: **Sources → Refresh** (or re-add the repo) and install the new extension.

A plugin must be built against the **same `tanoshi-lib` version as the app's server** (0.38.0 for the 0.6/0.7 app line) and for `aarch64-linux-android`. Version mismatches are reported in the server logs and the extension is skipped.

## Updating an extension

Rebuild/replace the `.so` in `android/extensions/plugins/`, then run
`python3 tools/update_catalog.py` (it refreshes `sha256`/`size`), commit and push.
The app will show **Update available** on the next catalog refresh.

## Security / trust

Extensions are native code that runs inside the Tanoshi server process with the server's privileges. Only install extensions you trust. The app verifies the catalog's SHA-256 but cannot audit the code. This repository is maintained by [@spainclaro-debug](https://github.com/spainclaro-debug); third-party repositories can be added in the app at your own risk.

## Credits / license

The upstream Tanoshi extensions originate from [luigi311/tanoshi-extensions](https://github.com/luigi311/tanoshi-extensions). The Rust ports in `sources/ported/` are ports of [Keiyoushi](https://github.com/keiyoushi/extensions-source) Tachiyomi extensions, which are Apache-2.0 licensed; see each port's module header and [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md). This repository's own packaging and tooling are MIT licensed (see [`LICENSE`](LICENSE)).
