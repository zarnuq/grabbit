Modules are built-in distro presets. A section named after one uses it, and `module: NAME` picks one for a section with any name. The module fills in whatever the section doesn't say; anything the section writes wins.

| Module | backend | image | sources | packages |
|---|---|---|---|---|
| `kali` | apt | `kalilinux/kali-last-release` | `kali-last-snapshot` | `kali-menu`, `qt6-wayland` |
| `debian` | apt | `debian:stable-slim` | stable, stable-updates, stable-security | |
| `ubuntu` | apt | `ubuntu:24.04` | noble, noble-updates, noble-security | |
| `arch` | pacman | `archlinux:base` | `geo.mirror.pkgbuild.com` | |
| `alpine` | apk | `alpine:latest` | the image's own | |

```yaml
arch:                    # the arch module, as is
  packages:
    ripgrep:

pentest:                 # any name
  module: kali
  packages:
    nmap:

frozen-arch:
  module: arch
  sources: ["https://archive.archlinux.org/repos/2026/12/15/$repo/os/$arch"]   # overrides the mirror

mine:
  module: none           # no preset at all: write backend, image and sources yourself
  image: debian:trixie
  sources: ["deb http://deb.debian.org/debian trixie main"]
```

- A section that sets its own `image` should usually set `sources` too, since the module's sources belong to its own image.
- To keep a key empty, write it empty: `sources: []` keeps the image's own repositories (pacman and apk).
- A module's packages are added unless you list them yourself. `module: none` drops them too.
