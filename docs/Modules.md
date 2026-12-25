Modules are built-in distro presets. A section named after one uses it, and `module: NAME` picks one for a section with any name. The module fills in whatever the section doesn't say; anything the section writes wins.

| Module | backend | image | sources | packages |
|---|---|---|---|---|
| `kali` | apt | `kalilinux/kali-last-release` | `kali-last-snapshot` | `kali-menu` |
| `debian` | apt | `debian:stable-slim` | stable, stable-updates, stable-security | |
| `ubuntu` | apt | `ubuntu:24.04` | noble, noble-updates, noble-security | |
| `arch` | pacman | `archlinux:base` | `geo.mirror.pkgbuild.com` | |
| `alpine` | apk | `alpine:latest` | the image's own | |
| `void` | xbps | `ghcr.io/void-linux/void-glibc:latest` | the image's own | |
| `fedora` | dnf | `fedora:latest` | the image's own (dnf takes no `sources`) | |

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
- To keep a key empty, write it empty: `sources: []` keeps the image's own repositories (pacman, apk and xbps).
- One distro can have several environments: `kali:` and `pentest: { module: kali }` are built, updated and rolled back separately. When two provide the same command, the first by name gets the plain one; run the other's with `grabbit env NAME run -- CMD`.
- A module's packages are added unless you list them yourself. `module: none` drops them too.
- A top-level `defaults:` section comes between the two: a section's own setting wins over `defaults:`, which wins over the module.
- The Qt Wayland plugin and the GPU's OpenCL driver come from the host, not a module: see [Graphical apps](Environments.md#graphical-apps).
