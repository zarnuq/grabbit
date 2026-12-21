```yaml
flathub:
  bottles: com.usebottles.bottles     # name: app id
```

Needs `flatpak` installed on the host, from your distro's packages. grabbit adds the `flathub` remote to flatpak's user installation itself.

- **Install:** `flatpak install --user flathub ID`. The app runs on a shared runtime that flatpak downloads once and deduplicates, so the first app is large and later ones on the same runtime are small.
- **Lock:** the app's version plus the remote's commit (`1.9.10-3f2a…`, the full commit in `hash`). `grabbit update` moves it. Putting an older lock entry back and syncing runs `flatpak update --commit=OLD`, a rollback. That needs Flathub to still have the old commit.
- **Command:** the entry's name runs `flatpak run ID` (`bottles` here).
- **Menu entry:** the app's exported `.desktop` is copied to `~/.local/share/applications/grabbit-app-NAME.desktop` with an absolute icon path, since flatpak's export dir is only in `XDG_DATA_DIRS` when your session sources flatpak's profile script.
- **Drift:** a hand `flatpak update` of a listed app is undone by the next sync, which puts it back on the locked commit.
- **Removing an entry:** sync runs `flatpak uninstall --user ID`, then `flatpak uninstall --user --unused`. That also removes runtimes you installed by hand that nothing uses any more. If the uninstall fails, sync tries again next time. Changing an entry's app id installs the new app and uninstalls the old one.
- **Search:** `grabbit search flathub:steam`, then `grabbit add flathub:com.valvesoftware.Steam`.
