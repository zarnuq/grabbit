# Records docs/demo.gif, the demo in README.md. Needs vhs, ttyd, ffmpeg, nvim and the JetBrains
# Mono font (vhs doesn't look in symlinked font folders), then from the repo:
#   cargo build --release && vhs docs/demo.tape
# Everything is really downloaded, into a temporary HOME deleted at the end. The Kali scene
# needs what any environment does: bwrap and your entries in /etc/subuid and /etc/subgid.
Output docs/demo.gif
Require nvim

Set Shell bash
Set Width 1320
Set Height 680
Set FontFamily "JetBrains Mono"
Set FontSize 20
Set Padding 16
Set WindowBar Colorful
Set TypingSpeed 45ms
Set WaitTimeout 120s

# never the real store: a sync with this packages.yaml would delete what it doesn't list
Hide
Type@1ms `D=$(mktemp -d /tmp/demo.XXX) && mkdir -p $D/.config/grabbit && export HOME=$D XDG_CONFIG_HOME=$D/.config XDG_DATA_HOME=$D/.local/share XDG_BIN_HOME=$D/.local/bin XDG_CACHE_HOME=$D/.cache PATH=$D/.local/share/grabbit/bin:$PWD/target/release:/usr/bin:/bin && cd $D/.config/grabbit || exit`
Enter
Wait
Type@1ms `printf '%s\n' 'github:' '  ripgrep: BurntSushi/ripgrep' '' 'npm:' '  prettier:' '' 'pypi:' '  ropper: { python: "3.12" }' > packages.yaml; mkdir $D/.config/nvim; printf 'filetype indent off\nset noautoindent number\n' > $D/.config/nvim/init.vim; clear`
Enter
Wait
Show

Type "# One file lists the tools you want"
Enter
Type "cat packages.yaml"
Sleep 300ms
Enter
Sleep 4s

Type "clear"
Enter
Type "# One command installs them, with the Node and Python they need"
Enter
Type "grabbit sync"
Sleep 300ms
Enter
Wait
Sleep 4s

Type "clear"
Enter
Type "# nmap from Kali, as if it were installed here"
Enter
Type "nvim packages.yaml"
Sleep 300ms
Enter
Sleep 1500ms
Type "Go"
Enter
Type@80ms "kali:"
Enter
Type@80ms "  packages:"
Enter
Type@80ms "    nmap:"
Sleep 1500ms
Escape
Type@150ms ":wq"
Sleep 500ms
Enter
Wait
Type "grabbit sync"
Sleep 300ms
Enter
Wait
Sleep 3s
Type "nmap --version | head -1"
Enter
Wait
Sleep 3s

Type "clear"
Enter
Type "# Look for something new"
Enter
Type "grabbit search"
Sleep 300ms
Enter
Sleep 1s
Type@120ms "npm:cowsay"
Sleep 4s
Enter
Wait
Sleep 2s

Type "clear"
Enter
Type "cowsay moo"
Enter
Wait
Sleep 1500ms
Type "# It is in your file now, so the next machine gets it too"
Enter
Type "grep -A2 npm: packages.yaml"
Enter
Wait
Sleep 2500ms

Type "clear"
Enter
Type "grabbit list"
Enter
Wait
Sleep 5s

Hide
# the Kali files belong to subordinate ids
Type@1ms `cd /; unshare --user --map-root-user --map-users=auto --map-groups=auto rm -rf "$D"`
Enter
Wait
