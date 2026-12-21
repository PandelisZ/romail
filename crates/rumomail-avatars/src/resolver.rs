//! The production resolver.
//!
//! Threads (both started by [`DefaultResolver::open`], which itself does no
//! I/O, so cold start never waits on avatars):
//!
//! * **resolver** (`rumomail-avatars`): owns the disk cache (opened on the
//!   thread), Contacts, header pictures, user-chosen pictures and all
//!   decoding of cached bitmaps. Lookups from `render` are served first;
//!   prefetches and stale-while-revalidate refreshes wait behind them.
//! * **fetcher** (`rumomail-avatars-net`): the one network client. Requests
//!   are deduplicated per address, grouped per domain (a domain's BIMI
//!   record and icon are looked up once and shared by every sender there),
//!   paced to [`ResolverOptions::min_request_interval`], and decoded on this
//!   thread before the result goes back to the resolver thread.
//!
//! [`DefaultResolver::lookup`] only locks the in-memory LRU and the queued
//! set (both `O(1)`, no allocation on a hit or a repeat miss): nothing is
//! read from disk, decoded or fetched on the render path.

use crate::cache::{self, DiskCache, Entry, MASTER_PX, MemoryCache};
use crate::decode::{self, Alpha, DecodeLimits, Decoded};
use crate::headers::HeaderPicture;
use crate::net::Client;
use crate::sources::{self, ContactsSource, Endpoints, ProfilePhotoSource, RemoteStep, Source};
use crate::{
    AvatarBitmap, AvatarEvent, AvatarKey, AvatarResolver, AvatarShape, AvatarSlot, Lookup,
    plausible_email,
};
use parking_lot::Mutex;
use rumomail_core::config::AvatarConfig;
use rumomail_core::{Error, Result};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Wall clock in Unix seconds (overridable in tests).
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or_default()
    })
}

/// How the resolver is built. `Default` is production.
#[derive(Clone)]
pub struct ResolverOptions {
    pub endpoints: Endpoints,
    /// `None` = no Contacts source; production passes
    /// [`crate::contacts::SystemContacts`] (see [`ResolverOptions::production`]).
    pub contacts: Option<Arc<dyn ContactsSource>>,
    /// The user's own Google profile photo URL (integrator, over
    /// `rumomail-gmail` userinfo).
    pub profile_photos: Option<Arc<dyn ProfilePhotoSource>>,
    pub clock: Clock,
    /// Pause between two network requests (DNS or HTTP).
    pub min_request_interval: Duration,
    pub memory_budget: usize,
    pub disk_budget: u64,
    /// How long an address whose lookup failed because the network was
    /// unreachable stays "no picture" before it is tried again.
    pub offline_retry: Duration,
}

impl Default for ResolverOptions {
    fn default() -> Self {
        ResolverOptions {
            endpoints: Endpoints::default(),
            contacts: None,
            profile_photos: None,
            clock: system_clock(),
            min_request_interval: Duration::from_millis(200),
            memory_budget: cache::MEMORY_BUDGET_BYTES,
            disk_budget: cache::DISK_BUDGET_BYTES,
            offline_retry: Duration::from_secs(15 * 60),
        }
    }
}

impl ResolverOptions {
    /// Production: system Contacts and the real endpoints.
    pub fn production(profile_photos: Option<Arc<dyn ProfilePhotoSource>>) -> ResolverOptions {
        ResolverOptions {
            contacts: Some(Arc::new(crate::contacts::SystemContacts::new())),
            profile_photos,
            ..ResolverOptions::default()
        }
    }
}

/// Counters for tests and the perf report.
#[derive(Debug, Default)]
pub struct ResolverStats {
    /// `lookup` calls.
    pub lookups: AtomicU64,
    /// Jobs sent to the resolver thread.
    pub queued: AtomicU64,
    /// Bitmaps loaded from the disk cache.
    pub disk_loads: AtomicU64,
    /// Network requests made (DNS + HTTP).
    pub network_requests: AtomicU64,
    /// Remote lookups started (one per address, however many requests).
    pub remote_lookups: AtomicU64,
}

impl ResolverStats {
    pub fn get(counter: &AtomicU64) -> u64 {
        counter.load(Ordering::Relaxed)
    }
}

struct Shared {
    memory: Mutex<MemoryCache>,
    /// Address → bitmask of slots queued (dedupes repeat lookups).
    queued: Mutex<HashMap<String, u8>>,
    config: Mutex<AvatarConfig>,
    events: (
        async_channel::Sender<AvatarEvent>,
        async_channel::Receiver<AvatarEvent>,
    ),
    stats: ResolverStats,
}

fn slot_bit(slot: AvatarSlot) -> u8 {
    1 << AvatarSlot::ALL
        .iter()
        .position(|s| *s == slot)
        .unwrap_or_default()
}

enum Job {
    Resolve {
        key: AvatarKey,
        slot: AvatarSlot,
        background: bool,
    },
    Config(AvatarConfig),
    Clear(mpsc::Sender<Result<()>>),
    OwnAccounts(Vec<String>),
    UserPicture {
        email: String,
        master: Option<Decoded>,
        done: mpsc::Sender<Result<()>>,
    },
    Header {
        email: String,
        picture: HeaderPicture,
    },
    Net(NetResult),
    Shutdown,
}

