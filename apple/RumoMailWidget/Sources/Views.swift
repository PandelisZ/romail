// The widget's SwiftUI views. Plain SwiftUI (no WidgetKit types), so the
// same code is rendered by the extension and by the command-line preview
// tool in ../Preview.

import AppKit
import SwiftUI

enum WidgetSize {
    case small, medium, large
}

/// Whether rows are wrapped in `Link`s. True in the widget; the preview tool
/// turns it off because `ImageRenderer` cannot draw links.
private struct LinksEnabledKey: EnvironmentKey {
    static let defaultValue = true
}

extension EnvironmentValues {
    var rumomailLinksEnabled: Bool {
        get { self[LinksEnabledKey.self] }
        set { self[LinksEnabledKey.self] = newValue }
    }
}

/// A `Link` when links are enabled and the URL is valid, else just the label.
struct MaybeLink<Label: View>: View {
    @Environment(\.rumomailLinksEnabled) private var enabled
    var url: URL?
    @ViewBuilder var label: () -> Label

    var body: some View {
        if enabled, let url {
            Link(destination: url, label: label)
        } else {
            label()
        }
    }
}

extension Color {
    /// `#rrggbb`; falls back to the accent colour for anything else.
    init(hex: String) {
        let text = hex.trimmingCharacters(in: .whitespaces).dropFirst(hex.hasPrefix("#") ? 1 : 0)
        guard text.count == 6, let value = UInt32(text, radix: 16) else {
            self = .accentColor
            return
        }
        self.init(
            .sRGB,
            red: Double((value >> 16) & 0xff) / 255,
            green: Double((value >> 8) & 0xff) / 255,
            blue: Double(value & 0xff) / 255,
            opacity: 1)
    }
}

/// "4m", "2h", "3d", then a short date.
func relativeTime(_ date: Date, now: Date = Date()) -> String {
    let seconds = max(0, now.timeIntervalSince(date))
    switch seconds {
    case ..<60: return "now"
    case ..<3600: return "\(Int(seconds / 60))m"
    case ..<86_400: return "\(Int(seconds / 3600))h"
    case ..<(7 * 86_400): return "\(Int(seconds / 86_400))d"
    default:
        let formatter = DateFormatter()
        formatter.dateFormat = "d MMM"
        return formatter.string(from: date)
    }
}

func unreadText(_ count: Int) -> String {
    count > 9999 ? "9999+" : "\(count)"
}

struct RumoMailWidgetView: View {
    var state: SnapshotState
    var size: WidgetSize
    var now: Date = Date()

    var body: some View {
        switch state {
        case .loaded(let snapshot):
            if snapshot.accounts.isEmpty {
                MessageView(title: "No accounts", detail: "Add an account in RumoMail.")
            } else {
                switch size {
                case .small: SmallView(snapshot: snapshot)
                case .medium: MediumView(snapshot: snapshot, now: now)
                case .large: LargeView(snapshot: snapshot, now: now)
                }
            }
        case .missing:
            MessageView(title: "RumoMail", detail: "Open RumoMail to see your mail here.")
        case .unsupported:
            MessageView(title: "Update needed", detail: "This widget is older than RumoMail.")
        }
    }
}

/// The brand picture for the widget's message states (no snapshot yet, no
/// account, update needed): `assets/widget/widget-placeholder*.png`, which
/// `build.sh appex` copies into the extension's Resources. Looked up in the
/// bundle first; the command-line preview has no bundle and names the
/// directory in `RUMOMAIL_WIDGET_ASSETS`. `nil` when the files are not there.
func placeholderImage(dark: Bool) -> NSImage? {
    let name = dark ? "widget-placeholder-dark" : "widget-placeholder"
    if let image = Bundle.main.image(forResource: name) {
        return image
    }
    let environment = ProcessInfo.processInfo.environment
    // ROMAIL_WIDGET_ASSETS: the name before the rename to RumoMail.
    guard let directory = environment["RUMOMAIL_WIDGET_ASSETS"] ?? environment["ROMAIL_WIDGET_ASSETS"] else {
        return nil
    }
    let base = URL(fileURLWithPath: directory, isDirectory: true)
    for file in ["\(name)@2x.png", "\(name).png"] {
        if let image = NSImage(contentsOf: base.appendingPathComponent(file)) {
            return image
        }
    }
    return nil
}

