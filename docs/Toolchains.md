grabbit fetches the language toolchains it needs, so your distro doesn't have to have them. List an `npm:`, `go:` or `pypi:` entry and the next `sync` also installs:

| For | grabbit fetches |
|---|---|
| `npm:` entries | Node (the newest long-term release) |
| `go:` entries | Go |
| `pypi:` entries | uv, which resolves and installs them, and any Python an entry asks for with `python:` |

It always uses its own copies, whatever is on your `PATH`, and keeps them off `PATH`: your own `node` or `go` stays the one you run. `cargo:` and `gem:` entries still use the `cargo` and `gem` your distro has, because they need a compiler too.

## Putting them on PATH: `toolchains`

To use a toolchain yourself, or several versions of one, list it:

```yaml
toolchains:
  node: ["24", "20"]         # node, npm, npx are 24; node20, npm20, npx20 are 20
  go: ["1.27", "1.21"]       # go, gofmt are 1.27; go1.21, gofmt1.21 are 1.21
  python: ["3.14", "3.12"]   # python3.14 and python3.12
  uv:                        # uv and uvx, the newest
```

- **The first version gets the plain name**, the others carry theirs. `npm:` and `go:` entries use the first one too.
- **Pythons always carry their version.** Plain `python` is the [`libs`](Configuration.md) venv's, or your system's.
- A version is a prefix: `"24"` is the newest 24.x and moves with `grabbit update`; `"24.11.0"` stays put. One version needs no list: `go: "1.27"`.
- No version, or `latest`, means the newest. For Node no version means `lts`; `latest` is the newest of all.
- Quote versions: YAML reads `1.20` as the number 1.2.
- A Python needs its minor version: `"3.12"`, not `"3"`.

`grabbit versions toolchains:node` (or `go`, `python`, `uv`) lists what there is. Edit the section by hand; `grabbit add` and `remove` don't touch it.

## One tool on another Python: `python`

Some packages don't build on the newest Python yet. Give that one entry an older one:

```yaml
pypi:
  ropper: { python: "3.12" }                       # just this tool uses 3.12
  python: { libs: [requests, rich], python: "3.13" }   # a libs venv too
```

grabbit fetches that Python if `toolchains:` doesn't list it. Without `python:`, a venv uses your system's `/usr/bin/python3`, or the newest Python grabbit can fetch when there is none. Changing it installs the package again at the version it had; a `libs` list is resolved again for the new Python.

## Running an older project

| Project | How |
|---|---|
| Node | list the version, then `npm20 ci` and `npm20 run dev`: npm20, and every script it starts, uses Node 20 |
| Python | list `uv:`, then `uv run` in the project: it reads `.python-version` and `requires-python` and downloads that Python itself |
| Go | plain `go` builds older modules as they are, and downloads a newer Go when `go.mod` asks for one. For an exact old one: list it, or `GOTOOLCHAIN=go1.21.13 go build` |

`node` doesn't change with the directory you are in. If you want that, use a version manager such as mise or fnm.

## Updates

- `grabbit update` moves toolchains with everything else; `grabbit update toolchains` moves only them. Security fixes for them arrive that way, not through your distro.
- A plain `sync` keeps the locked versions, like any package.
- A patch release (Node 24.1 to 24.2, Python 3.12.15 to 3.12.16) carries on under the packages that use it. A new Node major or Python minor version installs those packages again, at the version they had. One that fails to install keeps running on the old toolchain, which stays until nothing uses it.
- `grabbit check` lists newer versions of the ones you listed. The others show in `grabbit list` as `automatic`.
- When nothing needs one any more, `sync` removes it.

## Good to know

- **Disk:** about 210 MB for a Node, 280 MB for a Go, 100 MB for a Python, 40 MB for uv.
- **`npm install -g`** with a listed Node goes to `~/.local`, unless your `.npmrc` sets a prefix. A package under `npm:` is the better place: it survives a reinstall.
- **yarn and pnpm:** add them under `npm:`.
- **Tools that run `go` themselves** (gopls, goreleaser) need it on `PATH`: list `go:` under `toolchains`.
- **Package indexes:** uv doesn't read `pip.conf`. Set a private index in `~/.config/uv/uv.toml`, `/etc/uv/uv.toml` or `UV_DEFAULT_INDEX`; a `uv.toml` anywhere else is ignored.
- **Where they come from:** nodejs.org, go.dev and uv's GitHub releases, each checked against the hash published there; Pythons are uv's own builds, which uv checks. On a musl system (Alpine), Node comes from unofficial-builds.nodejs.org.
- **Libraries:** Node needs `libstdc++`, and from Node 26 `libatomic`, from your system. If one is missing, `sync` says which package to install (see [Missing libraries](Installation.md#missing-libraries)); an older line such as `node: "24"` is the other way out.
- **NixOS** can't start Node or uv's Pythons until its configuration has `programs.nix-ld.enable = true;`. Go and uv work without it.
- **Installs from before grabbit fetched its own** keep using your system's Node or Python until their next update.
- **`grabbit x`** uses the same toolchains, or fetches its own when packages.yaml needs none.
