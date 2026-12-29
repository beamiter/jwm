#if os(iOS)
import CoreMedia
import CoreVideo
import UIKit
import VideoToolbox

/// One prediction chain per /stream. Baseline frames are already in display
/// order. Decode synchronously on this actor, keeping one frame in flight.
actor H264Decoder {
    enum Failure: Error, Equatable {
        case invalidUnit
        case missingKeyframe
        case unsupportedFormat
        case unavailable(OSStatus)
        case decodeFailed
    }

    private var chain: Chain?
    var isHardwareAccelerated: Bool { chain?.hardware == true }

    func decode(_ data: Data, keyframe: Bool) throws -> UIImage {
        do {
            try Task.checkCancellation()
            let unit = try AccessUnit(data, keyframe: keyframe)
            if keyframe && chain?.parameters != unit.parameters {
                // A preset change can replace the SPS, PPS and dimensions.
                // Return the old hardware slot before opening the new one.
                chain = nil
                chain = try Chain(unit.parameters)
            }
            guard let chain else { throw Failure.missingKeyframe }
            let image = try chain.decode(unit.sample)
            try Task.checkCancellation()
            return image
        } catch {
            // Even a dropped delta can invalidate every later prediction.
            chain = nil
            throw error
        }
    }

    /// Convert the host's mixed three/four-byte Annex B prefixes into AVCC
    /// lengths. Keep all slices of a picture together in one CMSampleBuffer.
    struct AccessUnit {
        let parameters: [Data]
        let sample: Data

        init(_ data: Data, keyframe: Bool) throws {
            let prefix = Data([0, 0, 1])
            guard data.count <= 4 * 1024 * 1024, var marker = data.range(of: prefix),
                  marker.lowerBound == data.startIndex ||
                  (marker.lowerBound == data.startIndex + 1 && data.first == 0)
            else { throw Failure.invalidUnit }

            var sets: [Data] = []
            var slices = Data()
            slices.reserveCapacity(data.count)
            var count = 0
            while true {
                count += 1
                let start = marker.upperBound
                let next = data.range(of: prefix, in: start..<data.endIndex)
                var end = next?.lowerBound ?? data.endIndex
                // Annex B trailing_zero_8bits, including a four-byte prefix's
                // extra zero. Preserve emulation-prevention bytes inside NALs.
                while end > start && data[end - 1] == 0 { end -= 1 }
                guard count <= 256, end - start >= 2, data[start] & 0x80 == 0 else {
                    throw Failure.invalidUnit
                }
                let type = data[start] & 0x1f
                switch type {
                case 7, 8:
                    guard keyframe, slices.isEmpty, end - start <= 65_535,
                          (type == 7 && sets.isEmpty && end - start >= 5 && data[start + 1] == 66) ||
                          (type == 8 && sets.count == 1)
                    else { throw Failure.invalidUnit }
                    sets.append(data.subdata(in: start..<end))
                case 1, 5:
                    // OpenH264 starts the first slice at macroblock zero
                    // (Exp-Golomb '1'). Reject two pictures in one record.
                    guard (type == 5) == keyframe, !keyframe || sets.count == 2,
                          (data[start + 1] & 0x80 != 0) == slices.isEmpty
                    else { throw Failure.invalidUnit }
                    var length = UInt32(end - start).bigEndian
                    withUnsafeBytes(of: &length) { slices.append(contentsOf: $0) }
                    slices.append(data[start..<end])
                case 6, 9, 12: break // SEI, access unit delimiter, filler
                default: throw Failure.invalidUnit
                }
                guard let next else { break }
                marker = next
            }
            guard !slices.isEmpty else { throw Failure.invalidUnit }
            parameters = sets
            sample = slices
        }
    }

    private final class Chain {
        let parameters: [Data]
        let hardware: Bool
        private let format: CMFormatDescription
        private let session: VTDecompressionSession
        private var frameNumber: Int64 = 0

        init(_ parameters: [Data]) throws {
            guard let description = try? CMFormatDescription(h264ParameterSets: parameters),
                  (16...1280).contains(description.dimensions.width),
                  (16...960).contains(description.dimensions.height)
            else { throw Failure.unsupportedFormat }

            #if targetEnvironment(simulator)
            let specification: CFDictionary? = nil
            #else
            let specification = [
                kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder as String: true
            ] as CFDictionary
            #endif
            let attributes = [
                kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA
            ] as CFDictionary
            var created: VTDecompressionSession?
            let status = VTDecompressionSessionCreate(
                allocator: nil, formatDescription: description, decoderSpecification: specification,
                imageBufferAttributes: attributes, outputCallback: nil, decompressionSessionOut: &created
            )
            guard status == noErr, let created else { throw Failure.unavailable(status) }
            self.parameters = parameters
            format = description
            session = created
            VTSessionSetProperty(created, key: kVTDecompressionPropertyKey_RealTime, value: kCFBooleanTrue)
            var value: CFTypeRef?
            let result = withUnsafeMutablePointer(to: &value) {
                VTSessionCopyProperty(created, key: kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
                                      allocator: nil, valueOut: $0)
            }
            hardware = result == noErr && (value as? Bool) == true
        }

        deinit { VTDecompressionSessionInvalidate(session) }

        // Both asynchronous and temporal processing flags are clear. Apple's
        // API guarantees the single-sample callback completes before return.
        private final class Output: @unchecked Sendable {
            var pixels: CVPixelBuffer?
        }

        func decode(_ bytes: Data) throws -> UIImage {
            let sample = try makeSample(bytes)
            let output = Output()
            let status = VTDecompressionSessionDecodeFrame(
                session, sampleBuffer: sample, flags: [], infoFlagsOut: nil
            ) { code, flags, pixels, _, _ in
                if code == noErr && !flags.contains(.frameDropped) { output.pixels = pixels }
            }
            var image: CGImage?
            guard status == noErr, let pixels = output.pixels,
                  (16...1280).contains(CVPixelBufferGetWidth(pixels)),
                  (16...960).contains(CVPixelBufferGetHeight(pixels)),
                  VTCreateCGImageFromCVPixelBuffer(pixels, options: nil, imageOut: &image) == noErr,
                  let image else { throw Failure.decodeFailed }

            // OpenH264 pads non-macroblock-aligned sizes on the right/bottom.
            // Some decoders already remove the padding before delivery.
            let clean = format.cleanAperture(originIsAtTopLeft: true)
            let full = CGRect(x: 0, y: 0, width: image.width, height: image.height)
            if clean.size == full.size { return UIImage(cgImage: image) }
            guard full.contains(clean), !clean.isEmpty, let cropped = image.cropping(to: clean)
            else { throw Failure.decodeFailed }
            return UIImage(cgImage: cropped)
        }

        private func makeSample(_ bytes: Data) throws -> CMSampleBuffer {
            var size = bytes.count
            // Let Core Media own the bytes. Never escape a temporary Data
            // pointer, even when the decoder retains its reference frames.
            var block: CMBlockBuffer?
            guard CMBlockBufferCreateWithMemoryBlock(
                allocator: nil, memoryBlock: nil, blockLength: size, blockAllocator: kCFAllocatorDefault,
                customBlockSource: nil, offsetToData: 0, dataLength: size, flags: 0, blockBufferOut: &block
            ) == noErr, let block else { throw Failure.decodeFailed }
            let copied = bytes.withUnsafeBytes { (raw: UnsafeRawBufferPointer) -> Bool in
                guard let address = raw.baseAddress else { return false }
                return CMBlockBufferReplaceDataBytes(with: address, blockBuffer: block,
                                                     offsetIntoDestination: 0, dataLength: size) == noErr
            }
            guard copied else { throw Failure.decodeFailed }
            var sample: CMSampleBuffer?
            frameNumber += 1
            var timing = CMSampleTimingInfo(duration: .invalid,
                                            presentationTimeStamp: CMTime(value: frameNumber, timescale: 60),
                                            decodeTimeStamp: .invalid)
            guard CMSampleBufferCreateReady(
                allocator: nil, dataBuffer: block, formatDescription: format, sampleCount: 1,
                sampleTimingEntryCount: 1, sampleTimingArray: &timing, sampleSizeEntryCount: 1,
                sampleSizeArray: &size, sampleBufferOut: &sample
            ) == noErr, let sample else { throw Failure.decodeFailed }
            return sample
        }
    }
}
#endif
