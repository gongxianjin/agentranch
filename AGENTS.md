# AgentRanch 构建入口（用户指示，2026-12-24）

AgentRanch 的编译/打包一律使用本仓库的优化管线 `.test-scripts/1min-rebuild/`，不要直接手工 `cargo build` 或 `packaging/cargo-windows.cmd`：

```bash
cd .test-scripts/1min-rebuild
py -3 -I -B rebuild.py --check            # 先校验前置（缺失会明确报错）
py -3 -I -B rebuild.py                    # release 构建 + 打包（默认不跑测试；暖缓存 66–113s）
py -3 -I -B rebuild.py --quick            # debug GUI + 克隆运行目录，秒级 UI 验证（不可分发）
py -3 -I -B rebuild.py --fast-link        # no-LTO 本地联调包（*.fastlink.zip，不可发布）
py -3 -I -B rebuild.py --tests targeted   # 3 个针对性测试二进制
py -3 -I -B rebuild.py --tests full       # 全量 cargo test（注意：无 --no-fail-fast，见下）
```

- 产物在 `dist/o/`（短包名 `ar-…`）；每次构建日志在 `work/`。
- **全量测试验证例外**：仍用 `cargo test --no-fail-fast`——管线 `--tests full` 未带该参数，会被已知失败二进制截断后续全部套件（fail-fast 曾隐藏过两个潜伏失败）。
- **保护目录**：`backup/` 是完整工具链 + 暖缓存（Rust 1.99.1、MinGW、Cargo target 120k+ 文件），严禁删除或对其 `cargo clean`；`backup/dist/.cache/1min-*` 缓存必须保留，否则增量构建退化为全量重编。
- 构建期间不要原地修改源码（staging 是硬链接快照）。
- 边界：不下载依赖、不读凭据、不推送、不改 tag/Release；正式发布用默认 release 路径（保留 thin LTO），不用 `--fast-link`。

详见 `.test-scripts/1min-rebuild/README.md`。
