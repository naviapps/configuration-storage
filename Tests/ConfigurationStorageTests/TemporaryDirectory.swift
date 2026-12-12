import Foundation
import XCTest

extension XCTestCase {
  func makeTemporaryDirectory(_ prefix: String = "") throws -> URL {
    let root = FileManager.default.temporaryDirectory.appendingPathComponent(
      prefix + UUID().uuidString)
    try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false)
    addTeardownBlock { try FileManager.default.removeItem(at: root) }
    return root
  }
}
