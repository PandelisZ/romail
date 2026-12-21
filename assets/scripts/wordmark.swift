// Renders the word "RumoMail" in the system font to a transparent PNG.
//
//   swift wordmark.swift <out.png> <point-size> <scale> <hex-colour>
//
// The picture is exactly as tall as `point-size * 1.25 * scale` pixels and as
// wide as the text needs. Used by build.sh to compose the wordmark images;
// the app itself sets the name in live text wherever it can.
import AppKit

let args = CommandLine.arguments
guard args.count == 5, let size = Double(args[2]), let scale = Double(args[3]) else {
    FileHandle.standardError.write("usage: wordmark.swift <out.png> <pt> <scale> <hex>\n".data(using: .utf8)!)
    exit(2)
}
let hex = args[4].trimmingCharacters(in: CharacterSet(charactersIn: "#"))
guard hex.count == 6, let rgb = UInt32(hex, radix: 16) else { exit(2) }
let colour = NSColor(
    srgbRed: CGFloat((rgb >> 16) & 0xFF) / 255,
    green: CGFloat((rgb >> 8) & 0xFF) / 255,
    blue: CGFloat(rgb & 0xFF) / 255,
    alpha: 1)

let font = NSFont.systemFont(ofSize: CGFloat(size), weight: .semibold)
let text = NSAttributedString(
    string: "RumoMail",
    attributes: [.font: font, .foregroundColor: colour, .kern: -0.01 * size])
let bounds = text.size()
let height = (size * 1.25).rounded(.up)
let width = bounds.width.rounded(.up) + 2

let rep = NSBitmapImageRep(
    bitmapDataPlanes: nil,
    pixelsWide: Int(Double(width) * scale), pixelsHigh: Int(height * scale),
    bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
    colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
rep.size = NSSize(width: width, height: CGFloat(height))
NSGraphicsContext.saveGraphicsState()
NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
text.draw(at: NSPoint(x: 1, y: (CGFloat(height) - bounds.height) / 2))
NSGraphicsContext.restoreGraphicsState()
try rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: args[1]))
