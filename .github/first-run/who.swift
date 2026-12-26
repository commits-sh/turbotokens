import Foundation
// who <pid>: which process macOS holds responsible for it
typealias F = @convention(c) (pid_t) -> pid_t
let f = unsafeBitCast(dlsym(UnsafeMutableRawPointer(bitPattern: -2), "responsibility_get_pid_responsible_for_pid"), to: F.self)
let pid = pid_t(CommandLine.arguments[1])!, owner = f(pid)
var buffer = [CChar](repeating: 0, count: 4096); proc_pidpath(owner, &buffer, 4096)
print("pid \(pid) is answered for by \(owner) \(owner == pid ? "(itself)" : String(cString: buffer))")