/// The production resolver (see the module docs).
pub struct DefaultResolver {
    shared: Arc<Shared>,
    jobs: mpsc::Sender<Job>,
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

impl DefaultResolver {
    /// `cache_dir` = `Paths::avatar_cache_dir()`. Production options
    /// without the Google profile source; see [`DefaultResolver::with_options`].
    pub fn open(cache_dir: &Path, config: AvatarConfig) -> Result<DefaultResolver> {
        DefaultResolver::with_options(cache_dir, config, ResolverOptions::production(None))
    }

    /// Starts the two threads and returns at once (the disk cache is opened
    /// on the resolver thread).
    pub fn with_options(
        cache_dir: &Path,
        config: AvatarConfig,
        options: ResolverOptions,
    ) -> Result<DefaultResolver> {
        let shared = Arc::new(Shared {
            memory: Mutex::new(MemoryCache::new(options.memory_budget)),
            queued: Mutex::new(HashMap::new()),
            config: Mutex::new(config.clone()),
            events: async_channel::unbounded(),
            stats: ResolverStats::default(),
        });
        let (jobs_tx, jobs_rx) = mpsc::channel::<Job>();
        let (net_tx, net_rx) = mpsc::channel::<NetRequest>();
        let net = {
            let shared = shared.clone();
            let back = jobs_tx.clone();
            let options = options.clone();
            std::thread::Builder::new()
                .name("rumomail-avatars-net".into())
                .spawn(move || fetcher_main(net_rx, back, shared, options))
                .map_err(|e| Error::internal(format!("avatars: {e}")))?
        };
        let worker = {
            let shared = shared.clone();
            let dir = cache_dir.to_owned();
            std::thread::Builder::new()
                .name("rumomail-avatars".into())
                .spawn(move || {
                    let mut worker = Worker::new(dir, config, options, shared, net_tx);
                    worker.run(jobs_rx);
                })
                .map_err(|e| Error::internal(format!("avatars: {e}")))?
        };
        Ok(DefaultResolver {
            shared,
            jobs: jobs_tx,
            threads: Mutex::new(vec![worker, net]),
        })
    }

    pub fn stats(&self) -> &ResolverStats {
        &self.shared.stats
    }

    fn enqueue(&self, key: &AvatarKey, slot: AvatarSlot, background: bool) {
        let bit = slot_bit(slot);
        {
            let mut queued = self.shared.queued.lock();
            match queued.get_mut(key.email.as_str()) {
                Some(mask) if *mask & bit != 0 => return,
                Some(mask) => *mask |= bit,
                None => {
                    queued.insert(key.email.clone(), bit);
                }
            }
        }
        self.shared.stats.queued.fetch_add(1, Ordering::Relaxed);
        let _ = self.jobs.send(Job::Resolve {
            key: key.clone(),
            slot,
            background,
        });
    }