/// The placeholder picture, for the appearance the widget is drawn in. A
/// build without the picture falls back to a plain envelope glyph.
struct PlaceholderArt: View {
    @Environment(\.colorScheme) private var scheme
    var side: CGFloat = 48

    var body: some View {
        if let image = placeholderImage(dark: scheme == .dark) {
            Image(nsImage: image)
                .resizable()
                .interpolation(.high)
                .aspectRatio(contentMode: .fit)
                .frame(width: side, height: side)
                .accessibilityHidden(true)
        } else {
            Image(systemName: "envelope.fill")
                .font(.system(size: 20, weight: .semibold))
                .foregroundStyle(.tint)
                .accessibilityHidden(true)
        }
    }
}

struct MessageView: View {
    var title: String
    var detail: String

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            PlaceholderArt()
            Text(title).font(.system(size: 14, weight: .semibold))
            Text(detail)
                .font(.system(size: 12))
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }
}

struct Header: View {
    var total: Int
    var compose: URL?

    var body: some View {
        HStack(spacing: 6) {
            Image(systemName: "envelope.fill")
                .font(.system(size: 11, weight: .semibold))
                .foregroundStyle(.tint)
            Text("RumoMail")
                .font(.system(size: 12, weight: .semibold))
                .foregroundStyle(.secondary)
            Spacer(minLength: 4)
            if let compose {
                MaybeLink(url: compose) {
                    Image(systemName: "square.and.pencil")
                        .font(.system(size: 14, weight: .medium))
                        .foregroundStyle(.tint)
                        .accessibilityLabel("Compose")
                }
            }
        }
    }
}

struct AccountChip: View {
    var account: WidgetAccount

    var body: some View {
        HStack(spacing: 5) {
            Circle().fill(Color(hex: account.color)).frame(width: 7, height: 7)
            Text(account.label)
                .font(.system(size: 11, weight: .medium))
                .lineLimit(1)
                .truncationMode(.tail)
            Spacer(minLength: 2)
            Text(unreadText(account.unread))
                .font(.system(size: 11, weight: .semibold).monospacedDigit())
                .foregroundStyle(account.unread > 0 ? .primary : .secondary)
        }
    }
}

struct SmallView: View {
    var snapshot: WidgetSnapshot

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Header(total: snapshot.total_unread, compose: nil)
            Spacer(minLength: 2)
            Text(unreadText(snapshot.total_unread))
                .font(.system(size: 40, weight: .bold, design: .rounded).monospacedDigit())
                .minimumScaleFactor(0.5)
                .lineLimit(1)
            Text(snapshot.total_unread == 1 ? "unread thread" : "unread threads")
                .font(.system(size: 11))
                .foregroundStyle(.secondary)
            Spacer(minLength: 6)
            VStack(spacing: 3) {
                ForEach(snapshot.accounts.prefix(3)) { account in
                    AccountChip(account: account)
                }
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }
}

struct ThreadRow: View {
    var account: WidgetAccount
    var thread: WidgetThread
    var showSnippet: Bool
    var showAccount: Bool
    var now: Date

