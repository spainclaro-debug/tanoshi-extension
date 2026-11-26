# Deprecated — not published

The MadaraDex site changed its reader after Keiyoushi 1.6.66: chapter images are
now gated behind a Cloudflare Turnstile + per-chapter claim challenge
(`data-mdx-chapter-claim`, `turnstile.js` / `image-protection.js`), and the old
`mdx_auth_refresh` endpoint answers "Legacy image authorization is unavailable."

Reading a chapter therefore requires executing a browser/WebView challenge with a
Turnstile token, which a headless Rust plugin cannot do. The source is kept for
reference only; it is excluded from the published catalog and skipped by
`tools/build_extension.sh` (any crate with a `DEPRECATED.md` is skipped).
