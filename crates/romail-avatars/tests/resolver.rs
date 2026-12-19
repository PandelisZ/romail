//! The production resolver against loopback mock servers (HTTP for
//! Gravatar / BIMI logos / icons / the Google photo, UDP for DNS): no real
//! network is touched.

use parking_lot::Mutex;
use romail_avatars::resolver::ResolverStats;
use romail_avatars::sources::{ContactsSource, Endpoints, ProfilePhotoSource};
use romail_avatars::{
    AvatarEvent, AvatarKey, AvatarResolver, AvatarShape, AvatarSlot, DefaultResolver,
    HeaderPicture, Lookup, ResolverOptions, Source, cache,
};
use romail_core::config::AvatarConfig;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, Instant};

fn png(rgba: [u8; 4], edge: u32) -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(edge, edge, image::Rgba(rgba));
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .unwrap();
    out
}

const LOGO: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect width="10" height="10" fill="#00ff00"/></svg>"##;

/// Status, body and headers of a mock route.
type Route = (u16, Vec<u8>, Vec<(String, String)>);

/// Responses by path; every request path is recorded.
struct MockHttp {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
    routes: Arc<Mutex<HashMap<String, Route>>>,
    delay: Arc<Mutex<Duration>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockHttp {
    fn start() -> MockHttp {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let routes: Arc<Mutex<HashMap<String, Route>>> = Arc::default();
        let delay = Arc::new(Mutex::new(Duration::ZERO));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = {
            let (seen, routes, delay, stop) =
                (seen.clone(), routes.clone(), delay.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let Ok(Some(request)) = server.recv_timeout(Duration::from_millis(20)) else {
                        continue;
                    };
                    let path = request.url().to_owned();
                    let inm = request
                        .headers()
                        .iter()
                        .find(|h| h.field.equiv("If-None-Match"))
                        .map(|h| h.value.to_string());
                    seen.lock().push(path.clone());
                    std::thread::sleep(*delay.lock());
                    let key = path.split('?').next().unwrap_or_default().to_owned();
                    let route = routes.lock().get(&key).cloned();
                    let response = match route {
                        Some((_, _, headers))
                            if inm.is_some()
                                && headers
                                    .iter()
                                    .any(|(n, v)| n == "ETag" && Some(v) == inm.as_ref()) =>
                        {
                            tiny_http::Response::from_data(Vec::new()).with_status_code(304)
                        }
                        Some((status, body, headers)) => {
                            let mut r =
                                tiny_http::Response::from_data(body).with_status_code(status);
                            for (n, v) in headers {
                                r = r.with_header(
                                    tiny_http::Header::from_bytes(n.as_bytes(), v.as_bytes())
                                        .unwrap(),
                                );
                            }
                            r
                        }
                        None => tiny_http::Response::from_data(Vec::new()).with_status_code(404),
                    };
                    let _ = request.respond(response);
                }
            })
        };
        MockHttp {
            port,
            seen,
            routes,
            delay,
            stop,
            handle: Some(handle),
        }
    }

    fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn route(&self, path: &str, status: u16, body: Vec<u8>, headers: &[(&str, &str)]) {
        self.routes.lock().insert(
            path.to_owned(),
            (
                status,
                body,
                headers
                    .iter()
                    .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
                    .collect(),
            ),
        );
    }

    fn requests(&self) -> Vec<String> {
        self.seen.lock().clone()
    }
}

