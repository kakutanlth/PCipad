import CoreMedia
import Foundation

/// The iPad's host clock, which ReplayKit uses to timestamp samples.
enum Clock {
    static func nowNanos() -> UInt64 {
        nanos(CMClockGetTime(CMClockGetHostTimeClock()))
    }

    static func nanos(_ time: CMTime) -> UInt64 {
        guard time.isValid, time.isNumeric else { return 0 }
        let value = CMTimeConvertScale(time, timescale: 1_000_000_000, method: .roundHalfAwayFromZero).value
        return value > 0 ? UInt64(value) : 0
    }
}

/// The extension's memory footprint, the number iOS compares against the
/// broadcast extension's 50 MB limit.
enum MemoryUsage {
    static func footprintBytes() -> UInt64 {
        var info = task_vm_info_data_t()
        var count = mach_msg_type_number_t(MemoryLayout<task_vm_info_data_t>.size / MemoryLayout<integer_t>.size)
        let result: kern_return_t = withUnsafeMutablePointer(to: &info) {
            $0.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                task_info(mach_task_self_, task_flavor_t(TASK_VM_INFO), $0, &count)
            }
        }
        return result == KERN_SUCCESS ? info.phys_footprint : 0
    }
}

/// Hardware model identifier, e.g. "iPad13,8".
enum DeviceInfo {
    static var model: String {
        var info = utsname()
        uname(&info)
        return withUnsafeBytes(of: info.machine) { raw in
            String(decoding: raw.prefix(while: { $0 != 0 }), as: UTF8.self)
        }
    }
}