    /// Stop the threads (tests; the app lets them die with the process).
    pub fn shutdown(&self) {
        let _ = self.jobs.send(Job::Shutdown);
        for handle in self.threads.lock().drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for DefaultResolver {
    fn drop(&mut self) {
        let _ = self.jobs.send(Job::Shutdown);
    }
}

impl AvatarResolver for DefaultResolver {
    fn lookup(&self, key: &AvatarKey, slot: AvatarSlot) -> Lookup {
        self.shared.stats.lookups.fetch_add(1, Ordering::Relaxed);
        if let Some(entry) = self.shared.memory.lock().get(&key.email, slot) {
            return match entry {
                Entry::Hit(bitmap) => Lookup::Found(bitmap),
                Entry::Miss => Lookup::None,
            };
        }
        if !plausible_email(&key.email) {
            return Lookup::None;
        }
        self.enqueue(key, slot, false);
        Lookup::Pending
    }

    fn prefetch(&self, keys: &[AvatarKey]) {
        self.prefetch_slot(keys, AvatarSlot::ListRow);
    }

    fn prefetch_slot(&self, keys: &[AvatarKey], slot: AvatarSlot) {
        for key in keys {
            if !plausible_email(&key.email) {
                continue;
            }
            if self.shared.memory.lock().get(&key.email, slot).is_some() {
                continue;
            }
            self.enqueue(key, slot, true);
        }
    }

    fn subscribe(&self) -> async_channel::Receiver<AvatarEvent> {
        self.shared.events.1.clone()
    }

    fn set_config(&self, config: AvatarConfig) {
        {
            let mut current = self.shared.config.lock();
            if *current == config {
                return;
            }
            *current = config.clone();
        }
        let _ = self.jobs.send(Job::Config(config));
    }

    fn clear(&self) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        self.jobs
            .send(Job::Clear(tx))
            .map_err(|_| Error::internal("avatars: resolver stopped"))?;
        rx.recv_timeout(Duration::from_secs(10))
            .map_err(|_| Error::internal("avatars: resolver did not answer"))?
    }

    fn set_own_accounts(&self, emails: Vec<String>) {
        let emails = emails
            .iter()
            .map(|e| crate::normalize_email(e))
            .filter(|e| plausible_email(e))
            .collect();
        let _ = self.jobs.send(Job::OwnAccounts(emails));
    }

    fn set_user_picture(&self, email: &str, image: Option<&[u8]>) -> Result<()> {
        let email = crate::normalize_email(email);
        if !plausible_email(&email) {
            return Err(Error::invalid("not an e-mail address"));
        }
        let master = match image {
            Some(bytes) => {
                let decoded = decode::decode_bounded_with(
                    bytes,
                    DecodeLimits {
                        max_input_bytes: 20 * 1024 * 1024,
                        max_source_edge: 12_000,
                        max_alloc_bytes: 512 * 1024 * 1024,
                        max_edge: 512,
                        // The user's own choice of file, still within the
                        // SVG profile.
                        svg: true,
                    },
                    Alpha::Straight,
                )?;
                Some(decode::fit_square(&decoded, MASTER_PX, true))
            }
            None => None,
        };
        let (tx, rx) = mpsc::channel();
        self.jobs
            .send(Job::UserPicture {
                email,
                master,
                done: tx,
            })
            .map_err(|_| Error::internal("avatars: resolver stopped"))?;
        rx.recv_timeout(Duration::from_secs(10))
            .map_err(|_| Error::internal("avatars: resolver did not answer"))?
    }

    fn offer_header_picture(&self, email: &str, picture: HeaderPicture) {
        let email = crate::normalize_email(email);
        if plausible_email(&email) {
            let _ = self.jobs.send(Job::Header { email, picture });
        }
    }
}

// ---------------------------------------------------------------------------
// Resolver thread
// ---------------------------------------------------------------------------

/// What the resolver thread knows about an address this session.
#[derive(Clone)]
enum Outcome {
    Hit {
        master: Arc<Decoded>,
        source: Source,
        shape: AvatarShape,
    },
    Miss,
    /// Waiting for the fetcher; these slots want a bitmap when it answers.
    InFlight(u8),
}

struct Worker {
    dir: PathBuf,
    disk: Option<DiskCache>,
    disk_failed: bool,
    config: AvatarConfig,
    options: ResolverOptions,
    shared: Arc<Shared>,
    net: mpsc::Sender<NetRequest>,
    outcomes: HashMap<String, Outcome>,
    own: HashSet<String>,
    high: VecDeque<(AvatarKey, AvatarSlot)>,
    low: VecDeque<(AvatarKey, AvatarSlot)>,
    /// Addresses to forget (offline misses) at a deadline.
    forget: Vec<(Instant, String)>,
    generation: u64,
    writes_since_evict: u32,
}

const OUTCOME_LIMIT: usize = 4096;

impl Worker {
    fn new(
        dir: PathBuf,
        config: AvatarConfig,
        options: ResolverOptions,
        shared: Arc<Shared>,
        net: mpsc::Sender<NetRequest>,
    ) -> Worker {
        Worker {
            dir,
            disk: None,
            disk_failed: false,
            config,
            options,
            shared,
            net,
            outcomes: HashMap::new(),
            own: HashSet::new(),
            high: VecDeque::new(),
            low: VecDeque::new(),
            forget: Vec::new(),
            generation: 0,
            writes_since_evict: 0,
        }
    }

    fn now(&self) -> i64 {
        (self.options.clock)()
    }

    fn disk(&mut self) -> Option<&DiskCache> {
        if self.disk.is_none() && !self.disk_failed {
            match DiskCache::open(&self.dir) {
                Ok(mut disk) => {
                    disk.set_own(&self.own);
                    self.disk = Some(disk);
                }
                Err(e) => {
                    tracing::warn!("avatar cache unavailable: {e}");
                    self.disk_failed = true;
                }
            }
        }
        self.disk.as_ref()
    }

    fn emit(&self, email: &str) {
        let _ = self.shared.events.0.try_send(AvatarEvent::Resolved {
            key: AvatarKey {
                email: email.to_owned(),
                bimi_hint: None,
            },
        });
    }

    fn unqueue(&self, email: &str, slot: AvatarSlot) {
        let mut queued = self.shared.queued.lock();
        if let Some(mask) = queued.get_mut(email) {
            *mask &= !slot_bit(slot);
            if *mask == 0 {
                queued.remove(email);
            }
        }
    }

    fn run(&mut self, jobs: mpsc::Receiver<Job>) {
        loop {
            // Block only when idle; wake for offline-retry deadlines.
            let idle = self.high.is_empty() && self.low.is_empty();
            let first = if idle {
                match self.forget.iter().map(|(at, _)| *at).min() {
                    Some(deadline) => {
                        let wait = deadline.saturating_duration_since(Instant::now());
                        match jobs.recv_timeout(wait) {
                            Ok(job) => Some(job),
                            Err(mpsc::RecvTimeoutError::Timeout) => None,
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        }
                    }
                    None => match jobs.recv() {
                        Ok(job) => Some(job),
                        Err(_) => return,
                    },
                }
            } else {
                jobs.try_recv().ok()
            };
            let mut pending: Vec<Job> = first.into_iter().collect();
            pending.extend(jobs.try_iter());
            for job in pending {
                if !self.handle(job) {
                    return;
                }
            }
            self.expire_forgotten();
            if let Some((key, slot)) = self.high.pop_front().or_else(|| self.low.pop_front()) {
                self.resolve(key, slot);
            }
        }
    }

