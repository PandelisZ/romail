//! Two devices and an account, in memory.

use super::engine::*;
use rumomail_core::{Error, Result};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

/// The server's rules (`src/sync.ts` of the platform).
#[derive(Default)]
pub struct Server {
    items: RefCell<BTreeMap<Key, (u64, Option<Value>)>>,
    rev: Cell<u64>,
    /// Written by somebody else just before the next push arrives.
    meanwhile: RefCell<Vec<(Key, Option<Value>)>>,
    offline: Cell<bool>,
    /// The next push is stored but its answer is lost.
    lose_answer: Cell<bool>,
    refuse: Cell<bool>,
    pushes: Cell<usize>,
}

impl Server {
    pub fn write(&self, key: Key, data: Option<Value>) -> u64 {
        self.rev.set(self.rev.get() + 1);
        self.items.borrow_mut().insert(key, (self.rev.get(), data));
        self.rev.get()
    }

    pub fn get(&self, key: &Key) -> Option<Value> {
        self.items.borrow().get(key).and_then(|(_, d)| d.clone())
    }
}

impl Remote for Server {
    fn pull(&self, since: u64) -> Result<Page> {
        if self.offline.get() {
            return Err(Error::Network("offline".into()));
        }
        let items = self.items.borrow();
        let mut new: Vec<_> = items.iter().filter(|(_, (rev, _))| *rev > since).collect();
        new.sort_by_key(|(_, (rev, _))| *rev);
        let has_more = new.len() > 3;
        new.truncate(3);
        Ok(Page {
            cursor: new.last().map_or(since, |(_, (rev, _))| *rev),
            has_more,
            items: new
                .iter()
                .map(|(key, (rev, data))| {
                    json!({"collection": key.collection, "id": key.id, "rev": rev, "data": data, "updated_at": 1})
                })
                .collect(),
        })
    }

    fn push(&self, changes: &[Change]) -> Result<Vec<Pushed>> {
        self.pushes.set(self.pushes.get() + 1);
        for (key, data) in self.meanwhile.take() {
            self.write(key, data);
        }
        let answers = changes
            .iter()
            .map(|change| {
                if self.refuse.get() {
                    return Pushed::Rejected {
                        reason: "no".into(),
                    };
                }
                let current = self.items.borrow().get(&change.key).cloned();
                match current {
                    Some((rev, data)) if rev != change.base_rev => {
                        if data == change.data {
                            return Pushed::Applied { rev };
                        }
                        Pushed::Conflict {
                            current: Some(RemoteItem {
                                key: change.key.clone(),
                                rev,
                                data,
                            }),
                        }
                    }
                    _ => Pushed::Applied {
                        rev: self.write(change.key.clone(), change.data.clone()),
                    },
                }
            })
            .collect();
        if self.lose_answer.take() {
            return Err(Error::Network("lost".into()));
        }
        Ok(answers)
    }
}

#[derive(Default)]
struct Device {
    items: RefCell<Items>,
    state: RefCell<State>,
    /// `state` as the app stores it.
    rows: RefCell<BTreeMap<String, String>>,
    /// Keys whose value cannot be applied yet.
    waiting: RefCell<Vec<Key>>,
    /// A field this (older) version does not know: dropped when applied.
    unknown_field: Option<&'static str>,
}

impl Local for Device {
    fn snapshot(&self) -> Result<Items> {
        Ok(self.items.borrow().clone())
    }

    fn expendable(&self, key: &Key, copy: &Value) -> Result<bool> {
        Ok(key.collection == Collection::Channel && copy["starter"] == true)
    }

    fn apply(&self, edits: &[Edit]) -> Result<Vec<Outcome>> {
        let mut mine = self.items.borrow_mut();
        Ok(edits
            .iter()
            .map(|Edit { key, to: value, .. }| {
                if self.waiting.borrow().contains(key) {
                    return Outcome {
                        value: mine.get(key).cloned(),
                        complete: false,
                    };
                }
                let mut value = value.clone();
                if let (Some(field), Some(Value::Object(map))) = (self.unknown_field, &mut value) {
                    map.remove(field);
                }
                match &value {
                    Some(value) => mine.insert(key.clone(), value.clone()),
                    None => mine.remove(key),
                };
                Outcome {
                    value,
                    complete: true,
                }
            })
            .collect())
    }
}

