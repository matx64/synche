# Synche design system

Synche is peer-to-peer sync for your folders and git repos. The identity is a
monochrome interface with one accent, jade, which carries a single meaning:
in sync. Green marks synced or live state and the actions that start a sync
(Sync, Accept, Pair); other buttons and links never use it.
Violet is reserved for conflicts and crimson for errors.

The full brand kit (all logo variants, palette exports, social sources) is
maintained outside the repository by the maintainer. Only the assets listed
below are tracked here.

## Voice

- Plain and specific: "Receiving main.rs from Macbook Pro", not "Sync in
  progress".
- Name devices by hostname and folders by name; show IDs and IPs in mono,
  shortened (`da6841e4…3219`).
- Errors say what happened and what to do next. No exclamation marks, no
  emoji.

## Logo

| File | Use |
|---|---|
| `synche-lockup-on-light.svg` | Mark + wordmark for light backgrounds |
| `synche-lockup-on-dark.svg` | Mark + wordmark for dark backgrounds |
| `synche-mark-adaptive.svg` | Mark alone; switches color with the OS theme (docs) |
| stacked / wordmark / one-color marks | Kept in the external kit only |
| `gui/static/brand/synche-mark-small-jade.svg` | GUI sidebar mark, light |
| `gui/static/brand/synche-mark-small-jade-bright.svg` | GUI sidebar mark, dark |

Rules:

- Use the lockup where the name is not already visible; use the mark alone in
  tight spaces.
- Clear space around the logo equals half the mark's height on every side.
- Minimum sizes: mark 16 px (small variant), lockup 96 px wide, wordmark cap
  height 10 px.
- Below 32 px use the `synche-mark-small-*` files from the kit: heavier
  stroke so the thin arms do not break up. The GUI sidebar (24 px) shows
  the small jade mark on light and the small bright-jade mark on dark,
  picked by CSS from both `prefers-color-scheme` and `data-theme`.
- Jade mark with ink text on light; bright jade with paper text on dark.
- Never recolor outside the palette, add gradients/outlines/shadows, stretch
  or rearrange lockups, or set the name in another typeface.

## Color tokens

Defined in `gui/static/tokens.css`, the source of design tokens for the GUI.
Light is the default; dark follows `prefers-color-scheme` and
`data-theme="light"|"dark"` on `<html>` overrides either way.

| Token | Use | Light | Dark |
|---|---|---|---|
| `--color-bg` | Page background | `#FAFAFA` | `#0A0A0B` |
| `--color-surface` | Panels, cards, inputs | `#FFFFFF` | `#111113` |
| `--color-surface-2` | Hover, selected row | `#F1F1F2` | `#1A1A1D` |
| `--color-border` | Dividers, outlines | `#E4E4E7` | `#27272A` |
| `--color-text` | Primary text | `#0A0A0B` | `#F4F4F5` |
| `--color-muted` | Secondary text, labels | `#5F5F66` | `#9A9AA3` |
| `--color-faint` | Decorative only, never text | `#C4C4CA` | `#3F3F46` |
| `--color-primary` | Primary buttons | `#0A0A0B` | `#F4F4F5` |
| `--color-on-primary` | Text on primary | `#FFFFFF` | `#0A0A0B` |
| `--color-sync` | Brand mark, online, synced, live transfer | `#0E9F6E` | `#3DDC97` |
| `--color-sync-text` | Green text on surfaces | `#0A7A54` | `#5BE6A8` |
| `--color-sync-soft` | Live / selected tint | `#E3F6EE` | `#0F2A1F` |
| `--color-conflict` | Conflicts (violet) | `#6D28D9` | `#C4A5FF` |
| `--color-conflict-soft` | Conflict tint | `#F3EDFF` | `#231A38` |
| `--color-danger` | Errors, failed transfers, destructive | `#C41A48` | `#FF6B8F` |
| `--color-danger-soft` | Error tint | `#FDE8EE` | `#2B1018` |