    /// Returns `false` on shutdown.
    fn handle(&mut self, job: Job) -> bool {
        match job {
            Job::Resolve {
                key,
                slot,
                background,
            } => {
                if background {
                    self.low.push_back((key, slot));
                } else {
                    self.high.push_back((key, slot));
                }
            }
            Job::Config(config) => {
                let remote_changed = config.remote_lookups != self.config.remote_lookups;
                let contacts_changed = config.contacts != self.config.contacts;
                self.config = config;
                if remote_changed || contacts_changed {
                    self.invalidate();
                }
            }
            Job::Clear(done) => {
                let result = match self.disk() {
                    Some(disk) => disk.clear(),
                    None => Ok(()),
                };
                self.invalidate();
                let _ = done.send(result);
            }
            Job::OwnAccounts(emails) => {
                let emails: HashSet<String> = emails.into_iter().collect();
                if emails != self.own {
                    let changed: Vec<String> =
                        emails.symmetric_difference(&self.own).cloned().collect();
                    self.own = emails;
                    if let Some(disk) = self.disk.as_mut() {
                        disk.set_own(&self.own);
                    }
                    for email in changed {
                        self.forget_address(&email);
                    }
                }
            }
            Job::UserPicture {
                email,
                master,
                done,
            } => {
                let result = match self.disk() {
                    Some(disk) => disk.own_put(&email, master.as_ref()),
                    None => Err(Error::storage("avatar cache unavailable")),
                };
                if result.is_ok() {
                    self.forget_address(&email);
                }
                let _ = done.send(result);
            }
            Job::Header { email, picture } => self.accept_header(&email, picture),
            Job::Net(result) => self.accept_net(result),
            Job::Shutdown => {
                let _ = self.net.send(NetRequest::shutdown());
                return false;
            }
        }
        true
    }

    /// Drop everything in memory (settings changed, cache cleared).
    fn invalidate(&mut self) {
        self.generation += 1;
        self.outcomes.clear();
        self.high.clear();
        self.low.clear();
        self.forget.clear();
        self.shared.memory.lock().clear();
        self.shared.queued.lock().clear();
        let _ = self.shared.events.0.try_send(AvatarEvent::Invalidated);
    }

    /// Forget one address everywhere in memory and tell the views.
    fn forget_address(&mut self, email: &str) {
        self.outcomes.remove(email);
        self.shared.memory.lock().remove(email);
        self.emit(email);
    }

    fn expire_forgotten(&mut self) {
        if self.forget.is_empty() {
            return;
        }
        let now = Instant::now();
        let (due, keep): (Vec<_>, Vec<_>) = self.forget.drain(..).partition(|(at, _)| *at <= now);
        self.forget = keep;
        for (_, email) in due {
            if matches!(self.outcomes.get(&email), Some(Outcome::Miss)) {
                self.outcomes.remove(&email);
            }
            self.shared.memory.lock().remove(&email);
        }
    }

    fn remember(&mut self, email: &str, outcome: Outcome) {
        if self.outcomes.len() >= OUTCOME_LIMIT && !self.outcomes.contains_key(email) {
            // Drop settled entries (in-flight ones must survive).
            self.outcomes
                .retain(|_, o| matches!(o, Outcome::InFlight(_)));
        }
        self.outcomes.insert(email.to_owned(), outcome);
    }

    /// Publish a slot bitmap (or a miss) to the memory cache.
    fn publish(&self, email: &str, slot: AvatarSlot, outcome: &Outcome) {
        let entry = match outcome {
            Outcome::Hit {
                master,
                source,
                shape,
            } => {
                let px = slot.pixels();
                let from_disk = if *source == Source::UserChosen {
                    None // kept in `own/`, not in the slot files
                } else {
                    self.disk
                        .as_ref()
                        .and_then(|d| d.load_slot(email, px, self.now()))
                        .filter(|b| b.width == px && b.height == px)
                };
                if from_disk.is_some() {
                    self.shared.stats.disk_loads.fetch_add(1, Ordering::Relaxed);
                }
                let bitmap = from_disk.unwrap_or_else(|| decode::fit_square(master, px, false));
                Entry::Hit(AvatarBitmap {
                    width: bitmap.width,
                    height: bitmap.height,
                    bgra: Arc::from(bitmap.bgra),
                    source: *source,
                    shape: *shape,
                })
            }
            Outcome::Miss => Entry::Miss,
            Outcome::InFlight(_) => return,
        };
        self.shared.memory.lock().insert(email, slot, entry);
    }

    fn resolve(&mut self, key: AvatarKey, slot: AvatarSlot) {
        let email = key.email.clone();
        // Settled this session already?
        match self.outcomes.get(&email).cloned() {
            Some(Outcome::InFlight(mask)) => {
                self.outcomes
                    .insert(email.clone(), Outcome::InFlight(mask | slot_bit(slot)));
                return;
            }
            Some(outcome) => {
                self.publish(&email, slot, &outcome);
                self.unqueue(&email, slot);
                self.emit(&email);
                return;
            }
            None => {}
        }
        let outcome = self.resolve_local(&key);
        match &outcome {
            Outcome::InFlight(_) => {
                self.remember(&email, Outcome::InFlight(slot_bit(slot)));
            }
            settled => {
                let settled = settled.clone();
                self.remember(&email, settled.clone());
                self.publish(&email, slot, &settled);
                self.unqueue(&email, slot);
                self.emit(&email);
            }
        }
    }

