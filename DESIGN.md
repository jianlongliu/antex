---
name: antex
description: A transit-interchange visual system for the antex site and technical docs.
colors:
  paper: "#eef0ea"
  paper-soft: "#e5e7e0"
  panel: "#fafbf7"
  ink: "#16181a"
  ink-soft: "#3a3d3f"
  muted: "#62676a"
  a-line-blue: "#1f4e9c"
  a-line-blue-dark: "#163a75"
  b-line-red: "#b23a2b"
  b-line-red-dark: "#8f2e24"
  safety-yellow: "#e9b949"
  stage-ink: "#111318"
  stage-line: "#3b4239"
  stage-muted: "#9aa395"
  white: "#ffffff"
typography:
  display:
    fontFamily: "Overpass, Noto Sans SC, Source Han Sans SC, sans-serif"
    fontSize: "clamp(3rem, 5.6vw, 5rem)"
    fontWeight: 800
    lineHeight: 1.08
    letterSpacing: "-0.035em"
  headline:
    fontFamily: "Overpass, Noto Sans SC, Source Han Sans SC, sans-serif"
    fontSize: "clamp(1.85rem, 3.2vw, 3rem)"
    fontWeight: 800
    lineHeight: 1.08
    letterSpacing: "-0.035em"
  title:
    fontFamily: "Overpass, Noto Sans SC, Source Han Sans SC, sans-serif"
    fontSize: "1.18rem"
    fontWeight: 700
    lineHeight: 1.1
    letterSpacing: "-0.02em"
  body:
    fontFamily: "Overpass, Noto Sans SC, Source Han Sans SC, sans-serif"
    fontSize: "1rem"
    fontWeight: 400
    lineHeight: 1.55
  label:
    fontFamily: "Overpass Mono, ui-monospace, SFMono-Regular, monospace"
    fontSize: "0.72rem"
    fontWeight: 400
    letterSpacing: "0.04em"
rounded:
  square: "0"
spacing:
  xs: "0.25rem"
  sm: "0.5rem"
  md: "1rem"
  lg: "1.5rem"
  xl: "2rem"
  section: "clamp(3rem, 6vw, 5.5rem)"
components:
  button-primary:
    backgroundColor: "{colors.a-line-blue}"
    textColor: "{colors.white}"
    rounded: "{rounded.square}"
    padding: "0.65rem 1.05rem"
    height: "2.8rem"
  button-primary-hover:
    backgroundColor: "{colors.a-line-blue-dark}"
    textColor: "{colors.white}"
    rounded: "{rounded.square}"
    padding: "0.65rem 1.05rem"
    height: "2.8rem"
  button-ghost:
    backgroundColor: "transparent"
    textColor: "{colors.a-line-blue}"
    rounded: "{rounded.square}"
    padding: "0.65rem 1.05rem"
    height: "2.8rem"
  platform-tab:
    backgroundColor: "transparent"
    textColor: "{colors.ink}"
    rounded: "{rounded.square}"
    padding: "0.38rem 0.65rem"
  platform-tab-active:
    backgroundColor: "{colors.ink}"
    textColor: "{colors.paper}"
    rounded: "{rounded.square}"
    padding: "0.38rem 0.65rem"
  command-block:
    backgroundColor: "{colors.paper-soft}"
    textColor: "{colors.ink}"
    rounded: "{rounded.square}"
    padding: "0.7rem 0.8rem"
  route-badge:
    backgroundColor: "transparent"
    textColor: "{colors.ink}"
    rounded: "{rounded.square}"
    padding: "0.38rem 0.65rem"
---

# Design System: antex

## Overview

**Creative North Star: "The Transit Interchange"**

antex is a shim between two systems that each have their own life. The site treats that relationship as a city transit map: Ante is the blue A line, OpenTUI is the red B line, and antex is the interchange where the protocol changes trains. The landing page is a printed wayfinding sheet, not a terminal window: cool paper, square signage, hairline routes, and the real interface presented as an exhibit.

The landing is Persuade; the docs are Read. The landing makes the two-upstream mechanism legible and puts the install action at the fold. The docs keep the same world in the frame — paper, a station-line sidebar, red active stations, dark code panels — while the reading column stays calm. The showcase is a dark display case inside the paper station: the only place where the page goes dark is where the real TUI is on display.

**Key Characteristics:**
- Two colored lines and one interchange, carried through landing, map, mobile route, and docs sidebar.
- Square printed signage: 0 radius, 1.5–2px rules, no floating cards.
- Overpass and Overpass Mono: a highway-signage voice for text, mono only for codes and measurements.
- A real TUI render, not a mockup, framed as an exhibit with numbered callouts.
- Flat, border-led depth; the map grid is the only texture because it is a map.

## Colors

The palette is a daylight transit sheet: cool paper, ink, two route colors, and one safety signal.