Contrast (WCAG 2.1): text pairs clear 4.5:1 in both themes (text on bg
18.96:1 light / 18.0:1 dark; muted on surface 6.33:1 / 6.76:1). `--color-sync`
in light mode is for icons, dots and the mark only (3.39:1 on surface, 3:1
minimum); use `--color-sync-text` for green words (5.35:1 on surface).
`--color-conflict` is 7.1:1 / 9.14:1 on surface, `--color-danger` 5.85:1 /
6.96:1. On `--color-bg` the same tokens measure: sync-text 5.13:1 /
12.56:1, conflict 6.81:1 / 9.59:1, danger 5.61:1 / 7.30:1. Focus uses
`--focus-ring`, defined per theme in `tokens.css`, and the single
`:focus-visible` rule in `style.css` applies it to every control.

## Type

Geist for interface text, Geist Mono for IDs, IPs, paths and versions. Both
are © Vercel, SIL Open Font License 1.1 (`gui/static/fonts/OFL.txt`), shipped
as variable `.woff2` files served by Synche itself with system fallbacks —
never from a CDN.

| Token | Size / line |
|---|---|
| `--text-xs` | 11px / 16px |
| `--text-sm` | 12px / 16px |
| `--text-base` | 13px / 20px |
| `--text-md` | 15px / 22px |
| `--text-lg` | 18px / 24px |
| `--text-xl` | 24px / 30px |
| `--font-sans` | Geist |
| `--font-mono` | Geist Mono |
| `--weight-regular` | 400 |
| `--weight-medium` | 500 |
| `--weight-semibold` | 600 |
| `--weight-bold` | 700 |

Base size is 13 px: Synche is a compact tool. Weights: 400 body, 500
controls, 600 headings and names, 700 only for display.

## Spacing, radius, controls

| Token | Value |
|---|---|
| `--space-0` … `--space-16` | 0, 2, 4, 6, 8, 10, 12, 16, 20, 24, 32 px |
| `--radius-sm` | 3px |
| `--radius-md` | 5px |
| `--radius-lg` | 8px |
| `--radius-full` | 999px |
| `--control-sm` | 24px |
| `--control-md` | 28px |
| `--control-lg` | 32px |
| `--shadow-popover` | `0 8px 24px -8px rgb(0 0 0 / 0.18)` plus a 1px border ring |
| `--focus-ring` | focus outline on light/dark |

Compact by default: 28 px controls, 4 px spacing grid, 5 px radius on
controls, 8 px on panels, one primary action per view.

## Layout

A 216 px sidebar (sync status, navigation, this device), a 288 px list pane
and a detail pane. Conflicts, Activity and Settings use the full width. Below
860 px the sidebar becomes a top bar and the list and detail panes show one at
a time.

## Theming

The OS preference is the default via `prefers-color-scheme`. Set
`data-theme="dark"` or `data-theme="light"` on `<html>`
(`document.documentElement.dataset.theme`) to override; remove the attribute
to follow the OS again.

## Assets in this repository

| Path | Contents |
|---|---|
| `docs/assets/brand/` | README lockups, adaptive mark, readme banners (PNG + SVG), og-image and GitHub social preview SVG sources |
| `docs/assets/screenshots/` | README GUI screenshots, light and dark |
| `gui/static/brand/` | favicons, app icon SVG, PNG icons (touch/192/512/maskable), adaptive mark, small header marks (jade, jade-bright), `site.webmanifest` |
| `gui/static/fonts/` | Geist and Geist Mono variable fonts, `fonts.css`, `OFL.txt` |
| `gui/static/tokens.css` | design tokens for the GUI |

Regenerating PNGs from the SVG sources in `docs/assets/brand`:

```sh
rsvg-convert -w 1280 -h 320 readme-banner-light.svg -o readme-banner-light.png
```

Any browser works too (open the SVG, screenshot at native size). The social
SVGs use live Geist text, so the Geist font must be installed for the text to
render; the tracked PNGs were produced with it. Only the README banner PNGs
are tracked. Render the og-image and GitHub social preview PNGs from their
SVGs (1200×630 and 1280×640) before uploading them.

## Current state

The GUI loads `tokens.css` and the fonts; `gui/static/style.css` maps
components to these tokens and redefines none of them, so `tokens.css`
stays the only source.

## License

Geist and Geist Mono are © Vercel, licensed under the SIL Open Font License
1.1 — see `gui/static/fonts/OFL.txt`. The Synche mark and lockups are the
project's own artwork.
