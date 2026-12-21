// The WidgetKit extension: one widget, three sizes, fed by the snapshot file
// RumoMail writes. RumoMail asks WidgetKit to reload the timeline whenever the
// snapshot changes; the 15 minute refresh below is only a fallback (and
// keeps the relative times fresh).

import SwiftUI
import WidgetKit

struct RumoMailEntry: TimelineEntry {
    var date: Date
    var state: SnapshotState
}

struct RumoMailProvider: TimelineProvider {
    func placeholder(in context: Context) -> RumoMailEntry {
        RumoMailEntry(date: Date(), state: .loaded(.sample))
    }

    func getSnapshot(in context: Context, completion: @escaping (RumoMailEntry) -> Void) {
        // The gallery shows sample data, never the user's mail.
        let state: SnapshotState = context.isPreview ? .loaded(.sample) : SnapshotStore.load()
        completion(RumoMailEntry(date: Date(), state: state))
    }

    func getTimeline(in context: Context, completion: @escaping (Timeline<RumoMailEntry>) -> Void) {
        let now = Date()
        let entry = RumoMailEntry(date: now, state: SnapshotStore.load())
        completion(Timeline(entries: [entry], policy: .after(now.addingTimeInterval(15 * 60))))
    }
}

struct RumoMailWidgetEntryView: View {
    @Environment(\.widgetFamily) private var family
    var entry: RumoMailEntry

    var body: some View {
        let size: WidgetSize =
            switch family {
            case .systemSmall: .small
            case .systemLarge, .systemExtraLarge: .large
            default: .medium
            }
        let content = RumoMailWidgetView(state: entry.state, size: size, now: entry.date)
            // Tapping empty space (and the whole small widget) opens the Inbox.
            .widgetURL(RumoMailLink.inbox)
        if #available(macOS 14, *) {
            content.containerBackground(.fill.tertiary, for: .widget)
        } else {
            content.padding().background(.tertiary)
        }
    }
}

struct RumoMailWidget: Widget {
    // Must match `rumomail_core::platform::WIDGET_KIND`.
    let kind = "RumoMailWidget"

    var body: some WidgetConfiguration {
        StaticConfiguration(kind: kind, provider: RumoMailProvider()) { entry in
            RumoMailWidgetEntryView(entry: entry)
        }
        .configurationDisplayName("RumoMail")
        .description("Unread count and the latest threads of your accounts.")
        .supportedFamilies([.systemSmall, .systemMedium, .systemLarge])
    }
}

@main
struct RumoMailWidgetBundle: WidgetBundle {
    var body: some Widget {
        RumoMailWidget()
    }
}