    /// Everything that does not need the network; sends a request to the
    /// fetcher (and answers `InFlight`) when a remote lookup is due.
    fn resolve_local(&mut self, key: &AvatarKey) -> Outcome {
        let email = key.email.as_str();
        let now = self.now();
        let remote = self.config.remote_lookups;
        let own = self.own.contains(email);
        // 1. A picture the user chose.
        if let Some(master) = self.disk().and_then(|d| d.own_get(email)) {
            return Outcome::Hit {
                master: Arc::new(master),
                source: Source::UserChosen,
                shape: AvatarShape::Circle,
            };
        }
        // 2. The disk cache (header pictures are stored there on arrival).
        let cached = self.disk().and_then(|d| d.get(email).ok().flatten());
        // An entry decided before the address was known as the user's own
        // (or the other way round) is not used.
        let cached = cached.filter(|entry| entry.own == own);
        if let Some(entry) = cached {
            match entry.source {
                Some(source) if source.is_remote() && !remote => {
                    // Remote lookups were turned off: cached remote pictures
                    // are not shown (and not deleted).
                }
                Some(source) => {
                    if let Some(master) = self.disk().and_then(|d| d.load_master(email)) {
                        self.shared.stats.disk_loads.fetch_add(1, Ordering::Relaxed);
                        if !entry.is_fresh(now) {
                            // Stale-while-revalidate: draw it, refresh it.
                            if !source.is_remote() {
                                self.refresh_local(key, source);
                            } else if remote {
                                self.send_net(key, own, true, entry.etag.clone());
                            }
                        }
                        return Outcome::Hit {
                            master: Arc::new(master),
                            source,
                            shape: entry.shape,
                        };
                    }
                }
                None => {
                    if entry.is_fresh(now) && (entry.remote || !remote) {
                        return Outcome::Miss;
                    }
                }
            }
        }
        // 3. Contacts. For the user's own OAuth accounts the Google profile
        //    photo comes first and the "me" card is the fallback (so no
        //    Contacts prompt just for the user's own picture).
        let me_card_later = own && remote && self.options.profile_photos.is_some();
        if !me_card_later && let Some(outcome) = self.picture_from_contacts(email, own, now) {
            return outcome;
        }
        // 4. Remote, or a miss.
        if remote {
            self.send_net(key, own, false, None);
            return Outcome::InFlight(0);
        }
        if let Some(disk) = self.disk() {
            let _ = disk.put_miss(email, cache::MISS_TTL_SECS, false, now);
        }
        Outcome::Miss
    }

    fn picture_from_contacts(&mut self, email: &str, own: bool, now: i64) -> Option<Outcome> {
        if !self.config.contacts {
            return None;
        }
        let contacts = self.options.contacts.clone()?;
        let bytes = if own {
            contacts.me_picture()
        } else {
            contacts.picture(email)
        };
        let bytes = bytes.ok().flatten()?;
        let master = decode_master(&bytes, Source::Contacts).ok()?;
        if let Some(disk) = self.disk() {
            let _ = disk.put_hit(
                email,
                Source::Contacts,
                AvatarShape::Circle,
                &master,
                cache::HIT_TTL_SECS,
                false,
                None,
                now,
            );
        }
        self.after_write();
        Some(Outcome::Hit {
            master: Arc::new(master),
            source: Source::Contacts,
            shape: AvatarShape::Circle,
        })
    }

    /// A stale locally-sourced picture: re-check Contacts; keep the old one
    /// for another period either way (headers refresh themselves when mail
    /// arrives).
    fn refresh_local(&mut self, key: &AvatarKey, source: Source) {
        let now = self.now();
        if source == Source::Contacts {
            let own = self.own.contains(&key.email);
            if self.picture_from_contacts(&key.email, own, now).is_some() {
                return;
            }
        }
        if let Some(disk) = self.disk() {
            let _ = disk.extend(&key.email, cache::HIT_TTL_SECS, now);
        }
    }

    fn send_net(&mut self, key: &AvatarKey, own: bool, revalidate: bool, etag: Option<String>) {
        let now = self.now();
        let steps = sources::plan(key, own);
        // Domain results already known on disk travel with the request.
        let mut domain_known = Vec::new();
        if let Some(domain) = key.domain().map(str::to_owned) {
            for kind in [Source::BimiDns, Source::DomainIcon] {
                if let Some(entry) = self
                    .disk()
                    .and_then(|d| d.domain_get(&domain, kind, now).ok().flatten())
                    .filter(|e| e.fresh)
                {
                    domain_known.push((kind, entry.found.map(Arc::new)));
                }
            }
        }
        self.shared
            .stats
            .remote_lookups
            .fetch_add(1, Ordering::Relaxed);
        let _ = self.net.send(NetRequest {
            key: Some(key.clone()),
            steps,
            domain_known,
            revalidate,
            etag,
            generation: self.generation,
        });
    }

    fn after_write(&mut self) {
        self.writes_since_evict += 1;
        if self.writes_since_evict >= 32 {
            self.writes_since_evict = 0;
            let budget = self.options.disk_budget;
            if let Some(disk) = self.disk() {
                let _ = disk.evict(budget);
            }
        }
    }

