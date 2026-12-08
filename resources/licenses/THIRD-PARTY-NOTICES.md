# BookKeepAI 第三方许可清单

本清单由 `npm run licenses`（scripts/collect-licenses.mjs）读取已安装的 npm 依赖生成，许可原文保存在同目录下。

## 随应用分发的运行组件

| 组件 | 版本 | 许可 | 许可文件 | SHA-256 |
|---|---|---|---|---|
| react | 19.3.1 | MIT | react/LICENSE | DA6D3703ED11CBE42BD212C725957C98DA23CBFF1998C05FA4B3D976D1A58E93 |
| react-dom | 19.3.1 | MIT | react-dom/LICENSE | DA6D3703ED11CBE42BD212C725957C98DA23CBFF1998C05FA4B3D976D1A58E93 |
| lucide-react | 1.60.0 | ISC | lucide-react/LICENSE | B495047BD93A9B06913511076F504DABA17D5BBEB3E0650F3BB53A4220329C57 |

## 开发与构建组件

| 组件 | 版本 | 许可 | 许可文件 | SHA-256 |
|---|---|---|---|---|
| lucide-static | 1.60.0 | ISC | lucide-static/LICENSE | B495047BD93A9B06913511076F504DABA17D5BBEB3E0650F3BB53A4220329C57 |
| vite | 8.3.4 | MIT | vite/LICENSE.md | A47172E44A86A7E2CD1C16282341F7726EC60CAAFE3A6166FE3E0602005B6FA6 |
| typescript | 5.9.3 | Apache-2.0 | typescript/LICENSE.txt | A7D00BFD54525BC694B6E32F64C7EBCF5E6B7AE3657BE5CC12767BCE74654A47 |
| vitest | 5.0.5 | MIT | vitest/LICENSE.md | 78FBAC9E571C2EE260DEB2A1941A8A18F0A85E3F39C23D08E2DCEE6DA4841998 |
| @vitejs/plugin-react | 6.1.2 | MIT | @vitejs/plugin-react/LICENSE | 29B68325FE026047D13E187B44C33B2ACACF7DC647DEC4583702E59F235E13B5 |
| @tauri-apps/cli | 2.13.0 | Apache-2.0 OR MIT | @tauri-apps/cli/LICENSE-MIT | 9DD42EA92CFF2EDE5CD477CBFCCE051B2D0115C0AC7F368EE88CB545055DFF1D |

## Rust 后端

Tauri v2 提供桌面运行时，rusqlite 提供随应用构建的 SQLite，image 用于图片解码与处理，reqwest 用于 HTTP 请求。
Tauri 采用 MIT 或 Apache-2.0 许可。Rust 直接依赖见 `src-tauri/Cargo.toml`，完整锁定版本见 `src-tauri/Cargo.lock`。

## 说明

- Lucide 图标主体为 ISC 许可，包含 Feather 衍生图标的 MIT 条款；完整原文见
  `lucide-react/LICENSE`，图标 slug 与逐文件哈希见 `lucide/ICON-SLUGS.sha256`。
- 本清单不含任何密钥、用户数据或开发环境配置。
