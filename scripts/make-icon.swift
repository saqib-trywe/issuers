// SPDX-License-Identifier: GPL-3.0-only
//
// Draws the app icon and writes assets/AppIcon.icns. Run from the repository
// root: `swift scripts/make-icon.swift`. The .icns is committed, so this only
// needs running to change the design.
//
// Geometry follows Apple's macOS icon template: a 1024 canvas, an 824 body
// centred in it with continuous (superellipse) corners, and a soft drop shadow
// in the 100pt margin. The motif is three issues whose status rings read Done,
// Doing and Todo.

import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

let canvas = 1024
let ctx = CGContext(
    data: nil, width: canvas, height: canvas, bitsPerComponent: 8, bytesPerRow: 0,
    space: CGColorSpace(name: CGColorSpace.displayP3)!,
    bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!

func rgb(_ hex: UInt32, _ alpha: CGFloat = 1) -> CGColor {
    CGColor(
        red: CGFloat((hex >> 16) & 0xff) / 255, green: CGFloat((hex >> 8) & 0xff) / 255,
        blue: CGFloat(hex & 0xff) / 255, alpha: alpha)
}

/// Apple's icon shape is a superellipse, not a rounded rectangle; n = 4 is close to
/// it at every icon size (5 reads as boxy).
func squircle(centre: CGPoint, half: CGFloat, n: CGFloat = 4) -> CGPath {
    let path = CGMutablePath()
    for step in 0...720 {
        let t = CGFloat(step) / 720 * 2 * .pi
        let (c, s) = (cos(t), sin(t))
        let x = centre.x + half * (c < 0 ? -1 : 1) * pow(abs(c), 2 / n)
        let y = centre.y + half * (s < 0 ? -1 : 1) * pow(abs(s), 2 / n)
        step == 0 ? path.move(to: CGPoint(x: x, y: y)) : path.addLine(to: CGPoint(x: x, y: y))
    }
    path.closeSubpath()
    return path
}

let body = squircle(centre: CGPoint(x: 512, y: 512), half: 412)

// Shadow, as in the template: below the body, soft, never a hard edge.
ctx.saveGState()
ctx.setShadow(offset: CGSize(width: 0, height: -12), blur: 28, color: rgb(0x000000, 0.3))
ctx.addPath(body)
ctx.setFillColor(rgb(0x3b34c4))
ctx.fillPath()
ctx.restoreGState()

// Body: lit from above, lighter at the top.
ctx.saveGState()
ctx.addPath(body)
ctx.clip()
let gradient = CGGradient(
    colorsSpace: nil, colors: [rgb(0x6e7bff), rgb(0x3b2fc0)] as CFArray, locations: [0, 1])!
ctx.drawLinearGradient(
    gradient, start: CGPoint(x: 512, y: 924), end: CGPoint(x: 512, y: 100), options: [])
ctx.restoreGState()

let white = rgb(0xffffff)
let radius: CGFloat = 50
let ring: CGFloat = 14
let glyphX: CGFloat = 326  // rows span 276...748, centred

func bar(y: CGFloat, length: CGFloat, alpha: CGFloat) {
    let rect = CGRect(x: glyphX + 92, y: y - 22, width: length, height: 44)
    ctx.addPath(CGPath(roundedRect: rect, cornerWidth: 22, cornerHeight: 22, transform: nil))
    ctx.setFillColor(rgb(0xffffff, alpha))
    ctx.fillPath()
}

func ringAt(_ y: CGFloat) {
    ctx.setStrokeColor(white)
    ctx.setLineWidth(ring)
    ctx.strokeEllipse(
        in: CGRect(x: glyphX - radius, y: y - radius, width: 2 * radius, height: 2 * radius)
            .insetBy(dx: ring / 2, dy: ring / 2))
}

// Done: a filled disc with the check cut out in the body colour.
let doneY: CGFloat = 652
ctx.setFillColor(white)
ctx.fillEllipse(in: CGRect(x: glyphX - radius, y: doneY - radius, width: 2 * radius, height: 2 * radius))
ctx.setStrokeColor(rgb(0x5560f0))
ctx.setLineWidth(13)
ctx.setLineCap(.round)
ctx.setLineJoin(.round)
ctx.move(to: CGPoint(x: glyphX - 21, y: doneY + 1))
ctx.addLine(to: CGPoint(x: glyphX - 6, y: doneY - 15))
ctx.addLine(to: CGPoint(x: glyphX + 22, y: doneY + 15))
ctx.strokePath()
bar(y: doneY, length: 330, alpha: 0.95)

// Doing: a ring, half filled.
let doingY: CGFloat = 512
ringAt(doingY)
ctx.move(to: CGPoint(x: glyphX, y: doingY))
ctx.addArc(
    center: CGPoint(x: glyphX, y: doingY), radius: radius - ring - 8,
    startAngle: .pi / 2, endAngle: -.pi / 2, clockwise: true)
ctx.closePath()
ctx.setFillColor(white)
ctx.fillPath()
bar(y: doingY, length: 280, alpha: 0.85)

// Todo: an empty ring.
let todoY: CGFloat = 372
ringAt(todoY)
bar(y: todoY, length: 230, alpha: 0.6)

// Write the master, then every size an .icns carries.
let work = FileManager.default.temporaryDirectory.appendingPathComponent("AppIcon.iconset")
try? FileManager.default.removeItem(at: work)
try FileManager.default.createDirectory(at: work, withIntermediateDirectories: true)

func write(_ image: CGImage, _ name: String) {
    let url = work.appendingPathComponent(name)
    let dest = CGImageDestinationCreateWithURL(url as CFURL, UTType.png.identifier as CFString, 1, nil)!
    CGImageDestinationAddImage(dest, image, nil)
    precondition(CGImageDestinationFinalize(dest), "could not write \(name)")
}

let master = ctx.makeImage()!
for points in [16, 32, 128, 256, 512] {
    for scale in [1, 2] {
        let pixels = points * scale
        let small = CGContext(
            data: nil, width: pixels, height: pixels, bitsPerComponent: 8, bytesPerRow: 0,
            space: master.colorSpace!, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
        small.interpolationQuality = .high
        small.draw(master, in: CGRect(x: 0, y: 0, width: pixels, height: pixels))
        let suffix = scale == 2 ? "@2x" : ""
        write(small.makeImage()!, "icon_\(points)x\(points)\(suffix).png")
    }
}

let iconutil = Process()
iconutil.executableURL = URL(fileURLWithPath: "/usr/bin/iconutil")
iconutil.arguments = ["-c", "icns", work.path, "-o", "assets/AppIcon.icns"]
try iconutil.run()
iconutil.waitUntilExit()
precondition(iconutil.terminationStatus == 0, "iconutil failed")
print("wrote assets/AppIcon.icns")
