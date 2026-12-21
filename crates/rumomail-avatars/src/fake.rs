//! Resolvers without the network or the disk: [`StaticResolver`] for view
//! tests and `--demo`, and [`demo_resolver`], which draws distinctive
//! pictures for the demo data's `.example` addresses (they have no real
//! Gravatar or BIMI record) through the same SVG rasteriser production
//! uses, and answers after a short delay so the late swap is exercised.

use crate::decode::{self, Alpha, DecodeLimits};
use crate::{
    AvatarBitmap, AvatarEvent, AvatarKey, AvatarResolver, AvatarShape, AvatarSlot, Lookup, Source,
};
use parking_lot::Mutex;
use rumomail_core::Result;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Pictures known up front, by address. Unknown addresses are misses.
pub struct StaticResolver {
    pictures: Mutex<HashMap<String, (Arc<crate::decode::Decoded>, Source)>>,
    ready: Mutex<HashMap<(String, AvatarSlot), AvatarBitmap>>,
    /// Answer `Pending` first and resolve after this delay (on a thread).
    delay: Option<Duration>,
    events: (
        async_channel::Sender<AvatarEvent>,
        async_channel::Receiver<AvatarEvent>,
    ),
    pub lookups: AtomicU64,
    pending: Mutex<std::collections::HashSet<(String, AvatarSlot)>>,
}

impl StaticResolver {
    pub fn new(delay: Option<Duration>) -> Arc<StaticResolver> {
        Arc::new(StaticResolver {
            pictures: Mutex::new(HashMap::new()),
            ready: Mutex::new(HashMap::new()),
            delay,
            events: async_channel::unbounded(),
            lookups: AtomicU64::new(0),
            pending: Mutex::new(Default::default()),
        })
    }

    /// Add a picture (any supported image bytes, SVG included).
    pub fn insert(&self, email: &str, bytes: &[u8], source: Source) -> Result<()> {
        let decoded = decode::decode_bounded_with(
            bytes,
            DecodeLimits::avatar(crate::cache::MASTER_PX),
            Alpha::Straight,
        )?;
        let master = decode::fit_square(
            &decoded,
            crate::cache::MASTER_PX,
            source.shape() == AvatarShape::Circle,
        );
        let email = crate::normalize_email(email);
        self.ready.lock().retain(|(e, _), _| *e != email);
        self.pictures
            .lock()
            .insert(email.clone(), (Arc::new(master), source));
        let _ = self.events.0.try_send(AvatarEvent::Resolved {
            key: AvatarKey::for_email(&email),
        });
        Ok(())
    }

    fn make(&self, email: &str, slot: AvatarSlot) -> Option<AvatarBitmap> {
        let (master, source) = self.pictures.lock().get(email).cloned()?;
        let fitted = decode::fit_square(&master, slot.pixels(), false);
        let bitmap = AvatarBitmap {
            width: fitted.width,
            height: fitted.height,
            bgra: Arc::from(fitted.bgra),
            source,
            shape: source.shape(),
        };
        self.ready
            .lock()
            .insert((email.to_owned(), slot), bitmap.clone());
        Some(bitmap)
    }
}

impl AvatarResolver for Arc<StaticResolver> {
    fn lookup(&self, key: &AvatarKey, slot: AvatarSlot) -> Lookup {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        if let Some(bitmap) = self.ready.lock().get(&(key.email.clone(), slot)) {
            return Lookup::Found(bitmap.clone());
        }
        if !self.pictures.lock().contains_key(&key.email) {
            return Lookup::None;
        }
        match self.delay {
            None => self
                .make(&key.email, slot)
                .map_or(Lookup::None, Lookup::Found),
            Some(delay) => {
                if self.pending.lock().insert((key.email.clone(), slot)) {
                    let this = self.clone();
                    let email = key.email.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(delay);
                        this.make(&email, slot);
                        this.pending.lock().remove(&(email.clone(), slot));
                        let _ = this.events.0.try_send(AvatarEvent::Resolved {
                            key: AvatarKey::for_email(&email),
                        });
                    });
                }
                Lookup::Pending
            }
        }
    }
    fn prefetch(&self, _keys: &[AvatarKey]) {}
    fn subscribe(&self) -> async_channel::Receiver<AvatarEvent> {
        self.events.1.clone()
    }
    fn set_config(&self, _config: rumomail_core::config::AvatarConfig) {
        let _ = self.events.0.try_send(AvatarEvent::Invalidated);
    }
    fn clear(&self) -> Result<()> {
        self.ready.lock().clear();
        let _ = self.events.0.try_send(AvatarEvent::Invalidated);
        Ok(())
    }
}

/// A deterministic hue for a string.
fn hue(s: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in s.bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h % 360
}

