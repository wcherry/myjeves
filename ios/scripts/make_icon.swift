// Draws the app icon: a white "J" on a navy gradient, 1024×1024, opaque.
//   swift scripts/make_icon.swift Jeeves/Assets.xcassets/AppIcon.appiconset/AppIcon.png
import AppKit

let size = 1024
let space = CGColorSpace(name: CGColorSpace.sRGB)!
let ctx = CGContext(data: nil, width: size, height: size, bitsPerComponent: 8, bytesPerRow: 0, space: space,
                    bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)!
let gradient = CGGradient(colorsSpace: space, colors: [
    CGColor(srgbRed: 0.20, green: 0.32, blue: 0.58, alpha: 1),
    CGColor(srgbRed: 0.07, green: 0.12, blue: 0.26, alpha: 1),
] as CFArray, locations: [0, 1])!
ctx.drawLinearGradient(gradient, start: CGPoint(x: 0, y: CGFloat(size)), end: .zero, options: [])

NSGraphicsContext.saveGraphicsState()
NSGraphicsContext.current = NSGraphicsContext(cgContext: ctx, flipped: false)
let font = NSFont(name: "Georgia-Bold", size: 640) ?? NSFont.boldSystemFont(ofSize: 640)
let text = NSAttributedString(string: "J", attributes: [.font: font, .foregroundColor: NSColor.white])
let bounds = text.size()
text.draw(at: NSPoint(x: (CGFloat(size) - bounds.width) / 2, y: (CGFloat(size) - bounds.height) / 2 + 20))
NSGraphicsContext.restoreGraphicsState()

let rep = NSBitmapImageRep(cgImage: ctx.makeImage()!)
try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: CommandLine.arguments[1]))
