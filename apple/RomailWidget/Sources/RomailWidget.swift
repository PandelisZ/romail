// The WidgetKit extension: one widget, three sizes, fed by the snapshot file
// Romail writes. Romail asks WidgetKit to reload the timeline whenever the
// snapshot changes; the 15 minute refresh below is only a fallback (and
// keeps the relative times fresh).

import SwiftUI
import WidgetKit

struct RomailEntry: TimelineEntry {
    var date: Date
    var state: SnapshotState
}

struct RomailProvider: TimelineProvider {
    func placeholder(in context: Context) -> RomailEntry {
        RomailEntry(date: Date(), state: .loaded(.sample))
    }

    func getSnapshot(in context: Context, completion: @escaping (RomailEntry) -> Void) {
        // The gallery shows sample data, never the user's mail.
        let state: SnapshotState = context.isPreview ? .loaded(.sample) : SnapshotStore.load()
        completion(RomailEntry(date: Date(), state: state))
    }

    func getTimeline(in context: Context, completion: @escaping (Timeline<RomailEntry>) -> Void) {
        let now = Date()
        let entry = RomailEntry(date: now, state: SnapshotStore.load())
        completion(Timeline(entries: [entry], policy: .after(now.addingTimeInterval(15 * 60))))
    }
}

struct RomailWidgetEntryView: View {
    @Environment(\.widgetFamily) private var family
    var entry: RomailEntry

    var body: some View {
        let size: WidgetSize =
            switch family {
            case .systemSmall: .small
            case .systemLarge, .systemExtraLarge: .large
            default: .medium
            }
        let content = RomailWidgetView(state: entry.state, size: size, now: entry.date)
            // Tapping empty space (and the whole small widget) opens the Inbox.
            .widgetURL(RomailLink.inbox)
        if #available(macOS 14, *) {
            content.containerBackground(.fill.tertiary, for: .widget)
        } else {
            content.padding().background(.tertiary)
        }
    }
}

struct RomailWidget: Widget {
    // Must match `romail_core::platform::WIDGET_KIND`.
    let kind = "RomailWidget"

    var body: some WidgetConfiguration {
        StaticConfiguration(kind: kind, provider: RomailProvider()) { entry in
            RomailWidgetEntryView(entry: entry)
        }
        .configurationDisplayName("Romail")
        .description("Unread count and the latest threads of your accounts.")
        .supportedFamilies([.systemSmall, .systemMedium, .systemLarge])
    }
}

@main
struct RomailWidgetBundle: WidgetBundle {
    var body: some Widget {
        RomailWidget()
    }
}
