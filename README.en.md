# cocos-build-lan

Windows x64 and macOS ARM64 LAN build and preview service with a Rust TUI and Dioxus Web UI. See [the maintained guide](README.md) for configuration, development and release instructions.

```powershell
npx --yes --prefer-online --registry=http://192.168.2.33:4873 @tsixi/cocos-build-lan@latest
```

Install Node.js 22+, Git and Cocos Creator. The platform package includes the Rust configuration exporter. Custom Python preparation scripts also require uv. Click an address in the TUI, press S for local settings, or Q/Ctrl+C to confirm task cancellation and exit. Local paths, port and Git credentials are editable only from the service machine. Other LAN clients retain business and Feishu settings access. Passwords are write-only.

Persistent data stays in the original per-tool application data directory, outside npm's cache. The immutable tool ID does not change. There is no in-app updater; restart through npx to select the latest published version.

Build both platform packages using `node scripts/release.mjs build <platform>`. Publish with `node scripts/release.mjs next`, cold-test both platforms, then run `node scripts/release.mjs latest` with the same archives. See the [deployment guide](docs/preview-deployment.md).
