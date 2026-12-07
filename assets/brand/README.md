# Cat-Cord brand assets

Cat-Cord's own application mark: a cat outline with glowing eyes. These files are Cat-Cord
design assets, not Apple, Discord or any other vendor's branding, and no third-party font is
embedded in them.

- `catcord-mark.svg` — solid white cat outline, view box trimmed to the mark. This is the single
  source for the in-app artwork: `tools/generate-icons.py` rasterizes it into the shared icon
  atlas as `catcord-mark`, and `crates/platform` uses it for the recolourable Linux tray icon.
- `catcord-logo.svg` — full master logo.
- `catcord-neon.png` — neon render of the mark.
- `catcord-halo.png` — 1024×1024 halo artwork; the source for the window icon and every
  packaged platform icon.
- `catcord-halo-256.png` — 256×256 window icon embedded by `apps/desktop/src/main.rs`.
- `catcord-tray.png` — 72×72 black-on-transparent template embedded by `crates/platform` for the
  macOS menu bar; macOS tints it per appearance, so only its alpha is used. Regenerate with:

  ```sh
  sed 's/fill="#fff"/fill="#000"/g' assets/brand/catcord-mark.svg |
    rsvg-convert -w 72 -h 72 -o assets/brand/catcord-tray.png
  ```

The packaged platform icons built from `catcord-halo.png` live in `packaging/`
(`macos/Cat-Cord.icns`, `windows/Cat-Cord.ico`, `linux/hicolor/*`).
