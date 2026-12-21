// Renders the widget's views to PNG files without WidgetKit, so the layout
// can be checked from the command line:
//
//   apple/RumoMailWidget/build.sh preview [snapshot.json] [out-dir]
//
// With a snapshot file it renders that (what the extension would show);
// without, the built-in sample.

import AppKit
import SwiftUI

@MainActor
func render(_ state: SnapshotState, _ size: WidgetSize, _ name: String, _ points: CGSize,
            dark: Bool, to directory: URL) {
    let view = RumoMailWidgetView(state: state, size: size)
        .padding(16)
        .frame(width: points.width, height: points.height)
        .background(
            RoundedRectangle(cornerRadius: 22, style: .continuous)
                .fill(dark ? Color(white: 0.13) : Color(white: 0.96)))
        .environment(\.colorScheme, dark ? .dark : .light)
        // ImageRenderer cannot draw `Link`s; the widget itself keeps them.
        .environment(\.rumomailLinksEnabled, false)
    let renderer = ImageRenderer(content: view)
    renderer.scale = 2
    guard let image = renderer.nsImage, let tiff = image.tiffRepresentation,
          let bitmap = NSBitmapImageRep(data: tiff),
          let png = bitmap.representation(using: .png, properties: [:])
    else {
        FileHandle.standardError.write(Data("could not render \(name)\n".utf8))
        return
    }
    let url = directory.appendingPathComponent("\(name)-\(dark ? "dark" : "light").png")
    try? png.write(to: url)
    print(url.path)
}

@MainActor
func main() {
    let arguments = CommandLine.arguments.dropFirst()
    var state: SnapshotState = .loaded(.sample)
    var out = URL(fileURLWithPath: FileManager.default.currentDirectoryPath)
    var positional: [String] = []
    for argument in arguments { positional.append(argument) }
    if let first = positional.first, first.hasSuffix(".json") {
        state = SnapshotStore.load(from: URL(fileURLWithPath: first)) ?? .missing
        positional.removeFirst()
    }
    if let directory = positional.first {
        out = URL(fileURLWithPath: directory, isDirectory: true)
    }
    try? FileManager.default.createDirectory(at: out, withIntermediateDirectories: true)
    // macOS widget sizes in points.
    let sizes: [(WidgetSize, String, CGSize)] = [
        (.small, "small", CGSize(width: 170, height: 170)),
        (.medium, "medium", CGSize(width: 364, height: 170)),
        (.large, "large", CGSize(width: 364, height: 382)),
    ]
    for (size, name, points) in sizes {
        render(state, size, name, points, dark: true, to: out)
        render(state, size, name, points, dark: false, to: out)
    }
    render(.missing, .medium, "missing", CGSize(width: 364, height: 170), dark: true, to: out)
    render(.missing, .small, "missing-small", CGSize(width: 170, height: 170), dark: false, to: out)
}

MainActor.assumeIsolated { main() }
