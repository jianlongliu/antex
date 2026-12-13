# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

## Stack

Static HTML/CSS/JS landing page plus mdBook-generated documentation, deployed to GitHub Pages by GitHub Actions. Chosen by the user.

## Users

- New visitors: developers who use Ante or opencode and need to understand what antex is, whether it fits their setup, and how to install it.
- Existing users: people who already run antex and need usage, implementation, protocol, and client-patch details.

## Product Purpose

antex lets opencode v2's own TUI drive Ante's agent backend. The site explains the two-upstream architecture, shows the real interface, gives install paths, and hosts the technical documentation. Success means a first-time visitor understands the offer and can act, while an existing user can find a specific protocol or troubleshooting fact.

## Positioning

The interface comes from OpenTUI; every byte of data comes from Ante. A single Rust shim implements opencode's v2 server protocol. Ante is not vendored and upgrades independently.

## Operating Context

- Terminal-first developers on Arch Linux (x86_64) or macOS Apple Silicon.
- Ante must already be installed; antex does not ship Ante.
- The technical docs are Chinese field notes covering implementation and acceptance, pitfalls and protocol rules, and client patches.
- The repo is public at github.com/jianlongliu/antex; releases carry an Arch package and a macOS tarball.

## Capabilities and Constraints

- Static site: no backend, login, analytics, or tracking.
- The screenshots at `website/assets/{home,rune,mobile}.png` are real product output.
- Platform support is stated exactly: Arch Linux and macOS arm64; other platforms are unverified.
- Install commands use `<version>` placeholders, never hard-coded release numbers.
- Documentation source stays in `docs/*.md`; the site must not fork it into a second hand-maintained copy.
- Landing page is bilingual (English and Simplified Chinese), mirroring the README; technical docs are currently Chinese.
- No invented benchmarks, users, testimonials, roadmap promises, or availability claims.

## Brand Commitments

- Name: antex; the TUI wordmark is ANTEX.
- Positioning line: "ANTEX = ANTE + OPENTUI".
- Voice: technical, direct, no hype. The README is bilingual.
- Visual evidence: the real TUI, Rune, and Android captures at `website/assets/{home,rune,mobile}.png`; the TUI wordmark appears inside the image.
- Privacy stance: antex forcibly disables telemetry; the site adds no tracking.

## Evidence on Hand

- `website/assets/home.png`, `rune.png`, `mobile.png`: real client captures used by the landing page and showcase.
- `README.md`: features, requirements, installation, usage, updating, uninstalling, design notes.
- `docs/implementation.md`, `docs/pitfalls.md`, `docs/client-patches.md`: technical documentation.
- GitHub releases: `v2026.12.01rc1` prerelease and `v2026.11.18.2` latest at the time of writing.
- MIT license.

## Product Principles

1. Show the real thing: real screenshot, real commands, real protocol facts.
2. Keep the two upstreams legible: interface versus backend, and where the shim sits.
3. Documentation is first-class, not a link graveyard.
4. State limits plainly: platforms, prerequisites, and unfinished items.
5. No tracking, no hype, no invented numbers.

## Accessibility & Inclusion

- Target WCAG 2.2 AA for contrast, keyboard navigation, focus visibility, and reduced motion.
- Technical docs need a readable measure and semantic headings; code blocks must remain keyboard-scrollable.
