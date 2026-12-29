#if os(iOS)
import UIKit
import VideoToolbox
import XCTest
@testable import JWMRemote

final class H264DecoderTests: XCTestCase {
    // Two solid red frames generated for this test. Repeat at 320x180 for
    // an adaptive size change with padding on the final macroblock row.
    // ffmpeg -f lavfi -i color=c=red:s=160x96:r=30 -pix_fmt yuv420p -frames:v 2
    //   -c:v libx264 -tune zerolatency -profile:v baseline -level:v 4.2
    //   -x264-params threads=1:aud=1 -bsf:v filter_units=remove_types=6 -f h264 -
    private let key = Data(base64Encoded:
        "AAAAAQkQAAAAAWdCwCrZAo2wEQAAAwABAAADADyPGDJIAAAAAWjLg8sgAAABZYiEBLxGKAAKi8cAASjY4AAvrScn" +
        "JycnJycnJ111111111111111111111111111111111111111111111111114"
    )!
    private let delta = Data(base64Encoded: "AAAAAQkwAAABQZo4Cng9gA==")!
    private let resized = Data(base64Encoded:
        "AAAAAQkQAAAAAWdCwCrZAUGfnwEQAAADABAAAAMDyPGDJIAAAAABaMuDyyAAAAFliIQEvEYoAAqLxwABKNjgAC+t" +
        "JycnJycnJycnJycnJycnJycnJ111111111111111111111111111111111111111111111111111111111111111" +
        "1111111111111111111111111111111111111111111111111111111111111111111111111111111111111111" +
        "1111111111111111111111111111111111111111111111111111111111111111111114A="
    )!

    func testAnnexBConvertsMultipleSlicesAndPreservesEscapes() throws {
        let data = Data([
            0xee, // emulate a slice of a larger receive buffer
            0, 0, 0, 1, 9, 0x30,
            0, 0, 1, 0x41, 0xe0, 0, 0, 3, 1, 0x80,
            0, 0, 0, 1, 0x41, 0x40, 0x10, 0, 0
        ])
        let unit = try H264Decoder.AccessUnit(data.dropFirst(), keyframe: false)
        XCTAssertTrue(unit.parameters.isEmpty)
        XCTAssertEqual(unit.sample, Data([
            0, 0, 0, 7, 0x41, 0xe0, 0, 0, 3, 1, 0x80,
            0, 0, 0, 3, 0x41, 0x40, 0x10
        ]))
        let idr = try H264Decoder.AccessUnit(key, keyframe: true)
        XCTAssertEqual(idr.parameters.map { $0.first }, [0x67, 0x68])
        XCTAssertEqual(idr.sample[4], 0x65)
    }

    func testRejectsBrokenBoundariesMissingSetsAndMislabeledFrames() {
        let cases: [(Data, Bool)] = [
            (Data(), false),
            (Data([0, 0, 1]), false),
            (Data([0, 0, 1, 0x41, 0x80, 0, 0, 1]), false),
            (Data([0, 0, 1, 0xc1, 0x80]), false),
            (Data([0, 0, 1, 0x65, 0x80]), true),
            (Data([0, 0, 1, 0x06, 0x80]), false),
            (Data([0xff]) + delta, false),
            (key, false), (delta, true), (delta + delta, false),
            (delta + Data(repeating: 1, count: 4 * 1024 * 1024), false)
        ]
        for (bytes, keyframe) in cases {
            XCTAssertThrowsError(try H264Decoder.AccessUnit(bytes, keyframe: keyframe)) {
                XCTAssertEqual($0 as? H264Decoder.Failure, .invalidUnit)
            }
        }
    }

    func testRejectsOversizeSPSBeforeOpeningDecoderAndDeltaBeforeIDR() async {
        let decoder = H264Decoder()
        // 1296x96 baseline SPS, PPS and a stub slice. No decoder should run.
        let wide = Data(base64Encoded: "AAAAAQkQAAAAAWdCwCrZAFE2wEQAAAMABAAAAwDyPGDJIAAAAAFoy4PLIAAAAWWA")!
        do {
            _ = try await decoder.decode(wide, keyframe: true)
            XCTFail("Unexpectedly decoded an oversized picture")
        } catch {
            XCTAssertEqual(error as? H264Decoder.Failure, .unsupportedFormat)
        }
        do {
            _ = try await decoder.decode(delta, keyframe: false)
            XCTFail("Accepted a delta without a reference picture")
        } catch {
            XCTAssertEqual(error as? H264Decoder.Failure, .missingKeyframe)
        }
    }

    func testVideoToolboxDecodesKeyDeltaAndSizeChange() async throws {
        let decoder = H264Decoder()
        let first: UIImage
        do {
            first = try await decoder.decode(key, keyframe: true)
        } catch H264Decoder.Failure.unavailable(let status) {
            #if targetEnvironment(simulator)
            if status == kVTCouldNotFindVideoDecoderErr {
                throw XCTSkip("This simulator runtime has no H.264 decoder.")
            }
            #endif
            throw H264Decoder.Failure.unavailable(status)
        }
        #if !targetEnvironment(simulator)
        let hardware = await decoder.isHardwareAccelerated
        XCTAssertTrue(hardware)
        #endif
        try assertRed(first, width: 160, height: 96)
        let second = try await decoder.decode(delta, keyframe: false)
        try assertRed(second, width: 160, height: 96)
        let third = try await decoder.decode(resized, keyframe: true)
        try assertRed(third, width: 320, height: 180)

        do {
            _ = try await decoder.decode(Data(), keyframe: false)
            XCTFail("Empty video frame accepted")
        } catch {
            XCTAssertEqual(error as? H264Decoder.Failure, .invalidUnit)
        }
        do {
            _ = try await decoder.decode(delta, keyframe: false)
            XCTFail("Decoded a delta after dropping a picture")
        } catch {
            XCTAssertEqual(error as? H264Decoder.Failure, .missingKeyframe)
        }
    }

    private func assertRed(_ image: UIImage, width: Int, height: Int) throws {
        let cg = try XCTUnwrap(image.cgImage)
        XCTAssertEqual(cg.width, width)
        XCTAssertEqual(cg.height, height)
        let rgba = CGImageAlphaInfo.premultipliedLast.rawValue | CGBitmapInfo.byteOrder32Big.rawValue
        let context = try XCTUnwrap(CGContext(data: nil, width: 1, height: 1, bitsPerComponent: 8,
                                              bytesPerRow: 4, space: CGColorSpaceCreateDeviceRGB(),
                                              bitmapInfo: rgba))
        context.draw(cg, in: CGRect(x: 0, y: 0, width: 1, height: 1))
        let pixel = try XCTUnwrap(context.data).assumingMemoryBound(to: UInt8.self)
        XCTAssertGreaterThan(pixel[0], 200)
        XCTAssertLessThan(pixel[1], 40)
        XCTAssertLessThan(pixel[2], 40)
    }
}
#endif
