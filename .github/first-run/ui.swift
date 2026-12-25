import AppKit
import ApplicationServices
// ui <bundle id or pid> [button]: prints an app's windows as text, or presses the first button with that name.
let args = CommandLine.arguments
let pid = Int32(args[1]) ?? NSRunningApplication.runningApplications(withBundleIdentifier: args[1]).first?.processIdentifier ?? 0
guard pid > 0 else { print("no process \(args[1])"); exit(1) }
let app = AXUIElementCreateApplication(pid), press = args.count > 2 ? args[2] : nil
func get(_ e: AXUIElement, _ k: String) -> CFTypeRef? { var v: CFTypeRef?; return AXUIElementCopyAttributeValue(e, k as CFString, &v) == .success ? v : nil }
func text(_ e: AXUIElement, _ k: String) -> String { (get(e, k) as? String) ?? (get(e, k) as? NSNumber)?.stringValue ?? "" }
var seen = 0
func walk(_ e: AXUIElement, _ depth: Int) -> Bool {
  seen += 1; if depth > 30 || seen > 3000 { return false }
  let role = text(e, kAXRoleAttribute), words = [kAXTitleAttribute, kAXDescriptionAttribute, kAXValueAttribute].map { text(e, $0) }.filter { !$0.isEmpty }
  if let press, role.contains("Button") || role == "AXMenuBarItem" || role == "AXMenuItem", words.contains(where: { $0.hasPrefix(press) }) {
    let r = AXUIElementPerformAction(e, kAXPressAction as CFString); print(r == .success ? "pressed \(press)" : "could not press \(press): \(r.rawValue)"); return true
  }
  if press == nil, !words.isEmpty { print(String(repeating: " ", count: min(depth, 12)) + role.dropFirst(2) + ": " + words.joined(separator: " | ")) }
  for child in (get(e, kAXChildrenAttribute) as? [AXUIElement]) ?? [] where walk(child, depth + 1) { return true }
  return false
}
if !AXIsProcessTrusted() { print("no accessibility permission") }
var roots = (get(app, kAXWindowsAttribute) as? [AXUIElement]) ?? []
if let bar = get(app, "AXExtrasMenuBar") { roots.append(bar as! AXUIElement) }
var hit = false; for r in roots { if walk(r, 0) { hit = true; break } }
if roots.isEmpty { print("(no windows)") }
if press != nil, !hit { print("NOT FOUND: \(press!)"); exit(1) }
