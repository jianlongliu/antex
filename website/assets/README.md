# Website assets

- `home.png` — the real antex home screen, rendered from a live run by `script/shot-home.py`:
  `uv run --with pyte script/shot-home.py --cmd /usr/bin/antex --out docs/home.png --wait 12`.
  It is the same file as `docs/home.png`; the showcase and README use it.
- `icon.svg` — drawn for the site; a transit interchange mark.
- `overpass.woff2`, `overpass-mono.ttf` — bundled from Google Fonts (SIL Open Font License); the build no longer needs the network.