    fn accept_header(&mut self, email: &str, picture: HeaderPicture) {
        if !matches!(picture.source, Source::BimiHeader | Source::Face) {
            return;
        }
        let now = self.now();
        if self.disk().and_then(|d| d.own_get(email)).is_some() {
            return; // the user's choice wins
        }
        if let Some(entry) = self.disk().and_then(|d| d.get(email).ok().flatten())
            && let Some(source) = entry.source
            && (source.rank() < picture.source.rank()
                || (source == picture.source && entry.is_fresh(now)))
        {
            return; // as good or better already, and fresh
        }
        let Ok(master) = decode_master(&picture.bytes, picture.source) else {
            return;
        };
        let shape = picture.source.shape();
        if let Some(disk) = self.disk() {
            let _ = disk.put_hit(
                email,
                picture.source,
                shape,
                &master,
                cache::HIT_TTL_SECS,
                false,
                None,
                now,
            );
        }
        self.after_write();
        self.forget_address(email);
    }

    fn accept_net(&mut self, result: NetResult) {
        if result.generation != self.generation {
            return;
        }
        let now = self.now();
        let NetResult {
            email,
            outcome,
            domains,
            revalidate,
            ..
        } = result;
        if let Some(domain) = email.rsplit_once('@').map(|(_, d)| d.to_owned())
            && let Some(disk) = self.disk()
        {
            for (kind, found) in &domains {
                let ttl = if found.is_some() {
                    cache::HIT_TTL_SECS
                } else {
                    cache::MISS_TTL_SECS
                };
                let _ = disk.domain_put(&domain, *kind, found.as_deref(), ttl, now);
            }
        }
        let waiting = match self.outcomes.get(&email) {
            Some(Outcome::InFlight(mask)) => *mask,
            _ => 0,
        };
        let settled = match outcome {
            NetOutcome::Found {
                master,
                source,
                max_age_secs,
                etag,
            } => {
                let ttl = (max_age_secs as i64).clamp(cache::HIT_TTL_SECS, cache::HIT_TTL_MAX_SECS);
                let shape = source.shape();
                if let Some(disk) = self.disk() {
                    let _ = disk.put_hit(
                        &email,
                        source,
                        shape,
                        &master,
                        ttl,
                        true,
                        etag.as_deref(),
                        now,
                    );
                }
                self.after_write();
                Outcome::Hit {
                    master: Arc::new(master),
                    source,
                    shape,
                }
            }
            NetOutcome::NotModified => {
                if let Some(disk) = self.disk() {
                    let _ = disk.extend(&email, cache::HIT_TTL_SECS, now);
                }
                return;
            }
            NetOutcome::Missing if !revalidate && self.own.contains(&email) => {
                // The user's own account without a remote picture: the
                // Contacts "me" card, else a miss.
                match self.picture_from_contacts(&email, true, now) {
                    Some(hit) => hit,
                    None => {
                        if let Some(disk) = self.disk() {
                            let _ = disk.put_miss(&email, cache::MISS_TTL_SECS, true, now);
                        }
                        Outcome::Miss
                    }
                }
            }
            NetOutcome::Missing => {
                if let Some(disk) = self.disk() {
                    let _ = disk.put_miss(&email, cache::MISS_TTL_SECS, true, now);
                }
                Outcome::Miss
            }
            NetOutcome::Failed { offline } => {
                if revalidate {
                    // Keep drawing the stale picture; try again later.
                    if let Some(disk) = self.disk() {
                        let _ = disk.extend(&email, cache::ERROR_TTL_SECS, now);
                    }
                    return;
                }
                if offline {
                    // Not written to disk; forgotten after a while so the
                    // next sight of the address tries again.
                    self.forget
                        .push((Instant::now() + self.options.offline_retry, email.clone()));
                } else if let Some(disk) = self.disk() {
                    let _ = disk.put_miss(&email, cache::ERROR_TTL_SECS, true, now);
                }
                Outcome::Miss
            }
        };
        if revalidate {
            // The memory copy (if any) is outdated: refresh what is shown.
            self.remember(&email, settled.clone());
            let shown: Vec<AvatarSlot> = AvatarSlot::ALL
                .into_iter()
                .filter(|slot| self.shared.memory.lock().get(&email, *slot).is_some())
                .collect();
            self.shared.memory.lock().remove(&email);
            for slot in shown {
                self.publish(&email, slot, &settled);
            }
            self.emit(&email);
            return;
        }
        self.remember(&email, settled.clone());
        for slot in AvatarSlot::ALL {
            if waiting & slot_bit(slot) != 0 {
                self.publish(&email, slot, &settled);
                self.unqueue(&email, slot);
            }
        }
        self.emit(&email);
    }
}

/// Decode untrusted bytes into a square master bitmap: faces cover the
/// square (centre crop), logos fit inside it.
fn decode_master(bytes: &[u8], source: Source) -> Result<Decoded> {
    let decoded =
        decode::decode_bounded_with(bytes, DecodeLimits::avatar(MASTER_PX * 2), Alpha::Straight)?;
    if source == Source::DomainIcon && decoded.width.max(decoded.height) < 32 {
        // A 16 px favicon blown up to an avatar looks broken: no picture.
        return Err(Error::invalid("icon too small"));
    }
    Ok(decode::fit_square(
        &decoded,
        MASTER_PX,
        source.shape() == AvatarShape::Circle,
    ))
}

// ---------------------------------------------------------------------------
// Fetcher thread
// ---------------------------------------------------------------------------

struct NetRequest {
    /// `None` = shut down.
    key: Option<AvatarKey>,
    steps: Vec<RemoteStep>,
    domain_known: Vec<(Source, Option<Arc<Decoded>>)>,
    revalidate: bool,
    etag: Option<String>,
    generation: u64,
}

impl NetRequest {
    fn shutdown() -> NetRequest {
        NetRequest {
            key: None,
            steps: Vec::new(),
            domain_known: Vec::new(),
            revalidate: false,
            etag: None,
            generation: 0,
        }
    }
}

enum NetOutcome {
    Found {
        master: Decoded,
        source: Source,
        max_age_secs: u64,
        etag: Option<String>,
    },
    NotModified,
    Missing,
    Failed {
        offline: bool,
    },
}

struct NetResult {
    email: String,
    outcome: NetOutcome,
    /// Per-domain results learned by this request (to cache on disk).
    domains: Vec<(Source, Option<Arc<Decoded>>)>,
    revalidate: bool,
    generation: u64,
}

/// Paces network requests.
struct Pacer {
    interval: Duration,
    last: Option<Instant>,
}

impl Pacer {
    fn wait(&mut self) {
        if let Some(last) = self.last {
            let next = last + self.interval;
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            }
        }
        self.last = Some(Instant::now());
    }
}

fn fetcher_main(
    requests: mpsc::Receiver<NetRequest>,
    back: mpsc::Sender<Job>,
    shared: Arc<Shared>,
    options: ResolverOptions,
) {
    // The HTTP client (TLS roots etc.) is built on first use, never at
    // start-up.
    let mut client: Option<Client> = None;
    let mut pacer = Pacer {
        interval: options.min_request_interval,
        last: None,
    };
    // Session memo of per-domain results (bounded).
    let mut domain_memo: HashMap<(String, Source), Option<Arc<Decoded>>> = HashMap::new();
    let mut seen: HashSet<(String, bool)> = HashSet::new();
    while let Ok(first) = requests.recv() {
        // Batch: everything queued right now, grouped per domain so a
        // domain's BIMI record / icon is looked up once for all its senders.
        let mut batch = vec![first];
        batch.extend(requests.try_iter());
        if batch.iter().any(|r| r.key.is_none()) {
            return;
        }
        batch.sort_by(|a, b| {
            let da = a.key.as_ref().and_then(|k| k.domain().map(str::to_owned));
            let db = b.key.as_ref().and_then(|k| k.domain().map(str::to_owned));
            da.cmp(&db)
        });
        seen.clear();
        for request in batch {
            let Some(key) = request.key.clone() else {
                continue;
            };
            // Deduplicate: one lookup per address per batch.
            if !seen.insert((key.email.clone(), request.revalidate)) {
                continue;
            }
            let client =
                client.get_or_insert_with(|| Client::new(options.endpoints.allow_loopback_http));
            let mut ctx = FetchCtx {
                client,
                options: &options,
                pacer: &mut pacer,
                shared: &shared,
                domain_memo: &mut domain_memo,
                learned: Vec::new(),
            };
            let outcome = ctx.run(&key, &request);
            let domains = std::mem::take(&mut ctx.learned);
            if domain_memo.len() > 2048 {
                domain_memo.clear();
            }
            if back
                .send(Job::Net(NetResult {
                    email: key.email.clone(),
                    outcome,
                    domains,
                    revalidate: request.revalidate,
                    generation: request.generation,
                }))
                .is_err()
            {
                return;
            }
        }
    }
}

struct FetchCtx<'a> {
    client: &'a Client,
    options: &'a ResolverOptions,
    pacer: &'a mut Pacer,
    shared: &'a Shared,
    domain_memo: &'a mut HashMap<(String, Source), Option<Arc<Decoded>>>,
    learned: Vec<(Source, Option<Arc<Decoded>>)>,
}