    var body: some View {
        MaybeLink(url: thread.link) {
            HStack(alignment: .top, spacing: 7) {
                // The account's colour marks the row, as in the app's unified lists.
                RoundedRectangle(cornerRadius: 1.5)
                    .fill(Color(hex: account.color))
                    .frame(width: 3)
                VStack(alignment: .leading, spacing: 1) {
                    HStack(spacing: 4) {
                        if thread.unread {
                            Circle().fill(.tint).frame(width: 5, height: 5)
                        }
                        Text(thread.sender.isEmpty ? "(unknown sender)" : thread.sender)
                            .font(.system(size: 12, weight: thread.unread ? .semibold : .regular))
                            .foregroundStyle(.primary)
                            .lineLimit(1)
                        Spacer(minLength: 4)
                        if showAccount {
                            Text(account.label)
                                .font(.system(size: 10))
                                .foregroundStyle(.tertiary)
                                .lineLimit(1)
                        }
                        Text(relativeTime(thread.when, now: now))
                            .font(.system(size: 10).monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                    Text(thread.subject.isEmpty ? "(no subject)" : thread.subject)
                        .font(.system(size: 11))
                        .foregroundStyle(thread.unread ? .primary : .secondary)
                        .lineLimit(1)
                    if showSnippet, !thread.snippet.isEmpty {
                        Text(thread.snippet)
                            .font(.system(size: 10))
                            .foregroundStyle(.tertiary)
                            .lineLimit(1)
                    }
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .fixedSize(horizontal: false, vertical: true)
        }
    }
}

struct MediumView: View {
    var snapshot: WidgetSnapshot
    var now: Date

    var body: some View {
        HStack(alignment: .top, spacing: 12) {
            VStack(alignment: .leading, spacing: 0) {
                Header(total: snapshot.total_unread, compose: nil)
                Spacer(minLength: 2)
                Text(unreadText(snapshot.total_unread))
                    .font(.system(size: 34, weight: .bold, design: .rounded).monospacedDigit())
                    .minimumScaleFactor(0.5)
                    .lineLimit(1)
                Text("unread")
                    .font(.system(size: 11))
                    .foregroundStyle(.secondary)
                Spacer(minLength: 6)
                VStack(spacing: 3) {
                    ForEach(snapshot.accounts.prefix(3)) { account in
                        AccountChip(account: account)
                    }
                }
            }
            .frame(width: 104)

            VStack(alignment: .leading, spacing: 6) {
                let rows = snapshot.latest(3)
                if rows.isEmpty {
                    Text("Inbox zero")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                } else {
                    ForEach(rows, id: \.thread.id) { row in
                        ThreadRow(
                            account: row.account, thread: row.thread, showSnippet: false,
                            showAccount: false, now: now)
                    }
                }
                Spacer(minLength: 0)
            }
            .frame(maxWidth: .infinity, alignment: .topLeading)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }
}

struct LargeView: View {
    var snapshot: WidgetSnapshot
    var now: Date

    /// Rows per account so the whole thing fits: 7 rows in total.
    private var plan: [(account: WidgetAccount, threads: [WidgetThread])] {
        let accounts = Array(snapshot.accounts.prefix(3))
        guard !accounts.isEmpty else { return [] }
        let budget = max(1, 7 - (accounts.count - 1))
        var share = Array(repeating: budget / accounts.count, count: accounts.count)
        for index in 0..<(budget % accounts.count) { share[index] += 1 }
        // Hand rows an account cannot use to the ones that can.
        var spare = 0
        for (index, account) in accounts.enumerated() where account.threads.count < share[index] {
            spare += share[index] - account.threads.count
            share[index] = account.threads.count
        }
        for (index, account) in accounts.enumerated() where spare > 0 {
            let extra = min(spare, account.threads.count - share[index])
            if extra > 0 {
                share[index] += extra
                spare -= extra
            }
        }
        return accounts.enumerated().map { index, account in
            (account: account, threads: Array(account.threads.prefix(share[index])))
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(unreadText(snapshot.total_unread))
                    .font(.system(size: 26, weight: .bold, design: .rounded).monospacedDigit())
                Text("unread")
                    .font(.system(size: 12))
                    .foregroundStyle(.secondary)
                Spacer()
                Header(total: snapshot.total_unread, compose: snapshot.composeLink)
                    .fixedSize()
            }
            ForEach(plan, id: \.account.id) { section in
                VStack(alignment: .leading, spacing: 5) {
                    HStack(spacing: 5) {
                        Circle().fill(Color(hex: section.account.color))
                            .frame(width: 8, height: 8)
                        Text(section.account.label)
                            .font(.system(size: 11, weight: .semibold))
                            .lineLimit(1)
                        Text(unreadText(section.account.unread))
                            .font(.system(size: 10, weight: .semibold).monospacedDigit())
                            .padding(.horizontal, 5)
                            .padding(.vertical, 1)
                            .background(
                                Capsule().fill(Color(hex: section.account.color).opacity(0.22)))
                        Spacer()
                    }
                    if section.threads.isEmpty {
                        Text("Nothing in the Inbox")
                            .font(.system(size: 11))
                            .foregroundStyle(.tertiary)
                    }
                    ForEach(section.threads) { thread in
                        ThreadRow(
                            account: section.account, thread: thread, showSnippet: true,
                            showAccount: false, now: now)
                    }
                }
            }
            Spacer(minLength: 0)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }
}
