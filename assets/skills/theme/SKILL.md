---
name: theme
description: Customize PUNI's appearance with curated presets, custom WCAG AA color palettes, font scale, corner radius, and wallpaper. Use when the user asks to change colors, switch light/dark mode, or runs `/theme`.
---

# Theme

Manage PUNI's UI theme via the `ui_theme` tool. Themes live under `<data_dir>/themes/` (custom files are `<slug>.json`, active state is `active.json`, max file size 64 KiB).

## Actions (`ui_theme`)

| Action | Purpose | Key parameters |
| --- | --- | --- |
| `list` | List built-in presets, custom themes, and active settings | — |
| `get` | Inspect full hex palettes and WCAG contrast report | `id` (optional, defaults to active) |
| `save` / `create` | Create or update a custom theme (auto-derives all 25 tokens) | `id` or `label`, `description`, `mode`, `seeds` / `light_seeds` / `dark_seeds`, `font_scale`, `corner_radius`, `wallpaper_path`, `wallpaper_opacity`, `clear_wallpaper`, `apply` (default `true`) |
| `apply` | Activate an existing preset/custom theme or tweak mode/layout | `id`, `mode`, `font_scale`, `corner_radius`, `wallpaper_path`, `wallpaper_opacity`, `clear_wallpaper` |
| `delete` | Delete a custom theme (built-ins cannot be deleted) | `id` |
| `reset` | Restore the default PUNI theme, `system` mode, radius `12`, no wallpaper | — |

## Built-in Presets

`default`, `catppuccin`, `tokyo-night`, `dracula`, `nord`, `everforest`, `gruvbox`, `one-dark`, `vesper`, `sakura`.

## JSON / JSONC Schema

Custom theme files support `//` line comments and trailing commas. Colors accept `#rgb`, `#rrggbb`, or `#rrggbbaa` (case-insensitive):

```jsonc
{
  "id": "ocean-teal",
  "label": "Ocean Teal",
  "description": "Deep slate dark palette with crisp teal accents.",
  "mode": "dark",
  "cornerRadius": 12, // 4..=20
  "fontScale": 1.0,   // 0.80..=1.40
  "seeds": {
    "background": "#0F172A",
    "foreground": "#E2E8F0",
    "primary": "#2DD4BF",
    // Optional overrides:
    // "primaryForeground", "accent", "accentSoft",
    // "sidebar", "card", "bubble", "secondary",
    // "border", "borderStrong", "body", "mutedForeground",
    // "link", "success", "warning", "error", "dangerBg", "rail", "shadow"
  }
}
```

Use `light_seeds` and `dark_seeds` (or `light` / `dark` in JSON files) to specify both polarities explicitly. When only `seeds` is given, PUNI derives the matching palette and synthesizes a cohesive opposite-polarity counterpart.

## WCAG AA Thresholds

Always check `contrast.warnings` returned by `ui_theme(action="save")` or `ui_theme(action="get")`:

- `fg` vs `bg`: `>= 4.5:1` (warning below `4.5`)
- `body` vs `card`: `>= 4.5:1` (warning below `4.5`)
- `primary_fg` vs `primary`: `>= 3.0:1` (warning below `3.0`; dark ink is auto-picked on light primaries)
- `link` vs `bg`: `>= 3.0:1` (warning below `3.0`)

If any warning is returned, adjust the offending color(s) and call `ui_theme(action="save", ..., apply=true)` again until `warnings` is empty.

## Wallpaper & Layout Options

- `font_scale`: clamped to `0.80..=1.40`
- `corner_radius`: clamped to `4..=20` (default `12`)
- `wallpaper_path`: relative path resolved strictly inside `<data_dir>/themes/`, or absolute path to a regular image file (`png`, `jpg`, `jpeg`, `webp`, `bmp`, `gif`)
- `wallpaper_opacity`: clamped to `0.03..=0.60` (default `0.15`)
- `clear_wallpaper`: set `true` to remove the wallpaper

## `/theme` Workflow

- Instant commands: `/theme list`, `/theme <id>`, `/theme light|dark|system` (`sáng|tối|hệ thống`), `/theme delete <id>`, `/theme reset`.
- Free-form `/theme <description>`: design a WCAG AA palette, call `ui_theme(action="save", ..., apply=true)`, fix any contrast warnings, then report the theme ID, key hex colors, and `/theme reset`.
- Empty `/theme`: propose 3–4 visual directions without changing the current theme yet.
