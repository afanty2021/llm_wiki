#!/bin/bash
# 本地 OCR 的可发现入口。Hermes skill_view 的 linked_files 由 scripts/ 目录结构自动推导，
# glob 只认 .py/.sh/.bash/.js/.ts/.rb——.swift 进不了清单，故设此包装让模型能从 linked_files
# 发现 OCR 入口；实现仍是同目录 macos_vision_ocr.swift，参数原样转发。
# 用法：bash macos_vision_ocr.sh <图片路径>
set -eu
dir="$(cd "$(dirname "$0")" && pwd)"
exec swift "$dir/macos_vision_ocr.swift" "$@"