impl Device {
    fn try_sync(&self, server: &Server) -> Result<Report> {
        let mut state = self.state.borrow().clone();
        sync(self, server, &mut state, &|state| {
            let mut rows = self.rows.borrow_mut();
            for (key, value) in state.rows_since(&self.state.borrow())? {
                match value {
                    Some(value) => rows.insert(key, value),
                    None => rows.remove(&key),
                };
            }
            let stored = State::from_rows(rows.clone().into_iter().collect())?;
            assert_eq!(stored, *state);
            *self.state.borrow_mut() = stored;
            Ok(())
        })
    }

    fn sync(&self, server: &Server) -> Report {
        self.try_sync(server).unwrap()
    }

    fn set(&self, key: &Key, value: Value) {
        self.items.borrow_mut().insert(key.clone(), value);
    }

    fn delete(&self, key: &Key) {
        self.items.borrow_mut().remove(key);
    }

    fn get(&self, key: &Key) -> Option<Value> {
        self.items.borrow().get(key).cloned()
    }
}

fn ui() -> Key {
    Key::new(Collection::Settings, "ui")
}

fn channel(name: &str) -> Key {
    Key::new(Collection::Channel, name)
}

fn account() -> Key {
    Key::new(Collection::Account, "ada@example.com")
}

/// Two devices that have synced `items`.
fn two_devices(items: &[(Key, Value)]) -> (Server, Device, Device) {
    let (server, a, b) = (Server::default(), Device::default(), Device::default());
    for (key, value) in items {
        a.set(key, value.clone());
    }
    a.sync(&server);
    b.sync(&server);
    assert_eq!(a.items, b.items);
    (server, a, b)
}

#[test]
fn everything_reaches_the_second_device_and_then_it_is_quiet() {
    let items: Vec<_> = (0..120)
        .map(|n| (channel(&format!("c{n}")), json!({"position": n})))
        .collect();
    let (server, a, b) = two_devices(&items);
    assert_eq!(server.pushes.get(), 3, "in batches");
    let pushes = server.pushes.get();
    for device in [&a, &b, &a] {
        assert_eq!(device.sync(&server), Report::default());
        assert!(!has_edits(&device.state.borrow(), &device.items.borrow()));
    }
    assert_eq!(server.pushes.get(), pushes);
}

#[test]
fn edits_on_both_devices_meet() {
    let (server, a, b) = two_devices(&[(ui(), json!({"theme": "dark", "size": 14}))]);
    a.set(&ui(), json!({"theme": "light", "size": 14}));
    b.set(&ui(), json!({"theme": "dark", "size": 16}));
    assert!(has_edits(&a.state.borrow(), &a.items.borrow()));
    a.sync(&server);
    b.sync(&server);
    a.sync(&server);
    let both = Some(json!({"theme": "light", "size": 16}));
    assert_eq!((a.get(&ui()), b.get(&ui())), (both.clone(), both));
}

#[test]
fn an_edit_that_lands_between_pull_and_push_is_merged() {
    let (server, a, _) = two_devices(&[(ui(), json!({"theme": "dark", "size": 14, "font": "x"}))]);
    a.set(&ui(), json!({"theme": "light", "size": 14, "font": "x"}));
    server.meanwhile.borrow_mut().push((
        ui(),
        Some(json!({"theme": "dark", "size": 18, "font": "x"})),
    ));
    a.sync(&server);
    let both = Some(json!({"theme": "light", "size": 18, "font": "x"}));
    assert_eq!((a.get(&ui()), server.get(&ui())), (both.clone(), both));
}

#[test]
fn a_merged_item_is_not_mistaken_for_an_edit_of_everything() {
    // A merges B's size, then conflicts again: B's second size must win.
    let (server, a, b) = two_devices(&[(ui(), json!({"theme": "dark", "size": 14}))]);
    b.set(&ui(), json!({"theme": "dark", "size": 16}));
    b.sync(&server);
    a.set(&ui(), json!({"theme": "light", "size": 14}));
    server
        .meanwhile
        .borrow_mut()
        .push((ui(), Some(json!({"theme": "dark", "size": 20}))));
    a.sync(&server);
    assert_eq!(a.get(&ui()), Some(json!({"theme": "light", "size": 20})));
}

