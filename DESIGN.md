---
version: alpha
name: infinidysk
description: >-
  Web UI of infinidysk, a Usenet-backed virtual filesystem, styled after the
  Supabase Studio design language: quiet blue-gray neutrals, 1px borders
  instead of shadows, one blue accent, dense settings pages with a grouped side
  nav, and compact tables and panels. Light and dark themes share the same
  roles; color and component tokens ending in `-dark` hold the dark theme.
colors:
  # Light theme: `:root` in ui/src/index.css
  primary: "oklch(0.5 0.19 248)"
  primary-foreground: "oklch(0.99 0 0)"
  background: "oklch(0.99 0.002 260)"
  foreground: "oklch(0.2 0.02 260)"
  card: "oklch(1 0 0)"
  card-foreground: "oklch(0.2 0.02 260)"
  popover: "oklch(1 0 0)"
  popover-foreground: "oklch(0.2 0.02 260)"
  secondary: "oklch(0.96 0.004 260)"
  secondary-foreground: "oklch(0.25 0.02 260)"
  muted: "oklch(0.96 0.004 260)"
  muted-foreground: "oklch(0.52 0.015 260)"
  accent: "oklch(0.95 0.006 260)"
  accent-foreground: "oklch(0.2 0.02 260)"
  success: "oklch(0.58 0.16 145)"
  warning: "oklch(0.68 0.15 70)"
  success-text: "oklch(0.5 0.14 145)"
  warning-text: "oklch(0.51 0.13 65)"
  destructive: "oklch(0.58 0.22 27)"
  chart-imports: "oklch(0.6 0.17 300)"
  chart-playback: "oklch(0.62 0.12 190)"
  border: "oklch(0.91 0.006 260)"
  input: "oklch(0.89 0.006 260)"
  ring: "oklch(0.5 0.19 248)"
  sidebar: "oklch(0.205 0.036 262)"
  sidebar-foreground: "oklch(0.86 0.014 262)"
  sidebar-primary: "oklch(0.7 0.15 248)"
  sidebar-primary-foreground: "oklch(0.165 0.012 260)"
  sidebar-accent: "oklch(0.285 0.042 262)"
  sidebar-accent-foreground: "oklch(0.97 0.004 260)"
  sidebar-border: "oklch(1 0 0 / 8%)"
  sidebar-ring: "oklch(0.7 0.15 248)"
  # Dark theme: `.dark` in ui/src/index.css
  primary-dark: "oklch(0.64 0.18 248)"
  primary-foreground-dark: "oklch(0.165 0.012 260)"
  background-dark: "oklch(0.165 0.012 260)"
  foreground-dark: "oklch(0.95 0.004 260)"
  card-dark: "oklch(0.195 0.013 260)"
  card-foreground-dark: "oklch(0.95 0.004 260)"
  popover-dark: "oklch(0.21 0.014 260)"
  popover-foreground-dark: "oklch(0.95 0.004 260)"
  secondary-dark: "oklch(0.25 0.014 260)"
  secondary-foreground-dark: "oklch(0.95 0.004 260)"
  muted-dark: "oklch(0.235 0.013 260)"
  muted-foreground-dark: "oklch(0.68 0.015 260)"
  accent-dark: "oklch(0.26 0.016 260)"
  accent-foreground-dark: "oklch(0.97 0.004 260)"
  success-dark: "oklch(0.7 0.17 145)"
  warning-dark: "oklch(0.78 0.14 75)"
  success-text-dark: "oklch(0.7 0.17 145)"
  warning-text-dark: "oklch(0.78 0.14 75)"
  destructive-dark: "oklch(0.68 0.19 24)"
  chart-imports-dark: "oklch(0.68 0.16 300)"
  chart-playback-dark: "oklch(0.72 0.12 190)"
  border-dark: "oklch(1 0 0 / 9%)"
  input-dark: "oklch(1 0 0 / 13%)"
  ring-dark: "oklch(0.64 0.18 248)"
  sidebar-dark: "oklch(0.14 0.012 260)"
  sidebar-foreground-dark: "oklch(0.8 0.01 260)"
  sidebar-primary-dark: "oklch(0.64 0.18 248)"
  sidebar-primary-foreground-dark: "oklch(0.165 0.012 260)"
  sidebar-accent-dark: "oklch(0.22 0.014 260)"
  sidebar-accent-foreground-dark: "oklch(0.97 0.004 260)"
  sidebar-border-dark: "oklch(1 0 0 / 8%)"
  sidebar-ring-dark: "oklch(0.64 0.18 248)"
  # Stall causes: `causes` in ui/src/pages/traces.tsx; same in both themes
  stall-link: "oklch(0.7 0.17 55)"
  stall-budget: "oklch(0.62 0.17 300)"
  stall-permit: "oklch(0.74 0.15 75)"
  stall-connection: "oklch(0.66 0.18 40)"
  stall-pipeline: "oklch(0.66 0.11 190)"
  stall-latency: "oklch(0.62 0.17 250)"
  stall-transfer: "oklch(0.7 0.13 220)"
  stall-decode: "oklch(0.68 0.16 145)"
  stall-disk: "oklch(0.64 0.12 110)"
  stall-shared: "oklch(0.66 0.14 350)"
  stall-other: "oklch(0.6 0 0)"
typography:
  page-title: { fontFamily: "Geist Variable", fontSize: 20px, fontWeight: 500, lineHeight: 1.4, letterSpacing: -0.025em }
  section-title: { fontFamily: "Geist Variable", fontSize: 18px, fontWeight: 500, lineHeight: 1.56, letterSpacing: -0.025em }
  dialog-title: { fontFamily: "Geist Variable", fontSize: 16px, fontWeight: 500, lineHeight: 1 }
  panel-title: { fontFamily: "Geist Variable", fontSize: 14px, fontWeight: 500, lineHeight: 1.43 }
  body: { fontFamily: "Geist Variable", fontSize: 14px, fontWeight: 400, lineHeight: 1.43 }
  label: { fontFamily: "Geist Variable", fontSize: 14px, fontWeight: 500, lineHeight: 1 }
  caption: { fontFamily: "Geist Variable", fontSize: 12px, fontWeight: 400, lineHeight: 1.33 }
  meta-label: { fontFamily: "Geist Variable", fontSize: 12px, fontWeight: 500, lineHeight: 1.33, letterSpacing: 0.025em }
  button: { fontFamily: "Geist Variable", fontSize: 14px, fontWeight: 500, lineHeight: 1.43 }
  button-sm: { fontFamily: "Geist Variable", fontSize: 12.8px, fontWeight: 500, lineHeight: 1.43 }
  badge: { fontFamily: "Geist Variable", fontSize: 12px, fontWeight: 500, lineHeight: 1.33 }
  numeric: { fontFamily: "Geist Variable", fontSize: 14px, fontWeight: 400, lineHeight: 1.43, fontFeature: "'tnum'" }
  metric: { fontFamily: "Geist Mono Variable", fontSize: 18px, fontWeight: 500, lineHeight: 1.56, fontFeature: "'tnum'" }
  mono: { fontFamily: "Geist Mono Variable", fontSize: 14px, fontWeight: 400, lineHeight: 1.43 }
  mono-caption: { fontFamily: "Geist Mono Variable", fontSize: 12px, fontWeight: 400, lineHeight: 1.33 }
rounded:
  sm: 3.6px
  md: 4.8px
  lg: 6px
  xl: 8.4px
  full: 9999px
spacing:
  xs: 4px
  sm: 8px
  md: 12px
  lg: 16px
  xl: 24px
  2xl: 32px
  3xl: 40px
  control-height: 32px
  control-height-sm: 28px
  table-head-height: 40px
  sidebar-width: 224px
  topbar-height: 48px
  settings-nav-width: 192px
  form-max-width: 576px
  form-wide-max-width: 768px
  content-max-width: 1152px
components:
  # Light theme
  page: { backgroundColor: "{colors.background}", textColor: "{colors.foreground}", typography: "{typography.body}" }
  page-title: { textColor: "{colors.foreground}", typography: "{typography.page-title}" }
  section-title: { textColor: "{colors.foreground}", typography: "{typography.section-title}" }
  page-description: { backgroundColor: "{colors.background}", textColor: "{colors.muted-foreground}", typography: "{typography.body}" }
  meta-label: { textColor: "{colors.muted-foreground}", typography: "{typography.meta-label}" }
  sidebar: { backgroundColor: "{colors.sidebar}", textColor: "{colors.sidebar-foreground}", width: 224px }
  sidebar-item: { textColor: "{colors.sidebar-foreground}", typography: "{typography.body}", rounded: "{rounded.md}", height: 32px, padding: 0 8px }
  sidebar-item-active: { backgroundColor: "{colors.sidebar-accent}", textColor: "{colors.sidebar-accent-foreground}", rounded: "{rounded.md}", height: 32px }
  sidebar-item-active-icon: { textColor: "{colors.sidebar-primary}", size: 16px }
  sidebar-divider: { backgroundColor: "{colors.sidebar-border}", height: 1px }
  sidebar-focus-ring: { backgroundColor: "{colors.sidebar-ring}", width: 3px }
  settings-nav-item-active: { backgroundColor: "{colors.accent}", textColor: "{colors.accent-foreground}", rounded: "{rounded.md}", height: 32px }
  panel: { backgroundColor: "{colors.card}", textColor: "{colors.card-foreground}", rounded: "{rounded.lg}" }
  card: { backgroundColor: "{colors.card}", textColor: "{colors.card-foreground}", rounded: "{rounded.xl}", padding: 16px }
  metric-tile: { backgroundColor: "{colors.card}", textColor: "{colors.foreground}", typography: "{typography.metric}", padding: 12px }
  table-head: { textColor: "{colors.muted-foreground}", typography: "{typography.meta-label}", height: 40px, padding: 0 8px }
  table-cell: { textColor: "{colors.foreground}", typography: "{typography.body}", padding: 8px }
  button-primary: { backgroundColor: "{colors.primary}", textColor: "{colors.primary-foreground}", typography: "{typography.button}", rounded: "{rounded.lg}", height: 32px, padding: 0 10px }
  button-outline: { backgroundColor: "{colors.background}", textColor: "{colors.foreground}", typography: "{typography.button}", rounded: "{rounded.lg}", height: 32px, padding: 0 10px }
  button-outline-hover: { backgroundColor: "{colors.muted}", textColor: "{colors.foreground}" }
  button-secondary: { backgroundColor: "{colors.secondary}", textColor: "{colors.secondary-foreground}", typography: "{typography.button}", rounded: "{rounded.lg}", height: 32px }
  button-ghost: { textColor: "{colors.foreground}", typography: "{typography.button}", rounded: "{rounded.lg}" }
  button-ghost-hover: { backgroundColor: "{colors.muted}", textColor: "{colors.foreground}" }
  button-destructive: { textColor: "{colors.foreground}", typography: "{typography.button}", rounded: "{rounded.lg}", height: 32px }
  button-link: { textColor: "{colors.primary}", typography: "{typography.button}" }
  button-sm: { typography: "{typography.button-sm}", rounded: "{rounded.lg}", height: 28px, padding: 0 10px }
  button-icon-sm: { rounded: "{rounded.lg}", size: 28px }
  input: { textColor: "{colors.foreground}", typography: "{typography.body}", rounded: "{rounded.lg}", height: 32px, padding: 4px 10px }
  field-label: { textColor: "{colors.foreground}", typography: "{typography.label}" }
  field-hint: { textColor: "{colors.muted-foreground}", typography: "{typography.caption}" }
  field-error: { textColor: "{colors.destructive}", typography: "{typography.caption}" }
  switch-off: { backgroundColor: "{colors.input}", rounded: "{rounded.full}", height: 18.4px, width: 32px }
  switch-on: { backgroundColor: "{colors.primary}", rounded: "{rounded.full}", height: 18.4px, width: 32px }
  menu: { backgroundColor: "{colors.popover}", textColor: "{colors.popover-foreground}", rounded: "{rounded.lg}", padding: 4px }
  menu-item-focus: { backgroundColor: "{colors.accent}", textColor: "{colors.accent-foreground}", rounded: "{rounded.md}" }
  dialog: { backgroundColor: "{colors.popover}", textColor: "{colors.popover-foreground}", rounded: "{rounded.xl}", padding: 16px }
  tooltip: { backgroundColor: "{colors.foreground}", textColor: "{colors.background}", typography: "{typography.caption}", rounded: "{rounded.md}", padding: 6px 12px }
  toast: { backgroundColor: "{colors.popover}", textColor: "{colors.popover-foreground}", rounded: "{rounded.lg}" }
  alert: { backgroundColor: "{colors.card}", textColor: "{colors.card-foreground}", rounded: "{rounded.lg}", padding: 8px 10px }
  alert-destructive: { backgroundColor: "{colors.card}", textColor: "{colors.destructive}", rounded: "{rounded.lg}", padding: 8px 10px }
  badge: { textColor: "{colors.foreground}", typography: "{typography.badge}", rounded: "{rounded.full}", height: 20px, padding: 2px 8px }
  badge-secondary: { backgroundColor: "{colors.secondary}", textColor: "{colors.secondary-foreground}", typography: "{typography.badge}", rounded: "{rounded.full}", height: 20px }
  status-success: { backgroundColor: "{colors.success}", rounded: "{rounded.full}", size: 8px }
  status-warning: { backgroundColor: "{colors.warning}", rounded: "{rounded.full}", size: 8px }
  status-destructive: { backgroundColor: "{colors.destructive}", rounded: "{rounded.full}", size: 8px }
  status-in-progress: { backgroundColor: "{colors.primary}", rounded: "{rounded.full}", size: 8px }
  status-neutral: { backgroundColor: "{colors.muted-foreground}", rounded: "{rounded.full}", size: 8px }
  empty-state: { textColor: "{colors.foreground}", rounded: "{rounded.lg}", padding: 64px 24px }
  skeleton: { backgroundColor: "{colors.muted}", rounded: "{rounded.md}" }
  code-block: { backgroundColor: "{colors.muted}", textColor: "{colors.foreground}", typography: "{typography.mono-caption}", rounded: "{rounded.md}", padding: 12px }
  separator: { backgroundColor: "{colors.border}", height: 1px }
  focus-ring: { backgroundColor: "{colors.ring}", width: 3px }
  chart-series-playback: { backgroundColor: "{colors.chart-playback}" }
  chart-series-imports: { backgroundColor: "{colors.chart-imports}" }
  chart-series-health: { backgroundColor: "{colors.primary}" }
  # Dark theme
  page-dark: { backgroundColor: "{colors.background-dark}", textColor: "{colors.foreground-dark}", typography: "{typography.body}" }
  page-description-dark: { backgroundColor: "{colors.background-dark}", textColor: "{colors.muted-foreground-dark}", typography: "{typography.body}" }
  sidebar-dark: { backgroundColor: "{colors.sidebar-dark}", textColor: "{colors.sidebar-foreground-dark}", width: 224px }
  sidebar-item-active-dark: { backgroundColor: "{colors.sidebar-accent-dark}", textColor: "{colors.sidebar-accent-foreground-dark}" }
  sidebar-item-active-icon-dark: { textColor: "{colors.sidebar-primary-dark}", size: 16px }
  sidebar-divider-dark: { backgroundColor: "{colors.sidebar-border-dark}", height: 1px }
  sidebar-focus-ring-dark: { backgroundColor: "{colors.sidebar-ring-dark}", width: 3px }
  settings-nav-item-active-dark: { backgroundColor: "{colors.accent-dark}", textColor: "{colors.accent-foreground-dark}" }
  panel-dark: { backgroundColor: "{colors.card-dark}", textColor: "{colors.card-foreground-dark}", rounded: "{rounded.lg}" }
  menu-dark: { backgroundColor: "{colors.popover-dark}", textColor: "{colors.popover-foreground-dark}", rounded: "{rounded.lg}", padding: 4px }
  button-primary-dark: { backgroundColor: "{colors.primary-dark}", textColor: "{colors.primary-foreground-dark}" }
  button-secondary-dark: { backgroundColor: "{colors.secondary-dark}", textColor: "{colors.secondary-foreground-dark}" }
  button-ghost-hover-dark: { backgroundColor: "{colors.muted-dark}", textColor: "{colors.foreground-dark}" }
  field-error-dark: { textColor: "{colors.destructive-dark}", typography: "{typography.caption}" }
  switch-off-dark: { backgroundColor: "{colors.input-dark}", rounded: "{rounded.full}" }
  tooltip-dark: { backgroundColor: "{colors.foreground-dark}", textColor: "{colors.background-dark}", typography: "{typography.caption}" }
  alert-destructive-dark: { backgroundColor: "{colors.card-dark}", textColor: "{colors.destructive-dark}" }
  status-success-dark: { backgroundColor: "{colors.success-dark}", rounded: "{rounded.full}", size: 8px }
  status-warning-dark: { backgroundColor: "{colors.warning-dark}", rounded: "{rounded.full}", size: 8px }
  status-destructive-dark: { backgroundColor: "{colors.destructive-dark}", rounded: "{rounded.full}", size: 8px }
  separator-dark: { backgroundColor: "{colors.border-dark}", height: 1px }
  focus-ring-dark: { backgroundColor: "{colors.ring-dark}", width: 3px }
  chart-series-playback-dark: { backgroundColor: "{colors.chart-playback-dark}" }
  chart-series-imports-dark: { backgroundColor: "{colors.chart-imports-dark}" }
  chart-series-health-dark: { backgroundColor: "{colors.primary-dark}" }
  # Stall causes (both themes)
  chart-series-stall-budget: { backgroundColor: "{colors.stall-budget}" }
  chart-series-stall-permit: { backgroundColor: "{colors.stall-permit}" }
  chart-series-stall-connection: { backgroundColor: "{colors.stall-connection}" }
  chart-series-stall-pipeline: { backgroundColor: "{colors.stall-pipeline}" }
  chart-series-stall-latency: { backgroundColor: "{colors.stall-latency}" }
  chart-series-stall-transfer: { backgroundColor: "{colors.stall-transfer}" }
  chart-series-stall-decode: { backgroundColor: "{colors.stall-decode}" }
  chart-series-stall-disk: { backgroundColor: "{colors.stall-disk}" }
  chart-series-stall-shared: { backgroundColor: "{colors.stall-shared}" }
  chart-series-stall-other: { backgroundColor: "{colors.stall-other}" }
