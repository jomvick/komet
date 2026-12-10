# Third-party notices

Komet bundles the following syntax-highlighting components. Their parsers and
queries are consumed from the pinned Rust crates listed in `Cargo.lock`.

| Component | Version | License | Source |
| --- | --- | --- | --- |
| Tree-sitter | 0.26.11 | MIT | https://github.com/tree-sitter/tree-sitter |
| Tree-sitter highlight | 0.26.11 | MIT | https://github.com/tree-sitter/tree-sitter |
| Tree-sitter Rust grammar and queries | 0.24.2 | MIT | https://github.com/tree-sitter/tree-sitter-rust |
| Tree-sitter JavaScript grammar and queries | 0.25.0 | MIT | https://github.com/tree-sitter/tree-sitter-javascript |
| Tree-sitter TypeScript grammar and queries | 0.23.2 | MIT | https://github.com/tree-sitter/tree-sitter-typescript |
| Tree-sitter Python, Go, JSON, Bash, HTML, CSS, C, C++, C#, Java, Ruby and PHP grammars and queries | pinned in `Cargo.lock` | MIT | https://github.com/tree-sitter |
| Tree-sitter TOML, Markdown, YAML, Kotlin, Swift, SQL, Lua, Nix, Make and Containerfile grammars and queries | pinned in `Cargo.lock` | MIT-compatible; see each crate | Crate repositories recorded in `Cargo.lock` |
| comet (upstream) | — | MIT | https://github.com/zeronsh/comet — Komet is a direct fork; upstream logic ported per `crates/doc/src/parts.rs` and harness adapters |
| gpui / gpui-platform / gpui-tokio (`jomvick/zed` fork, rev `e2ddcc6`) | 0.2.2 | Apache-2.0 | https://github.com/zed-industries/zed — GPU UI framework; GPL-licensed Zed crates (`markdown`, `ui`, `theme`, `editor`) are not used |
| gpui-component / gpui-base (`jomvick/gpui-component` fork, rev `3634325`) | — | MIT | https://github.com/jsgrrchg/gpui-component — component library with gpui deps pointed at the fork above |
| LobeHub Icons (`@lobehub/icons-static-svg`) | 1.101.0 | MIT | https://github.com/lobehub/lobe-icons — selected AI harness and model-provider SVGs |
| sherpa-onnx runtime | 2.0.3 | Apache-2.0 | https://github.com/k2-fsa/sherpa-onnx — included only when the `voice` feature is enabled |
| Parakeet TDT v3 model weights | v3, commit `5fcc0122fe87e8365e339e467af90c67b746218f` | CC BY 4.0 | https://huggingface.co/csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3 — downloaded on explicit user action; exported to ONNX by sherpa-onnx |

Voice model attribution: “Parakeet TDT 0.6B v3” by NVIDIA, licensed under CC BY 4.0. The ONNX export is provided by the sherpa-onnx project. NVIDIA does not endorse the export or Komet.

The full Komet distribution remains licensed under the terms in `LICENSE`.

LobeHub Icons license:

```text
MIT License

Copyright (c) 2023 LobeHub

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