### Primary
- **A-Line Blue (#1f4e9c):** Ante, links, primary actions, and the left side of the route map. Hover darkens to `a-line-blue-dark`.
- **A-Line Blue Dark (#163a75):** Primary button hover and link hover on paper.

### Secondary
- **B-Line Red (#b23a2b):** OpenTUI, the active station, and route-line annotations. Hover darkens to `b-line-red-dark`.
- **B-Line Red Dark (#8f2e24):** Active-state hover and small red text that must clear AA on paper.

### Tertiary
- **Safety Yellow (#e9b949):** Status dots, exhibit callouts, the interchange station on the mobile route, and text selection. It is a signal, not a wash.

### Neutral
- **Cool Paper (#eef0ea):** The page ground for landing, showcase, and docs. It is deliberately cool, not cream.
- **Paper Soft (#e5e7e0):** Command blocks, docs sidebar, tonal panels, and table headers.
- **Panel White (#fafbf7):** Map panel, docs content surface, and reading panels.
- **Ink (#16181a):** Body, headings, borders, and the active platform tab.
- **Ink Soft (#3a3d3f):** Secondary prose and descriptions.
- **Muted (#62676a):** Metadata and labels that still meet 4.5:1 on paper.
- **Stage Ink (#111318):** The showcase stage and terminal frame. This is an inset, never the page ground.
- **Stage Line (#3b4239):** The screenshot frame border inside the stage.
- **Stage Muted (#9aa395):** Stage captions and exhibit metadata.

### Named Rules
**The Two-Line Rule.** Ante is always the blue A line; OpenTUI is always the red B line; antex is the interchange. Never swap the station colors.
**The Signal-Only Rule.** Red and yellow mark route identity, active state, or status. They are not decorative washes.

## Typography

**Display Font:** Overpass (with Noto Sans SC / Source Han Sans SC fallback)
**Body Font:** Overpass (same stack)
**Label/Mono Font:** Overpass Mono (with ui-monospace fallback)

**Character:** Overpass carries a highway-signage directness that fits a transit sheet and stays readable in Chinese fallback; Overpass Mono is reserved for line codes, commands, versions, and measurements, so the mono never becomes a costume.

### Hierarchy
- **Display** (800, `clamp(3rem, 5.6vw, 5rem)`, 1.08, -0.035em): The landing hero only. English uses `clamp(2.8rem, 4.8vw, 4.3rem)` so "One interchange." stays on one line.
- **Headline** (800, `clamp(1.85rem, 3.2vw, 3rem)`, 1.08, -0.035em): Section titles on landing and showcase.
- **Title** (700, 1.18rem, 1.1, -0.02em): Route stops, doc rows, and exhibit names.
- **Body** (400, 1rem, 1.55): Landing prose. Ledger width is capped at 34rem; docs use 1rem/1.8 at a 48rem measure.
- **Label** (400, 0.72rem, 0.04em): Line codes, station metadata, command text, versions, and table state.

### Named Rules
**The Mono-for-Data Rule.** Mono is for line codes, commands, versions, and measurements. Headlines, body, and action buttons use Overpass.
**The No-Kicker Rule.** Headings stand alone. There is no eyebrow or kicker label above a heading; the heading carries its own weight.

## Layout

The site is a 12-column wayfinding sheet, capped at 1440px. The header is 4.75rem with a 2px bottom rule; the landing hero splits 5/7 between copy and the line map, with a 6.5rem install strip at the fold. Section padding is `clamp(3rem, 6vw, 5.5rem)` top and bottom; horizontal padding is `clamp(1.25rem, 3.4vw, 3rem)`.

The map is an SVG with a 38px grid, an 11px blue A line, an 11px red B line, and station labels in Overpass Mono. The showcase stage is capped at 940px and centered; the screenshot is a real render at its natural aspect. Docs use an 18rem sidebar and a 48rem reading column; mdBook's chrome is restyled as the transit frame, not replaced.

Breakpoints: 1120px (hero stacks, sections go single-column), 860px (header stacks, install strip stacks, route becomes vertical), 620px (mobile route replaces the SVG map, nav wraps, command blocks scroll). The docs sidebar collapses at mdBook's own breakpoint; the reading column remains fluid.

**The Reading-Column Rule.** Docs body is 16px at roughly a 48rem measure. The world owns the frame, sidebar, and code treatment; the reading column stays calm.

## Elevation & Depth

The system is flat. Depth comes from 1.5–2px borders, tonal paper layers (`paper`, `paper-soft`, `panel`), and the dark stage inset. There are no soft shadows, no floating cards, no glass, and no gradient washes. The only texture is the map grid, because it is a map; the stage grid was removed.

Focus rings are a 2.5px A-Line Blue outline with a 3px offset. Selection is Safety Yellow with Ink text. The dark stage uses a 2px Ink border and a 1px Stage Line inner frame; it is a display case, not a second theme.

### Named Rules
**The Flat-By-Default Rule.** Surfaces sit on the paper; they do not float above it. If a shadow is tempting, use a rule or a tonal step instead.

## Shapes

The form language is square printed signage: 0 radius on panels, buttons, tabs, command blocks, stage frames, and docs code blocks. Circles appear only where the map needs them: station dots, the interchange marker, and the route mark at the start of the hero headline. Rules are 1.5–2px; row dividers are 1px.

There are no rounded SaaS cards, no pills except the small language switch, and no one-sided accent bars on rounded boxes. The station dot is the only circular control.

**The Square-Signage Rule.** If a surface needs a corner radius to feel finished, it is not a transit sign.

## Components

### Buttons
- **Shape:** Square (0 radius), min-height 2.8rem, padding 0.65rem 1.05rem, Overpass 0.78rem.
- **Primary:** A-Line Blue ground, white text. Hover uses A-Line Blue Dark.
- **Ghost:** Transparent ground, A-Line Blue border and text; hover fills A-Line Blue with white text.
- **Focus:** 2.5px A-Line Blue outline, 3px offset.

### Platform Tabs
- **Style:** Square, 1.5px Ink border, transparent ground, Overpass Mono 0.72rem.
- **Active:** Ink ground, Paper text. Inactive hover uses Ink text on Paper Soft.

### Command Block
- **Style:** 1.5px Ink border, Paper Soft ground, Overpass Mono 0.72rem, horizontal scroll for long commands.
- **Copy:** A square button attached to the command with a 1.5px Ink left border; success flashes A-Line Blue with white text.

### Map Panel & Stations
- **Panel:** 2px Ink border, Panel White ground, 38px map grid, 0.85rem/1.1rem padding.
- **Rails:** 11px A-Line Blue and B-Line Red, round caps; the two rails cross at the antex interchange.
- **Stations:** 10px Panel-filled circles with a 3px Ink stroke; the interchange is 19px. Labels are Overpass Mono 13px/11px with a 5px/4px Panel halo.
- **Interaction:** Station links are focusable, use A-Line Blue focus rings, and link to overview, features, install, or the showcase. On mobile the SVG is replaced by a vertical route with the same three stops.

### Docs Frame
- **Sidebar:** Paper Soft ground, a 1px vertical line, station dots at each chapter; the active chapter is a B-Line Red station with A-Line Blue text.
- **Reading column:** 48rem max, 16px body/1.8, h1 2rem/800 with a 2px Ink rule, h2 1.5rem/750, h3 1.25rem/700.
- **Code:** Ink ground, Paper text, 4px A-Line Blue left rule, Overpass Mono 0.82rem, horizontal scroll.
- **Notes:** Panel White ground with a 4px Safety Yellow left rule; links use A-Line Blue.
- **Chrome:** The print and theme toggles are removed; the header carries 主页 / 界面 / EN and the GitHub link.

### Status Board
- **Structure:** A 2px Ink top rule, 1px row dividers, three columns (feature, description, state); a visually hidden header row supplies table semantics.
- **State:** A Safety Yellow dot marks every verified row; the state text is Overpass Mono 0.72rem in A-Line Blue.
- **Reading:** Feature names use Overpass 700; descriptions use Ink Soft at 0.88rem.

### Site Header
- **Style:** Sticky Paper ground, 2px Ink bottom rule, brand Overpass 1.35rem + mono subtitle 0.72rem, nav Overpass 0.9rem.
- **Language:** A square 1.5px Ink-bordered link; the English page switches to 中文 and vice versa.
- **Mobile:** At 620px the nav wraps; the language switch stays visible.

## Do's and Don'ts

### Do:
- **Do** keep Ante on the blue A line and OpenTUI on the red B line; put antex at the interchange.
- **Do** keep the page on Cool Paper (#eef0ea) and use Panel White only for inset surfaces.
- **Do** use Overpass for headlines, body, and actions; use Overpass Mono only for codes, commands, versions, and measurements.
- **Do** present the real TUI render from `script/shot-home.py` in the showcase, with the version and cell size visible.
- **Do** keep docs body at 16px and the reading column at 48rem; let the transit frame carry the identity.
- **Do** use square 0-radius surfaces, 1.5–2px rules, and the station-dot circle as the only recurring circular form.
- **Do** keep text contrast at 4.5:1 or better, including muted metadata.
- **Do** label rendered or treated imagery honestly: the showcase states the render command and that the background/footer are real.

### Don't:
- **Don't** use a dark terminal hero, neon green, glow, glass, or a full-page terminal costume; the stage is an inset, not the site.
- **Don't** use warm cream + high-contrast serif + terracotta; the paper is cool and the type is a signage sans.
- **Don't** use rounded SaaS cards, nested cards, gradient washes, or soft-shadowed floats.
- **Don't** put an eyebrow or kicker above a heading.
- **Don't** use mono for headlines, body, or action buttons.
- **Don't** swap the map station colors or put OpenTUI on the Ante line.
- **Don't** fabricate screenshots, benchmarks, testimonials, or platform support; the screenshot is a real run and the docs are the source of truth.
- **Don't** fork the docs text into hand-maintained HTML; mdBook renders `docs/*.md` at build time.