#[test]
fn deleting_travels_and_an_edit_elsewhere_survives_it() {
    let (server, a, b) = two_devices(&[
        (channel("a"), json!({"position": 0})),
        (channel("b"), json!({"position": 1})),
    ]);
    a.delete(&channel("a"));
    a.delete(&channel("b"));
    b.set(&channel("b"), json!({"position": 1, "description": "kept"}));
    assert!(has_edits(&a.state.borrow(), &a.items.borrow()));
    a.sync(&server);
    b.sync(&server);
    a.sync(&server);
    assert_eq!(b.get(&channel("a")), None);
    assert!(b.get(&channel("b")).is_some());
    assert_eq!(a.items, b.items);
    // And it can come back.
    a.set(&channel("a"), json!({"position": 5}));
    a.sync(&server);
    b.sync(&server);
    assert_eq!(b.get(&channel("a")), Some(json!({"position": 5})));
}

#[test]
fn signing_in_on_a_computer_already_in_use_adds_and_never_removes() {
    let (server, a, _) = two_devices(&[
        (account(), json!({"alias": "Work"})),
        (ui(), json!({"theme": "dark"})),
        (channel("old"), json!({"position": 0})),
        (channel("own"), json!({"position": 1})),
    ]);
    a.delete(&account());
    a.delete(&channel("old"));
    a.delete(&channel("own"));
    a.sync(&server);

    let c = Device::default();
    let own = Key::new(Collection::Account, "own@example.com");
    c.set(&own, json!({"alias": "Own"}));
    c.set(&account(), json!({"alias": "Mine"}));
    c.set(&channel("old"), json!({"position": 3, "starter": true}));
    c.set(&channel("own"), json!({"position": 4}));
    c.set(&ui(), json!({"theme": "light", "size": 12}));
    c.sync(&server);
    assert_eq!(c.get(&own), Some(json!({"alias": "Own"})));
    assert_eq!(
        c.get(&account()),
        Some(json!({"alias": "Mine"})),
        "an account is never removed by signing in"
    );
    assert_eq!(c.get(&channel("old")), None, "a deleted channel stays so");
    assert!(c.get(&channel("own")).is_some(), "it may be the only copy");
    assert_eq!(c.get(&ui()), Some(json!({"theme": "dark", "size": 12})));
    a.sync(&server);
    assert_eq!(a.items, c.items);
}

#[test]
fn an_item_that_cannot_be_read_now_is_left_alone() {
    let (server, a, b) = two_devices(&[(channel("a"), json!({"position": 0}))]);
    let key = channel("a");
    a.set(&key, Value::Null);
    assert!(!has_edits(&a.state.borrow(), &a.items.borrow()));
    assert_eq!(a.sync(&server), Report::default());
    b.set(&key, json!({"position": 5}));
    b.sync(&server);
    a.sync(&server);
    assert_eq!(a.get(&key), Some(Value::Null));
    // Readable again: the news that came meanwhile is there.
    a.set(&key, json!({"position": 0}));
    a.sync(&server);
    assert_eq!(a.get(&key), Some(json!({"position": 5})));
    assert_eq!(server.get(&key), a.get(&key));
}

#[test]
fn a_device_that_lost_its_copies_gets_them_again() {
    let (server, a, _) = two_devices(&[
        (ui(), json!({"theme": "light"})),
        (channel("a"), json!({"position": 0})),
    ]);
    a.set(&ui(), json!({"theme": "default"}));
    a.state.borrow_mut().forget(Collection::Settings);
    a.sync(&server);
    assert_eq!(a.get(&ui()), Some(json!({"theme": "light"})));
    assert_eq!(server.get(&ui()), a.get(&ui()));
}

#[test]
fn an_older_version_keeps_fields_it_does_not_know() {
    let server = Server::default();
    server.write(ui(), Some(json!({"theme": "dark", "new": 1})));
    let old = Device {
        unknown_field: Some("new"),
        ..Device::default()
    };
    old.sync(&server);
    assert_eq!(old.get(&ui()), Some(json!({"theme": "dark"})));
    assert_eq!(old.sync(&server), Report::default());
    old.set(&ui(), json!({"theme": "light"}));
    old.sync(&server);
    assert_eq!(server.get(&ui()), Some(json!({"theme": "light", "new": 1})));
    assert_eq!(old.sync(&server), Report::default());
}

