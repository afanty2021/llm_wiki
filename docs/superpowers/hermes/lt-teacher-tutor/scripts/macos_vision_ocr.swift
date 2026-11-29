// macOS Vision 框架整页 OCR（英文课本照片实测良好，约 6 秒/页）
// 用法: swift macos_vision_ocr.swift /path/to/image.jpg
// 退出码：0 = 识别完成（结果逐行打到 stdout，无文字则为空输出）；
//         1 = 参数 / 文件 / 识别错误（错误信息打到 stderr，不再静默成「零输出 + exit 0」）
import Foundation
import Vision

func fail(_ message: String) -> Never {
    FileHandle.standardError.write((message + "\n").data(using: .utf8)!)
    exit(1)
}

guard CommandLine.arguments.count > 1 else {
    fail("usage: swift macos_vision_ocr.swift <image>")
}
let url = URL(fileURLWithPath: CommandLine.arguments[1])
guard FileManager.default.fileExists(atPath: url.path) else {
    fail("no such file: \(url.path)")
}

var failure: String?
let request = VNRecognizeTextRequest { (request, error) in
    if let error = error {
        failure = "vision error: \(error.localizedDescription)"
        return
    }
    guard let observations = request.results as? [VNRecognizedTextObservation] else {
        failure = "vision error: unexpected results type"
        return
    }
    for obs in observations {
        if let top = obs.topCandidates(1).first {
            print(top.string)
        }
    }
}
request.recognitionLevel = .accurate
request.recognitionLanguages = ["en-US"]
let handler = VNImageRequestHandler(url: url, options: [:])
do {
    try handler.perform([request])
} catch {
    failure = "vision error: \(error.localizedDescription)"
}
if let failure = failure {
    fail(failure)
}
