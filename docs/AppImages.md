```yaml
appimage:
  appimagetool: AppImage/appimagetool     # name: owner/repo on GitHub
```

- **Install:** the latest GitHub release's `.AppImage` for your architecture (set `asset` to choose another). It is unpacked with its own `--appimage-extract`, so no FUSE and no libappimage are needed.
- **What it uses from your system:** the app bundles most of its libraries, but still uses your glibc and graphics drivers. An AppImage built against a newer glibc than yours won't start, and `sync` says so (see [Missing libraries](Installation.md#missing-libraries)).
- **Command:** the entry's name runs the app.
- **Menu entry:** the AppImage's own `.desktop` becomes `~/.local/share/applications/grabbit-app-NAME.desktop`, with `Exec` pointing at the command and `Icon` at the bundled icon.
- **Updates:** like any GitHub entry: `grabbit update NAME`, pinned in the lock until then.
- **Search:** AppImageHub's catalogue, apps with a GitHub repo. `grabbit search appimage:obsidian`, then `grabbit add appimage:OWNER/REPO`, which names the entry after the app.
