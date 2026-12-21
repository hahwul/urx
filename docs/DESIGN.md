# urx docs design contract

The decisions the stylesheet depends on. Read this before restyling anything.

## Direction

Relay pairs a high-contrast amber landing page with a quiet graphite manual.
The jet and its exhaust share one coordinate system. Keep the hero artwork
decorative and the heading, description and links in HTML.

## Palette

| Token | Light | Dark | Role |
|---|---|---|---|
| `--accent` | `#FCA428` | `#FCA428` | Fills, borders, markers |
| `--accent-text` | `#925108` | `#FCA428` | Amber text |
| `--bg` | `#FBFBF9` | `#101113` | Page |
| `--text` | `#1F222A` | `#D7DAE3` | Body |
| `--heading` | `#0F1116` | `#F9F9FA` | Headings |
| `--muted` | `#5C6270` | `#A2A8B8` | Secondary |
| `--quiet` | `#606674` | `#999FAE` | Small labels |

Use `--accent-text` for text on page surfaces. Raw amber fails WCAG AA on
light backgrounds. The hero surface stays `#FFAB30` in either theme and
uses near-black ink. The primary action uses white on graphite there.

## Theming

One declaration per token via `light-dark()`, with `color-scheme: light dark` on
`:root`. No stored preference means no `data-theme` attribute, so the OS decides.
The toggle sets `data-theme` and persists to `localStorage["urx-theme"]`; a blocking
script in `header.html` applies it before first paint.

Hairlines derive from the text colour with `color-mix()` rather than being a second
palette, so they flip for free.

`light-dark()` is colour-only. The logo swap in `.brand-mark` therefore needs the two
explicit theme rules; that duplication is deliberate and is the only one in the file.

## Type

Inter carries headings and body text. Space Grotesk sets the urx wordmark.
JetBrains Mono sets code and labels. All three are local variable Latin
subsets with their licenses in `static/fonts/`.

## Shape

Use 3px corners for navigation, 4px for buttons and code, and 6px for panels.

## The contrail

The logo's amber exhaust line is the site's one recurring device:

- a short segment under landing section headings
- a 2px left edge on the active sidebar link
- a segment on each provider rule that runs to full width on hover
- a gradient fading across the four pipeline stages

If a new component needs to signal "current" or "start here", use the contrail rather
than inventing another marker.

## Motion

`MOTION_INTENSITY` is deliberately low. Scroll reveals on landing sections, hover
transitions, and nothing else. Everything animated sits behind both
`prefers-reduced-motion: no-preference` and a script-applied `pending` class, so with either absent the
content is simply visible. A global reduce kill-switch closes the stylesheet.

No scroll hijacking, no parallax, no marquees, no infinite loops.

## Layout

The 1600px shell holds a 238px sidebar and the document. At 1200px and
above, the article shares a grid with a sticky 196px table of contents.
Smaller screens show the same native disclosure below the title. At 860px
the navigation collapses. At 600px page padding tightens.

`templates/landing.html` contains the hero and includes the output preview
before the remaining sections in `content/index.md`. The output formats
guide opts into the same partial with `[extra] output_sample = true`.
It replaces the contents rail on that short page. Keep each record in
a separate span so visual line numbers stay aligned when a URL wraps.
Native radio controls switch examples even with JavaScript disabled.

## Navigation is derived, never hand-maintained

The sidebar, prev/next and section listings all come from `site.sections` and
front-matter `weight`. A new page needs `title`, `description`, `weight` and
`toc = true`, and it appears everywhere on its own. This is the most fragile part of
the design: a missing `weight` silently reorders the nav.

## Assets

`tools/brand/generate.sh` regenerates every logo, icon and the OG card from one source
illustration. Notes worth keeping:

- The background cut is a corner floodfill at **14%** fuzz. At 24% it breaks through
  the hull.
- The mark is 1.68:1. Fitted bare into a square it turns to mush at 16px, so icons
  rotate the jet onto the square's diagonal, brighten the hull, and add an amber bloom
  at the thruster. At small sizes colour is the recognition cue, not form.
- The artwork is flat, so a 256-colour palette is visually lossless (RMSE < 1%) and
  cuts the PNGs by 3-4x.
- On light backgrounds the near-white highlight strokes vanish and split the
  silhouette, which is what `mark-light` exists to fix.

## Checks before shipping a visual change

1. Both themes, at 1440 / 1024 / 390 px.
2. `guide/cli-options` is the stress test: the longest TOC.
3. Every amber text pair against its actual background.
4. `hwaro doctor` and `hwaro tool check-links`.
5. Open search with Cmd/Ctrl-K, navigate with arrows and close with Escape.
6. Switch sample formats by keyboard on the home page and output guide.
   Verify copied records omit line numbers and respect line breaks.