/// One step's answer.
enum StepResult {
    Found(NetOutcome),
    Nothing,
    NotModified,
}

impl FetchCtx<'_> {
    fn request(&mut self) {
        self.pacer.wait();
        self.shared
            .stats
            .network_requests
            .fetch_add(1, Ordering::Relaxed);
    }

    fn run(&mut self, key: &AvatarKey, request: &NetRequest) -> NetOutcome {
        let mut failures = 0;
        let mut offline = 0;
        for step in &request.steps {
            match self.step(key, *step, request) {
                Ok(StepResult::Found(outcome)) => return outcome,
                Ok(StepResult::NotModified) => return NetOutcome::NotModified,
                Ok(StepResult::Nothing) => {}
                Err(e) => {
                    failures += 1;
                    if matches!(e, Error::Network(_)) {
                        offline += 1;
                    }
                    tracing::debug!("avatar lookup step {step:?} failed: {e}");
                }
            }
            // Own accounts without remote picture: the "me" card is tried by
            // the resolver thread before the network, nothing more here.
        }
        if failures > 0 && failures == request.steps.len() {
            NetOutcome::Failed {
                offline: offline == failures,
            }
        } else if failures > 0 && offline > 0 {
            // Some steps could not be answered: do not cache a long miss.
            NetOutcome::Failed { offline: true }
        } else {
            NetOutcome::Missing
        }
    }

    fn found(fetched: sources::Fetched) -> Result<StepResult> {
        let master = decode_master(&fetched.bytes, fetched.source)?;
        Ok(StepResult::Found(NetOutcome::Found {
            master,
            source: fetched.source,
            max_age_secs: fetched.max_age_secs,
            etag: fetched.etag,
        }))
    }

    fn domain_step(
        &mut self,
        key: &AvatarKey,
        kind: Source,
        request: &NetRequest,
    ) -> Result<StepResult> {
        let Some(domain) = key.domain().map(str::to_owned) else {
            return Ok(StepResult::Nothing);
        };
        let found = match request.domain_known.iter().find(|(k, _)| *k == kind) {
            Some((_, found)) => found.clone(),
            None => {
                let found = match kind {
                    Source::BimiDns => self.bimi_for(&domain)?,
                    _ => self.icon_for(&domain)?,
                };
                self.learned.push((kind, found.clone()));
                found
            }
        };
        Ok(match found {
            Some(master) => StepResult::Found(NetOutcome::Found {
                master: (*master).clone(),
                source: kind,
                max_age_secs: 0,
                etag: None,
            }),
            None => StepResult::Nothing,
        })
    }

    /// BIMI for a domain, then its organisational domain; each name is
    /// asked once per session (memo), so senders at `mail.brand.example`
    /// and `brand.example` share one record and one logo download.
    fn bimi_for(&mut self, domain: &str) -> Result<Option<Arc<Decoded>>> {
        for candidate in sources::bimi_candidates(domain) {
            let memo_key = (candidate.clone(), Source::BimiDns);
            let found = match self.domain_memo.get(&memo_key).cloned() {
                Some(found) => found,
                None => {
                    self.request();
                    let found = match sources::bimi_record(&self.options.endpoints, &candidate)? {
                        Some(url) => {
                            self.request();
                            sources::bimi_logo(self.client, &url, Source::BimiDns)?
                                .and_then(|f| decode_master(&f.bytes, Source::BimiDns).ok())
                                .map(Arc::new)
                        }
                        None => None,
                    };
                    self.domain_memo.insert(memo_key, found.clone());
                    found
                }
            };
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }

    /// The organisational domain's icon, once per session.
    fn icon_for(&mut self, domain: &str) -> Result<Option<Arc<Decoded>>> {
        let org = sources::org_domain(domain);
        let memo_key = (org.clone(), Source::DomainIcon);
        if let Some(found) = self.domain_memo.get(&memo_key) {
            return Ok(found.clone());
        }
        self.request();
        let found = sources::domain_icon(self.client, &self.options.endpoints, &org)?
            .and_then(|f| decode_master(&f.bytes, Source::DomainIcon).ok())
            .map(Arc::new);
        self.domain_memo.insert(memo_key, found.clone());
        Ok(found)
    }

    fn step(
        &mut self,
        key: &AvatarKey,
        step: RemoteStep,
        request: &NetRequest,
    ) -> Result<StepResult> {
        let px = MASTER_PX;
        match step {
            RemoteStep::BimiHint => {
                let Some(url) = key.bimi_hint.as_deref() else {
                    return Ok(StepResult::Nothing);
                };
                self.request();
                match sources::bimi_logo(self.client, url, Source::BimiHeader)? {
                    Some(f) => Self::found(f),
                    None => Ok(StepResult::Nothing),
                }
            }
            RemoteStep::GoogleProfile => {
                if self.options.profile_photos.is_none() {
                    return Ok(StepResult::Nothing);
                }
                self.request();
                match sources::google_profile(
                    self.client,
                    self.options.profile_photos.as_deref(),
                    &key.email,
                    px,
                )? {
                    Some(f) => Self::found(f),
                    None => Ok(StepResult::Nothing),
                }
            }
            RemoteStep::Gravatar => {
                self.request();
                let url_base = &self.options.endpoints;
                let etag = request.etag.as_deref().filter(|_| request.revalidate);
                let url = format!(
                    "{}{}?d=404&s={}",
                    url_base.gravatar,
                    sources::gravatar_hash(&key.email),
                    px
                );
                match self.client.get(&url, sources::MAX_PICTURE_BYTES, etag)? {
                    crate::net::Fetch::NotModified => Ok(StepResult::NotModified),
                    crate::net::Fetch::Missing => Ok(StepResult::Nothing),
                    crate::net::Fetch::Body(body) if body.bytes.is_empty() => {
                        Ok(StepResult::Nothing)
                    }
                    crate::net::Fetch::Body(body) => Self::found(sources::Fetched {
                        source: Source::Gravatar,
                        bytes: body.bytes,
                        content_type: body.content_type,
                        max_age_secs: body.max_age_secs.unwrap_or(0),
                        etag: body.etag,
                    }),
                }
            }
            RemoteStep::BimiDns => self.domain_step(key, Source::BimiDns, request),
            RemoteStep::DomainIcon => self.domain_step(key, Source::DomainIcon, request),
        }
    }
}
