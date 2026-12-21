// The snapshot RumoMail writes for the widget, and where to find it.
//
// The JSON shape is pinned by a test in rumomail-core
// (`platform::tests::widget_snapshot_json_shape_is_pinned`); change both
// sides together and bump `supportedVersion`.
//
// The extension only ever reads this one file. It has no network, database
// or Keychain access. Everything in it is untrusted e-mail text and is shown
// as plain text. RumoMail strips one-time codes before writing.

import Foundation
import os

/// Diagnostics only: where the snapshot came from and how big it is. Never
/// any mail text.
let widgetLog = Logger(subsystem: "com.rumomail.app.widget", category: "snapshot")

struct WidgetThread: Codable, Hashable, Identifiable {
    var thread_id: String
    var sender: String
    var subject: String
    var snippet: String
    /// Unix milliseconds.
    var date: Int64
    var unread: Bool
    var url: String

    var id: String { url }
    var when: Date { Date(timeIntervalSince1970: Double(date) / 1000) }
    /// Only `rumomail://` links are ever opened.
    var link: URL? { RumoMailLink.validated(url) }
}

struct WidgetAccount: Codable, Hashable, Identifiable {
    var id: Int64
    var email: String
    var label: String
    var color: String
    var unread: Int
    var threads: [WidgetThread]
}

struct WidgetSnapshot: Codable, Hashable {
    static let supportedVersion = 1
    /// Larger files are not read at all.
    static let maxBytes = 512 * 1024

    var version: Int
    var generated_at: Int64
    var total_unread: Int
    var accounts: [WidgetAccount]
    var compose_url: String

    var composeLink: URL? { RumoMailLink.validated(compose_url) }

    /// Newest threads across all accounts, each paired with its account.
    func latest(_ limit: Int) -> [(account: WidgetAccount, thread: WidgetThread)] {
        accounts
            .flatMap { account in account.threads.map { (account: account, thread: $0) } }
            .sorted { $0.thread.date > $1.thread.date }
            .prefix(limit)
            .map { $0 }
    }
}

enum RumoMailLink {
    static let inbox = URL(string: "rumomail://inbox")!

    static func validated(_ text: String) -> URL? {
        guard text.utf8.count <= 4096, let url = URL(string: text),
              url.scheme?.lowercased() == "rumomail"
        else { return nil }
        return url
    }
}

enum SnapshotState {
    case loaded(WidgetSnapshot)
    /// No file yet: RumoMail has not run, or no account is signed in.
    case missing
    /// A file from a newer RumoMail that this widget does not understand.
    case unsupported
}

enum SnapshotStore {
    static let fileName = "widget-snapshot.json"
    /// Info.plist key holding the App Group id of a team-signed build.
    static let appGroupKey = "RumoMailAppGroup"

    /// The user's real home directory. Inside the sandbox `NSHomeDirectory()`
    /// is the extension's container, so ask the user database instead.
    static var realHome: URL? {
        guard let pw = getpwuid(getuid()), let dir = pw.pointee.pw_dir else { return nil }
        return URL(fileURLWithPath: String(cString: dir), isDirectory: true)
    }

    /// Where the snapshot may be, best first:
    /// 1. the App Group container (team-signed builds);
    /// 2. `~/Library/Application Support/Romail/widget-snapshot.json`, which
    ///    the ad-hoc build's entitlements open read-only.
    static var candidates: [URL] {
        var urls: [URL] = []
        if let group = Bundle.main.object(forInfoDictionaryKey: appGroupKey) as? String,
           !group.isEmpty,
           let container = FileManager.default
               .containerURL(forSecurityApplicationGroupIdentifier: group)
        {
            urls.append(container.appendingPathComponent(fileName))
        }
        if let home = realHome {
            urls.append(
                home.appendingPathComponent("Library/Application Support/Romail")
                    .appendingPathComponent(fileName))
        }
        return urls
    }

    static func load() -> SnapshotState {
        for (index, url) in candidates.enumerated() {
            if let state = load(from: url) {
                switch state {
                case .loaded(let snapshot):
                    widgetLog.notice(
                        "snapshot loaded from candidate \(index): \(snapshot.accounts.count) accounts, \(snapshot.total_unread) unread")
                case .unsupported:
                    widgetLog.notice("snapshot at candidate \(index) has an unsupported version")
                case .missing:
                    break
                }
                return state
            }
        }
        widgetLog.notice("no readable snapshot (\(candidates.count) candidates)")
        return .missing
    }

    /// `nil` when there is no readable file at `url`.
    static func load(from url: URL) -> SnapshotState? {
        guard let attributes = try? FileManager.default.attributesOfItem(atPath: url.path),
              let size = attributes[.size] as? Int, size > 0, size <= WidgetSnapshot.maxBytes,
              let data = try? Data(contentsOf: url)
        else { return nil }
        // Check the version before decoding the rest.
        struct Header: Decodable { var version: Int }
        guard let header = try? JSONDecoder().decode(Header.self, from: data) else { return nil }
        guard header.version == WidgetSnapshot.supportedVersion else { return .unsupported }
        guard let snapshot = try? JSONDecoder().decode(WidgetSnapshot.self, from: data) else {
            return nil
        }
        return .loaded(snapshot)
    }
}

extension WidgetSnapshot {
    /// Sample data for the widget gallery and previews.
    static var sample: WidgetSnapshot {
        let now = Int64(Date().timeIntervalSince1970 * 1000)
        func thread(_ id: String, _ account: String, _ sender: String, _ subject: String,
                    _ snippet: String, _ minutes: Int64, _ unread: Bool) -> WidgetThread {
            WidgetThread(
                thread_id: id, sender: sender, subject: subject, snippet: snippet,
                date: now - minutes * 60_000, unread: unread,
                url: "rumomail://thread/\(account)/\(id)")
        }
        return WidgetSnapshot(
            version: supportedVersion,
            generated_at: now,
            total_unread: 15,
            accounts: [
                WidgetAccount(
                    id: 1, email: "ada@example.com", label: "Work", color: "#4a86e8", unread: 12,
                    threads: [
                        thread("w1", "ada%40example.com", "Grace Hopper", "Q3 planning doc",
                               "I left comments on the roadmap section.", 4, true),
                        thread("w2", "ada%40example.com", "Linus Torvalds", "Re: patch series v4",
                               "Applied, thanks. One nit on the error path.", 55, false),
                        thread("w3", "ada%40example.com", "CI", "Build #20418 passed",
                               "All 412 tests passed in 3m 12s.", 130, false),
                    ]),
                WidgetAccount(
                    id: 2, email: "ada@home.example", label: "Personal", color: "#e8710a",
                    unread: 3,
                    threads: [
                        thread("p1", "ada%40home.example", "Mum", "Sunday lunch",
                               "Are you coming on Sunday? Dad is making the roast.", 20, true),
                        thread("p2", "ada%40home.example", "Alpine Ski House",
                               "Your booking is confirmed",
                               "We look forward to welcoming you.", 300, false),
                    ]),
            ],
            compose_url: "rumomail://compose")
    }
}
