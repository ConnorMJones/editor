# editor

A keyboard-driven editor with helix's keys built to replace my own existing workflows for coding,
obsidian, math, writing, and reading. Possibly missing core features used by others as this is
built for my own usage. Supports books (epubs, pdfs, markdown etc.), with a custom annotation and mark up
system. Custom whiteboarding, obsidian canvases, diagrams, drawing among other tools. Real time rendering
LaTex and Typst support. See `examples/` for some showcases.

Disclaimer: built with the help of ai, incase it wasn't clear and that you care.


## Use

```sh
edt <file-path or folder>
```

## Install

### With Nix

```sh
nix run <repo-url>                  # try it
nix profile install <repo-url>      # install `edt`
```

On a distribution other than NixOS, Nix programs may not find the system's GPU driver; run edt
through [nixGL](https://github.com/nix-community/nixGL) if the window fails to open.

### From source

You need Rust 1.98.1, the version `rust-toolchain.toml` pins ([rustup](https://rustup.rs),
a C and C++ compiler, `pkg-config`, and the development files for
libxcb, libxkbcommon, fontconfig, freetype and libgit2.
At run time edt also loads Wayland and Vulkan.

```sh
sudo apt install build-essential pkg-config libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev \
  libfontconfig-dev libfreetype-dev libgit2-dev libwayland-client0 libvulkan1
```

Then build and install the `edt` binary (the package is called `editor`):

```sh
cargo install --locked --git <repo-url> editor
```
## New file types

`*.pdt` - paged drawing canvas
`*.bdt` - board drawing canvas (general infinite whiteboard)

## Keybindings

[examples/keymap.md](examples/keymap.md) for the full list.
Keys are mostly the ones from helix with unique ones for cutsom aspects of this editor.

Workspace
- `space e` file tree
- `space g` changes (git source view)
- `space ?` command pallet

Panes [`C-w` or `space w`]
- `v`/`s` split
- `hjkl` focus
- `HJKL` swap
- `q` close
- `z` maximise
- `< > + - =` resize
- `m` + `hjkl` move the tab over

Tabs
- `gn`/`gp` next/previous
- `ga` last used
- `g<`/`g>` move
- `:bc`/`:bco` close

Views [`z`] depends on file type
- `zr` rendered
- `zv` side by side
- `zd` diff
- `zs` source
- `z tab` cycle
- `+ - =` zoom on rendered notes, books, pages and drawings

Drawing
- `b`/`e` brush/eraser
- `u`/`U` undo/redo
- `po`/`pd` add/remove page
- `]l`/`[l` layers
- `space i` image picker

Canvas
- `at` new card
- `i` write
- `ag` group
- `c1`-`c6` colour

## Configure

Read from `~/.config/edt/config.toml` (or the file given with `--config`).
All the settings are optional, closer to an override where it just follows
the default values otherwise. Fails on bad values or keys. You can see
`default-config.toml` which should show all the default values that you can
change. 
Font must be one of the bundled two or a font installed on the system.

### Colour schemes

A scheme is the 16 [base16](https://github.com/tinted-theming/home)
same sort of thing as stylix.
Put a scheme in `~/.config/edt/schemes/<name>.toml`
select it with `scheme = "<name>"`:

```toml
# ~/.config/edt/schemes/mine.toml
inherits = "default"   # optional: take every slot not listed here from another scheme
base00 = "#1d2021"
base08 = "#fb4934"
```

Without `inherits`, a scheme must set all 16 slots, `base00` to `base0F`. The keys are the ones
base16 schemes use, so an existing scheme can be copied in as it is.
See `default-scheme.toml` as reference.

## Develop

`nix develop` flake support for all extra libraries and what not.
The grammars compiled in are listed in `vendor/grammars/sources.nix`
after changing the list, run `vendor/grammars/update.sh`
this is the internal highlighting support for different file types *.rs etc.

