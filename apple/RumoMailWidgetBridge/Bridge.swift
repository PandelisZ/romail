// WidgetKit has no C or Objective-C interface, so the Rust app cannot call
// `WidgetCenter` directly. This file is compiled into a small dynamic
// library that ships in RumoMail.app/Contents/Frameworks and is loaded on
// demand by `rumomail_platform::widget` (dlopen + dlsym).
//
// It must run inside the app's own process: WidgetCenter identifies the
// caller by its bundle, and only the containing app may reload its widgets.

import Foundation
import WidgetKit

/// Reload the timelines of the widget with the given `kind`
/// (NUL-terminated UTF-8). A null or empty kind reloads all of them.
@_cdecl("rumomail_widget_reload_timelines")
public func rumomailWidgetReloadTimelines(_ kind: UnsafePointer<CChar>?) {
    let name = kind.map { String(cString: $0) } ?? ""
    if name.isEmpty {
        WidgetCenter.shared.reloadAllTimelines()
    } else {
        WidgetCenter.shared.reloadTimelines(ofKind: name)
    }
}

/// Number of widgets of this app the user has placed, reported through the
/// callback (-1 on error). Lets the app skip snapshot work when no widget is
/// in use, and lets the bundle script check that WidgetKit sees the
/// extension.
@_cdecl("rumomail_widget_count_configurations")
public func rumomailWidgetCountConfigurations(
    _ callback: @escaping @convention(c) (Int32) -> Void
) {
    WidgetCenter.shared.getCurrentConfigurations { result in
        switch result {
        case .success(let widgets): callback(Int32(widgets.count))
        case .failure: callback(-1)
        }
    }
}