#[test]
fn what_cannot_be_applied_yet_is_not_taken_for_a_deletion() {
    let label = Key::new(Collection::Label, "ada@example.com/Travel");
    let (server, a, _) = two_devices(&[(label.clone(), json!({"notify": "none"}))]);
    let c = Device::default();
    c.waiting.borrow_mut().push(label.clone());
    c.sync(&server);
    c.sync(&server);
    assert_eq!(c.get(&label), None);
    assert!(has_pending(&c.state.borrow()));
    assert!(server.get(&label).is_some());
    // The label arrives.
    c.waiting.borrow_mut().clear();
    c.sync(&server);
    assert_eq!(c.get(&label), a.get(&label));
    assert!(!has_pending(&c.state.borrow()));
}

#[test]
fn offline_edits_and_lost_answers_arrive_once() {
    let (server, a, b) = two_devices(&[(ui(), json!({"size": 14}))]);
    server.offline.set(true);
    a.set(&ui(), json!({"size": 15}));
    assert!(a.try_sync(&server).is_err());
    a.set(&ui(), json!({"size": 16}));
    server.offline.set(false);
    server.lose_answer.set(true);
    assert!(a.try_sync(&server).is_err());
    a.sync(&server);
    b.sync(&server);
    assert_eq!(b.get(&ui()), Some(json!({"size": 16})));
    assert_eq!(a.sync(&server), Report::default());
}

#[test]
fn a_refused_item_is_not_sent_over_and_over() {
    let server = Server::default();
    let a = Device::default();
    server.refuse.set(true);
    a.set(&ui(), json!({"size": 1}));
    a.sync(&server);
    let pushes = server.pushes.get();
    a.sync(&server);
    assert_eq!(server.pushes.get(), pushes);
    assert!(!has_edits(&a.state.borrow(), &a.items.borrow()));
    server.refuse.set(false);
    a.set(&ui(), json!({"size": 2}));
    a.sync(&server);
    assert_eq!(server.get(&ui()), Some(json!({"size": 2})));
}

#[test]
fn items_of_a_newer_version_are_left_alone() {
    struct Newer<'a>(&'a Server);
    impl Remote for Newer<'_> {
        fn pull(&self, since: u64) -> Result<Page> {
            let mut page = self.0.pull(since)?;
            page.items
                .push(json!({"collection": "hologram", "id": "x", "rev": 1, "data": {}}));
            Ok(page)
        }
        fn push(&self, changes: &[Change]) -> Result<Vec<Pushed>> {
            self.0.push(changes)
        }
    }
    let (server, a, _) = two_devices(&[(ui(), json!({"size": 14}))]);
    let mut state = a.state.borrow().clone();
    let report = sync(&a, &Newer(&server), &mut state, &|_| Ok(())).unwrap();
    assert_eq!(report, Report::default());
}

/// Random edits on three devices, in random order, sometimes offline: in the
/// end all agree with the server.
#[test]
fn devices_always_converge() {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut random = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for _ in 0..300 {
        let server = Server::default();
        let devices = [Device::default(), Device::default(), Device::default()];
        for _ in 0..40 {
            let device = &devices[random(3) as usize];
            let key = match random(3) {
                0 => ui(),
                1 => channel(["a", "b"][random(2) as usize]),
                _ => Key::new(Collection::Filing, "a@b.com/00"),
            };
            match random(6) {
                0 if key != ui() => device.delete(&key),
                0..3 => {
                    let field = ["x", "y", "z"][random(3) as usize];
                    let mut value = device.get(&key).unwrap_or_else(|| json!({}));
                    value[field] = json!({"by_user": random(2) == 0, "n": random(5)});
                    device.set(&key, value);
                }
                3 => {
                    server.lose_answer.set(random(3) == 0);
                    let _ = device.try_sync(&server);
                    server.lose_answer.set(false);
                }
                _ => {
                    device.sync(&server);
                }
            }
        }
        for _ in 0..3 {
            for device in &devices {
                device.sync(&server);
            }
        }
        let cloud: Items = server
            .items
            .borrow()
            .iter()
            .filter_map(|(k, (_, d))| Some((k.clone(), d.clone()?)))
            .collect();
        for device in &devices {
            assert_eq!(*device.items.borrow(), cloud);
        }
    }
}
