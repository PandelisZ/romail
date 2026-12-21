# rumomail-avatars

Real profile pictures for RumoMail (round 4, owner avatars; contract
ARCHITECTURE.md section 21.4, user requirement UI_GUIDE.md section 0).

## Sources and order

| # | Source | Where | Network |
|---|---|---|---|
| 1 | A picture the user chose for one of their accounts | `set_user_picture`, kept in `own/`, never evicted | no |
| 2 | `BIMI-Indicator` header (receiver's validated logo, SVG) | `headers::picture_from_headers` → `offer_header_picture` | no |
| 3 | `Face` header (≤ 966-byte PNG) | same | no |
| 4 | macOS Contacts card thumbnail; the "me" card for the user's own app-password accounts | `contacts::SystemContacts` | no |
| 5 | The user's own Google profile photo (OAuth userinfo `picture`) | `sources::ProfilePhotoSource` (integrator) | yes |
| 6 | Gravatar (`sha256(address)`, `d=404`) | fetcher | yes |
| 7 | BIMI over DNS (`default._bimi.<domain>` TXT → HTTPS SVG), then the organisational domain | fetcher | yes |
| 8 | The organisation's icon (`apple-touch-icon.png`, `favicon.ico`), organisational senders only | fetcher | yes |

Remote sources (5–8) run only while `[avatars] remote_lookups` is on (the
default, by the user's decision); turning it off stops all lookups and hides
cached remote pictures without deleting them. People are looked up as
Gravatar → BIMI; organisational senders (`no-reply@`, `news@`, … at a
non-consumer domain) as BIMI → Gravatar → icon. Consumer mail domains are
never looked up by domain. There is no documented, unauthenticated way to
fetch another person's Google profile photo, so none is attempted.

Header pictures are trusted only when the **topmost**
`Authentication-Results` (the receiving server's) says `dmarc=pass` for the
From domain, and `bimi=pass` for `BIMI-Indicator`.

## Performance

* `lookup` (called from `render`) only locks the in-memory LRU: no disk,
  decoding or network. Measured (`tests/resolver.rs`, release, fetcher
  blocked on a 300 ms server): 43–112 ns for a miss (queued once), 12–60 ns
  for a hit; the test bound is 200 µs.
* `DefaultResolver::with_options` starts two threads and returns; the disk
  cache is opened on the resolver thread, so cold start does not wait:
  20–42 µs on the caller (release; test bound 20 ms, no files touched on
  the caller).
* Frames (`crates/rumomail-app/tests/avatars.rs`, 60 avatars with names):
  release, real Metal + CoreText: scene build (the UI thread's part of a
  scroll frame) 179–207 µs with pictures vs 170–193 µs with initials; GPU
  render + readback 1.71–1.98 ms vs 1.85–2.13 ms. Test platform, release:
  166 µs vs 158 µs. Debug builds show the same picture (2.2–3.1 ms either
  way). Budget per frame: 8.3 ms. Each texture is made once and reused; a
  late picture re-renders only the views that drew that address, in the
  same box (no relayout).
* One fetcher thread, paced (200 ms between requests by default), dedupes
  per address, batches per domain (fifty senders at one company: one DNS
  query, one logo download).
* Disk cache (`Paths::avatar_cache_dir()`): SQLite index + one
  straight-alpha BGRA master (144 px) and one file per slot size, so a
  cached picture is a file read, never a decode. Hits fresh 3 weeks (up to
  60 days by `max-age`) and served stale-while-revalidate with
  `If-None-Match`; misses 7 days; failures 24 h; offline failures are not
  written at all and retried after 15 minutes. LRU-evicted above 50 MB.
* Memory: decoded bitmaps ≤ 16 MB (resolver) + ≤ 768 GPU textures (app).

## Safety

* Every image goes through `decode` (byte, dimension and allocation caps,
  panics contained). SVG: no entities, no external or embedded images, no
  fonts, scripts never run; rasterised locally with resvg.
* HTTPS only, no cookies (ureq without its cookie jar), no referer, neutral
  User-Agent, ≤ 3 redirects, bodies capped, and hosts resolving to
  private / loopback / link-local addresses are refused on every hop.
* Contacts is touched only inside a bundle whose Info.plist has
  `NSContactsUsageDescription` (otherwise macOS kills the process); the
  system prompt appears at most once.

## Wiring (integrator)

```rust
// start-up, off the first frame's path:
let resolver = rumomail_avatars::DefaultResolver::with_options(
    &paths.avatar_cache_dir(),
    config.avatars.clone(),
    rumomail_avatars::ResolverOptions::production(Some(profile_photos)),
)?;
resolver.set_own_accounts(own_addresses);
rumomail_app::ui::components::avatar::install(cx, Arc::new(resolver));
// --demo / tests: rumomail_avatars::fake::demo_resolver(&addresses, Some(delay))
```

Call sites pass the address: `Avatar::new(name).email(address)`. An
avatar with `.color(account_colour)` (the account switcher) keeps that
colour as a ring around a picture, so accounts stay identifiable by colour.

## Seeing it

`crates/rumomail-app/tests/avatars.rs` has a second suite that draws through
GPUI's real Metal renderer and CoreText (the `screenshot` feature turns the
headless renderer on). It checks pixels (faces are circles, logos rounded
squares on a tile, the account ring, a fetched picture on screen and again
after a restart with no request) and writes a gallery of every slot in
both themes when `RUMOMAIL_AVATAR_SHOTS` names a folder:

```sh
RUMOMAIL_AVATAR_SHOTS=/tmp/avatars \
  cargo test -p rumomail-app --features screenshot --test avatars -- --nocapture
```