/// A portrait-like picture (head and shoulders on a gradient) for a person.
pub fn portrait_svg(email: &str) -> String {
    let h = hue(email);
    let h2 = (h + 40) % 360;
    let skin = ["#f1c7a5", "#d9a47f", "#a8714a", "#7a4b2a", "#f5d6c0"][(h % 5) as usize];
    let hair = ["#2b1d14", "#6b3e1f", "#c9a15a", "#1a1a1a", "#8c2f1b"][(h / 7 % 5) as usize];
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
<defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1">
<stop offset="0" stop-color="hsl({h},70%,72%)"/><stop offset="1" stop-color="hsl({h2},65%,48%)"/></linearGradient></defs>
<rect width="100" height="100" fill="url(#g)"/>
<path d="M14 100 C18 74 34 66 50 66 C66 66 82 74 86 100 Z" fill="hsl({h2},35%,28%)"/>
<rect x="42" y="52" width="16" height="16" rx="6" fill="{skin}"/>
<ellipse cx="50" cy="42" rx="17" ry="20" fill="{skin}"/>
<path d="M32 40 C31 22 44 17 51 18 C62 18 70 25 68 41 C64 31 56 28 47 29 C40 30 35 34 32 40 Z" fill="{hair}"/>
</svg>"##
    )
}

/// A logo-like mark for an organisation. About half are a coloured mark on
/// a full-bleed white square, as many real brand marks are (a white logo
/// must still read on a light card).
pub fn logo_svg(domain: &str) -> String {
    let h = hue(domain);
    let h2 = (h + 150) % 360;
    if h % 2 == 1 {
        return format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
<rect width="100" height="100" fill="white"/>
<rect x="20" y="32" width="60" height="14" rx="7" fill="hsl({h2},30%,22%)"/>
<path d="M22 60 Q50 80 78 60" stroke="hsl({h},85%,50%)" stroke-width="8" fill="none" stroke-linecap="round"/>
</svg>"##
        );
    }
    let shape = match h % 3 {
        0 => r#"<circle cx="50" cy="50" r="24" fill="white"/><circle cx="50" cy="50" r="12" fill="url(#g)"/>"#.to_owned(),
        1 => r#"<path d="M50 22 L78 72 L22 72 Z" fill="white"/>"#.to_owned(),
        _ => r#"<rect x="27" y="27" width="46" height="46" rx="12" fill="white" transform="rotate(45 50 50)"/>"#.to_owned(),
    };
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
<defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1">
<stop offset="0" stop-color="hsl({h},75%,52%)"/><stop offset="1" stop-color="hsl({h2},70%,40%)"/></linearGradient></defs>
<rect width="100" height="100" rx="22" fill="url(#g)"/>{shape}</svg>"##
    )
}

/// The `--demo` resolver: pictures for most demo addresses (a few stay
/// initials, as in real mail), answered after `delay`.
pub fn demo_resolver(emails: &[&str], delay: Option<Duration>) -> Arc<StaticResolver> {
    let resolver = StaticResolver::new(delay);
    for email in emails {
        let email = crate::normalize_email(email);
        if hue(&format!("{email}#picture")).is_multiple_of(6) {
            continue; // no picture: initials
        }
        let (svg, source) = if crate::sources::is_organisational(&email) {
            (
                logo_svg(email.rsplit_once('@').map_or("", |(_, d)| d)),
                Source::BimiDns,
            )
        } else {
            (portrait_svg(&email), Source::Gravatar)
        };
        let _ = resolver.insert(&email, svg.as_bytes(), source);
    }
    // Drain the insert notifications: nothing is shown yet.
    while resolver.events.1.try_recv().is_ok() {}
    resolver
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_and_demo_resolvers() {
        let r = demo_resolver(
            &["noreply@codeharbor.example", "priya@northwind.example"],
            None,
        );
        let org = r.lookup(
            &AvatarKey::for_email("noreply@codeharbor.example"),
            AvatarSlot::ListRow,
        );
        let person = r.lookup(
            &AvatarKey::for_email("priya@northwind.example"),
            AvatarSlot::ReaderHeader,
        );
        for found in [&org, &person] {
            if let Lookup::Found(b) = found {
                assert!(b.bgra.iter().any(|x| *x != 0), "something was drawn");
            }
        }
        if let Lookup::Found(b) = &org {
            assert_eq!(b.shape, AvatarShape::RoundedSquare);
            assert_eq!(b.width, AvatarSlot::ListRow.pixels());
        }
        assert_eq!(
            r.lookup(&AvatarKey::for_email("nobody@x.example"), AvatarSlot::Chip),
            Lookup::None
        );

        let delayed = StaticResolver::new(Some(Duration::from_millis(5)));
        delayed
            .insert(
                "a@x.example",
                portrait_svg("a@x.example").as_bytes(),
                Source::Gravatar,
            )
            .unwrap();
        let events = delayed.subscribe();
        while events.try_recv().is_ok() {}
        let key = AvatarKey::for_email("a@x.example");
        assert_eq!(delayed.lookup(&key, AvatarSlot::Chip), Lookup::Pending);
        let event = events.recv_blocking().unwrap();
        assert_eq!(event, AvatarEvent::Resolved { key: key.clone() });
        assert!(matches!(
            delayed.lookup(&key, AvatarSlot::Chip),
            Lookup::Found(_)
        ));
    }
}
