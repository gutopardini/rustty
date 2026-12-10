import AppKit

let width = 640
let height = 352
let canvas = NSRect(x: 0, y: 0, width: width, height: height)

func color(_ hex: UInt32, alpha: CGFloat = 1) -> NSColor {
    NSColor(
        srgbRed: CGFloat((hex >> 16) & 255) / 255,
        green: CGFloat((hex >> 8) & 255) / 255,
        blue: CGFloat(hex & 255) / 255,
        alpha: alpha
    )
}

// Measure the artwork from the top, as Finder does for its icon positions.
func rect(_ x: CGFloat, _ top: CGFloat, _ w: CGFloat, _ h: CGFloat) -> NSRect {
    NSRect(x: x, y: CGFloat(height) - top - h, width: w, height: h)
}

func centerText(_ text: String, size: CGFloat, weight: NSFont.Weight, ink: NSColor, top: CGFloat) {
    let label = NSAttributedString(string: text, attributes: [
        .font: NSFont.systemFont(ofSize: size, weight: weight),
        .foregroundColor: ink
    ])
    let measured = label.size()
    let frame = rect((CGFloat(width) - measured.width) / 2, top, measured.width, measured.height)
    label.draw(at: frame.origin)
}

func drawBackground(scale: Int, output: URL) throws {
    let bitmap = NSBitmapImageRep(
        bitmapDataPlanes: nil, pixelsWide: width * scale, pixelsHigh: height * scale,
        bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
        colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0
    )!
    NSGraphicsContext.saveGraphicsState()
    let context = NSGraphicsContext(bitmapImageRep: bitmap)!
    NSGraphicsContext.current = context
    context.cgContext.scaleBy(x: CGFloat(scale), y: CGFloat(scale))

    NSGradient(starting: color(0x292B30), ending: color(0x131619))!.draw(in: canvas, angle: -90)
    let inset = NSBezierPath(roundedRect: rect(13, 13, 614, 326), xRadius: 18, yRadius: 18)
    color(0xFFFFFF, alpha: 0.09).setStroke()
    inset.stroke()

    centerText("Rustty", size: 42, weight: .bold, ink: color(0xEDEAE4), top: 36)
    centerText("Drag Rustty to Applications", size: 16, weight: .medium, ink: color(0xB6B8BB), top: 94)

    for center in [168.0, 472.0] {
        let tile = NSBezierPath(roundedRect: rect(center - 76, 139, 152, 152), xRadius: 26, yRadius: 26)
        // Finder draws its own dark labels over picture backgrounds.
        NSGradient(starting: color(0xB0BAC5), ending: color(0x929EAD))!.draw(in: tile, angle: -90)
        color(0xFFFFFF, alpha: 0.25).setStroke()
        tile.stroke()
    }

    let arrow = NSBezierPath()
    let midY = CGFloat(height) - 210
    arrow.move(to: NSPoint(x: 284, y: midY))
    arrow.line(to: NSPoint(x: 354, y: midY))
    arrow.move(to: NSPoint(x: 340, y: midY + 13))
    arrow.line(to: NSPoint(x: 354, y: midY))
    arrow.line(to: NSPoint(x: 340, y: midY - 13))
    arrow.lineWidth = 3
    arrow.lineCapStyle = .round
    arrow.lineJoinStyle = .round
    color(0xF0A77D).setStroke()
    arrow.stroke()

    NSGraphicsContext.restoreGraphicsState()
    try bitmap.representation(using: .png, properties: [:])!.write(to: output)
}

let output = URL(fileURLWithPath: CommandLine.arguments[1])
let retina = output.deletingPathExtension().path + "@2x.png"
try drawBackground(scale: 1, output: output)
try drawBackground(scale: 2, output: URL(fileURLWithPath: retina))
