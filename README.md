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

The catalog currently contains **449 installable entries** against the
Keiyoushi index of **2026-12-10**: 27 individual/upstream extensions (Asura Scans,
Web Fandom, TopManga, El Shonen Semanal and the adult gallery ports) and **422 verified
theme sources** (Madara 112, MangaThemesia 65, GalleryAdults 62, HentaiHand 38,
ZeistManga 26, MangaCatalog 16, Mangaverse 14, Gigaviewer 12, YiiMadara 12, Yiimanga 12,
Masonry 7, Foolslide 7, UzayManga 7, PizzaReader 5, Iken 5, Solomanga 5, Keyoapp 4,
WPComics 4, Loneseal 4, Kemono 3, MCCMS 1, InitManga 1), of which **222 are NSFW/18+**
sources. The catalog includes **NSFW / 18+ sources**; they are reported as NSFW by the
server. Only sites that were verified end-to-end against the live site (listings,
details, chapters, pages, image download) are listed.

### Upstream refresh notes (2026-12-04 → 2026-12-10)

- Every published source was re-run live against the new Keiyoushi tree; sites that died
  or changed were dropped rather than shipped broken.
- **New individual ports:** Web Fandom (ru, DRF API), TopManga (en, app API with
  `X-App-Install` header), El Shonen Semanal (es, embedded catalogue JSON). **New theme
  families:** Loneseal (4 sources, incl. live tile-descrambling for Dream Teams),
  Iken (5) and Solomanga (5). UzayManga recovered from 1→7 verified sites after its CDN
  migration, Yiimanga 10→12, Foolslide 6→7, WPComics 3→4, Kemono 2→3 (Pawchive added with
  its own DTO shape), MangaCatalog 15→16 (readberserk.com is back), ZeistManga 24→26.
- MangaRead/Mangasushi bumped to upstream v0.6.66 (build.gradle-only change), and the gallery
  ports gained a 1-entry detail-page cache (detail→chapters→pages now 1 request
  instead of 3), and Madara gained `AdminAjaxGetChapters` support plus per-site `Cookie`
  headers for sites that gate markup behind a preference.
- Some bundles shrank because sites are currently down: Madara 113→112 (upstream removed
  5 sources; +8 recovered, −9 dead), MangaThemesia 70→65 (8 sites down, several on a
  shared Cloudflare-522 outage; +3 recovered), InitManga 2→1 (page-image gate changed),
  PizzaReader 6→5 (domains moved).
- **MadaraDex stays removed** (reader needs a Cloudflare Turnstile + WebView challenge).
- **HentaiHand** still answers a site-wide Cloudflare challenge from our network; its
  last-known-good 38 entries are retained for re-verification when the challenge lifts.
  **Manhuarm** remains blocked (both mirrors Cloudflare-challenged; complex reader).
  ComicIViewer remains implemented but unpublished (all sites geo-block non-Japanese
  networks).

### Performance work (carried across refreshes)

- larger listing pages where the source supports it (Madara 25→50 cards, Atsumaru
  40→100, QiScans 20→100, Everia.club/CosplayTele/Photos18 20→100), cutting requests
  per page;
- bounded per-worker caches for detail/series pages and API bootstrap data — roughly
  half the series requests per manga open in the theme bundles, and 3→1 detail-page
  requests in the gallery ports;
- bounded, transient-only image retry with backoff, which also recovered several flaky
  CDN sources.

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