---

# infinidysk design system

The design system for the web UI in `ui/`. Agents read it before adding or changing UI, and UI audits measure the code against it. The front matter holds the tokens ([DESIGN.md format](https://github.com/google-labs-code/design.md), version alpha); the sections say how to apply them.

**Precedence**

1. `AGENTS.md` project rules win: decimal units, *unowned* and *unlinked* wording, no media titles, every page usable on mobile.
2. Token values mirror `ui/src/index.css` (`:root` is light, `.dark` is dark) and the shadcn primitives in `ui/src/components/ui/`. Change a value here and in `index.css` in the same commit.
3. Roles, patterns, copy and accessibility rules follow the [Supabase Design System](https://supabase.com/design-system) used by Supabase Studio, translated to this stack. Names in parentheses, like (`FormItemLayout`), are the Supabase source; use the repo building block named next to them.
4. Values come from this file, not from Supabase. Studio uses 26px buttons, 24px page titles and 16px table cell padding; this UI uses the sizes below. Do not "correct" them toward Supabase.

**Stack.** React 19 and Vite, shadcn/ui (`radix-nova` style) on Tailwind CSS v4, Radix primitives, lucide-react, sonner, TanStack Query, React Router, i18next with react-i18next. There is no form library, chart library or Markdown renderer; the patterns below say what to use instead.

## Overview

infinidysk's UI is an operator console for a media backend. People open it to check that playback and imports are healthy, fix what is not, or change a setting, then leave. It should feel calm, technical and trustworthy: dense but never cramped, quiet until something needs attention.

The look follows Supabase Studio:

- **Quiet neutrals.** Blue-gray surfaces in both themes. Dark is near-black with the logo background's blue tint (`#070e1c`); light is near-white beside a navy shell, the one part that is dark in both. The theme follows the OS unless the user picks Light or Dark in the account menu.
- **Structure from lines, not shadows.** 1px borders and rings separate surfaces; elevation is a small tonal step.
- **One accent.** infinidysk blue (the logo arrow, `#0194f7`) marks the main action, links, focus, selection and work in progress. Everything else is neutral; status colors only report state, and data colors only appear in charts.
- **Dense and technical.** 14px body text, 12px secondary text, 32px controls (28px in toolbars and tables), compact tables. Technical values (paths, hosts, keys, IDs, versions, logs) are set in Geist Mono; numbers use tabular figures.
- **Predictable structure.** A left sidebar shell; every page is a header followed by panels and tables; settings are a grouped side nav, a form column and a sticky save bar.

## Colors

The palette is the one already implemented in the app; keep it. It comes from the logo: the arrow's blue (`#0194f7`) is `primary`, its green (`#23a336`) is `success`, `chart-playback` sits near its teal (`#139c8f`), and dark surfaces take the logo background's navy tint (`#070e1c`). The shell of the light theme is that navy, lifted off black. Neutrals are blue-gray (hue 260) in both themes.

### Roles

| Role | Token (Tailwind) | Use |
|---|---|---|
| Page | `background` (`bg-background`) | App background; sticky save bar at `/90` |
| Raised surface | `card` (`bg-card`) | Panels, cards, tables, metric tiles, alerts, option cards |
| Floating surface | `popover` (`bg-popover`) | Menus, select lists, dialogs, toasts |
| Tinted fill | `muted` (`bg-muted`, `bg-muted/50`) | Row hover, dialog and card footers, code blocks, skeletons, tracks |
| Neutral selection | `accent` (`bg-accent`) | Focused menu item, active settings nav item; `/60` for hover |
| Quiet fill | `secondary` (`bg-secondary`) | Secondary button and badge, a toolbar toggle that is on |
| Text | `foreground` | Primary text |
| Secondary text | `muted-foreground` | Descriptions, hints, metadata, table heads, placeholders, inactive nav, icons |
| Divider | `border` | Every 1px divider (`border`, `border-b`, `divide-y` default to it) |
| Field outline | `muted-foreground/80` | Inputs, textareas, selects, tag inputs and unchecked checkboxes |
| Control detail | `input` | Outline toggles, switch off-track, dark field fills |
| Accent | `primary` | Main action, links, selection, in-progress state, health checks series |
| Focus | `ring` | Focus rings (`border-ring` with `ring-ring/50`; the base `outline-ring`) |
| Status | `success`, `warning`, `destructive`; `success-text`, `warning-text` | Healthy or completed; degraded or needs a look; failed, blocking or destructive. The `-text` pair is for status-colored text |
| Data | `chart-playback`, `chart-imports`, `stall-*`, backbone hues | Chart series and categories (Data palettes) |
| Shell | `sidebar`, `sidebar-foreground`, `sidebar-accent`, `sidebar-accent-foreground`, `sidebar-primary`, `sidebar-border`, `sidebar-ring` | Sidebar and mobile top bar: navy in light, a step darker than the page in dark (Navy shell) |

### Navy shell

- Both shell `<header>`s carry `shell dark` in both themes, so everything on them takes the dark tokens: text, pills, dots, focus rings and native controls. Write shell markup with the normal token classes and no `dark:` variants.
- `.shell` in `index.css` corrects four of them for the light theme's navy. `muted-foreground` is `oklch(0.76 0.02 262)`, and `primary` and `ring` are `oklch(0.7 0.15 248)`: the dark theme's own miss 4.5:1 on the active row and in the account initial. `muted` is `sidebar-accent`, so a muted fill is navy and not gray.
- What the shell opens (menus, tooltips) renders outside it and follows the page's theme.
- Navy is for the shell only. A panel, a header or an empty state on the page never takes it.

### Accent

(Supabase: [Color usage](https://supabase.com/design-system/docs/color-usage) › Primary and brand colors)

- `primary` is the only accent: the filled primary button; links and inline actions (`text-primary`, `variant="link"`); focus rings; selected state (`bg-primary/15 text-primary` on segments and chips, `border-primary ring-1 ring-primary` on option cards, the active nav icon); in-progress status; the health checks series.
- No second accent hue, no gradients, no colored section backgrounds or decorative tints.
- Hover is neutral (`hover:bg-muted`, `hover:bg-accent/60`), never a lighter blue.

### Status

| State | Token | Examples |
|---|---|---|
| Healthy, completed, live | `success` | Healthy, Completed, mounted, file open |
| Degraded, waiting, needs a look | `warning` | Degraded, Suspect, Waiting, stalls, update available |
| Failed, blocking, destructive | `destructive` | Failed, Needs action, Missing articles, errors |
| In progress | `primary` | Repairing, tracing |
| Neutral, idle, off | `muted-foreground` (dot at `/50`) | Unchecked, Queued, Paused, Ignored |

- A status color never stands alone: pair it with a label (`Status`) or an icon (Supabase Charts: status colors "always ship with an icon or label").
- Dots, icons, fills, borders and chart marks use `success` and `warning`; text uses `text-success-text` and `text-warning-text`, which are darker in light and the same as the base tokens in dark. `destructive` and `primary` pass as text and have no `-text` variant.
- Use colored text sparingly. Prefer a colored dot or icon beside neutral text; color the text itself only for short values that must stand out, such as an error count above zero.
- Don't tint the icons of destructive actions red; the confirmation dialog carries the destructive styling (Supabase Icons).

### Data palettes

Charts reuse the theme tokens, and two categorical sets have fixed colors of their own. Keep every assignment: a series or category has the same color on every chart, and a new one reuses an existing color before a new color is added.

| Series | Color |
|---|---|
| Playback (workload) | `chart-playback` |
| Health checks (workload), reads, cache hit ratio, provider requests | `primary` |
| Imports (workload), provider throughput | `chart-imports` |
| Stalls, missing articles | `warning` |
| Errors, failures, outages | `destructive` |
| Rescue reasons, by reason (never by rank) | not found `warning`, timed out `destructive`, corrupt `chart-imports`, network `primary`, every other reason `muted-foreground` |

Stall causes on trace timelines (`causes` in `pages/traces.tsx`):

| Cause | Token | Value |
|---|---|---|
| Link (torrent files only) | `stall-link` | `oklch(0.7 0.17 55)` |
| Budget | `stall-budget` | `oklch(0.62 0.17 300)` |
| Permit | `stall-permit` | `oklch(0.74 0.15 75)` |
| Connection | `stall-connection` | `oklch(0.66 0.18 40)` |
| Pipeline | `stall-pipeline` | `oklch(0.66 0.11 190)` |
| Latency | `stall-latency` | `oklch(0.62 0.17 250)` |
| Transfer | `stall-transfer` | `oklch(0.7 0.13 220)` |
| Decode | `stall-decode` | `oklch(0.68 0.16 145)` |
| Disk | `stall-disk` | `oklch(0.64 0.12 110)` |
| Shared | `stall-shared` | `oklch(0.66 0.14 350)` |
| Other | `stall-other` | `oklch(0.6 0 0)` |

Backbone lanes in the provider priority editor (`pages/providers.tsx`): `oklch(0.66 0.15 h)` with `h = round(20 + i × 360 / n)`, where `i` is the backbone's position in the provider catalog and `n` the number of backbones in it, so a backbone keeps its color across visits.

- Stall and backbone colors are the same in both themes. On light cards several sit below 3:1, so they never carry meaning alone: each comes with a label or legend.

### Contrast

WCAG 2 ratios computed from the oklch values (sRGB):

| Token | Light on `background` | Dark on `background` | As text |
|---|---|---|---|
| `foreground` | 17.6:1 | 16.7:1 | Yes |
| `muted-foreground` | 5.4:1 (4.9:1 on `muted`) | 6.7:1 (5.8:1 on `muted`) | Yes |
| `primary` | 5.6:1 | 5.8:1 | Yes |
| `primary-foreground` on `primary` | 5.6:1 (white) | 5.8:1 (near-black) | Yes; 4.7:1 and 4.9:1 at the `/90` hover |
| `success` | 3.9:1 | 7.7:1 | No; use `success-text`. Icons, dots, borders |
| `warning` | 2.9:1 | 9.4:1 | No; use `warning-text`. Icons only beside a label in light |
| `success-text` | 5.5:1 (4.7:1 on its `/15` tint) | 7.7:1 | Yes |
| `warning-text` | 5.8:1 (5.3:1 on `muted`) | 9.4:1 | Yes |
| `destructive` | 4.7:1 (4.0:1 on its `/10` tint) | 6.1:1 (4.8:1 on its `/20` tint) | Yes, except on its own tint in light |
| `chart-imports`, `chart-playback` on `card` | 4.2:1, 3.4:1 | 6.0:1, 7.8:1 | Chart marks |
| Stall causes, backbone hues on `card` | 2.4–4.0:1 | 4.6–7.8:1 | Chart marks, always labelled |

On the navy shell of the light theme:

| Element | On `sidebar` | On `sidebar-accent` (active row) |
|---|---|---|
| Nav text (`sidebar-foreground/80`; active `sidebar-accent-foreground`) | 7.9:1 | 13.2:1 |
| `muted-foreground` | 8.4:1 | 6.7:1 |
| `primary` (wordmark, active icon, focus ring) | 6.8:1 | 5.4:1 |
| Count pill (`muted-foreground` on `foreground/10`) | 6.5:1 | 5.0:1 |
| Warning pill (`warning-text` on `warning/10`) | 7.5:1 | 5.9:1 |
| Account initial (`primary` on `primary/15`) | 5.3:1 | 4.6:1 on the `/60` hover |

Targets: 4.5:1 for text; 3:1 for large text (24px, or 18.7px at weight 700), icons, control borders, focus rings and chart marks. The palette stays as implemented: meet the targets by choosing where each color appears (the "As text" column), not by adding or shifting colors. The exceptions: `success-text` and `warning-text` exist because light `success` and `warning` can't carry text; and for `primary`, light uses a deeper blue than the logo so white labels pass, while dark buttons carry near-black labels because no blue passes both as text on the dark page and under a white label. Filled `primary` hovers at `/90`; lower opacities drop the label below 4.5:1.

### Supabase vocabulary

Supabase docs and examples use their own class names. Translate them:

| Supabase | This repo |
|---|---|
| `bg-studio`, `bg` | `bg-background` |
| `bg-surface-75`, `bg-surface-100`, `bg-200` | `bg-card` |
| `bg-surface-200`, `bg-muted` | `bg-muted` |
| `bg-surface-300`, `bg-button` | `bg-secondary` |
| `bg-overlay`, `bg-dialog` | `bg-popover` |
| `bg-control`, `bg-selection` | `bg-accent` |
| `text-foreground` | `text-foreground` |
| `text-foreground-light`, `-lighter`, `-muted` | `text-muted-foreground` (there is no third text tier) |
| `border-default`, `border-muted`, `border-secondary` | `border-border` |
| `border-strong`, `border-control` | `border-muted-foreground/80` for fields |
| `brand`, `primary`, `primary-solid`, `primary-bright` | `primary` |
| `ring-ring`, `focus-ring` | `ring-ring/50` (built into primitives) |
| `--chart-1` … `--chart-8` | The series colors and data palettes (Data palettes) |

### Rules

- Colors come from this palette: the theme tokens in `ui/src/index.css` and the data palettes (`causes` in `pages/traces.tsx`, backbone hues in `pages/providers.tsx`). Components use token classes (`bg-card`, `text-muted-foreground`) and SVG charts `var(--color-*)`; no other hex, `rgb()`, `hsl()` or `oklch()` literals and no Tailwind palette classes (`text-green-600`, `bg-zinc-900`).
- Opacity modifiers on tokens are fine (`bg-primary/15`, `bg-muted/50`, `bg-foreground/10`, `text-sidebar-foreground/80`).
- Reuse an existing color before adding one. A new color is a CSS variable for both themes in `index.css`, mapped in `@theme inline`, and a token here.
- Components never branch on the theme; tokens resolve per theme (Supabase Charts). `dark:` variants belong in `components/ui/` primitives only.

## Typography

Fonts: **Geist Variable** for UI text and **Geist Mono Variable** for technical values, self-hosted through `@fontsource-variable` (fallbacks `ui-sans-serif, system-ui, sans-serif` and `ui-monospace, monospace`). `body` sets `text-sm antialiased`.

| Role | Token | Tailwind | Use | Supabase role |
|---|---|---|---|---|
| Page title | `page-title` | `text-xl font-medium tracking-tight` | `PageHeader` h1, sign-in and setup h1 | `heading-title` |
| Section title | `section-title` | `text-lg font-medium tracking-tight` | Settings category header h2 | `heading-section` |
| Dialog title | `dialog-title` | `text-base font-medium leading-none` | `DialogTitle`, `AlertDialogTitle`, `CardTitle` | `heading-subSection` |
| Panel title | `panel-title` | `font-medium` | Panel and chart headers, page section h2, item names | `heading-default` |
| Body | `body` | `text-sm` (inherited) | Everything else | `text-sm` |
| Label | `label` | `Label` | Form labels | — |
| Caption | `caption` | `text-xs` | Field hints, panel descriptions, row metadata, tooltips | `heading-compact` |
| Meta label | `meta-label` | `text-xs font-medium tracking-wide uppercase text-muted-foreground` | Nav group labels, sub-headings inside panels and dialogs, table heads | `heading-meta` |
| Numeric | `numeric` | `tabular-nums` | Counts, sizes, rates, durations, live values | — |
| Metric | `metric` | `font-mono text-lg font-medium tabular-nums` | Metric tile values | `MetricCard` value |
| Mono | `mono`, `mono-caption` | `font-mono`, `font-mono text-xs` | Paths, hosts, keys, IDs, versions, logs, raw errors | inline code |

- Two weights: 400 and 500 (`font-medium`). No semibold or bold text; emphasis uses `font-medium`.
- `tracking-tight` only on page and section titles.
- Supabase sets meta labels in mono; here they use Geist with `tracking-wide`. Write the source text in sentence case and let `uppercase` transform it.
- One h1 per page (from `PageHeader`), h2 for sections and panels, h3 for groups inside them. Pick the level by structure and the style by role.
- Minimum 12px (`text-xs`). Smaller arbitrary sizes (`text-[11px]`, `text-[0.65rem]`) only inside fixed-size chips (counters, avatar initials) and dense monospace visualizations such as trace timelines.
- Technical values in `font-mono`; inputs that hold them get `className="font-mono"`.
- `tabular-nums` wherever values update live or line up in columns; right-align them in tables.
- Long values: `truncate` names in tables and expose the full value on hover and focus; `break-words` or `break-all` for paths and error text; `text-pretty` for multi-line descriptions.

## Layout

### App shell

- From `lg` (1024px): a 224px sidebar (`shell dark w-56 bg-sidebar border-r`), sticky at full height. It is the page's `<header>`, as the top bar is below `lg`, so the brand, status and version are in a landmark at every width. Top to bottom: the 48px brand row (`border-b px-4`; the wordmark is lowercase `infinidysk` with `dysk` in `text-primary`, as on the docs site), primary nav (scrolls when the window is short), and a footer (`border-t p-2`) with the live status block, the account menu and the version link. On an unreleased build the version link shows the build name (`edge-20261203.1530`) in mono, with an outline badge for its channel (`Edge`, `Nightly`) after the wordmark.
- Below `lg`: a sticky 48px top bar (`shell dark bg-sidebar border-b z-30`) with the brand and a menu button; the menu opens inline below it with the same nav, status, account and version, and scrolls within the viewport.
- The live maintenance row shows the job title above a wrapping step label, with a non-shrinking count or percentage at the right. Neither label is truncated.
- Main column: `mx-auto w-full max-w-6xl px-4 py-6 lg:px-8 lg:py-8`. App-wide banners render at the top of main, for a condition that affects every page: the lost connection first, then a new build and the library conversion; each page renders inside an error boundary keyed by route.

### Page anatomy

(Supabase: [Layout](https://supabase.com/design-system/docs/ui-patterns/layout), Page Header, Page Section)

1. **Back link**, detail routes only (`/system/traces/:id`): `← System` above the header (`mb-3 inline-flex items-center gap-1 text-xs text-muted-foreground hover:text-foreground`, `ArrowLeft size-3.5`). Top-level pages need no breadcrumbs; the sidebar shows where you are. Add breadcrumbs only if routes get deeper than two levels.
2. **`PageHeader`** (`ui/src/ui.tsx`): title, optional one-line description, page actions on the right, wrapping on narrow screens, `mb-6`. Skip the description when the page explains itself (Supabase: header meta is optional).
3. **Page notices**: `Alert`s right below the header (`mb-6`): restart required, queue paused, import report, update available.
4. **Content** stacked with `space-y-6`. When a page has several sections, each gets a header: `h2` panel title, caption description, actions on the right (Supabase `PageSectionTitle`, `PageSectionDescription`, `PageSectionAside`).

### Width

Pick the width by content, not by page type (Supabase).

| Content | Width | Supabase |
|---|---|---|
| Settings categories | `max-w-3xl` (768px) | `small` (768px) |
| Focused forms | `max-w-xl` (576px) | `small` |
| Lists, tables, dashboards, detail pages | the shell, `max-w-6xl` (1152px) | `default` (1200px) |
| Dense logs and traces | the shell; scroll inside the panel | `full` |
| Sign-in and setup | `max-w-sm` (384px) | Interstitial (400px) |

### Settings

- Grid `md:grid-cols-[12rem_1fr] md:gap-10`; 24px gap when stacked.
- Side nav: groups (Sources, Delivery, Automation, System) with meta-label headings (`px-2 pb-1`) and 20px between groups; items `h-8 rounded-md px-2`, active `bg-accent text-accent-foreground font-medium`, inactive `text-muted-foreground hover:bg-accent/60 hover:text-foreground`. Below `md` it becomes a full-width `Select` with the same groups.
- **Sources** names each page after the source: Usenet, Debrid. A list of what is in it says what that is: "Usenet providers", "Debrid accounts". "Providers" alone could be both.
- Above it, in both layouts, a full-width outline button opens the settings search (`SettingsSearch`). From `md` it shows its shortcut.
- Each category renders a `Section`: header (`section-title` and description, `border-b pb-5 mb-6`), then its groups (`space-y-6`). A group is a `SettingsPanel`: an optional meta-label title, then a `bg-card` bordered panel with one field per row, rows split by 1px dividers and padded 16px. Selects with long choices such as the unowned file action use the full width and wrap the selected text. Short controls (inputs, selects, sliders) sit beside their label (`Field layout="row"`); long ones (lists, tag inputs, option cards, addresses to copy, paths with previews) sit below it. Forms › Saving covers the save bar.
- The parent stays compact (Supabase): the page header says "Settings" in one line; each category carries its own descriptive header.

### Where actions go

(Supabase: put actions where the user is already looking)

| Situation | Place |
|---|---|
| Page-level actions (Add NZBs, Pause queue) | `PageHeader`, right side |
| A table or list with a toolbar (search, filters) | Right end of the toolbar, not the header |
| Section-level actions (Add provider) | Section header, right side |
| Row actions | Last table column, right-aligned |
| Form submit | Dialog footer or the settings save bar, right-aligned, primary last |
| Callout actions | Inside the `Alert`, below its description |

### Spacing

A 4px grid on the Tailwind scale; no arbitrary values such as `p-[13px]`.

| Step | px | Typical use |
|---|---|---|
| `1`, `1.5` | 4, 6 | Icon to text in chips; label to control (`space-y-1.5`) |
| `2` | 8 | Button groups, toolbars, row actions; table cell padding; sidebar padding |
| `3` | 12 | Header title to actions; metric tiles; filter panels |
| `4` | 16 | Between fields (`space-y-4`); dialog padding; mobile page gutter |
| `5` | 20 | Panels with a header; settings section header; between nav groups |
| `6` | 24 | Between page blocks (`space-y-6`, `mb-6`); mobile page top |
| `8` | 32 | Desktop page gutter and top |
| `10` | 40 | Settings nav to content |

## Elevation & Depth

Flat, like Studio: hierarchy comes from tonal steps and 1px lines, not shadows.

| Level | Treatment | Used for |
|---|---|---|
| Shell | `sidebar`: navy in light, a step darker than the page in dark | Sidebar, mobile top bar |
| Page | `background` | Page |
| Raised | `card` with a 1px `border` (or the primitives' `ring-1 ring-foreground/10`) | Panels, cards, tiles, alerts |
| Floating | `popover` with the ring; menus and select lists add `shadow-md` | Menus, selects, dialogs, toasts |
| Inset | `muted`, `muted/50` | Footers, code blocks, hover rows, tracks |

- No shadows on in-page surfaces.
- Dialog overlay: `bg-black/10` with `backdrop-blur-xs`. Sticky save bar: `bg-background/90 backdrop-blur` with `border-t`.
- One raised level inside a page: a panel may contain dividers, a meta-label heading or a `bg-muted/50` area, never another bordered panel. An `Alert` inside a panel or dialog may drop its border to sit flush (Supabase "sandwiched" admonition).
- Layers: shell `z-30`; dialogs, menus, tooltips and toasts `z-50`.

## Shapes

`--radius` is 6px; the scale derives from it in `index.css`.

| Token | Value | Class | Used for |
|---|---|---|---|
| `sm` | 3.6px | `rounded-sm` | Small inline targets (the `InfoTip` trigger) |
| `md` | 4.8px | `rounded-md` | Nav and menu items, tooltips, skeleton bars, code blocks, inner list boxes |
| `lg` | 6px | `rounded-lg` | Buttons, inputs, selects, toggles, panels, alerts, empty states, option cards |
| `xl` | 8.4px | `rounded-xl` | Cards, dialogs, alert dialogs |
| `full` | 9999px | `rounded-full` | Badges, counters, chips, status dots, switches, avatars, progress bars |

- Inner radius never exceeds outer radius; children touching a panel's edge rely on its `overflow-hidden`.
- Compact control sizes cap their radius inside the primitives; don't override it.
- No arbitrary radii outside `components/ui/`.

## Components

### Building blocks

Reuse these before writing new markup; a second hand-rolled copy of an existing block is an audit finding.

| Need | Supabase | This repo |
|---|---|---|
| Page title block | `PageHeader` | `PageHeader` (`ui/src/ui.tsx`) |
| Section with title and actions | `PageSection` | `SettingsSection` (`ui/src/ui.tsx`); the panel header below |
| Container for a table or list | `Card` + `Table` | `Panel` + `Table` |
| Grouped content | `Card` | `Card` (`components/ui/card.tsx`) |
| Metric | `MetricCard`, `ChartMetric` | Metric tiles (`Tiles` in `pages/overview.tsx`) |
| Form field | `FormItemLayout` | `Field` (stacked, `layout="row"` in settings panels, or `layout="horizontal"` in sheets), `Toggle` (switch row) |
| Callout | `Admonition` | `Alert` |
| Error block | `ErrorDisplay` | For a read, `ReadFailure`: `Failure` in place of data that never loaded, `NotRefreshed` above data that a refresh could not renew (Live data) |
| Whole server away | `Banner` | `ConnectionNotice`, `Unreachable` (`ui/src/connection-notice.tsx`) |
| Loading | `ShimmeringLoader`, `Skeleton` | `Loading`, `Skeleton` |
| Progress of a running job | — | `JobProgress`, or `ProgressBar` where a page has its own headline (`ui/src/progress.tsx`); Long-running jobs |
| How much of something is used, or a share | — | `Meter` (`ui/src/progress.tsx`), with `parts` for a stacked one |
| Color of a series in a legend | — | `Swatch` (`ui/src/ui.tsx`) |
| Empty state | `EmptyStatePresentational` | `Empty` |
| First steps of a new install | — | `GetStarted` (`ui/src/get-started.tsx`); First run |
| State label | Badge states, `StatusCode` | `Status`, `CheckStatus` |
| Metadata tag | `Badge` | `Badge` |
| Help icon | `InfoTooltip` | `InfoTip` |
| Confirmation | `AlertDialog`, `ConfirmationModal` | `ConfirmButton`, `ConfirmDialog` (controlled; `variant="default"` for a confirmation that deletes nothing); `Dialog` for richer confirmations |
| Typed confirmation | `TextConfirmDialog` | `TextConfirmDialog` (`ui/src/ui.tsx`) |
| Table row actions | Row action buttons + overflow menu | `RowActions` (`ui/src/ui.tsx`): up to two inline icon buttons, the rest in a "More actions" menu with destructive items last; `confirm` asks with a `ConfirmDialog`, `destructive` marks an action that opens its own confirmation dialog |
| Side panel | `Sheet` | `EditorSheet` (`ui/src/ui.tsx`): the provider, Arr and notification destination editors; a plain `Sheet` for read-only detail views (Explorer file details). An action that opens its own dialog (Play) closes the sheet first |
| Toast | Sonner | `toast` from `sonner`; `<Toaster position="bottom-right">` |
| Pagination | `Pagination` | `Pager` (`PAGE` = 50 rows); `pageWithin` moves to the last page when the current one empties |
| Row selection | Data table row selection | `SelectionBar`, `PageCheckbox` (`ui/src/ui.tsx`), `Checkbox` per row; the page keeps the selected ids in a `Set` (Health › Needs action) |
| Segmented control | `ToggleGroup` (segmented) | `ToggleGroup type="single"` |
| Search that jumps to a place | `CommandMenu` | `Command` (`components/ui/command.tsx`, on `cmdk`) in a `Dialog`; `SettingsSearch` (`ui/src/settings-search.tsx`) is the one use |
| Several controls as one place for a link | — | `SettingGroup`, or `Field group` (`ui/src/ui.tsx`) |
| Copy and reveal a value | Data Input | `SecretField` (`pages/settings.tsx`) |
| How long something is kept | — | `DurationSelect` (`ui/src/duration-select.tsx`); Choice controls |
| Repeated values | `SingleValueFieldArray`, `MultiSelect` | `TextList` (`ui.tsx`), `TagInput` (`components/ui/tag-input.tsx`) |
| Navigation | `Sidebar`, `InnerSideMenu` | `Nav` (`layout.tsx`), `CategoryNav` (`pages/settings.tsx`) |
| Skip link | `SkipToContent` | The first child of the shell (`layout.tsx`) |
| Browser title | Page titles | `useTitle`; `PageHeader` sets it from `title` or `tab` (`ui/src/ui.tsx`) |
| Formatting | — | `bytes`, `ago`, `stamp`, `day`, `duration` (`ui/src/format.ts`) |
| Translated text | — | `useTranslation` and `Trans` (react-i18next); `MessageKey` for IDs in tables (`ui/src/i18n.ts`); see Copywriting › Translations |

### Buttons

(Supabase: [Button](https://supabase.com/design-system/docs/components/button))

| Variant | Supabase | Use |
|---|---|---|
| `default` (filled blue) | `primary` | The main positive action in view: Save changes, Add provider, Sign in. At most one visible at a time |
| `outline` | `default` | The workhorse: other page actions, toolbar buttons, Cancel, Discard |
| `ghost` | `text` | Row and panel icon actions, tertiary actions, menu triggers |
| `secondary` | — | A toolbar toggle that is on (Filters open) |
| `destructive` | `danger` | The confirm button of a destructive dialog uses `text-foreground`, a `destructive` border and a 10% destructive fill (20% on hover). Triggers stay `ghost` or `outline` |
| `link` | `link` | Inline actions in running text |

| Size | Height | Use |
|---|---|---|
| `default` | 32px | Form submits, dialog footers, empty-state actions, sign-in |
| `sm` | 28px | Page and section actions, toolbars, alert actions, pager |
| `xs` | 24px | Dense inline actions inside rows and tiles |
| `icon-sm` | 28px | Row and panel icon actions |
| `icon` | 32px | Icon buttons beside 32px inputs (sort order, refresh) |
| `icon-xs` | 24px | Icon actions inside dense rows |

- One filled primary per view (Supabase). An empty state or alert that repeats a page action uses `outline`.
- Labels are verb + object in sentence case (Copywriting); the icon goes first and matches the action (Icons).
- Secondary before primary; footers and toolbars right-aligned.
- Icon-only buttons need an `aria-label` (or `sr-only` text) and a tooltip with the same words.
- Pending: disabled, with `Loader2` spinning in place of the icon; when it takes more than a moment the label changes to the -ing form ("Importing…"). Keep the width steady.
- Unavailable for a reason the user can't see: Accessibility › Unavailable actions.
- Alternative ways to run the same action: a split button (the default choice on the button, alternatives in a chevron dropdown). Distinct actions: an overflow menu.
- A navigation link styled as a button: `Button asChild` around the router `Link`.

### Text inputs and selects

- `Input`: 32px, `rounded-lg`, `border-muted-foreground/80`, transparent in light and `bg-input/30` in dark; 16px text below `md` so iOS doesn't zoom, 14px above. Focus `border-ring ring-3 ring-ring/50`; `aria-invalid` turns border and ring destructive.
- `Select`: same height and outline; the list is a `popover`; long lists group with `SelectGroup` and `SelectLabel`; filter selects start with an "Any …" option.
- Search: `Search` icon inside on the left (`absolute left-2.5 size-4 text-muted-foreground`), input `pl-8`, a short placeholder naming the target ("Search file names", "Filter"), and an `aria-label` when there is no visible label.
- Placeholders show an example value (`news.example.com`, `/media/tv`, `172.18.0.0/16`), never the label or an instruction.
- Units sit next to the value (`63 MB/s` in the label row) or in the hint; Supabase uses an input addon (`ms`, `seconds`).

### Choice controls

| Choice | Control |
|---|---|
| On or off, saved with the form | `Switch` in a `Toggle` row |
| One of 2–4 options that applies at once and is not saved (time window, tree or list, log level) | Segmented control: `ToggleGroup type="single"` |
| One of 2–3 options that need a sentence each | `OptionCards` (Radix `RadioGroup`) |
| A choice that runs a preview or conversion | Action cards, not a radio: the current option is a static card marked `Current`, each other is a button card ("Switch to …") |
| One of many, or long labels | `Select` |
| A value on a stepped scale | `Slider` with the value at the end of the label row (`Field value`), so the values of all rows line up. For units or nonlinear steps, give the thumb the same formatted `aria-valuetext`. Pass uneven steps as `stops`; never keep a place in that list, because the list can change during a drag |
| A number of days | `DurationSelect` |
| A few free-form tokens | `TagInput` chips |

- Durations: the list holds the usual answers, the ones with a name of their own ("Never expire", "Delete at once") and "Custom…", and marks what a new install uses with "default". "Custom…" opens a number beside the list and puts the focus in it, and a value that is not listed comes back that way. A special value is always a named choice, also when it is typed in as a number: never a checkbox beside a number, and never a hint that says 0 or an empty field means something.
- Segmented control (Supabase Toggle Group › Segmented): never empty (ignore deselection), filters get an explicit "All", `aria-label` names the axis. One look app-wide: `variant="outline"`, selected item `bg-primary/15 text-primary`. Swapping whole panels is navigation or tabs; persisted settings use a switch or option cards.
- Option cards: `bg-card rounded-lg border p-3 text-left`, title `font-medium`, blurb `text-xs text-muted-foreground`, selected `border-primary ring-1 ring-primary`, hover `bg-accent/60`. Use three columns when the group has at least 36rem available. Otherwise stack the cards. Wrap a badge below the title when space is tight. One Tab stop with arrow keys between options (Accessibility).
- `Switch`: the off track (`input`) is 1.4:1 on a light card, so the off thumb carries the 3:1: `muted-foreground` in light, `foreground` in dark. `Slider`: a `muted` track with an inset `ring-muted-foreground/80` (3:1 on cards in both themes) that the `primary` range covers.

### Panels and cards

- `Panel` (`bg-card rounded-lg border overflow-hidden`) holds tables, lists and logs edge to edge.
- A panel holding content gets `p-4`; one with a header gets `p-5` and a header row (`mb-4 flex flex-wrap items-start gap-x-6 gap-y-3`): title (`h2` or `h3`, `font-medium`) and caption description (`mt-0.5 text-xs text-muted-foreground`) on the left, controls on the right.
- Lists inside panels and dialogs: `divide-y rounded-md border`, rows `px-3 py-2`.
- `Card` (`rounded-xl ring-1 ring-foreground/10`, 16px spacing, `size="sm"` 12px) for grouped content outside tables; actions go in `CardFooter` (`border-t bg-muted/50`).

### Tables

(Supabase: [Table](https://supabase.com/design-system/docs/components/table); pattern rules under UI Patterns › Tables)

- `Table` inside a `Panel`. Head row 40px; head cells in the meta-label style (uppercase 12px `text-muted-foreground`), as Supabase sets `TableHead` in `heading-meta`. Body cells `p-2` and `whitespace-nowrap` by default; rows `border-b` with `hover:bg-muted/50`; no border after the last row.

### Status and badges

(Supabase: [Badge](https://supabase.com/design-system/docs/components/badge), Status Codes)

- `Status`: an 8px dot and a label (`gap-2`, no wrap), toned per Colors › Status. Extra detail follows a middle dot in muted text ("Failed · Replacement requested", `CheckStatus`). `CheckStatus` passes `wrap`, so the detail wraps under the label in narrow columns instead of widening them; its tables are `table-fixed`. In table state columns pass `compact`: below `sm` the label drops to `text-xs` with a tighter gap but always shows, and the column head goes `sr-only`. The one exception is a column that is a dot wide on phones next to row buttons (Explorer's Health): it also passes `dot`, so below `sm` only the dot shows and the label stays `sr-only`; the row's details show the state in words.
- `Badge` (`h-5 rounded-full text-xs font-medium`): static qualifiers of one or two words (Set by environment, Dry run, Backup, Custom, Removed). `outline` for neutral qualifiers, `secondary` for quiet categories, `destructive` for blocking problems (Quota used up). Badges stand out by design, so use them sparingly; never restyle them at the call site (case, radius, size) and never use them for live state (that is `Status`).
- Nav counters: `min-w-5 rounded-full px-1.5 text-xs leading-5 tabular-nums`; neutral `bg-foreground/10 text-muted-foreground`, needs action `bg-warning/10 text-warning-text` (`/15` drops below 4.5:1 on the active nav row). The pill is `aria-hidden` and `sr-only` text inside the link states the meaning ("Health, 3 need action"); an `aria-label` on a plain `span` is not announced.

### Alerts

(Supabase: [Admonition](https://supabase.com/design-system/docs/fragments/admonition))

- `Alert` for page and section callouts: icon, optional `AlertTitle`, required `AlertDescription` (a title alone reads like an incomplete heading). Icons: `Info` notice, `TriangleAlert` warning, `CircleAlert` error, `CircleArrowUp` update.
- Variants: default for notices, `destructive` for errors (`Failure`). Warnings color the icon only (`TriangleAlert className="text-warning-text"`) and keep title and description in the default colors.
- Only `destructive` alerts carry `role="alert"`, so errors are announced and static notices do not interrupt a screen reader on page load.
- Actions are `size="sm"` buttons below the description. Their variant follows the action, not the alert: an encouraged action is `outline`, a destructive one `destructive`; a filled primary only inside a neutral alert, and rarely.

### Tooltips

- Tooltip: inverted (`bg-foreground text-background`), `text-xs`, `rounded-md px-3 py-1.5 max-w-xs`, no delay.
- `InfoTip`: an `Info` icon (`size-3.5 text-muted-foreground`) with an enlarged hit area that opens on hover, focus and tap. Content: one sentence that explains why (Copywriting). Beside a field label it goes in the `aside` of `Field` or `Toggle`, never inside the `<Label>`, so its name does not join the control's name.
- Icon-only buttons carry a tooltip with the same text as their `aria-label`.
- `title` attributes only repeat what is visible (a full timestamp, the full value of a truncated name). Anything users need must be reachable by keyboard and touch.
- Rules that take more than one sentence (limits, waits, when a job stops) go in a collapsed "How it works" disclosure under the item's description, one rule per list item, never in the `InfoTip` (Settings › Maintenance job cards).

### Menus

- Dropdown and select content: `bg-popover rounded-lg ring-1 ring-foreground/10 shadow-md p-1`; items `rounded-md px-1.5 py-1 text-sm` with `bg-accent` on focus; destructive items `variant="destructive"`; labels and separators to group.
- Overflow menus for extra row or panel actions: a ghost `icon-sm` trigger with `Ellipsis` and an `aria-label` (Supabase Table › Multiple actions).
- The account menu holds the theme choice (System, Light, Dark), the language choice (Same as the browser, then each language the UI ships) and Sign out. Its trigger shows the user name, or without one why no sign-in is needed: "Authentication off" when `auth.mode` is `disabled`, "No sign-in on LAN" when it is `local` (Settings › Access: except on the local network) (read from the settings, since the auth status does not say which), with a muted `ChevronsUpDown` at the end, and its accessible name adds "theme and language", because the visible name alone does not say what the menu holds. The menu is not modal (`modal={false}`): the page behind it stays in the accessibility tree, and a click outside closes the menu and reaches what it hit.

### Dialogs

- `Dialog`: `bg-popover rounded-xl ring-1 ring-foreground/10 p-4`, close button top right. Header: title and description. Footer: `border-t bg-muted/50`, buttons right-aligned with the primary last; stacked below `sm` with the primary on top.
- Dialogs, alert dialogs and sheets return focus on close to the element that had it when they opened, or to the menu trigger when that element was a menu item (`useReturnFocus` in the primitives). An action that removes its own trigger moves focus to a stable element instead: the save bar's Discard and Save focus the category heading, and a "Clear saved …" button focuses its input. The save bar's Save uses `aria-disabled`, so a failed save leaves focus on it.
- Dialog content is one `minmax(0,1fr)` grid column, so long unbroken text wraps instead of widening the dialog.
- A search dialog sits near the top (`1rem`; `12dvh` from `sm` in a window at least 40rem high) and ends 1rem above the bottom of the visual viewport, so the keyboard of a phone or tablet does not cover its list. It holds a search field, the results and a status line with their number.
- Widths: `sm:max-w-sm` (default, confirmations); `sm:max-w-md` or `sm:max-w-lg` (short forms); `sm:max-w-2xl` or `sm:max-w-3xl` (previews, reports, lists); `sm:max-w-5xl` (player). The body scrolls within `100dvh - 2rem`.
- Which dialog to use: UI Patterns › Modality.

### Toasts

- sonner, bottom right, `popover` surface, an icon per type: `toast.success("Settings saved")`, `toast.error(error.message)`. When to use one: UI Patterns › Feedback and errors.

### Loading and progress

- `Loading` (three `h-9` skeleton bars, `aria-busy`) for a first load. Shape skeletons like what they replace (rows, tiles, chart height) so nothing jumps when data lands (Supabase Empty States: mind layout shift): Overview renders its cards with titles, tile-grid skeletons and a plot-height skeleton.
- No skeleton matches a list of any length. On a page that stacks several (Health), what follows a list stays hidden until that list has its first answer (`[&>[aria-busy]~*]:hidden` on the page), so the page fills from the top and nothing moves. All of them still load at the same time. A header action and a sidebar block keep their place while they load: disabled, or an empty box of their height.
- Refetches keep the previous data on screen (`placeholderData: keepPreviousData`), also when they fail (Live data), and may dim it (`opacity-80`); never swap back to a skeleton.
- Spinners (`Loader2 animate-spin`) only in buttons and inline status, never full page.
- Progress bars come from `ProgressBar`: an `h-1.5 rounded-full bg-muted` track with a `bg-primary` fill and `role="progressbar"`. Never draw one by hand. How a job shows its progress: UI Patterns › Long-running jobs.
- `Meter` is the same bar for an amount that can also fall: memory, disk, a quota, a share in a table. It takes a `label` and is a `role="meter"`, unless the same numbers stand beside it as text; then it has none and is `aria-hidden`.
- An unknown amount tints the whole track (`bg-primary/30`) and omits `aria-valuenow`. A quarter of the track travels along it, and hides with reduced motion. A partly filled bar always means an amount: never use one to show mere activity.

### Icons

(Supabase: [Icons](https://supabase.com/design-system/docs/icons): paired, clear, consistent)

- lucide-react only. Primitives size them: `size-4` in buttons, menus and nav; `size-3.5` beside captions and in `sm` controls; `size-3` in `xs`.
- Icons accompany text; alone only in icon buttons with a label and tooltip.
- Tint like text: `text-muted-foreground` by default; status colors only for status.
- Decorative icons get `aria-hidden`; a standalone meaningful icon gets an `aria-label`.
- One icon per action everywhere:

| Action | Icon | Action | Icon |
|---|---|---|---|
| Add | `Plus` | Pause, resume | `Pause`, `Play` |
| Edit | `Pencil` | Back | `ArrowLeft` |
| Remove, delete | `Trash2` | Close, remove chip | `X` |
| Retry, reset | `RotateCcw` | More actions | `Ellipsis` |
| Refresh | `RefreshCw` | Filters | `SlidersHorizontal` |
| Download, upload | `Download`, `Upload` | Search | `Search` |
| Copy | `Copy` | Info | `Info` |
| Reveal, hide | `Eye`, `EyeOff` | Warning | `TriangleAlert` |
| Generate key | `KeyRound` | Error | `CircleAlert` |
| Test connection | `PlugZap` | Pending | `Loader2` (spinning) |
| Speed test | `Gauge` | Drag handle | `GripVertical` |
| Mark all as seen | `CheckCheck` | | |

### Provider priority editor

The signature control of the Usenet settings (`AGENTS.md`: cascade routing is always on; priority levels are pools).

- Levels stack top to bottom ("Primary", "Fallback 1", …) with an "Articles still missing" arrow between them; providers in one level form a pool.
- Rows move between levels by drag and drop (`GripVertical` handle, whose tooltip carries the drag hint) and by keyboard; a new level can be added at the end. Screen readers hear translated announcements that name the provider and the level ("Picked up … from Primary", "Moved … to Fallback 1"); a cancel says the provider stays where it was, never that it was dropped.
- Row actions are Speed test and Edit plus an overflow menu (Move to level above, Move to level below and Move to a new level, the same moves as a drag; then Reset usage when the provider has a quota, then Remove with confirmation); backbone lanes on the right show providers that share a backbone. A disabled provider shows an outline `Disabled` badge on a muted row.
- Each enabled row shows its connection `Status` after the name (Connected, Not connected yet, Paused, Can't connect, Login rejected), with the time to the next try after a middle dot and an `InfoTip` that explains the state (it opens on tap; the status itself is not a Tab stop), and the reason in `text-destructive text-xs` under the address when it can't connect or the login was rejected. Under the reason, an outline `xs` "Retry login" button tries a login now; it changes no settings. The backbone badge marks its lane color with a short vertical bar, never a dot, so it does not read as status.
- The provider sheet has Test connection under the password. Adding a provider or changing its login checks the login first; a failure stays in the sheet with "Add anyway" / "Save anyway".
- Speed test opens a dialog that explains what runs and the quota it uses before anything starts; enabled and disabled providers both test. It records a speed and changes no settings; the user sets pipeline depth (1–16) in the provider sheet. Nothing starts until Start.
  - Before Start, refresh the preview. Show the route, download limit, tightest remaining quota, upper-bound in-flight reserve for the saved connections and depth (one full pipeline, one more article per connection and closing them, shown as “Up to”), and estimated download. Leave the estimate unknown without a comparable recent speed on this route, after raising or removing a previous limit, or when the user ignores the limit. Require a budget in decimal MB with a placeholder sized above the in-flight reserve and any known estimate or limit, and no larger than the remaining quota. Show the exact byte count, explain why the test can stop below the budget, and warn inline when the remaining quota or entered budget leaves no room above the in-flight reserve. Offer “Ignore the download limit for this test” when a limit is set and “Spend block quota” when the provider or a likely sibling has a block quota. Both start unchecked. Clear them on a new preview revision or provider change. Send the preview revision on Start.
  - Follow only the job ID returned by Start. Show its phase and progress through warm-up and measurement. Show a live rate during measurement and a verified rate when done. Show “–” during warm-up, cleanup and stopping, and for cancelled or failed jobs. Closing stops that job even if Start has yet to return. Stop keeps the dialog open.
  - Show downloaded bytes against the budget, depth, route, limit and connection counts (Configured, Open at peak, Kept for playback, Tested, Delivered data). Show “–” until each count is known. Report a limit refusal without inferring the account ceiling. Show stalls, repeats, longest silence, timing percentiles, warnings, the reason and whether the speed was stored. Mark server reasons and details with `lang="en"`.
  - Use an `InfoTip` to explain each figure. Speed covers the measured window. Downloaded bytes include setup and cleanup. A connection stalls after a second without data while requests wait. Status wait starts at the head of the queue and can be zero for a buffered reply. Body wait excludes limiter pauses and decoding.
  - The section header shows “Test running” during a job and “Last speed test” afterward. Both reopen that job. A stored speed gets a muted line under connections and depth. When fewer connections delivered data or the limit changed, show “8 productive · 2 reserved for playback · 10 configured”. Omit unknown counts on older records. Include a different depth, an active or ignored download limit and repeated articles when applicable.

## UI Patterns

### Forms

(Supabase: [Forms](https://supabase.com/design-system/docs/ui-patterns/forms), [Form Item Layout](https://supabase.com/design-system/docs/fragments/form-item-layout), [Field](https://supabase.com/design-system/docs/components/field), [Data Input](https://supabase.com/design-system/docs/fragments/data-input))

**Field anatomy** (Supabase `FormItemLayout`: label, description, control, message)

- **Label**: `Label htmlFor` the control's `id`; a noun phrase naming the field ("Default category"), not an instruction.
- **Description**: `text-xs text-muted-foreground`; constraints or effects in the present tense ("Created if missing."); one or two short sentences, longer explanations in an `InfoTip`.
- **Error**: under the control in `text-xs text-destructive`, linked with `aria-describedby`; the control gets `aria-invalid`. Native constraints (`required`, `pattern`, `min`, `type`) catch the basics; server errors about a field go to that field.
- **Number**: a cleared field stays empty and counts as unsaved; it is never read as 0 (`NumberInput`). A button that sends the draft without submitting the form checks `hasInvalidNumber` first.
- **Locked**: a value set by an environment variable renders disabled with a `Set by environment` outline badge after the label, or below it where the row is narrow, the visible reason for the disabled control. It is the one badge whose text wraps, since a translation can be wider than the label column of a phone.

**Layout** (Supabase picks the layout by available width)

| Where | Layout | Shape |
|---|---|---|
| Page forms (settings) | `row` | Label and description left, control right in a 40% column from `md` up; label above control below `md` (`Field layout="row"`). `Toggle` rows already work this way |
| Wide dialogs and sheets | `horizontal` | Label and description in a third, control and error in two thirds from `sm` (`Field layout="horizontal"`) |
| Narrow dialogs, focused screens, columns under ~450px | `vertical` | Label above control, description below (`Field`) |

**Grouping**

- Related fields form a group: a bordered panel whose fields are rows split by 1px dividers (`SettingsPanel`; Supabase: one `CardContent` per field in a `Card`), or a meta-label heading followed by its fields. Download client shows the connection details every client shares in one panel, then each credential in its own visible panel, so people can compare their permissions before copying a key.
- In sheets, `FieldGroup` gives each group a meta-label heading.

**Advanced settings**

- Keep specialist controls in their own category or sheet. Use the shared `AdvancedSettings` disclosure for costly checks, low-level tuning and compatibility options. Keep everyday choices, credentials and jobs that delete downloads visible. Completed history and unused NZB retention belong together under Imports → Advanced settings. Expiring history leaves the downloads in place. Opening a group changes only what is visible. It never changes a value, limit or permission.
- Use the meta-label trigger with a rotating chevron and a blue `Glasses` icon (`text-primary`), inside an `h3` like the title of any other group. While the group is closed, a muted line below the trigger names what it holds (`summary`). Keep normal field styling. A neutral count badge ("2 customized") shows how many values differ from their defaults even after the user collapses the group; "changed" is for unsaved edits. Reserve warning colors for actual consequences.
- Start collapsed at defaults. Reveal overrides on load or refresh, including values set by the environment. A group the user closed opens again only for a new one. Open for a field error or a link to a control ID (Navigation) and bring the control into view. A collapsed group must never bypass form validation or leave an invalid field out of reach.
- Provide a `RotateCcw` reset beside each editable override. It follows the label, and the row keeps its height when it appears. Its name says what it goes back to ("Reset to default", "Reset to Balanced") and includes the field label. Reset edits the draft, so Save and Discard still apply. Use the server default or the current preset. Locked fields keep their environment badge and have no reset.
- State the cost or compatibility effect in the hint. For a tuning value, say what raising and lowering it does. Put detailed rules under "How it works". Confirm when saving a shorter completed download history period, including a reset from "Never expire". Explain when entries go and when unlinked files could be removed.
- Keep **Allow deletions** under **WebDAV → Advanced settings**. One switch covers both WebDAV and the FUSE mount. Its hint names who can permanently delete downloads without confirmation, which categories qualify and when a restart is needed. Explain protected files and the history effect under **How it works**. **Mount → Built-in FUSE mount** links to it.
- A performance preset sets read-ahead, the memory cache and FUSE tuning. It never changes the disk cache, and it skips values set by the environment.

**Settings search**

- A new setting gets a row in `ui/src/settings-index.ts`, in the order of the page; the type check fails without one. The row points at the messages the page shows, so the search follows a wording fix. A field in a sheet has no row: add its label to `sheetMatches`. A button or an address that is only copied goes into `pageMatches`. No check covers those.
- Add search words (`settings.search.words`) only for what people type and the other text lacks, such as "retention" or "1.x".
- Whole words come before a match inside a word, but a match inside a name still comes before a hint: that is how “Speicher” finds “Arbeitsspeicher-Cache”. A category comes before the settings that match as well. While nothing is typed, the list holds everything, one block for each category.
- A result shows the label and, below it, the category and the panel. A category is `font-medium`. When those lack a typed word, a third line shows the sentence that has it, and for a field in a sheet where that is ("In each provider · Port"). Search words are never shown. When nothing matches, the dialog says where theme, language and logs are. Choosing a result moves to the control. It never changes a value or starts a job.

**Saving**

- Save stays disabled until something changed; Discard appears only when there is something to discard.
- A settings category is one `<form id="settings">`. Its actions live in a sticky save bar at the bottom of the page that submits through `form="settings"` (Supabase: use a form ID when the submit button is outside the form). This replaces Supabase's per-card footer because a category saves as a whole. While it shows, the page reserves its height as `scroll-padding-bottom`, so it never covers the focused control. The bar shows while the form is dirty or the last save failed: the state on the left ("You have unsaved changes." or the save error, which also shows under the field it names through the error's `path`), then `Discard` (outline) and `Save changes` (primary).
- Pending: the submit button disables and shows a spinner; slow saves read "Saving changes…". A control that puts saved values back into the form, such as turning the disk cache off, waits until the page knows how the save ended (`Toggle` `waits`). It keeps focus, and after a save with an unknown end its hint says why it waits.
- Success: a short toast ("Settings saved"); the bar goes away, unless the user edited the form while the save ran. Those edits stay unsaved, and the toast shows at the top right so it does not cover the bar.
- Failure: shown beside the actions with `role="alert"`, edits kept; never only a toast. Field errors stay on their fields. The server may have stored the change before it failed, so the page reads the settings again and compares the edits with those. While it cannot tell, Save and Discard stay enabled. When nothing is left to save, Discard still dismisses the error. Maintenance jobs that use the settings wait until a read succeeds, also after Discard or after leaving the page and coming back.
- Leaving a dirty form asks first: in-app navigation through a blocker dialog, closing the tab through `beforeunload`. Use the discard copy below.
- Changes with side effects (converting library files, restarting) are not part of the draft. They run through their own preview or confirmation and wait until other unsaved changes are saved or discarded ("Save or discard your other changes first").
- Settings that need a restart say so in their hint, and a page banner offers the restart once saved.

**Forms in dialogs**

- Up to about five fields fit a `Dialog`. Longer forms, multi-section editors and detail views belong in a sheet from the right (`EditorSheet`, full width on phones; Supabase Modality). Its body scrolls between a fixed header and a footer with Cancel and the submit button; a save error sits just above the footer, so it stays in view.
- Enter submits; the primary button is last in the footer; a submission error renders inside the dialog above the footer.
- Dirty dismissal (Supabase): Escape, overlay click, the close button and Cancel all pass one guard. A clean form closes; a dirty one asks "Discard changes?" with "Keep editing" and "Discard changes". Cancel never discards silently.
- While a save runs, its fields are disabled, because the sheet closes when it succeeds. A rejected save keeps the draft and gives focus back to the control that had it. A failed refresh keeps the draft too, and its error shows in the sheet, which covers the page.
- The provider and Arr editors remember the entry they opened on. If that entry changes or goes away meanwhile, its fields are disabled, a `role="alert"` line above the footer says so, and only Close is left (`EditorSheet stale`): a draft never overwrites another change. Focus moves to Close when it was in a field. A change to other settings keeps the draft editable. The notification editor locks on any settings change.

**Repeated values** (Supabase field arrays)

- One value per row (`TextList`): an input per row with a ghost `Trash2` button (`aria-label="Remove path 2"`), an outline "Add …" button with `Plus` below, and a muted line when the list is empty.
- Short tokens such as categories: chips (`TagInput`). Enter, comma or space adds; Backspace on an empty input removes the last chip; each chip has a labelled remove button. Text with characters that are not allowed stays in the input with an error; never drop them silently. Leaving the page with text that is not a chip yet asks first, as for a dirty form.
- Rows that mix controls (an input and a select) get a custom row with the same add and remove affordances. Validate rows in the form logic, not in the row; fully empty rows are drafts and are dropped on save.

**Secrets and copyable values** (Supabase Data Input)

- Stored secrets show masked and typing replaces them; emptying the field again keeps the stored one, and only a "Clear saved …" button removes it. The SSO client secret is the exception: it stays empty, and the server refuses to save that, so the old secret cannot reach a new issuer. While a save runs, a secret field is read-only and keeps the focus. Emptying an optional notification secret removes it, and the hint says so. One icon button reveals and hides (`Eye`, `EyeOff`); Copy (`Copy`) is separate.
- A new key in place of a stored one says that the old key stops working once saved.
- The hint of a key says what the key can do and who uses it.
- Copying confirms with "Copied". Values users copy (keys, URLs) sit in a read-only input, not plain text. A value shown for reference that nobody copies (Use SSL, an empty URL base) is plain text beside its label, so it does not look editable.
- Secret fields that aren't the user's own credentials opt out of password managers (`data-1p-ignore`, `data-lpignore="true"`, `data-form-type="other"`, `data-bwignore`); credential fields set `autoComplete`.

**Catalog choices**: a provider starts from a profile in the managed catalog, which fills host, port and backbone; a custom host is the escape hatch and may only pick an existing backbone (`AGENTS.md`).

### Tables

(Supabase: [Tables](https://supabase.com/design-system/docs/ui-patterns/tables), [Table](https://supabase.com/design-system/docs/components/table))

- A plain `Table` for short fixed lists. Lists with search, filters, sorting, paging or row actions follow the data table pattern: a toolbar, a `Table` in a `Panel`, and a `Pager`, with filtering and paging done by the server.
- **Toolbar** above the panel (`mb-3 flex flex-wrap items-center gap-2`): search first and growing (`relative min-w-56 flex-1`), then fixed-width selects, view toggles, icon buttons (sort order, refresh), and actions at the right end. Extra filters open below in a `bg-card rounded-lg border p-3` panel behind a Filters button (`secondary` while open). Changing a filter returns to page 1.
- **Columns**: identity (name), then state, numbers, time, actions. Heads are short nouns ("Name", "Status", "Size", "Added").
- Numbers right-aligned with `tabular-nums` and decimal units; times relative ("3 minutes ago") with the absolute time on hover; missing values "–".
- Fixed widths (`w-28`, `w-32`) on state, time, number and action columns so loading, empty and full states don't shift and stacked tables align. Names truncate at a max width.
- **Actions** are the last column, right-aligned and `whitespace-nowrap`; its head carries an `sr-only` "Actions" label. Row actions are ghost `icon-sm` buttons at least 8px apart; beyond two, show the most common and put the rest in an overflow menu. Destructive ones confirm (Modality).
- **Cross-links**: link the cell text (a completed import to its folder in Explorer), underlined on hover; don't make a row clickable when it also has actions.
- **Row navigation**: when opening the item is the only action, the whole row is the target: `tabIndex={0}`, Enter and Space open it, Ctrl or Cmd-click opens a new tab, focus shows an inset outline (Accessibility), and a trailing `ChevronRight` hints at it. Any other actions in such a row go into an overflow menu that stops event propagation.
- **Sorting**: sortable heads are buttons with an arrow (`ArrowUp`, `ArrowDown`, `ChevronsUpDown` when unsorted) (Supabase `TableHeadSort`). Lists without heads, such as the tree view, use a Sort select and an order button.
- **Narrow screens**: hide tertiary columns with `hidden sm:table-cell`, `md:table-cell` or `xl:table-cell` on both head and cells; keep name, state and actions. The name cell takes the slack (`w-full max-w-0` with a `truncate` name and the full name in `title`); secondary lines under a name or value may wrap (`whitespace-normal`), and badges beside a name wrap below it (`flex flex-wrap`). Fold a hidden column into a muted line under the name when it matters on phones. Wide tables also hide columns up to `xl` and `2xl` so they fit at 1280px. The panel scrolls sideways as a last resort.
- **Paging**: `Pager` below the panel, right-aligned ("Page N", Previous, Next as `outline sm`), hidden when everything fits; 50 rows per page. When the endpoint returns a total, Next shows while `offset + 50 < total`; otherwise the page fetches one extra row to learn whether there is a next page. A page that fails to load keeps Previous, so the user can go back.
- **Bulk selection**: a checkbox column first (`w-8`); the head checkbox selects or clears the rows on this page and shows a dash when only some are selected. Selected rows set `data-state="selected"`. The selection is a set of ids that survives paging; it is never a filter. The toolbar is a `SelectionBar`: with nothing selected it shows the count ("93 files · showing 1–50"); with a selection, "N selected", a link "Select all N" once the whole page is selected (it reads every id from the server in one answer, never page by page, so a file that leaves the list meanwhile cannot push another out of the selection), and "Clear selection"; the bulk actions sit at the right as `outline sm` buttons with icons, disabled with no selection, and the toolbar wraps on phones. It is not sticky. A bulk action acts on the ids the user confirmed, never on "everything that matches now": the server checks each file in the same write and reports what it skipped. After the action, a result line above the toolbar says what was done and what was skipped and why, and stays until the next action, also when the list is empty; files a failed request left stay selected for a retry (unless the user changed the selection while it ran: their edit wins), and the toolbar stays while anything is selected, also when no rows are left. A request the server rejected (a 4xx answer) did nothing; one without an answer may have done some of its work, and the result line says so. When what an action leads to depends on a setting and the settings have not loaded, its confirmation says what happens either way, and an action that runs without a dialog asks first; it also asks whenever the setting allows a delete. After Previous or Next, the old rows stay on screen until the new page arrives: meanwhile their checkboxes and row actions are disabled and the count reads "loading page N", so nothing acts on rows the pager does not name. A confirmation that may delete files, by the setting or because the setting is unknown, uses the destructive variant.
- **Feeds** on dashboards (Overview › Recent reads) show 10 rows; below the panel, right-aligned, a muted "10 of N", a ghost Show fewer once expanded, and an `outline sm` Show more that adds 10. System › Logs works the same in steps of 50, and shows only the time below `sm` (full timestamp on hover).

### Empty states

(Supabase: [Empty States](https://supabase.com/design-system/docs/ui-patterns/empty-states), [Empty State Presentational](https://supabase.com/design-system/docs/fragments/empty-state-presentational))

| Case | Presentation | Example |
|---|---|---|
| Nothing set up yet, and the user can act | `Empty`: dashed border, title, one-line description, and the action as an `outline` button so the header keeps the only primary | "No providers yet" · "Add a Usenet provider to start importing and streaming." · Add provider |
| Nothing yet, and data arrives on its own (queue, health checks, logs, traces) | The same frame as the full view: table heads at full strength (a dimmed head drops below 4.5:1), one row with a title and when data will appear | "No health checks yet" · "Imported files are checked over time." |
| No results for a search or filter | The table stays; one row: "No results found", what was searched, and how to widen it (Clear filters). No hover on that row (`[&>td]:hover:bg-inherit`) | "No files match “…”" |
| A deep link to something that no longer exists | A centered `Alert` (`max-w-md`): title, description, a button back to the parent | "Unable to find trace" · Back to System |

- Say what is missing, then how to get it, and include the action (Copywriting).
- Empty states replace content in place and keep the page header and its actions, so loading, empty and full views don't shift.

### First run

- Overview shows `GetStarted` above its cards until the first file is imported: what an empty install needs, in the order of the install guide. Each step says why it is needed and links to the page where it is done.
- The server decides what is done, never a click: a provider that is on, an Arr with a download client that is verified to be this installation, an Arr instance that is on, a working mount. Where it cannot tell yet, the step says when it will, or names the Arr in which it cannot confirm it. A step done elsewhere is ticked here too, without a reload, and what shows it (the names, the path) takes the place of the reason. The block waits until every check has answered: a check that failed is a row under needs attention, never a step that is left to do.
- A debrid account that is on counts as a provider, and a torrent client that signed in as a download client. Where every file comes from such an account, the texts speak of torrents and the last step leads to `/queue/torrents`. The first step always has the link to Debrid.
- Only the next step has the filled button. The others are `outline`, so there is one main action, and any order works.
- A step that does not apply is left out (no mount step when the built-in mount is off). It never nags: the close button hides the block for this browser, and it is gone for good after the first import.

### Modality

(Supabase: [Modality](https://supabase.com/design-system/docs/ui-patterns/modality), [Alert Dialog](https://supabase.com/design-system/docs/components/alert-dialog), [Text Confirm Dialog](https://supabase.com/design-system/docs/fragments/text-confirm-dialog), [Confirmation Modal](https://supabase.com/design-system/docs/fragments/confirmation-modal))

Modals interrupt, so use them sparingly: to confirm, to collect input an action needs, or to slow a destructive action down.

| Need | Use |
|---|---|
| Confirm a critical or destructive action that fits one short paragraph | `AlertDialog` (`ConfirmButton`) |
| Irreversible and broad: deleting library files, bulk deletes | Typed confirmation: an `AlertDialog` whose confirm button stays disabled until the exact name or count is typed (Supabase `TextConfirmDialog`) |
| A confirmation that needs context: affected items, a dry-run result, a callout | `Dialog` with a body and footer (Supabase `ConfirmationModal`) |
| A short form, picker or report | `Dialog` |
| A long form, editor or detail view | A sheet from the right |
| Information that needs no decision | Inline `Alert` or a toast, not a modal |

- Repeat the verb: the title and confirm button echo the button that opened the dialog (Remove → "Remove this provider?" → Remove).
- Keep it simple: no subtitles or extra callouts unless needed.
- `AlertDialog`: clicking outside does nothing; Escape and Cancel back out; the description is one paragraph without lists or inputs (otherwise use `Dialog`). Destructive confirms use `variant="destructive"`; a confirmation that deletes nothing (back up, compact) uses the default variant (`ConfirmButton confirmVariant="default"`). Cancel is always there.
- When the action can fail and the user should retry from the dialog, keep it open with a pending confirm button and show the error inside (Supabase async Alert Dialog). Otherwise close it and report with a toast.
- Forms in dialogs follow Forms › Forms in dialogs.
- Don't stack modals, except a confirmation over the form that opened it. Use the smallest width that fits (Components › Dialogs).

### Navigation

(Supabase: [Navigation](https://supabase.com/design-system/docs/ui-patterns/navigation), [Skip to Content](https://supabase.com/design-system/docs/fragments/skip-to-content))

- Primary nav: the sidebar lists the pages in a fixed order (Overview, Queue, Explorer, Health, Stats, System, Settings), icon and label, one route each. Overview answers "is it working right now" (what needs attention, live reads, recent activity); Stats holds the per-provider, per-workload and per-app breakdowns. Active `bg-sidebar-accent text-sidebar-accent-foreground` with a `text-primary` icon; inactive `text-sidebar-foreground/80`, hover `bg-sidebar-accent/60`. Page names are title case and one or two words.
- Counters beside nav items show work waiting for the user (jobs in the queue, files that need action). An item can carry a neutral and a needs-action counter side by side (Queue: jobs, then downloads that need you in the Arr).
- An install with neither a Usenet provider nor a debrid account shows a dashed block on Overview with both ways to start, side by side as `outline` buttons (Set up Usenet, Connect debrid). Either one is enough: with a source set up, nothing on any page asks for the other. Settings › Download client names the way for torrents in one plain line with a link.
- Overview opens with a needs-attention list when something does (a debrid account that serves nothing, once for the account and never once per file, files that need action, downloads that need you in an Arr, providers with an open circuit, a paused queue, the mount down): one row per problem with a `Status` and a link to where it is fixed. It renders nothing when all is well, and a neutral row with "Try again" for a check that did not load: no answer is not good news.
- Overview activity plots average download speed per bucket as bars stacked by workload, Playback at the bottom. The header shows what was downloaded and served, each with its fastest 2 s rate; the legend above the plot gives each workload's total and toggles it. Errors draw in a lane under the bars.
- The plot holds both sources. The color says what the data was for, the fill where it came from: solid for Usenet, thin lines across the bar for debrid (`lined`). Such lines still show on a bar 2px wide, which a slanted or dashed pattern does not. Once a debrid account delivered something, the legend has both sources too, with a small bar as the swatch, and toggles them. An install with debrid alone has solid bars and no sources in the legend.
- The live status block (files open, read rate, connections) links to Overview; the version block links to System, which holds the version card and the support pack. When an update is available it gets a `warning-text` border and an "Update available" line with `CircleArrowUp` in `text-warning-text` (an icon needs a label beside it). The link has no `aria-label`: its name is the text it shows, plus an `sr-only` "System".
- Without samples the live status block says "Reconnecting…" and the time of the last update instead of its values (Live data).
- The live status block puts each value beside its label, or under it whole when it does not fit; a value never breaks mid-phrase.
- Sub-navigation changes the URL (Supabase NavMenu): settings categories are `/settings/:category`; search and filters worth sharing live in the query string (`/explorer?search=`). Segmented controls only switch view state.
- `/settings/:category#<control ID>` goes to one setting, for every row of the settings index: it opens the closed group and focuses the control, even when the page loads late, unless the user goes on first. `useSettingLink` is the one owner of that focus.
- ⌘K on a Mac and Ctrl+K elsewhere open the settings search, on the Settings pages only and not over another dialog, sheet or open list.
- Detail routes start with a back link (Layout › Page anatomy).
- Browser titles (Supabase page titles): most specific first, separated by ` | `, ending in `infinidysk`: `Queue | infinidysk`, `Usenet | Settings | infinidysk`, `<file name> | Trace | System | infinidysk`. Set them in one shared helper, never ad hoc.
- Skip link: the first focusable element is "Skip to content", hidden until focused, pointing at `<main id="main" tabIndex={-1}>`; the sidebar stays outside `main`. `main` is a focus target, not a control, so it carries `outline-none`.
- Mobile: the top bar's menu button (`icon-lg` with a 44px hit area) sets `aria-expanded`; the menu closes on navigation and on Escape, which returns focus to the button.

### Feedback and errors

(Supabase: Forms › Error handling, [Sonner](https://supabase.com/design-system/docs/components/sonner) › When to use, Connect Interstitials › Action feedback)

| Scope | Feedback |
|---|---|
| One field | Error under the field |
| A failed submission whose form or dialog is still open | Message next to the actions, `role="alert"`, input kept |
| A section or page that is blocked or changed state | `Alert` or `Failure` in place |
| A page that crashed | The page error boundary: destructive `Alert` with Reload |
| An action that finished or failed after its surface closed | Toast |
| A long-running job (conversion, maintenance, health check) | Status and progress in place, no toast per step |

- A toast is never the only feedback for something the user must fix.
- Clear a stale error when the user retries or changes what it was about.
- Error text says what failed and what to do (Copywriting). For technical server errors, show a plain summary first and the raw message below in `font-mono text-xs` with `break-all` or `whitespace-pre-wrap`.

### Live data

A number on screen is a promise. It is current, or the page says how old it is.

The server sends a `live` sample every 2 s. `ui/src/connection.ts` is the one place that judges their age. Never show a rate, a live dot, a countdown or a time left without asking it: while `useOutdated` is true they give way to "–", a neutral dot, or nothing. This is about what the server measured. A time that the page counts from a fixed moment ("opened 8 minutes ago", "removable in 3 days") stays true without it. Every reader takes the sample from `useLive`, where an older one never replaces a newer one, whichever way it came.

| State | When | What shows |
|---|---|---|
| `live` | Samples arrive | The values |
| `stale` | None for 6 s | "Reconnecting…" (`Unplug`, `text-warning-text`) in the live status block, with the time of the last update, and in the top bar below `lg`. On Overview the live dot turns neutral, "Right now" becomes "Last known" with that time, values are muted, and a rate or a count per minute reads "–" |
| `lost` | After 10 s the server does not answer a request either | The page notice as well (`ConnectionNotice`): what is wrong, how old the values are, what to check, and "Try now" |
| `polling` | The server answers, but its samples do not get through | The values, renewed every 10 s, and "Refreshes every 10 s" with an `InfoTip` in the status block. No notice, because nothing on screen is wrong |

- All of it goes away by itself, and what failed meanwhile loads again, whichever way the server comes back (`whenBack`, `reloadFailed`). A tab that wakes up is `stale` until the next sample or answer, also when it was `polling`, and shows the notice only when its own request fails as well.
- An app that has loaded is never replaced, so what the user typed stays. The one exception is signing out, which resets the sign-in state instead of refreshing it. Only a page that waits for its first answer shows the whole-screen `Unreachable`. It stays while the page tries again, and the page opens by itself.
- A restart that this tab started is no outage: `waitForRestart` keeps the notice and `NotRefreshed` away, and the dialog shows the progress.
- **A failed refresh keeps the data.** `NotRefreshed` above it says since when it is old, why, and offers "Try again". `Failure` takes the place of data only when there is none. Choose by `query.data`, never by `isError` or `isSuccess`, also where one query waits for another (`enabled`). `ReadFailure` makes the choice. Reads that fill the same place go into it together: one notice with the oldest time, every reason, and one retry for all of them.
- **Say so before the data decides anything.** An empty state or a hidden section may be an old answer, so the notice comes before that branch, and a section that hides while it has nothing to show asks `useReadFailed` first. On Overview a check that failed keeps its row in the attention list, with the time of its last answer.
- **A sheet or a dialog covers the page notice.** The first read of one that shows what the server said passes `modal`, and then also speaks while the server is away. The other reads in it stay quiet, so it is said once.
- **A change happens now or fails now.** Requests do not wait for the browser to say that it is online (`networkMode: "always"`): the server may run on the same device, and a change that waited would run later, when nobody expects it. What the server answers to a change is the new state, so it goes on screen before the read that follows.
- **Unknown is not zero.** A read that failed never looks like 0, an empty list or "all is well". A dialog that asks for a restart says that it does not know what is streaming, not that nothing is.

### Long-running jobs

Imports, repairs, maintenance, conversions, moves, uploads, downloads and tests show the same block, `JobProgress`:

| Part | Content |
|---|---|
| Left, above the bar | The step: what it does now. Server text is `lang="en"` |
| Right, above the bar | The percentage, then the time left if the server estimates it, else the time it has run ("38% · 4 min 0 s elapsed"). Without a total only the time |
| Below the bar | The counted amounts, in one muted line |

- It stands where the job is: under the name in its row, or in its card. Never in a tooltip, because a phone has no hover. Finished jobs stay one compact line.
- On a narrow row the numbers go under the step. Neither is truncated.
- **Standing still.** After 60 s without progress the time left is no longer true. `idleMs` replaces it with "No progress for 4 min" (`TriangleAlert`, `text-warning-text`) and turns the bar to `warning`. A job that waits for its turn says "Waiting for a free connection" in the muted color instead: nothing is wrong with it. Pass both from the server; the browser cannot tell them apart.
- Never invent a percentage or a time left, and never let a bar run backwards within a step.
- The bar of an unknown amount moves, so it says that work goes on. A job that waits or was stopped gets an empty bar instead, and `ProgressBar` stops the motion while the server is away. A database switch and an upgrade are the exception, because the server restarts as part of them.
- A screen reader hears a change of step (`role="status"` on it), never the numbers: the block marks them `aria-live="off"`, also inside a live region. In a list where several jobs run at once (Queue) the steps are not announced either. An import takes up to eight of them in a minute, and a few imports together would talk over everything else. A step that counts in its own text ("40 of 90 files") is a number too and stays silent.
- Cancel is an `outline` button beside or below the block. The result takes the place of the block and stays: a `Status`, what was done, and when.

### Charts and metrics

(Supabase: [Charts](https://supabase.com/design-system/docs/ui-patterns/charts), [Metric Card](https://supabase.com/design-system/docs/fragments/metric-card))

- Anatomy (Supabase `Chart`): a panel with a header (title, optional `InfoTip`, actions or the time-window control), optional headline metrics, the plot, and an optional footer table.
- Metric tiles: a caption label, the value in `metric`, an optional hint and sparkline. Tiles share 1px dividers (`grid gap-px bg-border rounded-lg border`, cells `bg-card p-3`): 2 columns on mobile up to 4–6, and the last tile stretches so no row ends in an empty cell. Inside a panel, pass `flush`: the grid drops its own border and radius and keeps the dividers (Elevation: one raised level).
- A headline rate shows the number the user feels, and its label says what it counts: Overview's Provider misses counts playback requests only, since health checks miss by design. It counts provider attempts, not what the viewer saw, so its InfoTip says another provider may still fetch the article.
- Plots are hand-drawn SVG, `aria-hidden`, with the same numbers available as text (tiles or a table). No axes by default (Supabase: grid and Y axis off); faint gridlines in `border`, and at most one scale label, the value of the top gridline. Hover shows a tooltip with the exact value and time, kept inside the plot: line charts add a vertical guide in `muted`, bar charts dim the other bars.
- The data picks the chart: amounts per time bucket (bytes, requests, reads, errors) draw as bars; ratios and gauges (cache hits, missing share) draw as lines or areas.
- Stacked bars use a linear scale from zero, never a log scale: on a log scale a segment's height depends on what sits under it. Hiding a series in the legend rescales the plot to the rest, which is how small series are inspected.
- Header metrics summarize the whole window in the plot's unit (Supabase `ChartMetric`) and stay put when a series is hidden. Per-series totals sit in the legend above the plot, which also toggles the series.
- A problem count beside a plot in another unit (errors beside bandwidth) draws in its own lane under the plot, on its own scale, never on the plot's scale.
- The bucket still filling draws at half opacity; its rates cover the time it has run, and its tooltip says "so far".
- Read-ahead traces group samples into at most 96 time intervals of at least two seconds each. Leave intervals without samples blank. When samples are more than 2 s apart, a `muted-foreground` lane under the plot marks every interval the gap touches, and a caption gives the number of gaps and the longest one. A gap means read-ahead was not observed: never draw it as a stall or as zero ready segments. Solid bars show minimum ready segments and the top edge of the tinted bar marks peak total segments. Keep zero markers below the bars and selection above them. Start at the lowest ready count. The slider and step buttons expose every original sample as text.
- A window draws at most about 120 bars, so bars stay at least 2 px wide on a phone: all-time history switches from days to weeks past 120 days.
- Series and category colors follow Colors › Data palettes; a series keeps its color on every chart (Supabase).
- Status colors only for series that measure a problem (errors, stalls, missing articles, outages), never for neutral metrics; amber on a neutral metric reads as a problem (Supabase).
- Categories (stall causes, backbones, rescue reasons) always come with a labelled legend of `Swatch`es; their colors never carry meaning alone.
- Loading, empty and disabled states fill the plot area at its normal height: a skeleton, "No data for this window", or an overlay with the reason and action (Supabase `ChartContent`).
- The time window is a segmented control in the section header with an explicit "All".

### Code, logs and long text

(Supabase: [Markdown](https://supabase.com/design-system/docs/ui-patterns/markdown), [Code Block](https://supabase.com/design-system/docs/fragments/code-block), [Typography](https://supabase.com/design-system/docs/typography) › Inline code)

- Single technical values in text or tables: `font-mono`.
- Blocks (reports, raw errors, support output): `pre` with `bg-muted/50 rounded-md border p-3 font-mono text-xs whitespace-pre-wrap`, scrolling inside (`max-h-[60vh] overflow-auto`). Offer Copy or Download when users will paste it elsewhere; confirm only after the clipboard write succeeds.
- Commands users run must work as shown: no pseudo-code, no `$` prompt.
- Logs: `bg-card divide-y rounded-lg border font-mono text-xs`, one entry per row (`px-3 py-1.5`): time (muted, tabular, one width for all rows so the columns line up), level (uppercase; `warning` for warnings, `destructive` for errors), message, muted context. A filter input and a level segmented control sit above.
- **A list that fills by itself holds still while someone reads it.** Logs follow new entries only while the top of the list is in view and no text is selected. Scrolled away, the rows on screen stay the same rows, also when the server drops them, and a small bar says "6 new entries" with "Show latest". The bar is also there when no held row matches the filter. A button beside the filters pauses and follows by hand. The text filter searches the rows that are held; another level or event type starts from the current entries again.
- Markdown isn't rendered today; if it is needed, add one shared renderer with GitHub-flavored defaults.
- Release notes (System › version card › View release notes): the server parses `CHANGELOG.md` into releases, so no markdown renderer is involved. A `sm:max-w-2xl` dialog lists them newest first: the version in mono as an `h3` linking to its GitHub compare view, an outline `Installed` badge on the running one and the date as a caption; each section under a meta-label heading (breaking changes add a `TriangleAlert` in `text-warning-text`); changes as a bulleted list with muted markers, the scope as a muted mono caption before the text, and issue and commit links after it as muted mono captions.

### Focused screens

(Supabase: [Connect Interstitials](https://supabase.com/design-system/docs/ui-patterns/connect-interstitials))

Sign-in, first-run setup and the upgrade-failed screen sit outside the app shell.

- Centered (`grid min-h-screen place-items-center p-4`): the 48px mark (`/mark.svg`, the logo without its navy tile) above the title (`page-title`) and a short description, then one card (`bg-card rounded-lg border p-5`), `max-w-sm` for forms and wider only to show a report (`max-w-2xl`).
- The tab title names the screen ("Sign in | infinidysk", "Upgrade failed | infinidysk") through `useTitle` and is restored when it closes.
- One full-width primary action ("Sign in", "Create account", "Retry the import"); its pending label matches the verb ("Signing in…").
- With SSO set up, the sign-in card offers **Sign in with SSO**, a link to `/auth/oidc/login`. Under the password form it is an `outline` full-width button below an "or" divider; without the password form it is the primary action. An SSO failure shows in the card like any other failed sign-in.
- The title stays the same across states; loading, error and success render inside the same card.
- Field errors under the field; a failed submission below the action with the input kept, focus returned to the field to fix, and API errors rewritten as "what failed, then the fix"; a blocked state as an `Alert` in the card.
- Username fields turn off autocapitalize, autocorrect and spellcheck; usernames are case-sensitive.

### API browser

The optional API browser at `/api/v1/docs` is Scalar's own page, not part of this design system. It keeps Scalar's look and the app shell does not wrap it. It follows the light or dark choice stored by the web UI and hides Scalar's own theme switch. The app links to it with an `outline` button and `ExternalLink`, in a new tab: from the System page header and from Settings › Access › Admin API, only while `GET /api/v1/status` reports `api_docs`.

### Debrid accounts and torrent logins

- **Words.** An *account* is one login at TorBox or Real-Debrid. A *torrent login* is the qBittorrent-style login of one Arr. A *torrent* is a job in the queue. In the UI the files are "torrent files", never "hosted". The service names are product names (`serviceNames` in `ui/src/debrid.ts`) and are not translated.
- **Settings › Debrid** lists the accounts in one bordered list, like Arr instances. A row shows the name, the service as a `Badge` when the name does not say it, the `Status` with the plan and its end, the number of files, and the server's reason in `lang="en"`. The reason says what to do next, so the page adds no advice of its own. **Reconnect** (`outline` `xs`) shows only for a state that a new try can end. A rejected token stays rejected, so it has **Enter new token** instead, which opens the editor. The account that left the settings while files still need it stays below the list as a warning `Alert` with **Add the account again**.
- The token field is never filled: an empty one keeps the saved token. Under it is a link to the page of the service that shows the token. The service of a saved account is plain text, because it cannot change.
- Removing or disabling an account says how many files stop playing, how many torrent logins lose their account, and that nothing is deleted at the service.
- **Settings › Download client** shows the SABnzbd address first and the qBittorrent address below it, each with every field an Arr has. Without a Usenet provider the torrent part comes first, with the categories right below the logins, because they count for torrents too. Torrent logins follow in one list. Each row has the policy as a `secondary` `Badge`, the account, and the username and password with a Copy button each. The password is never shown, only copied. A line under the policy says which Arr uses the login, when it last called and how many torrents were refused in a day, with the server's warnings in `lang="en"`. **Settings › Arr instances** lists the torrent clients of an Arr beside its SABnzbd ones, each with its login.
- **What the service may do** is a pair of `OptionCards` with nothing selected until someone chooses. Until then, and after a change of the account, the row and the sheet say that every torrent is refused (`warning`). The sheet says it above the choice, so a phone shows it before **Save**. The strict choice is **Cached only** at TorBox and **Already in this account** at Real-Debrid, because each service can promise something else. `suggestedPolicy` puts a Recommended badge on one choice; it never selects it.
- **Queue** is two pages under one navigation item: `/queue` (Usenet) and `/queue/torrents`. `QueueTabs` links them as underlined tabs with the number of running jobs, in the pill of the nav counters on `muted` (`foreground/10` gives only 4.4:1 on the light page), and shows while an account, a torrent login or a torrent job exists. An install without an account and a login asks for torrents only on the page that is open: for jobs on the Queue, for torrent files and kept files on Health, and for a kept file in the details in Explorer. Both can outlive the account. It sees neither the wait nor a failure of that, and the sidebar, Overview and Stats ask nothing (`useUsesTorrents`). Each page has its own list, search, filter, paging and pause. Neither reads or marks the other.
- A torrent row names the app that sent it and the account under its name. **Refused** is `muted`, not a failure: the login was told to refuse, nothing was started and the Arr went on. **Failed** is `destructive`, because someone has to act. The reason stands under the name for both, since Sonarr and Radarr show none. **Waiting** (`warning`) has its reason there too, and no speed. A torrent that waits to start, for the service or for its account, or is paused, has no bar, only its status, as on the Usenet tab. How long a download stood still (`idle_ms`) is counted between looks at the service, which can be five minutes apart. The reason opens the details; on a phone everything under the name does.
- Adding torrents starts on the choice that downloads nothing. At Real-Debrid nothing is chosen, because that choice refuses nearly everything there. The dialog stays open with one line for each torrent unless all were added, and **Add more** keeps only what is not in the list yet. The footer of that dialog is `sticky` on an opaque ground, so the button stays in view on a phone.
- A failed poll keeps the list. A list that never came gives way to the failure, below the search box.
- **Torrent files in Explorer** have the `Cloud` icon, their service and account, and no article, PAR2, NZB, encryption or disk cache controls. Their state is their own (`fileStates` in `ui/src/debrid.ts`): Available, Lost, Read failed and so on, never the words of Usenet health. When the account serves nothing, an `Alert` above the facts says why, links to the Debrid page and offers Reconnect where that can help. Play and Download are disabled then.
- **Check access** (`outline` `xs`) asks the service and reads a little of the file. It takes up to 45 seconds and says so while it runs. A line under it says what it may read, since that is traffic of the account. The server's answer stands beside it in `lang="en"` until the state of the file changes. An answer that the state says already is "Checked at" and the time. **Available** alone is never called proof.
- **Health** has one section for torrent files, a box for each account: the server's sentence, when it was last checked, and a link to the Debrid page when the account needs something. Files that are lost, failing or in doubt follow below their account, the worst first, each with one next step. An account that serves nothing is one row and lists none of its files. Overview, the sidebar and the Debrid page count only the files a person can do something about: lost, back again, or a read of them failed. Those that wait for another check are on Health alone, because one outage can put every file there. Overview and the sidebar leave out accounts that serve nothing.
- **A file kept for its replacement** (`ui/src/pages/kept-files.tsx`) says so in an `Alert` on its page: which Arr, since when, and **Stop keeping it** behind a confirmation. Health names those that have waited for more than a day in one panel. When the server knows what keeps the new file from being confirmed, both show its sentence in `lang="en"`: the page under the first line, the panel once above the list. Ending the wait deletes a Usenet file that no Arr has any more, so that confirmation is `destructive`. A torrent file stays until a cleanup finds it unused. The text says which of the two it is.
- **An install with debrid accounts and no provider** (`useDebridOnly`) is complete. Overview is the same page there, without what only articles have: connections, requests, article memory, provider misses, repairs and the segment cache. The Queue item in the sidebar opens the Torrents tab, and the live block leaves out Connections.
- A trace of a torrent file says in one sentence how its waiting time splits into link, first byte (latency), transfer and the rest, and leaves out what only segments have. The timeline then has one row for each request, with the wait for a link and every try at the file host.
- Stats shows debrid traffic in a card of its own. It follows the selected window like the providers above it; only **Open now** is the current value, and the description says so. An account that left the settings keeps its numbers as "Removed account".
- Overview counts both sources: what was downloaded, imports, health checks and fetch errors. It answers what infinidysk does. Stats and Health answer how a source does, so there the two never share a number: they are paid and limited apart. The API keeps them apart everywhere (`debrid` in each point).

### PAR2 work

- Keep **PAR2 repair** under **Health monitoring → Advanced settings**. Name CPU and provider use, possible delays to damaged imports and the restart in the switch hint. Link directly to `/settings/health#health-par2` when a file action needs it.
- When the server offers the S3 storage experiment, link to **Settings → Experiments** below **PAR2 repair** until the experiment or bucket storage is enabled. Then show **PAR2 storage · Experimental** and **Bucket connection** directly after Advanced settings. Keep both panels accessible with Advanced settings collapsed or PAR2 repair off. Playback can still need saved repairs.
- File details keep **Check availability**, **Repair with PAR2** and **Repair via Arr** as separate actions. Availability explains STAT requests and bounded body spot checks; never imply full byte integrity. Repair explains that full source sets may be read.
- Queued work is pending, not success. Show its state and reason, decoded provider bytes, saved bytes, verified scope and duration. Announce updates in a polite status region; keep focus in place.
- Health and the file details show a job with the same row (`JobRow` in `ui/src/par2.tsx`): file, `Status`, cancel, then `JobProgress`.
- Reconstruction shows completed read requests and misses separately, even when no body bytes arrive. An `InfoTip` explains that the request count includes repeat reads, failed reads and cached misses, and that one request can try several providers. Show decoded provider bytes separately. Never use request counts to infer a completion percentage or a unique article count.
- Disable duplicate requests while pending. Offer cancellation with an accurate “Cancellation requested” response; accepted publication may still finish.
- PAR2 status lives in Health, not Overview. Health lists pending jobs and the latest twenty results, with saved repair storage use. Each job identifies its file or source set, live phase while it runs, saved reason (labeled as the previous attempt while the job runs; a pending FUSE refresh is still shown as current), attempts, retry time, live provider/saved bytes and elapsed time. Allow cancellation from this list. Poll while a job or its FUSE refresh is pending. A saved repair waiting for refresh cannot be cancelled or requested again from the file actions. When repair cleanup pauses to protect an unreadable rollback database, show a warning `Alert` (`TriangleAlert` in `text-warning-text`) naming the affected saved database path, the server reason in `font-mono text-xs` (`lang="en"`), and how to resolve it without automatic deletion, linking to Settings → Database or Settings → Backups only when that screen manages the copy. Hide the list when PAR2 repair is off and no jobs, cleanup pause or repair bucket data exist; otherwise link to the PAR2 repair switch to turn it on.
- File details show the saved repairs the file reads now, from the local catalog, apart from the job lines: a past job is never coverage. Count repaired articles on disk only, on disk and in the bucket, only in the bucket and only at an earlier bucket, then failed copies, articles whose mapping is unknown and current problems (`TriangleAlert` sentences that wrap). Saved PAR2 sets list their index state and recovery packets against the target, apart from what the file depends on. Without bucket data or saved sets, say only how many repaired articles are saved on disk. Never imply that saved repairs make the file readable or repairable.
- Health shows a repair bucket panel only while a bucket is bound or references to one remain. Its `Status` is the live connection from `GET /api/v1/health/par2/bucket`, not the saved mode: experiment off, access off, not connected, reconnect needed, connecting, uploads on, uploads paused, write test needed (reads work, uploads cannot resume until a test of the saved settings), unavailable (with the reason, in the catalog's words) and settings point elsewhere. Each state that needs a step names it in a muted line. Repaired articles kept only in a bucket that cannot be read now come first; a connecting or unknown state makes no such claim. **Pause uploads** and **Resume uploads** are `outline` `sm` buttons shown only while connected; a failure shows below them with `role="alert"`. Label the counts as referenced storage (the provider may bill more): objects and decimal bytes per kind, pending uploads, failed copies, bucket-only articles with the NZB sources they come from (never “files”), references left at an earlier bucket and the last check. Never show an endpoint, key or identifier.
- The bucket status is one query (`['par2', 'bucket']`) for every view. It refreshes every 30 seconds while reads can change the counters, including when uploads are paused. It refreshes more often while connecting, while unavailable, while uploads run and some wait, or while a detach runs. During uploads the PAR2 overview refreshes too, even with PAR2 repair off. Polling stops when the experiment or access is off.
- Settings › Health offers **Detach bucket** (`outline` `sm`, below the bucket's state) while a destination is bound, connected or not. Its `Dialog` first rereads the estimate, the repair storage use and the normal repair storage size, and keeps the confirm disabled until they arrive: how many repaired articles come back, the bytes they download, the local size they add and what repair storage grows to, that uploads, eviction and recovery collection pause, and the saved PAR2 indexes and recovery packets that stay in the bucket. Past the normal size a checkbox must consent before the UI sends `expand_repairs`; an unknown current size offers the checkbox without assuming the repairs fit. A refusal (409) shows inside the dialog, which rereads the counts before a retry. The running detach, its stop (warning `Alert` with the server reason in `lang="en"` and **Detach again**) and its end come from the bucket status, so they survive a reload; Health hides **Resume uploads** while it runs. After the end, bucket storage still reads as on in the saved settings. Only a detach this tab started, on a page without unsaved changes, saves `par2_bucket.enabled = false` by itself; otherwise **Turn off bucket storage** does, disabled while the page has unsaved changes and replaced by a note when an environment variable sets it. A visit never writes, and nothing rebinds without a new test and save.
- Stats ends with a repair bucket card, apart from the provider tables and the time window: complete object downloads (checks included), acknowledged uploads, the last success since this connection started, uploads waiting, then the referenced storage by kind and the bucket-only articles. It is hidden while the experiment is off or no bucket was ever bound.
- A backup restore that writes more repair files than the normal repair storage first asks to expand it (`ConfirmDialog` with the size, the excess and the normal size), then for the typed word; only then does the UI send `expand_repairs`. An unknown repair size never consents: the restore dialog says to verify first, and a failed restore of that backup offers Verify backup.
- For a running repair, show the current step’s count for this PAR2 set ("12 of 27 slices checked") before the job totals. Show it only while the unit and total are known. Clear it when the step changes. The job bar stays indeterminate. Health announces a change of step and stays silent on count updates.
- Once every slice is checked, a running repair also shows its assessment of this PAR2 set. It lists the affected slices, the independent recovery rows selected and the estimated source data left to process in decimal bytes. Leave the row count out while the step count already shows it, or when no slice is affected. Say that an unknown estimate is unknown and never show it as `0 B`, which is a known value. Affected slices are not damaged articles or confirmed missing bytes, and the estimate is not provider traffic. The assessment clears with its step. Health does not announce assessment updates.
- PAR2 limits are policy, not settings, and there is no library-wide scan; scheduled health checks cover the library.
- **Fetch recovery data** is a Maintenance job card like the others, shown only while the server lists the job. Its download budget per run (decimal MB) sits in the card and stays editable whatever the job's availability; the server's `unavailable_reason` names missing prerequisites. Only an explicit **Dry run** makes an estimate: **Run now** and turning on **Run daily** wait until a report carries one, and their confirmations show it (with its age), sizes left unknown, the budget, provider and bucket costs, and that saved data cannot guarantee a later repair. Never call the job a repair. Reports say what was saved, downloaded and skipped (a skip is not a failed import), and that a stopped run keeps its partial results; there is no file list or review.
- Reuse existing outline buttons, confirmation dialogs and settings switches. Actions and status rows wrap on mobile. Keep unknown per-job progress indeterminate; do not invent a percentage.

### Updates

- System › version card has an "Updates" line: an outline badge for how this install gets a newer version (`In-app`, `Container image`, `Package manager`, `By hand`) and an `InfoTip` with the reason.
- A release on offer is a page notice on System (`Alert` with `CircleArrowUp`): "infinidysk 2.1.0 is available", the version without its `v`. An install that cannot update itself shows the server's reason and the release link, and no button.
- `Update` (`outline`, `sm`) starts the download without a dialog, because nothing is interrupted yet. Progress shows inside the notice (`JobProgress`), with the numbers in the step ("Downloading 9.2 MB of 15.9 MB"); the verify and check steps have no total and stay indeterminate.
- When the download is ready, a `Dialog` (`sm:max-w-md`) asks "Install 2.1.0 and restart?" and names open streams and running imports, as the restart dialog does. Closed, the notice keeps an `Install` action. The confirm button reads "Install and restart", then "Restarting…" until the new process answers.
- A version that changes the database adds a warning `Alert` to the dialog: infinidysk cannot go back by itself, then the age of the newest backup with a link to Backups, "You have no backup.", or on PostgreSQL "Take a database dump first." The confirm button stays enabled. Without a database change the dialog says the previous version comes back by itself.
- A download that failed, and an update that was put back, replace the offer with a `destructive` `Alert`: what happened in plain words, the server's detail below in `font-mono text-xs`, then `Try again` (only where the install can update itself) and `Dismiss`. The dismissal is kept in the browser.
- A finished update is a toast ("Updated to 2.1.0"); the new-build notice reloads the page.

## Copywriting

(Supabase: [Copywriting](https://supabase.com/design-system/docs/copywriting))

Voice: direct (say what it does), action-oriented (what happens, not what we built), technical without jargon, pragmatic about limits and tradeoffs.

| Element | Do | Don't |
|---|---|---|
| Buttons | Verb + object: "Add provider", "Remove from queue", "Save changes" | "Submit", "OK", "Yes", "Configure" |
| Secondary button | "Cancel" | "Go back", "No" |
| Labels | Name the field: "Default category" | "Choose your default category" |
| Hints | Constraints and effects, present tense: "Letters, numbers and dashes only." | Concepts or future tense: "This will limit…" |
| Nav and page titles | Title case, one or two words: "Overview" | |
| Headings, section labels, buttons, menus | Sentence case: "Health monitoring", "Arr instances" | "Health Monitoring" |
| Page descriptions (`PageHeader`, settings categories) | A declarative fragment without a trailing period: "NZBs importing now, then finished imports, newest first" | Instructions: "Use this page to…" |
| Headings | Name the thing: "Usenet providers" | "Manage your providers" |
| Errors | What failed, then the fix: "Connection failed: timeout after 30 seconds. Check the host and port." | "Something went wrong", "Oops", "Sorry" |
| Success | What happened, briefly: "Settings saved", "Removed" | "Success!", "Operation completed successfully" |
| Tooltips | Why, in one sentence | What the control is: "This is a switch" |
| Empty states | What's missing + how to add it: "No providers yet. Add a Usenet provider to start importing and streaming." | "You don't have any providers" |
| Loading | What's happening, matching the verb: "Saving changes…", "Importing…" | "Please wait…", "Loading…" |
| Confirmations | Question + consequence in active voice: "Remove this provider?" / "Imports and playback stop using it right away." | "Are you sure?" |

- Avoid marketing words (easily, simply, just, powerful, seamless), vague verbs (manage, handle), "please", "sorry", "oops" and exclamation marks.
- No italics; bold rarely; technical terms in mono.
- Terms:
  - **infinidysk** is always lowercase, even at the start of a sentence.
  - **Arr** and **Arrs** for Sonarr, Radarr, Lidarr, Chaptarr, Whisparr and the rest; "Arr instance".
  - **SABnzbd**, **WebDAV**, **NZB**/**NZBs**, **STRM file**, **PAR2**, **yEnc**, **Usenet**, provider, backbone, mount, library.
  - **Needs action** for a file automatic repair gave up on (`action_needed`): the state label, the Health page list and its counters. "Needs attention" names only the Overview list of every open problem.
  - **Unowned** (no Arr imported it) and **unlinked** (no symlink or STRM file points to it and it's no longer in the download history). Never "orphan".
  - **Sign in**, **Sign out** in the UI; "login" only in code and routes.
- Numbers and units:
  - Decimal units: KB, MB, GB and TB are 10³ to 10¹² bytes; rates in MB/s; never MiB, GiB or Mbit (`AGENTS.md`). A space before the unit ("1.4 TB", "63 MB/s"), none before % ("80%").
  - Format with `ui/src/format.ts`, the one place that decides the locale: `num()` counts, with digit grouping ("1,234 files"); `fixed()` a measured value before a unit, without grouping ("1234.5 s"); `bytes()` sizes, `ago()` relative times, `stamp()` full timestamps (tooltips), `day()` dates, `duration()` durations. Never call `toFixed`, `toLocaleString` or `Intl` in a page. A text with a count is a plural message, never an appended "s" ("1 file open", "3 files open"; see Translations).
  - Missing value "–" (en dash); truncation and pending labels "…" (one character); join details with " · "; curly quotes (“ ” ’).
- Never write media titles in examples, placeholders, fixtures or docs (use `<release-name>`), and never name competing projects (`AGENTS.md`).
- UI text is a message in the English catalog, not a string in the component (Translations).

### Translations

English is the source. Its text lives in one catalog, `ui/src/locales/en/translation.json`, and a component names a message by its ID: `t("layout.account.sign_out")`. Every other language is one more catalog, `ui/src/locales/<tag>/translation.json`, which the browser loads only when that language is in use. The library is i18next with react-i18next, set up in `ui/src/i18n.ts`; `i18next-cli` runs the checks. The conversion is in progress: `lint.ignore` in `ui/i18next.config.ts` lists the files that still hold English text, and a conversion deletes its files from that list.

**Messages**

- In a component: `const { t } = useTranslation()`, then `t("area.name")`. The call holds no English text. Outside a component (a toast in a module-level function): `i18n.t()` from `ui/src/i18n.ts`. `format.ts` holds no text and never calls it: a helper returns the parts, and the caller builds the message (`bucketTime()` returns the date, the caller writes "Week of {{date}}").
- One message is one whole sentence or label, with a placeholder for each part that varies: `"More actions for {{name}}"`. Never join fragments with `+`, `{" "}` or a template literal; other languages order the words differently.
- Never insert a translated noun or label into another sentence. Write one message per case, the way `TextList` takes "Trusted proxy 2", "Remove trusted proxy 2" and "Add proxy" as three messages.
- Never change the case of translated text in code (`toLowerCase()`, `toUpperCase()`). The CSS `uppercase` of a meta-label is fine, and so is lowercase that only compares text and is never shown, as in the settings search.
- Search words (`settings.search.words`) are what people type in that language, separated by commas, not a translation of the English words. The English ones always work too.
- A text with a count is a plural message: the forms `_one` and `_other` in English, called with `count` (`t("layout.now.files_open", { count })`). Write both forms even when they read the same, because other languages differ. Never append an "s" and never branch on `=== 1`. The message formats the count: `"files_open_other": "{{count, number}} files open"`, and the call passes the plain number.
- A message with two counts that each need their own plural form is two plural messages, both named for that sentence: the second count's message holds its own preposition (`"in {{count, number}} folders"`, not a bare noun, because the case after it differs by language), and the code passes its result into the first as a placeholder: `t("explorer.details.contents_files_in_folders", { count: files, in_folders: t("explorer.details.contents_in_folders", { count: folders }) })`. Not i18next nesting (`$t(…)`): the check reports a key used only there as unused.
- Every plural form shows the count, because `_one` is not "exactly one": some languages use it for 21 too, and others use `_other` for 1. Text for exactly one item that names no count ("Remove this file?", "Remove file", "It was selected again.") is its own message, picked with `n === 1`: `one ? t("…title_single") : t("…title", { count })`.
- A number in a message takes the `number` format: `{{count, number}}`, `"Page {{page, number}}"`. `ui/src/i18n.ts` binds that format to `num()`, so the message groups digits like the rest of the page. A number outside a message calls `num()` directly (`{num(busy)} / {num(max)}`). A measured value (size, rate, duration, percent) is formatted by its `format.ts` helper first and enters the message as text: `t(key, { size: bytes(n) })`. `format.ts` never imports `i18n.ts`.
- A text with an element inside is one message with named tags, shown by `<Trans>`: `"Type <code>{{expected}}</code> to confirm"` with `components={{ code: <span className="font-mono" /> }}`. A tag the component does not name shows as text, so a catalog cannot add markup or links.
- Give links a descriptive tag such as `<settings_link>`. The translation parser treats `<link>` as an empty HTML element and puts the text outside the link.
- A lookup table at module level holds message IDs, typed `MessageKey`, and the component calls `t()` when it renders. Never call `t()` at module level.
- Unit symbols (KB, MB, GB, TB, MB/s) are the same in every language and are not messages.
- Not translated: the product name; technical values (paths, hosts, keys, IDs, versions); text the server writes (error messages, reasons, steps, log lines), which shows as it arrives inside an element with `lang="en"`, so a screen reader reads it as English on a translated page; and text that leaves the page for a maintainer to read (exported diagnostics, a support pack), which stays English.

**Keys**

- Nested JSON, sorted by key. The first level is the area: `common`, or the page or feature the text belongs to (`layout`, `health`, `queue`, `settings`, …). Then an optional group (a component, a table, a dialog), then the message: `layout.new_build.title`, `health.state.healthy`.
- Names are `snake_case` and say what the message is for, not what it says in English.
- A name ends in `_zero`, `_one`, `_two`, `_few`, `_many` or `_other` only when it is a plural form.
- A `common` key is reused only where the meaning is the same ("Cancel" in every dialog). The same English text with another meaning gets its own key: `health.state.healthy` and `health.check.healthy` both read "Healthy".
- Never build a key at runtime. Every key is a string literal: in a `t()` call, in `<Trans i18nKey>` or in a table. A table is a flat `Record<…, MessageKey>` read as `t(table[id])`, or an array of rows read in a `.map()`; the check can follow these two. It reports a key it cannot follow as unused. Then name the key in a comment, which the check reads: `// t("area.name")`.
- Placeholders are `{{snake_case}}`, and a number takes the `number` format (`{{page, number}}`). `{{count, number}}` is the number that picks the plural form.

**Changing English text**

- A wording fix keeps the key.
- A changed fact, number, action or consequence gets a new key, and the old key goes. Every other language then shows the new English text until someone translates it. When in doubt, use a new key: English text on a translated page is safe, a stale translation of what gets deleted is not.
- A renamed tag gets a new key: a translation with the old tag would show it as text, without the element.
- A rename that keeps the meaning: `npx i18next-cli rename-key <old> <new>`.

**Other languages**

- A feature never waits for a translation. A missing or empty translation shows the English text, for each message and for each plural form on its own.
- A feature PR adds, changes and removes keys in the English catalog only. It never touches the catalog of another language. Translations come in their own PRs, read by a person fluent in the language.
- The language is the user's stored choice, else the first browser language the UI ships (`languages` in `ui/src/i18n.ts`), else English. A change of language reloads the page.
- The choice is the Language radio group in the account menu, below Theme. "Same as the browser" comes first, with the `Languages` icon, names the language it gives in its own language ("Same as the browser (Deutsch)"), and removes the stored choice. Then each language, named in its own language ("English", "Deutsch"): a language name is not a message, and its item carries the `lang` attribute of that language. The choice is stored in this browser only (`localStorage` key `language`), like the theme. There is no Settings page for it. `cimode` stays a console-only option.
- No country flags, in the picker or anywhere else. A flag means a country, not a language, and the UI uses lucide icons and palette colors only.
- Numbers follow the language shown: a catalog that fails to load leaves English text and English numbers. `ui/src/i18n.ts` calls `setLocale()` in `ui/src/format.ts` before the app renders. English keeps counts and dates in the browser's locale and sizes with a decimal point. Another language uses one tag for counts, dates and sizes: the first browser language with the same base language (`de-CH` for a Swiss browser), else the language's own tag. A typed decimal value is read with `typedNumber()`, so it takes the same separator the page shows.
- To add a language: write `ui/src/locales/<tag>/translation.json` on the current English keys, add `{ tag, name }` to `languages` in `ui/src/i18n.ts` (the name in the language itself), and find a person fluent in the language to review it and later translation PRs. That reviewer is listed in `.github/CODEOWNERS` for the language's folder. `locales` in `ui/i18next.config.ts` stays `["en"]`: CI checks the English catalog only, because a feature never waits for a translation.
- Left-to-right languages only: the layout uses physical sides.

**The joke language**

"English (Straya)" (`en-AU-x-straya`) is plain English with some everyday Australian slang, for fun. Its tag is private-use, so it never matches a real `en-AU` browser, and its counts and dates always use `en-AU`.

- Opt-in only. Its entry in `languages` has `optIn: true`: the picker lists it after the real languages, and the browser language never chooses it.
- Partial on purpose. Its catalog holds only the messages it restyles; every other message shows plain English through the fallback.
- Never restyled: confirmations of destructive actions, errors, warnings, settings labels and hints, anything that says what will be removed or lost, and the page names in the sidebar.
- The project rules still apply: `infinidysk` lowercase, *unowned* and *unlinked*, decimal units, no media titles, no names of competing projects. The voice rules in Copywriting do not apply to it.

**Checks**

- `tsc` (part of `npm run build`) fails on a key that is not in the English catalog.
- `npm run i18n` runs in CI after the build and writes nothing. `i18next-cli extract --ci --dry-run` fails when code uses a key the catalog lacks, when the catalog holds a key no code uses, and when the keys are not sorted. `i18next-cli lint` fails on text outside the catalog in the converted files, and on a `t()` call whose values do not match the placeholders. Text that is right as it is (the product name, a technical placeholder) takes the comment `i18next-instrument-ignore-next-line`, with the reason. `ui/tests/catalog.test.ts` fails when an English text is its own message ID, with or without the plural suffix, and when a tag such as `<link>` would lose its text.
- `npx i18next-cli extract` without the flags sorts the catalog and removes unused keys. It also adds a key the catalog lacks, with the ID as its text; `npm run i18n` fails until you write the English text.
- To see what is not converted, run `localStorage.setItem("language", "cimode")` in the browser console and reload. Converted text shows its ID; text that still reads English is not converted, or comes from the server. `localStorage.removeItem("language")` undoes it.

## Accessibility

(Supabase: [Accessibility](https://supabase.com/design-system/docs/accessibility))

Before shipping: every interactive element is keyboard-focusable; unavailable actions are discoverable and explained; everything is announced by a screen reader; text is legible and scales; it works on a small, older phone.

**Focus**

- Native elements first (`button`, `a href`, inputs). `tabIndex={0}` only on custom interactive elements, with Enter and Space handlers.
- One focus style, tinted by `ring`: controls use the primitives' `focus-visible:border-ring focus-visible:ring-3 focus-visible:ring-ring/50`; everything else inherits the base layer's `:focus-visible` outline (2px full-strength `ring`, 2px offset). `ring-ring/50` alone is 2.2:1, so a custom ring also needs `border-ring` or the base outline. Variants never change the focus color.
- `:focus-visible`, not `:focus`. Never `outline-none` or `outline-hidden` without a visible replacement.
- Option cards and slider thumbs keep the base focus outline so selection never masks focus. Destructive buttons also use this outline.
- Interactive table rows use an inset outline (`focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring`), never `ring-*`: box-shadow doesn't reliably paint on `<tr>`, notably in Safari.
- A link to a setting marks the place it goes to, also after a click or a tap (`focusSetting`). Several controls under one title, such as a list or a job card, take the focus as a group, named by that title. For a control that is locked or disabled, its label does, which holds the `Set by environment` badge; for one that is hidden, the switch that shows it; for one this install does not have, the title of the category.
- Don't animate focus indicators; prefer `transition-colors` to `transition-all` on custom focusable elements.
- Everything the mouse can do, the keyboard can: drag and drop has keyboard sensors; row links honor Ctrl and Cmd-click.

**Groups and skipping**

- Radio-like groups (option cards, segmented controls) are one Tab stop; arrow keys move between options and Space selects. Radix `ToggleGroup` and `RadioGroup` do this; hand-built `role="radio"` buttons must too.
- Long lists offer search, filters or paging; the shell gets a skip link (Navigation).

**Unavailable actions**

- Native `disabled` removes a control from the Tab order. When the reason isn't obvious, keep it focusable (`aria-disabled="true"`, guard the handler) and explain it in a tooltip (Supabase `focusableWhenDisabled`) or in its visible hint. The shadcn `Button` sets `disabled:pointer-events-none`, so a natively disabled button can't show a tooltip.
- Significant restrictions also get visible page context: an `Alert` or the `Set by environment` badge.

**Screen readers**

- `alt` describes image content; decorative images (the logo beside the product name) use `alt=""`.
- Meaningful standalone icons get `aria-label`, decorative ones `aria-hidden`; never hide a focusable element.
- Icon-only buttons and columns without a visible head get an `aria-label` or `sr-only` text.
- A control with visible text and an `aria-label` keeps the visible text, whole and in the same order, inside that name (WCAG 2.5.3); voice control goes by what is on screen. `aria-hidden` text still counts as visible, so a decorative glyph such as the avatar initial is CSS content (`before:content-[attr(…)]`). Where the name only adds words, prefer no `aria-label` and add them as `sr-only` text.
- Visual-only values need a text equivalent: counters `sr-only` text, progress bars `role="progressbar"` with an accessible name and `aria-valuenow` when determinate, charts the same numbers as text nearby.
- Errors that appear after an action use `role="alert"` (a `destructive` `Alert` already does).
- A test result that succeeds (Test connection, Test proxy, Send test message) appears inside an always-mounted `role="status"` element, so it is announced; its failure uses `role="alert"`.
- `Field` links its hint and error to the control inside it (`aria-describedby`, `aria-invalid`) through `FieldContext`; `Input`, `SelectTrigger`, `Switch` and `Slider` read it.

**Contrast, text and motion**

- 4.5:1 for text; 3:1 for large text, icons, control borders, focus rings and chart marks (Colors › Contrast).
- Sizes in rem; the layout holds at 200% zoom; no fixed-height boxes that clip text.
- Motion stays short (the primitives' 100ms fades and zooms); wrap anything larger in `motion-safe:`. Sheets use a 200ms slide and fade, reduced to a 100ms fade when the user prefers reduced motion. Spinners only for pending work.

**Contrast themes** (Windows, `forced-colors: active`)

- The browser replaces every background and text color with the user's own and drops shadows. A state that only a fill or a shadow shows is lost, so it needs an edge too. The rules are in one block at the end of `ui/src/index.css`, by `data-slot` and ARIA state: a switch, a slider or a bar needs no class of its own.
- What is on, chosen or focused has the system's `Highlight`: the switch, the chosen segment, the current page, the highlighted menu item, the focus outline. What is not has none.
- Colors that identify data stay. `Swatch` and `Meter` do that, with an edge in the text color between shades. A plot drawn with backgrounds takes `forced-color-adjust-none` on its container, which must have a background of its own.
- The bar of an unknown amount is striped, because its tint would look like an empty bar.
- A transparent border shows. Where it only keeps the size, give it the background's color (`forced-colors:border-[Canvas]`).
- Check with the browser's emulation, in a dark and a light contrast theme.

**Touch targets**

- At least 24×24px. Extend compact targets with an invisible pseudo-element (`relative after:absolute after:-inset-2`, as `InfoTip` and `Switch` do; Supabase `hit-area`) and keep 8px between neighbours so the areas don't overlap.

## Responsive Behavior

- Breakpoints are Tailwind's defaults: `sm` 640px, `md` 768px, `lg` 1024px, `xl` 1280px; classes are mobile-first.
- Every page works at 360px wide (`AGENTS.md`: usable on mobile). Check 360px, 768px and 1280px in both themes.

| Element (breakpoint) | Below | From |
|---|---|---|
| App shell (`lg`) | Sticky top bar with an inline menu | 224px sidebar |
| Page gutter (`lg`) | 16px sides, 24px top | 32px sides and top |
| Settings nav (`md`) | Search button above a `Select` with grouped options | Search button above a grouped side nav, 192px |
| Page form rows (`md`) | Label above control | Label left, control right |
| Dialog footer (`sm`) | Stacked, primary on top | One row, right-aligned |
| Metric tiles (`sm`, `lg`) | 2 columns | 3–6 columns |
| Tables (`sm` to `2xl`) | Tertiary columns hidden | All columns |

- Page headers and toolbars wrap (`flex-wrap`); search inputs grow to fill the row.
- No page-level horizontal scrolling; wide content scrolls inside its panel.
- Dialogs: full width minus 32px, at most `100dvh - 2rem` tall, body scrolls.
- No hover-only affordances: row actions stay visible; tooltips that carry information open on tap (`InfoTip`).
- Only the shell and the settings save bar are sticky, and in Logs the bar that says how many entries are new.

## Do's and Don'ts

**Do**

- Reuse the building blocks and semantic tokens.
- Keep one filled primary button per view; reach for `outline` first.
- Pair status colors with a label or icon.
- Right-align numbers with `tabular-nums` and decimal units.
- Put actions where the user is already looking.
- Confirm destructive actions; ask for typed confirmation before irreversible bulk deletes.
- Keep the user's input when something fails and show the error next to the actions.
- Check both themes and a 360px viewport.

**Don't**

- Add colors outside the palette (theme tokens and data palettes) or use Tailwind palette classes.
- Add shadows, gradients, colored backgrounds or a second accent for emphasis.
- Use status colors on neutral metrics or as the only signal.
- Make a toast the only feedback for something the user must fix.
- Hide information in hover-only states or `title` attributes.
- Use title case on buttons and labels, exclamation marks, "please", "orphan", binary units or media titles.
- Nest bordered panels, or use arbitrary radii, spacing or text sizes outside the listed exceptions.
- Restyle primitives at the call site (badge case or radius, button heights).
- Open a modal for information that needs no decision, or stack modals.

## Audit Checklist

Report one finding per issue with `file:line`, the rule (section › heading), a severity and a suggested fix, grouped by page. Severity: **high** for accessibility failures, data-loss risks or a broken pattern on a main flow; **medium** for pattern or token violations; **low** for copy and visual drift. Search hints are regular expressions over `ui/src`.

**Tokens and color**

- [ ] Tokens here match `ui/src/index.css` in both themes and the data palettes in `pages/traces.tsx` and `pages/providers.tsx`.
- [ ] No color literals outside `index.css` and those two data palettes: `#[0-9a-fA-F]{3,8}\b|rgba?\(|hsla?\(|oklch\(`.
- [ ] No Tailwind palette colors: `\b(text|bg|border|fill|stroke|ring|outline|from|via|to)-(red|orange|amber|yellow|lime|green|emerald|teal|cyan|sky|blue|indigo|violet|purple|fuchsia|pink|rose|slate|gray|zinc|neutral|stone)-\d{2,3}\b`.
- [ ] `dark:` only under `components/ui/`; the `dark` class only on `<html>` and the two shell headers; navy nowhere but the shell.
- [ ] Status colors always come with a label or icon; colored text only where Colors › Contrast allows it.
- [ ] Charts follow Colors › Data palettes; status colors only on problem series; categories labelled.

**Typography**

- [ ] One h1 per page through `PageHeader`; heading levels in order.
- [ ] Roles from the scale; `text-\[` only where allowed; no `font-(semibold|bold|extrabold|black|light|thin)`.
- [ ] Technical values in mono; numbers `tabular-nums` and right-aligned in tables.

**Layout**

- [ ] Back link (detail routes) → `PageHeader` → notices → content; widths per Layout › Width; actions per Layout › Where actions go.
- [ ] No arbitrary spacing outside `components/ui/`: `\b(p|m|gap|space-[xy])[trblxy]?-\[`.
- [ ] Settings: grouped side nav (`Select` below `md`), category sections, one form, sticky save bar.

**Components and patterns**

- [ ] Building blocks reused, not re-implemented.
- [ ] One filled primary per view; variants and sizes per Components › Buttons; icon-only buttons labelled and with a tooltip.
- [ ] `Status` for live state, `Badge` for one- or two-word qualifiers, neither restyled.
- [ ] Forms: labels, hints, inline errors, layout by width, dirty state, save bar, discard confirmation, pending labels, no toast-only errors.
- [ ] Tables: in a `Panel`, column order, fixed widths, `sr-only` actions head, overflow menu past two actions, zero-results row, `Pager`, responsive columns.
- [ ] Empty states: the right case and copy.
- [ ] Modality: the right dialog for the job; typed confirmation for irreversible bulk deletes; titles and buttons repeat the verb.
- [ ] Navigation: a URL per view, browser titles, skip link, back links on detail routes.
- [ ] Feedback matches its scope.
- [ ] Live values follow `useOutdated`; `isError` and `isSuccess` never decide over data that is there; a failed refresh is said before an empty state or a hidden section, and in a sheet or dialog; no failed read looks like zero or "all is well".
- [ ] Running jobs use `JobProgress`: no hand-drawn bar, no step or time in a tooltip, no numbers in a live region.
- [ ] Days use `DurationSelect`; no value stands for something else without saying so.
- [ ] A list that fills by itself holds still while it is read.

**Copy**

- [ ] Sentence case everywhere except page names in navigation; verbs on buttons; page descriptions without a trailing period.
- [ ] None of: `\b(Please|please|Sorry|Oops|successfully)\b`, `!"` in UI strings, `(?i)orphan`, `\b(KiB|MiB|GiB|TiB|Mbps|Mbit|Gbit)\b`, "Log in" or "Logout" in UI copy.
- [ ] Terms, numbers and formats per Copywriting.
- [ ] Text per Copywriting › Translations: whole messages, plural messages for counts, no key built at runtime, no case change in code; `npm run i18n` passes.

**Accessibility**

- [ ] Visible focus everywhere; `outline-none|outline-hidden` outside `components/ui/` only with a replacement.
- [ ] Icon-only buttons (`size="icon…"`) and head-less columns labelled.
- [ ] Custom radio groups take arrow keys; skip link present; disabled controls with a hidden reason stay focusable.
- [ ] Contrast per Colors › Contrast; touch targets at least 24px.
- [ ] In a contrast theme, on and off, chosen and not chosen, and the focus are still told apart, and legends keep their colors.

**Responsive**

- [ ] At 360px: no page-level horizontal scroll; tables, toolbars and dialogs usable. At 768px and 1280px: layout per Responsive Behavior.