impl Drop for MockHttp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// A UDP DNS server answering TXT queries from a table.
struct MockDns {
    addr: String,
    queries: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockDns {
    fn start(records: HashMap<String, String>) -> MockDns {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let addr = socket.local_addr().unwrap().to_string();
        let queries = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = {
            let (queries, stop) = (queries.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut buf = [0u8; 512];
                while !stop.load(Ordering::Relaxed) {
                    let Ok((n, from)) = socket.recv_from(&mut buf) else {
                        continue;
                    };
                    let q = &buf[..n];
                    // Decode the question name.
                    let mut name = Vec::new();
                    let mut i = 12;
                    while i < n && q[i] != 0 {
                        let len = q[i] as usize;
                        name.push(String::from_utf8_lossy(&q[i + 1..i + 1 + len]).into_owned());
                        i += 1 + len;
                    }
                    let name = name.join(".");
                    queries.lock().push(name.clone());
                    let answer = match records.get(&name) {
                        Some(txt) => romail_avatars::dns::build_txt_answer(q, &[txt], 0),
                        None => romail_avatars::dns::build_txt_answer(q, &[], 3),
                    };
                    let _ = socket.send_to(&answer, from);
                }
            })
        };
        MockDns {
            addr,
            queries,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockDns {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct Clock(Arc<AtomicI64>);

impl Clock {
    fn new() -> Clock {
        Clock(Arc::new(AtomicI64::new(1_800_000_000)))
    }
    fn advance(&self, secs: i64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }
    fn get(&self) -> romail_avatars::resolver::Clock {
        let c = self.0.clone();
        Arc::new(move || c.load(Ordering::SeqCst))
    }
}

/// Every test has a DNS server (empty unless records are given): the
/// system resolver is never asked.
fn options(http: &MockHttp, dns: &MockDns, clock: &Clock) -> ResolverOptions {
    ResolverOptions {
        endpoints: Endpoints {
            gravatar: format!("{}/avatar/", http.base()),
            dns_override: Some(dns.addr.clone()),
            icon_template: Some(format!("{}/icons/{{domain}}.png", http.base())),
            allow_loopback_http: true,
        },
        contacts: None,
        profile_photos: None,
        clock: clock.get(),
        min_request_interval: Duration::ZERO,
        ..ResolverOptions::default()
    }
}

fn gravatar_path(email: &str) -> String {
    format!("/avatar/{}", romail_avatars::sources::gravatar_hash(email))
}

/// Wait until `lookup` stops answering `Pending`.
fn settle(r: &DefaultResolver, key: &AvatarKey, slot: AvatarSlot) -> Lookup {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let answer = r.lookup(key, slot);
        if answer != Lookup::Pending {
            return answer;
        }
        assert!(Instant::now() < deadline, "lookup never settled");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn stat(c: &std::sync::atomic::AtomicU64) -> u64 {
    ResolverStats::get(c)
}

#[test]
fn render_path_never_waits_and_late_pictures_arrive_by_event() {
    let http = MockHttp::start();
    let dns = MockDns::start(HashMap::new());
    let clock = Clock::new();
    let ada = "ada@person.example";
    http.route(&gravatar_path(ada), 200, png([255, 0, 0, 255], 300), &[]);
    // A slow server: the render path must not notice.
    *http.delay.lock() = Duration::from_millis(300);
    let dir = tempfile::tempdir().unwrap();
    let r = DefaultResolver::with_options(
        dir.path(),
        AvatarConfig::default(),
        options(&http, &dns, &clock),
    )
    .unwrap();
    let events = r.subscribe();
    let key = AvatarKey::for_email(ada);

    let started = Instant::now();
    for _ in 0..1000 {
        assert_eq!(r.lookup(&key, AvatarSlot::ListRow), Lookup::Pending);
    }
    let per_lookup = started.elapsed() / 1000;
    assert!(
        per_lookup < Duration::from_micros(200),
        "lookup is memory-only: {per_lookup:?}"
    );
    // Deduplicated: one job, one request.
    assert_eq!(stat(&r.stats().queued), 1);

    let event = loop {
        match events.try_recv() {
            Ok(e) => break e,
            Err(_) => std::thread::sleep(Duration::from_millis(5)),
        }
    };
    assert_eq!(event, AvatarEvent::Resolved { key: key.clone() });
    let Lookup::Found(bitmap) = r.lookup(&key, AvatarSlot::ListRow) else {
        panic!("picture expected");
    };
    assert_eq!((bitmap.width, bitmap.height), (56, 56));
    assert_eq!(bitmap.source, Source::Gravatar);
    assert_eq!(bitmap.shape, AvatarShape::Circle);
    // Straight-alpha BGRA red.
    let mid = ((28 * 56 + 28) * 4) as usize;
    assert_eq!(&bitmap.bgra[mid..mid + 4], &[0, 0, 255, 255]);
    // The common render-path case: a memory hit.
    let started = Instant::now();
    for _ in 0..1000 {
        assert!(matches!(
            r.lookup(&key, AvatarSlot::ListRow),
            Lookup::Found(_)
        ));
    }
    let per_hit = started.elapsed() / 1000;
    assert!(
        per_hit < Duration::from_micros(200),
        "a hit is memory-only: {per_hit:?}"
    );
    eprintln!("lookup on the render path: miss (queued) {per_lookup:?}, hit {per_hit:?}");
    // Only the hash went to the server.
    let requests = http.requests();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].contains("ada"), "{requests:?}");
    assert!(requests[0].contains("d=404"));
    r.shutdown();
}

#[test]
fn misses_are_cached_in_memory_and_on_disk_and_expire() {
    let http = MockHttp::start();
    let dns = MockDns::start(HashMap::new());
    let clock = Clock::new();
    let dir = tempfile::tempdir().unwrap();
    let key = AvatarKey::for_email("nobody@person.example");
    {
        let r = DefaultResolver::with_options(
            dir.path(),
            AvatarConfig::default(),
            options(&http, &dns, &clock),
        )
        .unwrap();
        assert_eq!(settle(&r, &key, AvatarSlot::ListRow), Lookup::None);
        // Gravatar (404) and then BIMI DNS — no DNS server configured
        // here, so only the HTTP request is visible.
        let after_first = http.requests().len();
        assert_eq!(after_first, 1);
        // Other slots, repeat lookups: no new requests this session.
        for slot in AvatarSlot::ALL {
            assert_eq!(settle(&r, &key, slot), Lookup::None);
        }
        assert_eq!(http.requests().len(), after_first);
        r.shutdown();
    }
    {
        // Next launch: the miss comes from disk.
        let r = DefaultResolver::with_options(
            dir.path(),
            AvatarConfig::default(),
            options(&http, &dns, &clock),
        )
        .unwrap();
        assert_eq!(settle(&r, &key, AvatarSlot::ReaderHeader), Lookup::None);
        assert_eq!(http.requests().len(), 1);
        assert_eq!(stat(&r.stats().remote_lookups), 0);
        r.shutdown();
    }
    clock.advance(cache::MISS_TTL_SECS + 1);
    {
        // After a week the address is asked about again.
        let r = DefaultResolver::with_options(
            dir.path(),
            AvatarConfig::default(),
            options(&http, &dns, &clock),
        )
        .unwrap();
        assert_eq!(settle(&r, &key, AvatarSlot::ReaderHeader), Lookup::None);
        assert_eq!(http.requests().len(), 2);
        r.shutdown();
    }
}

#[test]
fn hits_persist_and_are_served_stale_while_revalidating() {
    let http = MockHttp::start();
    let dns = MockDns::start(HashMap::new());
    let clock = Clock::new();
    let dir = tempfile::tempdir().unwrap();
    let grace = "grace@person.example";
    http.route(
        &gravatar_path(grace),
        200,
        png([0, 0, 255, 255], 120),
        &[("ETag", "\"v1\""), ("Cache-Control", "max-age=60")],
    );
    let key = AvatarKey::for_email(grace);
    {
        let r = DefaultResolver::with_options(
            dir.path(),
            AvatarConfig::default(),
            options(&http, &dns, &clock),
        )
        .unwrap();
        assert!(matches!(
            settle(&r, &key, AvatarSlot::Chip),
            Lookup::Found(_)
        ));
        r.shutdown();
    }
    assert_eq!(http.requests().len(), 1);
    {
        // Cold start: served from disk, no network, every slot.
        let r = DefaultResolver::with_options(
            dir.path(),
            AvatarConfig::default(),
            options(&http, &dns, &clock),
        )
        .unwrap();
        for slot in AvatarSlot::ALL {
            let Lookup::Found(b) = settle(&r, &key, slot) else {
                panic!("cached picture expected for {slot:?}");
            };
            assert_eq!(b.width, slot.pixels());
        }
        assert_eq!(http.requests().len(), 1, "nothing fetched for a fresh hit");
        assert!(stat(&r.stats().disk_loads) >= 1);
        r.shutdown();
    }
    // Weeks later: still drawn at once, refreshed in the background with a
    // conditional request (304 → kept).
    clock.advance(cache::HIT_TTL_SECS + 10);
    {
        let r = DefaultResolver::with_options(
            dir.path(),
            AvatarConfig::default(),
            options(&http, &dns, &clock),
        )
        .unwrap();
        assert!(matches!(
            settle(&r, &key, AvatarSlot::Chip),
            Lookup::Found(_)
        ));
        let deadline = Instant::now() + Duration::from_secs(5);
        while http.requests().len() < 2 {
            assert!(Instant::now() < deadline, "revalidation expected");
            std::thread::sleep(Duration::from_millis(5));
        }
        // Still the picture after the 304.
        std::thread::sleep(Duration::from_millis(50));
        assert!(matches!(r.lookup(&key, AvatarSlot::Chip), Lookup::Found(_)));
        r.shutdown();
    }
    {
        // The 304 extended the entry: no request on the next launch.
        let r = DefaultResolver::with_options(
            dir.path(),
            AvatarConfig::default(),
            options(&http, &dns, &clock),
        )
        .unwrap();
        assert!(matches!(
            settle(&r, &key, AvatarSlot::Chip),
            Lookup::Found(_)
        ));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(http.requests().len(), 2);
        r.shutdown();
    }
}

#[test]
fn organisations_are_batched_per_domain_through_bimi_and_icons() {
    let http = MockHttp::start();
    let clock = Clock::new();
    let mut records = HashMap::new();
    records.insert(
        "default._bimi.brand.example".to_owned(),
        format!("v=BIMI1; l={}/bimi/logo.svg; a=", http.base()),
    );
    let dns = MockDns::start(records);
    http.route(
        "/bimi/logo.svg",
        200,
        LOGO.as_bytes().to_vec(),
        &[("Content-Type", "image/svg+xml")],
    );
    http.route(
        "/icons/iconic.example.png",
        200,
        png([10, 20, 30, 255], 180),
        &[("Content-Type", "image/png")],
    );
    let dir = tempfile::tempdir().unwrap();
    let r = DefaultResolver::with_options(
        dir.path(),
        AvatarConfig::default(),
        options(&http, &dns, &clock),
    )
    .unwrap();
    let senders = [
        "news@brand.example",
        "noreply@brand.example",
        "billing@brand.example",
        "alerts@mail.brand.example",
        "support@brand.example",
    ];
    let keys: Vec<AvatarKey> = senders.iter().map(|s| AvatarKey::for_email(s)).collect();
    r.prefetch(&keys);
    for key in &keys {
        let Lookup::Found(b) = settle(&r, key, AvatarSlot::ListRow) else {
            panic!("BIMI logo expected for {}", key.email);
        };
        assert_eq!(b.source, Source::BimiDns);
        assert_eq!(b.shape, AvatarShape::RoundedSquare);
    }
    // One logo download for five senders; DNS for brand.example once (the
    // subdomain sender adds its own name, then falls back to the cached
    // organisation domain).
    let logo_fetches = http
        .requests()
        .iter()
        .filter(|p| p.contains("/bimi/"))
        .count();
    assert_eq!(logo_fetches, 1, "{:?}", http.requests());
    let queries = dns.queries.lock().clone();
    let brand = queries
        .iter()
        .filter(|q| *q == "default._bimi.brand.example")
        .count();
    assert_eq!(brand, 1, "{queries:?}");

    // An organisation without BIMI: Gravatar (404), then the domain icon.
    let iconic = AvatarKey::for_email("noreply@iconic.example");
    let Lookup::Found(b) = settle(&r, &iconic, AvatarSlot::ListRow) else {
        panic!("domain icon expected");
    };
    assert_eq!(b.source, Source::DomainIcon);
    // A person at a consumer domain is never looked up by domain.
    let person = AvatarKey::for_email("someone@gmail.com");
    assert_eq!(settle(&r, &person, AvatarSlot::ListRow), Lookup::None);
    assert!(
        !dns.queries.lock().iter().any(|q| q.contains("gmail")),
        "consumer domains never go to DNS"
    );
    assert!(!http.requests().iter().any(|p| p.contains("gmail")));
    r.shutdown();
}

#[test]
fn remote_lookups_off_means_no_network_at_all() {
    let http = MockHttp::start();
    let dns = MockDns::start(HashMap::new());
    let clock = Clock::new();
    let dir = tempfile::tempdir().unwrap();
    let ada = "ada@person.example";
    http.route(&gravatar_path(ada), 200, png([1, 2, 3, 255], 64), &[]);
    let off = AvatarConfig {
        remote_lookups: false,
        ..AvatarConfig::default()
    };
    let r = DefaultResolver::with_options(dir.path(), off.clone(), options(&http, &dns, &clock))
        .unwrap();
    let key = AvatarKey::for_email(ada);
    assert_eq!(settle(&r, &key, AvatarSlot::ListRow), Lookup::None);
    assert!(http.requests().is_empty());
    // Turning them on invalidates and looks again (the "off" miss is not
    // final).
    let events = r.subscribe();
    r.set_config(AvatarConfig::default());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(AvatarEvent::Invalidated) = events.try_recv() {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(
        settle(&r, &key, AvatarSlot::ListRow),
        Lookup::Found(_)
    ));
    assert_eq!(http.requests().len(), 1);
    // And off again: the cached remote picture is no longer shown, nothing
    // is fetched.
    r.set_config(off);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(settle(&r, &key, AvatarSlot::ListRow), Lookup::None);
    assert_eq!(http.requests().len(), 1);
    r.shutdown();
}

#[test]
fn header_pictures_user_choice_and_contacts_come_before_the_network() {
    struct FakeContacts;
    impl ContactsSource for FakeContacts {
        fn picture(&self, email: &str) -> romail_core::Result<Option<Vec<u8>>> {
            Ok((email == "friend@person.example").then(|| png([0, 255, 0, 255], 100)))
        }
        fn me_picture(&self) -> romail_core::Result<Option<Vec<u8>>> {
            Ok(Some(png([9, 9, 9, 255], 100)))
        }
    }
    let http = MockHttp::start();
    let dns = MockDns::start(HashMap::new());
    let clock = Clock::new();
    let dir = tempfile::tempdir().unwrap();
    let mut opts = options(&http, &dns, &clock);
    opts.contacts = Some(Arc::new(FakeContacts));
    let r = DefaultResolver::with_options(dir.path(), AvatarConfig::default(), opts).unwrap();

    // Contacts.
    let friend = AvatarKey::for_email("friend@person.example");
    let Lookup::Found(b) = settle(&r, &friend, AvatarSlot::Contact) else {
        panic!("contacts picture expected");
    };
    assert_eq!(b.source, Source::Contacts);

    // A Face header (already authenticated by the caller) beats Contacts.
    let face_png = png([200, 100, 0, 255], 48);
    r.offer_header_picture(
        "friend@person.example",
        HeaderPicture {
            source: Source::Face,
            bytes: face_png,
        },
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Lookup::Found(b) = r.lookup(&friend, AvatarSlot::Contact)
            && b.source == Source::Face
        {
            break;
        }
        assert!(Instant::now() < deadline, "header picture expected");
        std::thread::sleep(Duration::from_millis(5));
    }

    // The user's own account without a profile-photo source: the "me" card.
    r.set_own_accounts(vec!["Me@Person.example".into()]);
    let me = AvatarKey::for_email("me@person.example");
    std::thread::sleep(Duration::from_millis(20));
    let Lookup::Found(b) = settle(&r, &me, AvatarSlot::ListRow) else {
        panic!("me card expected");
    };
    assert_eq!(b.source, Source::Contacts);

    // A chosen picture wins over everything and survives a cache clear.
    r.set_user_picture("me@person.example", Some(&png([1, 1, 200, 255], 400)))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Lookup::Found(b) = r.lookup(&me, AvatarSlot::ListRow)
            && b.source == Source::UserChosen
        {
            break;
        }
        assert!(Instant::now() < deadline, "chosen picture expected");
        std::thread::sleep(Duration::from_millis(5));
    }
    r.clear().unwrap();
    let Lookup::Found(b) = settle(&r, &me, AvatarSlot::ListRow) else {
        panic!("chosen picture survives clear");
    };
    assert_eq!(b.source, Source::UserChosen);
    assert!(
        r.set_user_picture("me@person.example", Some(b"not an image"))
            .is_err()
    );
    assert!(
        http.requests()
            .iter()
            .all(|p| !p.contains(&romail_avatars::sources::gravatar_hash(
                "friend@person.example"
            )))
    );
    r.shutdown();
}

#[test]
fn own_google_profile_photo_comes_from_the_profile_source() {
    struct Photos(String);
    impl ProfilePhotoSource for Photos {
        fn photo_url(&self, email: &str) -> romail_core::Result<Option<String>> {
            Ok((email == "me@gmail.com").then(|| self.0.clone()))
        }
    }
    let http = MockHttp::start();
    let dns = MockDns::start(HashMap::new());
    http.route("/photo/me", 200, png([50, 60, 70, 255], 96), &[]);
    let clock = Clock::new();
    let dir = tempfile::tempdir().unwrap();
    let mut opts = options(&http, &dns, &clock);
    opts.profile_photos = Some(Arc::new(Photos(format!("{}/photo/me", http.base()))));
    let r = DefaultResolver::with_options(dir.path(), AvatarConfig::default(), opts).unwrap();
    r.set_own_accounts(vec!["me@gmail.com".into()]);
    std::thread::sleep(Duration::from_millis(20));
    let Lookup::Found(b) = settle(
        &r,
        &AvatarKey::for_email("me@gmail.com"),
        AvatarSlot::ListRow,
    ) else {
        panic!("profile photo expected");
    };
    assert_eq!(b.source, Source::GoogleProfile);
    assert_eq!(http.requests(), vec!["/photo/me".to_owned()]);
    r.shutdown();
}

#[test]
fn offline_failures_are_not_cached_on_disk() {
    let clock = Clock::new();
    let dir = tempfile::tempdir().unwrap();
    // A port nobody listens on.
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let opts = ResolverOptions {
        endpoints: Endpoints {
            gravatar: format!("http://127.0.0.1:{closed}/avatar/"),
            dns_override: None,
            icon_template: None,
            allow_loopback_http: true,
        },
        clock: clock.get(),
        min_request_interval: Duration::ZERO,
        offline_retry: Duration::from_millis(100),
        ..ResolverOptions::default()
    };
    let key = AvatarKey::for_email("ada@gmail.com");
    let r =
        DefaultResolver::with_options(dir.path(), AvatarConfig::default(), opts.clone()).unwrap();
    assert_eq!(settle(&r, &key, AvatarSlot::ListRow), Lookup::None);
    let first = stat(&r.stats().remote_lookups);
    assert_eq!(first, 1);
    // Forgotten after the retry delay: asked again.
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(settle(&r, &key, AvatarSlot::ListRow), Lookup::None);
    assert_eq!(stat(&r.stats().remote_lookups), 2);
    r.shutdown();
    // Nothing on disk: the next launch asks again too.
    let r = DefaultResolver::with_options(dir.path(), AvatarConfig::default(), opts).unwrap();
    assert_eq!(settle(&r, &key, AvatarSlot::ListRow), Lookup::None);
    assert_eq!(stat(&r.stats().remote_lookups), 1);
    r.shutdown();
}

#[test]
fn the_fetcher_is_rate_limited() {
    let http = MockHttp::start();
    let dns = MockDns::start(HashMap::new());
    let clock = Clock::new();
    let dir = tempfile::tempdir().unwrap();
    let mut opts = options(&http, &dns, &clock);
    opts.min_request_interval = Duration::from_millis(60);
    let r = DefaultResolver::with_options(dir.path(), AvatarConfig::default(), opts).unwrap();
    let keys: Vec<AvatarKey> = (0..5)
        .map(|i| AvatarKey::for_email(&format!("p{i}@gmail.com")))
        .collect();
    let started = Instant::now();
    r.prefetch(&keys);
    for key in &keys {
        settle(&r, key, AvatarSlot::ListRow);
    }
    assert_eq!(http.requests().len(), 5);
    assert!(
        started.elapsed() >= Duration::from_millis(240),
        "five requests at ≥ 60 ms apart: {:?}",
        started.elapsed()
    );
    r.shutdown();
}

#[test]
fn opening_is_instant_and_does_no_io_on_the_caller() {
    let clock = Clock::new();
    let http = MockHttp::start();
    let dns = MockDns::start(HashMap::new());
    // A cache dir that does not exist yet: created on the resolver thread.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("avatars");
    let started = Instant::now();
    let r =
        DefaultResolver::with_options(&path, AvatarConfig::default(), options(&http, &dns, &clock))
            .unwrap();
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_millis(20), "open took {elapsed:?}");
    eprintln!("DefaultResolver::with_options on the caller: {elapsed:?}");
    assert_eq!(
        settle(&r, &AvatarKey::for_email("x@gmail.com"), AvatarSlot::Chip),
        Lookup::None
    );
    assert!(path.join("index.db").exists());
    // Not an address: nothing queued at all.
    assert_eq!(
        r.lookup(&AvatarKey::for_email("Ada Lovelace"), AvatarSlot::Chip),
        Lookup::None
    );
    r.shutdown();
}
